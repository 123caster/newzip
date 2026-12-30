//! Hardened archive extraction, verification and streaming reads.
//!
//! Every entry name passes the shared [`super::safe_path`] sanitiser before a
//! single byte is written — including for the single-entry helpers
//! [`read_zip`] and [`stream_zip`]. Archive-wide limits (entry count and total
//! size) are checked in the preflight pass of [`extract_zip`] / [`test_zip`].
//!
//! Entry data is always streamed through EOF with bounded reads, so the stored
//! CRC of every file is verified against its declared size and output can
//! never exceed what the central directory promised.
//!
//! Encrypted entries are only opened when the caller supplied a password; the
//! password is handed to `ZipArchive::by_index_decrypt` and never stored.

use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tempfile::{Builder, TempDir};
use zip::ZipArchive;

/// Maximum number of entries an archive may contain.
const MAX_ENTRIES: usize = 1_000_000;
/// Maximum combined uncompressed size of all file entries, in bytes (512 GiB).
const MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// Upper bound for the requested parallelism.
const MAX_JOBS: usize = 32;
/// Fixed worker count of a selected (partial) extraction.
const SELECTED_JOBS: usize = 4;
/// Buffer size used while streaming entry data.
const READ_BUF: usize = 64 * 1024;
/// Read-ahead buffer wrapped around the archive file handle (128 KiB), which
/// keeps the central directory and entry headers off the per-read syscall path.
const ARCHIVE_BUF: usize = 128 * 1024;
/// Upper bound for the memory a single [`read_zip`] call allocates up front;
/// the vector still grows only as fast as verified data arrives.
const READ_PREALLOC: usize = 8 * 1024 * 1024;

/// Never-set cancellation token for callers that cannot abort mid-run: the
/// uncancelled public APIs and the fixed selection extraction.
pub(crate) static NO_CANCEL: AtomicBool = AtomicBool::new(false);

/// One validated file entry of the archive.
struct PlannedFile {
    /// Index in the central directory, used with `by_index*`.
    index: usize,
    /// Sanitised destination path, relative to the extraction root.
    path: PathBuf,
    /// Uncompressed size declared by the entry.
    size: u64,
    /// Whether the entry needs the caller's password to be decoded.
    encrypted: bool,
}

/// The validated layout of an archive, produced before anything is written.
struct Plan {
    /// Paths of the explicit directory entries together with every implicit
    /// parent of a file, sorted and deduplicated so each is created once.
    dirs: Vec<PathBuf>,
    /// Every file entry, in central-directory order.
    files: Vec<PlannedFile>,
    /// Explicit directory entries by central-directory index, so a GUI
    /// selection can resolve a chosen directory index to the sanitised
    /// relative path the preflight already validated, without parsing the
    /// entry name a second time.
    dir_entries: HashMap<usize, PathBuf>,
}

/// Entry kind tracked for collision detection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

/// Opens `archive` as a zip archive with useful error context.
///
/// The file is wrapped in a [`BufReader`] with [`ARCHIVE_BUF`] capacity; it
/// still implements [`Seek`](io::Seek), so the archive can jump around the
/// central directory without a syscall per header field.
fn open_archive(archive: &Path) -> Result<ZipArchive<BufReader<File>>> {
    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let reader = BufReader::with_capacity(ARCHIVE_BUF, file);
    ZipArchive::new(reader).with_context(|| format!("reading {}", archive.display()))
}

/// Validates every entry and returns the extraction plan.
///
/// All global checks happen here, before a single byte is written: the entry
/// count and total size limits, duplicate or case-clashing names (including a
/// directory colliding with a file), symbolic links, encrypted entries when no
/// password was supplied, and names rejected by [`super::safe_path`]. Layouts
/// in which a file would have to double as a parent directory of another entry
/// are refused as well.
fn preflight<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    archive: &Path,
    password: Option<&str>,
) -> Result<Plan> {
    let count = zip.len();
    if count > MAX_ENTRIES {
        bail!(
            "archive {} holds {count} entries, above the limit of {MAX_ENTRIES}",
            archive.display()
        );
    }
    if zip.has_duplicate_names() {
        bail!(
            "archive {} contains duplicate entry names",
            archive.display()
        );
    }

    let mut kinds: HashMap<String, Kind> = HashMap::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut dir_entries: HashMap<usize, PathBuf> = HashMap::new();
    let mut files: Vec<PlannedFile> = Vec::new();
    let mut total: u64 = 0;

    for index in 0..count {
        let entry = zip
            .by_index_data(index)
            .with_context(|| format!("reading entry {index} of {}", archive.display()))?;
        let name = entry.name()?.into_owned();
        let encrypted = entry.encrypted();
        if encrypted && password.is_none() {
            bail!(
                "压缩包 {} 中的条目 {name:?} 已加密，必须提供密码才能解压或校验",
                archive.display()
            );
        }
        if entry.is_symlink() {
            bail!(
                "entry {name:?} in {} is a symbolic link, which is not supported",
                archive.display()
            );
        }
        // 缺少解码器的方法在任何写入之前拒绝，并按编号与名称说明具体方法，
        // 而不是等读数据时才报一句 "compression method not supported"。
        let method = entry.compression();
        if !crate::zipx::is_decodable(method) {
            return Err(crate::zipx::unsupported_method_error(
                archive, &name, method,
            ));
        }
        if entry.is_dir() {
            // Standard tar archives start with a "./" marker that names the
            // destination root itself and therefore has no path of its own.
            let marker = name.trim_end_matches(['/', '\\']);
            if marker.is_empty() || marker == "." {
                continue;
            }
            let size = entry.size();
            if size > 0 {
                bail!(
                    "directory entry {name:?} in {} declares {size} bytes of data",
                    archive.display()
                );
            }
        }
        let path = super::safe_path(&name).with_context(|| {
            format!(
                "rejecting unsafe entry name {name:?} in {}",
                archive.display()
            )
        })?;
        let key = path.to_string_lossy().to_lowercase();

        if entry.is_dir() {
            if kinds.insert(key, Kind::Dir).is_some() {
                bail!(
                    "archive {} has duplicate or case-clashing entry name {name:?}",
                    archive.display()
                );
            }
            dir_entries.insert(index, path.clone());
            dirs.push(path);
        } else {
            let size = entry.size();
            total = total.checked_add(size).ok_or_else(|| {
                anyhow!("total uncompressed size of {} overflows", archive.display())
            })?;
            if total > MAX_TOTAL_SIZE {
                bail!(
                    "archive {} exceeds the {} GiB total size limit",
                    archive.display(),
                    MAX_TOTAL_SIZE / 1024 / 1024 / 1024
                );
            }
            if kinds.insert(key, Kind::File).is_some() {
                bail!(
                    "archive {} has duplicate or case-clashing entry name {name:?}",
                    archive.display()
                );
            }
            files.push(PlannedFile {
                index,
                path,
                size,
                encrypted,
            });
        }
    }

    // Implicit parents of every file: directories that no entry names but
    // that must exist. They are collected separately so the collision checks
    // below still see only explicit directory entries; merging happens after
    // validation, where repeats are expected and simply collapse.
    let mut implicit: Vec<PathBuf> = Vec::new();
    for file in &files {
        let mut ancestor = file.path.parent();
        while let Some(dir) = ancestor {
            if !dir.as_os_str().is_empty() {
                implicit.push(dir.to_path_buf());
            }
            ancestor = dir.parent();
        }
    }

    // No entry may live underneath a path that is also a file.
    for path in dirs.iter().chain(files.iter().map(|file| &file.path)) {
        let mut ancestor = path.parent();
        while let Some(dir) = ancestor {
            if !dir.as_os_str().is_empty()
                && kinds.get(&dir.to_string_lossy().to_lowercase()) == Some(&Kind::File)
            {
                bail!(
                    "entry {} would require {} to be both a file and a directory",
                    path.display(),
                    dir.display()
                );
            }
            ancestor = dir.parent();
        }
    }

    // Merge only now: an implicit parent may repeat an explicit directory
    // entry, so sorting and deduplicating afterwards avoids false conflicts.
    dirs.extend(implicit);
    dirs.sort_unstable();
    dirs.dedup();

    Ok(Plan {
        dirs,
        files,
        dir_entries,
    })
}

