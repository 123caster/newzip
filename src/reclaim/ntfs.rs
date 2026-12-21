//! Windows 本地 NTFS 渐进式解压的底层。
//!
//! 这一层只负责“用户已显式授权、上层已经决定要动哪些字节”之后的机械动作：
//! 独占打开已有源文件、原子创建同盘 stage 文件、按句柄把 stage 发布到最终路径、
//! 读取句柄身份、查询实际已分配字节、把 64 KiB 整块区间变成稀疏空洞、按句柄
//! 删除、目录锁与输出锁。
//!
//! 安全约束（全部在此强制）：
//! * 只接受本地固定磁盘上的 NTFS 卷；
//! * 只接受普通绝对路径：拒绝 UNC、设备 / 卷 GUID 前缀、`..`、备选数据流（ADS）；
//! * 路径上任何一级（含文件本身）都不得是重解析点（符号链接 / 联接 / 挂载点 / 占位）；
//! * 拒绝多硬链接、NTFS 压缩与 EFS 加密；不拒绝本来就是稀疏的文件；
//! * 删除只按句柄（`FileDispositionInfo`），绝不按路径；本模块只碰传入的那个句柄。
//!
//! 只声明最小 FFI，不依赖可选的 `windows-sys`，且只在 Windows 上编译。
//! 后缀判断、授权流程与释放策略由上层（UI / 算法）负责；本模块不判断后缀。
#![cfg(windows)]
use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context, Result, bail};

/// 稀疏释放的最小对齐单位：64 KiB。
const ALIGN: u64 = 64 * 1024;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;

const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;

const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_DEVICE: u32 = 0x0000_0040;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x0000_0800;
const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x0000_4000;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;

const DRIVE_FIXED: u32 = 3;

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PATH_NOT_FOUND: i32 = 3;

const FILE_STANDARD_INFO_CLASS: i32 = 1;
const FILE_RENAME_INFO_CLASS: i32 = 3;
const FILE_DISPOSITION_INFO_CLASS: i32 = 4;
const FILE_ATTRIBUTE_TAG_INFO_CLASS: i32 = 9;

const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
const FSCTL_SET_ZERO_DATA: u32 = 0x0009_80C8;

// ---------------------------------------------------------------------------
// 最小 FFI（kernel32）：只为下面这些接口存在
// ---------------------------------------------------------------------------

#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: FileTime,
    last_access_time: FileTime,
    last_write_time: FileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[repr(C)]
struct FileStandardInfo {
    allocation_size: i64,
    end_of_file: i64,
    number_of_links: u32,
    delete_pending: u8,
    directory: u8,
}

#[repr(C)]
struct FileAttributeTagInfo {
    file_attributes: u32,
    reparse_tag: u32,
}

#[repr(C)]
struct FileZeroDataInformation {
    file_offset: i64,
    beyond_final_zero: i64,
}

#[repr(C)]
struct FileDispositionInfo {
    delete_file: u8,
}

