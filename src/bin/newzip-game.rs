//! NewZip Windows game helper.
//!
//! This process is started by the GUI only after the user explicitly confirms
//! an executable entry. It projects the confirmed archive through Windows
//! ProjFS, verifies the selected executable against the archive and hydrates it
//! completely *before* creating the game process, launches the executable from
//! the projection (with its own directory as the working directory), waits for
//! the game and every descendant process, then removes only untouched, hydrated
//! placeholders that were actually read.
//!
//! Setting `NEWZIP_DIAGNOSTICS=1` prints Chinese stage markers to stderr:
//! provider start, executable prefetch done, launch start, game exit, descendant
//! wait and cleanup done.
//!
//! `--probe` performs a small end-to-end self test without executing anything:
//! it reads two projected files, writes a new archive into a run-unique
//! directory under the temp root (existing files are never deleted or
//! overwritten), removes the clean hydrated placeholders, restarts the ProjFS
//! session and verifies that the new archive is still present and readable.

#[cfg(not(windows))]
fn main() {
    eprintln!("newzip-game 仅支持 Windows。");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(game::run());
}

#[cfg(windows)]
mod game {
    use anyhow::{Context, Result, anyhow, bail};
    use newzip::projection::{Catalog, Node};
    use projfs_rs::{
        DirectoryEntry, FileDataWriter, OnDiskFileState, PlaceholderInfo, ProjFsError,
        ProjFsProvider, VirtualizationSession,
    };
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;
    use std::ffi::{OsStr, OsString, c_void};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::mem::{MaybeUninit, size_of};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Component, Path, PathBuf};
    use std::process::{self, Command};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JobObjectBasicAccountingInformation, QueryInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// Size of each block handed to the ProjFS data writer. Catalog output is
    /// re-blocked at this boundary, so memory use stays bounded while the
    /// catalog is decoded only once per read callback.
    const CHUNK: usize = 1024 * 1024;
    /// `FILE_ATTRIBUTE_REPARSE_POINT`; symlinks and junctions carry it.
    const REPARSE_POINT: u32 = 0x0400;
    /// `DELETE` access, needed together with `FILE_FLAG_DELETE_ON_CLOSE`.
    const DELETE_ACCESS: u32 = 0x0001_0000;
    /// `GENERIC_READ`.
    const GENERIC_READ_ACCESS: u32 = 0x8000_0000;
    /// `GENERIC_WRITE`.
    const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;
    /// `OPEN_ALWAYS`.
    const OPEN_ALWAYS_DISPOSITION: u32 = 4;
    /// `FILE_ATTRIBUTE_NORMAL`.
    const FILE_ATTRIBUTE_NORMAL_VALUE: u32 = 0x80;
    /// `FILE_FLAG_DELETE_ON_CLOSE`; the lock disappears with its handle.
    const FILE_FLAG_DELETE_ON_CLOSE_VALUE: u32 = 0x0400_0000;
    /// How long to wait for game descendants to leave the Job Object.
    const JOB_WAIT: Duration = Duration::from_secs(120);

    pub fn run() -> i32 {
        match run_inner() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("newzip-game 错误：{error:#}");
                1
            }
        }
    }

    /// True when the caller asked for stderr stage markers with
    /// `NEWZIP_DIAGNOSTICS=1`. Unset, empty or any other value stays silent.
    fn diagnostics_enabled() -> bool {
        std::env::var_os("NEWZIP_DIAGNOSTICS").is_some_and(|value| value.to_str() == Some("1"))
    }

    /// Prints one Chinese stage marker to stderr when diagnostics are enabled.
    fn diagnostics(stage: &str) {
        if diagnostics_enabled() {
            eprintln!("[newzip-game][诊断] {stage}");
        }
    }

    /// Keeps the source archive locked for the whole helper run.
    ///
    /// The handle is opened read-only with `share_mode(FILE_SHARE_READ)`: other
    /// readers stay welcome, but every writer or deleter is refused by the file
    /// system until this guard is dropped at the end of `run_inner`. That keeps
    /// a concurrent bulk task from permanently deleting the archive while a
    /// projected game is still running from it.
    struct SourceArchiveLock {
        _file: File,
    }

    impl SourceArchiveLock {
        fn acquire(archive: &Path) -> Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(archive)
                .with_context(|| {
                    format!(
                        "无法锁定源压缩包（可能已被其他程序以独占方式打开）：{}；\
                         为避免运行期间压缩包被修改或删除，已停止启动",
                        archive.display()
                    )
                })?;
            Ok(Self { _file: file })
        }
    }

    fn run_inner() -> Result<()> {
        let mut probe = false;
        let mut positional: Vec<OsString> = Vec::new();
        for argument in std::env::args_os().skip(1) {
            if argument.as_os_str() == OsStr::new("--probe") {
                probe = true;
            } else if argument.to_string_lossy().starts_with("--") {
                bail!("未知参数：{}", argument.to_string_lossy());
            } else {
                positional.push(argument);
            }
        }

        if positional.is_empty() || positional.len() > 2 || (!probe && positional.len() != 2) {
            bail!("用法：newzip-game [--probe] <压缩包> <exe索引>（--probe 时索引可省略）");
        }

        let archive = PathBuf::from(positional[0].as_os_str());
        if !archive.is_file() {
            bail!("压缩包不存在或不是普通文件：{}", archive.display());
        }
        let archive = archive
            .canonicalize()
            .with_context(|| format!("无法解析压缩包路径：{}", archive.display()))?;

        // Hold a read-only sharing lock on the source archive for the whole run
        // (including `--probe`): the handle stays alive until `run_inner`
        // returns, so another process may still read the archive but can no
        // longer open it for writing or delete it while the game runs.
        let _archive_lock = SourceArchiveLock::acquire(&archive)?;

        // Even in probe mode an invalid index is a usage error, but the index is
        // not used to launch anything. The GUI supplies the confirmed index.
        let index = match positional.get(1) {
            Some(value) => value
                .to_string_lossy()
                .parse::<usize>()
                .with_context(|| format!("exe 索引必须是非负整数：{}", value.to_string_lossy()))?,
            None => 0,
        };

        let catalog = Arc::new(
            Catalog::load(&archive)
                .with_context(|| format!("加载投影目录失败：{}", archive.display()))?,
        );
        let (root, _lock) = prepare_root(&archive)?;

        if probe {
            return run_probe(&root, catalog);
        }

        let exe = exe_from_catalog(&catalog, index, &root)?;

        // The helper joins the Job Object *before* spawning, so the game and
        // every child it creates (7z, launchers, crash handlers, ...) inherit
        // membership. We only clean up after the job reports exactly one live
        // process: this helper.
        let job = Job::create()?;

        let provider = GameProvider::new(catalog);
        let session = VirtualizationSession::builder(&root, provider)
            .build()
            .with_context(|| {
                format!(
                    "启动 ProjFS 投影失败（请确认 Windows 功能 Client-ProjFS 已启用，\
                     且缓存目录位于 NTFS）：{}",
                    root.display()
                )
            })?;
        let provider = session.provider();
        diagnostics("provider启动");

        // Hydrate the confirmed executable while this process is *not* inside
        // `CreateProcess`: for archives that need an external decoder, the
        // ProjFS read callback may start one, and doing that under the launch
        // path's process-creation lock can deadlock. The prefetch also proves
        // that the cached entry still matches the archive byte for byte, so a
        // modified or redirected virtual entry is never launched silently.
        let prefetch_result = prefetch_exe(provider, &exe);
        let launched = prefetch_result.is_ok();
        if launched {
            diagnostics("EXE预取完成");
            diagnostics("开始启动");
        }

        let game_result = if launched {
            launch_game(&exe.projection_path)
        } else {
            // The virtual entry was rejected before launch, but cleanup still
            // runs through the regular path below.
            Ok(())
        };
        // The helper is the only remaining job member when nothing was spawned,
        // so this returns immediately in that case; when the game ran, it waits
        // for every descendant before any cache data is removed.
        diagnostics("等待子进程结束");
        let wait_result = job.wait_until_alone();
        let cleanup_result = if wait_result.is_ok() {
            let result = cleanup_accessed(&session, provider);
            if result.is_ok() {
                diagnostics("清理完成");
            }
            result
        } else {
            Ok(())
        };
        let provider_error = provider.take_error();
        drop(session);

        // A provider read failure is the clearest cause of a broken game run,
        // including a prefetch that failed while serving the executable.
        if let Some(error) = provider_error {
            bail!("{error}");
        }
        prefetch_result?;
        game_result?;
        wait_result?;
        cleanup_result?;
        Ok(())
    }

    /// ProjFS provider backed by a validated archive catalog.
    struct GameProvider {
        catalog: Arc<Catalog>,
        /// Paths whose contents were successfully delivered to ProjFS.
        accessed: Mutex<HashSet<PathBuf>>,
        /// First fatal data-delivery error, surfaced as a non-zero exit.
        fatal: Mutex<Option<String>>,
    }

    impl GameProvider {
        fn new(catalog: Arc<Catalog>) -> Self {
            Self {
                catalog,
                accessed: Mutex::new(HashSet::new()),
                fatal: Mutex::new(None),
            }
        }

        fn note_access(&self, path: &Path) {
            let mut accessed = self
                .accessed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            accessed.insert(path.to_path_buf());
        }

        fn fail(&self, message: String) {
            let mut fatal = self
                .fatal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if fatal.is_none() {
                *fatal = Some(message);
            }
        }

        fn take_error(&self) -> Option<String> {
            self.fatal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        }

        fn accessed_paths(&self) -> Vec<PathBuf> {
            self.accessed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .cloned()
                .collect()
        }
    }

    impl ProjFsProvider for GameProvider {
        fn get_placeholder_info(&self, path: &Path) -> Result<PlaceholderInfo, ProjFsError> {
            let Some(node) = self.catalog.lookup(path) else {
                return Err(ProjFsError::NotFound);
            };
            if node.is_dir {
                Ok(PlaceholderInfo::directory())
            } else {
                Ok(PlaceholderInfo::file(node.size))
            }
        }

        fn list_directory(&self, path: &Path) -> Result<Vec<DirectoryEntry>, ProjFsError> {
            let Some(node) = self.catalog.lookup(path) else {
                return Err(ProjFsError::NotFound);
            };
            if !node.is_dir {
                return Err(ProjFsError::NotFound);
            }

            let mut entries = Vec::new();
            for child in self.catalog.children(path) {
                let Some(name) = child.path.file_name() else {
                    continue;
                };
                let name = name.to_string_lossy().into_owned();
                if child.is_dir {
                    entries.push(DirectoryEntry::directory(name));
                } else {
                    entries.push(DirectoryEntry::file(name, child.size));
                }
            }
            Ok(entries)
        }

        fn read_file_data(
            &self,
            path: &Path,
            byte_offset: u64,
            length: usize,
            writer: &FileDataWriter<'_>,
        ) -> Result<(), ProjFsError> {
            let Some(node) = self.catalog.lookup(path) else {
                return Err(ProjFsError::NotFound);
            };
            if node.is_dir || node.index.is_none() {
                return Err(ProjFsError::NotFound);
            }

            let relative_path = node.path.clone();
            if byte_offset >= node.size || length == 0 {
                return Ok(());
            }

            let remaining = node.size - byte_offset;
            let available = usize::try_from(remaining).unwrap_or(usize::MAX);
            let wanted = length.min(available);
            if wanted == 0 {
                return Ok(());
            }
            let end = byte_offset + wanted as u64;

            // `Catalog::write_range` re-decodes the whole archive on every call,
            // so it must run exactly once per callback: asking it for 1 MiB
            // windows made a large file decode the archive once per MiB. The
            // adapter below re-blocks the single stream for ProjFS instead.
            let mut sink = RangeWriter::new(writer, byte_offset, wanted);
            if let Err(error) =
                self.catalog
                    .write_range(&relative_path, byte_offset, wanted, &mut sink)
            {
                let message = format!(
                    "读取投影文件 {} 的字节范围 {byte_offset}..{end} 失败：{error:#}",
                    relative_path.display()
                );
                self.fail(message.clone());
                return Err(ProjFsError::Other(message));
            }
            if let Err(error) = sink.finish() {
                let message = format!(
                    "投影文件 {} 的字节范围 {byte_offset}..{end} 数据不完整：{error}",
                    relative_path.display()
                );
                self.fail(message.clone());
                return Err(ProjFsError::Other(message));
            }

            self.note_access(&relative_path);
            Ok(())
        }
    }

    /// Bounded adapter that re-blocks one catalog stream for ProjFS.
    ///
    /// Bytes arrive from `Catalog::write_range` in arbitrary pieces; this adapter
    /// buffers at most one 1 MiB block and hands it to `FileDataWriter::write`
    /// at offsets aligned to the start of the requested window. The trailing
    /// partial block is written exactly once by `finish`, so ProjFS never sees a
    /// short, unaligned write, and a stream that does not cover the requested
    /// length exactly is reported as an error.
    struct RangeWriter<'a, 'b> {
        writer: &'b FileDataWriter<'a>,
        /// Absolute file offset of the next block passed to ProjFS.
        offset: u64,
        /// Absolute file offset one past the end of the requested window.
        end: u64,
        /// Bytes of the block currently being assembled; always `< CHUNK`.
        block: Vec<u8>,
    }

    impl<'a, 'b> RangeWriter<'a, 'b> {
        fn new(writer: &'b FileDataWriter<'a>, offset: u64, length: usize) -> Self {
            Self {
                writer,
                offset,
                end: offset + length as u64,
                block: Vec::with_capacity(CHUNK),
            }
        }

        /// Writes the buffered block at the next aligned offset.
        fn emit_block(&mut self) -> io::Result<()> {
            let length = self.block.len() as u64;
            if length > self.end - self.offset {
                return Err(io::Error::other("投影写入超出请求的字节范围"));
            }
            let writer = self.writer;
            writer
                .write(self.offset, &self.block)
                .map_err(|error| io::Error::other(error.to_string()))?;
            self.offset += length;
            self.block.clear();
            Ok(())
        }

        /// Flushes the trailing partial block once, then verifies that the
        /// requested window was covered exactly.
        fn finish(&mut self) -> io::Result<()> {
            if !self.block.is_empty() {
                self.emit_block()?;
            }
            if self.offset == self.end {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "写入终止于偏移 {}，期望偏移 {}",
                    self.offset, self.end
                )))
            }
        }
    }

    impl Write for RangeWriter<'_, '_> {
        fn write(&mut self, mut buffer: &[u8]) -> io::Result<usize> {
            let total = buffer.len();
            // Reject an over-long stream before any byte leaves the buffer:
            // forwarding it would produce writes past the requested window.
            if (self.block.len() + total) as u64 > self.end - self.offset {
                return Err(io::Error::other("投影数据超出请求的字节范围"));
            }
            while !buffer.is_empty() {
                let take = (CHUNK - self.block.len()).min(buffer.len());
                self.block.extend_from_slice(&buffer[..take]);
                buffer = &buffer[take..];
                if self.block.len() == CHUNK {
                    self.emit_block()?;
                }
            }
            Ok(total)
        }

        fn flush(&mut self) -> io::Result<()> {
            // Only `finish` may emit the trailing partial block: flushing it
            // earlier would unalign every following 1 MiB block.
            Ok(())
        }
    }

    /// Job Object used to observe the game and all of its descendants.
    struct Job(HANDLE);

    impl Job {
        fn create() -> Result<Self> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                bail!("创建 Job Object 失败：{}", io::Error::last_os_error());
            }
            let job = Self(handle);

            let current = unsafe { GetCurrentProcess() };
            if unsafe { AssignProcessToJobObject(job.0, current) } == 0 {
                bail!(
                    "无法将 helper 自身加入 Job Object，拒绝在不可追踪的情况下启动游戏：{}",
                    io::Error::last_os_error()
                );
            }
            Ok(job)
        }

        fn active_processes(&self) -> Result<u32> {
            let mut information = MaybeUninit::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>::zeroed();
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    information.as_mut_ptr().cast::<c_void>(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                bail!(
                    "查询 Job Object 活跃进程数失败：{}",
                    io::Error::last_os_error()
                );
            }
            // SAFETY: the API succeeded and initialized the whole structure.
            Ok(unsafe { information.assume_init() }.ActiveProcesses)
        }

        /// Waits until only this helper remains in the job. Cleanup runs only
        /// after this returns, so no game descendant can still hold cache data.
        fn wait_until_alone(&self) -> Result<()> {
            let deadline = Instant::now() + JOB_WAIT;
            loop {
                let count = self.active_processes()?;
                if count == 1 {
                    return Ok(());
                }
                if count == 0 {
                    bail!("Job Object 活跃进程数异常（0），无法确认游戏进程已结束");
                }
                if Instant::now() >= deadline {
                    bail!(
                        "游戏退出后仍有后代进程未结束（Job 中 {count} 个，含 helper）；\
                         为避免误删缓存已跳过清理"
                    );
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Per-archive lock held for the lifetime of the helper process. The lock
    /// file is deleted when the handle closes, including abnormal exits.
    struct ExclusiveLock(HANDLE);

    impl Drop for ExclusiveLock {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn acquire_lock(path: &Path) -> Result<ExclusiveLock> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);

        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_ACCESS | GENERIC_WRITE_ACCESS | DELETE_ACCESS,
                0, // no sharing: exclusive for this archive
                std::ptr::null(),
                OPEN_ALWAYS_DISPOSITION,
                FILE_ATTRIBUTE_NORMAL_VALUE | FILE_FLAG_DELETE_ON_CLOSE_VALUE,
                std::ptr::null_mut(),
            )
        };
        if handle as isize == -1 {
            bail!(
                "另一个实例正在使用该游戏缓存，或无法创建独占锁 {}：{}",
                path.display(),
                io::Error::last_os_error()
            );
        }
        Ok(ExclusiveLock(handle))
    }

    fn prepare_root(archive: &Path) -> Result<(PathBuf, ExclusiveLock)> {
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| anyhow!("缺少 LOCALAPPDATA 环境变量，无法定位持久缓存目录"))?;
        let local_app_data = PathBuf::from(local_app_data);
        check_existing_real_dir(&local_app_data)?;

        let newzip = local_app_data.join("NewZip");
        ensure_real_dir(&newzip)?;
        let games = newzip.join("Games");
        ensure_real_dir(&games)?;

        let metadata = fs::metadata(archive)
            .with_context(|| format!("读取压缩包信息失败：{}", archive.display()))?;
        if !metadata.is_file() {
            bail!("压缩包不是普通文件：{}", archive.display());
        }
        let key = archive_key(archive, &metadata);

        // Lock a file next to the persistent root, not inside it, so a stale
        // root can still be inspected after a crash.
        let lock = acquire_lock(&games.join(format!("{key}.lock")))?;
        let root = games.join(&key);
        ensure_real_dir(&root)?;
        Ok((root, lock))
    }

    /// Creates `path` if needed and refuses symlinks / reparse points.
    fn ensure_real_dir(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => check_dir_metadata(path, &metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(path)
                    .with_context(|| format!("创建缓存目录失败：{}", path.display()))?;
                let metadata = fs::symlink_metadata(path)
                    .with_context(|| format!("检查新建目录失败：{}", path.display()))?;
                check_dir_metadata(path, &metadata)
            }
            Err(error) => {
                Err(error).with_context(|| format!("检查缓存目录失败：{}", path.display()))
            }
        }
    }

    fn check_existing_real_dir(path: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("检查目录失败：{}", path.display()))?;
        check_dir_metadata(path, &metadata)
    }

    fn check_dir_metadata(path: &Path, metadata: &fs::Metadata) -> Result<()> {
        if is_linkish(metadata) {
            bail!("拒绝使用符号链接/重解析点目录：{}", path.display());
        }
        if !metadata.is_dir() {
            bail!("路径已存在但不是目录：{}", path.display());
        }
        Ok(())
    }

    fn is_linkish(metadata: &fs::Metadata) -> bool {
        metadata.file_type().is_symlink() || (metadata.file_attributes() & REPARSE_POINT) != 0
    }

    /// SHA-256 over the canonical archive path (UTF-16 code units), its size and
    /// its modification time. Paths with spaces and non-ASCII names are exact.
    fn archive_key(archive: &Path, metadata: &fs::Metadata) -> String {
        use std::fmt::Write as _;

        let mut hasher = Sha256::new();
        for unit in archive.as_os_str().encode_wide() {
            hasher.update(unit.to_le_bytes());
        }
        hasher.update(metadata.len().to_le_bytes());
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        hasher.update(modified.to_le_bytes());

        let digest = hasher.finalize();
        let mut key = String::with_capacity(64);
        for byte in digest.as_slice() {
            let _ = write!(key, "{byte:02x}");
        }
        key
    }

    /// The confirmed executable: the catalog-relative path used to hash the
    /// authoritative archive bytes, the absolute path inside the projection, and
    /// the declared archive size.
    struct ConfirmedExe {
        relative_path: PathBuf,
        projection_path: PathBuf,
        size: u64,
    }

    fn exe_from_catalog(catalog: &Catalog, index: usize, root: &Path) -> Result<ConfirmedExe> {
        let node = catalog
            .entry(index)
            .ok_or_else(|| anyhow!("索引 {index} 不存在或不是明确的压缩包文件条目"))?;

        if node.is_dir {
            bail!("索引 {index} 是目录，不是可执行文件");
        }
        if node.path.as_os_str().is_empty()
            || node
                .path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            bail!("索引 {index} 的路径不安全：{}", node.path.display());
        }

        let file_name = node
            .path
            .file_name()
            .ok_or_else(|| anyhow!("索引 {index} 缺少文件名"))?;
        let extension = Path::new(file_name).extension().and_then(OsStr::to_str);
        if !extension.is_some_and(|extension| extension.eq_ignore_ascii_case("exe")) {
            bail!("索引 {index} 不是 .exe 文件：{}", node.path.display());
        }

        let full_path = root.join(&node.path);
        if !full_path.starts_with(root) {
            bail!("索引 {index} 解析到投影根目录之外");
        }
        Ok(ConfirmedExe {
            relative_path: node.path.clone(),
            projection_path: full_path,
            size: node.size,
        })
    }

    /// Write-only sink that hashes every byte it receives, so a file can be
    /// verified end to end without ever buffering it in memory.
    struct DigestSink {
        hasher: Sha256,
        bytes: u64,
    }

    impl DigestSink {
        fn new() -> Self {
            Self {
                hasher: Sha256::new(),
                bytes: 0,
            }
        }

        /// Returns the number of hashed bytes and the final SHA-256 digest.
        fn finish(self) -> (u64, [u8; 32]) {
            let digest = self.hasher.finalize();
            let mut bytes = [0_u8; 32];
            bytes.copy_from_slice(digest.as_slice());
            (self.bytes, bytes)
        }
    }

    impl Write for DigestSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.hasher.update(buffer);
            self.bytes = self.bytes.saturating_add(buffer.len() as u64);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Verifies and fully hydrates the confirmed executable before launch.
    ///
    /// 1. Hash the entry's authoritative bytes straight out of the archive.
    /// 2. Open the projected path exactly once and copy it to a hashing sink, so
    ///    every byte is requested by this process *outside* `CreateProcess`. The
    ///    read completes hydration of the placeholder (archives that need an
    ///    external decoder therefore never invoke it from inside the launch
    ///    path), then the handle is closed again.
    /// 3. Require the projected bytes to be exactly the archive bytes. A cached
    ///    entry that was modified, replaced or redirected is rejected instead of
    ///    being launched silently.
    ///
    /// No other entry is opened or read here.
    fn prefetch_exe(provider: &GameProvider, exe: &ConfirmedExe) -> Result<()> {
        let length = usize::try_from(exe.size)
            .map_err(|_| anyhow!("可执行入口过大，无法预取：{} 字节", exe.size))?;

        let mut archive_sink = DigestSink::new();
        provider
            .catalog
            .write_range(&exe.relative_path, 0, length, &mut archive_sink)
            .with_context(|| {
                format!(
                    "读取压缩包中的可执行入口失败：{}",
                    exe.relative_path.display()
                )
            })?;
        let (archive_bytes, archive_digest) = archive_sink.finish();
        if archive_bytes != exe.size {
            bail!(
                "压缩包中的可执行入口大小异常（记录 {} 字节，实际 {archive_bytes} 字节）：{}",
                exe.size,
                exe.relative_path.display()
            );
        }

        let mut file = File::open(&exe.projection_path).with_context(|| {
            format!(
                "无法打开投影入口进行预取：{}",
                exe.projection_path.display()
            )
        })?;
        let mut sink = DigestSink::new();
        let copied = {
            // One byte more than declared, so an enlarged or replaced cache
            // file is detected without reading it in full.
            let mut reader =
                io::BufReader::with_capacity(CHUNK, &mut file).take(exe.size.saturating_add(1));
            io::copy(&mut reader, &mut sink)
                .with_context(|| format!("预取投影入口失败：{}", exe.projection_path.display()))?
        };
        // Close the file before `CreateProcess`: hydration is finished and the
        // launcher must see a fully materialised executable.
        drop(file);

        if copied != exe.size {
            bail!(
                "投影入口与压缩包记录不一致（投影 {copied} 字节，压缩包 {} 字节），\
                 拒绝运行被修改或重定向的虚拟入口：{}",
                exe.size,
                exe.projection_path.display()
            );
        }
        let (projected_bytes, projected_digest) = sink.finish();
        if projected_bytes != archive_bytes || projected_digest != archive_digest {
            bail!(
                "投影入口的缓存数据与压缩包内容不一致，\
                 拒绝运行被修改或重定向的虚拟入口：{}",
                exe.projection_path.display()
            );
        }
        Ok(())
    }

    fn launch_game(exe: &Path) -> Result<()> {
        let working_directory = exe
            .parent()
            .ok_or_else(|| anyhow!("无法确定 exe 所在目录：{}", exe.display()))?;

        let mut child = Command::new(exe)
            .current_dir(working_directory)
            .spawn()
            .with_context(|| format!("无法启动游戏：{}", exe.display()))?;
        let status = child
            .wait()
            .with_context(|| format!("等待游戏进程结束失败：{}", exe.display()))?;
        diagnostics("游戏退出");

        if !status.success() {
            match status.code() {
                Some(code) => bail!("游戏进程失败，退出码 {code}"),
                None => bail!("游戏进程被异常终止（无退出码）"),
            }
        }
        Ok(())
    }

    /// `PRJ_FILE_STATE_PLACEHOLDER | PRJ_FILE_STATE_HYDRATED_PLACEHOLDER`
    /// (1 | 2 = 3). Windows actually reports this combination for a placeholder
    /// whose data is fully hydrated but which is still tracked as a placeholder;
    /// projfs-rs 0.5 has no dedicated variant for it and maps it to
    /// `OnDiskFileState::Unknown(3)`. Treating it as clean lets such files be
    /// cleaned up after the game exits.
    const TRACKED_HYDRATED_PLACEHOLDER_STATE: i32 = 3;

    /// True only for a placeholder whose data was hydrated and never modified by
    /// the game: the crate's named variant, plus the raw Windows state 3 that the
    /// crate reports as `Unknown(3)`. Every other state, including `Unknown`
    /// with any other bit pattern, must stay untouched.
    fn is_clean_hydrated_placeholder(state: OnDiskFileState) -> bool {
        matches!(
            state,
            OnDiskFileState::HydratedPlaceholder
                | OnDiskFileState::Unknown(TRACKED_HYDRATED_PLACEHOLDER_STATE)
        )
    }

    /// Deletes only paths this provider actually delivered data for and whose
    /// on-disk state is still a clean, hydrated placeholder. New files,
    /// modified files, deleted entries and any other state are preserved.
    fn cleanup_accessed(
        session: &VirtualizationSession<GameProvider>,
        provider: &GameProvider,
    ) -> Result<()> {
        let mut failures = Vec::new();
        for relative_path in provider.accessed_paths() {
            if relative_path.as_os_str().is_empty() {
                continue;
            }
            // Catalog paths use archive '/' separators; the ProjFS session APIs
            // are happiest with a native relative path built from safe normal
            // components only.
            let native_path = native_relative(&relative_path);
            if native_path.as_os_str().is_empty() {
                continue;
            }
            match session.get_on_disk_file_state(&native_path) {
                Ok(state) if is_clean_hydrated_placeholder(state) => {
                    if let Err(error) = session.delete_file(&native_path) {
                        failures.push(format!("{}：{error}", relative_path.display()));
                    }
                }
                // Placeholder (never hydrated), DirtyPlaceholder, Full,
                // Tombstone, any other Unknown bit pattern and query errors are
                // all left untouched.
                Ok(_) | Err(_) => {}
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            bail!("清理已访问的干净占位文件失败：{}", failures.join("；"))
        }
    }

    /// Rebuilds a relative path using native separators, keeping only normal
    /// components. Catalog paths are already sanitised; this is belt-and-braces
    /// for the Win32 ProjFS state/delete calls.
    fn native_relative(path: &Path) -> PathBuf {
        let mut native = PathBuf::new();
        for component in path.components() {
            if let Component::Normal(name) = component {
                native.push(name);
            }
        }
        native
    }

    /// Reads two projected files, writes and verifies a new archive, cleans the
    /// hydrated placeholders, restarts the session and verifies the archive
    /// again. The executable is never launched in this mode. Everything the
    /// probe writes goes to a run-unique directory under the temp root, so no
    /// pre-existing file is ever deleted or overwritten.
    fn run_probe(root: &Path, catalog: Arc<Catalog>) -> Result<()> {
        let (first, second) = two_files(&catalog)?;

        let provider = GameProvider::new(catalog.clone());
        let session = VirtualizationSession::builder(root, provider)
            .build()
            .with_context(|| {
                format!(
                    "启动 ProjFS 投影失败（请确认 Windows 功能 Client-ProjFS 已启用，\
                     且缓存目录位于 NTFS）：{}",
                    root.display()
                )
            })?;
        let provider = session.provider();

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        // All probe artifacts live in a directory whose name contains the pid
        // and a nanosecond stamp: it is unique to this run, so the probe can
        // never delete or overwrite a file that already existed, and the
        // persistent projection cache stays free of fixed-name probe data.
        let probe_root =
            std::env::temp_dir().join(format!("newzip-projfs-probe-{}-{stamp}", process::id()));
        let staging = probe_root.join("staging");
        let output = probe_root.join("output");
        fs::create_dir_all(&staging)
            .with_context(|| format!("创建 probe 临时目录失败：{}", staging.display()))?;
        fs::create_dir_all(&output)
            .with_context(|| format!("创建 probe 输出目录失败：{}", output.display()))?;
        let _staging_guard = StagingGuard(staging.clone());

        let mut total = 0u64;
        for (slot, node) in [&first, &second].into_iter().enumerate() {
            let file_name = node
                .path
                .file_name()
                .ok_or_else(|| anyhow!("投影条目缺少文件名：{}", node.path.display()))?;
            let source_path = root.join(&node.path);
            let destination_dir = staging.join(slot.to_string());
            fs::create_dir_all(&destination_dir)
                .with_context(|| format!("创建 probe 子目录失败：{}", destination_dir.display()))?;
            let destination_path = destination_dir.join(file_name);

            let mut source = File::open(&source_path)
                .with_context(|| format!("读取投影文件失败：{}", source_path.display()))?;
            let mut destination = File::create(&destination_path).with_context(|| {
                format!("写入 probe 临时文件失败：{}", destination_path.display())
            })?;
            let copied = io::copy(&mut source, &mut destination)
                .with_context(|| format!("复制投影文件失败：{}", source_path.display()))?;
            total = total
                .checked_add(copied)
                .ok_or_else(|| anyhow!("probe 文件总大小溢出"))?;
        }

        // The archive name is inside this run's unique output directory, so no
        // existing file is removed or overwritten here.
        let probe_archive = output.join("newzip-probe.zip");
        newzip::create(&probe_archive, &staging)
            .with_context(|| format!("生成 probe 存档失败：{}", probe_archive.display()))?;

        let entries = newzip::list(&probe_archive)
            .with_context(|| format!("读取新存档失败：{}", probe_archive.display()))?;
        let file_count = entries.iter().filter(|entry| !entry.is_dir).count();
        let file_bytes: u64 = entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.size)
            .sum();
        if file_count != 2 || file_bytes != total {
            bail!(
                "新存档校验失败（期望 2 个文件共 {total} 字节，实际 {file_count} 个文件共 {file_bytes} 字节）"
            );
        }

        let read_error = provider.take_error();
        let cleanup_result = cleanup_accessed(&session, provider);
        drop(session);

        if let Some(error) = read_error {
            bail!("{error}");
        }
        cleanup_result?;

        // Reopen the projection. The newly created archive is a regular local
        // file outside the projection and must survive both placeholder cleanup
        // and a session restart.
        let provider = GameProvider::new(catalog);
        let session = VirtualizationSession::builder(root, provider)
            .build()
            .with_context(|| format!("重新启动 ProjFS 投影失败：{}", root.display()))?;
        if !probe_archive.is_file() {
            bail!("清理并重开投影后，新存档丢失：{}", probe_archive.display());
        }
        let entries = newzip::list(&probe_archive)
            .with_context(|| format!("重开后读取新存档失败：{}", probe_archive.display()))?;
        let file_count = entries.iter().filter(|entry| !entry.is_dir).count();
        let file_bytes: u64 = entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .map(|entry| entry.size)
            .sum();
        drop(session);
        if file_count != 2 || file_bytes != total {
            bail!(
                "重开投影后存档校验失败（期望 2 个文件共 {total} 字节，实际 {file_count} 个文件共 {file_bytes} 字节）"
            );
        }

        println!(
            "probe 通过：已读取两项投影文件，新存档保留于 {}",
            probe_archive.display()
        );
        Ok(())
    }

    fn two_files(catalog: &Catalog) -> Result<(Node, Node)> {
        let mut found: Vec<Node> = Vec::with_capacity(2);
        for index in 0..1_000_000usize {
            let Some(node) = catalog.entry(index) else {
                break;
            };
            if !node.is_dir {
                found.push(node.clone());
                if found.len() == 2 {
                    break;
                }
            }
        }
        if found.len() < 2 {
            bail!("--probe 需要压缩包至少包含两个文件");
        }
        let second = found.pop().expect("two files");
        let first = found.pop().expect("two files");
        Ok((first, second))
    }

    struct StagingGuard(PathBuf);

    impl Drop for StagingGuard {
        fn drop(&mut self) {
            // Only the uniquely named temporary directory is removed; the
            // persistent projection cache is never recursively deleted.
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
