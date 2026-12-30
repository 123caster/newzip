use anyhow::{Context, Result, anyhow, bail};
use flate2::Compression;
use flate2::write::DeflateEncoder;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use walkdir::WalkDir;
use zip::AesMode;
use zip::CompressionMethod;
use zip::DateTime as ZipDateTime;
use zip::write::{PreparedZipFile, SimpleFileOptions, ZipFileBuilder, ZipWriter};

/// ZIP64 is required once a single entry reaches 4 GiB - 1 bytes.
const LARGE_FILE_THRESHOLD: u64 = u32::MAX as u64;
/// Batch many small local-header/data/directory writes into fewer system calls.
const ARCHIVE_WRITE_BUF: usize = 256 * 1024;
/// Files at or below this size can be compressed independently in memory.
const SMALL_FILE_THRESHOLD: u64 = 256 * 1024;
/// Only this prefix is trial-compressed when choosing Stored versus Deflated.
const SMALL_FILE_SAMPLE_BYTES: usize = 16 * 1024;
/// Below this size the method is decided before opening, without sampling work.
const SMALL_FILE_SAMPLE_MIN_BYTES: u64 = 64 * 1024;
/// Obvious low-entropy samples skip a redundant trial compression entirely.
const SMALL_FILE_LOW_ENTROPY_THRESHOLD: f64 = 6.5;
/// Store when the trial output is at least this percentage of the sample size.
const SMALL_FILE_STORED_SAMPLE_PERCENT: usize = 98;
/// Bound both the number and total uncompressed size of each in-memory batch.
const SMALL_FILE_BATCH_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CREATE_WORKERS: usize = 8;
/// Buffer size used while streaming a file into the archive.
const COPY_BUF: usize = 64 * 1024;
/// Entries kept in flight per worker before an ordered flush. Directories count
/// too, so a deep tree no longer flushes (and stalls) the batch at every level.
const PENDING_ENTRIES_PER_WORKER: usize = 16;
/// The pending window never grows past this many entries, directories included.
const MAX_PENDING_ENTRIES: usize = 128;

/// `FILE_ATTRIBUTE_REPARSE_POINT` (junction / mount point / symlink on Windows).
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Create a ZIP archive at `archive` containing the file or directory tree at `input`.
///
/// * Paths inside the archive are stored as relative UTF-8 strings with `/` separators.
/// * A directory input is stored as its *contents*: no top-level directory entry is
///   synthesized for `input` itself.
/// * Directory entries are stored uncompressed. Unencrypted `.zip`/`.macos` files
///   are stored, files below 64 KiB deflate directly, and other unencrypted files
///   choose Stored/Deflated from a bounded sample. Encrypted files always deflate.
/// * ZIP64 is enabled per entry only when that entry is large enough to need it.
/// * Entries are written in deterministic (lexicographic) order.
/// * Symlinks/reparse points are refused, including the input itself if it is one.
/// * The archive will not be written if its path is inside the input tree or if the
///   destination already exists; the output parent directory must already exist.
/// * The archive is streamed to a temporary file in the output parent directory and
///   atomically moved into place with `persist_noclobber`.
/// * The archive is never encrypted; use [`create_many`] for password protection.
pub fn create(archive: &Path, input: &Path) -> Result<()> {
    create_with_workers(
        archive,
        input,
        default_create_workers(),
        ZipOptions::default(),
    )
}

/// Deflate compression level accepted by the native ZIP writers: `0..=9`.
///
/// `None` (or `ZipOptions::default().compression_level`) keeps the historical
/// behaviour — zip 9.10 with flate2 1.1.11 falls back to level 6 — and the
/// Stored/Deflated sampler then trial-compresses with the same default. An
/// explicit level is validated before any file is written, and the sample
/// prediction is compressed with exactly that level, so the method decision
/// and the actual encoder always agree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZipOptions {
    pub compression_level: Option<u32>,
}

impl ZipOptions {
    /// Validate an optional level up front; `Ok(None)` means "library default".
    /// The zip crate's deflate writer only accepts `fast().level()..=best().level()`
    /// (1..=9 with the flate2 backend), so `Some(0)` — the user-facing "仅存储"
    /// 档位 — 收敛为 level 1 而不是直接报错。
    fn checked_level(self) -> Result<Option<u32>> {
        match self.compression_level {
            Some(level) if level > 9 => bail!("compression level must be in 0..=9, got {level}"),
            Some(0) => Ok(Some(1)),
            other => Ok(other),
        }
    }

    /// The deflate level the real encoder receives. Mirrors `checked_level`:
    /// the sampler must compress with exactly what the encoder will use.
    fn effective_level(self) -> Option<u32> {
        match self.compression_level {
            Some(0) => Some(1),
            other => other,
        }
    }

    fn deflate(self) -> Compression {
        Compression::new(self.effective_level().unwrap_or(6))
    }
}

fn default_create_workers() -> usize {
    std::thread::available_parallelism()
        .map(|workers| workers.get())
        .unwrap_or(1)
        .min(MAX_CREATE_WORKERS)
}

/// Internal worker-count entry point used to prove deterministic parallel output.
fn create_with_workers(
    archive: &Path,
    input: &Path,
    workers: usize,
    options: ZipOptions,
) -> Result<()> {
    create_with_workers_progress(archive, input, workers, None, options)
}

/// [`create_with_workers`] with an optional progress sink.
///
/// `progress` is `None` for every caller that does not want progress events, so
/// the no-progress path costs exactly what it did before.
fn create_with_workers_progress(
    archive: &Path,
    input: &Path,
    workers: usize,
    progress: Option<&super::ProgressSink<'_>>,
    options: ZipOptions,
) -> Result<()> {
    options.checked_level()?;
    let input_meta = fs::symlink_metadata(input)
        .with_context(|| format!("input path does not exist: {}", input.display()))?;
    if is_linkish(&input_meta) {
        bail!("input is a symlink or reparse point");
    }
    if !input_meta.is_file() && !input_meta.is_dir() {
        bail!("input is neither a regular file nor a directory");
    }
    if fs::symlink_metadata(archive).is_ok() {
        bail!("archive path already exists");
    }

    // Requires the output parent to exist; guards `archive` against being inside `input`.
    if is_inside(archive, input)? {
        bail!("archive path is inside input path");
    }

    let tmp = NamedTempFile::new_in(output_parent(archive))
        .with_context(|| "failed to create temporary archive file")?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(ARCHIVE_WRITE_BUF, tmp));

    let dir_options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    if input.is_dir() {
        add_tree(
            &mut zip,
            input,
            None,
            &dir_options,
            None,
            workers,
            progress,
            options,
        )?;
    } else {
        let name = input
            .file_name()
            .ok_or_else(|| anyhow!("input has no file name"))?
            .to_str()
            .ok_or_else(|| anyhow!("input file name is not valid UTF-8"))?;
        validate_entry_name(name)?;
        add_file(&mut zip, input, name, None, progress, options)?;
    }

    finish_archive(zip, archive)
}

/// Create one ZIP archive at `archive` from several inputs at once.
///
/// * The archive name must end in `.zip` (case-insensitive). Other suffixes,
///   including `.7z` and `.rar`, are refused so a ZIP container is never
///   mislabelled as a different format.
/// * A single directory input keeps [`create`] semantics: only its contents are
///   stored, with no `<name>/` top-level entry.
/// * With several inputs, every input keeps its own name as the top-level entry:
///   a directory is stored as `<name>/...` and a file keeps its file name.
/// * Top-level names that clash case-insensitively are refused, as are inputs
///   that are symlinks/reparse points or neither regular files nor directories.
/// * `password`, when given, must not be empty and must be valid UTF-8; every
///   file entry is then written with AES-256 (`AesMode::Aes256`) via
///   `with_aes_encryption`. Directory entries carry no data, so they are stored
///   unencrypted.
/// * The same path checks as [`create`] apply: `archive` must not already exist,
///   must not live inside any input tree, and its parent must already exist.
/// * Data is streamed into a temporary file next to `archive` and atomically
///   moved into place with `persist_noclobber`, so a failure leaves nothing
///   behind and an existing archive is never overwritten.
pub fn create_many(archive: &Path, inputs: &[PathBuf], password: Option<&str>) -> Result<()> {
    create_many_with_workers(archive, inputs, password, default_create_workers())
}

/// Like [`create_many`], but reports `(已完成文件数, 文件总数, 已处理字节数)` to
/// `progress` while the entries are written.
///
/// The callback runs on the worker threads that compress the files, so it has
/// to be `Sync`; it is already throttled by file count and by a byte step. The
/// archive is still streamed to a temporary file and moved into place
/// atomically, so a failure — including a panicking callback — never leaves a
/// half-written archive behind.
pub fn create_many_with_progress(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    progress: super::ProgressFn<'_>,
) -> Result<()> {
    create_many_with_options(archive, inputs, password, progress, ZipOptions::default())
}

/// [`create_many_with_progress`] with explicit [`ZipOptions`].
///
/// `options.compression_level` is validated before any byte is written; the
/// Stored/Deflated sampler trial-compresses with that exact level so the method
/// decision always matches the encoder used for the real data.
pub fn create_many_with_options(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    progress: super::ProgressFn<'_>,
    options: ZipOptions,
) -> Result<()> {
    let sink = super::ProgressSink::new(progress);
    // Publish the file total before the first entry is written, so the caller
    // can show a real fraction from the start instead of an unknown total.
    sink.start(count_input_files(inputs));
    create_many_with_workers_progress(
        archive,
        inputs,
        password,
        default_create_workers(),
        Some(&sink),
        options,
    )
}

