use anyhow::{Context, Result, anyhow, bail};
use flate2::Compression;
use flate2::write::DeflateEncoder;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use walkdir::WalkDir;
use zip::AesMode;
use zip::CompressionMethod;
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
    create_with_workers(archive, input, default_create_workers())
}

fn default_create_workers() -> usize {
    std::thread::available_parallelism()
        .map(|workers| workers.get())
        .unwrap_or(1)
        .min(MAX_CREATE_WORKERS)
}

/// Internal worker-count entry point used to prove deterministic parallel output.
fn create_with_workers(archive: &Path, input: &Path, workers: usize) -> Result<()> {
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
        add_tree(&mut zip, input, None, &dir_options, None, workers)?;
    } else {
        let name = input
            .file_name()
            .ok_or_else(|| anyhow!("input has no file name"))?
            .to_str()
            .ok_or_else(|| anyhow!("input file name is not valid UTF-8"))?;
        validate_entry_name(name)?;
        add_file(&mut zip, input, name, None)?;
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

/// Internal worker-count entry point; AES and single-worker runs stay sequential.
fn create_many_with_workers(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    workers: usize,
) -> Result<()> {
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
                None => add_tree(&mut zip, input, None, &dir_options, password, workers)?,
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
                    )?;
                }
            }
        } else if meta.is_file() {
            let name = name
                .as_deref()
                .expect("a single file input always has a top-level name");
            add_file(&mut zip, input, name, password)?;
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
    fn compress(&self) -> Result<PreparedZipFile> {
        let predetermined_method = predetermined_file_method(&self.path, self.size, None);
        let mut file = fs::File::open(&self.path)
            .with_context(|| format!("failed to open {}", self.path.display()))?;
        let options = match predetermined_method {
            Some(method) => file_options(self.size, method),
            None => sampled_small_file_options(&self.path, self.size, &mut file)?,
        };
        let mut builder = ZipFileBuilder::new(&self.name, options)
            .with_context(|| format!("failed to start zip entry for {}", self.path.display()))?;
        io::copy(&mut file, &mut builder)
            .with_context(|| format!("failed to compress {}", self.path.display()))?;
        builder
            .finish()
            .with_context(|| format!("failed to finish {}", self.path.display()))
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
fn add_tree(
    zip: &mut ZipWriter<BufWriter<NamedTempFile>>,
    root: &Path,
    prefix: Option<&str>,
    dir_options: &SimpleFileOptions,
    password: Option<&str>,
    workers: usize,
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
                )?;
                add_file(zip, path, &name, password)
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
                PendingEntry::File(file) => file.compress().map(Some),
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

fn file_options(size: u64, method: CompressionMethod) -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(method)
        .large_file(size >= LARGE_FILE_THRESHOLD)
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
) -> Result<SimpleFileOptions> {
    debug_assert!(size >= SMALL_FILE_SAMPLE_MIN_BYTES);
    debug_assert!(!stores_without_sampling(path));
    if size < SMALL_FILE_SAMPLE_MIN_BYTES {
        return Ok(file_options(size, CompressionMethod::Deflated));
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
            return Ok(file_options(size, CompressionMethod::Deflated));
        }

        if shannon_entropy_bits_per_byte(&sample) < SMALL_FILE_LOW_ENTROPY_THRESHOLD {
            return Ok(file_options(size, CompressionMethod::Deflated));
        }

        // zip 9.10 uses flate2::Compression::default() when compression_level is None.
        // With flate2 1.1.11 this is level 6, so prediction and actual compression agree.
        let mut encoder =
            DeflateEncoder::new(Vec::with_capacity(sample.len()), Compression::default());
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
        Ok(file_options(size, method))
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
) -> Result<()> {
    let size = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?
        .len();
    // Methods that need no source bytes are settled before the sole file open.
    let predetermined_method = predetermined_file_method(path, size, password);
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let options = match predetermined_method {
        Some(method) => file_options(size, method),
        // Sampling may consume the handle, but every outcome rewinds it before reuse.
        None => sampled_small_file_options(path, size, &mut file)?,
    };

    match password {
        // Every file entry is AES-256 encrypted when a password is supplied.
        Some(password) => {
            zip.start_file(name, options.with_aes_encryption(AesMode::Aes256, password))
        }
        None => zip.start_file(name, options),
    }
    .with_context(|| format!("failed to start zip entry for {}", path.display()))?;

    // Direct, sampled and previously-streaming paths all copy through this one handle.
    io::copy(&mut file, zip)
        .with_context(|| format!("failed to stream {} into archive", path.display()))?;

    Ok(())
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

        create_with_workers(&archive, &root, 4).unwrap();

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
        create_with_workers(&sequential, &root, 1).unwrap();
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

        create_with_workers(&archive, &root, 4).unwrap();

        for &(name, size) in &cases {
            assert_eq!(
                file_method(&archive, name),
                CompressionMethod::Stored,
                "extension must force Stored for {name}"
            );
            assert_eq!(file_bytes(&archive, name), vec![b'a'; size]);
        }
        let sequential = td.path().join("sequential.zip");
        create_with_workers(&sequential, &root, 1).unwrap();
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
        create_with_workers(&archive, &root, 4).unwrap();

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

        create_with_workers(&archive, &root, 4).unwrap();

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

        create_with_workers(&sequential, &root, 1).unwrap();
        create_with_workers(&parallel, &root, 4).unwrap();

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
        create_with_workers(&sequential, &root, 1).unwrap();
        create_with_workers(&parallel, &root, 2).unwrap();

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
}