/// `FILE_RENAME_INFO` 的固定前缀；名字的 UTF-16 字节紧跟在 `file_name` 之后。
///
/// 字段名统一以 `_` 开头，是因为 Rust 侧只把整段前缀按字节拷进对齐缓冲区，
/// 从不读回这些字段；名字区偏移由 `offset_of!(FileRenameInfo, file_name)`
/// 决定，绝不硬编码，32 位与 64 位布局都按 `#[repr(C)]` 自然对齐。
#[repr(C)]
struct FileRenameInfo {
    /// `ReplaceIfExists`（与 `Flags` 共用 4 字节联合体）；发布时恒为 0。
    _replace_if_exists: u8,
    /// 联合体里 `Flags` 的高 3 字节；恒为 0 表示不加任何标志。
    _reserved_flags: [u8; 3],
    /// 不支持相对目标：恒为空指针。
    _root_directory: *mut c_void,
    /// 完整绝对路径的 UTF-16 字节数，不含结尾 NUL。
    _file_name_length: u32,
    /// 柔性名字区起点；实际长度由 `_file_name_length` 决定。
    file_name: [u16; 0],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetVolumePathNameW(file_name: *const u16, volume_path: *mut u16, buffer_length: u32) -> i32;
    fn GetDriveTypeW(root_path: *const u16) -> u32;
    fn GetVolumeInformationW(
        root_path: *const u16,
        volume_name: *mut u16,
        volume_name_size: u32,
        volume_serial: *mut u32,
        max_component_length: *mut u32,
        file_system_flags: *mut u32,
        file_system_name: *mut u16,
        file_system_name_size: u32,
    ) -> i32;
    fn GetFileAttributesW(file_name: *const u16) -> u32;
    fn GetFileInformationByHandle(handle: *mut c_void, info: *mut ByHandleFileInformation) -> i32;
    fn GetFileInformationByHandleEx(
        handle: *mut c_void,
        class: i32,
        info: *mut c_void,
        size: u32,
    ) -> i32;
    fn GetFileSizeEx(handle: *mut c_void, size: *mut i64) -> i32;
    fn GetFinalPathNameByHandleW(
        handle: *mut c_void,
        file_path: *mut u16,
        file_path_size: u32,
        flags: u32,
    ) -> u32;
    fn DeviceIoControl(
        handle: *mut c_void,
        code: u32,
        in_buffer: *const c_void,
        in_size: u32,
        out_buffer: *mut c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn SetFileInformationByHandle(
        handle: *mut c_void,
        class: i32,
        info: *const c_void,
        size: u32,
    ) -> i32;
}

// ---------------------------------------------------------------------------
// 对外接口（仅本模块的父模块可见）
// ---------------------------------------------------------------------------

/// 独占打开一个已存在的源文件。
///
/// 要求：绝对路径、本地固定盘 NTFS、路径上无重解析点 / 硬链接 / ADS / `..`、
/// 非压缩、非 EFS；索取 读+写+删除 权限且 `share_mode(0)`，打开后不再改动内容。
/// 后缀与授权由上层判断，这里不检查后缀。
pub(super) fn source(path: &Path) -> Result<File> {
    check_path_shape(path)?;
    check_local_ntfs(path)?;
    check_ancestors(path)?;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .open(path)
        .with_context(|| {
            format!(
                "独占打开源文件失败（需要读+写+删除权限，且没有其他句柄占用）：{}",
                path.display()
            )
        })?;

    let info = verify_file_handle(&file, path)?;
    if info.number_of_links != 1 {
        bail!(
            "源文件存在 {} 个硬链接，拒绝处理：{}",
            info.number_of_links,
            path.display()
        );
    }
    Ok(file)
}

/// 原子创建一个全新的 stage 文件，供分块恢复先写到同盘临时路径。
///
/// 安全约束与 `source` 完全一致：绝对路径、本地固定盘 NTFS、父目录链与文件
/// 本身都没有重解析点 / 设备、单链接、非压缩 / EFS，`share_mode(0)` 独占且索取
/// 读+写+删除权限。唯一差别是使用 `create_new(true)`（`CREATE_NEW`）：目标必须
/// 尚不存在，绝不截断、复用或覆盖任何既有文件。`check_ancestors` 只检查父目录
/// 链、不检查目标自身，因此“目标文件尚不存在”是正常输入。
pub(super) fn create_stage(path: &Path) -> Result<File> {
    check_path_shape(path)?;
    // 目标尚不存在，用最近的已存在父目录确定卷；仍然要求本地固定盘 NTFS。
    check_local_ntfs(&volume_anchor(path)?)?;
    check_ancestors(path)?;

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .open(path)
        .with_context(|| {
            format!(
                "原子创建 stage 文件失败（已存在则拒绝，绝不截断或复用）：{}",
                path.display()
            )
        })?;

    let info = verify_file_handle(&file, path)?;
    if info.number_of_links != 1 {
        bail!(
            "新建的 stage 文件存在 {} 个硬链接，拒绝使用：{}",
            info.number_of_links,
            path.display()
        );
    }
    if info.end_of_file != 0 || info.allocation_size != 0 {
        bail!(
            "新建的 stage 文件不是空文件（长度 {}，分配 {}），拒绝使用：{}",
            info.end_of_file,
            info.allocation_size,
            path.display()
        );
    }
    Ok(file)
}

/// 把写满并已校验的 stage 文件按句柄原子发布到同盘最终路径。
///
/// 约束：目标与源都必须位于本地固定盘 NTFS 的绝对路径上，父目录链没有重解析点 /
/// 设备；目标文件必须尚不存在（`ReplaceIfExists = 0`），绝不覆盖；源句柄必须是
/// 普通单链接、非链接 / 非压缩 / 非 EFS，且与目标同一卷。发布只用
/// `SetFileInformationByHandle(FileRenameInfo)` 按句柄改名，不改写、不复制、不按
/// 路径删除，也不回退到 `std::fs::rename`。调用期间原句柄一直被持有，失败时
/// stage 文件及其已写入的部分内容原样保留。
pub(super) fn publish_stage(file: &File, destination: &Path) -> Result<()> {
    check_path_shape(destination)?;
    // 目标必须尚不存在；用最近的已存在父目录确认卷与文件系统。
    let destination_volume = volume_anchor(destination)?;
    check_local_ntfs(&destination_volume)?;
    check_ancestors(destination)?;
    if optional_attributes(destination)?.is_some() {
        bail!("发布目标已存在，拒绝覆盖：{}", destination.display());
    }

    let source = final_path(file)?;
    check_ancestors(&source)?;
    // 源文件已被独占锁定，不能再用路径 API 打开它；用句柄里的卷序列号与已验证
    // 为本地固定盘 NTFS 的目标卷比对，确认同卷，跨卷改名本身也会被系统拒绝。
    let before = identity(file)?;
    let destination_mount = mount_point(&destination_volume)?;
    let destination_serial = volume_serial(&destination_mount, &destination_volume)?;
    if before.0 != destination_serial {
        bail!(
            "禁止跨卷发布：stage 卷序列号 {} 与目标卷 {} 不一致（{} -> {}）",
            before.0,
            destination_serial,
            source.display(),
            destination.display()
        );
    }

    let info = verify_file_handle(file, &source)?;
    if info.number_of_links != 1 {
        bail!(
            "stage 文件存在 {} 个硬链接，拒绝发布：{}",
            info.number_of_links,
            source.display()
        );
    }

    let name: Vec<u16> = destination.as_os_str().encode_wide().collect();
    let Some(name_length) = name
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .and_then(|bytes| u32::try_from(bytes).ok())
    else {
        bail!("发布目标路径为空或过长，无法用 32 位长度表示");
    };
    let header_bytes = std::mem::offset_of!(FileRenameInfo, file_name);
    let Some(name_bytes) = name
        .len()
        .checked_add(1)
        .and_then(|units| units.checked_mul(std::mem::size_of::<u16>()))
    else {
        bail!("发布目标路径长度溢出");
    };
    let Some(total_bytes) = header_bytes.checked_add(name_bytes) else {
        bail!("发布缓冲区长度溢出");
    };
    let words = total_bytes.div_ceil(std::mem::size_of::<usize>());
    let Some(size) = words
        .checked_mul(std::mem::size_of::<usize>())
        .and_then(|bytes| u32::try_from(bytes).ok())
    else {
        bail!("发布缓冲区长度超出 32 位");
    };
    let mut buffer = vec![0usize; words];

    // 固定前缀按字节拷入对齐缓冲区；名字另写到 offset_of 得到的位置，
    // 结尾留一个 NUL（不计入 FileNameLength）。
    //
    // `zeroed` 连结构体填充字节一起清零，因此 ReplaceIfExists / Flags（同一
    // 联合体）与 RootDirectory 都为 0，拷进缓冲区时也不会读到未初始化字节。
    let mut header: FileRenameInfo = unsafe { std::mem::zeroed() };
    header._file_name_length = name_length;
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&header as *const FileRenameInfo).cast::<u8>(),
            buffer.as_mut_ptr().cast::<u8>(),
            header_bytes,
        );
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            buffer
                .as_mut_ptr()
                .cast::<u8>()
                .add(header_bytes)
                .cast::<u16>(),
            name.len(),
        );
    }

    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_RENAME_INFO_CLASS,
            buffer.as_ptr().cast(),
            size,
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            format!(
                "按句柄原子发布失败（目标已存在、跨卷或句柄缺少 DELETE 权限）：{}",
                destination.display()
            ),
        ));
    }
    let after = identity(file)?;
    if after != before {
        bail!("发布后句柄身份发生变化：{before:?} -> {after:?}，拒绝继续使用该句柄");
    }
    Ok(())
}

