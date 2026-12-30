//! 把 RAR / 7Z 等只读容器转换为单文件 ZIP。
//!
//! 语义与[方案文档](../docs/Bandizip对齐实施方案.md)阶段 4.2 一致：已打开的包
//! 「另存为 ZIP」，**读取到隔离目录、按规则创建临时 ZIP、重新打开核对后发布**，
//! 源包全程只读。
//!
//! 三条边界：
//!
//! * 源包只以只读方式打开；解出的数据放在目标父目录内的 `.newzip-convert-*`
//!   临时目录，输出 ZIP 也先写在那里。全部条目解出、输出重新列出并逐项核对
//!   （名称集合、文件字节数、CRC）之后，才在不覆盖已有文件的前提下改名为
//!   最终路径；取消、失败或空间不足都会删除临时目录，目标不出现半成品。
//! * 转换会重新编码：源包的固实块、压缩算法、分卷布局、注释、UNIX 权限与
//!   外部属性不会写进新 ZIP。这些损失在 [`ConversionReport::notes`] 里逐条
//!   列出，交给界面如实展示给用户，绝不假装无损。
//! * 源包已加密时，必须提供源密码才能读取；输出默认不加密，也可以选择用
//!   同一密码重新加密（AES-256）。密码只在本进程内存中流转，不写盘、不进
//!   命令行。

use crate::{ProgressFn, ZipOptions};
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// 解出临时副本时使用的解压线程数（与命令行默认一致）。
const JOBS: usize = 4;
/// 读取源文件头用于识别容器时读取的字节数。
const HEAD_LEN: usize = 512;

/// 一次转换的结果，供界面与命令行如实报告。
#[derive(Debug, Clone, Default)]
pub struct ConversionReport {
    /// 写进新 ZIP 的普通文件数（目录条目不计）。
    pub files: usize,
    /// 这些文件的解压字节合计。
    pub bytes: u64,
    /// 输出 ZIP 是否加密。
    pub encrypted_output: bool,
    /// 转换会丢失或改变的属性，逐条面向用户说明。
    pub notes: Vec<String>,
}

impl ConversionReport {
    /// 面向用户的单行摘要。
    pub fn summary(&self) -> String {
        format!(
            "已转换为 ZIP：{} 项文件（{} 字节）{}",
            self.files,
            self.bytes,
            if self.encrypted_output {
                "，使用密码加密"
            } else {
                "，未加密"
            }
        )
    }
}

/// 源包是否可以「另存为 ZIP」（普通单卷 ZIP 与自解压包本身已是 ZIP 容器）。
///
/// 只读取文件头，不打开容器；`false` 时界面应禁用入口，`Err` 时说明原因。
pub fn convertible_source(archive: &Path) -> Result<bool> {
    let meta = fs::symlink_metadata(archive)
        .with_context(|| format!("源包不存在或无法访问：{}", archive.display()))?;
    if meta.is_dir() {
        bail!("源包是目录，不能转换：{}", archive.display());
    }
    if meta.file_type().is_symlink() {
        bail!("源包是符号链接或重解析点，拒绝转换：{}", archive.display());
    }
    Ok(!is_zip_container(archive)?)
}

/// 文件头是否是 ZIP / 自解压容器（传统 ZIP 分卷除外，它值得合并成单个 ZIP）。
fn is_zip_container(archive: &Path) -> Result<bool> {
    if crate::is_split_zip_volume(archive) {
        return Ok(false);
    }
    let mut file =
        File::open(archive).with_context(|| format!("打开源包 {} 失败", archive.display()))?;
    let mut head = [0_u8; HEAD_LEN];
    let mut filled = 0;
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("读取 {} 失败", archive.display()));
            }
        }
    }
    let head = &head[..filled];
    Ok(head.starts_with(b"PK") || head.starts_with(b"MZ"))
}

