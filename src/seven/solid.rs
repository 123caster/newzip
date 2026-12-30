//! 复合压缩流内层 TAR 的预检、列举与解压。
//!
//! `.tgz` / `.tbz` / `.tbz2` / `.txz`（以及 `.tar.gz` / `.tar.bz2` / `.tar.xz`）
//! 的外层由 [`crate::other`] 解码，内层字节由 [`crate::tarstream`] 逐块读出；
//! 本模块负责把这两层接起来，并复用 [`super`]（`seven` 模块）已有的严格规则：
//!
//! - **同一套预检**：路径安全化（`safe_path`）、大小写冲突、文件/目录冲突、
//!   符号链接与硬链接、设备节点与 FIFO 一律拒绝，报错文案与普通 `.tar` 一致；
//! - **两层总量**：内层文件声明总量受与普通 `.tar` 相同的上限约束；外层流的
//!   输入长度在解码时由各自的解码器校验（gzip/bzip2/xz 都带整段校验和）；
//! - **不留中间 TAR**：解码结果只在内存缓冲里流转，解压走"暂存目录 + 校验 +
//!   原子改名"，失败、取消或空间不足都不发布任何目标目录，源包不改动。
//!
//! 内层不是合法 TAR 时一律报错，不会退化成"把整个负载当成一个 `.tar` 文件"：
//! 那会把损坏的内层伪装成成功的解压结果。

use anyhow::{Result, bail};
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{CheckedArchive, CheckedEntry, MAX_TOTAL_SIZE, RawEntry, public_entries};
use crate::tarstream::{self, BLOCK};
use crate::{Entry, ProgressFn};

/// 流式读取缓冲区。
const READ_BUF: usize = 64 * 1024;

/// 复合流的外层编码；由 [`crate::other`] 按扩展名给出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Codec {
    Gzip,
    Bzip2,
    Xz,
}

impl Codec {
    /// 打开外层流；返回的读取器覆盖整个（多成员）流。
    fn open(self, archive: &Path) -> Result<Box<dyn Read>> {
        use std::fs::File;
        use std::io::BufReader;
        let file = File::open(archive).map_err(|error| {
            anyhow::anyhow!("打开复合压缩流 {} 失败: {error}", archive.display())
        })?;
        let reader = BufReader::with_capacity(READ_BUF, file);
        Ok(match self {
            Self::Gzip => Box::new(flate2::read::MultiGzDecoder::new(reader)),
            Self::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(reader)),
            Self::Xz => Box::new(lzma_rust2::XzReader::new(reader, true)),
        })
    }

    /// 方法列里显示的文本。
    pub(crate) fn method(self) -> &'static str {
        match self {
            Self::Gzip => "GZip",
            Self::Bzip2 => "BZip2",
            Self::Xz => "XZ",
        }
    }
}

/// 数据区按 512 字节对齐后的占用，与 7z 对 TAR 条目的 `Packed Size` 一致。
fn packed(size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        size.saturating_add((BLOCK as u64) - 1) / BLOCK as u64 * BLOCK as u64
    }
}

/// 复合后缀但内层不是 TAR 时的完整错误，包含"按普通单流打开"的下一步。
fn not_tar_error(archive: &Path, codec: Codec, error: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "{} 的内层不是有效的 TAR：{error:#}。请按普通 {} 打开（去掉扩展名里的 .tar 段），或确认文件没有损坏",
        archive.display(),
        codec.method()
    )
}

/// 如果内层开头确实是一个结构正确的 TAR 头，就按复合流处理。
///
/// 返回 `true` 表示调用方应走 [`crate::seven::solid`]；`false` 表示内层不是
/// TAR，按普通 gzip/bzip2/xz 单流处理（例如一个被误命名为 `.tgz` 的裸文本）。
/// 只读取外层解码后的第一个头块，不解压整条流。
pub(crate) fn is_tar_inner(archive: &Path, codec: Codec) -> Result<bool> {
    let mut reader = codec.open(archive)?;
    tarstream::looks_like_tar(&mut reader)
        .map_err(|error| anyhow::anyhow!("读取 {} 的内层失败: {error:#}", archive.display()))
}

