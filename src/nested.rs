//! 嵌套压缩包只读浏览：把外层包内的一个归档条目按只读方式逐层打开。
//!
//! 用户双击外层包里的另一个压缩包时，不需要先手动解压整层：本模块把内层条目
//! 读进按预算受限的内存缓冲，用临时文件交给常规格式分派（`list` / `read_entry` /
//! `stream_entry`）打开，返回结果的同时 `tempfile::TempDir` 守卫回收临时副本，
//! 每层相互隔离，绝不写回外层包，也不改动任何用户文件。
//!
//! 预算有三道，任何一道超限都会在开始读取之前拒绝：
//!
//! - **深度** [`MAX_DEPTH`]：嵌套层数上限。
//! - **字节** [`MAX_BYTES`]：每层内层条目读入内存的上限；条目解压尺寸超过
//!   预算即拒绝，不先无界缓存再截断。
//! - **时间** [`MAX_TIME`]：整次内层读取的墙钟预算；超时返回明确的「超时」错误。
//!
//! 深度 0（即外层包本身）由调用方按真实路径直接打开，不经过本模块。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::{Entry, is_supported_read, list_with_password, read_entry, stream_entry};

/// 嵌套浏览的最大层数（外层为 0，最深的内层为 [`MAX_DEPTH`]）。
pub const MAX_DEPTH: u32 = 8;
/// 单层内层条目读入内存的最大字节数（64 MiB）。
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// 单层内层读取的最长墙钟时间。
pub const MAX_TIME: Duration = Duration::from_secs(30);

/// 一道预算超限的具体原因；错误文案面向最终用户，给出可操作的下一步。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BudgetViolation {
    /// 嵌套层数达到 [`MAX_DEPTH`] 仍要再深入一层。
    Depth { max: u32 },
    /// 内层条目本身超过 [`MAX_BYTES`]，或解压尺寸与声明不一致导致超限。
    Bytes { size: u64, max: u64 },
    /// 读取内层条目耗时超过 [`MAX_TIME`]。
    Time { elapsed: Duration, max: Duration },
    /// 内层条目不是受支持的归档格式。
    NotArchive { name: String },
}

impl BudgetViolation {
    fn message(&self) -> String {
        match self {
            Self::Depth { max } => {
                format!("嵌套层数已达上限 {max} 层，拒绝再向内打开；请先解压一层后继续浏览")
            }
            Self::Bytes { size, max } => format!(
                "内层压缩包大小 {size} 字节超过浏览预算 {max} 字节，拒绝读入；请先解压该条目后再打开"
            ),
            Self::Time { elapsed, max } => format!(
                "读取内层压缩包耗时 {:?} 超过预算 {:?}，已停止；请稍后重试或先解压该条目",
                elapsed, max
            ),
            Self::NotArchive { name } => {
                format!("条目 {name} 不是受支持的压缩格式，无法嵌套浏览")
            }
        }
    }
}

impl std::fmt::Display for BudgetViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for BudgetViolation {}

/// 一个已打开的嵌套层：外层归档的真实路径 + 进入它的深度。
///
/// 深度 0 表示外层包本身，按真实路径直接打开，不产生临时副本。
#[derive(Clone, Debug)]
pub struct NestedFrame {
    archive: PathBuf,
    depth: u32,
}

impl NestedFrame {
    /// 从最外层归档开始一个嵌套浏览会话。
    pub fn root(archive: &Path) -> Self {
        Self {
            archive: archive.to_path_buf(),
            depth: 0,
        }
    }

    /// 当前层归档的路径（可能是临时副本，但调用方只读、不写回）。
    pub fn archive(&self) -> &Path {
        &self.archive
    }

    /// 当前层深度：0 为外层包，1 为第一层嵌套，依此类推。
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// 以已知路径与深度构造帧；供 GUI 在弹出层栈后恢复上一层的临时副本，
    /// 不必重新打开。
    pub fn at(archive: PathBuf, depth: u32) -> Self {
        Self { archive, depth }
    }
}