/// Validates a single entry before its data is touched.
///
/// The single-entry helpers bypass the archive-wide plan, so they repeat the
/// per-entry checks: bounds, symlinks, directories, encryption without a
/// password, the [`super::safe_path`] sanitiser and the size ceiling. Returns
/// the stored name, its sanitised relative path, the declared size and whether
/// the entry is encrypted.
fn check_entry(
    zip: &mut ZipArchive<BufReader<File>>,
    archive: &Path,
    index: usize,
    password: Option<&str>,
) -> Result<(String, PathBuf, u64, bool)> {
    let count = zip.len();
    if count > MAX_ENTRIES {
        bail!(
            "archive {} holds {count} entries, above the limit of {MAX_ENTRIES}",
            archive.display()
        );
    }
    if index >= count {
        bail!(
            "entry index {index} is out of range, {} holds {count} entries",
            archive.display()
        );
    }
    let entry = zip
        .by_index_data(index)
        .with_context(|| format!("reading entry {index} of {}", archive.display()))?;
    let name = entry.name()?.into_owned();
    let encrypted = entry.encrypted();
    if encrypted && password.is_none() {
        bail!(
            "压缩包 {} 中的条目 {name:?} 已加密，必须提供密码才能读取",
            archive.display()
        );
    }
    if entry.is_symlink() {
        bail!(
            "entry {name:?} in {} is a symbolic link, which is not supported",
            archive.display()
        );
    }
    // 单条读取同样在解密之前给出具体方法名，错误文本里不会只有编号。
    let method = entry.compression();
    if !crate::zipx::is_decodable(method) {
        return Err(crate::zipx::unsupported_method_error(
            archive, &name, method,
        ));
    }
    if entry.is_dir() {
        bail!(
            "entry {name:?} in {} is a directory, not a file",
            archive.display()
        );
    }
    let path = super::safe_path(&name).with_context(|| {
        format!(
            "rejecting unsafe entry name {name:?} in {}",
            archive.display()
        )
    })?;
    let size = entry.size();
    if size > MAX_TOTAL_SIZE {
        bail!(
            "entry {name:?} in {} declares {size} bytes, above the {} GiB limit",
            archive.display(),
            MAX_TOTAL_SIZE / 1024 / 1024 / 1024
        );
    }
    Ok((name, path, size, encrypted))
}

/// Opens the data stream of entry `index`, decrypting it when needed.
///
/// A password is only ever handed to the archive for encrypted entries, and an
/// encrypted entry without a password is refused here as well, so no code path
/// can decode a protected entry silently. Wrong passwords surface as an error
/// mentioning the password, both for AES (verified on open) and ZipCrypto
/// (verified when the stream is drained and the CRC is checked).
fn open_entry<'a>(
    zip: &'a mut ZipArchive<BufReader<File>>,
    index: usize,
    password: Option<&str>,
    path: &Path,
    encrypted: bool,
) -> Result<Box<dyn Read + 'a>> {
    if !encrypted {
        let entry = zip
            .by_index(index)
            .with_context(|| format!("opening entry {}", path.display()))?;
        return Ok(Box::new(entry));
    }
    let pw =
        password.ok_or_else(|| anyhow!("条目 {} 已加密，未提供密码，拒绝解密", path.display()))?;
    let entry = zip
        .by_index_decrypt(index, pw.as_bytes())
        .with_context(|| {
            format!(
                "解密条目 {} 失败：密码错误、压缩包损坏或加密方式不受支持",
                path.display()
            )
        })?;
    Ok(Box::new(entry))
}

/// Context added to failures while draining an entry's data.
fn entry_context(path: &Path, encrypted: bool) -> String {
    if encrypted {
        format!("处理加密条目 {} 失败：密码错误或数据损坏", path.display())
    } else {
        format!("处理条目 {} 失败", path.display())
    }
}

/// Streams exactly `size` bytes out of `entry` into `sink`.
///
/// Reading is bounded at `size + 1` bytes: once the declared size has been
/// consumed, a single further byte is requested, which both proves the entry
/// ended at exactly its declared size and drives the reader through EOF so
/// the stored CRC is verified.
fn stream_and_verify(
    entry: &mut impl Read,
    size: u64,
    buf: &mut [u8],
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<()> {
    let mut remaining = size;
    while remaining > 0 {
        let want = (buf.len() as u64).min(remaining) as usize;
        let read = entry.read(&mut buf[..want]).context("reading entry data")?;
        if read == 0 {
            bail!(
                "entry data ended after {} of {size} declared bytes",
                size - remaining
            );
        }
        sink(&buf[..read]).context("storing entry data")?;
        remaining -= read as u64;
    }
    let mut probe = [0_u8; 1];
    if entry.read(&mut probe).context("verifying entry checksum")? != 0 {
        bail!("entry holds more data than its declared size of {size} bytes");
    }
    Ok(())
}

/// Normalises the requested destination into a parent directory plus a
/// basename, handling bare relative names such as `out` and trailing
/// separators, and rejecting destinations that do not name a directory.
fn resolve_dest(dest: &Path) -> Result<PathBuf> {
    if dest
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!(
            "destination {} must not contain '..' components",
            dest.display()
        );
    }
    let file_name = dest.file_name().ok_or_else(|| {
        anyhow!(
            "destination {} must end in a directory name",
            dest.display()
        )
    })?;
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok(parent.join(file_name))
}

/// Moves the finished staging directory to `dest`.
///
/// On Windows a rename can fail with a transient access or sharing violation
/// while a scanner or indexer still holds a handle inside the freshly written
/// tree, so only those codes are retried, for at most 310 ms in total. A
/// destination that already exists (links included) or whose state cannot be
/// verified is never renamed over, and every other error is returned as is.
/// Other platforms keep the plain rename.
fn rename_stage(staged: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(staged, dest)
    }
    #[cfg(windows)]
    {
        const DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 160];
        let mut delays = DELAYS_MS.iter();
        loop {
            match dest.symlink_metadata() {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("destination {} already exists", dest.display()),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            match fs::rename(staged, dest) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) {
                        return Err(error);
                    }
                    match delays.next() {
                        Some(delay) => {
                            std::thread::sleep(std::time::Duration::from_millis(*delay));
                        }
                        None => return Err(error),
                    }
                }
            }
        }
    }
}

/// Refuses to continue when `path` already exists, dangling symlinks included.
fn ensure_absent(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(_) => bail!("output path {} already exists", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("checking output path {}", path.display()))
        }
    }
}

/// Timing and volume of one worker group, all durations in microseconds.
///
/// `open_us` covers opening the archive handle plus opening every entry and its
/// destination file; `stream_verify_us` covers the overlapping decode, write and
/// checksum verification of the entry data; `total_us` is the wall time of the
/// whole group, so it also includes buffer allocation and scheduling overhead.
struct GroupStats {
    files: usize,
    bytes: u64,
    open_us: u64,
    stream_verify_us: u64,
    total_us: u64,
}

/// Unpacks one group of planned files through a dedicated archive handle, so
/// the archive file is opened once per worker instead of once per entry.
///
/// Every destination directory already exists: [`preflight`] lists all
/// explicit and implicit directories and the callers create them once
/// before the workers start, so no per-file `create_dir_all` is needed here.
///
/// `progress` counts bytes as they land and files as they finish; it is shared
/// by every worker, so the counters inside it are atomic.
fn run_group(
    archive: &Path,
    root: &Path,
    password: Option<&str>,
    group: &[&PlannedFile],
    progress: Option<&super::ProgressSink<'_>>,
    cancel: &AtomicBool,
) -> Result<GroupStats> {
    let started = Instant::now();
    let mut open_us = 0_u64;
    let mut stream_verify_us = 0_u64;
    let mut bytes = 0_u64;

    let open_started = Instant::now();
    let mut zip = open_archive(archive)?;
    open_us += open_started.elapsed().as_micros() as u64;

    let mut buf = vec![0_u8; READ_BUF];
    for file in group {
        if cancel.load(Ordering::Relaxed) {
            bail!("extraction cancelled");
        }
        let dest = root.join(&file.path);
        let open_started = Instant::now();
        let mut entry = open_entry(&mut zip, file.index, password, &file.path, file.encrypted)?;
        let mut out =
            File::create_new(&dest).with_context(|| format!("creating {}", dest.display()))?;
        open_us += open_started.elapsed().as_micros() as u64;

        let stream_started = Instant::now();
        stream_and_verify(&mut entry, file.size, &mut buf, |data| {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "extraction cancelled",
                ));
            }
            out.write_all(data)?;
            bytes += data.len() as u64;
            if let Some(progress) = progress {
                progress.add_bytes(data.len() as u64);
            }
            Ok(())
        })
        .with_context(|| entry_context(&file.path, file.encrypted))?;
        stream_verify_us += stream_started.elapsed().as_micros() as u64;

        if let Some(progress) = progress {
            progress.file_done();
        }
    }

    Ok(GroupStats {
        files: group.len(),
        bytes,
        open_us,
        stream_verify_us,
        total_us: started.elapsed().as_micros() as u64,
    })
}

/// Runs every group on the rayon pool, one archive handle per group, and
/// returns the per-group statistics in group order.
///
/// The first failing group aborts the remaining work and the error is returned
/// unchanged, so the caller's staging directory cleanup stays in charge.
fn run_groups(
    archive: &Path,
    root: &Path,
    password: Option<&str>,
    groups: Vec<Vec<&PlannedFile>>,
    progress: Option<&super::ProgressSink<'_>>,
    cancel: &AtomicBool,
) -> Result<Vec<GroupStats>> {
    groups
        .par_iter()
        .map(|group| run_group(archive, root, password, group, progress, cancel))
        .collect()
}