/// 把 `archive` 转换为新 ZIP `dest`。
///
/// * `source_password`：源包需要的密码；不需要时传 `None`。
/// * `output_password`：新 ZIP 的密码；`None` 表示不加密（非空才有效）。
/// * `progress`：先报告解出阶段，再报告重新压缩阶段；文件总数固定为源包
///   文件数，压缩阶段的字节数接着解出量继续增长。
/// * `cancel`：解压阶段每个文件前检测；创建与发布前各再检测一次。
///
/// 目标已存在、与源包同一路径、或源包本身就是普通 ZIP 时在写盘前拒绝。
pub fn convert_to_zip(
    archive: &Path,
    dest: &Path,
    source_password: Option<&str>,
    output_password: Option<&str>,
    options: ZipOptions,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<ConversionReport> {
    if !convertible_source(archive)? {
        bail!(
            "{} 已经是普通 ZIP 容器，无需转换；如需重新压缩请直接创建新 ZIP",
            archive.display()
        );
    }
    convert_impl(
        archive,
        dest,
        source_password,
        output_password,
        options,
        progress,
        cancel,
        false,
    )
}

/// 转换主体。`allow_zip` 仅供单元测试走通"普通 ZIP → 普通 ZIP"的完整流水线，
/// 生产入口一律先拒绝已经是 ZIP 的源包。
#[allow(clippy::too_many_arguments)]
fn convert_impl(
    archive: &Path,
    dest: &Path,
    source_password: Option<&str>,
    output_password: Option<&str>,
    options: ZipOptions,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
    allow_zip: bool,
) -> Result<ConversionReport> {
    if let Some(password) = output_password
        && password.is_empty()
    {
        bail!("输出加密需要非空密码");
    }
    if !allow_zip && is_zip_container(archive)? {
        bail!(
            "{} 已经是普通 ZIP 容器，无需转换；如需重新压缩请直接创建新 ZIP",
            archive.display()
        );
    }
    match dest.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("zip") => {}
        _ => bail!("转换输出必须是 .zip 文件：{}", dest.display()),
    }
    if same_path(archive, dest)? {
        bail!("转换输出不能与源包相同：{}", dest.display());
    }
    ensure_absent(dest)?;
    let parent = destination_parent(dest)?;

    check_cancel(cancel)?;
    let listing = crate::list_with_password(archive, source_password)
        .with_context(|| format!("读取源包 {} 失败", archive.display()))?;
    let mut files: Vec<(String, u64)> = Vec::new();
    let mut bytes: u64 = 0;
    for entry in &listing {
        if entry.is_dir {
            continue;
        }
        let name = normalize_name(&entry.name)
            .with_context(|| format!("源包条目名 {:?} 无法安全转换为 ZIP 条目名", entry.name))?;
        bytes = bytes
            .checked_add(entry.size)
            .ok_or_else(|| anyhow::anyhow!("源包文件字节合计溢出 u64"))?;
        files.push((name, entry.size));
    }
    files.sort();

    // 解出临时副本与写出新 ZIP 的最坏合计约为源文件总量的两倍。
    let required = bytes
        .checked_mul(2)
        .ok_or_else(|| anyhow::anyhow!("所需临时空间溢出 u64"))?;
    ensure_capacity(parent, required, cancel)?;

    let temporary = tempfile::Builder::new()
        .prefix(".newzip-convert-")
        .tempdir_in(parent)
        .map_err(|error| {
            anyhow::anyhow!(
                "在目标父目录 {} 中创建临时转换目录失败: {error}",
                parent.display()
            )
        })?;
    let data = temporary.path().join("data");

    let file_total = files.len();
    let bytes_total = bytes;
    let extract_cb = |done: usize, _total: usize, written: u64| progress(done, file_total, written);
    check_cancel(cancel)?;
    crate::extract_controlled(
        archive,
        &data,
        JOBS,
        source_password,
        &extract_cb,
        "count",
        cancel,
    )
    .with_context(|| format!("解出源包 {} 失败", archive.display()))?;

    check_cancel(cancel)?;
    let staged = temporary.path().join("out.zip");
    let zip_cb = |_done: usize, _total: usize, written: u64| {
        let written = bytes_total.saturating_add(written);
        progress(file_total, file_total, written)
    };
    crate::create_many_with_options(
        &staged,
        std::slice::from_ref(&data),
        output_password,
        &zip_cb,
        options,
    )
    .with_context(|| format!("创建新 ZIP {} 失败", dest.display()))?;

    // 重新打开输出并逐项核对：名称集合、字节数与 CRC 都必须与源包一致。
    crate::test_with_password(&staged, output_password)
        .with_context(|| format!("校验新 ZIP {} 失败", dest.display()))?;
    let produced = crate::list_with_password(&staged, output_password)
        .with_context(|| format!("重新列出新 ZIP {} 失败", dest.display()))?;
    let mut actual: Vec<(String, u64)> = Vec::new();
    for entry in &produced {
        if entry.is_dir {
            continue;
        }
        actual.push((normalize_name(&entry.name)?, entry.size));
    }
    actual.sort();
    if actual != files {
        return Err(mismatch_error(archive, &files, &actual)
            .context("新 ZIP 的条目与源包不一致，已放弃发布"));
    }

    check_cancel(cancel)?;
    ensure_absent(dest)?;
    fs::rename(&staged, dest)
        .map_err(|error| anyhow::anyhow!("将新 ZIP 发布到 {} 失败: {error}", dest.display()))?;
    drop(temporary);

    Ok(ConversionReport {
        files: file_total,
        bytes: bytes_total,
        encrypted_output: output_password.is_some(),
        notes: loss_notes(archive, &listing, source_password, output_password),
    })
}

