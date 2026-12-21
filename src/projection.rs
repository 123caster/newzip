//! Read-only directory projection for a single archive.
//!
//! This module is the data plane for an out-of-process ProjFS provider. It is
//! deliberately independent from the GUI and from any game executable: load a
//! catalog once, then serve directory listings and byte ranges on demand.
//!
//! * Every archive name goes through [`crate::safe_path`], so traversal,
//!   absolute/UNC/ADS names and Windows device names can never become nodes.
//! * Names are compared case-insensitively; duplicate or case-clashing entries
//!   and file/directory parent conflicts are refused while loading.
//! * Explicit directory entries, implicit parents and the empty root path are
//!   all represented by [`Node`]. Children are sorted by directory name while
//!   [`Catalog::entry`] keeps the original central-directory index order.
//! * Ranges are delivered with [`crate::stream_entry`]. Files are decoded lazily
//!   into short-lived anonymous temporary files on first access, so repeated
//!   ProjFS reads do not decode the same game asset over and over. The cache is
//!   bounded (1 GiB); larger files, or files that do not fit, are streamed
//!   directly through a window writer and are never held in memory.
//! * A catalog refuses to serve data once the archive file changed after load.
//! * Per-file state makes concurrent range reads thread-safe and ensures only
//!   one thread decodes a given file at a time.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

/// Maximum number of archive entries accepted by the catalog, matching the
/// extraction limits.
const MAX_ENTRIES: usize = 1_000_000;
/// Maximum combined uncompressed size of all file entries (512 GiB).
const MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// Maximum total size of the temporary decode cache (1 GiB).
const MAX_CACHE_BYTES: u64 = 1024 * 1024 * 1024;
/// Buffer used when copying a cached range to the caller.
const READ_BUF: usize = 64 * 1024;

/// One projected file or directory.
///
/// The root directory has an empty `path`, `is_dir == true` and `index == None`.
/// Explicit archive entries carry their original central-directory `index`;
/// implicit parent directories have `index == None`.
#[derive(Debug, Clone)]
pub struct Node {
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
    pub index: Option<usize>,
}

/// Validated, read-only view of one archive.
///
/// Construction is eager only for the central directory and node tree; entry
/// data is decoded lazily by [`Catalog::write_range`]. The catalog can be shared
/// across threads (`Send + Sync`).
pub struct Catalog {
    archive: PathBuf,
    stamp: ArchiveStamp,
    nodes: HashMap<String, Node>,
    children: HashMap<String, Vec<String>>,
    by_index: Vec<Option<String>>,
    cache: Mutex<Cache>,
}

struct ParsedEntry {
    index: usize,
    key: String,
    path: PathBuf,
    size: u64,
    is_dir: bool,
}

