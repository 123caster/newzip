//! GZIP/BZIP2/XZ single-stream support and NewZip 0.4 split-volume input.
//!
//! Single-stream files are decompressed by the bundled `7z.exe` next to the
//! running executable, never through `PATH` or a shell.  The type is always
//! given explicitly (`-tgzip`, `-tbzip2`, `-txz`), data is read through `-so`,
//! stdin is null, and the process is started without a console window.  Output
//! is bounded by [`MAX_STREAM_SIZE`], names are derived from a validated
//! `file_stem`, and extraction is staged next to the destination and published
//! with one rename.
//!
//! Which extensions are owned is decided by `StreamKind::from_extension` and
//! must match what the GUI offers: `.bz2` and `.bzip2` are the same gzip-style
//! stream, `.gz`/`.gzip`, `.tgz`, `.tbz`/`.tbz2`, `.xz` and `.txz` likewise.
//!
//! Multi-volume input (`.7z.001`, `.zip.001`, `.001`) is checked for a
//! contiguous numeric sequence, copied into a restricted temporary file with
//! link/reparse-point checks, checked against its container signature and exact
//! end, and then handed to the regular library entry points.  It is never
//! dispatched recursively through this module.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use tempfile::Builder;

/// Maximum decompressed bytes accepted from one single-stream archive (512 GiB).
const MAX_STREAM_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// Maximum number of split volumes accepted for one archive.
const MAX_VOLUMES: usize = 10_000;
/// Maximum combined size of split volumes copied into the temporary archive.
const MAX_MERGED_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// How much of the engine's diagnostic output is kept for error messages.
const MAX_DIAGNOSTIC: usize = 64 * 1024;
/// Buffer size used while streaming data.
const READ_BUF: usize = 64 * 1024;
/// Largest possible ZIP end-of-central-directory search window.
const ZIP_TAIL: usize = 22 + u16::MAX as usize;
/// 7z signature: `7z¼¯'␜`.
const SEVENZ_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
/// `FILE_ATTRIBUTE_REPARSE_POINT`.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
/// `FILE_FLAG_OPEN_REPARSE_POINT`, used to avoid following a link when opening.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// `CREATE_NO_WINDOW` from the Windows process creation flags.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamKind {
    Gzip,
    GzipTar,
    Bzip2,
    Bzip2Tar,
    Xz,
    XzTar,
}

impl StreamKind {
    fn from_path(path: &Path) -> Option<Self> {
        Self::from_extension(path.extension()?.to_str()?)
    }

    fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "gz" | "gzip" => Some(Self::Gzip),
            "tgz" => Some(Self::GzipTar),
            "bz2" | "bzip2" => Some(Self::Bzip2),
            "tbz" | "tbz2" => Some(Self::Bzip2Tar),
            "xz" => Some(Self::Xz),
            "txz" => Some(Self::XzTar),
            _ => None,
        }
    }

    fn seven_type(self) -> &'static str {
        match self {
            Self::Gzip | Self::GzipTar => "gzip",
            Self::Bzip2 | Self::Bzip2Tar => "bzip2",
            Self::Xz | Self::XzTar => "xz",
        }
    }

    fn method(self) -> &'static str {
        match self {
            Self::Gzip | Self::GzipTar => "GZip",
            Self::Bzip2 | Self::Bzip2Tar => "BZip2",
            Self::Xz | Self::XzTar => "XZ",
        }
    }

    fn restores_tar(self) -> bool {
        matches!(self, Self::GzipTar | Self::Bzip2Tar | Self::XzTar)
    }
}

/// Whether this module owns the path, judged only by its extension.
///
/// Only `.001` starts a split set; `.7z.002` and friends are continuation
/// volumes and are not separate entry points.
pub(crate) fn handles(path: &Path) -> bool {
    is_volume(path) || StreamKind::from_path(path).is_some()
}

fn is_volume(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("001"))
}

fn stream_kind(path: &Path) -> Result<StreamKind> {
    StreamKind::from_path(path)
        .ok_or_else(|| anyhow!("不是受支持的单流 gzip/bzip2/xz 文件: {}", path.display()))
}

