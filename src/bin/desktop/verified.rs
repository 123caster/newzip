//! 批量解压后的可选清理：解压成功并逐文件复核后，删除原始压缩包。
//!
//! 只处理本机 Windows 上的普通单卷 `.zip` / `.7z` / `.rar`。传统 RAR 分卷
//! （`.rar` + `.r00`、`.r01` …，含编号进位）与 `.partN.rar`、`.z01` 分卷
//! 一律禁止逐包删除：只要同目录存在任一同名旧式续卷，或首卷头声明自己是
//! 分卷，即使 `.r00` 当前缺失也不会清理。RAR 卷标志只有在完整解析出“不是
//! 分卷”时才放行；头被截断、变长整数越界或溢出、主头类型或标志位未知时同样
//! 拒绝清理，绝不在无法判断时自动删除。`begin` 校验路径、
//! 父目录链与源文件均不是重解析点，源文件没有硬链接，并以只读、仅共享读取的
//! 句柄锁定原包直到 `finish` 校验完成；期间任何写入、改名或删除都会被拒绝。
//! 文件身份、长度与硬链接计数全部来自 `GetFileInformationByHandle`，不依赖
//! 仍不稳定的 `MetadataExt::volume_serial_number` / `file_index` /
//! `number_of_links`。复核输出时会逐个文件比对长度与 SHA-256，并保留已
//! `sync_all`、已比对的只读锁，直到原包被标记删除后才释放；输出目录与祖先
//! 同样校验不是重解析点并保持锁定，避免验证后输出被改写、替换或删掉。`finish`
//! 在解压完成、复核之前读取已锁定原包的开头，要求真实签名与扩展名一致：`.zip`
//! 必须是 ZIP 本地文件头，`.rar` 必须是 RAR4/RAR5，`.7z` 必须是 7z 签名；
//! `MZ` 自解压包或带其它前缀的伪装包直接报错保留。删除前
//! 释放读取锁，重开独占 `DELETE` 句柄，再次核对文件 ID 与 SHA-256，最后只用
//! `SetFileInformationByHandle(FileDispositionInfo)` 标记删除。任何一步失败都
//! 保留原件，不回退到按路径删除。

use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail};

#[cfg(windows)]
use std::collections::HashSet;
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::fs::{File, OpenOptions};
#[cfg(windows)]
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::path::{Component, PathBuf};
#[cfg(windows)]
use std::sync::atomic::Ordering;

#[cfg(windows)]
use anyhow::Context;
#[cfg(windows)]
use sha2::{Digest, Sha256};

/// 解压目标已存在时由 `begin` 返回的源包锁。
pub(super) struct Guard {
    #[cfg(windows)]
    source: SourceLock,
}