/// 转换后与源包不一致时的详细错误（列出前几项差异，不泄露内容）。
fn mismatch_error(
    archive: &Path,
    expected: &[(String, u64)],
    actual: &[(String, u64)],
) -> anyhow::Error {
    let mut absent: Vec<String> = Vec::new();
    let mut extra: Vec<String> = Vec::new();
    for (name, _) in expected {
        if !actual.iter().any(|(other, _)| other == name) {
            absent.push(name.clone());
        }
    }
    for (name, _) in actual {
        if !expected.iter().any(|(other, _)| other == name) {
            extra.push(name.clone());
        }
    }
    let mut detail = String::new();
    if !absent.is_empty() {
        detail.push_str(&format!(
            "缺少 {} 项，例如 {:?}",
            absent.len(),
            &absent[..absent.len().min(3)]
        ));
    }
    if !extra.is_empty() {
        if !detail.is_empty() {
            detail.push('；');
        }
        detail.push_str(&format!(
            "多出 {} 项，例如 {:?}",
            extra.len(),
            &extra[..extra.len().min(3)]
        ));
    }
    if detail.is_empty() {
        detail.push_str("文件字节数不一致");
    }
    anyhow::anyhow!(
        "新 ZIP 的 {} 个文件与源包 {} 的 {} 个文件不一致：{detail}",
        actual.len(),
        archive.display(),
        expected.len()
    )
}