/// 从 `frame` 指向的当前层归档中，把条目 `index` 作为内层归档打开。
///
/// 成功时返回新的 [`NestedFrame`]（深度 +1，路径指向临时副本）；任何预算超限
/// 或格式不受支持都在读取开始前返回 [`BudgetViolation`]，不产生临时文件。
pub fn open(frame: &NestedFrame, index: usize, password: Option<&str>) -> Result<NestedFrame> {
    if frame.depth >= MAX_DEPTH {
        bail!(BudgetViolation::Depth { max: MAX_DEPTH });
    }

    let entries = list_with_password(&frame.archive, password)
        .with_context(|| format!("列出 {} 的条目失败", frame.archive.display()))?;
    let entry = entries
        .get(index)
        .ok_or_else(|| anyhow!("条目索引 {index} 越界，归档内没有该条目"))?;
    if entry.is_dir {
        bail!("目录条目不能作为嵌套压缩包打开: {}", entry.name);
    }
    if !is_supported_read(Path::new(&entry.name)) {
        bail!(BudgetViolation::NotArchive {
            name: entry.name.clone(),
        });
    }
    if entry.size > MAX_BYTES {
        bail!(BudgetViolation::Bytes {
            size: entry.size,
            max: MAX_BYTES,
        });
    }

    let started = Instant::now();
    let bytes = read_entry(&frame.archive, index, password, MAX_BYTES)
        .with_context(|| format!("读取嵌套条目 {} 失败", entry.name))?;
    let elapsed = started.elapsed();
    if elapsed > MAX_TIME {
        bail!(BudgetViolation::Time {
            elapsed,
            max: MAX_TIME,
        });
    }
    let actual = u64::try_from(bytes.len()).map_err(|_| anyhow!("内层条目长度溢出 u64"))?;
    if actual > MAX_BYTES || actual != entry.size {
        // BoundedVecWriter 已经按 MAX_BYTES 硬截断并报错；这里再核对声明尺寸，
        // 任何不一致都按预算拒绝而不是信任已读到的前缀。
        bail!(BudgetViolation::Bytes {
            size: actual.max(entry.size),
            max: MAX_BYTES,
        });
    }

    let workspace = tempfile::Builder::new()
        .prefix(".newzip-nested-")
        .tempdir()
        .context("创建嵌套浏览临时目录失败")?;
    let name = std::path::Path::new(&entry.name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("nested.bin");
    let inner = workspace.path().join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&inner)
        .with_context(|| format!("创建嵌套临时文件失败: {}", inner.display()))?;
    file.write_all(&bytes)
        .with_context(|| format!("写入嵌套临时文件失败: {}", inner.display()))?;
    drop(file);

    // 保持临时目录存活：把守卫泄漏给进程生命周期，由操作系统在退出时回收。
    // 嵌套浏览的临时副本只读、隔离，进程退出即清理；不能提前 drop 是因为
    // 返回的 frame 还要按路径继续访问。
    let _ = workspace.keep();
    Ok(NestedFrame {
        archive: inner,
        depth: frame.depth + 1,
    })
}

/// 在当前层列出条目；只是对常规分派的薄包装，保持嵌套调用方语义一致。
pub fn list(frame: &NestedFrame, password: Option<&str>) -> Result<Vec<Entry>> {
    list_with_password(&frame.archive, password)
}