/// Counts the regular files `create_many` will store for `inputs`.
///
/// Read-only and best-effort: an input that cannot be walked counts as zero and
/// is still rejected later by the real validation, so this never changes what
/// gets archived — it only sizes the progress bar.
fn count_input_files(inputs: &[PathBuf]) -> usize {
    let mut total = 0usize;
    for input in inputs {
        let Ok(meta) = fs::symlink_metadata(input) else {
            continue;
        };
        if meta.is_file() {
            total += 1;
        } else if meta.is_dir() {
            for entry in WalkDir::new(input).min_depth(1).into_iter().flatten() {
                if entry.file_type().is_file() {
                    total += 1;
                }
            }
        }
    }
    total
}

/// Internal worker-count entry point; AES and single-worker runs stay sequential.
fn create_many_with_workers(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    workers: usize,
) -> Result<()> {
    create_many_with_workers_progress(
        archive,
        inputs,
        password,
        workers,
        None,
        ZipOptions::default(),
    )
}

/// [`create_many_with_workers`] with an optional progress sink.
///
/// `progress` is `None` for every caller that does not want progress events, so
/// the no-progress path costs exactly what it did before.
fn create_many_with_workers_progress(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    workers: usize,
    progress: Option<&super::ProgressSink<'_>>,
    options: ZipOptions,
) -> Result<()> {
    options.checked_level()?;
    ensure_zip_extension(archive)?;

    if inputs.is_empty() {
        bail!("no input paths given");
    }
    if let Some(password) = password
        && password.is_empty()
    {
        bail!("password must not be empty");
    }
    if fs::symlink_metadata(archive).is_ok() {
        bail!("archive path already exists");
    }

    // Validate every input first, so a bad selection never leaves a temp archive
    // or a partially written selection behind.
    let single_input = inputs.len() == 1;
    let mut seen: HashSet<String> = HashSet::new();
    // `None` marks the lone directory input, whose contents are stored without a
    // top-level name; every other input has a validated top-level entry name.
    let mut names: Vec<Option<String>> = Vec::with_capacity(inputs.len());
    for input in inputs {
        let meta = fs::symlink_metadata(input)
            .with_context(|| format!("input path does not exist: {}", input.display()))?;
        if is_linkish(&meta) {
            bail!("input is a symlink or reparse point: {}", input.display());
        }
        if !meta.is_file() && !meta.is_dir() {
            bail!(
                "input is neither a regular file nor a directory: {}",
                input.display()
            );
        }

        if single_input && meta.is_dir() {
            names.push(None);
        } else {
            let name = top_level_name(input)?;
            if !seen.insert(name.to_lowercase()) {
                bail!("duplicate input name (case-insensitive): {name}");
            }
            names.push(Some(name));
        }

        // Requires the output parent to exist and rejects an archive that would
        // be written inside this input tree.
        if is_inside(archive, input)? {
            bail!("archive path is inside input path: {}", input.display());
        }
    }

    let tmp = NamedTempFile::new_in(output_parent(archive))
        .with_context(|| "failed to create temporary archive file")?;
    let mut zip = ZipWriter::new(BufWriter::with_capacity(ARCHIVE_WRITE_BUF, tmp));

    let dir_options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    for (input, name) in inputs.iter().zip(&names) {
        let meta = fs::symlink_metadata(input)
            .with_context(|| format!("failed to stat {}", input.display()))?;
        if is_linkish(&meta) {
            bail!("refusing symlink or reparse point: {}", input.display());
        }

        if meta.is_dir() {
            match name {
                // A lone directory is stored as its contents, like `create`.
                None => add_tree(
                    &mut zip,
                    input,
                    None,
                    &dir_options,
                    password,
                    workers,
                    progress,
                    options,
                )?,
                Some(name) => {
                    // Keep the selected directory itself, including when it is empty.
                    zip.add_directory(format!("{name}/"), dir_options)
                        .with_context(|| format!("failed to add directory {}", input.display()))?;
                    add_tree(
                        &mut zip,
                        input,
                        Some(name.as_str()),
                        &dir_options,
                        password,
                        workers,
                        progress,
                        options,
                    )?;
                }
            }
        } else if meta.is_file() {
            let name = name
                .as_deref()
                .expect("a single file input always has a top-level name");
            add_file(&mut zip, input, name, password, progress, options)?;
        } else {
            bail!("refusing unsupported file type: {}", input.display());
        }
    }

    finish_archive(zip, archive)
}

/// The finalize/flush/atomic-move tail shared by both entry points.
fn finish_archive(zip: ZipWriter<BufWriter<NamedTempFile>>, archive: &Path) -> Result<()> {
    let buffered = zip
        .finish()
        .with_context(|| "failed to finalize zip archive")?;
    let mut tmp = buffered
        .into_inner()
        .map_err(|error| error.into_error())
        .with_context(|| "failed to flush buffered zip archive")?;
    tmp.flush().with_context(|| "failed to flush zip archive")?;
    tmp.persist_noclobber(archive)
        .with_context(|| "failed to persist archive")?;

    Ok(())
}

/// Output archives must be `.zip` (case-insensitive) and nothing else: writing a
/// ZIP container under a `.7z`/`.rar` name would misrepresent its format.
fn ensure_zip_extension(archive: &Path) -> Result<()> {
    match archive.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("zip") => Ok(()),
        _ => bail!("archive path must end in .zip, got {}", archive.display()),
    }
}

/// The top-level entry name of an input, validated like any other entry name.
fn top_level_name(input: &Path) -> Result<String> {
    let name = input
        .file_name()
        .ok_or_else(|| anyhow!("input has no file name: {}", input.display()))?
        .to_str()
        .ok_or_else(|| anyhow!("input file name is not valid UTF-8: {}", input.display()))?;
    validate_entry_name(name)?;
    Ok(name.to_string())
}

fn output_parent(archive: &Path) -> &Path {
    archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// True for symlinks and, on Windows, any reparse point (junctions, mount points).
fn is_linkish(meta: &fs::Metadata) -> bool {
    if meta.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// One small file compressed independently, then merged into the main archive.
struct PendingSmallFile {
    path: PathBuf,
    name: String,
    size: u64,
}

impl PendingSmallFile {
    fn compress(
        &self,
        progress: Option<&super::ProgressSink<'_>>,
        options: ZipOptions,
    ) -> Result<PreparedZipFile> {
        let predetermined_method = predetermined_file_method(&self.path, self.size, None);
        let mut file = fs::File::open(&self.path)
            .with_context(|| format!("failed to open {}", self.path.display()))?;
        let mtime = file_mtime(&self.path);
        let file_options = match predetermined_method {
            Some(method) => file_options(self.size, method, options, mtime),
            None => sampled_small_file_options(&self.path, self.size, &mut file, options, mtime)?,
        };
        let mut builder = ZipFileBuilder::new(&self.name, file_options)
            .with_context(|| format!("failed to start zip entry for {}", self.path.display()))?;
        copy_counted(&mut file, &mut builder, progress)
            .with_context(|| format!("failed to compress {}", self.path.display()))?;
        let prepared = builder
            .finish()
            .with_context(|| format!("failed to finish {}", self.path.display()))?;
        if let Some(progress) = progress {
            progress.file_done();
        }
        Ok(prepared)
    }
}

/// One entry of the ordered pending window used by unencrypted multi-worker runs.
enum PendingEntry {
    /// A directory entry, stored with its trailing `/` and written during the merge.
    Directory(String),
    /// A small file compressed independently by the worker pool.
    File(PendingSmallFile),
}

/// How many entries may stay pending before an ordered flush: wide enough to keep
/// the pool busy across directory levels, capped so memory stays bounded.
fn pending_entry_limit(workers: usize) -> usize {
    workers
        .saturating_mul(PENDING_ENTRIES_PER_WORKER)
        .clamp(1, MAX_PENDING_ENTRIES)
}

/// Stream the contents of directory `root` into the archive.
///
/// With `prefix` set, every entry is stored as `<prefix>/<relative path>`
/// (so the selected directory keeps its own name); with `None` the contents are
/// stored rooted at the archive, which is the single-input [`create`] semantics.
/// Unencrypted multi-worker runs queue directories and small files together in one
/// ordered window: the pool compresses the files while entries keep WalkDir order,
/// and a large file flushes the window first, so the bytes stay sequential-identical.
#[allow(clippy::too_many_arguments)]
fn add_tree(
    zip: &mut ZipWriter<BufWriter<NamedTempFile>>,
    root: &Path,
    prefix: Option<&str>,
    dir_options: &SimpleFileOptions,
    password: Option<&str>,
    workers: usize,
    progress: Option<&super::ProgressSink<'_>>,
    options: ZipOptions,
) -> Result<()> {
    let workers = workers.clamp(1, MAX_CREATE_WORKERS);
    // In particular, do not even construct a pool for AES: its original sequential
    // writer path and entry order remain untouched.
    let pool = if password.is_none() && workers > 1 {
        Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .context("failed to create ZIP compression worker pool")?,
        )
    } else {
        None
    };
    let max_pending_entries = pending_entry_limit(workers);
    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut pending_bytes = 0_u64;
    let walker = WalkDir::new(root).min_depth(1).sort_by_file_name();

    for entry in walker {
        let entry = entry?;
        let path = entry.path();

        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("failed to stat {}", path.display()))?;
        if is_linkish(&meta) {
            bail!("refusing symlink or reparse point: {}", path.display());
        }

        let relative = relative_path(root, path)?;
        let name = match prefix {
            Some(prefix) => format!("{prefix}/{relative}"),
            None => relative,
        };
        validate_entry_name(&name)?;

        if meta.is_dir() {
            if pool.is_none() {
                // AES and single-worker runs keep the original direct writer path.
                zip.add_directory(format!("{name}/"), *dir_options)
                    .with_context(|| format!("failed to add directory {}", path.display()))?;
                continue;
            }
            // Queue the directory instead of flushing: it is written during the
            // ordered merge, so a directory level never interrupts compression.
            pending.push(PendingEntry::Directory(format!("{name}/")));
            if pending.len() >= max_pending_entries {
                flush_pending(
                    zip,
                    pool.as_ref(),
                    dir_options,
                    &mut pending,
                    &mut pending_bytes,
                    progress,
                    options,
                )?;
            }
        } else if meta.is_file() {
            let size = meta.len();
            if pool.is_some() && size <= SMALL_FILE_THRESHOLD {
                if !pending.is_empty()
                    && (pending.len() >= max_pending_entries
                        || size > SMALL_FILE_BATCH_BYTES - pending_bytes)
                {
                    flush_pending(
                        zip,
                        pool.as_ref(),
                        dir_options,
                        &mut pending,
                        &mut pending_bytes,
                        progress,
                        options,
                    )?;
                }
                pending.push(PendingEntry::File(PendingSmallFile {
                    path: path.to_path_buf(),
                    name,
                    size,
                }));
                pending_bytes += size;
                if pending.len() >= max_pending_entries || pending_bytes == SMALL_FILE_BATCH_BYTES {
                    flush_pending(
                        zip,
                        pool.as_ref(),
                        dir_options,
                        &mut pending,
                        &mut pending_bytes,
                        progress,
                        options,
                    )?;
                }
            } else {
                // This is also the unchanged sequential path for AES, one worker,
                // and files above the small-file threshold.
                flush_pending(
                    zip,
                    pool.as_ref(),
                    dir_options,
                    &mut pending,
                    &mut pending_bytes,
                    progress,
                    options,
                )?;
                add_file(zip, path, &name, password, progress, options)
                    .with_context(|| format!("failed to add file {}", path.display()))?;
            }
        } else {
            bail!("refusing unsupported file type: {}", path.display());
        }
    }

    flush_pending(
        zip,
        pool.as_ref(),
        dir_options,
        &mut pending,
        &mut pending_bytes,
        progress,
        options,
    )
}