/// Safe output name from the archive's file stem; `.tgz`, `.tbz`, `.tbz2` and
/// `.txz` get their original `.tar` extension back.
fn output_name(path: &Path, kind: StreamKind) -> Result<String> {
    let stem = path
        .file_stem()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("压缩文件名没有可用的 UTF-8 file_stem: {}", path.display()))?;
    let safe = crate::safe_path(stem)
        .with_context(|| format!("拒绝不安全的解出文件名 {stem:?}（{}）", path.display()))?;
    if safe.components().count() != 1 {
        bail!("解出文件名必须为单层文件名: {stem:?}");
    }
    let mut name = safe
        .to_str()
        .ok_or_else(|| anyhow!("安全化后的文件名不是 UTF-8: {}", safe.display()))?
        .to_owned();
    if kind.restores_tar() && !name.to_ascii_lowercase().ends_with(".tar") {
        name.push_str(".tar");
    }
    Ok(name)
}

struct Engine {
    dir: PathBuf,
    exe: PathBuf,
}

impl Engine {
    fn command(&self, kind: StreamKind, archive: &Path) -> Command {
        let mut command = Command::new(&self.exe);
        command
            .current_dir(&self.dir)
            .arg("x")
            .arg(format!("-t{}", kind.seven_type()))
            .arg("-sccUTF-8")
            .arg("-bd")
            .arg("-y")
            // An empty password suppresses prompts; single-stream formats have
            // no password support in this module.
            .arg("-p")
            .arg("-so")
            .arg("-bb0")
            .arg("-r-")
            .arg("-spd")
            .arg("--")
            .arg(archive)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
    }
}

fn engine() -> Result<Engine> {
    let current = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let dir = current
        .parent()
        .ok_or_else(|| anyhow!("当前可执行文件 {} 没有父目录", current.display()))?;
    let exe = dir.join("7z.exe");
    let dll = dir.join("7z.dll");
    for (path, name) in [(&exe, "7z.exe"), (&dll, "7z.dll")] {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => bail!("随包 7z 引擎路径 {} 不是普通文件", path.display()),
            Err(error) => bail!(
                "缺少随包官方 7z 引擎 {name}（期望与 {} 位于同一目录）: {error}；不会从 PATH 搜索",
                current.display()
            ),
        }
    }
    Ok(Engine {
        dir: dir.to_path_buf(),
        exe,
    })
}

fn spawn_capture<R>(mut stream: R, cap: usize) -> JoinHandle<io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            let read = stream.read(&mut buffer)?;
            if read == 0 {
                return Ok(kept);
            }
            let room = cap.saturating_sub(kept.len());
            if room > 0 {
                kept.extend_from_slice(&buffer[..read.min(room)]);
            }
        }
    })
}

fn join_capture(task: JoinHandle<io::Result<Vec<u8>>>) -> Result<Vec<u8>> {
    task.join()
        .map_err(|_| anyhow!("读取 7z 诊断输出的线程崩溃"))?
        .context("读取 7z 诊断输出失败")
}