#[derive(Clone)]
struct ArchiveStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl ArchiveStamp {
    fn read(archive: &Path) -> Result<Self> {
        let meta = fs::metadata(archive)
            .with_context(|| format!("stating archive {}", archive.display()))?;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    fn verify(&self, archive: &Path) -> Result<()> {
        let meta = fs::metadata(archive)
            .with_context(|| format!("stating archive {}", archive.display()))?;
        if meta.len() != self.len || meta.modified().ok() != self.modified {
            bail!(
                "archive {} changed after the projection catalog was loaded",
                archive.display()
            );
        }
        Ok(())
    }
}

impl Catalog {
    /// Builds a catalog from an archive recognized by [`crate::list`].
    ///
    /// The archive may be ZIP, 7z or RAR; the file signature decides, exactly
    /// like extraction and streaming. Names are sanitised, case collisions and
    /// parent conflicts are rejected, implicit directories are materialized and
    /// the root is always present as the empty path.
    pub fn load(archive: &Path) -> Result<Self> {
        let stamp = ArchiveStamp::read(archive)?;
        let entries = crate::list(archive)
            .with_context(|| format!("listing archive {}", archive.display()))?;
        if entries.len() > MAX_ENTRIES {
            bail!(
                "archive {} holds {} entries, above the limit of {MAX_ENTRIES}",
                archive.display(),
                entries.len()
            );
        }

        let entry_count = entries.len();
        let mut parsed: Vec<ParsedEntry> = Vec::with_capacity(entry_count);
        // key -> (is_dir, original archive index)
        let mut explicit: HashMap<String, (bool, usize)> = HashMap::new();
        let mut total_size: u64 = 0;

        for (index, entry) in entries.into_iter().enumerate() {
            // A tar-style "./" or empty marker names the destination root
            // itself and has no node of its own.
            if entry.is_dir {
                let marker = entry.name.trim_end_matches(['/', '\\']);
                if marker.is_empty() || marker == "." {
                    continue;
                }
            }

            let path = crate::safe_path(&entry.name).with_context(|| {
                format!(
                    "rejecting unsafe entry name {:?} in {}",
                    entry.name,
                    archive.display()
                )
            })?;
            let key = path_key(&path).ok_or_else(|| {
                anyhow!(
                    "entry name {:?} in {} has no relative projection path",
                    entry.name,
                    archive.display()
                )
            })?;

            if let Some(&(_, other_index)) = explicit.get(&key) {
                bail!(
                    "archive {} has duplicate or case-clashing entry {:?} at index {index} \
                     (first seen at index {other_index})",
                    archive.display(),
                    entry.name
                );
            }

            if !entry.is_dir {
                total_size = total_size.checked_add(entry.size).ok_or_else(|| {
                    anyhow!("total uncompressed size of {} overflows", archive.display())
                })?;
                if total_size > MAX_TOTAL_SIZE {
                    bail!(
                        "archive {} exceeds the {} GiB total size limit",
                        archive.display(),
                        MAX_TOTAL_SIZE / 1024 / 1024 / 1024
                    );
                }
            }

            explicit.insert(key.clone(), (entry.is_dir, index));
            parsed.push(ParsedEntry {
                index,
                key,
                path,
                size: entry.size,
                is_dir: entry.is_dir,
            });
        }

        // No entry may live underneath a path that is also a file.
        for entry in &parsed {
            let mut ancestor = entry.path.parent();
            while let Some(dir) = ancestor {
                if dir.as_os_str().is_empty() {
                    break;
                }
                let key = path_key(dir).ok_or_else(|| {
                    anyhow!(
                        "entry {} in {} has an invalid parent component",
                        entry.path.display(),
                        archive.display()
                    )
                })?;
                if let Some(&(is_dir, other_index)) = explicit.get(&key)
                    && !is_dir
                {
                    bail!(
                        "entry {} would require {} (file entry at index {other_index}) \
                         to be both a file and a directory",
                        entry.path.display(),
                        dir.display()
                    );
                }
                ancestor = dir.parent();
            }
        }

        let mut nodes: HashMap<String, Node> = HashMap::with_capacity(parsed.len() + 1);
        nodes.insert(
            String::new(),
            Node {
                path: PathBuf::new(),
                size: 0,
                is_dir: true,
                index: None,
            },
        );

        let mut by_index: Vec<Option<String>> = vec![None; entry_count];
        for entry in &parsed {
            nodes.insert(
                entry.key.clone(),
                Node {
                    path: entry.path.clone(),
                    size: if entry.is_dir { 0 } else { entry.size },
                    is_dir: entry.is_dir,
                    index: Some(entry.index),
                },
            );
            by_index[entry.index] = Some(entry.key.clone());
        }

        // Materialize every parent directory that no entry names explicitly.
        for entry in &parsed {
            let mut ancestor = entry.path.parent();
            while let Some(dir) = ancestor {
                if dir.as_os_str().is_empty() {
                    break;
                }
                let key = path_key(dir).ok_or_else(|| {
                    anyhow!(
                        "entry {} in {} has an invalid parent component",
                        entry.path.display(),
                        archive.display()
                    )
                })?;
                nodes.entry(key).or_insert_with(|| Node {
                    path: dir.to_path_buf(),
                    size: 0,
                    is_dir: true,
                    index: None,
                });
                ancestor = dir.parent();
            }
        }

        // Build child lists keyed by parent path. Keys are already lowercased,
        // so sorting by the final key component sorts names case-insensitively.
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for key in nodes.keys() {
            if key.is_empty() {
                continue;
            }
            let parent = match key.rfind('/') {
                Some(position) => &key[..position],
                None => "",
            };
            children
                .entry(parent.to_string())
                .or_default()
                .push(key.clone());
        }
        for list in children.values_mut() {
            list.sort_unstable_by(|a, b| child_name(a).cmp(child_name(b)).then_with(|| a.cmp(b)));
        }

        Ok(Self {
            archive: archive.to_path_buf(),
            stamp,
            nodes,
            children,
            by_index,
            cache: Mutex::new(Cache::default()),
        })
    }