/// 外包解码 + 内层逐块读取，得到与普通 `.tar` 相同的预检结果。
fn load_checked(archive: &Path, codec: Codec) -> Result<CheckedArchive> {
    let mut raws: Vec<RawEntry> = Vec::new();
    let mut order: Vec<String> = Vec::new();
    {
        let reader = codec.open(archive)?;
        tarstream::walk(reader, |header, _data| {
            order.push(header.name.clone());
            raws.push(raw_entry(header));
            Ok(())
        })
        .map_err(|error| not_tar_error(archive, codec, &error))?;
    }
    let checked = super::validate_entries(archive, raws, &super::Secret::default(), None)?;
    if checked.entries.len() != order.len() {
        bail!(
            "{} 的内层 TAR 条目数在预检前后不一致（{} 与 {}），拒绝继续",
            archive.display(),
            order.len(),
            checked.entries.len()
        );
    }
    Ok(checked)
}

fn raw_entry(header: &tarstream::Header) -> RawEntry {
    RawEntry {
        listed_path: header.name.clone(),
        size: header.size,
        packed_size: packed(header.size),
        method: "TAR".to_owned(),
        is_dir: header.kind == tarstream::Kind::Dir,
        crc: None,
        encrypted: false,
        link: header
            .link
            .as_ref()
            .map(|target| format!("链接目标 = {target}")),
        reparse: false,
        device: match header.kind {
            tarstream::Kind::Device => Some("TAR 设备节点".to_owned()),
            tarstream::Kind::Fifo => Some("TAR FIFO 管道".to_owned()),
            tarstream::Kind::Other(kind) => Some(format!("TAR 条目类型 0x{kind:02X} 不受支持")),
            _ => None,
        },
        volume_index: None,
        // TAR 没有 CRC，条目改由外层流校验和与大小/边界核对。
        crc_is_crc32: true,
    }
}

/// 列出内层条目；目录名补尾 `/`，与 ZIP 列表一致。
pub(crate) fn list(archive: &Path, codec: Codec) -> Result<Vec<Entry>> {
    Ok(public_entries(&load_checked(archive, codec)?))
}

/// 校验外层流与内层 TAR 的结构（不写任何文件）。
pub(crate) fn test(archive: &Path, codec: Codec) -> Result<()> {
    load_checked(archive, codec).map(|_| ())
}

/// 把内层条目 `index` 的数据写入 `out`。
pub(crate) fn stream(
    archive: &Path,
    codec: Codec,
    index: usize,
    out: &mut dyn Write,
) -> Result<()> {
    let checked = load_checked(archive, codec)?;
    let item = checked.entries.get(index).ok_or_else(|| {
        anyhow::anyhow!(
            "条目索引 {index} 越界，{} 内层 TAR 共有 {} 个条目",
            archive.display(),
            checked.entries.len()
        )
    })?;
    if item.entry.is_dir {
        bail!(
            "条目索引 {index}（{:?}）是目录，不能读取数据",
            item.entry.name
        );
    }
    let mut current = 0_usize;
    let reader = codec.open(archive)?;
    let mut outcome = Ok(());
    tarstream::walk(reader, |header, data| {
        if current == index {
            let mut writer = BufWriter::with_capacity(READ_BUF, &mut *out);
            copy_exact(data, header.size, &mut writer).map_err(|error| {
                anyhow::anyhow!("读取条目 {:?} 的数据失败: {error:#}", item.entry.name)
            })?;
            writer
                .flush()
                .map_err(|error| anyhow::anyhow!("写入条目数据失败: {error}"))?;
        }
        current += 1;
        Ok(())
    })?;
    if current != checked.entries.len() {
        outcome = Err(anyhow::anyhow!(
            "{} 在读取期间条目数发生变化（{} 与 {}），拒绝继续",
            archive.display(),
            checked.entries.len(),
            current
        ));
    }
    outcome
}

/// 解压全部条目到新目录 `dest`。
pub(crate) fn extract(
    archive: &Path,
    codec: Codec,
    dest: &Path,
    cancel: &AtomicBool,
    progress: ProgressFn<'_>,
) -> Result<()> {
    extract_impl(archive, codec, dest, None, cancel, progress)
}