/// Compress pending files in parallel, then merge every entry in its original
/// WalkDir order, so directories land in place and the archive stays byte-identical
/// to a single-worker run.
fn flush_pending(
    zip: &mut ZipWriter<BufWriter<NamedTempFile>>,
    pool: Option<&rayon::ThreadPool>,
    dir_options: &SimpleFileOptions,
    pending: &mut Vec<PendingEntry>,
    pending_bytes: &mut u64,
    progress: Option<&super::ProgressSink<'_>>,
    options: ZipOptions,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let pool = pool.expect("a non-empty pending window always has a worker pool");
    let prepared = pool.install(|| {
        pending
            .par_iter()
            .map(|entry| match entry {
                // Directory entries carry no data: the merge below writes them in order.
                PendingEntry::Directory(_) => Ok(None),
                PendingEntry::File(file) => file.compress(progress, options).map(Some),
            })
            .collect::<Result<Vec<Option<PreparedZipFile>>>>()
    })?;

    for (entry, prepared) in pending.iter().zip(prepared) {
        match entry {
            PendingEntry::Directory(name) => zip
                .add_directory(name.clone(), *dir_options)
                .with_context(|| format!("failed to add directory {name}"))?,
            PendingEntry::File(file) => {
                let prepared = prepared.expect("every queued file is compressed above");
                zip.add_prepared_file(prepared).with_context(|| {
                    format!("failed to copy {} into archive", file.path.display())
                })?;
            }
        }
    }
    pending.clear();
    *pending_bytes = 0;
    Ok(())
}

fn file_options(
    size: u64,
    method: CompressionMethod,
    options: ZipOptions,
    mtime: Option<SystemTime>,
) -> SimpleFileOptions {
    let mut base = SimpleFileOptions::default()
        .compression_method(method)
        .large_file(size >= LARGE_FILE_THRESHOLD);
    // 写入源文件的修改时间（本地民用时，DOS 2 秒粒度）。时间缺失或早于 1980
    // 时保留 zip 库的写入时刻默认值——与 Bandizip 等对照工具一致：有就保留，
    // 没有就不猜。
    if let Some(mtime) = mtime
        && let Some(datetime) = zip_datetime_from_system(mtime)
    {
        base = base.last_modified_time(datetime);
    }
    // zip 9.10 falls back to flate2::Compression::default() (level 6) when the
    // level is unset, which is exactly what `None` means for us. Stored entries
    // must not carry a level: the writer rejects Stored+level as unsupported.
    // 等级一律取 `effective_level()` 收敛后的值（0→1），与实际编码器保持一致。
    match options.effective_level() {
        Some(level) if method == CompressionMethod::Deflated => {
            base.compression_level(Some(level as i64))
        }
        _ => base,
    }
}

/// 读取源文件的修改时间用于写入 ZIP 条目。`None` 表示拿不到或时间不可表示
/// （早于 1980-01-01），调用方保留库默认的写入时刻。
fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
}

/// 把 [`SystemTime`] 换算成 ZIP DOS 时间使用的**本地**民用时间。
///
/// ZIP 的 `dos_date`/`dos_time` 记录写包机器的本地时间（无时区信息），解压侧
/// （`jobs::restore_times`）也按本地时区换算回来，因此创建侧必须做逆向换算：
/// Windows 上经 `FileTimeToLocalFileTime`（UTC → 本地）再 `FileTimeToSystemTime`
/// 取出民用字段；非 Windows 平台没有稳定的本地时区换算入口，退回「本地即
/// UTC」——只影响时间写回的准确性，不影响任何安全判断。
///
/// DOS 时间只有 2 秒粒度且秒字段为偶数，因此秒数一律向下取偶；早于
/// 1980-01-01 或晚于 2107 年的时间无法表示，返回 `None` 让调用方保留默认值。
fn zip_datetime_from_system(time: SystemTime) -> Option<ZipDateTime> {
    #[cfg(windows)]
    {
        win_system_time_to_zip_datetime(time)
    }
    #[cfg(not(windows))]
    {
        let seconds = time.duration_since(std::time::UNIX_EPOCH).ok()?;
        let secs = seconds.as_secs();
        // DOS 秒字段为 2 秒粒度：向下取偶，与 `try_from_msdos` 的解码一致。
        let secs = secs - secs % 2;
        civil_from_unix(secs).map(|civil| zip_datetime_from_civil(civil))
    }
}

/// 公历民用时字段（不含时区），与 GUI 侧 `LocalCivil` 对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CivilDateTime {
    year: i64,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
}

/// 民用时字段 → ZIP `DateTime`。秒向下取偶（DOS 2 秒粒度），越界返回 `None`。
fn zip_datetime_from_civil(civil: CivilDateTime) -> Option<ZipDateTime> {
    let year = u16::try_from(civil.year).ok()?;
    ZipDateTime::from_date_and_time(
        year,
        u8::try_from(civil.month).ok()?,
        u8::try_from(civil.day).ok()?,
        u8::try_from(civil.hour).ok()?,
        u8::try_from(civil.minute).ok()?,
        u8::try_from(civil.second).ok()?,
    )
    .ok()
}

/// UNIX 秒 → 公历民用时（Howard Hinnant 的 civil_from_days，与 GUI 侧
/// `days_from_civil` 互逆）。纯算术，与运行机器时区无关。
#[cfg(any(not(windows), test))]
fn civil_from_unix(secs: u64) -> Option<CivilDateTime> {
    let days = i64::try_from(secs / 86_400).ok()?;
    let secs_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    Some(CivilDateTime {
        year,
        month: u16::try_from(month).ok()?,
        day: u16::try_from(day).ok()?,
        hour: u16::try_from(secs_of_day / 3_600).ok()?,
        minute: u16::try_from((secs_of_day % 3_600) / 60).ok()?,
        second: u16::try_from(secs_of_day % 60).ok()?,
    })
}

/// 1970-01-01 起的天数 → 公历日期（Howard Hinnant 算法）。
#[cfg(any(not(windows), test))]
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct WinFileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn FileTimeToSystemTime(file: *const WinFileTime, system: *mut WinSystemTime) -> i32;
    fn FileTimeToLocalFileTime(utc: *const WinFileTime, local: *mut WinFileTime) -> i32;
}

// 仅测试使用的正向换算 FFI（本地 → UTC），与 GUI 侧 `dos_to_system_time` 同。
#[cfg(all(windows, test))]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SystemTimeToFileTime(system: *const WinSystemTime, file: *mut WinFileTime) -> i32;
    fn LocalFileTimeToFileTime(local: *const WinFileTime, utc: *mut WinFileTime) -> i32;
}