    /// Looks up a path relative to the archive root.
    ///
    /// Matching is case-insensitive and accepts both `/` and `\` separators.
    /// The empty path, `"."`, or a trailing separator resolve directories. Paths
    /// containing `..`, absolute paths and drive/UNC prefixes never resolve.
    pub fn lookup(&self, path: &Path) -> Option<&Node> {
        let key = path_key(path)?;
        self.nodes.get(&key)
    }

    /// Returns the children of a directory, sorted case-insensitively by name.
    ///
    /// Non-directories, missing paths and invalid paths yield an empty vector.
    pub fn children(&self, path: &Path) -> Vec<&Node> {
        let Some(key) = path_key(path) else {
            return Vec::new();
        };
        let Some(node) = self.nodes.get(&key) else {
            return Vec::new();
        };
        if !node.is_dir {
            return Vec::new();
        }
        self.children
            .get(&key)
            .map(|keys| keys.iter().filter_map(|key| self.nodes.get(key)).collect())
            .unwrap_or_default()
    }

    /// Returns the node for an original archive entry index.
    ///
    /// Directory or file entries that exist explicitly are returned with their
    /// original index; skipped root markers have no node and yield `None`.
    pub fn entry(&self, index: usize) -> Option<&Node> {
        self.by_index
            .get(index)?
            .as_ref()
            .and_then(|key| self.nodes.get(key))
    }

    /// Streams exactly `[offset, offset + len)` of a file to `out`.
    ///
    /// The requested range must lie within the declared entry size. Small files
    /// are decoded once into a temporary cache file and then served from it;
    /// large files (or files that do not fit in the 1 GiB cache budget) are
    /// streamed directly through [`crate::stream_entry`] and a window writer,
    /// so no complete file is ever buffered in memory. The archive stamp is
    /// checked before every range, and a changed archive is refused.
    pub fn write_range(
        &self,
        path: &Path,
        offset: u64,
        len: usize,
        out: &mut dyn Write,
    ) -> Result<()> {
        let key = path_key(path)
            .ok_or_else(|| anyhow!("invalid projection path {:?}", path.display().to_string()))?;
        let node = self
            .nodes
            .get(&key)
            .ok_or_else(|| anyhow!("projection path {} does not exist", path.display()))?;
        if node.is_dir {
            bail!("projection path {} is a directory", path.display());
        }
        let index = node.index.ok_or_else(|| {
            anyhow!(
                "projection path {} has no archive entry to stream",
                path.display()
            )
        })?;
        let len_u64 =
            u64::try_from(len).map_err(|_| anyhow!("requested range length {len} exceeds u64"))?;
        let end = offset
            .checked_add(len_u64)
            .ok_or_else(|| anyhow!("requested range {offset}+{len_u64} overflows"))?;
        if end > node.size {
            bail!(
                "range {offset}..{end} is outside {} (declared size {})",
                path.display(),
                node.size
            );
        }

        self.stamp.verify(&self.archive)?;
        if len == 0 {
            return Ok(());
        }

        if let Some((entry, created)) = self.acquire_cache(&key, node.size) {
            if created && let Err(error) = self.fill_cache(&entry, index) {
                self.discard_cache(&key, &entry);
                return Err(error);
            }
            return read_cached(&entry, offset, len, out)
                .with_context(|| format!("reading cached range from {}", path.display()));
        }

        self.stream_range_from_archive(index, offset, len_u64, out)
            .with_context(|| format!("streaming range from {}", path.display()))
    }

    /// Returns an existing cached file or reserves capacity for a new one.
    ///
    /// `created == true` means the caller must decode the entry and publish it
    /// through [`Self::fill_cache`]. Returns `None` when the file is larger than
    /// the cache or the remaining budget is too small, in which case the caller
    /// streams the range directly.
    fn acquire_cache(&self, key: &str, size: u64) -> Option<(Arc<CacheEntry>, bool)> {
        if size == 0 || size > MAX_CACHE_BYTES {
            return None;
        }
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = cache.entries.get(key) {
            return Some((entry.clone(), false));
        }
        let new_total = cache.reserved.checked_add(size)?;
        if new_total > MAX_CACHE_BYTES {
            return None;
        }
        let entry = Arc::new(CacheEntry {
            inner: Mutex::new(CacheInner {
                file: None,
                decoding: true,
                error: None,
            }),
            ready: Condvar::new(),
            size,
        });
        cache.entries.insert(key.to_string(), entry.clone());
        cache.reserved = new_total;
        Some((entry, true))
    }