/// 只解压选中条目（索引与 `list` 顺序一致）；目录条目按空目录创建。
pub(crate) fn selected(
    archive: &Path,
    codec: Codec,
    expected: &[Entry],
    indices: &[usize],
    dest: &Path,
    cancel: &AtomicBool,
    progress: ProgressFn<'_>,
) -> Result<()> {
    let checked = load_checked(archive, codec)?;
    crate::extract::verify_snapshot(&public_entries(&checked), expected, archive)?;
    let selected = crate::extract::selected_indices(indices, checked.entries.len(), archive)?;
    extract_impl(archive, codec, dest, Some(&selected), cancel, progress)
}

fn extract_impl(
    archive: &Path,
    codec: Codec,
    dest: &Path,
    selected: Option<&[usize]>,
    cancel: &AtomicBool,
    progress: ProgressFn<'_>,
) -> Result<()> {
    check_cancel(cancel)?;
    let checked = load_checked(archive, codec)?;
    let mut wanted = vec![false; checked.entries.len()];
    match selected {
        Some(selected) => {
            for &index in selected {
                wanted[index] = true;
            }
        }
        None => wanted.iter_mut().for_each(|slot| *slot = true),
    }

    // 两层容量预检：只计需要落盘的文件总量。外层解码结果从不落地成中间 TAR，
    // 因此不会额外占用与内层等大的空间。
    let required: u64 = checked
        .entries
        .iter()
        .enumerate()
        .filter(|(index, item)| wanted[*index] && !item.entry.is_dir)
        .try_fold(0_u64, |total, (_, item)| total.checked_add(item.entry.size))
        .ok_or_else(|| anyhow::anyhow!("内层文件总量溢出 u64"))?;
    if required > MAX_TOTAL_SIZE {
        bail!(
            "内层文件总量超过 {} GiB 上限",
            MAX_TOTAL_SIZE / 1024 / 1024 / 1024
        );
    }

    let parent = super::destination_parent(dest)?;
    super::ensure_absent(dest)?;
    ensure_capacity(parent, required, cancel)?;

    let temporary = tempfile::Builder::new()
        .prefix(".newzip-solid-")
        .tempdir_in(parent)
        .map_err(|error| {
            anyhow::anyhow!(
                "在目标父目录 {} 中创建临时解压目录失败: {error}",
                parent.display()
            )
        })?;
    let stage = temporary.path().join("data");
    fs::create_dir(&stage).map_err(|error| anyhow::anyhow!("创建临时解压目录失败: {error}"))?;

    if let Err(error) = write_entries(archive, codec, &stage, &checked, &wanted, cancel, progress) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }

    if let Err(error) = super::ensure_absent(dest) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    if let Err(error) = fs::rename(&stage, dest) {
        let _ = fs::remove_dir_all(&stage);
        return Err(anyhow::anyhow!(
            "将临时解压目录原子重命名为 {} 失败: {error}",
            dest.display()
        ));
    }
    drop(temporary);
    Ok(())
}