/// 返回（文件系统卷序列号，FileIndex）。用于确认后续操作针对同一个文件。
pub(super) fn identity(file: &File) -> Result<(u32, u64)> {
    let mut info = ByHandleFileInformation {
        file_attributes: 0,
        creation_time: FileTime { low: 0, high: 0 },
        last_access_time: FileTime { low: 0, high: 0 },
        last_write_time: FileTime { low: 0, high: 0 },
        volume_serial_number: 0,
        file_size_high: 0,
        file_size_low: 0,
        number_of_links: 0,
        file_index_high: 0,
        file_index_low: 0,
    };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            "读取卷序列号与文件索引失败",
        ));
    }
    let index = (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low);
    Ok((info.volume_serial_number, index))
}

/// 句柄当前实际占用的磁盘字节数（`FileStandardInfo::AllocationSize`）。
pub(super) fn allocated(file: &File) -> Result<u64> {
    let info = standard_info(file)?;
    u64::try_from(info.allocation_size).context("分配大小为负，无法解释")
}

/// 在 `[start, end)` 内、按 64 KiB 向内对齐后把完整块变成稀疏空洞。
///
/// * `end` 不含；范围为空、反向或越界（`end >` 文件长度）一律报错；
/// * 起点向上、终点向下对齐到 64 KiB，因此释放量只会小于等于请求范围，绝不扩大；
/// * 对齐后不足一个完整块时什么都不做（返回 `Ok(())`，不改文件）；
/// * 先 `FSCTL_SET_SPARSE` 再 `FSCTL_SET_ZERO_DATA`，前后各同步一次，最后校验长度未变。
pub(super) fn release(file: &File, start: u64, end: u64) -> Result<()> {
    if end <= start {
        bail!("释放范围为空或起点大于终点：start={start} end={end}");
    }
    let len = file_len(file)?;
    if end > len {
        bail!("释放范围超出文件长度：end={end} len={len}");
    }
    let aligned_start = start.checked_add(ALIGN - 1).context("释放起点对齐时溢出")? & !(ALIGN - 1);
    let aligned_end = end & !(ALIGN - 1);
    if aligned_start >= aligned_end {
        // 不足一个完整 64 KiB 块：没有可以整块释放的内容。
        return Ok(());
    }

    file.sync_all().context("挖空前同步源文件失败")?;
    set_sparse(file)?;
    zero_data(file, aligned_start, aligned_end)?;
    file.sync_all().context("挖空后同步源文件失败")?;

    let after = file_len(file)?;
    if after != len {
        bail!("挖空后文件长度发生变化：{len} -> {after}");
    }
    Ok(())
}

/// 只按句柄标记删除（`FileDispositionInfo`），不按路径删除。
///
/// 句柄必须带有 DELETE 权限；文件在最后一个句柄关闭时被删除。
pub(super) fn dispose(file: &File) -> Result<()> {
    let info = FileDispositionInfo { delete_file: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO_CLASS,
            (&info as *const FileDispositionInfo).cast(),
            std::mem::size_of::<FileDispositionInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            "按句柄标记删除失败（需要 DELETE 权限）",
        ));
    }
    Ok(())
}