    /// Decodes one file completely into an anonymous temporary file and makes
    /// it visible to all waiters. Only the creator thread runs the decoder.
    fn fill_cache(&self, entry: &Arc<CacheEntry>, index: usize) -> Result<()> {
        let result = (|| -> Result<File> {
            let mut file =
                tempfile::tempfile().context("creating a temporary projection cache file")?;
            crate::stream_entry(&self.archive, index, None, &mut file).with_context(|| {
                format!("decoding entry {index} from {}", self.archive.display())
            })?;
            file.flush().context("flushing projection cache file")?;
            let actual = file
                .metadata()
                .context("stating projection cache file")?
                .len();
            if actual != entry.size {
                bail!(
                    "decoded {actual} bytes into the projection cache, expected {}",
                    entry.size
                );
            }
            Ok(file)
        })();

        let mut inner = entry
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match result {
            Ok(file) => {
                inner.file = Some(Arc::new(file));
                inner.decoding = false;
                entry.ready.notify_all();
                Ok(())
            }
            Err(error) => {
                inner.error = Some(format!("{error:#}"));
                inner.decoding = false;
                entry.ready.notify_all();
                Err(error)
            }
        }
    }

    /// Drops a failed cache reservation so a later access can retry.
    fn discard_cache(&self, key: &str, entry: &Arc<CacheEntry>) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let same = cache
            .entries
            .get(key)
            .is_some_and(|existing| Arc::ptr_eq(existing, entry));
        if same {
            cache.entries.remove(key);
            cache.reserved = cache.reserved.saturating_sub(entry.size);
        }
    }

    /// Direct, uncached streaming path used for large files and when the cache
    /// budget is exhausted. The window writer discards bytes outside the
    /// requested range, so the caller receives exactly `len` bytes.
    fn stream_range_from_archive(
        &self,
        index: usize,
        offset: u64,
        len: u64,
        out: &mut dyn Write,
    ) -> Result<()> {
        let mut writer = WindowWriter::new(offset, len, out);
        crate::stream_entry(&self.archive, index, None, &mut writer)
            .with_context(|| format!("streaming entry {index} from {}", self.archive.display()))?;
        if writer.written != len {
            bail!(
                "streamed {} bytes for a requested range of {len}",
                writer.written
            );
        }
        Ok(())
    }
}

#[derive(Default)]
struct Cache {
    entries: HashMap<String, Arc<CacheEntry>>,
    reserved: u64,
}

struct CacheEntry {
    inner: Mutex<CacheInner>,
    ready: Condvar,
    size: u64,
}

struct CacheInner {
    file: Option<Arc<File>>,
    decoding: bool,
    error: Option<String>,
}

/// Waits for the per-file decode to finish, then copies the requested range.
fn read_cached(
    entry: &Arc<CacheEntry>,
    offset: u64,
    len: usize,
    out: &mut dyn Write,
) -> Result<()> {
    let file = {
        let mut inner = entry
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            if let Some(file) = &inner.file {
                break file.clone();
            }
            if let Some(error) = &inner.error {
                return Err(anyhow!("projection cache decode failed: {error}"));
            }
            if inner.decoding {
                inner = entry
                    .ready
                    .wait(inner)
                    .unwrap_or_else(|poison| poison.into_inner());
            } else {
                return Err(anyhow!("projection cache is not ready"));
            }
        }
    };

    let mut remaining = len;
    let mut position = offset;
    let chunk = len.clamp(1, READ_BUF);
    let mut buffer = vec![0_u8; chunk];
    while remaining > 0 {
        let want = remaining.min(buffer.len());
        let read = match read_file_at(&file, &mut buffer[..want], position) {
            Ok(0) => bail!("projection cache ended before the requested range was complete"),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(anyhow!(
                    "reading projection cache at offset {position}: {error}"
                ));
            }
        };
        out.write_all(&buffer[..read])
            .context("writing a projected range")?;
        remaining -= read;
        position = position
            .checked_add(read as u64)
            .ok_or_else(|| anyhow!("projection cache offset overflow"))?;
    }
    Ok(())
}

#[cfg(windows)]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(unix)]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(not(any(windows, unix)))]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    file.read(buf)
}