/// 第二遍解码：按选中表把数据写进 `stage`，逐条核对写入字节数。
fn write_entries(
    archive: &Path,
    codec: Codec,
    stage: &Path,
    checked: &CheckedArchive,
    wanted: &[bool],
    cancel: &AtomicBool,
    progress: ProgressFn<'_>,
) -> Result<()> {
    let files = checked
        .entries
        .iter()
        .enumerate()
        .filter(|(index, item)| wanted[*index] && !item.entry.is_dir)
        .count();
    let sink = crate::ProgressSink::new(progress);
    sink.start(files);

    for (index, item) in checked.entries.iter().enumerate() {
        if !wanted[index] || !item.entry.is_dir {
            continue;
        }
        let dir = stage.join(&item.path);
        fs::create_dir_all(&dir).map_err(|error| anyhow::anyhow!("创建目录失败: {error}"))?;
    }

    let reader = codec.open(archive)?;
    let mut current = 0_usize;
    let outcome = tarstream::walk(reader, |header, data| {
        check_cancel(cancel)?;
        let index = current;
        current += 1;
        let item: &CheckedEntry = checked.entries.get(index).ok_or_else(|| {
            anyhow::anyhow!(
                "{} 在读取期间条目数增加（已越过预检的 {} 条），拒绝继续",
                archive.display(),
                checked.entries.len()
            )
        })?;
        if !wanted[index] || item.entry.is_dir {
            return Ok(());
        }
        let dest = stage.join(&item.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| anyhow::anyhow!("创建临时文件父目录失败: {error}"))?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|error| anyhow::anyhow!("创建临时文件失败: {error}"))?;
        let mut writer = BufWriter::with_capacity(READ_BUF, file);
        copy_exact(data, header.size, &mut writer)
            .map_err(|error| anyhow::anyhow!("写出条目 {:?} 失败: {error:#}", item.entry.name))?;
        writer
            .flush()
            .map_err(|error| anyhow::anyhow!("刷新条目 {:?} 失败: {error}", item.entry.name))?;
        sink.add_bytes(header.size);
        sink.file_done();
        Ok(())
    });
    outcome
        .map_err(|error| anyhow::anyhow!("解析 {} 内层 TAR 失败: {error:#}", archive.display()))?;
    if current != checked.entries.len() {
        bail!(
            "{} 在读取期间条目数发生变化（预检 {} 条，实际 {} 条），拒绝继续",
            archive.display(),
            checked.entries.len(),
            current
        );
    }
    Ok(())
}

/// 从受限读取器精确复制 `size` 字节；提前 EOF 是错误。
fn copy_exact(reader: &mut dyn Read, size: u64, writer: &mut impl Write) -> Result<()> {
    let mut remaining = size;
    let mut buffer = [0_u8; READ_BUF];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64))
            .map_err(|_| anyhow::anyhow!("分块长度溢出 u64"))?;
        match reader.read(&mut buffer[..want]) {
            Ok(0) => bail!("内层 TAR 数据提前结束，仍缺 {remaining} 字节"),
            Ok(read) => {
                writer.write_all(&buffer[..read])?;
                remaining -= read as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("操作已取消，临时解压目录已清理");
    }
    Ok(())
}