fn diagnostic(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

fn pump(reader: &mut impl Read, out: &mut dyn Write, cap: u64) -> Result<u64> {
    let mut buffer = vec![0_u8; READ_BUF];
    let mut total = 0_u64;
    loop {
        let read = reader.read(&mut buffer).context("读取 7z 解压流失败")?;
        if read == 0 {
            return Ok(total);
        }
        let additional = u64::try_from(read).map_err(|_| anyhow!("单次读取长度超出 u64 范围"))?;
        total = total
            .checked_add(additional)
            .ok_or_else(|| anyhow!("解压输出大小溢出 u64"))?;
        if total > cap {
            bail!("单流解压输出超过上限 {cap} 字节");
        }
        out.write_all(&buffer[..read]).context("写入解压数据失败")?;
    }
}

fn run_stream(archive: &Path, kind: StreamKind, out: &mut dyn Write) -> Result<u64> {
    let engine = engine()?;
    let absolute = std::path::absolute(archive)
        .with_context(|| format!("无法将压缩包路径解析为绝对路径: {}", archive.display()))?;
    let mut child = engine
        .command(kind, &absolute)
        .spawn()
        .with_context(|| format!("启动 7z x -so 失败: {}", archive.display()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z x 标准输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z x 标准错误"))?;
    let stderr_task = spawn_capture(stderr, MAX_DIAGNOSTIC);

    let result = {
        let mut reader = BufReader::with_capacity(READ_BUF, stdout);
        pump(&mut reader, out, MAX_STREAM_SIZE)
    };

    if result.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .with_context(|| format!("等待 7z x 退出失败: {}", archive.display()))?;
    let stderr = join_capture(stderr_task)?;
    let detail = diagnostic(&stderr);

    match result {
        Ok(total) if status.success() => Ok(total),
        Ok(_) => bail!(
            "7z -t{} 解压 {} 失败（退出码 {:?}）: {}",
            kind.seven_type(),
            archive.display(),
            status.code(),
            if detail.is_empty() {
                "(无诊断输出)"
            } else {
                detail.as_str()
            }
        ),
        Err(error) => {
            if detail.is_empty() {
                Err(error)
            } else {
                Err(error.context(format!("7z 诊断: {detail}")))
            }
        }
    }
}

/// Lists the single entry of a gzip/bzip2/xz stream, or the entries of a
/// merged split archive.
pub(crate) fn list(path: &Path, password: Option<&str>) -> Result<Vec<crate::Entry>> {
    if is_volume(path) {
        return with_merged(path, |merged| crate::list_with_password(merged, password));
    }

    let kind = stream_kind(path)?;
    let name = output_name(path, kind)?;
    let mut sink = io::sink();
    let size = run_stream(path, kind, &mut sink)?;
    let compressed_size = fs::metadata(path)
        .with_context(|| format!("读取 {} 的元数据失败", path.display()))?
        .len();
    Ok(vec![crate::Entry {
        name,
        size,
        compressed_size,
        method: kind.method().to_owned(),
        is_dir: false,
    }])
}

/// Verifies a single stream by draining it, or a split archive by merging and
/// delegating to the regular verifier.
pub(crate) fn test(path: &Path, password: Option<&str>) -> Result<()> {
    if is_volume(path) {
        return with_merged(path, |merged| crate::test_with_password(merged, password));
    }
    let kind = stream_kind(path)?;
    let mut sink = io::sink();
    run_stream(path, kind, &mut sink)?;
    Ok(())
}

/// Extracts the one stream entry, or all entries of a merged split archive.
pub(crate) fn extract(path: &Path, dest: &Path, password: Option<&str>) -> Result<()> {
    if is_volume(path) {
        return with_merged(path, |merged| {
            crate::extract_with_password(merged, dest, 4, password)
        });
    }

    let kind = stream_kind(path)?;
    let name = output_name(path, kind)?;
    let parent = destination_parent(dest)?;
    ensure_absent(dest)?;

    let temporary = Builder::new()
        .prefix(".newzip-other-")
        .tempdir_in(parent)
        .with_context(|| format!("在目标父目录 {} 中创建临时解压目录失败", parent.display()))?;
    let stage = temporary.path().join("data");
    fs::create_dir(&stage).with_context(|| format!("创建临时解压目录失败: {}", stage.display()))?;

    let target = stage.join(name.as_str());
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .with_context(|| format!("创建解压文件失败: {}", target.display()))?;
    let mut writer = BufWriter::new(file);
    run_stream(path, kind, &mut writer).with_context(|| format!("解压 {} 失败", path.display()))?;
    writer
        .flush()
        .with_context(|| format!("写入解压文件失败: {}", target.display()))?;
    drop(writer);

    // Re-check immediately before the rename; on Windows the rename itself is
    // also atomic and fails rather than replacing an existing destination.
    ensure_absent(dest)?;
    fs::rename(&stage, dest)
        .with_context(|| format!("将临时解压目录原子重命名为 {} 失败", dest.display()))?;
    Ok(())
}

/// Streams entry `index`; a single-stream archive holds exactly index 0.
pub(crate) fn stream(
    path: &Path,
    index: usize,
    password: Option<&str>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    if is_volume(path) {
        return with_merged(path, |merged| {
            crate::stream_entry(merged, index, password, out)
        });
    }

    let kind = stream_kind(path)?;
    if index != 0 {
        bail!(
            "条目索引 {index} 越界，单流文件 {} 只有一个条目",
            path.display()
        );
    }
    // Validate the derived name even though only data is streamed.
    output_name(path, kind)?;
    run_stream(path, kind, out)?;
    Ok(())
}

/// Extracts only the selected entries; a single-stream archive has one entry.
pub(crate) fn selected(
    path: &Path,
    expected: &[crate::Entry],
    indices: &[usize],
    dest: &Path,
    password: Option<&str>,
) -> Result<()> {
    if is_volume(path) {
        return with_merged(path, |merged| {
            crate::extract_selected(merged, expected, indices, dest, password)
        });
    }

    let current = list(path, password)?;
    crate::extract::verify_snapshot(&current, expected, path)?;
    let selected = crate::extract::selected_indices(indices, current.len(), path)?;
    if selected.len() != 1 || selected[0] != 0 {
        bail!(
            "单流文件 {} 只有一个条目，无法按索引 {indices:?} 选择",
            path.display()
        );
    }
    extract(path, dest, password)
}

fn destination_parent(dest: &Path) -> Result<&Path> {
    if dest
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("目标路径 {} 不能包含 '..' 路径段", dest.display());
    }
    if dest.file_name().is_none() {
        bail!("目标路径 {} 不是有效的目录名", dest.display());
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
    match fs::symlink_metadata(path) {
        Ok(_) => bail!("目标已存在，拒绝覆盖: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("检查目标路径失败: {}", path.display())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    Seven,
    Zip,
}

impl Container {
    fn from_head(head: &[u8]) -> Option<Self> {
        if head.starts_with(&SEVENZ_SIGNATURE) {
            return Some(Self::Seven);
        }
        if head.starts_with(b"PK\x03\x04")
            || head.starts_with(b"PK\x05\x06")
            || head.starts_with(b"PK\x06\x06")
            || head.starts_with(b"PK\x07\x08")
        {
            return Some(Self::Zip);
        }
        None
    }

    fn hint(path: &Path) -> Option<Self> {
        let stem = path.file_stem()?;
        let extension = Path::new(stem).extension()?.to_str()?;
        if extension.eq_ignore_ascii_case("7z") {
            Some(Self::Seven)
        } else if extension.eq_ignore_ascii_case("zip") {
            Some(Self::Zip)
        } else {
            None
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Seven => "7z",
            Self::Zip => "zip",
        }
    }
}

fn with_merged<T>(first: &Path, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let workspace = Builder::new()
        .prefix(".newzip-volume-")
        .tempdir()
        .context("创建分卷临时工作目录失败")?;
    let merged = merge_volumes(first, workspace.path())?;
    f(&merged)
}

fn reject_linkish(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        bail!("分卷路径是符号链接，拒绝跟随: {}", path.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!("分卷路径是重解析点，拒绝跟随: {}", path.display());
        }
    }
    Ok(())
}

fn regular_metadata(path: &Path) -> Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("读取分卷元数据失败: {}", path.display()))?;
    reject_linkish(path, &metadata)?;
    if !metadata.is_file() {
        bail!("分卷路径不是普通文件: {}", path.display());
    }
    Ok(metadata)
}

fn open_regular(path: &Path) -> Result<File> {
    regular_metadata(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .with_context(|| format!("打开分卷失败: {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("读取已打开分卷的元数据失败: {}", path.display()))?;
    reject_linkish(path, &metadata)?;
    if !metadata.is_file() {
        bail!("已打开的分卷不是普通文件: {}", path.display());
    }
    Ok(file)
}

fn read_prefix(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let file = open_regular(path)?;
    let mut head = Vec::with_capacity(cap.min(32));
    let limit = u64::try_from(cap).unwrap_or(u64::MAX);
    file.take(limit)
        .read_to_end(&mut head)
        .with_context(|| format!("读取文件头失败: {}", path.display()))?;
    Ok(head)
}

/// Validates the numeric sequence and returns the contiguous volume paths.
fn volume_paths(first: &Path) -> Result<Vec<PathBuf>> {
    if !is_volume(first) {
        bail!("分卷入口必须以 .001 结尾: {}", first.display());
    }
    regular_metadata(first)?;
    let base = first
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|base| !base.is_empty())
        .ok_or_else(|| anyhow!("分卷入口缺少可用的 UTF-8 基名: {}", first.display()))?;
    let parent = first
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let prefix = format!("{}.", base.to_ascii_lowercase());
    let mut volumes: Vec<(u64, PathBuf)> = Vec::new();

    for entry in
        fs::read_dir(parent).with_context(|| format!("读取分卷目录失败: {}", parent.display()))?
    {
        let entry = entry.with_context(|| format!("读取分卷目录项失败: {}", parent.display()))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let lowered = name.to_ascii_lowercase();
        let Some(suffix) = lowered.strip_prefix(&prefix) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let index = suffix
            .parse::<u64>()
            .with_context(|| format!("分卷序号超出范围: {name}"))?;
        let canonical = format!("{index:03}");
        if canonical != suffix {
            bail!("分卷文件名序号不规范: {name}（应为 .{canonical}）");
        }
        let path = entry.path();
        regular_metadata(&path)?;
        if volumes.len() >= MAX_VOLUMES {
            bail!("分卷数量超过上限 {MAX_VOLUMES}: {}", first.display());
        }
        volumes.push((index, path));
    }

    if volumes.is_empty() {
        bail!("未找到分卷文件: {}", first.display());
    }
    volumes.sort_by_key(|(index, _)| *index);
    for (offset, (index, _)) in volumes.iter().enumerate() {
        let expected = u64::try_from(offset + 1).unwrap_or(u64::MAX);
        if *index != expected {
            bail!("分卷不连续或重复，缺少 .{expected:03}: {}", first.display());
        }
    }
    Ok(volumes.into_iter().map(|(_, path)| path).collect())
}

/// 汇总一套数字分卷（`.001`/`.002` …）的物理占用：总字节与卷数。
///
/// 复用 [`volume_paths`] 的连续性、编号规范与普通文件校验（符号链接与重解析
/// 点在 `regular_metadata` 里就被拒绝），只累加元数据长度：既不合并分卷，也不
/// 读取卷内容，长度相加一律 `checked_add`，溢出直接报错。不是 `.001` 形态时
/// 返回 `Ok(None)`，由调用方按普通单文件处理。
pub(crate) fn volume_footprint(first: &Path) -> Result<Option<(u64, usize)>> {
    if !is_volume(first) {
        return Ok(None);
    }
    let volumes = volume_paths(first)?;
    let mut total = 0_u64;
    for volume in &volumes {
        let length = regular_metadata(volume)?.len();
        total = total
            .checked_add(length)
            .ok_or_else(|| anyhow!("分卷总字节数溢出 u64"))?;
    }
    Ok(Some((total, volumes.len())))
}

fn merge_volumes(first: &Path, workspace: &Path) -> Result<PathBuf> {
    let volumes = volume_paths(first)?;
    let head = read_prefix(first, 8)?;
    let container = Container::from_head(&head)
        .ok_or_else(|| anyhow!("分卷签名不是 7z 或 ZIP: {}", first.display()))?;
    if let Some(hint) = Container::hint(first)
        && hint != container
    {
        bail!(
            "分卷扩展名与签名不一致（扩展名暗示 {:?}，实际 {:?}）: {}",
            hint,
            container,
            first.display()
        );
    }

    let merged = workspace.join(format!("merged.{}", container.extension()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&merged)
        .with_context(|| format!("创建临时合并文件失败: {}", merged.display()))?;
    let mut total = 0_u64;
    for volume in &volumes {
        let mut input = open_regular(volume)?;
        let length = input
            .metadata()
            .with_context(|| format!("读取分卷大小失败: {}", volume.display()))?
            .len();
        if length == 0 {
            bail!("分卷为空（可能是多余卷或已损坏）: {}", volume.display());
        }
        total = total
            .checked_add(length)
            .ok_or_else(|| anyhow!("分卷总大小溢出 u64"))?;
        if total > MAX_MERGED_SIZE {
            bail!("分卷总大小超过 {MAX_MERGED_SIZE} 字节上限");
        }
        let copied = io::copy(&mut input, &mut output)
            .with_context(|| format!("合并分卷失败: {}", volume.display()))?;
        if copied != length {
            bail!("分卷在读取时长度发生变化: {}", volume.display());
        }
    }
    output
        .flush()
        .with_context(|| format!("刷新临时合并文件失败: {}", merged.display()))?;
    drop(output);

    let merged_head = read_prefix(&merged, 8)?;
    if Container::from_head(&merged_head) != Some(container) {
        bail!("合并后的文件签名与首卷不一致: {}", merged.display());
    }
    validate_merged_end(&merged, container)?;
    Ok(merged)
}

fn validate_merged_end(path: &Path, container: Container) -> Result<()> {
    let length = regular_metadata(path)?.len();
    match container {
        Container::Seven => validate_seven_end(path, length),
        Container::Zip => validate_zip_end(path, length),
    }
}

/// A 7z start header declares the exact logical archive length.  Anything after
/// that is an extra volume or trailing garbage; anything before is a missing
/// volume or truncation.
fn validate_seven_end(path: &Path, length: u64) -> Result<()> {
    let mut file = open_regular(path)?;
    let mut header = [0_u8; 32];
    file.read_exact(&mut header)
        .with_context(|| format!("读取合并后 7z 头失败: {}", path.display()))?;
    if !header.starts_with(&SEVENZ_SIGNATURE) {
        bail!("合并后的文件不是 7z: {}", path.display());
    }
    let next_offset = u64::from_le_bytes(
        header[12..20]
            .try_into()
            .expect("32-byte 7z header contains offset"),
    );
    let next_size = u64::from_le_bytes(
        header[20..28]
            .try_into()
            .expect("32-byte 7z header contains size"),
    );
    let expected = 32_u64
        .checked_add(next_offset)
        .and_then(|value| value.checked_add(next_size))
        .ok_or_else(|| anyhow!("7z 头中的归档长度溢出"))?;
    match expected.cmp(&length) {
        std::cmp::Ordering::Greater => bail!(
            "合并后的 7z 缺少数据（可能缺卷或损坏）：预期 {expected} 字节，实际 {length} 字节"
        ),
        std::cmp::Ordering::Less => {
            bail!("合并后的 7z 含多余卷或尾部数据：预期 {expected} 字节，实际 {length} 字节")
        }
        std::cmp::Ordering::Equal => Ok(()),
    }
}

/// The ZIP end record must end exactly at EOF.  This catches a missing last
/// volume, a truncated tail, and extra bytes appended by an extra volume.
fn validate_zip_end(path: &Path, length: u64) -> Result<()> {
    if length < 22 {
        bail!("合并后的 ZIP 小于最小结尾记录: {}", path.display());
    }
    let mut file = open_regular(path)?;
    let tail_limit = u64::try_from(ZIP_TAIL).unwrap_or(u64::MAX);
    let tail_len = usize::try_from(length.min(tail_limit))
        .map_err(|_| anyhow!("ZIP 尾部搜索窗口超出本机内存范围"))?;
    let tail_len_u64 = u64::try_from(tail_len).map_err(|_| anyhow!("ZIP 尾部长度溢出"))?;
    let base = length - tail_len_u64;
    let mut tail = vec![0_u8; tail_len];
    file.seek(SeekFrom::Start(base))
        .with_context(|| format!("定位合并后 ZIP 尾部失败: {}", path.display()))?;
    file.read_exact(&mut tail)
        .with_context(|| format!("读取合并后 ZIP 尾部失败: {}", path.display()))?;

    for start in (0..=tail_len - 22).rev() {
        if &tail[start..start + 4] != b"PK\x05\x06" {
            continue;
        }
        let comment = u16::from_le_bytes([tail[start + 20], tail[start + 21]]);
        let end = base
            + u64::try_from(start).map_err(|_| anyhow!("ZIP 结尾位置溢出"))?
            + 22
            + u64::from(comment);
        if end == length {
            return Ok(());
        }
    }
    bail!(
        "合并后的 ZIP 结尾不完整或含多余卷数据（可能缺卷、损坏或多卷）: {}",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn seven_bytes(extra: usize) -> Vec<u8> {
        // Minimal start header whose logical length is 32 + 2 + 2 = 36.
        let mut data = vec![0_u8; 36 + extra];
        data[..6].copy_from_slice(&SEVENZ_SIGNATURE);
        data[12..20].copy_from_slice(&2_u64.to_le_bytes());
        data[20..28].copy_from_slice(&2_u64.to_le_bytes());
        data
    }

    fn split(dir: &Path, base: &str, data: &[u8], cut: usize) -> PathBuf {
        let first = write_file(dir, &format!("{base}.001"), &data[..cut]);
        write_file(dir, &format!("{base}.002"), &data[cut..]);
        first
    }

    #[test]
    fn handles_single_streams_and_only_the_first_volume() {
        for path in [
            "a.gz",
            "a.GZ",
            "a.gzip",
            "a.tgz",
            "a.bz2",
            "a.bzip2",
            "a.BZIP2",
            "a.tar.bzip2",
            "a.tbz",
            "a.tbz2",
            "a.xz",
            "a.txz",
            "a.7z.001",
            "a.zip.001",
            "a.001",
        ] {
            assert!(handles(Path::new(path)), "should handle {path}");
        }
        for path in [
            "a.zip",
            "a.tar",
            "a.7z",
            "a.7z.002",
            "a.zip.000",
            "a.gz.002",
            "a.tbz3",
            "a.7z.0001",
        ] {
            assert!(!handles(Path::new(path)), "should not handle {path}");
        }
    }

    #[test]
    fn derives_safe_names_and_restores_tar_suffix() {
        assert_eq!(
            output_name(Path::new("x/photo.TGZ"), StreamKind::GzipTar).unwrap(),
            "photo.tar"
        );
        assert_eq!(
            output_name(Path::new("x/photo.tar.gz"), StreamKind::Gzip).unwrap(),
            "photo.tar"
        );
        assert_eq!(
            output_name(Path::new("x/photo.gz"), StreamKind::Gzip).unwrap(),
            "photo"
        );
        assert_eq!(
            output_name(Path::new("x/photo.tbz"), StreamKind::Bzip2Tar).unwrap(),
            "photo.tar"
        );
        assert_eq!(
            output_name(Path::new("x/photo.tbz2"), StreamKind::Bzip2Tar).unwrap(),
            "photo.tar"
        );
        assert_eq!(
            output_name(Path::new("x/photo.bzip2"), StreamKind::Bzip2).unwrap(),
            "photo"
        );
        assert_eq!(
            output_name(Path::new("x/photo.txz"), StreamKind::XzTar).unwrap(),
            "photo.tar"
        );
        assert_eq!(
            output_name(Path::new("x/photo.tar.tgz"), StreamKind::GzipTar).unwrap(),
            "photo.tar"
        );
        assert!(output_name(Path::new("x/bad?.tgz"), StreamKind::GzipTar).is_err());
        assert!(output_name(Path::new("x/CON.tgz"), StreamKind::GzipTar).is_err());
    }

    #[test]
    fn bzip2_extension_is_a_bzip2_stream_like_bz2() {
        // 回归：GUI 一直允许 bzip2，CLI 只认 bz2，同一文件两处行为不一致。
        for name in ["a.bz2", "a.bzip2", "a.BZ2", "a.BZip2", "a.tar.bzip2"] {
            assert!(handles(Path::new(name)), "should handle {name}");
            assert_eq!(
                StreamKind::from_path(Path::new(name)).map(StreamKind::seven_type),
                Some("bzip2"),
                "{name} 应映射到 bzip2 类型"
            );
        }
        // `.tar.bzip2` 是两个连写的后缀，不应因此补回 `.tar`
        assert_eq!(
            output_name(Path::new("x/note.tar.bzip2"), StreamKind::Bzip2).unwrap(),
            "note.tar"
        );
        // 未要求的扩展名仍然不被接管
        for name in ["a.bzip", "a.bz", "a.bzip2x"] {
            assert!(!handles(Path::new(name)), "should not handle {name}");
        }
    }

    #[test]
    fn volume_paths_require_a_contiguous_sequence_from_001() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_file(dir.path(), "set.7z.001", b"one");
        write_file(dir.path(), "set.7z.002", b"two");
        write_file(dir.path(), "set.7z.003", b"three");
        assert_eq!(volume_paths(&first).unwrap().len(), 3);

        write_file(dir.path(), "set.7z.005", b"five");
        assert!(volume_paths(&first).is_err());

        write_file(dir.path(), "set.7z.004", b"four");
        assert_eq!(volume_paths(&first).unwrap().len(), 5);
    }

    #[test]
    fn rejects_missing_and_nonstandard_volume_numbers() {
        let missing = tempfile::tempdir().unwrap();
        let first = write_file(missing.path(), "gap.7z.001", b"one");
        write_file(missing.path(), "gap.7z.003", b"three");
        let error = volume_paths(&first).unwrap_err().to_string();
        assert!(error.contains("缺少 .002"), "unexpected error: {error}");

        let nonstandard = tempfile::tempdir().unwrap();
        let first = write_file(nonstandard.path(), "odd.7z.001", b"one");
        write_file(nonstandard.path(), "odd.7z.0002", b"two");
        let error = volume_paths(&first).unwrap_err().to_string();
        assert!(error.contains("不规范"), "unexpected error: {error}");
    }

    #[test]
    fn merges_an_exact_7z_volume_set() {
        let volumes = tempfile::tempdir().unwrap();
        let data = seven_bytes(0);
        let first = split(volumes.path(), "ok.7z", &data, 20);
        let output = tempfile::tempdir().unwrap();
        let merged = merge_volumes(&first, output.path()).unwrap();
        assert_eq!(fs::metadata(&merged).unwrap().len(), 36);
        assert_eq!(merged.extension().and_then(OsStr::to_str), Some("7z"));
    }

    #[test]
    fn rejects_an_extra_7z_volume() {
        let volumes = tempfile::tempdir().unwrap();
        let data = seven_bytes(5);
        let first = split(volumes.path(), "extra.7z", &data, 20);
        write_file(volumes.path(), "extra.7z.003", &data[36..]);
        let output = tempfile::tempdir().unwrap();
        let error = merge_volumes(&first, output.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("多余卷"), "unexpected error: {error}");
    }

    #[test]
    fn rejects_a_signature_that_contradicts_the_volume_name() {
        let volumes = tempfile::tempdir().unwrap();
        let data = seven_bytes(0);
        let first = split(volumes.path(), "wrong.zip", &data, 20);
        let output = tempfile::tempdir().unwrap();
        let error = merge_volumes(&first, output.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("签名不一致"), "unexpected error: {error}");
    }

    #[test]
    fn merges_a_zip_only_when_its_end_is_at_eof() {
        let valid = tempfile::tempdir().unwrap();
        let mut zip = vec![0_u8; 22];
        zip[..4].copy_from_slice(b"PK\x05\x06");
        let first = write_file(valid.path(), "plain.zip.001", &zip);
        let output = tempfile::tempdir().unwrap();
        let merged = merge_volumes(&first, output.path()).unwrap();
        assert_eq!(fs::metadata(&merged).unwrap().len(), 22);

        let extra = tempfile::tempdir().unwrap();
        let first = write_file(extra.path(), "extra.zip.001", &zip);
        write_file(extra.path(), "extra.zip.002", b"junk");
        let output = tempfile::tempdir().unwrap();
        let error = merge_volumes(&first, output.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("多余卷"), "unexpected error: {error}");
    }
}