/// 锁定一个已存在的目录，返回的句柄在打开期间阻止该目录被改名或删除。
///
/// 打开时不共享 `FILE_SHARE_DELETE`；目录本身及其所有祖先都必须是普通目录。
pub(super) fn lock_dir(path: &Path) -> Result<File> {
    check_path_shape(path)?;
    check_local_ntfs(path)?;
    check_ancestors(path)?;

    let attrs = attributes(path)?;
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        bail!("不是目录，无法加锁：{}", path.display());
    }
    reject_unsafe_attributes(attrs, 0, path)?;

    let file = OpenOptions::new()
        .read(true)
        // 不含 FILE_SHARE_DELETE：改名 / 删除需要 DELETE 访问，会被共享冲突挡住。
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .with_context(|| format!("锁定目录失败：{}", path.display()))?;

    let (file_attrs, tag) = attribute_tag(&file)?;
    reject_unsafe_attributes(file_attrs, tag, path)?;
    let info = standard_info(&file)?;
    if info.directory == 0 {
        bail!("句柄不是目录：{}", path.display());
    }
    if info.delete_pending != 0 {
        bail!("目录已处于删除挂起状态：{}", path.display());
    }
    Ok(file)
}

/// 锁定一个已存在的普通输出文件：只读打开、只共享读，并验证单链、非链接、非压缩/EFS。
pub(super) fn lock_output(path: &Path) -> Result<File> {
    check_path_shape(path)?;
    check_local_ntfs(path)?;
    check_ancestors(path)?;

    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .access_mode(GENERIC_READ)
        .open(path)
        .with_context(|| format!("锁定输出文件失败（必须已存在且可读）：{}", path.display()))?;

    let info = verify_file_handle(&file, path)?;
    if info.number_of_links != 1 {
        bail!(
            "输出文件存在 {} 个硬链接，拒绝锁定：{}",
            info.number_of_links,
            path.display()
        );
    }
    Ok(file)
}

// ---------------------------------------------------------------------------
// 路径与卷校验
// ---------------------------------------------------------------------------

/// 把 `GetLastError` 的取值（调用方必须紧接失败调用读取）包装成带上下文的错误。
fn win_error(error: io::Error, context: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(error).context(context.into())
}

fn wide(path: &Path) -> Result<Vec<u16>> {
    let mut buffer: Vec<u16> = path.as_os_str().encode_wide().collect();
    if buffer.is_empty() {
        bail!("路径为空");
    }
    if buffer.contains(&0) {
        bail!("路径包含内嵌的空字符：{}", path.display());
    }
    buffer.push(0);
    Ok(buffer)
}

/// 只允许“盘符 + 根 + 普通组件”：拒绝相对路径、UNC、设备 / 卷 GUID 前缀、
/// `..`，以及任何组件里带 `:` 的备选数据流写法。
fn check_path_shape(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("路径为空");
    }
    if !path.is_absolute() {
        bail!("必须是绝对路径：{}", path.display());
    }
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        bail!("路径缺少盘符前缀：{}", path.display());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) {
        bail!(
            "只接受本地盘符路径，拒绝 UNC / 设备 / 卷 GUID 路径：{}",
            path.display()
        );
    }
    if !matches!(components.next(), Some(Component::RootDir)) {
        bail!("路径缺少根目录：{}", path.display());
    }
    for component in components {
        match component {
            Component::Normal(name) => {
                if name.encode_wide().any(|unit| unit == u16::from(b':')) {
                    bail!("拒绝备选数据流（ADS）路径：{}", path.display());
                }
            }
            Component::CurDir => {}
            Component::ParentDir => bail!("路径禁止包含 `..`：{}", path.display()),
            Component::RootDir | Component::Prefix(_) => {
                bail!("路径格式异常：{}", path.display());
            }
        }
    }
    Ok(())
}

/// 卷必须是本地固定磁盘上的 NTFS。
fn check_local_ntfs(path: &Path) -> Result<()> {
    let mut mount = mount_point(path)?;
    mount.push(0);

    let drive_type = unsafe { GetDriveTypeW(mount.as_ptr()) };
    if drive_type != DRIVE_FIXED {
        bail!(
            "只支持本地固定磁盘卷，当前卷类型为 {drive_type}：{}",
            path.display()
        );
    }

    let mut file_system = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(
            mount.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            file_system.as_mut_ptr(),
            u32::try_from(file_system.len()).unwrap_or(u32::MAX),
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            format!("读取卷信息失败：{}", path.display()),
        ));
    }
    let end = file_system
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(file_system.len());
    let name = String::from_utf16_lossy(&file_system[..end]);
    if !name.eq_ignore_ascii_case("NTFS") {
        bail!("只支持 NTFS 文件系统，当前为 {name}：{}", path.display());
    }
    Ok(())
}