/// Writer that forwards only the requested byte window and discards the rest.
///
/// Streaming an entry still needs decoding from its start, but this writer keeps
/// memory use constant and never exposes bytes outside the requested range.
struct WindowWriter<'a> {
    offset: u64,
    end: u64,
    position: u64,
    written: u64,
    out: &'a mut dyn Write,
}

impl<'a> WindowWriter<'a> {
    fn new(offset: u64, len: u64, out: &'a mut dyn Write) -> Self {
        Self {
            offset,
            end: offset.saturating_add(len),
            position: 0,
            written: 0,
            out,
        }
    }
}

impl Write for WindowWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let start = self.position;
        let end = start.checked_add(buf.len() as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "projection stream position overflow",
            )
        })?;
        let from = self.offset.max(start);
        let to = self.end.min(end);
        if from < to {
            let lo = usize::try_from(from - start).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "projection window offset overflow",
                )
            })?;
            let hi = usize::try_from(to - start).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "projection window offset overflow",
                )
            })?;
            self.out.write_all(&buf[lo..hi])?;
            self.written += (hi - lo) as u64;
        }
        self.position = end;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Normalises a relative path into a lowercase, `/`-separated lookup key.
///
/// Empty input and `"."` map to the root key `""`. Traversal, absolute paths and
/// drive/UNC prefixes are rejected by returning `None`.
fn path_key(path: &Path) -> Option<String> {
    let mut key = String::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
            Component::CurDir => {}
            Component::Normal(part) => {
                let text = part.to_str()?;
                for segment in text.split(['/', '\\']) {
                    if segment.is_empty() || segment == "." {
                        continue;
                    }
                    if segment == ".." {
                        return None;
                    }
                    if !key.is_empty() {
                        key.push('/');
                    }
                    key.extend(segment.chars().flat_map(char::to_lowercase));
                }
            }
        }
    }
    Some(key)
}