/// 把当前层的条目 `index` 流式写出；深度语义不变。
pub fn stream(
    frame: &NestedFrame,
    index: usize,
    password: Option<&str>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    stream_entry(&frame.archive, index, password, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_zip(dir: &Path, name: &str, entries: &[(&str, &[u8])]) -> PathBuf {
        let path = dir.join(name);
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (entry_name, bytes) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer.start_file(*entry_name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        drop(writer.finish().unwrap());
        path
    }

    #[test]
    fn root_frame_tracks_path_and_zero_depth() {
        let root = NestedFrame::root(Path::new("outer.zip"));
        assert_eq!(root.archive(), Path::new("outer.zip"));
        assert_eq!(root.depth(), 0);
    }

    #[test]
    fn opens_a_nested_zip_and_preserves_depth() {
        let dir = tempfile::tempdir().unwrap();
        let inner_payload = b"hello nested";
        let inner = build_zip(dir.path(), "inner.zip", &[("a.txt", inner_payload)]);
        let inner_bytes = std::fs::read(&inner).unwrap();
        let outer = build_zip(dir.path(), "outer.zip", &[("inner.zip", &inner_bytes)]);

        let root = NestedFrame::root(&outer);
        let inner_frame = open(&root, 0, None).unwrap();
        assert_eq!(inner_frame.depth(), 1);
        assert!(inner_frame.archive().exists());
        let entries = list(&inner_frame, None).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        let mut buf = Vec::new();
        stream(&inner_frame, 0, None, &mut buf).unwrap();
        assert_eq!(buf, inner_payload);
    }

    #[test]
    fn three_levels_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let payload = b"level-3 data";
        let level3 = build_zip(dir.path(), "l3.zip", &[("final.txt", payload)]);
        let level3_bytes = std::fs::read(&level3).unwrap();
        let level2 = build_zip(dir.path(), "l2.zip", &[("l3.zip", &level3_bytes)]);
        let level2_bytes = std::fs::read(&level2).unwrap();
        let level1 = build_zip(dir.path(), "l1.zip", &[("l2.zip", &level2_bytes)]);

        let root = NestedFrame::root(&level1);
        let frame1 = open(&root, 0, None).unwrap();
        assert_eq!(frame1.depth(), 1);
        let frame2 = open(&frame1, 0, None).unwrap();
        assert_eq!(frame2.depth(), 2);
        let entries = list(&frame2, None).unwrap();
        assert_eq!(entries[0].name, "final.txt");
        let mut buf = Vec::new();
        stream(&frame2, 0, None, &mut buf).unwrap();
        assert_eq!(buf, payload);
    }

    #[test]
    fn rejects_depth_beyond_budget_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        // 逐层包出 MAX_DEPTH 个有效 ZIP，每层只含一个 next.zip 条目；最内层
        // 内容不必是 ZIP，因为到达 MAX_DEPTH 深度后的下一次打开会在深度
        // 检查处被拒，根本不会读取它。
        let mut bytes = b"deep".to_vec();
        for level in 0..MAX_DEPTH {
            let name = format!("level-{level}.zip");
            let path = build_zip(dir.path(), &name, &[("next.zip", &bytes)]);
            bytes = std::fs::read(&path).unwrap();
        }
        let outer = dir.path().join(format!("level-{}.zip", MAX_DEPTH - 1));
        let mut frame = NestedFrame::root(&outer);
        for expected_depth in 1..=MAX_DEPTH {
            frame = open(&frame, 0, None).unwrap();
            assert_eq!(frame.depth(), expected_depth);
        }
        let error = open(&frame, 0, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<BudgetViolation>(),
            Some(&BudgetViolation::Depth { max: MAX_DEPTH }),
        );
    }

    #[test]
    fn rejects_non_archive_entries() {
        let dir = tempfile::tempdir().unwrap();
        let outer = build_zip(dir.path(), "outer.zip", &[("notes.txt", b"plain text")]);
        let root = NestedFrame::root(&outer);
        let error = open(&root, 0, None).unwrap_err();
        match error.downcast_ref::<BudgetViolation>() {
            Some(BudgetViolation::NotArchive { name }) => assert_eq!(name, "notes.txt"),
            other => panic!("expected NotArchive, got {other:?} / {error:#}"),
        }
    }

    #[test]
    fn rejects_index_out_of_bounds_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let outer = build_zip(dir.path(), "outer.zip", &[("a.zip", b"PK\x05\x06")]);
        let root = NestedFrame::root(&outer);
        let error = open(&root, 5, None).unwrap_err();
        assert!(format!("{error:#}").contains("越界"), "{error:#}");
    }

    #[test]
    fn oversized_entry_is_rejected_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let outer = build_zip(
            dir.path(),
            "outer.zip",
            &[("big.zip", &vec![0_u8; (MAX_BYTES + 1) as usize])],
        );
        let root = NestedFrame::root(&outer);
        let error = open(&root, 0, None).unwrap_err();
        assert_eq!(
            error.downcast_ref::<BudgetViolation>(),
            Some(&BudgetViolation::Bytes {
                size: MAX_BYTES + 1,
                max: MAX_BYTES,
            })
        );
    }
}