/// Splits `files` into the original contiguous chunks: at most `workers` groups
/// of `div_ceil` files each, in central-directory order.
fn contiguous_groups<'a>(files: &[&'a PlannedFile], workers: usize) -> Vec<Vec<&'a PlannedFile>> {
    if files.is_empty() {
        return Vec::new();
    }
    let workers = workers.min(files.len()).max(1);
    let chunk_size = files.len().div_ceil(workers);
    files
        .chunks(chunk_size)
        .map(<[&PlannedFile]>::to_vec)
        .collect()
}

/// Turns scheduler index groups into file groups, dropping empty groups and
/// refusing an index the scheduler did not derive from `files`.
fn scheduled_groups<'a>(
    files: &[&'a PlannedFile],
    sizes: &[u64],
    jobs: usize,
    balanced: bool,
) -> Result<Vec<Vec<&'a PlannedFile>>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let jobs = jobs.clamp(1, files.len());
    crate::schedule::groups(sizes, jobs, balanced)
        .into_iter()
        .filter(|group| !group.is_empty())
        .map(|group| {
            group
                .into_iter()
                .map(|index| {
                    files
                        .get(index)
                        .copied()
                        .ok_or_else(|| anyhow!("调度器返回了超出文件列表的下标 {index}，拒绝解压"))
                })
                .collect()
        })
        .collect()
}

/// Wall-clock breakdown of one extraction, all durations in microseconds.
struct Profile {
    preflight_us: u64,
    dirs_us: u64,
    work_us: u64,
    publish_us: u64,
    total_us: u64,
    jobs: usize,
    tasks: usize,
    groups: Vec<GroupStats>,
}