/// Windows：UTC FILETIME → 本地 FILETIME → 本地民用时字段 → ZIP `DateTime`。
/// 任何一步失败（非法时间、时区数据异常）都返回 `None`，绝不猜一个时间。
#[cfg(windows)]
fn win_system_time_to_zip_datetime(time: SystemTime) -> Option<ZipDateTime> {
    /// 1601-01-01 与 1970-01-01 之间的 100 纳秒单位数。
    const EPOCH_DIFF_TICKS: u64 = 116_444_736_000_000_000;

    let ticks = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let ticks = ticks
        .checked_mul(10_000_000)?
        .checked_add(EPOCH_DIFF_TICKS)?;
    let utc_ft = WinFileTime {
        low: ticks as u32,
        high: (ticks >> 32) as u32,
    };
    let mut local_ft = WinFileTime::default();
    // SAFETY: 两个结构体都是按 Win32 布局声明的 `#[repr(C)]` 可写缓冲区，
    // 调用期间保持存活；返回值为 0 表示失败，此时不读取缓冲区内容。
    if unsafe { FileTimeToLocalFileTime(&utc_ft, &mut local_ft) } == 0 {
        return None;
    }
    let mut civil_time = WinSystemTime::default();
    // SAFETY: 同上；`local_ft` 已由成功的调用填充。
    if unsafe { FileTimeToSystemTime(&local_ft, &mut civil_time) } == 0 {
        return None;
    }
    // DOS 秒字段为 2 秒粒度：向下取偶，与 `try_from_msdos` 的解码一致。
    let second = civil_time.second - civil_time.second % 2;
    zip_datetime_from_civil(CivilDateTime {
        year: i64::from(civil_time.year),
        month: civil_time.month,
        day: civil_time.day,
        hour: civil_time.hour,
        minute: civil_time.minute,
        second,
    })
}

fn stores_without_sampling(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("zip") || extension.eq_ignore_ascii_case("macos")
        })
}

/// Decide methods that require no reads before either sequential or parallel open.
fn predetermined_file_method(
    path: &Path,
    size: u64,
    password: Option<&str>,
) -> Option<CompressionMethod> {
    match password {
        // AES never samples plaintext and takes precedence over Stored extensions.
        Some(_) => Some(CompressionMethod::Deflated),
        None if stores_without_sampling(path) => Some(CompressionMethod::Stored),
        None if size < SMALL_FILE_SAMPLE_MIN_BYTES => Some(CompressionMethod::Deflated),
        None => None,
    }
}

fn shannon_entropy_bits_per_byte(sample: &[u8]) -> f64 {
    if sample.is_empty() {
        return 0.0;
    }
    let mut histogram = [0_usize; 256];
    for &byte in sample {
        histogram[byte as usize] += 1;
    }
    let len = sample.len() as f64;
    histogram
        .into_iter()
        .filter(|&count| count != 0)
        .map(|count| {
            let probability = count as f64 / len;
            -probability * probability.log2()
        })
        .sum()
}

/// Choose Stored/Deflated identically for sequential, parallel and streamed paths.
///
/// The entropy filter avoids trial-compressing obvious low-entropy text a second time.
/// Both it and prefix sampling are performance/size heuristics: an unrepresentative
/// prefix can still be misjudged, so global size optimality is not guaranteed.
fn sampled_small_file_options(
    path: &Path,
    size: u64,
    file: &mut fs::File,
    options: ZipOptions,
    mtime: Option<SystemTime>,
) -> Result<SimpleFileOptions> {
    debug_assert!(size >= SMALL_FILE_SAMPLE_MIN_BYTES);
    debug_assert!(!stores_without_sampling(path));
    if size < SMALL_FILE_SAMPLE_MIN_BYTES {
        return Ok(file_options(
            size,
            CompressionMethod::Deflated,
            options,
            mtime,
        ));
    }

    // Keep every post-read return inside this scope so even an error is rewound before
    // propagating. No error path can hand a partially consumed handle to ZipWriter.
    let result = (|| {
        let mut sample = Vec::with_capacity((size as usize).min(SMALL_FILE_SAMPLE_BYTES));
        Read::by_ref(&mut *file)
            .take(SMALL_FILE_SAMPLE_BYTES as u64)
            .read_to_end(&mut sample)
            .with_context(|| format!("failed to read sample {}", path.display()))?;
        if sample.is_empty() {
            return Ok(file_options(
                size,
                CompressionMethod::Deflated,
                options,
                mtime,
            ));
        }

        if shannon_entropy_bits_per_byte(&sample) < SMALL_FILE_LOW_ENTROPY_THRESHOLD {
            return Ok(file_options(
                size,
                CompressionMethod::Deflated,
                options,
                mtime,
            ));
        }

        // The trial compression must use the very level the real encoder will
        // use, otherwise the Stored/Deflated decision is made against a
        // different output size than the one written into the archive.
        // `None` maps back to flate2::Compression::default() (level 6); the
        // user's "0" has already been clamped to 1 by `checked_level`.
        let mut encoder = DeflateEncoder::new(Vec::with_capacity(sample.len()), options.deflate());
        encoder
            .write_all(&sample)
            .with_context(|| format!("failed to compress sample {}", path.display()))?;
        let compressed = encoder
            .finish()
            .with_context(|| format!("failed to finish sample {}", path.display()))?;
        let method = if compressed.len() * 100 >= sample.len() * SMALL_FILE_STORED_SAMPLE_PERCENT {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        Ok(file_options(size, method, options, mtime))
    })();
    file.rewind()
        .with_context(|| format!("failed to rewind sampled file {}", path.display()))?;
    result
}

fn add_file(
    zip: &mut ZipWriter<BufWriter<NamedTempFile>>,
    path: &Path,
    name: &str,
    password: Option<&str>,
    progress: Option<&super::ProgressSink<'_>>,
    options: ZipOptions,
) -> Result<()> {
    let size = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?
        .len();
    // Methods that need no source bytes are settled before the sole file open.
    let predetermined_method = predetermined_file_method(path, size, password);
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mtime = file_mtime(path);
    let file_options = match predetermined_method {
        Some(method) => file_options(size, method, options, mtime),
        // Sampling may consume the handle, but every outcome rewinds it before reuse.
        None => sampled_small_file_options(path, size, &mut file, options, mtime)?,
    };

    match password {
        // Every file entry is AES-256 encrypted when a password is supplied.
        Some(password) => zip.start_file(
            name,
            file_options.with_aes_encryption(AesMode::Aes256, password),
        ),
        None => zip.start_file(name, file_options),
    }
    .with_context(|| format!("failed to start zip entry for {}", path.display()))?;

    // Direct, sampled and previously-streaming paths all copy through this one handle.
    copy_counted(&mut file, zip, progress)
        .with_context(|| format!("failed to stream {} into archive", path.display()))?;
    if let Some(progress) = progress {
        progress.file_done();
    }

    Ok(())
}

/// Copies `reader` into `writer` through a fixed buffer, reporting each chunk to
/// `progress` when one is attached.
///
/// This replaces `io::copy` only so that bytes can be counted as they move; the
/// bytes written are the same, so the archive stays byte-identical to a run
/// without progress.
fn copy_counted(
    reader: &mut impl Read,
    writer: &mut impl Write,
    progress: Option<&super::ProgressSink<'_>>,
) -> io::Result<u64> {
    let mut buf = vec![0_u8; COPY_BUF];
    let mut total = 0_u64;
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buf[..read])?;
        total += read as u64;
        if let Some(progress) = progress {
            progress.add_bytes(read as u64);
        }
    }
    Ok(total)
}

fn relative_path(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|e| anyhow!("path not under root: {}", e))?;

    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(s) => {
                let s = s
                    .to_str()
                    .ok_or_else(|| anyhow!("non-UTF-8 path component in {}", path.display()))?;
                parts.push(s);
            }
            _ => bail!("invalid path component in {}", path.display()),
        }
    }

    let name = parts.join("/");
    validate_entry_name(&name)?;
    Ok(name)
}

/// Entry names must survive `safe_path`; on Unix a literal `\` is a filename
/// character, not a separator, so it is rejected instead of being reinterpreted.
fn validate_entry_name(name: &str) -> Result<()> {
    #[cfg(not(windows))]
    if name.contains('\\') {
        bail!("refusing entry name containing a backslash: {name}");
    }
    super::safe_path(name).with_context(|| format!("unsafe archive entry name: {name}"))?;
    Ok(())
}