/// 解压前按内层文件总量做容量预检，不足时在创建任何输出之前拒绝。
fn ensure_capacity(parent: &Path, required: u64, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    let available = user_available(parent)?;
    check_cancel(cancel)?;
    if required > available {
        let shortage = required - available;
        bail!(
            "目标盘可用空间不足，已在创建任何解压输出前停止：解出内层文件最低需要 {required} 字节，当前用户可用 {available} 字节，差额 {shortage} 字节。源包未改动",
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static TEST_AVAILABLE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
struct AvailableOverride;

#[cfg(test)]
impl Drop for AvailableOverride {
    fn drop(&mut self) {
        TEST_AVAILABLE.with(|slot| slot.set(None));
    }
}

#[cfg(test)]
fn override_available(available: u64) -> AvailableOverride {
    TEST_AVAILABLE.with(|slot| slot.set(Some(available)));
    AvailableOverride
}

#[cfg(test)]
fn user_available(dir: &Path) -> Result<u64> {
    if let Some(available) = TEST_AVAILABLE.with(|slot| slot.get()) {
        return Ok(available);
    }
    crate::other::user_available(dir)
}

#[cfg(not(test))]
fn user_available(dir: &Path) -> Result<u64> {
    crate::other::user_available(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tarstream::BLOCK;
    use std::fs;
    use std::path::PathBuf;

    /// 造一个标准头块；`kind` 是类型标志，`size` 是声明数据大小。
    fn header(name: &str, kind: u8, size: u64) -> [u8; BLOCK] {
        let mut block = [0_u8; BLOCK];
        block[..name.len()].copy_from_slice(name.as_bytes());
        block[100..107].copy_from_slice(b"000644 ");
        block[108..115].copy_from_slice(b"000000 ");
        block[116..123].copy_from_slice(b"000000 ");
        let octal = format!("{size:011o}");
        block[124..135].copy_from_slice(octal.as_bytes());
        block[135] = b' ';
        block[136..147].copy_from_slice(b"00000000000");
        block[147] = b' ';
        block[156] = kind;
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        reseal(&mut block);
        block
    }

    fn reseal(block: &mut [u8; BLOCK]) {
        block[148..156].fill(b' ');
        let total: u64 = block.iter().map(|byte| u64::from(*byte)).sum();
        let octal = format!("{total:06o}");
        block[148..154].copy_from_slice(octal.as_bytes());
        block[154] = b' ';
        block[155] = 0;
    }

    fn file_block(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = header(name, b'0', data.len() as u64).to_vec();
        out.extend_from_slice(data);
        let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
        out.extend(std::iter::repeat_n(0_u8, pad));
        out
    }

    /// TAR 条目：名字以 `/` 结尾的是目录，其余是普通文件。
    fn entry_block(name: &str, data: &[u8]) -> Vec<u8> {
        if name.ends_with('/') {
            header(name, b'5', 0).to_vec()
        } else {
            file_block(name, data)
        }
    }

    fn tar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut data = Vec::new();
        for (name, payload) in entries {
            data.extend(entry_block(name, payload));
        }
        data.extend(vec![0_u8; BLOCK * 2]);
        data
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn bzip2_bytes(data: &[u8]) -> Vec<u8> {
        use bzip2::Compression;
        use bzip2::write::BzEncoder;
        use std::io::Write as _;
        let mut encoder = BzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn xz_bytes(data: &[u8]) -> Vec<u8> {
        use lzma_rust2::{XzOptions, XzWriter};
        let mut writer = XzWriter::new(Vec::new(), XzOptions::default()).unwrap();
        writer.write_all(data).unwrap();
        writer.finish().unwrap()
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn lists_nested_entries_and_marks_directories() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[
            ("src/", b""),
            ("src/a.txt", b"hello"),
            ("src/空 文件.txt", b""),
            ("src/深层/b.bin", &[1, 2, 3]),
        ]);
        let archive = write(dir.path(), "a.tar.gz", &gzip_bytes(&data));
        let entries = list(&archive, Codec::Gzip).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["src/", "src/a.txt", "src/空 文件.txt", "src/深层/b.bin"]
        );
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].size, 5);
        assert_eq!(entries[3].method, "TAR");
    }

    #[test]
    fn extracts_nested_and_empty_files_without_leaving_a_tar() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[
            ("src/深层/b.bin", &[1, 2, 3, 4]),
            ("src/空.txt", b""),
            ("中文/名称.txt", "内容".as_bytes()),
        ]);
        let archive = write(dir.path(), "pack.tgz", &gzip_bytes(&data));
        let dest = dir.path().join("out");
        extract(
            &archive,
            Codec::Gzip,
            &dest,
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert_eq!(
            fs::read(dest.join("src/深层/b.bin")).unwrap(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(fs::read(dest.join("src/空.txt")).unwrap(), Vec::<u8>::new());
        assert_eq!(
            fs::read(dest.join("中文/名称.txt")).unwrap(),
            "内容".as_bytes()
        );
        let leftovers: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().to_string_lossy().to_string();
                name.ends_with(".tar").then_some(name)
            })
            .collect();
        assert!(leftovers.is_empty(), "不得留下中间 TAR: {leftovers:?}");
    }

    #[test]
    fn bzip2_and_xz_are_read_like_gzip() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("a.txt", b"x")]);
        for (name, codec, bytes) in [
            ("a.tbz", Codec::Bzip2, bzip2_bytes(&data)),
            ("a.tbz2", Codec::Bzip2, bzip2_bytes(&data)),
            ("a.txz", Codec::Xz, xz_bytes(&data)),
        ] {
            let archive = write(dir.path(), name, &bytes);
            let entries = list(&archive, codec).unwrap();
            assert_eq!(entries.len(), 1, "{name}");
            assert_eq!(entries[0].name, "a.txt", "{name}");
            let mut out = Vec::new();
            stream(&archive, codec, 0, &mut out).unwrap();
            assert_eq!(out, b"x", "{name}");
        }
    }

    #[test]
    fn rejects_a_payload_that_is_not_a_tar() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write(dir.path(), "plain.gz", &gzip_bytes(b"just text, no tar"));
        let error = format!("{:#}", list(&archive, Codec::Gzip).unwrap_err());
        assert!(error.contains("不是有效的 TAR"), "{error}");
        assert!(error.contains("按普通"), "{error}");
    }

    #[test]
    fn rejects_a_truncated_inner_tar() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("a.txt", &[7_u8; 2000])]);
        let cut = data.len() - 1200;
        let archive = write(dir.path(), "cut.tgz", &gzip_bytes(&data[..cut]));
        let error = list(&archive, Codec::Gzip).unwrap_err().to_string();
        assert!(error.contains("TAR"), "{error}");
    }

    #[test]
    fn rejects_links_and_device_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let mut link = header("link", b'2', 0);
        link[157..161].copy_from_slice(b"orig");
        reseal(&mut link);
        let mut data = link.to_vec();
        data.extend(vec![0_u8; BLOCK * 2]);
        let archive = write(dir.path(), "links.tgz", &gzip_bytes(&data));
        let error = list(&archive, Codec::Gzip).unwrap_err().to_string();
        assert!(error.contains("符号链接或硬链接"), "{error}");

        let mut data = header("dev", b'3', 0).to_vec();
        data.extend(vec![0_u8; BLOCK * 2]);
        let archive = write(dir.path(), "devs.tgz", &gzip_bytes(&data));
        let error = list(&archive, Codec::Gzip).unwrap_err().to_string();
        assert!(error.contains("设备节点"), "{error}");
    }

    #[test]
    fn rejects_unsafe_paths_and_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("../evil.txt", b"x")]);
        let archive = write(dir.path(), "evil.tgz", &gzip_bytes(&data));
        assert!(list(&archive, Codec::Gzip).is_err());

        let data = tar_bytes(&[("a.txt", b"x"), ("A.TXT", b"y")]);
        let archive = write(dir.path(), "dup.tgz", &gzip_bytes(&data));
        let error = list(&archive, Codec::Gzip).unwrap_err().to_string();
        assert!(error.contains("重复或大小写冲突"), "{error}");
    }

    #[test]
    fn low_capacity_rejects_before_any_output() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("a.bin", &[9_u8; 100])]);
        let archive = write(dir.path(), "tight.tgz", &gzip_bytes(&data));
        let dest = dir.path().join("out");
        let _available = override_available(10);
        let error = extract(
            &archive,
            Codec::Gzip,
            &dest,
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("可用空间不足"), "{error}");
        assert!(error.contains("最低需要 100 字节"), "{error}");
        assert!(!dest.exists(), "预检拒绝不得创建目标目录");
        assert!(archive.is_file(), "源包必须保留");
    }

    #[test]
    fn cancel_leaves_no_destination_and_keeps_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("a.bin", &[3_u8; 4096])]);
        let archive = write(dir.path(), "stop.tgz", &gzip_bytes(&data));
        let dest = dir.path().join("out");
        let cancel = AtomicBool::new(true);
        let error = extract(&archive, Codec::Gzip, &dest, &cancel, &|_, _, _| {})
            .unwrap_err()
            .to_string();
        assert!(error.contains("已取消"), "{error}");
        assert!(!dest.exists());
        assert!(archive.is_file());
    }

    #[test]
    fn selected_extracts_only_the_chosen_entries() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("a.txt", b"a"), ("b.txt", b"b"), ("c/d.txt", b"d")]);
        let archive = write(dir.path(), "pick.tgz", &gzip_bytes(&data));
        let entries = list(&archive, Codec::Gzip).unwrap();
        let dest = dir.path().join("out");
        selected(
            &archive,
            Codec::Gzip,
            &entries,
            &[1, 2],
            &dest,
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap();
        assert!(!dest.join("a.txt").exists());
        assert_eq!(fs::read(dest.join("b.txt")).unwrap(), b"b");
        assert_eq!(fs::read(dest.join("c/d.txt")).unwrap(), b"d");
    }

    #[test]
    fn refuses_to_overwrite_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let data = tar_bytes(&[("a.txt", b"a")]);
        let archive = write(dir.path(), "a.tgz", &gzip_bytes(&data));
        let dest = dir.path().join("out");
        fs::create_dir(&dest).unwrap();
        let error = extract(
            &archive,
            Codec::Gzip,
            &dest,
            &AtomicBool::new(false),
            &|_, _, _| {},
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("已存在"), "{error}");
    }
}