/// 路径所在卷的挂载点（宽字符，不含结尾 NUL）。
fn mount_point(path: &Path) -> Result<Vec<u16>> {
    let wide_path = wide(path)?;
    let mut mount = [0u16; 1024];
    let ok = unsafe {
        GetVolumePathNameW(
            wide_path.as_ptr(),
            mount.as_mut_ptr(),
            u32::try_from(mount.len()).unwrap_or(u32::MAX),
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            format!("无法确定卷挂载点：{}", path.display()),
        ));
    }
    let end = mount
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(mount.len());
    Ok(mount[..end].to_vec())
}

/// 读取卷序列号；与 `identity` 里的 `VolumeSerialNumber` 是同一个值。
fn volume_serial(mount: &[u16], path: &Path) -> Result<u32> {
    let mut mount_wide = mount.to_vec();
    mount_wide.push(0);
    let mut serial: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            mount_wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            format!("读取卷序列号失败：{}", path.display()),
        ));
    }
    Ok(serial)
}

/// 每一级父目录都必须是普通目录，不得是重解析点或设备。
///
/// 只沿 `ancestors().skip(1)` 检查父目录链，从不检查 `path` 本身，因此目标文件
/// 尚不存在（例如要新建的 stage 或最终输出）也能正常通过。
fn check_ancestors(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        let attrs = attributes(ancestor)?;
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!(
                "父级是重解析点（符号链接 / 联接 / 挂载点），拒绝处理：{}",
                ancestor.display()
            );
        }
        if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            bail!("父级不是目录：{}", ancestor.display());
        }
        if attrs & FILE_ATTRIBUTE_DEVICE != 0 {
            bail!("父级是设备对象，拒绝处理：{}", ancestor.display());
        }
    }
    Ok(())
}

fn attributes(path: &Path) -> Result<u32> {
    let wide_path = wide(path)?;
    let attrs = unsafe { GetFileAttributesW(wide_path.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(win_error(
            io::Error::last_os_error(),
            format!("读取文件属性失败：{}", path.display()),
        ));
    }
    Ok(attrs)
}

/// 目标不存在时返回 `None`，其它读取失败仍然上报（不能把“读不到”当成“不存在”）。
fn optional_attributes(path: &Path) -> Result<Option<u32>> {
    let wide_path = wide(path)?;
    let attrs = unsafe { GetFileAttributesW(wide_path.as_ptr()) };
    if attrs != INVALID_FILE_ATTRIBUTES {
        return Ok(Some(attrs));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PATH_NOT_FOUND) => Ok(None),
        _ => Err(win_error(
            error,
            format!("读取目标路径属性失败：{}", path.display()),
        )),
    }
}

/// 确定卷时使用的锚点：目标本身可以尚不存在，那时退到最近的已存在父目录。
fn volume_anchor(path: &Path) -> Result<PathBuf> {
    let mut current = path;
    loop {
        if optional_attributes(current)?.is_some() {
            return Ok(current.to_path_buf());
        }
        let Some(parent) = current.parent() else {
            bail!("路径没有可用于确定卷的父目录：{}", path.display());
        };
        current = parent;
    }
}

/// 按句柄取最终路径，并归一成普通盘符绝对路径。
fn final_path(file: &File) -> Result<PathBuf> {
    let mut buffer = vec![0u16; 260];
    loop {
        let Some(capacity) = u32::try_from(buffer.len()).ok() else {
            bail!("最终路径缓冲区长度超出 32 位");
        };
        // 0 即 FILE_NAME_NORMALIZED | VOLUME_NAME_DOS。
        let written = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), capacity, 0)
        };
        if written == 0 {
            return Err(win_error(
                io::Error::last_os_error(),
                "按句柄读取最终路径失败",
            ));
        }
        let Some(written) = usize::try_from(written).ok() else {
            bail!("最终路径长度异常");
        };
        if written < buffer.len() {
            buffer.truncate(written);
            return normalize_final_path(&buffer);
        }
        let Some(grown) = written.checked_add(1) else {
            bail!("最终路径长度溢出");
        };
        buffer.resize(grown, 0);
    }
}

/// 去掉 `GetFinalPathNameByHandleW` 的 `\\?\` 前缀，只留下普通盘符路径。
fn normalize_final_path(buffer: &[u16]) -> Result<PathBuf> {
    // "\\?\"
    const VERBATIM: [u16; 4] = [0x5C, 0x5C, 0x3F, 0x5C];
    // "UNC\"
    const UNC: [u16; 4] = [0x55, 0x4E, 0x43, 0x5C];
    let Some(rest) = buffer.strip_prefix(VERBATIM.as_slice()) else {
        bail!("按句柄读到的最终路径缺少本地盘符前缀，拒绝发布");
    };
    if rest.len() >= UNC.len()
        && rest[..UNC.len()].iter().zip(UNC).all(|(unit, expected)| {
            u8::try_from(*unit).is_ok_and(|byte| u16::from(byte.to_ascii_uppercase()) == expected)
        })
    {
        bail!("禁止发布到网络（UNC）路径");
    }
    let path = PathBuf::from(OsString::from_wide(rest));
    check_path_shape(&path)?;
    Ok(path)
}