/// 记录源包锁。字段只在 Windows 上存在，非 Windows 的 `begin` 直接失败。
pub(super) fn begin(archive: &Path) -> Result<Guard> {
    #[cfg(windows)]
    {
        Ok(Guard {
            source: SourceLock::acquire(archive)?,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = archive;
        bail!("此平台不支持删除原压缩包，已保留原件")
    }
}

impl Guard {
    /// 解压成功后复核落盘内容；只有全部匹配且未取消才删除原包。
    pub(super) fn finish(
        self,
        dest: &Path,
        password: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        #[cfg(windows)]
        {
            self.source.finish(dest, password, cancel)
        }
        #[cfg(not(windows))]
        {
            let _ = (self, dest, password, cancel);
            bail!("此平台不支持删除原压缩包，已保留原件")
        }
    }
}

#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x0000_0001;
#[cfg(windows)]
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
#[cfg(windows)]
const FILE_SHARE_DELETE: u32 = 0x0000_0004;
#[cfg(windows)]
const GENERIC_READ: u32 = 0x8000_0000;
#[cfg(windows)]
const GENERIC_WRITE: u32 = 0x4000_0000;
#[cfg(windows)]
const DELETE: u32 = 0x0001_0000;
#[cfg(windows)]
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const DRIVE_REMOVABLE: u32 = 2;
#[cfg(windows)]
const DRIVE_FIXED: u32 = 3;
#[cfg(windows)]
const DRIVE_REMOTE: u32 = 4;
#[cfg(windows)]
const DRIVE_RAMDISK: u32 = 6;
#[cfg(windows)]
const FILE_DISPOSITION_INFO_CLASS: i32 = 4;

/// ZIP 本地文件头 `PK\x03\x04`：只有它算真正的 ZIP 开头。
#[cfg(windows)]
const ZIP_LOCAL_HEADER_SIGNATURE: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
/// `Rar!\x1A\x07\x00`，RAR 4.x 及更早格式。
#[cfg(windows)]
const RAR4_SIGNATURE: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
/// `Rar!\x1A\x07\x01\x00`，RAR 5.x 及更新格式。
#[cfg(windows)]
const RAR5_SIGNATURE: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];
/// `7z\xBC\xAF\x27\x1C`，7z 文件头。
#[cfg(windows)]
const SEVEN_ZIP_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

#[cfg(windows)]
#[derive(Clone, Copy)]
struct FileId {
    volume: u32,
    index: u64,
}

#[cfg(windows)]
impl FileId {
    fn same(self, other: Self) -> bool {
        self.volume == other.volume && self.index == other.index
    }
}

/// `GetFileInformationByHandle` 给出的身份、长度、硬链接数与属性。
#[cfg(windows)]
#[derive(Clone, Copy)]
struct FileInfo {
    id: FileId,
    len: u64,
    links: u32,
    attributes: u32,
}

#[cfg(windows)]
impl FileInfo {
    fn from_raw(raw: &ByHandleFileInformation) -> Self {
        let len = (u64::from(raw.file_size_high) << 32) | u64::from(raw.file_size_low);
        let index = (u64::from(raw.file_index_high) << 32) | u64::from(raw.file_index_low);
        Self {
            id: FileId {
                volume: raw.times_and_volume[VOLUME_SERIAL_SLOT],
                index,
            },
            len,
            links: raw.number_of_links,
            attributes: raw.file_attributes,
        }
    }

    fn is_dir(self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    fn is_reparse(self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
}

/// Win32 `BY_HANDLE_FILE_INFORMATION` 的精确布局，共 52 字节。
///
/// `ftCreationTime`、`ftLastAccessTime`、`ftLastWriteTime`（各 8 字节）与
/// `dwVolumeSerialNumber`（4 字节）在偏移 4..32 连续排列，只有卷序列号会被读取；
/// 因此按系统实际写出的大小保留为定长数组，既不改变偏移也不留下未使用字段。
#[cfg(windows)]
#[derive(Default)]
#[repr(C)]
struct ByHandleFileInformation {
    file_attributes: u32,
    times_and_volume: [u32; 7],
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

/// `times_and_volume` 中卷序列号的下标：3 个 `FILETIME` 之后。
#[cfg(windows)]
const VOLUME_SERIAL_SLOT: usize = 6;

#[cfg(windows)]
struct SourceLock {
    file: File,
    path: PathBuf,
    id: FileId,
    digest: [u8; 32],
    len: u64,
}

#[cfg(windows)]
impl SourceLock {
    fn acquire(path: &Path) -> Result<Self> {
        ensure_local_archive(path)?;

        let mut file = open_handle(
            path,
            GENERIC_READ,
            FILE_SHARE_READ,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .with_context(|| format!("无法锁定原压缩包 {}", path.display()))?;
        let first = inspect_source(&file, path)?;
        let digest =
            hash_file(&mut file).with_context(|| format!("无法读取原压缩包 {}", path.display()))?;

        // 哈希期间句柄与路径都必须仍指向同一个普通文件。
        let again = inspect_source(&file, path)?;
        let path_info = inspect_path(path)?;
        check_source_info(path_info)?;
        if !again.id.same(first.id)
            || again.len != first.len
            || again.links != 1
            || !path_info.id.same(first.id)
            || path_info.len != first.len
        {
            bail!("原压缩包在锁定期间发生变化，拒绝清理");
        }

        Ok(Self {
            file,
            path: path.to_path_buf(),
            id: first.id,
            digest,
            len: first.len,
        })
    }

    fn finish(self, dest: &Path, password: Option<&str>, cancel: &AtomicBool) -> Result<()> {
        let Self {
            mut file,
            path,
            id,
            digest,
            len,
        } = self;

        if cancel.load(Ordering::SeqCst) {
            bail!("已取消，保留原压缩包");
        }

        // 解压已经完成：在复核压缩包内容之前，先按扩展名核对已锁定原包的真实
        // 文件头。只认可 ZIP 本地文件头、RAR4/RAR5 与 7z 签名，MZ 自解压包或
        // 带其它前缀的伪装包一律报错保留，避免被误当成可自动清理的压缩包。
        check_signature(&mut file, &path)?;

        verify_dest(dest)?;

        let now = inspect_source(&file, &path)?;
        let path_info = inspect_path(&path)?;
        check_source_info(path_info)?;
        if !now.id.same(id) || now.len != len || !path_info.id.same(id) || path_info.len != len {
            bail!("原压缩包身份或长度已变化，拒绝清理");
        }

        // 解压之后重新完整校验，再按清单逐个比对磁盘上的输出。
        newzip::test_with_password(&path, password)
            .with_context(|| format!("压缩包校验失败，保留 {}", path.display()))?;
        let entries = newzip::list_with_password(&path, password)
            .with_context(|| format!("无法列出压缩包 {}", path.display()))?;
        if entries.is_empty() {
            bail!("压缩包为空，拒绝清理原包");
        }

        // 返回的句柄锁住每个已验证输出，直到原包删除完毕才释放。
        let output_locks = verify_outputs(&path, dest, password, &entries, cancel)?;

        if cancel.load(Ordering::SeqCst) {
            bail!("已取消，保留原压缩包");
        }
        let after = inspect_source(&file, &path)?;
        let after_path = inspect_path(&path)?;
        check_source_info(after_path)?;
        if !after.id.same(id)
            || after.len != len
            || !after_path.id.same(id)
            || after_path.len != len
        {
            bail!("校验期间原压缩包发生变化，拒绝清理");
        }

        // 先释放只读锁，再取得不共享的 DELETE 句柄；只针对这个句柄删除。
        drop(file);
        let mut doomed = open_handle(
            &path,
            GENERIC_READ | DELETE,
            0,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .with_context(|| format!("无法取得独占删除句柄，保留 {}", path.display()))?;
        // 独占句柄在手时只按句柄复核，不再按路径开第二个句柄。
        let final_info = inspect_source(&doomed, &path)?;
        if !final_info.id.same(id) || final_info.len != len {
            bail!("原压缩包已被替换，拒绝清理");
        }
        let final_digest = hash_file(&mut doomed)
            .with_context(|| format!("无法复核原压缩包 {}", path.display()))?;
        if final_digest != digest {
            bail!("原压缩包内容已变化，拒绝清理");
        }
        if cancel.load(Ordering::SeqCst) {
            bail!("已取消，保留原压缩包");
        }

        mark_delete(&doomed)
            .with_context(|| format!("删除原压缩包失败，已保留 {}", path.display()))?;
        drop(doomed);
        drop(output_locks);
        Ok(())
    }
}

#[cfg(windows)]
fn ensure_local_archive(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("仅支持本机绝对路径");
    }

    let mut disk = None;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                    disk = Some(drive);
                }
                _ => bail!("不支持网络路径、UNC 或设备路径"),
            },
            Component::RootDir => {}
            Component::Normal(name) => {
                if name.to_string_lossy().contains(':') {
                    bail!("不支持备用数据流路径");
                }
            }
            Component::CurDir | Component::ParentDir => bail!("路径必须为规范绝对路径"),
        }
    }
    let Some(drive) = disk else {
        bail!("仅支持本地磁盘路径");
    };
    check_drive_type(drive)?;

    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !matches!(extension.as_str(), "zip" | "7z" | "rar") {
        bail!("仅支持 .zip、.7z、.rar 单卷压缩包");
    }
    ensure_single_volume(path)?;

    for parent in path.ancestors().skip(1) {
        let info =
            inspect_path(parent).with_context(|| format!("无法检查父目录 {}", parent.display()))?;
        if !info.is_dir() {
            bail!("父路径不是目录，拒绝清理：{}", parent.display());
        }
        if info.is_reparse() {
            bail!("父目录是重解析点，拒绝清理：{}", parent.display());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn check_drive_type(drive: u8) -> Result<()> {
    let root = format!("{}:\\", char::from(drive));
    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` 是以 NUL 结尾的合法 UTF-16 路径缓冲区，调用期间保持存活。
    let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
    match kind {
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK => Ok(()),
        DRIVE_REMOTE => bail!("不支持网络路径"),
        _ => bail!("不支持该磁盘类型，拒绝清理"),
    }
}

#[cfg(windows)]
fn ensure_single_volume(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if let Some(position) = name.rfind(".part")
        && name[position + 5..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    {
        bail!("不支持分卷压缩包");
    }

    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    for companion in ["z01", "r00"] {
        let candidate = path.with_file_name(format!("{stem}.{companion}"));
        if std::fs::symlink_metadata(&candidate).is_ok() {
            bail!("检测到分卷压缩包的其它卷，拒绝清理");
        }
    }

    // 旧式传统 RAR 分卷：同目录出现任意 `.r00`…`.r99`（及进位 `.s00`…）
    // 都说明这不是可逐包清理的单卷包。必须枚举目录，不能只探测 `.r00`，
    // 否则缺少 `.r00` 但存在 `.r01` 时会被误判为单卷。
    ensure_no_legacy_rar_companions(path, &stem)?;
    // 即使一个续卷都不在，首卷头声明自己是分卷时也必须保留原包。
    ensure_rar_not_multivolume(path)?;
    Ok(())
}

/// 文件名是否为旧式传统 RAR 续卷扩展名：`.r00`…`.r99`，进位后 `.s00`…。
#[cfg(windows)]
fn legacy_rar_volume_name(name: &str) -> bool {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let bytes = extension.as_bytes();
    bytes.len() == 3
        && (b'r'..=b'z').contains(&bytes[0].to_ascii_lowercase())
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
}

/// 同目录存在同主名的任意旧式 RAR 续卷时拒绝清理。
#[cfg(windows)]
fn ensure_no_legacy_rar_companions(path: &Path, stem: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let listing = std::fs::read_dir(parent)
        .with_context(|| format!("无法检查分卷所在目录 {}", parent.display()))?;
    for entry in listing {
        let entry = entry.with_context(|| format!("读取分卷目录项失败: {}", parent.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !legacy_rar_volume_name(name) {
            continue;
        }
        let candidate_stem = Path::new(name)
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if candidate_stem.eq_ignore_ascii_case(stem) {
            bail!("检测到旧式 RAR 分卷的其它卷（{name}），拒绝逐个清理");
        }
    }
    Ok(())
}

/// RAR4 主头类型。
#[cfg(windows)]
const RAR4_MAIN_HEADER: u8 = 0x73;
/// RAR4 主头固定部分长度：`HEAD_CRC`(2) `HEAD_TYPE`(1) `HEAD_FLAGS`(2) `HEAD_SIZE`(2)。
#[cfg(windows)]
const RAR4_MAIN_HEADER_LEN: usize = 7;
/// RAR5 头开头的 `HEAD_CRC` 长度。
#[cfg(windows)]
const RAR5_HEAD_CRC_LEN: usize = 4;
/// RAR5 `HEAD_FLAGS` 的 bit0：其后还有 `EXTRA_AREA_SIZE` 变长整数。
#[cfg(windows)]
const RAR5_HEAD_EXTRA_AREA: u64 = 0x0001;
/// RAR5 `HEAD_FLAGS` 的 bit1：其后还有 `DATA_SIZE` 变长整数。
#[cfg(windows)]
const RAR5_HEAD_DATA_AREA: u64 = 0x0002;
/// RAR5 已定义的 `HEAD_FLAGS` 位（bit0..=bit6）；更高位未知，不能假定单卷。
#[cfg(windows)]
const RAR5_HEAD_KNOWN_FLAGS: u64 = 0x007F;
/// 分卷标志在 RAR4 主头 flags 与 RAR5 归档 flags 中同为最低位。
#[cfg(windows)]
const RAR_VOLUME_FLAG: u64 = 0x0001;
/// RAR5 归档主头类型。
#[cfg(windows)]
const RAR5_MAIN_HEADER: u64 = 1;
/// 判断 RAR 卷标志时最多读取的文件头长度。
#[cfg(windows)]
const RAR_HEADER_PROBE: usize = 4096;

/// 读取 RAR 头，判断首卷是否声明自己属于分卷集合。
///
/// 这样即使 `.r00` 已缺失，也不能把旧式首卷当成普通单卷删除。只有明确解析出
/// “不是分卷”时才放行；非 RAR4/RAR5 签名、头被截断、变长整数越界或溢出、
/// 主头类型或标志位未知时一律拒绝清理，绝不在无法判断时自动删除。
#[cfg(windows)]
fn ensure_rar_not_multivolume(path: &Path) -> Result<()> {
    if !path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rar"))
    {
        return Ok(());
    }
    let mut file =
        File::open(path).with_context(|| format!("无法读取原压缩包文件头 {}", path.display()))?;
    let mut buffer = vec![0_u8; RAR_HEADER_PROBE];
    let filled = read_prefix(&mut file, &mut buffer)
        .with_context(|| format!("无法读取原压缩包文件头 {}", path.display()))?;
    let head = &buffer[..filled];

    let multivolume = if head.starts_with(&RAR4_SIGNATURE) {
        rar4_is_multivolume(head)
    } else if head.starts_with(&RAR5_SIGNATURE) {
        rar5_is_multivolume(head)
    } else {
        bail!(
            "文件头不是 RAR4/RAR5，无法确定卷标志，拒绝清理：{}",
            path.display()
        )
    };
    match multivolume {
        Some(true) => bail!("原压缩包是传统 RAR 分卷的首卷，即使续卷缺失也拒绝逐个清理"),
        Some(false) => Ok(()),
        None => bail!("RAR 头被截断或卷标志无法确定，拒绝清理：{}", path.display()),
    }
}

/// RAR4 主头 `HEAD_FLAGS & MHD_VOLUME`。
///
/// 先确认主头固定字段齐全、`HEAD_TYPE` 是主头，且声明的头长度没有超出实际
/// 读到的字节；任何一项不满足都返回 `None`，表示无法确定卷标志。
#[cfg(windows)]
fn rar4_is_multivolume(head: &[u8]) -> Option<bool> {
    if !head.starts_with(&RAR4_SIGNATURE) {
        return None;
    }
    let archive = head.get(RAR4_SIGNATURE.len()..)?;
    if archive.len() < RAR4_MAIN_HEADER_LEN || archive[2] != RAR4_MAIN_HEADER {
        return None;
    }
    let flags = u16::from_le_bytes([archive[3], archive[4]]);
    let head_size = usize::from(u16::from_le_bytes([archive[5], archive[6]]));
    if head_size < RAR4_MAIN_HEADER_LEN || archive.len() < head_size {
        return None;
    }
    Some(u64::from(flags) & RAR_VOLUME_FLAG != 0)
}

/// RAR5 归档主头的 `ARC_FLAGS & 0x0001`。
///
/// 真实头布局是：`HEAD_CRC`(4) 之后依次 `HEAD_SIZE`、`HEAD_TYPE`、`HEAD_FLAGS`
/// 三个变长整数。`HEAD_SIZE` 从 `HEAD_TYPE` 起算到主头末尾（含额外区），不含
/// `HEAD_CRC` 与它自身；完整主头必须落在已读字节内，否则无法判断。`HEAD_FLAGS`
/// 的 bit0 表示其后还有 `EXTRA_AREA_SIZE`，bit1 表示还有 `DATA_SIZE`，两者都不是
/// `ARC_FLAGS`，必须先跳过，否则会把额外区字节误当成归档标志而把普通单卷判成分卷。
/// `ARC_FLAGS` 只能在去掉末尾额外区的主头主体内解析。任何越界、溢出或未知字段
/// 都返回 `None`。
#[cfg(windows)]
fn rar5_is_multivolume(head: &[u8]) -> Option<bool> {
    if !head.starts_with(&RAR5_SIGNATURE) {
        return None;
    }
    let mut position = RAR5_SIGNATURE.len() + RAR5_HEAD_CRC_LEN;
    let head_size = usize::try_from(read_vint(head, &mut position)?).ok()?;
    if head_size == 0 {
        return None;
    }
    // 从读完 `HEAD_SIZE` 的当前位置起算，完整主头必须已经读入。
    let end = position.checked_add(head_size)?;
    let body = head.get(..end)?;
    let head_type = read_vint(body, &mut position)?;
    if head_type != RAR5_MAIN_HEADER {
        return None;
    }
    let head_flags = read_vint(body, &mut position)?;
    if head_flags & !RAR5_HEAD_KNOWN_FLAGS != 0 {
        return None;
    }
    // 可选的额外区长度与数据长度：只需要按变长整数跳过，不能当作归档标志。
    let extra_area_size = if head_flags & RAR5_HEAD_EXTRA_AREA != 0 {
        usize::try_from(read_vint(body, &mut position)?).ok()?
    } else {
        0
    };
    if head_flags & RAR5_HEAD_DATA_AREA != 0 {
        let _data_size = read_vint(body, &mut position)?;
    }
    // `ARC_FLAGS` 属于主头主体；额外区在其之后，越界即无法判断。
    let main_end = end.checked_sub(extra_area_size)?;
    let archive_flags = read_vint(body.get(..main_end)?, &mut position)?;
    Some(archive_flags & RAR_VOLUME_FLAG != 0)
}

/// 读取 RAR5 的无符号变长整数；越界、非法或超出 `u64` 时返回 `None`。
///
/// 每个字节低 7 位有效，最高位表示后面还有。`u64` 最多容纳 10 组，最后一组
/// 只剩 1 个有效位；任何在左移中被丢弃的高位都视为溢出，绝不静默截断。
#[cfg(windows)]
fn read_vint(data: &[u8], position: &mut usize) -> Option<u64> {
    /// `u64` 最多用 10 个 7 位分组表示。
    const MAX_GROUPS: u32 = 10;

    let mut value = 0_u64;
    for group in 0..MAX_GROUPS {
        let byte = *data.get(*position)?;
        *position += 1;
        let payload = u64::from(byte & 0x7F);
        let shift = group * 7;
        let shifted = payload.checked_shl(shift)?;
        if shifted >> shift != payload {
            return None;
        }
        value = value.checked_add(shifted)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(windows)]
fn open_handle(path: &Path, access: u32, share: u32, flags: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .access_mode(access)
        .share_mode(share)
        .custom_flags(flags);
    options.open(path)
}

#[cfg(windows)]
fn inspect_handle(file: &File, path: &Path) -> Result<FileInfo> {
    let mut raw = ByHandleFileInformation::default();
    // SAFETY: 句柄由 `file` 持有且有效；`raw` 是精确匹配 Win32 布局的可写缓冲区，
    // 大小由类型本身保证，调用期间保持存活。
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut raw) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return Err::<FileInfo, _>(error)
            .with_context(|| format!("无法读取文件信息 {}", path.display()));
    }
    Ok(FileInfo::from_raw(&raw))
}

#[cfg(windows)]
fn check_source_info(info: FileInfo) -> Result<()> {
    if info.is_dir() {
        bail!("原压缩包不是普通文件");
    }
    if info.is_reparse() {
        bail!("原压缩包是重解析点，拒绝清理");
    }
    if info.links != 1 {
        bail!("原压缩包存在硬链接或无法确认唯一性，拒绝清理");
    }
    Ok(())
}

#[cfg(windows)]
fn inspect_source(file: &File, path: &Path) -> Result<FileInfo> {
    let info = inspect_handle(file, path)?;
    check_source_info(info)?;
    Ok(info)
}

/// 只查属性的路径级复核：access 为 0，共享读/写/删除，绝不跟随重解析点。
///
/// 这样即使调用方已持有该路径的独占或专用句柄也不会冲突；已持有独占
/// `DELETE` 句柄时调用方不应再调用本函数。
#[cfg(windows)]
fn inspect_path(path: &Path) -> Result<FileInfo> {
    let file = open_handle(
        path,
        0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
    )
    .with_context(|| format!("无法复核路径 {}", path.display()))?;
    inspect_handle(&file, path)
}

#[cfg(windows)]
fn hash_file(file: &mut File) -> io::Result<[u8; 32]> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(finish_hash(hasher))
}

#[cfg(windows)]
fn finish_hash(hasher: Sha256) -> [u8; 32] {
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 从已锁定文件的开头读取至多 `buf.len()` 字节，返回真实读到的字节数。
#[cfg(windows)]
fn read_prefix(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    file.seek(SeekFrom::Start(0))?;
    let mut filled = 0_usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// 读取已锁定原包的真实文件头，要求与扩展名严格一致。
///
/// `.zip` 必须直接以本地文件头 `PK\x03\x04` 开头；`.rar` 只接受 RAR4 / RAR5
/// 签名；`.7z` 只接受 7z 签名。`MZ` 自解压头、脚本头或任何其它前缀一律视为
/// 伪装包，直接报错保留原件，绝不因为扩展名正确就允许自动清理。
#[cfg(windows)]
fn check_signature(file: &mut File, path: &Path) -> Result<()> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let mut buf = [0_u8; 8];
    let filled = read_prefix(file, &mut buf)
        .with_context(|| format!("无法读取原压缩包文件头 {}", path.display()))?;
    let head = &buf[..filled];

    let matched = match extension.as_str() {
        "zip" => head.starts_with(&ZIP_LOCAL_HEADER_SIGNATURE),
        "rar" => head.starts_with(&RAR4_SIGNATURE) || head.starts_with(&RAR5_SIGNATURE),
        "7z" => head.starts_with(&SEVEN_ZIP_SIGNATURE),
        _ => bail!("仅支持 .zip、.7z、.rar 单卷压缩包"),
    };
    if !matched {
        bail!("原压缩包文件头与扩展名 .{extension} 不符，疑似自解压或伪装包，拒绝清理");
    }
    Ok(())
}

/// 目标目录本身及其祖先都必须是普通目录，不允许任何重解析点。
#[cfg(windows)]
fn verify_dest(dest: &Path) -> Result<()> {
    for ancestor in dest.ancestors() {
        let info = inspect_path(ancestor)
            .with_context(|| format!("无法检查输出目录 {}", ancestor.display()))?;
        if !info.is_dir() {
            bail!("输出路径不是目录：{}", ancestor.display());
        }
        if info.is_reparse() {
            bail!(
                "输出目录或其上级是链接或重解析点，拒绝清理：{}",
                ancestor.display()
            );
        }
    }
    Ok(())
}

/// 打开输出目录并保留句柄：不共享删除，验证完成后目录也不能被改名或删除。
#[cfg(windows)]
fn lock_output_dir(dir: &Path) -> Result<File> {
    let file = open_handle(
        dir,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
    )
    .with_context(|| format!("无法打开输出目录 {}", dir.display()))?;
    let info = inspect_handle(&file, dir)?;
    if !info.is_dir() {
        bail!("输出路径不是目录：{}", dir.display());
    }
    if info.is_reparse() {
        bail!("输出目录是链接或重解析点：{}", dir.display());
    }
    Ok(file)
}

#[cfg(windows)]
fn lock_output_dir_once(
    dir: &Path,
    locks: &mut Vec<File>,
    locked: &mut HashSet<PathBuf>,
) -> Result<()> {
    if !locked.insert(dir.to_path_buf()) {
        return Ok(());
    }
    locks.push(lock_output_dir(dir)?);
    Ok(())
}

/// 逐级锁定 `dest` 到目标父目录之间的所有目录，并确认为非重解析点。
#[cfg(windows)]
fn lock_output_parents(
    target: &Path,
    dest: &Path,
    locks: &mut Vec<File>,
    locked: &mut HashSet<PathBuf>,
) -> Result<()> {
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut current = target.parent();
    loop {
        let Some(parent) = current else {
            bail!("输出路径不在目标目录内：{}", target.display());
        };
        if !parent.starts_with(dest) {
            bail!("输出路径越界：{}", target.display());
        }
        chain.push(parent.to_path_buf());
        if parent == dest {
            break;
        }
        current = parent.parent();
    }
    for parent in chain.iter().rev() {
        lock_output_dir_once(parent, locks, locked)?;
    }
    Ok(())
}

/// 依次复核清单中的每个条目，返回保持打开的输出锁。
///
/// 句柄集合包含每个输出文件以及沿途目录；调用方必须在原包删除完成后才释放，
/// 否则窗口期内他人可以改写或替换已通过验证的输出。
#[cfg(windows)]
fn verify_outputs(
    archive: &Path,
    dest: &Path,
    password: Option<&str>,
    entries: &[newzip::Entry],
    cancel: &AtomicBool,
) -> Result<Vec<File>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut files: HashSet<PathBuf> = HashSet::new();
    let mut locks: Vec<File> = Vec::new();
    let mut locked_dirs: HashSet<PathBuf> = HashSet::new();
    let mut file_count = 0_usize;

    for (index, entry) in entries.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            bail!("已取消，保留原压缩包");
        }

        let relative = safe_relative(&entry.name)
            .with_context(|| format!("压缩包条目路径不安全：{}", entry.name))?;
        let key = relative.to_string_lossy().replace('\\', "/").to_lowercase();
        if !seen.insert(key) {
            bail!("压缩包包含重复条目路径：{}", entry.name);
        }

        let target = dest.join(&relative);
        if entry.is_dir {
            if files.contains(&relative) {
                bail!("压缩包内文件与目录路径冲突：{}", entry.name);
            }
            lock_output_parents(&target, dest, &mut locks, &mut locked_dirs)?;
            lock_output_dir_once(&target, &mut locks, &mut locked_dirs)?;
        } else {
            for ancestor in relative.ancestors().skip(1) {
                if files.contains(ancestor) {
                    bail!("压缩包内条目路径冲突：{}", entry.name);
                }
            }
            files.insert(relative);
            file_count += 1;
            lock_output_parents(&target, dest, &mut locks, &mut locked_dirs)?;
            let file = verify_output_file(archive, index, &target, entry.size, password, cancel)
                .with_context(|| format!("输出文件校验失败：{}", target.display()))?;
            locks.push(file);
        }
    }

    if file_count == 0 {
        bail!("压缩包不含任何文件，拒绝清理原包");
    }
    Ok(locks)
}

/// 校验单个输出文件，成功时返回已 `sync_all` 且已比对内容的读锁。
#[cfg(windows)]
fn verify_output_file(
    archive: &Path,
    index: usize,
    target: &Path,
    expected_len: u64,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<File> {
    let mut file = open_handle(
        target,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ,
        FILE_FLAG_OPEN_REPARSE_POINT,
    )
    .with_context(|| format!("无法打开输出文件 {}", target.display()))?;
    let info = inspect_handle(&file, target)?;
    if info.is_dir() {
        bail!("输出路径不是普通文件");
    }
    if info.is_reparse() {
        bail!("输出文件是链接或重解析点");
    }
    if info.links != 1 {
        bail!("输出文件存在硬链接或无法确认唯一性");
    }
    if info.len != expected_len {
        bail!("输出文件长度不匹配");
    }
    let path_info =
        inspect_path(target).with_context(|| format!("无法复核输出文件 {}", target.display()))?;
    if path_info.is_dir()
        || path_info.is_reparse()
        || path_info.links != 1
        || path_info.len != info.len
        || !path_info.id.same(info.id)
    {
        bail!("输出文件已被替换");
    }

    file.sync_all()
        .with_context(|| format!("无法同步输出文件 {}", target.display()))?;
    let actual = hash_file(&mut file)?;
    let (expected, streamed_len) = entry_hash(archive, index, password)?;
    if actual != expected || streamed_len != expected_len {
        bail!("输出文件内容或长度与压缩包不一致");
    }
    if cancel.load(Ordering::SeqCst) {
        bail!("已取消，保留原压缩包");
    }
    Ok(file)
}

#[cfg(windows)]
struct HashSink {
    hasher: Sha256,
    len: u64,
}

#[cfg(windows)]
impl Write for HashSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len =
            u64::try_from(buf.len()).map_err(|_| io::Error::other("条目数据长度超出 u64 范围"))?;
        self.len = self
            .len
            .checked_add(len)
            .ok_or_else(|| io::Error::other("条目数据长度溢出"))?;
        self.hasher.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
fn entry_hash(archive: &Path, index: usize, password: Option<&str>) -> Result<([u8; 32], u64)> {
    let mut sink = HashSink {
        hasher: Sha256::new(),
        len: 0,
    };
    newzip::stream_entry(archive, index, password, &mut sink)
        .with_context(|| format!("无法读取压缩包第 {} 个条目", index + 1))?;
    Ok((finish_hash(sink.hasher), sink.len))
}

#[cfg(windows)]
const RESERVED_NAMES: [&str; 30] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

#[cfg(windows)]
fn safe_relative(name: &str) -> Result<PathBuf> {
    let trimmed = name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        bail!("空路径");
    }

    let mut out = PathBuf::new();
    for part in trimmed.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            bail!("包含空路径段或越界路径段");
        }
        if part.ends_with([' ', '.']) {
            bail!("路径段以点或空格结尾");
        }
        if part
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        {
            bail!("包含 Windows 禁用字符");
        }
        let stem = part
            .split('.')
            .next()
            .unwrap_or(part)
            .trim_end()
            .to_ascii_uppercase();
        if RESERVED_NAMES.contains(&stem.as_str()) {
            bail!("使用 Windows 保留设备名");
        }
        out.push(part);
    }
    Ok(out)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleFileInformation) -> i32;
    fn SetFileInformationByHandle(
        file: *mut c_void,
        class: i32,
        info: *mut c_void,
        size: u32,
    ) -> i32;
}

#[cfg(windows)]
fn mark_delete(file: &File) -> io::Result<()> {
    // FILE_DISPOSITION_INFO 只有一个 BOOLEAN 字段，总长度为 1 字节。
    let mut info: u8 = 1;
    // SAFETY: 句柄由 `File` 持有且已取得 DELETE 权限；缓冲区是栈上 1 字节，
    // 与 FILE_DISPOSITION_INFO 的大小完全一致，调用期间保持有效。
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO_CLASS,
            (&raw mut info).cast::<c_void>(),
            1,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    struct Fixture {
        _dir: tempfile::TempDir,
        archive: PathBuf,
        dest: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("payload");
        std::fs::create_dir(&input).unwrap();
        std::fs::write(input.join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(input.join("sub")).unwrap();
        std::fs::write(input.join("sub").join("b.bin"), [0_u8, 1, 2, 3]).unwrap();

        let archive = dir.path().join("sample.zip");
        newzip::create(&archive, &input).unwrap();
        let dest = dir.path().join("out");
        Fixture {
            _dir: dir,
            archive,
            dest,
        }
    }

    fn extract(fixture: &Fixture) {
        newzip::extract_with_password(&fixture.archive, &fixture.dest, 1, None).unwrap();
    }

    fn kept(fixture: &Fixture) -> bool {
        fixture.archive.is_file() && fixture.dest.is_dir()
    }

    #[test]
    fn success_deletes_original() {
        let fixture = fixture();
        let guard = begin(&fixture.archive).unwrap();
        extract(&fixture);
        guard
            .finish(&fixture.dest, None, &AtomicBool::new(false))
            .unwrap();
        assert!(!fixture.archive.exists());
        assert!(fixture.dest.is_dir());
    }

    #[test]
    fn cancel_preserves_original() {
        let fixture = fixture();
        let guard = begin(&fixture.archive).unwrap();
        extract(&fixture);
        let cancel = AtomicBool::new(true);
        assert!(guard.finish(&fixture.dest, None, &cancel).is_err());
        assert!(kept(&fixture));
    }

    #[test]
    fn missing_entry_preserves_original() {
        let fixture = fixture();
        let guard = begin(&fixture.archive).unwrap();
        extract(&fixture);
        std::fs::remove_file(fixture.dest.join("a.txt")).unwrap();
        assert!(
            guard
                .finish(&fixture.dest, None, &AtomicBool::new(false))
                .is_err()
        );
        assert!(kept(&fixture));
    }

    #[test]
    fn same_length_tamper_preserves_original() {
        let fixture = fixture();
        let guard = begin(&fixture.archive).unwrap();
        extract(&fixture);
        std::fs::write(fixture.dest.join("a.txt"), b"HELLO").unwrap();
        assert!(
            guard
                .finish(&fixture.dest, None, &AtomicBool::new(false))
                .is_err()
        );
        assert!(kept(&fixture));
    }

    #[test]
    fn hard_linked_output_preserves_original() {
        let fixture = fixture();
        let guard = begin(&fixture.archive).unwrap();
        extract(&fixture);
        let extra = fixture.dest.join("extra.txt");
        std::fs::hard_link(fixture.dest.join("a.txt"), &extra).unwrap();
        assert!(
            guard
                .finish(&fixture.dest, None, &AtomicBool::new(false))
                .is_err()
        );
        assert!(kept(&fixture));
    }

    #[test]
    fn wrong_output_path_preserves_original() {
        let fixture = fixture();
        let guard = begin(&fixture.archive).unwrap();
        extract(&fixture);
        let missing = fixture.dest.join("missing");
        assert!(
            guard
                .finish(&missing, None, &AtomicBool::new(false))
                .is_err()
        );
        assert!(kept(&fixture));
    }

    #[test]
    fn verified_outputs_lock_blocks_other_writers() {
        let fixture = fixture();
        extract(&fixture);
        let entries = newzip::list_with_password(&fixture.archive, None).unwrap();
        let locks = verify_outputs(
            &fixture.archive,
            &fixture.dest,
            None,
            &entries,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!locks.is_empty());

        let target = fixture.dest.join("a.txt");
        assert!(std::fs::write(&target, b"nope").is_err());
        assert!(std::fs::remove_file(&target).is_err());
        assert!(std::fs::rename(&fixture.dest, fixture.dest.with_extension("gone")).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"hello");

        drop(locks);
        std::fs::write(&target, b"after").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"after");
    }

    #[test]
    fn empty_archive_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("empty");
        std::fs::create_dir(&input).unwrap();
        let archive = dir.path().join("empty.zip");
        newzip::create(&archive, &input).unwrap();
        let dest = dir.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        let guard = begin(&archive).unwrap();
        assert!(guard.finish(&dest, None, &AtomicBool::new(false)).is_err());
        assert!(archive.is_file());
    }

    #[test]
    fn directory_only_archive_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("dirs");
        std::fs::create_dir(&input).unwrap();
        std::fs::create_dir(input.join("empty")).unwrap();
        let archive = dir.path().join("dirs.zip");
        newzip::create(&archive, &input).unwrap();
        let dest = dir.path().join("out");
        newzip::extract_with_password(&archive, &dest, 1, None).unwrap();

        let guard = begin(&archive).unwrap();
        assert!(guard.finish(&dest, None, &AtomicBool::new(false)).is_err());
        assert!(archive.is_file());
    }

    /// 把已解压成功的样本 ZIP 改名为 `.7z`：`begin` 不拒绝，`finish` 必须因
    /// 真实文件头与扩展名不符而报错，并原样保留改名后的包。
    #[test]
    fn renamed_zip_as_7z_preserves_original() {
        let fixture = fixture();
        extract(&fixture);
        let renamed = fixture.archive.with_extension("7z");
        std::fs::rename(&fixture.archive, &renamed).unwrap();

        let guard = begin(&renamed).unwrap();
        let error = guard
            .finish(&fixture.dest, None, &AtomicBool::new(false))
            .expect_err("ZIP 改名成 .7z 不应通过文件头校验");
        assert!(
            error.to_string().contains("文件头"),
            "错误应说明文件头与扩展名不符"
        );
        assert!(renamed.is_file(), "文件头不符时必须保留原包");
        assert!(fixture.dest.is_dir(), "已解压内容不应被清理");
    }

    /// 同上，改名为 `.rar`：真实头不是 RAR4/RAR5，卷标志无法确定，`begin`
    /// 会直接拒绝；即使走到 `finish`，文件头校验也不会通过。两条路径都必须
    /// 原样保留改名后的包。
    #[test]
    fn renamed_zip_as_rar_preserves_original() {
        let fixture = fixture();
        extract(&fixture);
        let renamed = fixture.archive.with_extension("rar");
        std::fs::rename(&fixture.archive, &renamed).unwrap();

        if let Ok(guard) = begin(&renamed) {
            assert!(
                guard
                    .finish(&fixture.dest, None, &AtomicBool::new(false))
                    .is_err()
            );
        }
        assert!(renamed.is_file(), "文件头不符时必须保留原包");
        assert!(fixture.dest.is_dir(), "已解压内容不应被清理");
    }

    /// 在真实 ZIP 前加 `MZ` 自解压头：内容仍是合法 ZIP，但绝不能被自动清理。
    #[test]
    fn mz_prefixed_zip_preserves_original() {
        let fixture = fixture();
        extract(&fixture);

        let original = std::fs::read(&fixture.archive).unwrap();
        assert!(original.starts_with(&ZIP_LOCAL_HEADER_SIGNATURE));
        let mut disguised = Vec::with_capacity(original.len() + 4);
        disguised.extend_from_slice(b"MZ\x90\x00");
        disguised.extend_from_slice(&original);
        std::fs::write(&fixture.archive, &disguised).unwrap();

        let guard = begin(&fixture.archive).unwrap();
        let error = guard
            .finish(&fixture.dest, None, &AtomicBool::new(false))
            .expect_err("MZ 自解压头不应通过文件头校验");
        assert!(
            error.to_string().contains("文件头"),
            "错误应说明文件头与扩展名不符"
        );
        assert!(fixture.archive.is_file(), "伪装包必须保留");
        assert_eq!(
            std::fs::read(&fixture.archive).unwrap(),
            disguised,
            "原包必须逐字节原样保留"
        );
    }

    // ---- Windows 真实引擎回归：默认 #[ignore]，需 `--ignored` 显式运行 ----
    //
    // 这里只使用一次性临时样本。口令常量仅用于本地临时包，任何断言消息、
    // 跳过提示和错误输出都不得写出完整口令。

    /// 一次性临时 AES ZIP 的正确口令（非用户凭据）。
    const AES_PASSWORD: &str = "newzip-regression-aes";
    /// 与上面对应的错误口令。
    const AES_WRONG_PASSWORD: &str = "newzip-regression-wrong";

    /// 长度与 SHA-256，用来确认样本原件未被改动。
    fn file_digest(path: &Path) -> ([u8; 32], u64) {
        let mut file = File::open(path).unwrap();
        let digest = hash_file(&mut file).unwrap();
        (digest, file.metadata().unwrap().len())
    }

    /// 在 `dir` 下生成一个 AES-256 加密的一次性 ZIP，返回包路径。
    fn aes_zip(dir: &Path, name: &str) -> PathBuf {
        let input = dir.join("secret");
        std::fs::create_dir_all(input.join("sub")).unwrap();
        std::fs::write(input.join("a.txt"), b"aes payload").unwrap();
        std::fs::write(input.join("sub").join("b.bin"), [9_u8, 8, 7]).unwrap();
        let archive = dir.join(name);
        newzip::create_many(&archive, std::slice::from_ref(&input), Some(AES_PASSWORD)).unwrap();
        archive
    }

    #[test]
    #[ignore = "需真实 AES 引擎：用 --ignored 显式运行"]
    fn aes_zip_correct_password_deletes_temp_archive_only() {
        let dir = tempfile::tempdir().unwrap();
        let archive = aes_zip(dir.path(), "aes-ok.zip");
        let dest = dir.path().join("out");

        let guard = begin(&archive).unwrap();
        newzip::extract_with_password(&archive, &dest, 1, Some(AES_PASSWORD)).unwrap();
        guard
            .finish(&dest, Some(AES_PASSWORD), &AtomicBool::new(false))
            .unwrap();

        assert!(!archive.exists(), "临时 AES ZIP 应在复核后被删除");
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"aes payload");
        assert_eq!(
            std::fs::read(dest.join("sub").join("b.bin")).unwrap(),
            [9_u8, 8, 7]
        );
    }

    #[test]
    #[ignore = "需真实 AES 引擎：用 --ignored 显式运行"]
    fn aes_zip_wrong_password_keeps_temp_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = aes_zip(dir.path(), "aes-wrong.zip");
        let dest = dir.path().join("out");

        let guard = begin(&archive).unwrap();
        let error = newzip::extract_with_password(&archive, &dest, 1, Some(AES_WRONG_PASSWORD))
            .expect_err("错误口令不应解压成功");
        assert!(
            !error.to_string().contains(AES_WRONG_PASSWORD),
            "错误信息不得包含口令"
        );
        assert!(
            guard
                .finish(&dest, Some(AES_WRONG_PASSWORD), &AtomicBool::new(false))
                .is_err()
        );
        assert!(archive.is_file(), "错误口令后必须保留临时 AES ZIP");
    }

    /// 在样本目录、当前目录、清单目录与 PATH 中寻找同目录的 `7z.exe`。
    fn find_7z(sample: &Path) -> Option<PathBuf> {
        let mut candidates = vec![sample.join("7z.exe")];
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join("7z.exe"));
        }
        candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("7z.exe"));
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                candidates.push(dir.join("7z.exe"));
            }
        }
        candidates.into_iter().find(|path| path.is_file())
    }

    /// 用同目录 `7z.exe a` 生成两层目录、两文件的一次性 `.7z`；找不到工具返回 `None`。
    fn create_7z(dir: &Path) -> Option<PathBuf> {
        let tool = find_7z(dir)?;
        let input = dir.join("input");
        std::fs::create_dir_all(input.join("a").join("b")).unwrap();
        std::fs::write(input.join("a").join("first.txt"), b"seven top file").unwrap();
        std::fs::write(
            input.join("a").join("b").join("second.bin"),
            [7_u8, 0, 1, 2, 3],
        )
        .unwrap();

        let status = std::process::Command::new(tool.as_os_str())
            .current_dir(dir)
            .arg("a")
            .arg("-t7z")
            .arg("-y")
            .arg("engine.7z")
            .arg("input")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("无法启动 7z.exe");
        assert!(status.success(), "7z.exe 创建样本失败");
        let archive = dir.join("engine.7z");
        assert!(archive.is_file(), "7z.exe 未生成样本");
        Some(archive)
    }

    #[test]
    #[ignore = "需同目录 7z.exe：用 --ignored 显式运行"]
    fn seven_zip_engine_round_trip_removes_only_temp_archive() {
        let dir = tempfile::tempdir().unwrap();
        let Some(archive) = create_7z(dir.path()) else {
            eprintln!("跳过：未找到同一目录下的 7z.exe");
            return;
        };
        let entries = newzip::list_with_password(&archive, None).unwrap();
        // 两层目录、两文件：包内必须正好两个文件条目。
        assert_eq!(entries.iter().filter(|entry| !entry.is_dir).count(), 2);

        let dest = dir.path().join("out");
        let guard = begin(&archive).unwrap();
        newzip::extract_with_password(&archive, &dest, 1, None).unwrap();
        guard.finish(&dest, None, &AtomicBool::new(false)).unwrap();

        assert!(!archive.exists(), "临时 .7z 应在复核后被删除");
        let top = dest.join("input").join("a");
        assert_eq!(
            std::fs::read(top.join("first.txt")).unwrap(),
            b"seven top file"
        );
        assert_eq!(
            std::fs::read(top.join("b").join("second.bin")).unwrap(),
            [7_u8, 0, 1, 2, 3]
        );
        assert!(dest.is_dir(), "解压内容必须保留");
    }

    #[test]
    #[ignore = "需 NEWZIP_RAR_FIXTURES 指向真实 RAR 样本目录"]
    fn rar_fixtures_round_trip_removes_only_temp_copies() {
        let Some(fixtures) = std::env::var_os("NEWZIP_RAR_FIXTURES") else {
            eprintln!("跳过：NEWZIP_RAR_FIXTURES 未设置");
            return;
        };
        let fixtures = PathBuf::from(fixtures);
        let names = ["rar_binary_data.rar", "rar5_multiple_files_solid.rar"];

        // 先记录原件指纹；整个测试只读取原件，只有临时副本会被删除。
        let mut originals = Vec::with_capacity(names.len());
        for name in names {
            let original = fixtures.join(name);
            assert!(original.is_file(), "缺少 RAR 样本：{}", original.display());
            let before = file_digest(&original);
            originals.push((original, before));
        }

        let dir = tempfile::tempdir().unwrap();
        for (index, (original, before)) in originals.iter().enumerate() {
            let copy = dir.path().join(format!("case-{index}-{}", names[index]));
            std::fs::copy(original.as_path(), copy.as_path()).unwrap();
            let dest = dir.path().join(format!("out-{index}"));

            let entries = newzip::list_with_password(&copy, None).unwrap();
            assert!(
                entries.iter().any(|entry| !entry.is_dir),
                "样本应包含文件：{}",
                original.display()
            );

            let guard = begin(&copy).unwrap();
            newzip::extract_with_password(&copy, &dest, 1, None).unwrap();
            guard.finish(&dest, None, &AtomicBool::new(false)).unwrap();

            assert!(!copy.exists(), "临时 RAR 副本应被删除");
            for entry in entries.iter().filter(|entry| !entry.is_dir) {
                let target = dest.join(entry.name.as_str());
                assert!(target.is_file(), "输出缺失：{}", entry.name);
                assert_eq!(
                    std::fs::metadata(&target).unwrap().len(),
                    entry.size,
                    "输出长度不符：{}",
                    entry.name
                );
            }

            assert_eq!(file_digest(original), *before, "样本原件被改动");
            assert!(original.is_file(), "样本原件必须保留");
        }
    }

    #[test]
    fn legacy_rar_volume_names_cover_rollover_only() {
        for name in [
            "Rar2.multi.r00",
            "Rar2.multi.r99",
            "Rar2.multi.s00",
            "Rar2.multi.z42",
            "RAR2.MULTI.R00",
        ] {
            assert!(legacy_rar_volume_name(name), "应识别旧式续卷：{name}");
        }
        for name in [
            "Rar2.multi.rar",
            "Rar2.multi.r0",
            "Rar2.multi.r000",
            "Rar2.multi.q00",
            "Rar2.multi.r00.bak",
        ] {
            assert!(!legacy_rar_volume_name(name), "不应误认：{name}");
        }
    }

    #[test]
    fn rar4_volume_flag_is_detected() {
        let mut head = [0_u8; 32];
        head[..RAR4_SIGNATURE.len()].copy_from_slice(&RAR4_SIGNATURE);
        let base = RAR4_SIGNATURE.len();
        head[base + 2] = RAR4_MAIN_HEADER;
        head[base + 5..base + 7].copy_from_slice(&13_u16.to_le_bytes());
        head[base + 3..base + 5].copy_from_slice(&1_u16.to_le_bytes());
        assert_eq!(rar4_is_multivolume(&head), Some(true));
        head[base + 3..base + 5].copy_from_slice(&0_u16.to_le_bytes());
        assert_eq!(rar4_is_multivolume(&head), Some(false));

        // 头声明的长度超出实际读到的字节、或类型不是主头时，卷标志无法确定。
        head[base + 5..base + 7].copy_from_slice(&64_u16.to_le_bytes());
        assert_eq!(rar4_is_multivolume(&head), None);
        head[base + 5..base + 7].copy_from_slice(&13_u16.to_le_bytes());
        head[base + 2] = 0x74;
        assert_eq!(rar4_is_multivolume(&head), None);
        assert_eq!(rar4_is_multivolume(&head[..RAR4_SIGNATURE.len() + 4]), None);
    }

    /// 真实单卷 RAR5 归档主头的前 24 字节：solid 单卷，`ARC_FLAGS = 0x04`。
    ///
    /// `HEAD_FLAGS = 0x05`（bit0 置位）意味着 `HEAD_FLAGS` 之后还有
    /// `EXTRA_AREA_SIZE`，正是它让旧读法把额外区字节误当成分卷标志。
    const RAR5_SINGLE_VOLUME_HEAD: [u8; 24] = [
        0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00, // Rar!\x1A\x07\x01\x00
        0x09, 0xEF, 0xC8, 0x6F, // HEAD_CRC
        0x0B, // HEAD_SIZE
        0x01, // HEAD_TYPE = 归档主头
        0x05, // HEAD_FLAGS：bit0 有 EXTRA_AREA_SIZE，bit1 无 DATA_SIZE
        0x07, // EXTRA_AREA_SIZE
        0x04, // ARC_FLAGS = 0x04：solid，非分卷
        0x06, 0x01, 0x01, 0x80, 0x80, 0x80, 0x00, // 额外区（定位记录）
    ];

    /// 按 RAR5 规则把无符号整数编码成变长整数：每字节低 7 位有效，最高位表示后续还有。
    ///
    /// 例如 `0x80` 不是合法单字节变长整数，必须编码为 `[0x80, 0x01]`。
    fn push_vint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = u8::try_from(value & 0x7F).unwrap();
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    /// 按 RAR5 真实布局拼一个归档主头：可选字段按 `HEAD_FLAGS` 决定是否出现。
    ///
    /// `HEAD_SIZE` 从 `HEAD_TYPE` 起算到末尾（含额外区），不含 `HEAD_CRC` 与
    /// `HEAD_SIZE` 自身；只有 `HEAD_FLAGS` 的 bit0 置位时才真正附加声明的额外区。
    fn rar5_main_head(head_flags: u8, archive_flags: u8) -> Vec<u8> {
        let extra_area: usize = if head_flags & 0x01 != 0 { 7 } else { 0 };

        let mut body = Vec::new();
        push_vint(&mut body, RAR5_MAIN_HEADER); // HEAD_TYPE = 主头
        push_vint(&mut body, u64::from(head_flags)); // HEAD_FLAGS
        if head_flags & 0x01 != 0 {
            push_vint(&mut body, u64::try_from(extra_area).unwrap()); // EXTRA_AREA_SIZE
        }
        if head_flags & 0x02 != 0 {
            push_vint(&mut body, 0); // DATA_SIZE
        }
        push_vint(&mut body, u64::from(archive_flags)); // ARC_FLAGS
        body.resize(body.len() + extra_area, 0); // 额外区实际内容

        let mut head = Vec::new();
        head.extend_from_slice(&RAR5_SIGNATURE);
        head.extend_from_slice(&[0_u8; RAR5_HEAD_CRC_LEN]);
        push_vint(&mut head, u64::try_from(body.len()).unwrap()); // HEAD_SIZE
        head.extend_from_slice(&body);
        head
    }

    #[test]
    fn rar5_single_volume_is_not_multivolume() {
        assert_eq!(rar5_is_multivolume(&RAR5_SINGLE_VOLUME_HEAD), Some(false));
    }

    #[test]
    fn rar5_volume_flag_is_detected() {
        let mut head = RAR5_SINGLE_VOLUME_HEAD;
        head[16] = 0x01; // ARC_FLAGS = 0x01：分卷首卷
        assert_eq!(rar5_is_multivolume(&head), Some(true));
    }

    /// bit0/bit1 都必须先跳过，`ARC_FLAGS` 才是紧随其后的那个变长整数。
    #[test]
    fn rar5_optional_fields_are_skipped_before_archive_flags() {
        assert_eq!(
            rar5_is_multivolume(&rar5_main_head(0x03, 0x04)),
            Some(false)
        );
        assert_eq!(rar5_is_multivolume(&rar5_main_head(0x03, 0x01)), Some(true));
        assert_eq!(rar5_is_multivolume(&rar5_main_head(0x02, 0x01)), Some(true));
        assert_eq!(
            rar5_is_multivolume(&rar5_main_head(0x02, 0x00)),
            Some(false)
        );
        assert_eq!(rar5_is_multivolume(&rar5_main_head(0x00, 0x01)), Some(true));
    }

    /// 截断、越界、溢出或未知字段时一律返回 `None`，禁止自动清理。
    #[test]
    fn rar5_truncated_or_overflowing_headers_are_unknown() {
        let head = RAR5_SINGLE_VOLUME_HEAD;
        // 主头声明 11 字节，只有真实读满这 24 字节才能判断卷标志。
        for cut in RAR5_SIGNATURE.len() + RAR5_HEAD_CRC_LEN..head.len() {
            assert_eq!(
                rar5_is_multivolume(&head[..cut]),
                None,
                "截断到 {cut} 字节时不得判定为单卷"
            );
        }
        assert_eq!(rar5_is_multivolume(&head), Some(false));

        // `HEAD_SIZE` 过小：连 `HEAD_FLAGS` 都放不下，多出来的字节不得被采用。
        let mut tiny = Vec::new();
        tiny.extend_from_slice(&RAR5_SIGNATURE);
        tiny.extend_from_slice(&[0_u8; RAR5_HEAD_CRC_LEN]);
        push_vint(&mut tiny, 1); // HEAD_SIZE 只覆盖 HEAD_TYPE
        push_vint(&mut tiny, RAR5_MAIN_HEADER);
        push_vint(&mut tiny, RAR_VOLUME_FLAG); // 看似分卷，但不在主头范围内
        assert_eq!(rar5_is_multivolume(&tiny), None);

        // `HEAD_SIZE` 超出实际读到的字节：完整主头不在已读范围内，必须拒绝。
        let mut past_end = head.to_vec();
        past_end[12] = 0x40; // 声明 64 字节，实际只有 24 字节
        assert_eq!(rar5_is_multivolume(&past_end), None);

        // 声明的额外区越出主头末尾：不得把额外区或其后字节当归档标志。
        let mut extra_past_end = head.to_vec();
        extra_past_end[15] = 0x7F;
        assert_eq!(rar5_is_multivolume(&extra_past_end), None);

        // 声明的额外区吃掉了 `ARC_FLAGS`：解析范围不得跨进额外区。
        let mut swallowed = head.to_vec();
        swallowed[15] = 0x08;
        assert_eq!(rar5_is_multivolume(&swallowed), None);

        // 10 个分组的最低位之外还有 1：超出 u64 时必须拒绝，不能静默截断。
        let mut overflow = Vec::new();
        overflow.extend_from_slice(&RAR5_SIGNATURE);
        overflow.extend_from_slice(&[0_u8; RAR5_HEAD_CRC_LEN]);
        overflow.extend_from_slice(&[0xFF_u8; 9]);
        overflow.push(0x7F);
        assert_eq!(rar5_is_multivolume(&overflow), None);

        // 未知 HEAD_FLAGS 位、非主头类型：卷标志无法确定，不得当作单卷。
        assert_eq!(rar5_is_multivolume(&rar5_main_head(0x80, 0x00)), None);
        let mut not_main = head;
        not_main[13] = 0x02;
        assert_eq!(rar5_is_multivolume(&not_main), None);
    }

    /// 真实文件层面：无法确定卷标志的 `.rar` 必须拒绝清理，单卷放行，分卷拒绝。
    #[test]
    fn undeterminable_rar_header_preserves_original() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("unknown.rar");
        std::fs::write(&archive, &RAR5_SINGLE_VOLUME_HEAD[..12]).unwrap();
        let error = ensure_rar_not_multivolume(&archive).unwrap_err();
        assert!(error.to_string().contains("无法确定"), "{error}");
        assert!(begin(&archive).is_err(), "无法确认卷标志时必须拒绝清理");
        assert!(archive.is_file(), "无法确定时绝不能删除原包");

        // 可完整解析的单卷主头：卷标志明确不是分卷，因此允许继续复核。
        std::fs::write(&archive, RAR5_SINGLE_VOLUME_HEAD).unwrap();
        ensure_rar_not_multivolume(&archive).unwrap();

        // 同样的头但声明自己是分卷：必须拒绝。
        let mut volume = RAR5_SINGLE_VOLUME_HEAD;
        volume[16] = 0x01;
        let multi = dir.path().join("multi.rar");
        std::fs::write(&multi, volume).unwrap();
        let error = ensure_rar_not_multivolume(&multi).unwrap_err();
        assert!(error.to_string().contains("分卷"), "{error}");
        assert!(begin(&multi).is_err(), "分卷首卷必须拒绝清理");
        assert!(multi.is_file());
        assert!(archive.is_file());
    }

    /// 真实旧式 RAR 分卷只读样本：完整组、单独续卷与缺少 `.r00` 的首卷都禁止删除。
    ///
    /// 原件只读取并记录指纹；压缩包内文件从不执行。
    #[test]
    #[ignore = "需 NEWZIP_V10_FIXTURES 中的真实 Rar2.multi.rar/.r00..r05 样本"]
    fn legacy_rar_volumes_are_never_deleted() {
        let Some(fixtures) = std::env::var_os("NEWZIP_V10_FIXTURES") else {
            eprintln!("跳过：NEWZIP_V10_FIXTURES 未设置");
            return;
        };
        let fixtures = PathBuf::from(fixtures);
        let names = [
            "Rar2.multi.rar",
            "Rar2.multi.r00",
            "Rar2.multi.r01",
            "Rar2.multi.r02",
            "Rar2.multi.r03",
            "Rar2.multi.r04",
            "Rar2.multi.r05",
        ];
        let mut before = Vec::with_capacity(names.len());
        for name in names {
            let path = fixtures.join(name);
            assert!(path.is_file(), "缺少真实样本 {}", path.display());
            before.push((path.clone(), file_digest(&path)));
        }

        let first = before[0].0.clone();
        assert!(
            begin(&first).is_err(),
            "完整旧式分卷组的首卷必须禁止逐个清理"
        );
        for (path, name) in before.iter().skip(1).zip(names.iter().skip(1)) {
            assert!(begin(&path.0).is_err(), "单独续卷 {name} 必须禁止清理");
        }

        // 只复制首卷到临时目录，模拟 `.r00` 缺失：RAR 分卷头仍必须阻止清理。
        let work = tempfile::tempdir().unwrap();
        let lone = work.path().join(names[0]);
        std::fs::copy(&first, &lone).unwrap();
        let error = match begin(&lone) {
            Ok(_) => panic!("缺少续卷的旧式首卷也必须保留"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("分卷"), "{error}");

        for (path, digest) in &before {
            assert_eq!(
                file_digest(path),
                *digest,
                "样本原件被改动：{}",
                path.display()
            );
            assert!(path.is_file(), "样本原件必须保留：{}", path.display());
        }
        assert!(
            lone.is_file(),
            "拒绝清理时临时首卷必须原样保留：{}",
            lone.display()
        );
        assert_eq!(
            file_digest(&lone),
            before[0].1,
            "临时首卷必须与源样本首卷长度和哈希完全一致"
        );
    }
}

#[cfg(all(test, not(windows)))]
mod non_windows_tests {
    use super::*;

    #[test]
    fn begin_fails_and_preserves_archive() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("payload");
        std::fs::create_dir(&input).unwrap();
        std::fs::write(input.join("a.txt"), b"hello").unwrap();
        let archive = dir.path().join("sample.zip");
        newzip::create(&archive, &input).unwrap();

        assert!(begin(&archive).is_err());
        assert!(archive.is_file());
    }
}