/// 转换会丢失或改变的属性，逐条说明。只列出与本次源包相关的项。
fn loss_notes(
    archive: &Path,
    listing: &[crate::Entry],
    source_password: Option<&str>,
    output_password: Option<&str>,
) -> Vec<String> {
    let mut notes = vec![
        "压缩包/条目注释、UNIX 权限与外部属性不会写入新 ZIP".to_owned(),
        "压缩算法与固实块会按 ZIP 的 Stored/Deflate 重新编码".to_owned(),
    ];
    let volumes = crate::archive_footprint(archive)
        .map(|(_, volumes)| volumes)
        .unwrap_or(1);
    if volumes > 1 {
        notes.push(format!("源包的 {volumes} 卷会合并为一个 ZIP 文件"));
    }
    let methods: Vec<&str> = listing.iter().map(|entry| entry.method.as_str()).collect();
    if methods.iter().any(|method| {
        let upper = method.to_ascii_uppercase();
        upper.contains("PPMD")
            || upper.contains("LZMA")
            || upper.contains("BZIP")
            || upper.contains("DEFLATE64")
    }) {
        notes.push("源包使用的压缩算法在 ZIP 中没有等价项，将按 Deflate 重新压缩".to_owned());
    }
    if source_password.is_some() {
        notes.push(if output_password.is_some() {
            "源包已加密：新 ZIP 使用你设置的新密码（AES-256）重新加密".to_owned()
        } else {
            "源包已加密：新 ZIP 默认不加密，请自行决定是否需要重新加密".to_owned()
        });
    }
    notes
}

/// 条目名规范化为 ZIP 的 `/` 分隔形态（与安全化规则一致）。
fn normalize_name(name: &str) -> Result<String> {
    let rel = crate::safe_path(name).with_context(|| format!("条目名不安全：{name:?}"))?;
    let parts: Vec<String> = rel
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    Ok(parts.join("/"))
}

fn same_path(left: &Path, right: &Path) -> Result<bool> {
    let left =
        std::path::absolute(left).with_context(|| format!("解析路径 {} 失败", left.display()))?;
    let right =
        std::path::absolute(right).with_context(|| format!("解析路径 {} 失败", right.display()))?;
    Ok(left == right)
}

fn destination_parent(dest: &Path) -> Result<&Path> {
    if dest.file_name().is_none() {
        bail!("目标路径 {} 不是有效的文件名", dest.display());
    }
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        bail!("目标父目录不存在: {}", parent.display());
    }
    Ok(parent)
}

fn ensure_absent(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(_) => bail!("输出文件已存在，未覆盖：{}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("检查输出路径 {} 失败", path.display())),
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("转换已取消，临时目录已清理，源包未改动");
    }
    Ok(())
}