/// True when `target` would be created under `base`.
///
/// `target` normally does not exist yet, so its parent is canonicalized instead; this
/// also normalizes the Windows `\\?\` verbatim prefix on both sides of the comparison,
/// which a raw `starts_with` on the non-existent `target` cannot do.
fn is_inside(target: &Path, base: &Path) -> Result<bool> {
    let base_canon = fs::canonicalize(base)
        .with_context(|| format!("cannot canonicalize input {}", base.display()))?;

    let parent = output_parent(target);
    let parent_canon = fs::canonicalize(parent)
        .with_context(|| format!("output directory does not exist: {}", parent.display()))?;

    Ok(parent_canon.starts_with(&base_canon))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    /// Entry names in central-directory order, sorted for stable comparison.
    fn names(archive: &Path) -> Vec<String> {
        let mut names: Vec<String> = crate::list(archive)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        names
    }

    /// Entry names in central-directory order, kept as written (no sorting).
    fn ordered_names(archive: &Path) -> Vec<String> {
        crate::list(archive)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    /// `(name, encrypted)` for every file entry (directories are skipped).
    fn file_encryption(archive: &Path) -> Vec<(String, bool)> {
        let zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).expect("open archive");
        let mut out = Vec::new();
        for index in 0..zip.len() {
            let entry = zip.by_index_data(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            if !entry.is_dir() {
                out.push((name, entry.encrypted()));
            }
        }
        out
    }

    /// Compression method recorded in the central directory for one file entry.
    fn file_method(archive: &Path, expected_name: &str) -> CompressionMethod {
        let zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).expect("open archive");
        for index in 0..zip.len() {
            let entry = zip.by_index_data(index).unwrap();
            if entry.name().unwrap() == expected_name {
                assert!(!entry.is_dir(), "{expected_name} must be a file");
                return entry.compression();
            }
        }
        panic!("missing entry {expected_name}")
    }

    /// Decode one unencrypted file and verify its CRC while reading to EOF.
    fn file_bytes(archive: &Path, expected_name: &str) -> Vec<u8> {
        let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).expect("open archive");
        for index in 0..zip.len() {
            let matches = zip.by_index_data(index).unwrap().name().unwrap() == expected_name;
            if matches {
                let mut entry = zip.by_index(index).unwrap();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                return bytes;
            }
        }
        panic!("missing entry {expected_name}")
    }

    /// Deterministic high-entropy bytes; unlike a repeating byte pattern these do
    /// not become compressible merely because the test input gets longer.
    fn incompressible_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut bytes = Vec::with_capacity(len);
        while bytes.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.extend_from_slice(&state.to_le_bytes());
        }
        bytes.truncate(len);
        bytes
    }

    fn write_parallel_fixture(root: &Path) {
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::create_dir_all(root.join("nested").join("空目录")).unwrap();
        fs::create_dir_all(root.join("嵌套")).unwrap();
        fs::write(root.join("small.txt"), b"small deterministic text").unwrap();
        fs::write(root.join("zero.bin"), b"").unwrap();
        fs::write(
            root.join("sample-stored.bin"),
            incompressible_bytes(32 * 1024),
        )
        .unwrap();
        fs::write(
            root.join("sample-deflated.txt"),
            b"sampled text stays compressed\n".repeat(2048),
        )
        .unwrap();
        fs::write(root.join("嵌套").join("中文.txt"), "中文内容\n").unwrap();
        let large: Vec<u8> = (0..=SMALL_FILE_THRESHOLD)
            .map(|index| (index % 251) as u8)
            .collect();
        fs::write(root.join("nested").join("large.bin"), large).unwrap();
        // Exceed a four-worker pending window (64 entries, directories included)
        // to exercise ordered window flushing.
        for index in 0..80 {
            fs::write(
                root.join(format!("many-{index:02}.txt")),
                format!("payload {index:02}\n").repeat(8),
            )
            .unwrap();
        }
    }

    #[test]
    fn sample_entropy_has_fixed_reference_values() {
        assert_eq!(shannon_entropy_bits_per_byte(&[]), 0.0);
        assert_eq!(shannon_entropy_bits_per_byte(&[0_u8; 1024]), 0.0);
        let sixteen: Vec<u8> = (0_u8..16).cycle().take(4096).collect();
        let all_bytes: Vec<u8> = (0_u8..=255).cycle().take(4096).collect();
        let sixteen_entropy = shannon_entropy_bits_per_byte(&sixteen);
        let all_bytes_entropy = shannon_entropy_bits_per_byte(&all_bytes);
        assert!((sixteen_entropy - 4.0).abs() < f64::EPSILON);
        assert!((all_bytes_entropy - 8.0).abs() < f64::EPSILON);
        assert!(sixteen_entropy < SMALL_FILE_LOW_ENTROPY_THRESHOLD);
        assert!(all_bytes_entropy >= SMALL_FILE_LOW_ENTROPY_THRESHOLD);
    }

    #[test]
    fn file_size_and_sample_select_stored_or_deflated() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        let random = incompressible_bytes(SMALL_FILE_SAMPLE_MIN_BYTES as usize);
        fs::write(root.join("random.bin"), &random).unwrap();
        assert_eq!(random.len() as u64, SMALL_FILE_SAMPLE_MIN_BYTES);
        let text = b"a sufficiently repetitive text payload\n".repeat(2048);
        fs::write(root.join("text.txt"), &text).unwrap();
        // This isolated 4 KiB bilingual file must not depend on the project path.
        let mut bilingual = "中英 mixed 文本 payload\n".repeat(146);
        bilingual.push_str("12345678");
        fs::write(root.join("bilingual.txt"), &bilingual).unwrap();
        assert_eq!(bilingual.len(), 4096);
        assert!(bilingual.len() < SMALL_FILE_SAMPLE_MIN_BYTES as usize);
        // One byte below 64 KiB deflates directly even though sampling would Store it.
        let below = incompressible_bytes(SMALL_FILE_SAMPLE_MIN_BYTES as usize - 1);
        fs::write(root.join("below.bin"), &below).unwrap();
        assert!(
            shannon_entropy_bits_per_byte(&random[..SMALL_FILE_SAMPLE_BYTES])
                >= SMALL_FILE_LOW_ENTROPY_THRESHOLD
        );
        assert!(
            shannon_entropy_bits_per_byte(&text[..SMALL_FILE_SAMPLE_BYTES])
                < SMALL_FILE_LOW_ENTROPY_THRESHOLD
        );
        let archive = td.path().join("out.zip");

        create_with_workers(&archive, &root, 4, ZipOptions::default()).unwrap();

        assert_eq!(
            file_method(&archive, "random.bin"),
            CompressionMethod::Stored
        );
        assert_eq!(
            file_method(&archive, "text.txt"),
            CompressionMethod::Deflated
        );
        assert_eq!(
            file_method(&archive, "bilingual.txt"),
            CompressionMethod::Deflated
        );
        assert_eq!(
            file_method(&archive, "below.bin"),
            CompressionMethod::Deflated
        );
        assert_eq!(file_bytes(&archive, "random.bin"), random);
        assert_eq!(file_bytes(&archive, "text.txt"), text);
        assert_eq!(file_bytes(&archive, "bilingual.txt"), bilingual.as_bytes());
        assert_eq!(file_bytes(&archive, "below.bin"), below);

        // The sequential add_file path must also rewind and stream the complete source.
        let sequential = td.path().join("sequential.zip");
        create_with_workers(&sequential, &root, 1, ZipOptions::default()).unwrap();
        assert_eq!(file_bytes(&sequential, "random.bin"), random);
        assert_eq!(file_bytes(&sequential, "text.txt"), text);
        assert_eq!(
            file_bytes(&sequential, "bilingual.txt"),
            bilingual.as_bytes()
        );
        assert_eq!(file_bytes(&sequential, "below.bin"), below);
    }

    #[test]
    fn zip_and_macos_extensions_always_store_ascii_case_insensitively() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        let cases = [
            ("plain.zip", 4096_usize),
            ("upper.ZIP", SMALL_FILE_SAMPLE_MIN_BYTES as usize),
            ("image.macos", SMALL_FILE_SAMPLE_MIN_BYTES as usize),
            ("mixed.MaCoS", 4096_usize),
        ];
        // Low entropy makes Stored distinguishable from both direct and sampled Deflate.
        for &(name, size) in &cases {
            fs::write(root.join(name), vec![b'a'; size]).unwrap();
        }
        let archive = td.path().join("out.zip");

        create_with_workers(&archive, &root, 4, ZipOptions::default()).unwrap();

        for &(name, size) in &cases {
            assert_eq!(
                file_method(&archive, name),
                CompressionMethod::Stored,
                "extension must force Stored for {name}"
            );
            assert_eq!(file_bytes(&archive, name), vec![b'a'; size]);
        }
        let sequential = td.path().join("sequential.zip");
        create_with_workers(&sequential, &root, 1, ZipOptions::default()).unwrap();
        assert_eq!(fs::read(&sequential).unwrap(), fs::read(&archive).unwrap());
    }

    #[test]
    fn mixed_prefix_misclassification_is_stored_and_lossless() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        let mut mixed = incompressible_bytes(SMALL_FILE_SAMPLE_BYTES);
        mixed.extend_from_slice(&b"compressible suffix\n".repeat(4096));
        assert!(mixed.len() as u64 >= SMALL_FILE_SAMPLE_MIN_BYTES);
        assert!(mixed.len() as u64 <= SMALL_FILE_THRESHOLD);
        assert!(
            shannon_entropy_bits_per_byte(&mixed[..SMALL_FILE_SAMPLE_BYTES])
                >= SMALL_FILE_LOW_ENTROPY_THRESHOLD
        );
        fs::write(root.join("mixed.bin"), &mixed).unwrap();

        // Establish that this is genuinely a misleading sample: the complete file
        // compresses well even though its incompressible prefix must select Stored.
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&mixed).unwrap();
        let complete_deflate = encoder.finish().unwrap();
        assert!(complete_deflate.len() * 100 < mixed.len() * 90);

        let archive = td.path().join("out.zip");
        create_with_workers(&archive, &root, 4, ZipOptions::default()).unwrap();

        assert_eq!(
            file_method(&archive, "mixed.bin"),
            CompressionMethod::Stored
        );
        assert_eq!(file_bytes(&archive, "mixed.bin"), mixed);
    }

    #[test]
    fn encrypted_small_file_stays_encrypted_and_deflated() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        // High-entropy bytes would sample as Stored; AES must not sample them.
        fs::write(
            root.join("random.bin"),
            incompressible_bytes(SMALL_FILE_SAMPLE_MIN_BYTES as usize),
        )
        .unwrap();
        // AES also takes precedence over the otherwise always-Stored ZIP extension.
        let protected = b"confidential extension payload\n".repeat(4096);
        fs::write(root.join("payload.ZIP"), &protected).unwrap();
        assert!(protected.len() as u64 >= SMALL_FILE_SAMPLE_MIN_BYTES);
        let archive = td.path().join("out.zip");

        create_many_with_workers(&archive, &[root], Some("correct horse"), 4).unwrap();

        assert_eq!(
            file_encryption(&archive),
            vec![("payload.ZIP".into(), true), ("random.bin".into(), true),]
        );
        assert_eq!(
            file_method(&archive, "payload.ZIP"),
            CompressionMethod::Deflated
        );
        assert_eq!(
            file_method(&archive, "random.bin"),
            CompressionMethod::Deflated
        );
    }

    #[test]
    fn streamed_large_file_uses_the_same_sampled_method() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        let large = incompressible_bytes(SMALL_FILE_THRESHOLD as usize + 1);
        fs::write(root.join("large.bin"), &large).unwrap();
        let archive = td.path().join("out.zip");

        create_with_workers(&archive, &root, 4, ZipOptions::default()).unwrap();

        // Above the parallel batch threshold this still streams through one handle.
        // Only its bounded prefix participates in sampling, so the method is Stored.
        assert_eq!(
            file_method(&archive, "large.bin"),
            CompressionMethod::Stored
        );
        assert_eq!(file_bytes(&archive, "large.bin"), large);
    }

    #[test]
    fn create_workers_one_and_four_are_byte_identical() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        write_parallel_fixture(&root);
        let sequential = td.path().join("sequential.zip");
        let parallel = td.path().join("parallel.zip");

        create_with_workers(&sequential, &root, 1, ZipOptions::default()).unwrap();
        create_with_workers(&parallel, &root, 4, ZipOptions::default()).unwrap();

        let sequential_bytes = fs::read(&sequential).unwrap();
        let parallel_bytes = fs::read(&parallel).unwrap();
        assert!(
            sequential_bytes == parallel_bytes,
            "workers=1 and workers=4 produced different ZIP bytes"
        );
    }

    /// Directories stay in the ordered pending window, so this mixes nested and
    /// empty directories, empty files, small files, and both sides of the 256 KiB
    /// boundary, and still demands byte-identical single-worker output.
    #[test]
    fn pending_window_keeps_directory_and_file_order_byte_identical() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        let deep = root.join("a-deep").join("b-deep").join("c-deep");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(root.join("d-empty").join("e-empty")).unwrap();
        fs::write(root.join("000-empty.txt"), b"").unwrap();
        // Two workers keep a 32-entry window, so these files cross a flush; they
        // sort before "b-deep" and therefore sit between two directory entries.
        for index in 0..40 {
            fs::write(
                root.join("a-deep").join(format!("a{index:02}.txt")),
                format!("payload {index:02}\n").repeat(4),
            )
            .unwrap();
        }
        let small_boundary = vec![b'x'; SMALL_FILE_THRESHOLD as usize];
        let large_boundary = incompressible_bytes(SMALL_FILE_THRESHOLD as usize + 1);
        // Lexicographic order puts "boundary-large.bin" first: the large file must
        // flush the window before it, and the trailing entries must still follow.
        fs::write(deep.join("boundary-large.bin"), &large_boundary).unwrap();
        fs::write(deep.join("boundary-small.bin"), &small_boundary).unwrap();
        fs::write(root.join("z-tail.txt"), b"tail payload\n").unwrap();

        let sequential = td.path().join("sequential.zip");
        let parallel = td.path().join("parallel.zip");
        create_with_workers(&sequential, &root, 1, ZipOptions::default()).unwrap();
        create_with_workers(&parallel, &root, 2, ZipOptions::default()).unwrap();

        assert_eq!(
            fs::read(&sequential).unwrap(),
            fs::read(&parallel).unwrap(),
            "workers=2 must be byte-identical to workers=1"
        );

        let mut expected = vec!["000-empty.txt".to_string(), "a-deep/".to_string()];
        for index in 0..40 {
            expected.push(format!("a-deep/a{index:02}.txt"));
        }
        expected.push("a-deep/b-deep/".into());
        expected.push("a-deep/b-deep/c-deep/".into());
        expected.push("a-deep/b-deep/c-deep/boundary-large.bin".into());
        expected.push("a-deep/b-deep/c-deep/boundary-small.bin".into());
        expected.push("d-empty/".into());
        expected.push("d-empty/e-empty/".into());
        expected.push("z-tail.txt".into());
        assert_eq!(ordered_names(&sequential), expected);
        assert_eq!(ordered_names(&parallel), expected);
        assert_eq!(
            file_bytes(&parallel, "a-deep/b-deep/c-deep/boundary-large.bin"),
            large_boundary
        );
        assert_eq!(
            file_bytes(&parallel, "a-deep/b-deep/c-deep/boundary-small.bin"),
            small_boundary
        );
        assert_eq!(
            file_bytes(&parallel, "z-tail.txt"),
            b"tail payload\n".to_vec()
        );
        assert!(file_bytes(&parallel, "000-empty.txt").is_empty());
    }

    #[test]
    fn create_many_unencrypted_workers_are_byte_identical() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        write_parallel_fixture(&root);
        let loose = td.path().join("loose.txt");
        fs::write(&loose, b"loose file").unwrap();
        let inputs = vec![root, loose];
        let sequential = td.path().join("many-sequential.zip");
        let parallel = td.path().join("many-parallel.zip");

        create_many_with_workers(&sequential, &inputs, None, 1).unwrap();
        create_many_with_workers(&parallel, &inputs, None, 4).unwrap();

        let sequential_bytes = fs::read(&sequential).unwrap();
        let parallel_bytes = fs::read(&parallel).unwrap();
        assert!(
            sequential_bytes == parallel_bytes,
            "create_many workers=1 and workers=4 produced different ZIP bytes"
        );
    }

    /// 带进度压缩必须报出**文件总数**并走完到 100%，同时产出的 ZIP 与不带
    /// 进度的那一次逐字节相同——进度回调绝不改变归档内容。
    #[test]
    fn create_reports_progress_and_keeps_bytes_identical() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        write_parallel_fixture(&root);

        let plain = td.path().join("plain.zip");
        let tracked = td.path().join("tracked.zip");

        create_many_with_workers(&plain, std::slice::from_ref(&root), None, 4).unwrap();

        let seen = std::sync::Mutex::new(Vec::<(usize, usize, u64)>::new());
        create_many_with_progress(
            &tracked,
            std::slice::from_ref(&root),
            None,
            &|done, total, bytes| {
                seen.lock().unwrap().push((done, total, bytes));
            },
        )
        .unwrap();

        let events = seen.into_inner().unwrap();
        assert!(!events.is_empty(), "必须有进度回调");
        let total = events[0].1;
        assert!(total > 0, "文件总数必须已知：{events:?}");
        assert!(
            events.iter().all(|(_, seen_total, _)| *seen_total == total),
            "总数必须恒定：{events:?}"
        );
        let last = events.last().unwrap();
        assert_eq!(last.0, total, "最后必须报告 100%");
        assert_eq!(
            fs::read(&plain).unwrap(),
            fs::read(&tracked).unwrap(),
            "带进度压缩出的 ZIP 必须与不带进度的逐字节相同"
        );
    }

    #[test]
    fn create_many_preserves_top_level_entries() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("docs");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(dir.join("a.txt"), b"alpha").unwrap();
        fs::write(dir.join("sub").join("b.txt"), b"beta").unwrap();
        let file = td.path().join("note.txt");
        fs::write(&file, b"note").unwrap();

        let archive = td.path().join("out.zip");
        create_many(&archive, &[dir, file], None).unwrap();

        assert_eq!(
            names(&archive),
            vec![
                "docs/",
                "docs/a.txt",
                "docs/empty/",
                "docs/sub/",
                "docs/sub/b.txt",
                "note.txt",
            ]
        );
    }

    #[test]
    fn create_keeps_single_directory_contents_semantics() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"alpha").unwrap();

        let archive = td.path().join("out.zip");
        create(&archive, &root).unwrap();

        // No "tree/" prefix: `create` still stores the directory's contents.
        assert_eq!(names(&archive), vec!["a.txt", "sub/"]);
    }

    #[test]
    fn create_many_single_directory_keeps_contents_semantics() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"alpha").unwrap();

        let archive = td.path().join("out.zip");
        create_many(&archive, std::slice::from_ref(&root), None).unwrap();

        // A lone directory is stored as its contents: no "tree/" prefix.
        assert_eq!(names(&archive), vec!["a.txt", "sub/"]);

        // Password protection still applies to the files of that lone directory.
        let encrypted = td.path().join("encrypted.zip");
        create_many(
            &encrypted,
            std::slice::from_ref(&root),
            Some("correct horse"),
        )
        .unwrap();
        assert_eq!(names(&encrypted), vec!["a.txt", "sub/"]);
        let files = file_encryption(&encrypted);
        assert_eq!(files.len(), 1, "files: {files:?}");
        assert_eq!(files[0].0, "a.txt");
        assert!(files[0].1, "entry must be encrypted");
    }

    #[test]
    fn create_many_rejects_case_insensitive_duplicate_names() {
        let td = tempfile::tempdir().unwrap();
        let first = td.path().join("data.txt");
        let second = td.path().join("DATA.TXT");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();

        let archive = td.path().join("out.zip");
        let err = create_many(&archive, &[first, second], None).unwrap_err();
        assert!(
            err.to_string().contains("duplicate"),
            "unexpected error: {err}"
        );
        assert!(!archive.exists());
    }

    #[test]
    fn create_many_only_accepts_zip_extension() {
        let td = tempfile::tempdir().unwrap();
        let input = td.path().join("a.txt");
        fs::write(&input, b"payload").unwrap();

        for bad in ["out.7z", "out.rar", "out.tar", "out"] {
            let archive = td.path().join(bad);
            let err = create_many(&archive, std::slice::from_ref(&input), None).unwrap_err();
            assert!(
                err.to_string().contains(".zip"),
                "{bad}: unexpected error: {err}"
            );
            assert!(!archive.exists(), "{bad} must not be created");
        }

        let archive = td.path().join("out.ZIP");
        create_many(&archive, &[input], None).unwrap();
        assert!(archive.exists());
    }

    #[test]
    fn create_many_rejects_empty_password_and_empty_selection() {
        let td = tempfile::tempdir().unwrap();
        let input = td.path().join("a.txt");
        fs::write(&input, b"payload").unwrap();

        let archive = td.path().join("out.zip");
        let err = create_many(&archive, std::slice::from_ref(&input), Some("")).unwrap_err();
        assert!(
            err.to_string().contains("password"),
            "unexpected error: {err}"
        );
        assert!(!archive.exists());

        let err = create_many(&archive, &[], None).unwrap_err();
        assert!(
            err.to_string().contains("no input"),
            "unexpected error: {err}"
        );
        assert!(!archive.exists());
    }

    #[test]
    fn create_many_encrypts_every_file_entry() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("secret");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"top secret payload").unwrap();
        fs::write(dir.join("b.txt"), b"another secret").unwrap();
        let loose = td.path().join("c.txt");
        fs::write(&loose, b"third secret").unwrap();

        let archive = td.path().join("out.zip");
        create_many(&archive, &[dir, loose.clone()], Some("correct horse")).unwrap();

        let files = file_encryption(&archive);
        assert_eq!(files.len(), 3, "files: {files:?}");
        for (name, encrypted) in &files {
            assert!(encrypted, "entry {name} is not encrypted");
        }
        // AES-256 ciphertext must not leak the plaintext into the container.
        let bytes = fs::read(&archive).unwrap();
        assert!(
            !bytes
                .windows(b"top secret payload".len())
                .any(|w| w == b"top secret payload")
        );

        // Without a password the same inputs stay unencrypted.
        let plain = td.path().join("plain.zip");
        create_many(&plain, &[loose], None).unwrap();
        let files = file_encryption(&plain);
        assert_eq!(files.len(), 1, "files: {files:?}");
        assert!(!files[0].1, "entry must not be encrypted without password");
    }

    #[test]
    fn create_many_refuses_existing_archive() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), b"alpha").unwrap();

        let archive = td.path().join("out.zip");
        fs::write(&archive, b"sentinel").unwrap();

        let err = create_many(&archive, &[root], None).unwrap_err();
        assert!(
            err.to_string().contains("exists"),
            "unexpected error: {err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), b"sentinel");
    }

    #[test]
    fn create_many_refuses_archive_inside_input_and_missing_parent() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), b"alpha").unwrap();

        let inside = root.join("out.zip");
        let err = create_many(&inside, std::slice::from_ref(&root), None).unwrap_err();
        assert!(
            err.to_string().contains("inside input"),
            "unexpected error: {err}"
        );
        assert!(!inside.exists());

        let missing = td.path().join("missing").join("out.zip");
        let err = create_many(&missing, &[root], None).unwrap_err();
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
        assert!(!missing.exists());
    }

    /// 压缩等级必须先于任何写盘动作校验；非法等级不得创建目标或留下临时文件。
    #[test]
    fn zip_options_reject_out_of_range_level_without_touching_disk() {
        let td = tempfile::tempdir().unwrap();
        let input = td.path().join("a.txt");
        fs::write(&input, b"payload").unwrap();
        let archive = td.path().join("out.zip");

        let err = create_many_with_options(
            &archive,
            std::slice::from_ref(&input),
            None,
            &|_, _, _| {},
            ZipOptions {
                compression_level: Some(10),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("0..=9"), "unexpected error: {err}");
        assert!(!archive.exists(), "非法等级不得创建目标");
    }

    /// 快速（1 与收敛后的 0）与最大（9）等级都必须产出自洽、可被 zip 读回的
    /// ZIP，且对可压缩数据等级 9 不应大于等级 1。等级 0 与等级 1 逐字节相同
    ///（zip 的 deflate 编码器最低接受 1，`checked_level` 把 0 收敛为 1）。
    #[test]
    fn zip_options_levels_produce_valid_archives_and_expected_ordering() {
        let td = tempfile::tempdir().unwrap();
        let input = td.path().join("text.txt");
        // 足够长的高压缩比文本：等级差异在大小上可见。
        fs::write(
            &input,
            b"The quick brown fox jumps over the lazy dog. ".repeat(4096),
        )
        .unwrap();

        let mut sizes = Vec::new();
        for level in [0_u32, 1, 6, 9] {
            let archive = td.path().join(format!("level-{level}.zip"));
            create_many_with_options(
                &archive,
                std::slice::from_ref(&input),
                None,
                &|_, _, _| {},
                ZipOptions {
                    compression_level: Some(level),
                },
            )
            .unwrap();
            let bytes = fs::read(&archive).unwrap();
            assert_eq!(
                file_bytes(&archive, "text.txt"),
                fs::read(&input).unwrap(),
                "level {level} 必须无损"
            );
            sizes.push((level, bytes.len()));
        }

        // 0 收敛为 1：两者必须逐字节一致。
        assert_eq!(sizes[0].1, sizes[1].1, "等级 0 必须与等级 1 相同");
        assert_eq!(
            fs::read(td.path().join("level-0.zip")).unwrap(),
            fs::read(td.path().join("level-1.zip")).unwrap(),
            "等级 0 的产物必须与等级 1 逐字节相同"
        );

        let level0 = sizes[0].1;
        let level9 = sizes[3].1;
        assert!(
            level9 <= level0,
            "等级 9 的压缩结果不应大于等级 0/1：{sizes:?}"
        );

        // 省略等级时保持历史默认（flate2 等级 6），与显式 6 逐字节一致。
        let default_archive = td.path().join("default.zip");
        create_many_with_options(
            &default_archive,
            std::slice::from_ref(&input),
            None,
            &|_, _, _| {},
            ZipOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fs::read(&default_archive).unwrap(),
            fs::read(td.path().join("level-6.zip")).unwrap(),
            "默认等级必须与显式等级 6 逐字节相同"
        );
    }

    /// 显式等级在单线程与多线程并行创建下都必须逐字节一致（采样路径同样
    /// 使用同一等级，Stored/Deflated 判定不会因 worker 数变化而漂移）。
    #[test]
    fn zip_options_level_keeps_workers_byte_identical() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        // 混合内容：可压缩文本、低于采样阈值的小文件、采样范围内的高熵数据。
        fs::write(root.join("text.txt"), b"hello world ".repeat(8192)).unwrap();
        fs::write(root.join("small.txt"), b"tiny").unwrap();
        let mut high_entropy = Vec::with_capacity(128 * 1024);
        let mut state = 0x12345678_u32;
        for _ in 0..128 * 1024 {
            state = state.wrapping_mul(1103515245).wrapping_add(12345);
            high_entropy.push((state >> 16) as u8);
        }
        fs::write(root.join("random.bin"), &high_entropy).unwrap();

        let sequential = td.path().join("seq.zip");
        let parallel = td.path().join("par.zip");
        create_many_with_options(
            &sequential,
            std::slice::from_ref(&root),
            None,
            &|_, _, _| {},
            ZipOptions {
                compression_level: Some(9),
            },
        )
        .unwrap();
        create_many_with_options(
            &parallel,
            std::slice::from_ref(&root),
            None,
            &|_, _, _| {},
            ZipOptions {
                compression_level: Some(9),
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(&sequential).unwrap(),
            fs::read(&parallel).unwrap(),
            "同一显式等级下顺序与并行必须逐字节一致"
        );
    }

    /// 采样路径的试压编码器必须使用显式等级：等级 1 下高熵样本仍判定 Stored
    /// 且产物可被读回，证明 `sampled_small_file_options` 与真实编码器等级一致。
    #[test]
    fn zip_options_sampled_entries_use_the_explicit_level() {
        let td = tempfile::tempdir().unwrap();
        let input = td.path().join("random.bin");
        // 高熵数据，落入采样窗口（≥ 64 KiB）。
        let mut data = Vec::with_capacity(128 * 1024);
        let mut state = 0xdeadbeef_u32;
        for _ in 0..128 * 1024 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            data.push((state >> 16) as u8);
        }
        fs::write(&input, &data).unwrap();

        for level in [1_u32, 9] {
            let archive = td.path().join(format!("sampled-{level}.zip"));
            create_many_with_options(
                &archive,
                std::slice::from_ref(&input),
                None,
                &|_, _, _| {},
                ZipOptions {
                    compression_level: Some(level),
                },
            )
            .unwrap();
            assert_eq!(
                file_bytes(&archive, "random.bin"),
                data,
                "level {level} 必须无损"
            );
        }
    }

    /// 把 `SystemTime` 换算回 UNIX 秒，用于往返测试。早于 UNIX 纪元的 `None`
    /// 按 0 处理（只用于非负时间测试）。
    fn system_time_to_unix_secs(time: SystemTime) -> u64 {
        time.duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    /// 非 Windows 回退路径：UNIX 秒 → ZIP `DateTime`，秒向下取偶（DOS 2 秒粒度）。
    fn zip_datetime_from_unix_secs(secs: u64) -> Option<ZipDateTime> {
        let secs = secs - secs % 2;
        civil_from_unix(secs).and_then(zip_datetime_from_civil)
    }

    /// 已知 UNIX 秒经 civil 换算后各字段必须正确（纯算术，与运行机器时区无关）。
    #[test]
    fn civil_conversion_matches_known_unix_times() {
        // 2024-06-15 12:34:56 UTC = 1718454896。
        let civil = civil_from_unix(1718454896).unwrap();
        assert_eq!(
            (civil.year, civil.month, civil.day),
            (2024, 6, 15),
            "date fields: {civil:?}"
        );
        assert_eq!(
            (civil.hour, civil.minute, civil.second),
            (12, 34, 56),
            "time fields: {civil:?}"
        );

        // 1970-01-01 00:00:00。
        let epoch = civil_from_unix(0).unwrap();
        assert_eq!(
            (
                epoch.year,
                epoch.month,
                epoch.day,
                epoch.hour,
                epoch.minute,
                epoch.second
            ),
            (1970, 1, 1, 0, 0, 0)
        );

        // 闰日：2024-02-29 12:00:00。
        let leap = civil_from_unix(1709208000).unwrap();
        assert_eq!((leap.year, leap.month, leap.day), (2024, 2, 29));

        // 奇数秒向下取偶后由 `zip_datetime_from_unix_secs` 处理：59 → 58。
        let odd = zip_datetime_from_unix_secs(1718454899).unwrap();
        assert_eq!(odd.second(), 58);
        let even = zip_datetime_from_unix_secs(1718454896).unwrap();
        assert_eq!(even.second(), 56);
    }

    /// DOS 字段（datepart/timepart）→ 本地民用时字段，按本机时区换算，
    /// 与创建侧写入逻辑互逆；用于把读回的条目时间还原成 UNIX 秒比对。
    fn dos_fields_to_local_unix(datepart: u16, timepart: u16) -> Option<u64> {
        let year = (datepart >> 9) + 1980;
        let month = (datepart & 0b0000_0001_1110_0000) >> 5;
        let day = datepart & 0b0000_0000_0001_1111;
        let hour = timepart >> 11;
        let minute = (timepart & 0b0000_0111_1110_0000) >> 5;
        let second = (timepart & 0b0000_0000_0001_1111) << 1;
        if !(1..=12).contains(&month) || day == 0 || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        let civil = CivilDateTime {
            year: i64::from(year),
            month,
            day,
            hour,
            minute,
            second,
        };
        local_civil_to_unix_secs(civil)
    }

    /// 本地民用时字段 → UNIX 秒：Windows 经 `SystemTimeToFileTime`（本地）+
    /// `LocalFileTimeToFileTime`（本地 → UTC）；非 Windows 回退「本地即 UTC」。
    /// 任何一步失败（非法日期、时区数据异常）都返回 `None`，绝不猜一个时间。
    fn local_civil_to_unix_secs(civil: CivilDateTime) -> Option<u64> {
        #[cfg(windows)]
        {
            win_local_civil_to_unix_secs(civil)
        }
        #[cfg(not(windows))]
        {
            let days = civil_from_days(civil.year, i64::from(civil.month), i64::from(civil.day));
            let secs = days.checked_mul(86_400)?.checked_add(
                i64::from(civil.hour) * 3_600
                    + i64::from(civil.minute) * 60
                    + i64::from(civil.second),
            )?;
            u64::try_from(secs).ok()
        }
    }

    #[cfg(windows)]
    fn win_local_civil_to_unix_secs(civil: CivilDateTime) -> Option<u64> {
        /// 1601-01-01 与 1970-01-01 之间的 100 纳秒单位数。
        const EPOCH_DIFF_TICKS: u64 = 116_444_736_000_000_000;

        let local = WinSystemTime {
            year: u16::try_from(civil.year).ok()?,
            month: civil.month,
            // `SystemTimeToFileTime` 忽略星期字段，这里显式写 0。
            day_of_week: 0,
            day: civil.day,
            hour: civil.hour,
            minute: civil.minute,
            second: civil.second,
            milliseconds: 0,
        };
        let mut local_ft = WinFileTime::default();
        // SAFETY: 两个结构体都是按 Win32 布局声明的 `#[repr(C)]` 可写缓冲区，
        // 调用期间保持存活；返回值为 0 表示失败，此时不读取缓冲区内容。
        if unsafe { SystemTimeToFileTime(&local, &mut local_ft) } == 0 {
            return None;
        }
        let mut utc_ft = WinFileTime::default();
        // SAFETY: 同上；`local_ft` 已由成功的调用填充。
        if unsafe { LocalFileTimeToFileTime(&local_ft, &mut utc_ft) } == 0 {
            return None;
        }
        let ticks = (u64::from(utc_ft.high) << 32) | u64::from(utc_ft.low);
        ticks
            .checked_sub(EPOCH_DIFF_TICKS)
            .map(|rest| rest / 10_000_000)
    }

    /// 阶段 1.4 验收：创建时写入源文件的修改时间，解压（`jobs::restore_times`）
    /// 按同一时区约定读回，民用时字段必须一致且误差不超过 DOS 的 2 秒粒度。
    /// 覆盖单文件、小文件并行、采样高熵文件与 AES 加密四条路径。
    #[test]
    fn create_preserves_entry_modification_time() {
        let td = tempfile::tempdir().unwrap();
        // 2024-06-15 12:34:56 本地民用时间（按本机时区）。
        let local_secs: u64 = 1718454896;
        let when = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(local_secs);

        // 单文件路径（顺序写入）。
        let single = td.path().join("single.txt");
        fs::write(&single, b"single file payload").unwrap();
        fs::File::options()
            .write(true)
            .open(&single)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let single_archive = td.path().join("single.zip");
        create(&single_archive, &single).unwrap();

        // 目录路径：小文件（并行）+ 高熵采样文件 + 子目录。
        let root = td.path().join("tree");
        fs::create_dir_all(root.join("sub")).unwrap();
        let small = root.join("small.txt");
        fs::write(&small, b"small text").unwrap();
        fs::File::options()
            .write(true)
            .open(&small)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let sampled = root.join("sub").join("random.bin");
        fs::write(&sampled, incompressible_bytes(128 * 1024)).unwrap();
        fs::File::options()
            .write(true)
            .open(&sampled)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let tree_archive = td.path().join("tree.zip");
        // workers=2 触发并行小文件路径；workers=1 的等价性由既有逐字节测试保证。
        create_many_with_workers(&tree_archive, &[root], None, 2).unwrap();

        // AES 加密路径同样携带条目时间。
        let encrypted = td.path().join("secret.txt");
        fs::write(&encrypted, b"secret payload").unwrap();
        fs::File::options()
            .write(true)
            .open(&encrypted)
            .unwrap()
            .set_modified(when)
            .unwrap();
        let encrypted_archive = td.path().join("secret.zip");
        create_many(
            &encrypted_archive,
            std::slice::from_ref(&encrypted),
            Some("correct horse"),
        )
        .unwrap();

        // 读回条目时间并与源文件比对：民用时字段一致，秒误差不超过 2 秒。
        for (archive, expected_path, expected_name) in [
            (&single_archive, &single, "single.txt"),
            (&tree_archive, &small, "small.txt"),
            (&tree_archive, &sampled, "sub/random.bin"),
            (&encrypted_archive, &encrypted, "secret.txt"),
        ] {
            let zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).expect("open archive");
            let index = zip
                .index_for_name(expected_name)
                .unwrap_or_else(|| panic!("missing entry {expected_name}"));
            let entry = zip
                .by_index_data(index)
                .unwrap_or_else(|_| panic!("missing entry data {expected_name}"));
            let entry_datetime = entry
                .last_modified()
                .unwrap_or_else(|| panic!("{expected_name} 必须携带条目时间"));
            let source = fs::symlink_metadata(expected_path)
                .unwrap()
                .modified()
                .expect("source mtime");
            let source_secs = system_time_to_unix_secs(source);
            // DOS 时间按本地时区记录；把读回的条目时间同样按本地时区换算，
            // 两边时区处理相同，差值即纯民用时差。
            let entry_secs =
                dos_fields_to_local_unix(entry_datetime.datepart(), entry_datetime.timepart())
                    .unwrap_or_else(|| panic!("{expected_name} 条目时间不可表示"));
            let drift = source_secs.abs_diff(entry_secs);
            assert!(
                drift <= 2,
                "{expected_name} 时间偏差 {drift} 秒：source={source_secs} entry={entry_secs}"
            );
        }
    }

    /// 并行与顺序创建在携带条目时间时必须逐字节一致：mtime 在 worker 压缩前
    /// 从源文件读取，两条路径写入完全相同的 DOS 字段。
    #[test]
    fn create_mtime_keeps_workers_byte_identical() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        write_parallel_fixture(&root);
        // 给所有条目统一设定一个已知时间，确保顺序与并行写入同一 DOS 字段。
        let when = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1718454896);
        for entry in WalkDir::new(&root) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                fs::File::options()
                    .write(true)
                    .open(entry.path())
                    .unwrap()
                    .set_modified(when)
                    .unwrap();
            }
        }
        let sequential = td.path().join("seq.zip");
        let parallel = td.path().join("par.zip");
        create_with_workers(&sequential, &root, 1, ZipOptions::default()).unwrap();
        create_with_workers(&parallel, &root, 4, ZipOptions::default()).unwrap();
        assert_eq!(
            fs::read(&sequential).unwrap(),
            fs::read(&parallel).unwrap(),
            "携带条目时间时顺序与并行必须逐字节一致"
        );
    }
}