impl Profile {
    /// Renders the profile as one line of JSON holding numbers only, so it can
    /// be logged without ever carrying a path, an entry name or a password.
    fn to_json(&self) -> String {
        let groups = self
            .groups
            .iter()
            .map(|group| {
                format!(
                    "{{\"files\":{},\"bytes\":{},\"open_us\":{},\"stream_verify_us\":{},\"total_us\":{}}}",
                    group.files,
                    group.bytes,
                    group.open_us,
                    group.stream_verify_us,
                    group.total_us
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"preflight_us\":{},\"dirs_us\":{},\"work_us\":{},\"publish_us\":{},\"total_us\":{},\"jobs\":{},\"tasks\":{},\"groups\":[{}]}}",
            self.preflight_us,
            self.dirs_us,
            self.work_us,
            self.publish_us,
            self.total_us,
            self.jobs,
            self.tasks,
            groups
        )
    }
}

/// Extracts `archive` into a fresh directory at `dest`, decrypting entries
/// with `password` when one is supplied.
///
/// The whole archive is validated before anything is written. Extraction then
/// proceeds inside a staging directory next to `dest`, which is renamed into
/// place only after every entry has been written and checksum-verified, so a
/// failure never leaves a partial destination behind. `jobs` must lie in
/// `1..=32` and controls how many parallel workers unpack disjoint chunks of
/// the file list.
///
/// Encrypted entries are rejected outright when `password` is `None`; a wrong
/// password fails with an error naming the password. Limits are 1,000,000
/// entries and 512 GiB uncompressed in total, and every file is written
/// atomically through a staging directory after a full path preflight.
pub fn extract_zip(archive: &Path, dest: &Path, jobs: usize, password: Option<&str>) -> Result<()> {
    extract_zip_with_progress(archive, dest, jobs, password, &|_, _, _| {})
}

/// Same as [`extract_zip`], reporting `(已完成文件数, 文件总数, 已处理字节数)`
/// to `progress` while the workers write data.
///
/// The callback is invoked from several worker threads at once and therefore
/// has to be `Sync`; it is already throttled by file count and by a byte step,
/// so callers need not debounce it further. Progress is reported only: the
/// validation, staging-directory and atomic-rename guarantees of [`extract_zip`]
/// are unchanged, and a callback that panics cannot leave a partial destination
/// behind because it runs before the final rename just like any other failure.
pub fn extract_zip_with_progress(
    archive: &Path,
    dest: &Path,
    jobs: usize,
    password: Option<&str>,
    progress: super::ProgressFn<'_>,
) -> Result<()> {
    extract_zip_profiled(
        archive, dest, jobs, password, progress, false, false, &NO_CANCEL,
    )
    .map(|_| ())
}

/// Same as [`extract_zip_with_progress`], additionally returning a one-line JSON
/// timing profile of the run.
///
/// The profile holds numbers only — durations in microseconds, the effective
/// worker count, the file count and per-group file/byte counts — and never a
/// path, an entry name or a password. `balanced` selects the size-aware
/// scheduler (`true`) instead of the original contiguous chunks (`false`);
/// `auto` derives the worker count from the declared sizes with
/// [`crate::schedule::auto_jobs`] and implies `balanced`. The `jobs` bounds
/// (`1..=32`), the preflight, the progress reporting, the staging directory and
/// the atomic rename are the same as in [`extract_zip_with_progress`].
///
/// `cancel` is polled by every worker before opening the next entry and before
/// each `write_all`, and once after the preflight and again right before the
/// publish rename. A cancelled run fails with an error and the staging
/// directory is dropped automatically, so no partial destination appears.
#[allow(clippy::too_many_arguments)]
pub fn extract_zip_profiled(
    archive: &Path,
    dest: &Path,
    jobs: usize,
    password: Option<&str>,
    progress: super::ProgressFn<'_>,
    balanced: bool,
    auto: bool,
    cancel: &AtomicBool,
) -> Result<String> {
    if !(1..=MAX_JOBS).contains(&jobs) {
        bail!("jobs must be between 1 and {MAX_JOBS}, got {jobs}");
    }
    let started = Instant::now();
    let dest = resolve_dest(dest)?;
    ensure_absent(&dest)?;
    let parent = dest
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if !parent.is_dir() {
        bail!("destination parent {} does not exist", parent.display());
    }

    let mut zip = open_archive(archive)?;
    let plan = preflight(&mut zip, archive, password)?;
    drop(zip);
    let preflight_us = started.elapsed().as_micros() as u64;
    if cancel.load(Ordering::Relaxed) {
        bail!("extraction cancelled");
    }

    let dirs_started = Instant::now();
    let temp: TempDir = Builder::new()
        .prefix(".newzip-")
        .tempdir_in(&parent)
        .with_context(|| format!("creating a staging directory next to {}", dest.display()))?;
    let root = temp.path().to_path_buf();

    for path in &plan.dirs {
        fs::create_dir_all(root.join(path))
            .with_context(|| format!("creating directory {}", path.display()))?;
    }
    let dirs_us = dirs_started.elapsed().as_micros() as u64;

    let work_started = Instant::now();
    let tasks = plan.files.len();
    let files: Vec<&PlannedFile> = plan.files.iter().collect();
    let sizes: Vec<u64> = plan.files.iter().map(|file| file.size).collect();
    let balanced = balanced || auto;
    let jobs = if auto {
        crate::schedule::auto_jobs(&sizes, jobs).clamp(1, MAX_JOBS)
    } else {
        jobs
    };
    let groups = if balanced {
        scheduled_groups(&files, &sizes, jobs, true)?
    } else {
        contiguous_groups(&files, jobs)
    };

    let stats = if files.is_empty() {
        Vec::new()
    } else {
        let sink = super::ProgressSink::new(progress);
        sink.start(tasks);
        run_groups(archive, &root, password, groups, Some(&sink), cancel)?
    };
    let work_us = work_started.elapsed().as_micros() as u64;

    // Re-check right before the rename to narrow races with other processes.
    let publish_started = Instant::now();
    if cancel.load(Ordering::Relaxed) {
        bail!("extraction cancelled");
    }
    ensure_absent(&dest)?;
    let staged = temp.keep();
    if let Err(error) = rename_stage(&staged, &dest) {
        let _ = fs::remove_dir_all(&staged);
        return Err(error)
            .with_context(|| format!("moving extracted data into {}", dest.display()));
    }
    let publish_us = publish_started.elapsed().as_micros() as u64;

    Ok(Profile {
        preflight_us,
        dirs_us,
        work_us,
        publish_us,
        total_us: started.elapsed().as_micros() as u64,
        jobs,
        tasks,
        groups: stats,
    }
    .to_json())
}

/// Compares the entry list a caller displayed against a freshly read listing.
///
/// A GUI selection only means something while the archive still matches the
/// list the user saw, so the entry count plus the name, size and file/directory
/// kind of *every* entry must agree. A replaced, truncated or edited archive is
/// refused instead of steering extraction with stale indices.
pub(crate) fn verify_snapshot(
    current: &[crate::Entry],
    expected: &[crate::Entry],
    archive: &Path,
) -> Result<()> {
    if current.len() != expected.len() {
        bail!(
            "压缩包 {} 的条目列表已变化：当前 {} 条，界面快照 {} 条；请刷新列表后重试",
            archive.display(),
            current.len(),
            expected.len()
        );
    }
    for (index, (actual, snapshot)) in current.iter().zip(expected).enumerate() {
        if actual.name != snapshot.name
            || actual.size != snapshot.size
            || actual.is_dir != snapshot.is_dir
        {
            bail!(
                "压缩包 {} 的条目 {index} 与界面快照不一致（当前 {:?}，{} 字节，目录={}；快照 {:?}，{} 字节，目录={}）；请刷新列表后重试",
                archive.display(),
                actual.name,
                actual.size,
                actual.is_dir,
                snapshot.name,
                snapshot.size,
                snapshot.is_dir
            );
        }
    }
    Ok(())
}

/// Validates a GUI selection: it must be non-empty and every index must address
/// an entry of the listing that was just read. The result is sorted and
/// duplicate-free, so the same selection is always applied in a fixed order.
pub(crate) fn selected_indices(
    indices: &[usize],
    total: usize,
    archive: &Path,
) -> Result<Vec<usize>> {
    if indices.is_empty() {
        bail!("未选择任何条目，拒绝解压 {}", archive.display());
    }
    let mut sorted: Vec<usize> = Vec::with_capacity(indices.len());
    for &index in indices {
        if index >= total {
            bail!(
                "条目索引 {index} 越界，压缩包 {} 共有 {total} 个条目",
                archive.display()
            );
        }
        sorted.push(index);
    }
    sorted.sort_unstable();
    sorted.dedup();
    Ok(sorted)
}

/// Extracts exactly the selected entries of `archive` into a fresh directory at
/// `dest`, creating nothing that was not selected.
///
/// `indices` are central-directory indices into `expected`, the listing the
/// caller displayed; the caller includes every descendant of a selected
/// directory. They are checked against a listing read right now, so a stale
/// snapshot, an empty selection or an out-of-range index is refused before
/// anything is written.
///
/// ZIP archives reuse the archive-wide `preflight` and the staging directory
/// of [`extract_zip`]: only the selected directories, the selected files and
/// the parents they need exist in the stage, every selected file is streamed
/// with size/CRC bounds (decrypting it when `password` is supplied), and the
/// finished stage is renamed into place atomically. A failure leaves neither a
/// destination nor a partial tree behind, and unselected entries are never
/// written — not even into a temporary tree. Like [`extract_zip`], an encrypted
/// entry anywhere in the archive requires `password`, selected or not.
///
/// 7z/RAR archives are delegated to `seven::extract_selected`, which applies
/// the same snapshot and selection checks to its own hardened engine path.
pub fn extract_selected(
    archive: &Path,
    expected: &[crate::Entry],
    indices: &[usize],
    dest: &Path,
    password: Option<&str>,
) -> Result<()> {
    extract_selected_with_progress(archive, expected, indices, dest, password, &|_, _, _| {})
}

/// Same as [`extract_selected`], reporting `(已完成文件数, 文件总数, 已处理字节数)`
/// to `progress` for the selected files.
///
/// The total counts only the selected file entries. 7z/RAR archives are still
/// delegated to the bundled engine, which reports `(0, 0, 0)` once at the start.
pub fn extract_selected_with_progress(
    archive: &Path,
    expected: &[crate::Entry],
    indices: &[usize],
    dest: &Path,
    password: Option<&str>,
    progress: super::ProgressFn<'_>,
) -> Result<()> {
    if super::is_seven_container(archive)? {
        // 7z/RAR 走随包引擎的既有加固路径；ZIP 预检只处理 ZIP 容器。
        progress(0, 0, 0);
        return crate::seven::extract_selected(archive, expected, indices, dest, password);
    }
    extract_selected_zip(archive, expected, indices, dest, password, Some(progress))
}

/// ZIP half of [`extract_selected`].
fn extract_selected_zip(
    archive: &Path,
    expected: &[crate::Entry],
    indices: &[usize],
    dest: &Path,
    password: Option<&str>,
    progress: Option<super::ProgressFn<'_>>,
) -> Result<()> {
    let current = crate::list(archive)?;
    verify_snapshot(&current, expected, archive)?;
    let selected = selected_indices(indices, current.len(), archive)?;

    let dest = resolve_dest(dest)?;
    ensure_absent(&dest)?;
    let parent = dest
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if !parent.is_dir() {
        bail!("destination parent {} does not exist", parent.display());
    }

    let mut zip = open_archive(archive)?;
    let plan = preflight(&mut zip, archive, password)?;
    let files_by_index: HashMap<usize, &PlannedFile> =
        plan.files.iter().map(|file| (file.index, file)).collect();

    // Only selected entries reach the stage: a directory index creates its
    // directory, a file index is streamed below, and an index the preflight
    // dropped (for example a "./" tar marker) is refused instead of guessed.
    let mut chosen_dirs: Vec<PathBuf> = Vec::new();
    let mut chosen_files: Vec<&PlannedFile> = Vec::new();
    for &index in &selected {
        if let Some(dir) = plan.dir_entries.get(&index) {
            chosen_dirs.push(dir.clone());
            continue;
        }
        let file = files_by_index.get(&index).copied().ok_or_else(|| {
            anyhow!(
                "条目索引 {index} 无法在压缩包 {} 的预检结果中定位，拒绝解压",
                archive.display()
            )
        })?;
        chosen_files.push(file);
    }

    let temp: TempDir = Builder::new()
        .prefix(".newzip-")
        .tempdir_in(&parent)
        .with_context(|| format!("creating a staging directory next to {}", dest.display()))?;
    let root = temp.path().to_path_buf();

    for dir in &chosen_dirs {
        fs::create_dir_all(root.join(dir))
            .with_context(|| format!("creating directory {}", dir.display()))?;
    }
    for file in &chosen_files {
        if let Some(parent) = file.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(root.join(parent))
                .with_context(|| format!("creating directory {}", parent.display()))?;
        }
    }

    // The selection is unpacked by the same group executor as a full
    // extraction, fixed at 4 balanced workers; each worker opens its own
    // archive handle, so the preflight handle is released first. Selection
    // extraction is intentionally not cancellable.
    drop(zip);
    let sink = progress.map(super::ProgressSink::new);
    if let Some(sink) = &sink {
        sink.start(chosen_files.len());
    }
    if !chosen_files.is_empty() {
        let sizes: Vec<u64> = chosen_files.iter().map(|file| file.size).collect();
        let groups = scheduled_groups(&chosen_files, &sizes, SELECTED_JOBS, true)?;
        run_groups(archive, &root, password, groups, sink.as_ref(), &NO_CANCEL)?;
    }

    // Re-check right before the rename to narrow races with other processes.
    ensure_absent(&dest)?;
    let staged = temp.keep();
    if let Err(error) = rename_stage(&staged, &dest) {
        let _ = fs::remove_dir_all(&staged);
        return Err(error)
            .with_context(|| format!("moving extracted data into {}", dest.display()));
    }
    Ok(())
}

/// Verifies every entry of `archive` without writing anything.
pub fn test(archive: &Path) -> Result<()> {
    test_zip(archive, None)
}

/// Verifies every entry of `archive` without writing anything, decrypting
/// entries with `password` when one is supplied.
///
/// Every file is streamed through EOF so its size and stored CRC are checked.
/// Encrypted entries without a password are refused, and a wrong password
/// fails with an error naming the password.
pub fn test_zip(archive: &Path, password: Option<&str>) -> Result<()> {
    let mut zip = open_archive(archive)?;
    let plan = preflight(&mut zip, archive, password)?;
    let mut buf = vec![0_u8; READ_BUF];
    for file in &plan.files {
        let mut entry = open_entry(&mut zip, file.index, password, &file.path, file.encrypted)?;
        stream_and_verify(&mut entry, file.size, &mut buf, |_| Ok(()))
            .with_context(|| entry_context(&file.path, file.encrypted))?;
    }
    Ok(())
}

/// Reads a single entry by index into memory, bounded by `limit`.
///
/// The entry name passes the same [`super::safe_path`] preflight used for
/// extraction, symlinks and directories are refused, and encrypted entries
/// require `password` (a missing or wrong password is reported as such).
/// Reading stops at the declared size, so the returned vector never exceeds
/// `limit` bytes and the stored CRC is verified before the data is returned.
pub fn read_zip(
    archive: &Path,
    index: usize,
    password: Option<&str>,
    limit: u64,
) -> Result<Vec<u8>> {
    let mut zip = open_archive(archive)?;
    let (name, path, size, encrypted) = check_entry(&mut zip, archive, index, password)?;
    if size > limit {
        bail!("条目 {name:?} 声明 {size} 字节，超过读取上限 {limit} 字节");
    }
    let capacity = usize::try_from(size)
        .map_err(|_| anyhow!("条目 {name:?} 声明 {size} 字节，超出本机可表示的内存长度"))?;
    let mut data: Vec<u8> = Vec::with_capacity(capacity.min(READ_PREALLOC));
    let mut buf = vec![0_u8; READ_BUF];
    let mut entry = open_entry(&mut zip, index, password, &path, encrypted)?;
    stream_and_verify(&mut entry, size, &mut buf, |chunk| {
        data.extend_from_slice(chunk);
        Ok(())
    })
    .with_context(|| {
        if encrypted {
            format!("读取加密条目 {name:?} 失败：密码错误或数据损坏")
        } else {
            format!("读取条目 {name:?} 失败")
        }
    })?;
    if data.len() as u64 != size {
        bail!(
            "条目 {name:?} 读出 {} 字节，与声明的 {size} 字节不符",
            data.len()
        );
    }
    Ok(data)
}

/// Streams a single entry by index into `out` without buffering it whole.
///
/// Intended for multi-gigabyte game assets: exactly the declared number of
/// bytes is written, then a single probe read drives the reader through EOF so
/// the stored CRC is verified — output is therefore bounded by the entry size
/// (at most 512 GiB) and never includes data past it. The entry name passes
/// the [`super::safe_path`] preflight, symlinks and directories are refused,
/// and encrypted entries are rejected without a password.
pub fn stream_zip(
    archive: &Path,
    index: usize,
    password: Option<&str>,
    out: &mut dyn Write,
) -> Result<()> {
    let mut zip = open_archive(archive)?;
    let (name, path, size, encrypted) = check_entry(&mut zip, archive, index, password)?;
    let mut buf = vec![0_u8; READ_BUF];
    let mut entry = open_entry(&mut zip, index, password, &path, encrypted)?;
    stream_and_verify(&mut entry, size, &mut buf, |chunk| out.write_all(chunk)).with_context(
        || {
            if encrypted {
                format!("流式读取加密条目 {name:?} 失败：密码错误或数据损坏")
            } else {
                format!("流式读取条目 {name:?} 失败")
            }
        },
    )?;
    Ok(())
}

/// One already-validated file entry whose compressed data can be released
/// file-by-file on NTFS.
///
/// `start..end` is the absolute byte range of the *compressed data only*. It
/// never covers a local file header, a data descriptor, the central directory
/// or a byte of any other entry, so a caller may hand exactly this range to
/// `FSCTL_SET_ZERO_DATA` once the entry has been extracted and verified.
#[cfg(all(windows, feature = "gui"))]
#[derive(Debug, Clone)]
pub(crate) struct ReclaimFile {
    /// Central-directory index, usable with `ZipArchive::by_index*`.
    pub index: usize,
    /// Sanitised destination path, relative to the extraction root.
    pub path: PathBuf,
    /// Uncompressed size declared by the entry.
    pub size: u64,
    /// Whether the central directory declares [`zip::CompressionMethod::Stored`]
    /// for this entry.  It is never inferred from the length: a deflated entry
    /// may occupy exactly as many bytes as it declares uncompressed.
    pub stored: bool,
    /// First byte of the compressed data (never a header).
    pub start: u64,
    /// One past the last byte of the compressed data.
    pub end: u64,
    /// CRC-32 stored in the central directory.
    pub crc: u32,
}

/// Byte span of a single entry, used to prove that the local headers and
/// compressed data of different entries can never overlap.
#[cfg(all(windows, feature = "gui"))]
#[derive(Clone, Copy)]
struct EntrySpan {
    /// Central-directory index this span belongs to.
    index: usize,
    /// First byte of the local file header.
    header_start: u64,
    /// First byte of the compressed data, i.e. one past the local header.
    data_start: u64,
    /// One past the last byte of the compressed data.
    end: u64,
    /// Whether the entry is stored (not deflated).
    stored: bool,
    /// CRC-32 stored in the central directory.
    crc: u32,
}

/// Validates `archive` for per-file reclamation and returns the directories to
/// create plus one [`ReclaimFile`] per file entry, in archive plan order.
///
/// The archive-wide [`preflight`] pass runs first (no password is ever offered
/// here, so encrypted archives are refused), which checks names through
/// [`super::safe_path`], duplicates and case clashes, symbolic links,
/// duplicate file/directory roles, the entry-count and total-size ceilings and
/// directory entries that declare data.
///
/// On top of that, this pass proves the byte layout of the archive before any
/// range is trusted: a prepended/self-extracting stub (a non-zero
/// `ZipArchive::offset`) is refused because every stored offset would be
/// shifted, multi-disk archives are already rejected by the reader itself,
/// only `Stored` and `Deflated` entries are accepted, every entry (directories
/// included) must expose a data start at least one minimum local header after
/// its header start, all ranges must end before the central directory, and no
/// range — header included — may overlap another entry's range. Sizes must
/// agree with the compression method, so a range can never be larger than the
/// data actually promised for that entry.
///
/// Entry contents are deliberately never read and no CRC is computed here:
/// resuming an extraction leaves the already-finished data regions punched
/// out, so the compressed bytes may be gone. Content and CRC verification is
/// the first pass's job.
#[cfg(all(windows, feature = "gui"))]
pub(crate) fn reclaim_plan<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    archive: &Path,
) -> anyhow::Result<(Vec<PathBuf>, Vec<ReclaimFile>)> {
    // Reuses every path, duplicate, total-size, symlink and layout check; a
    // `None` password also rejects any encrypted entry before its offsets are
    // believed.
    let plan = preflight(zip, archive, None)?;

    // All offsets below are relative to the start of the ZIP structure. Data
    // before it (a self-extracting stub or arbitrary prefix) is invisible to
    // them, so such an archive can never be reclaimed safely.
    let base = zip.offset();
    if base != 0 {
        bail!(
            "archive {} starts at byte {base} (self-extracting stub or prepended data); \
             per-file reclaim is refused because the stored offsets would be shifted",
            archive.display()
        );
    }

    let cd_start = zip.central_directory_start();
    let count = zip.len();
    let mut spans: Vec<EntrySpan> = Vec::with_capacity(count);

    for index in 0..count {
        let entry = zip
            .by_index(index)
            .with_context(|| format!("reading entry {index} of {}", archive.display()))?;
        let name = entry.name()?.into_owned();
        let is_dir = entry.is_dir();
        let method = entry.compression();
        if !matches!(
            method,
            zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
        ) {
            bail!(
                "entry {name:?} in {} uses compression {method:?}; \
                 per-file reclaim only supports Stored and Deflated entries",
                archive.display()
            );
        }
        // Read the method the central directory actually declares; never guess
        // from `compressed == size`, which is true for many deflated entries.
        let stored = method == zip::CompressionMethod::Stored;
        let header_start = entry.header_start();
        let data_start = entry.data_start().ok_or_else(|| {
            anyhow!(
                "entry {name:?} in {} has no verifiable data start, refusing per-file reclaim",
                archive.display()
            )
        })?;
        let compressed = entry.compressed_size();
        let size = entry.size();
        let crc = entry.crc32();

        if header_start >= cd_start {
            bail!(
                "entry {name:?} in {} has its local header at {header_start}, \
                 at or beyond the central directory at {cd_start}",
                archive.display()
            );
        }
        // A local header is at least 30 bytes; a data start inside it would
        // mean the stored offset cannot describe a real entry.
        if data_start < header_start.saturating_add(30) {
            bail!(
                "entry {name:?} in {} starts its data at {data_start}, \
                 inside its local header at {header_start}",
                archive.display()
            );
        }
        let end = data_start.checked_add(compressed).ok_or_else(|| {
            anyhow!(
                "entry {name:?} in {} has a byte range that overflows",
                archive.display()
            )
        })?;
        if end > cd_start {
            bail!(
                "entry {name:?} in {} has compressed data ending at {end}, \
                 past the central directory at {cd_start}",
                archive.display()
            );
        }

        if is_dir && (size != 0 || compressed != 0) {
            bail!(
                "directory entry {name:?} in {} declares {size} uncompressed and \
                 {compressed} compressed bytes",
                archive.display()
            );
        }
        if !is_dir {
            if compressed > MAX_TOTAL_SIZE {
                bail!(
                    "entry {name:?} in {} declares {compressed} compressed bytes, \
                     above the {MAX_TOTAL_SIZE} byte limit",
                    archive.display()
                );
            }
            if stored && compressed != size {
                bail!(
                    "stored entry {name:?} in {} declares {size} uncompressed but \
                     {compressed} compressed bytes",
                    archive.display()
                );
            }
            if !stored && size > 0 && compressed == 0 {
                bail!(
                    "deflated entry {name:?} in {} declares {size} uncompressed bytes \
                     but no compressed data",
                    archive.display()
                );
            }
        }

        spans.push(EntrySpan {
            index,
            header_start,
            data_start,
            end,
            stored,
            crc,
        });
    }

    // Sorted by header start, every span must start at or after the end of the
    // previous one. Because each span runs from the local header through the
    // last compressed byte, this one pass rules out data-over-data,
    // data-over-header and header-over-header overlaps for all entries.
    spans.sort_unstable_by_key(|span| (span.header_start, span.end));
    // The first entry must start at byte zero. Together with the `offset()`
    // check above this rejects self-extracting stubs and archives with
    // prepended data independently of how the reader reports their offsets.
    if let Some(first) = spans.first()
        && first.header_start != 0
    {
        bail!(
            "archive {} has data before its first entry (first local header at byte {}); \
             prepended/self-extracting archives have shifted offsets and are refused",
            archive.display(),
            first.header_start
        );
    }
    for pair in spans.windows(2) {
        let previous = pair[0];
        let next = pair[1];
        if next.header_start < previous.end {
            bail!(
                "entry {} in {} overlaps entry {}: its local header at {} lies inside \
                 bytes [{}, {})",
                next.index,
                archive.display(),
                previous.index,
                next.header_start,
                previous.header_start,
                previous.end
            );
        }
    }

    let by_index: HashMap<usize, EntrySpan> =
        spans.iter().map(|span| (span.index, *span)).collect();
    let mut files: Vec<ReclaimFile> = Vec::with_capacity(plan.files.len());
    for file in &plan.files {
        let span = by_index.get(&file.index).ok_or_else(|| {
            anyhow!(
                "entry {} of {} is missing from the reclaim validation",
                file.index,
                archive.display()
            )
        })?;
        files.push(ReclaimFile {
            index: file.index,
            path: file.path.clone(),
            size: file.size,
            stored: span.stored,
            start: span.data_start,
            end: span.end,
            crc: span.crc,
        });
    }

    Ok((plan.dirs, files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::AesMode;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    const PASSWORD: &str = "correct horse";

    /// Unencrypted fixture in central-directory order: `empty/`, `a.txt`,
    /// `sib/`, `sib/b.txt`, `deep/x/y.txt`. `deep/` and `deep/x/` are implicit:
    /// no entry names them, so they are only reachable as parents.
    fn plain_archive(dir: &Path) -> PathBuf {
        let archive = dir.join("plain.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.add_directory("empty/", options).unwrap();
        zip.start_file("a.txt", options).unwrap();
        zip.write_all(b"alpha").unwrap();
        zip.add_directory("sib/", options).unwrap();
        zip.start_file("sib/b.txt", options).unwrap();
        zip.write_all(b"beta").unwrap();
        zip.start_file("deep/x/y.txt", options).unwrap();
        zip.write_all(b"gamma").unwrap();
        zip.finish().unwrap();
        archive
    }

    /// AES-256 fixture: every file entry is encrypted, directory-free.
    fn encrypted_archive(dir: &Path) -> PathBuf {
        let archive = dir.join("secret.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default().with_aes_encryption(AesMode::Aes256, PASSWORD);
        zip.start_file("secret.txt", options).unwrap();
        zip.write_all(b"top secret").unwrap();
        zip.start_file("other.txt", options).unwrap();
        zip.write_all(b"other secret").unwrap();
        zip.finish().unwrap();
        archive
    }

    fn index_of(entries: &[crate::Entry], name: &str) -> usize {
        entries
            .iter()
            .position(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing entry {name:?}"))
    }

    /// Names in `dir`, sorted, to prove that failures leave no staging
    /// directory behind.
    fn dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn rename_stage_refuses_existing_destination() {
        let td = tempfile::tempdir().unwrap();
        let staged = td.path().join("staged");
        let dest = td.path().join("dest");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("new.txt"), b"new").unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("old.txt"), b"old").unwrap();

        assert!(rename_stage(&staged, &dest).is_err());
        assert_eq!(fs::read(dest.join("old.txt")).unwrap(), b"old");
        assert_eq!(fs::read(staged.join("new.txt")).unwrap(), b"new");
    }

    #[test]
    fn extract_selected_writes_only_selection_with_implicit_parents() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let dest = td.path().join("out");

        let selected = [
            index_of(&entries, "a.txt"),
            index_of(&entries, "deep/x/y.txt"),
        ];
        extract_selected(&archive, &entries, &selected, &dest, None).unwrap();

        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(
            fs::read(dest.join("deep").join("x").join("y.txt")).unwrap(),
            b"gamma"
        );
        // The implicit parents of the selected file exist, nothing else does.
        assert!(dest.join("deep").is_dir());
        assert!(dest.join("deep").join("x").is_dir());
        assert!(!dest.join("sib").exists());
        assert!(!dest.join("sib").join("b.txt").exists());
        assert!(!dest.join("empty").exists());
        // Successful extraction leaves no staging directory behind.
        assert_eq!(dir_names(td.path()), vec!["out", "plain.zip"]);
    }

    #[test]
    fn extract_selected_creates_selected_directories_and_descendants() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();

        // An explicitly selected empty directory is created even without files.
        let dest = td.path().join("out");
        let selected = [index_of(&entries, "empty/")];
        extract_selected(&archive, &entries, &selected, &dest, None).unwrap();
        assert!(dest.join("empty").is_dir());
        assert_eq!(fs::read_dir(dest.join("empty")).unwrap().count(), 0);
        assert!(!dest.join("a.txt").exists());
        assert!(!dest.join("sib").exists());
        assert!(!dest.join("deep").exists());

        // A selected directory together with the descendant the caller listed
        // keeps the full relative path; the unrelated `empty/` stays absent.
        let both = td.path().join("both");
        let selected = [index_of(&entries, "sib/"), index_of(&entries, "sib/b.txt")];
        extract_selected(&archive, &entries, &selected, &both, None).unwrap();
        assert!(both.join("sib").is_dir());
        assert_eq!(fs::read(both.join("sib").join("b.txt")).unwrap(), b"beta");
        assert!(!both.join("a.txt").exists());
        assert!(!both.join("empty").exists());
        assert!(!both.join("deep").exists());
    }

    #[test]
    fn extract_selected_rejects_empty_and_out_of_range_selection() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let dest = td.path().join("out");

        let empty: [usize; 0] = [];
        assert!(extract_selected(&archive, &entries, &empty, &dest, None).is_err());
        assert!(!dest.exists());

        for out_of_range in [entries.len(), entries.len() + 7, usize::MAX] {
            let err =
                extract_selected(&archive, &entries, &[out_of_range], &dest, None).unwrap_err();
            assert!(err.to_string().contains("越界"), "unexpected error: {err}");
            assert!(!dest.exists());
        }
        // No destination and no staging directory was ever created.
        assert_eq!(dir_names(td.path()), vec!["plain.zip"]);
    }

    #[test]
    fn extract_selected_rejects_stale_snapshot() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let dest = td.path().join("out");
        let selected = [index_of(&entries, "a.txt")];

        let mut resized = entries.clone();
        resized[0].size += 1;
        let err = extract_selected(&archive, &resized, &selected, &dest, None).unwrap_err();
        assert!(err.to_string().contains("快照"), "unexpected error: {err}");

        let mut renamed = entries.clone();
        renamed[3].name = "sib/other.txt".to_string();
        let err = extract_selected(&archive, &renamed, &selected, &dest, None).unwrap_err();
        assert!(err.to_string().contains("快照"), "unexpected error: {err}");

        // A shorter snapshot is refused as well, even when its indices are valid.
        let err = extract_selected(&archive, &entries[..2], &[0], &dest, None).unwrap_err();
        assert!(
            err.to_string().contains("已变化"),
            "unexpected error: {err}"
        );

        assert!(!dest.exists());
        assert_eq!(dir_names(td.path()), vec!["plain.zip"]);
    }

    #[test]
    fn extract_selected_refuses_existing_destination() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let dest = td.path().join("out");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("keep.txt"), b"keep").unwrap();

        let err = extract_selected(
            &archive,
            &entries,
            &[index_of(&entries, "a.txt")],
            &dest,
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "unexpected error: {err}"
        );
        assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
        assert_eq!(dir_names(td.path()), vec!["out", "plain.zip"]);
    }

    #[test]
    fn extract_selected_handles_encrypted_entries_with_password() {
        let td = tempfile::tempdir().unwrap();
        let archive = encrypted_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let selected = [index_of(&entries, "secret.txt")];

        let dest = td.path().join("ok");
        extract_selected(&archive, &entries, &selected, &dest, Some(PASSWORD)).unwrap();
        assert_eq!(fs::read(dest.join("secret.txt")).unwrap(), b"top secret");
        assert!(!dest.join("other.txt").exists());

        // A wrong password fails and leaves neither a destination nor a stage.
        let wrong = td.path().join("wrong");
        let err =
            extract_selected(&archive, &entries, &selected, &wrong, Some("nope")).unwrap_err();
        assert!(err.to_string().contains("密码"), "unexpected error: {err}");
        assert!(!wrong.exists());
        assert_eq!(dir_names(td.path()), vec!["ok", "secret.zip"]);

        // Without a password the encrypted archive is refused up front.
        let missing = td.path().join("missing");
        let err = extract_selected(&archive, &entries, &selected, &missing, None).unwrap_err();
        assert!(err.to_string().contains("密码"), "unexpected error: {err}");
        assert!(!missing.exists());
    }

    #[test]
    fn parallel_extraction_preserves_nested_and_large_files() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pipeline.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for index in 0..80 {
            zip.start_file(
                format!("nested/group-{}/file-{index}.txt", index % 7),
                options,
            )
            .unwrap();
            zip.write_all(format!("payload-{index}\n").as_bytes())
                .unwrap();
        }
        let large = vec![b'L'; 256 * 1024 + 4096];
        zip.start_file("large.bin", options).unwrap();
        zip.write_all(&large).unwrap();
        zip.finish().unwrap();

        let serial = td.path().join("serial");
        let parallel = td.path().join("parallel");
        extract_zip(&archive, &serial, 1, None).unwrap();
        extract_zip(&archive, &parallel, 4, None).unwrap();
        for index in 0..80 {
            let relative = format!("nested/group-{}/file-{index}.txt", index % 7);
            let expected = format!("payload-{index}\n").into_bytes();
            assert_eq!(fs::read(serial.join(&relative)).unwrap(), expected);
            assert_eq!(fs::read(parallel.join(relative)).unwrap(), expected);
        }
        assert_eq!(fs::read(serial.join("large.bin")).unwrap(), large);
        assert_eq!(fs::read(parallel.join("large.bin")).unwrap(), large);
    }

    #[test]
    fn parallel_extraction_preserves_encryption_and_wrong_password_cleanup() {
        let td = tempfile::tempdir().unwrap();
        let archive = encrypted_archive(td.path());
        let output = td.path().join("decrypted");
        extract_zip(&archive, &output, 4, Some(PASSWORD)).unwrap();
        assert_eq!(fs::read(output.join("secret.txt")).unwrap(), b"top secret");

        let wrong = td.path().join("wrong");
        let error = extract_zip(&archive, &wrong, 4, Some("nope")).unwrap_err();
        assert!(
            error.to_string().contains("密码"),
            "unexpected error: {error}"
        );
        assert!(!wrong.exists());
        assert_eq!(dir_names(td.path()), vec!["decrypted", "secret.zip"]);
    }

    /// 解压必须把**包内文件级**进度报给回调：总数等于文件数，完成时到达 100%。
    #[test]
    fn extraction_reports_file_level_progress() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let dest = td.path().join("out");

        let seen = std::sync::Mutex::new(Vec::<(usize, usize, u64)>::new());
        extract_zip_with_progress(&archive, &dest, 4, None, &|done, total, bytes| {
            seen.lock().unwrap().push((done, total, bytes));
        })
        .unwrap();

        let events = seen.into_inner().unwrap();
        assert!(!events.is_empty(), "必须有进度回调");
        // 总数固定为文件数（目录条目不算文件）。
        assert!(
            events.iter().all(|(_, total, _)| *total == 3),
            "文件总数必须始终为 3：{events:?}"
        );
        let last = events.last().unwrap();
        assert_eq!((last.0, last.1), (3, 3), "最后必须报告 100%");
        // 字节数只增不减，且与实际落盘字节一致。
        let mut previous = 0;
        for (_, _, bytes) in &events {
            assert!(*bytes >= previous, "字节数不得回退");
            previous = *bytes;
        }
        assert_eq!(previous, 5 + 4 + 5, "已处理字节数应等于文件内容总长");
    }

    /// 进度回调里置位 `cancel`：任务返回错误，目标与暂存目录都不留下。
    #[test]
    fn controlled_extraction_cancels_from_progress_without_destination() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let dest = td.path().join("out");

        let cancel = AtomicBool::new(false);
        let result = crate::extract_controlled(
            &archive,
            &dest,
            4,
            None,
            &|done, _, _| {
                if done > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            "balanced",
            &cancel,
        );

        assert!(result.is_err(), "回调中取消必须让解压返回错误");
        assert!(!dest.exists(), "取消不得留下目标目录");
        assert_eq!(
            dir_names(td.path()),
            vec!["plain.zip"],
            "取消必须自动清理暂存目录"
        );
    }

    /// 只解压所选条目时，进度总数只算**选中的文件**，不含未选中的条目。
    #[test]
    fn selected_extraction_reports_only_selected_files() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let dest = td.path().join("out");
        let selected = [index_of(&entries, "a.txt")];

        let seen = std::sync::Mutex::new(Vec::<(usize, usize, u64)>::new());
        extract_selected_with_progress(
            &archive,
            &entries,
            &selected,
            &dest,
            None,
            &|done, total, _| {
                seen.lock().unwrap().push((done, total, 0));
            },
        )
        .unwrap();

        let events = seen.into_inner().unwrap();
        assert!(!events.is_empty(), "必须有进度回调");
        assert!(
            events.iter().all(|(_, total, _)| *total == 1),
            "总数只算选中的文件：{events:?}"
        );
        assert_eq!(events.last().unwrap().0, 1, "最后必须报告 100%");
    }

    /// 选中的条目为空目录时没有文件可写，但总数仍必须已知（0），界面按不确定
    /// 进度显示，绝不能报告一个假的百分比。
    #[test]
    fn selected_directory_reports_zero_total() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let entries = crate::list(&archive).unwrap();
        let dest = td.path().join("out");
        let selected = [index_of(&entries, "empty/")];

        let seen = std::sync::Mutex::new(Vec::<(usize, usize, u64)>::new());
        extract_selected_with_progress(
            &archive,
            &entries,
            &selected,
            &dest,
            None,
            &|done, total, _| {
                seen.lock().unwrap().push((done, total, 0));
            },
        )
        .unwrap();

        let events = seen.into_inner().unwrap();
        assert!(!events.is_empty(), "必须有进度回调");
        assert!(
            events.iter().all(|(_, total, _)| *total == 0),
            "没有文件时总数为 0：{events:?}"
        );
    }

    /// 计时剖析输出必须是一行、只含数字的合法 JSON，且各组文件数之和等于任务数。
    #[test]
    fn profiled_extraction_reports_numeric_timing_fields() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let dest = td.path().join("out");

        let json = extract_zip_profiled(
            &archive,
            &dest,
            2,
            None,
            &|_, _, _| {},
            true,
            false,
            &NO_CANCEL,
        )
        .unwrap();

        assert!(!json.contains('\n'), "剖析输出必须是单行：{json}");
        for key in [
            "\"preflight_us\":",
            "\"dirs_us\":",
            "\"work_us\":",
            "\"publish_us\":",
            "\"total_us\":",
            "\"jobs\":",
            "\"tasks\":3",
            "\"groups\":[",
        ] {
            assert!(json.contains(key), "缺少字段 {key}：{json}");
        }
        // 只含数字、键名和 JSON 标点，绝不含路径或密码。
        assert!(
            json.chars().all(|ch| {
                ch.is_ascii_digit() || ch.is_ascii_lowercase() || "{}[],:_\"".contains(ch)
            }),
            "剖析输出只能包含数字与 JSON 结构：{json}"
        );
        let files: usize = json
            .split("\"files\":")
            .skip(1)
            .map(|part| {
                part.split(|ch: char| !ch.is_ascii_digit())
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            })
            .sum();
        assert_eq!(files, 3, "各组文件数之和必须等于任务数：{json}");
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"alpha");
    }

    /// 自动并行度：任务数为 0（只有目录条目）时也必须成功，且没有任何分组。
    #[test]
    fn profiled_extraction_of_zero_files_reports_no_groups() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("dirs.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.add_directory("only/", options).unwrap();
        zip.finish().unwrap();
        let dest = td.path().join("out");

        let json = extract_zip_profiled(
            &archive,
            &dest,
            4,
            None,
            &|_, _, _| {},
            false,
            true,
            &NO_CANCEL,
        )
        .unwrap();

        assert!(json.contains("\"tasks\":0"), "任务数必须为 0：{json}");
        assert!(json.contains("\"groups\":[]"), "不得有分组：{json}");
        assert!(dest.join("only").is_dir());
    }

    /// 并行选中解压不得写出任何未选中的文件，且选中内容必须完整。
    #[test]
    fn parallel_selected_extraction_writes_only_the_selection() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("many.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for index in 0..24 {
            zip.start_file(format!("d{}/f{index}.txt", index % 3), options)
                .unwrap();
            zip.write_all(format!("payload-{index}").as_bytes())
                .unwrap();
        }
        zip.finish().unwrap();

        let entries = crate::list(&archive).unwrap();
        let selected: Vec<usize> = (0..24).filter(|index| index % 4 == 0).collect();
        let dest = td.path().join("out");
        extract_selected(&archive, &entries, &selected, &dest, None).unwrap();

        let mut written: Vec<String> = Vec::new();
        let mut stack = vec![dest.clone()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    written.push(
                        path.strip_prefix(&dest)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
        }
        written.sort();
        let mut expected: Vec<String> = (0..24)
            .filter(|index| index % 4 == 0)
            .map(|index| format!("d{}/f{index}.txt", index % 3))
            .collect();
        expected.sort();
        assert_eq!(written, expected, "只能写出选中的文件");
        for index in (0..24).filter(|index| index % 4 == 0) {
            let relative = format!("d{}/f{index}.txt", index % 3);
            assert_eq!(
                fs::read(dest.join(relative)).unwrap(),
                format!("payload-{index}").into_bytes()
            );
        }
    }

    /// CRC-32 over `data`, matching the value a ZIP central directory stores
    /// for uncompressed payloads.
    #[cfg(all(windows, feature = "gui"))]
    fn crc32(data: &[u8]) -> u32 {
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(data);
        hasher.finalize()
    }

    /// Minimal stored-only ZIP entry for handcrafted archives: the declared
    /// sizes may exceed `data` on purpose, which is how an overlapping data
    /// region is simulated.
    #[cfg(all(windows, feature = "gui"))]
    struct CraftedEntry<'a> {
        name: &'a [u8],
        data: &'a [u8],
        declared_size: u32,
        declared_compressed: u32,
    }

    /// Writes a stored-only ZIP with correct structure but caller-chosen size
    /// fields, so malformed layouts can be produced without a raw byte hex
    /// blob. Local headers and the central directory carry the same declared
    /// sizes, so only the physical data placement differs.
    #[cfg(all(windows, feature = "gui"))]
    fn craft_zip(entries: &[CraftedEntry<'_>]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut offsets: Vec<u32> = Vec::new();
        for entry in entries {
            offsets.push(u32::try_from(out.len()).unwrap());
            out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0_u16.to_le_bytes()); // flags
            out.extend_from_slice(&0_u16.to_le_bytes()); // stored
            out.extend_from_slice(&0_u16.to_le_bytes()); // time
            out.extend_from_slice(&0_u16.to_le_bytes()); // date
            out.extend_from_slice(&crc32(entry.data).to_le_bytes());
            out.extend_from_slice(&entry.declared_compressed.to_le_bytes());
            out.extend_from_slice(&entry.declared_size.to_le_bytes());
            out.extend_from_slice(&u16::try_from(entry.name.len()).unwrap().to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes()); // extra length
            out.extend_from_slice(entry.name);
            out.extend_from_slice(entry.data);
        }
        let cd_start = out.len();
        for (entry, offset) in entries.iter().zip(&offsets) {
            out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            out.extend_from_slice(&20_u16.to_le_bytes()); // version made by
            out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0_u16.to_le_bytes()); // flags
            out.extend_from_slice(&0_u16.to_le_bytes()); // stored
            out.extend_from_slice(&0_u16.to_le_bytes()); // time
            out.extend_from_slice(&0_u16.to_le_bytes()); // date
            out.extend_from_slice(&crc32(entry.data).to_le_bytes());
            out.extend_from_slice(&entry.declared_compressed.to_le_bytes());
            out.extend_from_slice(&entry.declared_size.to_le_bytes());
            out.extend_from_slice(&u16::try_from(entry.name.len()).unwrap().to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes()); // extra length
            out.extend_from_slice(&0_u16.to_le_bytes()); // comment length
            out.extend_from_slice(&0_u16.to_le_bytes()); // disk number start
            out.extend_from_slice(&0_u16.to_le_bytes()); // internal attributes
            out.extend_from_slice(&0_u32.to_le_bytes()); // external attributes
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(entry.name);
        }
        let cd_size = out.len() - cd_start;
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0_u16.to_le_bytes()); // central directory disk
        out.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&u32::try_from(cd_size).unwrap().to_le_bytes());
        out.extend_from_slice(&u32::try_from(cd_start).unwrap().to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // comment length
        out
    }

    /// Mixed-method archive: an explicit directory, a stored file and a
    /// deflated file.
    #[cfg(all(windows, feature = "gui"))]
    fn mixed_archive(dir: &Path) -> PathBuf {
        let archive = dir.join("mixed.zip");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        zip.add_directory("dir/", SimpleFileOptions::default())
            .unwrap();
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("dir/s.txt", stored).unwrap();
        zip.write_all(b"stored payload").unwrap();
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("d.txt", deflated).unwrap();
        zip.write_all(b"deflated payload deflated payload").unwrap();
        zip.finish().unwrap();
        archive
    }

    #[test]
    #[cfg(all(windows, feature = "gui"))]
    fn reclaim_plan_returns_data_only_ranges() {
        use std::io::{Seek, SeekFrom};

        let td = tempfile::tempdir().unwrap();
        let archive = mixed_archive(td.path());
        let mut zip = open_archive(&archive).unwrap();
        let (dirs, files) = reclaim_plan(&mut zip, &archive).unwrap();
        let cd_start = zip.central_directory_start();

        assert_eq!(dirs, vec![PathBuf::from("dir")]);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, PathBuf::from("dir").join("s.txt"));
        assert_eq!(files[0].size, b"stored payload".len() as u64);
        assert_eq!(files[0].crc, crc32(b"stored payload"));
        assert_eq!(files[1].path, PathBuf::from("d.txt"));
        assert_eq!(files[1].crc, crc32(b"deflated payload deflated payload"));

        // Every range stays below the central directory and never overlaps
        // another entry's range.
        let mut raw = File::open(&archive).unwrap();
        for (position, file) in files.iter().enumerate() {
            assert!(file.end <= cd_start, "range past central directory");
            assert!(file.start < file.end, "empty data range");
            for other in &files[position + 1..] {
                assert!(
                    file.end <= other.start || other.end <= file.start,
                    "reclaim ranges overlap"
                );
            }
            // A stored range reads back as its payload, proving that the range
            // is the data area and not a header.
            if file.path.ends_with("s.txt") {
                let mut data = vec![0_u8; usize::try_from(file.end - file.start).unwrap()];
                raw.seek(SeekFrom::Start(file.start)).unwrap();
                raw.read_exact(&mut data).unwrap();
                assert_eq!(data, b"stored payload");
            }
        }
    }

    #[test]
    #[cfg(all(windows, feature = "gui"))]
    fn reclaim_plan_rejects_prepended_data() {
        let td = tempfile::tempdir().unwrap();
        let archive = plain_archive(td.path());
        let original = fs::read(&archive).unwrap();
        let sfx = td.path().join("sfx.zip");
        let mut bytes = vec![0x5A_u8; 1024];
        bytes.extend_from_slice(&original);
        fs::write(&sfx, bytes).unwrap();

        let mut zip = open_archive(&sfx).unwrap();
        let err = reclaim_plan(&mut zip, &sfx).unwrap_err();
        assert!(
            err.to_string().contains("offset"),
            "unexpected error: {err}"
        );
    }

    #[test]
    #[cfg(all(windows, feature = "gui"))]
    fn reclaim_plan_rejects_overlapping_data_regions() {
        let td = tempfile::tempdir().unwrap();
        let entries = |compressed: u32| {
            [
                CraftedEntry {
                    name: b"a.txt",
                    data: b"aaaa",
                    declared_size: 4,
                    declared_compressed: 4,
                },
                CraftedEntry {
                    name: b"b.txt",
                    data: b"bbbb",
                    declared_size: compressed,
                    declared_compressed: compressed,
                },
                CraftedEntry {
                    name: b"c.txt",
                    data: b"cccc",
                    declared_size: 4,
                    declared_compressed: 4,
                },
            ]
        };

        // Control: the same handcrafted layout is accepted while every data
        // region ends exactly at the next entry.
        let sane = td.path().join("sane.zip");
        fs::write(&sane, craft_zip(&entries(4))).unwrap();
        let mut zip = open_archive(&sane).unwrap();
        let (_, files) = reclaim_plan(&mut zip, &sane).unwrap();
        assert_eq!(files.len(), 3);

        // `b.txt` claims 40 bytes of stored data but its bytes physically end
        // after 4, so its data region swallows `c.txt`'s local header.
        let overlap = td.path().join("overlap.zip");
        fs::write(&overlap, craft_zip(&entries(40))).unwrap();
        let mut zip = open_archive(&overlap).unwrap();
        let err = reclaim_plan(&mut zip, &overlap).unwrap_err();
        assert!(
            err.to_string().contains("overlap"),
            "unexpected error: {err}"
        );
    }
}