fn child_name(key: &str) -> &str {
    match key.rfind('/') {
        Some(position) => &key[position + 1..],
        None => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn write_zip(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (name, data) in entries {
            match data {
                Some(bytes) => {
                    zip.start_file(*name, zip::write::SimpleFileOptions::default())
                        .unwrap();
                    zip.write_all(bytes).unwrap();
                }
                None => {
                    zip.add_directory(*name, zip::write::SimpleFileOptions::default())
                        .unwrap();
                }
            }
        }
        zip.finish().unwrap().sync_all().unwrap();
    }

    fn payload(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|index| (index as u8).wrapping_mul(73).wrapping_add(seed))
            .collect()
    }

    fn read_range(catalog: &Catalog, path: &Path, offset: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        catalog.write_range(path, offset, len, &mut out).unwrap();
        out
    }

    fn names(nodes: &[&Node]) -> Vec<String> {
        nodes
            .iter()
            .map(|node| {
                node.path
                    .file_name()
                    .expect("child has a file name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn build_game_archive(td: &tempfile::TempDir) -> std::path::PathBuf {
        let root = td.path().join("game");
        fs::create_dir_all(root.join("levels").join("level1")).unwrap();
        fs::create_dir_all(root.join("levels").join("level2")).unwrap();
        fs::create_dir_all(root.join("saves")).unwrap();
        fs::write(root.join("readme.txt"), b"newzip projection demo").unwrap();
        fs::write(
            root.join("levels").join("level1").join("map.bin"),
            payload(200_000, 11),
        )
        .unwrap();
        fs::write(
            root.join("levels").join("level2").join("map.bin"),
            payload(150_000, 99),
        )
        .unwrap();
        fs::write(
            root.join("saves").join("slot1.sav"),
            b"SAVE-DATA-0123456789",
        )
        .unwrap();
        let archive = td.path().join("game.zip");
        crate::create(&archive, &root).unwrap();
        archive
    }

    #[test]
    fn catalog_builds_sorted_tree_and_keeps_archive_indices() {
        let td = tempfile::tempdir().unwrap();
        let archive = build_game_archive(&td);
        let catalog = Catalog::load(&archive).unwrap();

        let root = catalog.lookup(Path::new("")).expect("root exists");
        assert!(root.is_dir);
        assert_eq!(root.path, PathBuf::new());
        assert!(catalog.lookup(Path::new("levels/level1/map.bin")).is_some());
        assert!(
            catalog
                .lookup(Path::new("LEVELS\\Level1\\MAP.BIN"))
                .is_some()
        );

        assert_eq!(
            names(&catalog.children(Path::new(""))),
            vec!["levels", "readme.txt", "saves"]
        );
        assert_eq!(
            names(&catalog.children(Path::new("levels"))),
            vec!["level1", "level2"]
        );
        assert!(catalog.children(Path::new("readme.txt")).is_empty());

        let listed = crate::list(&archive).unwrap();
        for (index, entry) in listed.iter().enumerate() {
            let node = catalog.entry(index).expect("explicit entry has a node");
            assert_eq!(node.path, crate::safe_path(&entry.name).unwrap());
            assert_eq!(node.is_dir, entry.is_dir);
            assert_eq!(node.index, Some(index));
        }
        assert!(catalog.entry(listed.len()).is_none());
    }

    #[test]
    fn range_reads_deliver_only_the_requested_window() {
        let td = tempfile::tempdir().unwrap();
        let archive = build_game_archive(&td);
        let catalog = Catalog::load(&archive).unwrap();
        let first = payload(200_000, 11);
        let second = payload(150_000, 99);

        assert!(catalog.cache.lock().unwrap().entries.is_empty());
        for &(offset, len) in &[(0_usize, 16_usize), (1234, 4096), (199_903, 97)] {
            assert_eq!(
                read_range(
                    &catalog,
                    Path::new("levels/level1/map.bin"),
                    offset as u64,
                    len
                )
                .as_slice(),
                &first[offset..offset + len]
            );
        }
        // All three reads share one lazily decoded temporary file.
        assert_eq!(catalog.cache.lock().unwrap().entries.len(), 1);

        assert_eq!(
            read_range(&catalog, Path::new("levels/level2/map.bin"), 77, 512).as_slice(),
            &second[77..589]
        );
        assert_eq!(catalog.cache.lock().unwrap().entries.len(), 2);

        assert_eq!(
            read_range(&catalog, Path::new("saves/slot1.sav"), 5, 5).as_slice(),
            &b"DATA-"[..]
        );
    }

    #[test]
    fn direct_window_stream_matches_requested_slice() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let data = payload(10_000, 3);
        write_zip(&archive, &[("pack.bin", Some(data.as_slice()))]);

        let catalog = Catalog::load(&archive).unwrap();
        let index = catalog
            .lookup(Path::new("pack.bin"))
            .and_then(|node| node.index)
            .unwrap();
        for &(offset, len) in &[(0_u64, 1_usize), (123, 4567), (9999, 1)] {
            let mut out = Vec::new();
            catalog
                .stream_range_from_archive(index, offset, len as u64, &mut out)
                .unwrap();
            assert_eq!(
                out.as_slice(),
                &data[offset as usize..offset as usize + len]
            );
        }
    }

    #[test]
    fn rejects_illegal_paths_and_out_of_bounds_ranges() {
        let td = tempfile::tempdir().unwrap();
        let archive = build_game_archive(&td);
        let catalog = Catalog::load(&archive).unwrap();

        for bad in [
            "../secret",
            "/etc/passwd",
            "C:/windows/system32",
            "levels/../../readme.txt",
            "levels/../saves/slot1.sav",
        ] {
            assert!(catalog.lookup(Path::new(bad)).is_none(), "lookup {bad}");
            let mut out = Vec::new();
            assert!(
                catalog.write_range(Path::new(bad), 0, 1, &mut out).is_err(),
                "write_range {bad}"
            );
        }

        let size = catalog.lookup(Path::new("readme.txt")).unwrap().size;
        let mut out = Vec::new();
        assert!(
            catalog
                .write_range(Path::new("readme.txt"), size, 1, &mut out)
                .is_err()
        );
        assert!(
            catalog
                .write_range(
                    Path::new("readme.txt"),
                    0,
                    usize::try_from(size).unwrap() + 1,
                    &mut out
                )
                .is_err()
        );
        assert!(
            catalog
                .write_range(Path::new("levels"), 0, 0, &mut out)
                .is_err()
        );
        catalog
            .write_range(Path::new("readme.txt"), 0, 0, &mut out)
            .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn rejects_unsafe_entry_names() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("unsafe.zip");
        write_zip(&archive, &[("../evil.txt", Some(&b"escape"[..]))]);
        assert!(Catalog::load(&archive).is_err());
    }

    #[test]
    fn rejects_case_collisions_and_file_directory_conflicts() {
        let td = tempfile::tempdir().unwrap();

        let case = td.path().join("case.zip");
        write_zip(
            &case,
            &[
                ("A.txt", Some(&b"upper"[..])),
                ("a.txt", Some(&b"lower"[..])),
            ],
        );
        assert!(Catalog::load(&case).is_err());

        let parent = td.path().join("parent.zip");
        write_zip(
            &parent,
            &[("a", Some(&b"file"[..])), ("a/b", Some(&b"child"[..]))],
        );
        assert!(Catalog::load(&parent).is_err());

        let both = td.path().join("both.zip");
        write_zip(&both, &[("a/", None), ("a", Some(&b"file"[..]))]);
        assert!(Catalog::load(&both).is_err());
    }

    #[test]
    fn materializes_implicit_directories_and_empty_root() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("implicit.zip");
        let data = b"deep content";
        write_zip(&archive, &[("deep/nested/file.bin", Some(&data[..]))]);
        assert_eq!(crate::list(&archive).unwrap().len(), 1);

        let catalog = Catalog::load(&archive).unwrap();
        assert_eq!(names(&catalog.children(Path::new(""))), vec!["deep"]);
        assert_eq!(names(&catalog.children(Path::new("deep"))), vec!["nested"]);
        let nested = catalog.lookup(Path::new("DEEP/NESTED")).unwrap();
        assert!(nested.is_dir);
        assert_eq!(nested.index, None);

        let file = catalog.entry(0).unwrap();
        assert_eq!(file.index, Some(0));
        assert_eq!(
            read_range(&catalog, Path::new("deep/nested/file.bin"), 0, data.len()).as_slice(),
            &data[..]
        );
        assert!(catalog.entry(1).is_none());
    }

    #[test]
    fn sorts_children_case_insensitively() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("sorted.zip");
        write_zip(
            &archive,
            &[
                ("zeta/x.bin", Some(&b"z"[..])),
                ("Alpha/y.bin", Some(&b"a"[..])),
                ("middle/z.bin", Some(&b"m"[..])),
            ],
        );
        let catalog = Catalog::load(&archive).unwrap();
        assert_eq!(
            names(&catalog.children(Path::new(""))),
            vec!["Alpha", "middle", "zeta"]
        );
    }

    #[test]
    fn refuses_ranges_after_the_archive_changes() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("saves.zip");
        write_zip(&archive, &[("saves/slot1.sav", Some(&b"save data"[..]))]);
        let catalog = Catalog::load(&archive).unwrap();
        assert_eq!(
            read_range(&catalog, Path::new("saves/slot1.sav"), 0, 4).as_slice(),
            &b"save"[..]
        );

        let mut file = OpenOptions::new().append(true).open(&archive).unwrap();
        file.write_all(b"tamper").unwrap();
        file.sync_all().unwrap();

        let mut out = Vec::new();
        assert!(
            catalog
                .write_range(Path::new("saves/slot1.sav"), 0, 4, &mut out)
                .is_err()
        );
    }

    #[test]
    fn concurrent_range_reads_are_consistent_and_decode_once() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Catalog>();

        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let data = payload(256 * 1024, 7);
        write_zip(&archive, &[("assets/pack.bin", Some(data.as_slice()))]);
        let catalog = Arc::new(Catalog::load(&archive).unwrap());

        let mut handles = Vec::new();
        for thread in 0..8_usize {
            let catalog = Arc::clone(&catalog);
            let expected = data.clone();
            handles.push(std::thread::spawn(move || {
                for round in 0..16_usize {
                    let offset = (thread * 7919 + round * 104_729) % (expected.len() - 512);
                    let len = 512;
                    let mut out = Vec::new();
                    catalog
                        .write_range(Path::new("assets/pack.bin"), offset as u64, len, &mut out)
                        .unwrap();
                    assert_eq!(out.as_slice(), &expected[offset..offset + len]);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(catalog.cache.lock().unwrap().entries.len(), 1);
    }

    #[test]
    fn limits_match_the_public_contract() {
        assert_eq!(MAX_ENTRIES, 1_000_000);
        assert_eq!(MAX_TOTAL_SIZE, 512 * 1024 * 1024 * 1024);
        assert_eq!(MAX_CACHE_BYTES, 1024 * 1024 * 1024);
    }
}