fn reject_unsafe_attributes(attrs: u32, reparse_tag: u32, path: &Path) -> Result<()> {
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 || reparse_tag != 0 {
        bail!(
            "存在重解析点（符号链接 / 联接 / 云占位），拒绝处理：{}",
            path.display()
        );
    }
    if attrs & FILE_ATTRIBUTE_DEVICE != 0 {
        bail!("是设备对象，拒绝处理：{}", path.display());
    }
    if attrs & FILE_ATTRIBUTE_COMPRESSED != 0 {
        bail!("启用了 NTFS 压缩，拒绝处理：{}", path.display());
    }
    if attrs & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        bail!("启用了 EFS 加密，拒绝处理：{}", path.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 句柄查询
// ---------------------------------------------------------------------------

fn verify_file_handle(file: &File, path: &Path) -> Result<FileStandardInfo> {
    let (attrs, tag) = attribute_tag(file)?;
    reject_unsafe_attributes(attrs, tag, path)?;
    let info = standard_info(file)?;
    if info.directory != 0 {
        bail!("期望普通文件，实际是目录：{}", path.display());
    }
    if info.delete_pending != 0 {
        bail!("文件已处于删除挂起状态：{}", path.display());
    }
    if info.end_of_file < 0 || info.allocation_size < 0 {
        bail!("文件长度或分配大小异常：{}", path.display());
    }
    Ok(info)
}

fn attribute_tag(file: &File) -> Result<(u32, u32)> {
    let mut info = FileAttributeTagInfo {
        file_attributes: 0,
        reparse_tag: 0,
    };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ATTRIBUTE_TAG_INFO_CLASS,
            (&mut info as *mut FileAttributeTagInfo).cast(),
            std::mem::size_of::<FileAttributeTagInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(win_error(io::Error::last_os_error(), "读取句柄属性失败"));
    }
    Ok((info.file_attributes, info.reparse_tag))
}

fn standard_info(file: &File) -> Result<FileStandardInfo> {
    let mut info = FileStandardInfo {
        allocation_size: 0,
        end_of_file: 0,
        number_of_links: 0,
        delete_pending: 0,
        directory: 0,
    };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_STANDARD_INFO_CLASS,
            (&mut info as *mut FileStandardInfo).cast(),
            std::mem::size_of::<FileStandardInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            "读取句柄标准信息失败",
        ));
    }
    Ok(info)
}

fn file_len(file: &File) -> Result<u64> {
    let mut size: i64 = 0;
    let ok = unsafe { GetFileSizeEx(file.as_raw_handle(), &mut size) };
    if ok == 0 {
        return Err(win_error(io::Error::last_os_error(), "读取文件长度失败"));
    }
    u64::try_from(size).context("文件长度为负")
}

// ---------------------------------------------------------------------------
// 稀疏释放
// ---------------------------------------------------------------------------

fn set_sparse(file: &File) -> Result<()> {
    // FILE_SET_SPARSE_BUFFER { BOOLEAN SetSparse; }
    let set_sparse: u8 = 1;
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            (&set_sparse as *const u8).cast(),
            std::mem::size_of::<u8>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            "切换到稀疏文件失败（FSCTL_SET_SPARSE）",
        ));
    }
    Ok(())
}