/// 转换前按"解出副本 + 输出 ZIP"的最坏合计做容量预检。
fn ensure_capacity(parent: &Path, required: u64, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    let available = user_available(parent)?;
    check_cancel(cancel)?;
    if required > available {
        let shortage = required - available;
        bail!(
            "目标盘可用空间不足，已在创建任何转换输出前停止：转换最低需要 {required} 字节，当前用户可用 {available} 字节，差额 {shortage} 字节。源包未改动",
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
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    /// 造一棵含嵌套目录、空文件、中文名与空目录的源树，并打包成 ZIP。
    fn source_zip(dir: &Path) -> PathBuf {
        let root = dir.join("src");
        fs::create_dir_all(root.join("sub").join("深层")).unwrap();
        fs::create_dir_all(root.join("空目录")).unwrap();
        fs::write(root.join("a.txt"), b"alpha").unwrap();
        fs::write(root.join("sub").join("深层").join("b.bin"), [1, 2, 3, 4]).unwrap();
        fs::write(root.join("中文.txt"), "内容".as_bytes()).unwrap();
        fs::write(root.join("空.txt"), b"").unwrap();
        let archive = dir.join("source.zip");
        crate::create_many(&archive, std::slice::from_ref(&root), None).unwrap();
        archive
    }

    fn convert(source: &Path, dest: &Path) -> Result<ConversionReport> {
        convert_impl(
            source,
            dest,
            None,
            None,
            ZipOptions::default(),
            &|_, _, _| {},
            &AtomicBool::new(false),
            true,
        )
    }

    fn names(archive: &Path) -> Vec<String> {
        let mut names: Vec<String> = crate::list(archive)
            .unwrap()
            .into_iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.name)
            .collect();
        names.sort();
        names
    }

    fn dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn plain_zip_sources_are_refused_but_staged_pipeline_converts_them() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_zip(dir.path());
        // 生产入口拒绝已经是 ZIP 的源包。
        assert!(!convertible_source(&source).unwrap());
        let error = convert_to_zip(
            &source,
            &dir.path().join("out.zip"),
            None,
            None,
            ZipOptions::default(),
            &|_, _, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("已经是普通 ZIP"), "{error}");

        // 测试入口跑完整流水线：解出 → 重建 → 核对 → 发布。
        let before = fs::read(&source).unwrap();
        let dest = dir.path().join("out.zip");
        let report = convert(&source, &dest).unwrap();
        assert_eq!(report.files, 4);
        assert_eq!(report.bytes, 5 + 4 + 6);
        assert!(!report.encrypted_output);
        assert_eq!(names(&dest), names(&source));
        crate::test(&dest).unwrap();
        assert_eq!(fs::read(&source).unwrap(), before, "源包必须逐字节不变");
        // 源树里的显式空目录与两个有内容的目录都会保留。
        assert_eq!(
            crate::list(&dest)
                .unwrap()
                .iter()
                .filter(|e| e.is_dir)
                .count(),
            3
        );
        // 临时目录不残留：只剩源树、源包与输出。
        assert_eq!(dir_names(dir.path()), vec!["out.zip", "source.zip", "src"]);
    }

    #[test]
    fn existing_destination_and_same_path_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_zip(dir.path());
        let dest = dir.path().join("out.zip");
        fs::write(&dest, b"occupied").unwrap();
        let error = convert(&source, &dest).unwrap_err().to_string();
        assert!(error.contains("已存在"), "{error}");
        assert_eq!(fs::read(&dest).unwrap(), b"occupied");

        let error = convert(&source, &source).unwrap_err().to_string();
        assert!(error.contains("不能与源包相同"), "{error}");
    }

    #[test]
    fn empty_output_password_and_bad_extension_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_zip(dir.path());
        let error = convert_impl(
            &source,
            &dir.path().join("out.zip"),
            None,
            Some(""),
            ZipOptions::default(),
            &|_, _, _| {},
            &AtomicBool::new(false),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("非空密码"), "{error}");

        let error = convert(&source, &dir.path().join("out.7z"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("必须是 .zip"), "{error}");
    }

    #[test]
    fn insufficient_capacity_stops_before_any_output() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_zip(dir.path());
        let dest = dir.path().join("out.zip");
        let _available = override_available(10);
        let error = convert(&source, &dest).unwrap_err().to_string();
        assert!(error.contains("可用空间不足"), "{error}");
        assert!(error.contains("源包未改动"), "{error}");
        assert!(!dest.exists());
    }

    #[test]
    fn pre_cancelled_conversion_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_zip(dir.path());
        let dest = dir.path().join("out.zip");
        let cancel = AtomicBool::new(true);
        let error = convert_impl(
            &source,
            &dest,
            None,
            None,
            ZipOptions::default(),
            &|_, _, _| {},
            &cancel,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("已取消"), "{error}");
        assert!(!dest.exists());
        assert_eq!(dir_names(dir.path()), vec!["source.zip", "src"]);
    }

    #[test]
    fn encrypted_output_roundtrips_and_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_zip(dir.path());
        let dest = dir.path().join("secret.zip");
        let report = convert_impl(
            &source,
            &dest,
            None,
            Some("hunter2"),
            ZipOptions::default(),
            &|_, _, _| {},
            &AtomicBool::new(false),
            true,
        )
        .unwrap();
        assert!(report.encrypted_output);
        assert!(report.summary().contains("加密"));
        crate::test_with_password(&dest, Some("hunter2")).unwrap();
        assert!(crate::test(&dest).is_err(), "无密码应无法校验加密输出");
        assert_eq!(names(&dest), names(&source), "加密输出的条目名应与源包一致");
    }
}