fn zero_data(file: &File, start: u64, end: u64) -> Result<()> {
    let range = FileZeroDataInformation {
        file_offset: i64::try_from(start).context("挖空起点超出可寻址范围")?,
        beyond_final_zero: i64::try_from(end).context("挖空终点超出可寻址范围")?,
    };
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_ZERO_DATA,
            (&range as *const FileZeroDataInformation).cast(),
            std::mem::size_of::<FileZeroDataInformation>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(win_error(
            io::Error::last_os_error(),
            "置零稀疏范围失败（FSCTL_SET_ZERO_DATA）",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 测试（只在临时目录里的自建样本上运行，绝不碰用户文件）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::{
        allocated, create_stage, dispose, file_len, identity, lock_dir, lock_output, publish_stage,
        release, source,
    };

    const BLOCK: u64 = 64 * 1024;

    /// 在 target/ 下建临时目录，避免受系统 TEMP 目录重定向影响。
    fn sample_dir() -> anyhow::Result<TempDir> {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("ntfs-reclaim-tests");
        fs::create_dir_all(&base)?;
        Ok(tempfile::Builder::new()
            .prefix("newzip-ntfs-")
            .tempdir_in(&base)?)
    }

    fn write_sample(dir: &Path, name: &str, len: u64) -> anyhow::Result<PathBuf> {
        let path = dir.join(name);
        let len = usize::try_from(len)?;
        let mut data = vec![0u8; len];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = u8::try_from(index % 251 + 1)?;
        }
        let mut file = File::create(&path)?;
        file.write_all(&data)?;
        file.sync_all()?;
        Ok(path)
    }

    #[test]
    fn source_opens_exclusively_and_keeps_content() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "exclusive.bin", 4 * BLOCK)?;
        let before = fs::read(&path)?;

        let file = source(&path)?;
        assert!(File::open(&path).is_err(), "独占打开后其他句柄不应还能打开");
        assert!(fs::read(&path).is_err(), "独占打开后不应还能按路径读取");
        drop(file);

        assert_eq!(fs::metadata(&path)?.len(), 4 * BLOCK);
        assert_eq!(fs::read(&path)?, before, "打开源文件不得改动内容");
        Ok(())
    }

    #[test]
    fn identity_is_stable_for_same_file() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "id.bin", BLOCK)?;
        let file = source(&path)?;
        let first = identity(&file)?;
        let second = identity(&file)?;
        assert_eq!(first, second);
        assert_ne!(first.1, 0, "文件索引不应为 0");
        Ok(())
    }

    #[test]
    fn rejects_unsafe_paths() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "shape.bin", BLOCK)?;

        assert!(source(Path::new("shape.bin")).is_err(), "相对路径应被拒绝");
        let dotted = dir.path().join("..").join("shape.bin");
        assert!(source(&dotted).is_err(), "含 `..` 的路径应被拒绝");
        let ads = dir.path().join("shape.bin:stream");
        assert!(source(&ads).is_err(), "ADS 路径应被拒绝");

        assert!(source(&path).is_ok());
        Ok(())
    }

    #[test]
    fn rejects_hardlinks() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "orig.bin", 2 * BLOCK)?;
        let link = dir.path().join("link.bin");
        fs::hard_link(&path, &link)?;

        assert!(source(&path).is_err(), "多硬链接的源文件应被拒绝");
        assert!(source(&link).is_err(), "硬链接入口应被拒绝");
        assert!(lock_output(&path).is_err(), "多硬链接的输出文件应被拒绝");
        Ok(())
    }

    #[test]
    fn release_rejects_out_of_bounds_ranges() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let len = 4 * BLOCK;
        let path = write_sample(dir.path(), "bounds.bin", len)?;
        let file = source(&path)?;

        assert!(release(&file, 0, len + 1).is_err(), "终点越界应被拒绝");
        assert!(
            release(&file, len, len + BLOCK).is_err(),
            "整段越界应被拒绝"
        );
        assert!(release(&file, 0, u64::MAX).is_err(), "超长范围应被拒绝");
        assert!(release(&file, BLOCK, BLOCK).is_err(), "空范围应被拒绝");
        assert!(
            release(&file, 2 * BLOCK, BLOCK).is_err(),
            "反向范围应被拒绝"
        );
        assert_eq!(file_len(&file)?, len);
        assert!(allocated(&file)? >= len, "写入后应至少占用 {len} 字节");
        Ok(())
    }

    #[test]
    fn release_handles_only_complete_blocks() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let len = 4 * BLOCK;
        let path = write_sample(dir.path(), "partial.bin", len)?;
        let file = source(&path)?;
        let before = allocated(&file)?;

        // 向内对齐后为空的请求：不改动任何内容。
        release(&file, 1, BLOCK)?;
        assert_eq!(allocated(&file)?, before, "不足一个整块时不应释放");
        assert_eq!(file_len(&file)?, len);

        // 向内对齐后恰好一个整块：实际释放。
        release(&file, BLOCK + 1, 3 * BLOCK)?;
        assert!(allocated(&file)? < before, "完整块应被释放");
        assert_eq!(file_len(&file)?, len);
        Ok(())
    }

    #[test]
    fn release_frees_allocated_bytes() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let len = 8 * BLOCK;
        let path = write_sample(dir.path(), "free.bin", len)?;
        let mut file = source(&path)?;

        let before = allocated(&file)?;
        assert!(before >= len, "写入后应至少占用 {len} 字节，实际 {before}");

        release(&file, BLOCK, 5 * BLOCK)?;
        let after = allocated(&file)?;
        assert!(
            after < before,
            "释放后已分配字节应下降：{before} -> {after}"
        );
        assert_eq!(file_len(&file)?, len, "释放不得改变文件长度");

        let mut hole = vec![0u8; usize::try_from(BLOCK)?];
        file.seek(SeekFrom::Start(BLOCK))?;
        file.read_exact(&mut hole)?;
        assert!(hole.iter().all(|&byte| byte == 0), "已释放范围应读到全零");

        let mut tail = vec![0u8; usize::try_from(BLOCK)?];
        file.seek(SeekFrom::Start(7 * BLOCK))?;
        file.read_exact(&mut tail)?;
        assert!(tail.iter().any(|&byte| byte != 0), "范围外的数据不得被改动");
        Ok(())
    }

    #[test]
    fn dispose_deletes_by_handle() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "gone.bin", BLOCK)?;
        let file = source(&path)?;
        dispose(&file)?;
        drop(file);
        assert!(!path.exists(), "关闭句柄后文件应被删除");
        Ok(())
    }

    #[test]
    fn lock_output_is_read_only_and_blocks_writers() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "out.bin", 2 * BLOCK)?;

        let handle = lock_output(&path)?;
        assert!(File::open(&path).is_ok(), "锁定输出应允许共享读");
        assert!(
            OpenOptions::new().write(true).open(&path).is_err(),
            "锁定输出不应允许写打开"
        );
        assert!(
            OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&path)
                .is_err(),
            "锁定输出不应允许独占打开"
        );
        assert!(source(&path).is_err(), "锁定输出期间不应能独占");
        drop(handle);
        assert!(source(&path).is_ok(), "释放锁后应能重新独占");
        Ok(())
    }

    #[test]
    fn lock_dir_blocks_rename_and_removal() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let locked = dir.path().join("locked");
        let renamed = dir.path().join("renamed");
        fs::create_dir(&locked)?;

        let handle = lock_dir(&locked)?;
        assert!(fs::rename(&locked, &renamed).is_err(), "锁定期间不得改名");
        assert!(fs::remove_dir(&locked).is_err(), "锁定期间不得删除");
        drop(handle);

        fs::rename(&locked, &renamed)?;
        assert!(renamed.is_dir());
        Ok(())
    }

    #[test]
    fn lock_dir_rejects_files() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = write_sample(dir.path(), "not-dir.bin", BLOCK)?;
        assert!(lock_dir(&path).is_err(), "普通文件不能作为目录锁");
        assert!(
            lock_dir(&dir.path().join("missing")).is_err(),
            "不存在的目录不能加锁"
        );
        Ok(())
    }

    #[test]
    fn create_stage_is_exclusive_and_never_reuses_existing_files() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let path = dir.path().join("stage.tmp");

        let mut file = create_stage(&path)?;
        assert_eq!(file_len(&file)?, 0, "新建 stage 必须是空文件");
        assert_eq!(allocated(&file)?, 0, "新建 stage 不应占用已分配字节");
        assert!(File::open(&path).is_err(), "stage 句柄必须独占");
        assert!(create_stage(&path).is_err(), "已存在的路径绝不能复用或截断");

        file.write_all(b"partial-stage")?;
        file.sync_all()?;
        assert_eq!(file_len(&file)?, 13);
        drop(file);

        assert_eq!(
            fs::read(&path)?,
            b"partial-stage",
            "失败前写入的部分内容必须原样保留"
        );
        assert!(
            create_stage(&path).is_err(),
            "已有内容的文件绝不能创建、截断或复用"
        );
        assert_eq!(
            fs::read(&path)?,
            b"partial-stage",
            "再次尝试不得改动既有内容"
        );
        Ok(())
    }

    #[test]
    fn create_stage_rejects_unsafe_paths() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        assert!(
            create_stage(Path::new("stage.tmp")).is_err(),
            "相对路径应被拒绝"
        );
        let dotted = dir.path().join("..").join("stage.tmp");
        assert!(create_stage(&dotted).is_err(), "含 `..` 的路径应被拒绝");
        let ads = dir.path().join("stage.tmp:stream");
        assert!(create_stage(&ads).is_err(), "ADS 路径应被拒绝");
        let missing = dir.path().join("missing").join("stage.tmp");
        assert!(
            create_stage(&missing).is_err(),
            "父目录不存在时应拒绝，不得静默创建目录"
        );
        Ok(())
    }

    #[test]
    fn publish_stage_keeps_identity_and_writes_chinese_path() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let stage = dir.path().join("stage.bin");
        let mut file = create_stage(&stage)?;
        let payload = vec![0x5A_u8; usize::try_from(BLOCK)?];
        file.write_all(&payload)?;
        file.sync_all()?;
        let before = identity(&file)?;

        let chinese = dir.path().join("中文子目录");
        fs::create_dir(&chinese)?;
        let destination = chinese.join("最终输出.bin");
        publish_stage(&file, &destination)?;

        assert_eq!(identity(&file)?, before, "发布后原句柄身份必须不变");
        assert_eq!(
            file_len(&file)?,
            u64::try_from(payload.len())?,
            "发布不得改变文件长度"
        );
        assert!(
            File::open(&destination).is_err(),
            "发布后仍必须独占目标文件"
        );
        assert!(
            fs::read(&destination).is_err(),
            "发布后仍必须拒绝按路径读取"
        );
        drop(file);

        assert_eq!(fs::read(&destination)?, payload, "落盘内容必须与写入一致");
        assert!(!stage.exists(), "发布后旧路径不得残留");
        Ok(())
    }

    #[test]
    fn publish_stage_refuses_existing_target_and_keeps_partial_file() -> anyhow::Result<()> {
        let dir = sample_dir()?;
        let stage = dir.path().join("stage.bin");
        let mut file = create_stage(&stage)?;
        file.write_all(b"partial-stage")?;
        file.sync_all()?;

        let existing = dir.path().join("已有输出.bin");
        fs::write(&existing, b"keep-me")?;
        assert!(
            publish_stage(&file, &existing).is_err(),
            "已有目标绝不能覆盖"
        );
        assert!(
            publish_stage(&file, &stage).is_err(),
            "目标与 stage 同路径时也必须拒绝"
        );
        let missing = dir.path().join("缺少目录").join("输出.bin");
        assert!(
            publish_stage(&file, &missing).is_err(),
            "父目录不存在时不得发布，也不得创建目录"
        );
        assert!(
            publish_stage(&file, Path::new("relative.bin")).is_err(),
            "相对目标路径应被拒绝"
        );

        // 失败期间句柄仍然独占；丢弃后 stage 与已有目标都必须原样保留。
        assert!(File::open(&stage).is_err(), "失败后句柄仍必须独占");
        drop(file);
        assert_eq!(fs::read(&existing)?, b"keep-me", "已有目标内容不得改变");
        assert_eq!(
            fs::read(&stage)?,
            b"partial-stage",
            "发布失败必须保留 stage 的部分文件"
        );
        Ok(())
    }
}
