//! 安全临时目录与缓存管理（设置中心规划第 6 节）。
//!
//! 原则：归属只能来自证据，不能来自猜测。
//! * 自建项全部位于专用子目录 [`root`] 内。用户设置的 `temp_dir` 只作为父
//!   基底（base）：本模块绝不在 base 下写清单、也绝不扫描或删除 base 中
//!   任何既有内容；校验失败（盘根、`..`、相对路径、系统临时根及其祖先）
//!   一律回退到默认基底；
//! * 每项一个所有权标记（`marks/<名称>.m`），记录 PID、创建时间、状态、
//!   内容摘要（大小 + FNV-1a 哈希）与用途；
//! * [`clean`] 只删除同时满足以下条件的项：有合法标记、创建进程已确认
//!   退出、未移交保留、不是链接/重解析点、且可证明未改动（文件摘要一致、
//!   目录已空）。任何无法验证的内容一律保留；绝不递归删除（无
//!   `remove_dir_all`），绝不凭文件名或时间推断孤儿归属——无标记项
//!   （含前缀相似名、用户文件）永不被本模块删除；
//! * 新建前做容量预检：缓存上限（`cache_mib`）超限时先自动回收**已确认
//!   归属且闲置**的数据（判定标准与 [`clean`] 完全一致），回收后仍超限则
//!   明确拒绝；随后再检查低空间阈值。[`inspect`] 只读报告；
//!   [`probe_writable`] / [`volume_free`] 供设置界面更换目录前验证。
//!
//! 兼容接口：`root` / `load_registry` / `create_temp_dir` / `forget` /
//! `handoff` / `inspect` / `clean` / `probe_writable` / `volume_free`。

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::options::Options;

/// 自建项文件名前缀（仅命名约定，不作为归属证据）。
pub const PREFIX: &str = "newzip-cache-";
/// 基底下的应用专用子目录；清单与自建项都只在这里面。
const SUBDIR: &str = "cache";
/// 所有权标记子目录（位于专用子目录内）。
const MARKS: &str = "marks";
const MARKER_EXT: &str = "m";
/// 超过此大小的文件不做摘要核验（视为无法验证 → 保留）。
const MAX_HASH_BYTES: u64 = 512 * 1024 * 1024;
const MAX_NAME: usize = 128;
/// 统计登记目录内容时的限深与限条目：只用于展示占用，超出即停止遍历
/// （宁可少算，不可长时间遍历或跟随链接）。
const SCAN_DEPTH: usize = 4;
const SCAN_ENTRIES: usize = 4096;

// ---------------------------------------------------------------------------
// 根目录解析
// ---------------------------------------------------------------------------

fn default_base() -> PathBuf {
    std::env::temp_dir().join("NewZip")
}

/// 默认专用子目录（未自定义 temp_dir 时使用）。
/// 生产代码统一经 [`root`] 解析；此函数仅供测试断言“回退到默认根”。
#[cfg(test)]
pub fn default_root() -> PathBuf {
    default_base().join(SUBDIR)
}

/// 校验用户基底：绝对、无 `..`、非盘根、不是系统临时根或其祖先。
fn validated_base(opt: &Options) -> PathBuf {
    let candidate = opt.temp_dir.trim();
    if candidate.is_empty() {
        return default_base();
    }
    let path = PathBuf::from(candidate);
    if !path.is_absolute() || path.parent().is_none() {
        return default_base();
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return default_base();
    }
    let Ok(real) = fs::canonicalize(&path) else {
        return default_base();
    };
    let meaningful = real
        .components()
        .filter(|c| !matches!(c, Component::Prefix(_)))
        .count();
    if meaningful <= 1 {
        return default_base();
    }
    let sys_temp = std::env::temp_dir();
    let sys_guard = fs::canonicalize(&sys_temp)
        .or_else(|_| fs::canonicalize(default_base().parent().unwrap_or(&sys_temp)))
        .unwrap_or(sys_temp);
    if real == sys_guard || sys_guard.starts_with(&real) {
        return default_base();
    }
    real
}

/// 本次使用的**专用缓存子目录**（应用自有）。清理、清单、扫描只发生在这里，
/// 用户指定的临时根（base）本身从不被写入清单或删除任何内容。
pub fn root(opt: &Options) -> PathBuf {
    validated_base(opt).join(SUBDIR)
}

fn ensure_root(opt: &Options) -> Result<PathBuf, String> {
    let root = root(opt);
    fs::create_dir_all(&root).map_err(|error| format!("无法创建应用缓存目录：{error}"))?;
    Ok(root)
}

/// 缓存占用上限（字节）；`cache_mib == 0` 表示不限制。
fn cache_limit(opt: &Options) -> Option<u64> {
    (opt.cache_mib > 0).then(|| u64::from(opt.cache_mib) * 1024 * 1024)
}

/// 登记目录内的文件字节数（限深、限条目、拒绝重解析点、绝不删除）。
/// 仅用于“在用字节”展示；超限时提前停止，结果只会偏小。
fn dir_bytes(path: &Path) -> u64 {
    let mut budget = SCAN_ENTRIES;
    dir_bytes_walk(path, SCAN_DEPTH, &mut budget)
}

fn dir_bytes_walk(path: &Path, depth: usize, budget: &mut usize) -> u64 {
    if depth == 0 || *budget == 0 || is_reparse(path) {
        return 0;
    }
    let Ok(children) = fs::read_dir(path) else {
        return 0;
    };
    let mut bytes = 0u64;
    for child in children.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let child_path = child.path();
        // 目录项自身元数据不可读或为重解析点：整个跳过（不统计、不深入）。
        if is_reparse(&child_path) {
            continue;
        }
        match fs::symlink_metadata(&child_path) {
            Ok(meta) if meta.is_file() => bytes += meta.len(),
            Ok(meta) if meta.is_dir() => bytes += dir_bytes_walk(&child_path, depth - 1, budget),
            _ => {}
        }
    }
    bytes
}

/// 单个登记项当前实际占用（文件按实际大小；登记目录按 [`dir_bytes`] 限深）。
fn live_bytes(root: &Path, entry: &Entry) -> u64 {
    let path = root.join(&entry.name);
    if is_reparse(&path) {
        return 0;
    }
    if entry.dir {
        return dir_bytes(&path);
    }
    fs::symlink_metadata(&path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map_or(0, |meta| meta.len())
}

/// 当前已归属本模块的占用（只统计有合法标记、仍存在的项）：常规文件按其
/// 实际大小计入，登记目录按 [`dir_bytes`] 限深统计内部文件大小（这就是
/// “在用字节”）。无标记项不计入归属，也不会被自动清理触碰。
fn owned_bytes(opt: &Options) -> u64 {
    let root = root(opt);
    let (entries, _) = load_registry(opt);
    let mut bytes = 0u64;
    for entry in entries {
        if entry.keep {
            continue;
        }
        bytes += live_bytes(&root, &entry);
    }
    bytes
}

/// 超上限前的自动回收：判定标准与 [`clean`] 完全一致（合法标记、进程已
/// 退出、未移交保留、非链接、摘要一致或目录为空），只是不做标记回收也不
/// 报告；任何无法验证的内容一律跳过。返回（释放字节，删除项数，跳过项数）。
fn reclaim_owned(opt: &Options) -> (u64, usize, usize) {
    let root = root(opt);
    let (entries, _) = load_registry(opt);
    let mut freed = 0u64;
    let mut removed = 0usize;
    let mut skipped = 0usize;
    for entry in entries {
        match verdict(&root, &entry) {
            Verdict::Deletable => {
                let path = root.join(&entry.name);
                let result = if entry.dir {
                    fs::remove_dir(&path).map(|()| 0u64)
                } else {
                    fs::remove_file(&path).map(|()| entry.size)
                };
                match result {
                    Ok(bytes) => {
                        freed += bytes;
                        removed += 1;
                        let _ = fs::remove_file(marker_path(&root, &entry.name));
                    }
                    Err(_) => skipped += 1,
                }
            }
            Verdict::GcMarker => {} // 标记回收交给显式 clean，自动流程不动标记。
            _ => skipped += 1,
        }
    }
    (freed, removed, skipped)
}

/// 容量预检：新建临时项之前先保证缓存不超过 [`cache_mib`]。超限时只自动
/// 清理“已确认归属且闲置”的数据；清理后仍超限或所在卷可用空间低于提醒线
/// 时拒绝新建并给出明确原因（无法估算时放行，由 [`inspect`] 提示）。
fn capacity_check(opt: &Options) -> Result<(), String> {
    if let Some(limit) = cache_limit(opt) {
        let used = owned_bytes(opt);
        if used > limit {
            let (freed, removed, skipped) = reclaim_owned(opt);
            let left = owned_bytes(opt);
            if left > limit {
                return Err(format!(
                    "缓存占用 {} 已超过上限 {}：已自动清理可确认归属且闲置的 {} 项（释放 {}），但仍超出 {}；另有 {} 项在用、移交保留或内容已改动，不能自动删除。请先手动清理缓存或调大上限，暂缓创建临时项。",
                    gib(left),
                    gib(limit),
                    removed,
                    gib(freed),
                    gib(left - limit),
                    skipped
                ));
            }
        }
    }
    if opt.low_space_mib == 0 {
        return Ok(());
    }
    let low = u64::from(opt.low_space_mib) * 1024 * 1024;
    match volume_free(&root(opt)) {
        Some(free) if free < low => Err(format!(
            "磁盘可用空间不足（提醒线 {}），暂缓创建临时项",
            gib(low)
        )),
        _ => Ok(()),
    }
}

/// 可写性验证（更换目录前）：绝对路径、无 `..`、可建目录并写入删除探针。
pub fn probe_writable(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("临时目录必须是绝对路径".to_owned());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("临时目录路径不能包含上级目录".to_owned());
    }
    fs::create_dir_all(path).map_err(|error| format!("无法创建目录：{error}"))?;
    let probe = path.join(format!("{PREFIX}probe-{}tmp", now_ms()));
    let write = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&probe)?;
        file.write_all(b"newzip")?;
        file.sync_all()
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&probe);
        return Err(format!("写入探针失败：{error}"));
    }
    if let Err(error) = fs::remove_file(&probe) {
        return Err(format!("清理探针失败：{error}"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 所有权标记
// ---------------------------------------------------------------------------

/// 一条缓存登记（视图）。`size`/`hash` 是登记时刻的内容摘要：文件须与摘要
/// 一致才可删除；目录项摘要恒为 0，规则是“仅当为空才可删除”。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub pid: u32,
    pub created_ms: u64,
    pub purpose: String,
    pub keep: bool,
    pub size: u64,
    pub hash: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

fn marker_path(root: &Path, name: &str) -> PathBuf {
    root.join(MARKS).join(format!("{name}.{MARKER_EXT}"))
}

/// 流式 FNV-1a 64 摘要（大小 + 内容哈希）。不可读、非常规文件或超过
/// [`MAX_HASH_BYTES`] 时返回 `None`（无法验证）。
fn digest(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_HASH_BYTES {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf).ok()?;
        if read == 0 {
            break;
        }
        for byte in &buf[..read] {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Some((meta.len(), hash))
}

fn write_marker(root: &Path, entry: &Entry) -> Result<(), String> {
    if !valid_name(&entry.name) {
        return Err("缓存项名称不合法".to_owned());
    }
    let marks = root.join(MARKS);
    fs::create_dir_all(&marks).map_err(|error| format!("无法创建标记目录：{error}"))?;
    let purpose: String = entry
        .purpose
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let body = format!(
        "v=1\nname={}\ndir={}\npid={}\ncreated={}\nstate={}\nsize={}\nhash={}\npurpose={}\n",
        entry.name,
        entry.dir,
        entry.pid,
        entry.created_ms,
        if entry.keep { "keep" } else { "live" },
        entry.size,
        entry.hash,
        purpose
    );
    let path = marker_path(root, &entry.name);
    let tmp = path.with_file_name(format!(
        "{}.{MARKER_EXT}.tmp-{}",
        entry.name,
        std::process::id()
    ));
    fs::write(&tmp, body).map_err(|error| format!("写标记失败：{error}"))?;
    fs::rename(&tmp, &path).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!("替换标记失败：{error}")
    })
}

fn parse_u64(value: &str) -> Option<u64> {
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

/// 严格解析标记文本；任何缺字段、坏值或名称不符都算无效（→ 保留该项）。
fn parse_marker(text: &str, expect_name: &str) -> Option<Entry> {
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            fields.entry(key).or_insert(value);
        }
    }
    if fields.get("v") != Some(&"1") {
        return None;
    }
    let name = fields.get("name")?;
    if *name != expect_name || !valid_name(name) {
        return None;
    }
    let dir = match *fields.get("dir")? {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    let keep = match *fields.get("state")? {
        "keep" => true,
        "live" => false,
        _ => return None,
    };
    let pid = u32::try_from(parse_u64(fields.get("pid")?)?).ok()?;
    let created_ms = parse_u64(fields.get("created")?)?;
    let size = parse_u64(fields.get("size")?)?;
    let hash = parse_u64(fields.get("hash")?)?;
    Some(Entry {
        name: name.to_string(),
        dir,
        pid,
        created_ms,
        purpose: fields.get("purpose").copied().unwrap_or("").to_string(),
        keep,
        size,
        hash,
    })
}

fn list_markers(root: &Path) -> (Vec<Entry>, Option<String>) {
    let marks = root.join(MARKS);
    let Ok(children) = fs::read_dir(&marks) else {
        return (Vec::new(), None);
    };
    let mut entries = Vec::new();
    let mut bad = 0usize;
    for child in children.flatten() {
        let file_name = child.file_name();
        let Some(text_name) = file_name.to_str() else {
            bad += 1;
            continue;
        };
        let Some(stem) = text_name.strip_suffix(&format!(".{MARKER_EXT}")) else {
            continue;
        };
        let path = child.path();
        let oversized = fs::metadata(&path).map(|m| m.len() > 4096).unwrap_or(true);
        let text = if oversized {
            None
        } else {
            fs::read_to_string(&path).ok()
        };
        match text.and_then(|t| parse_marker(&t, stem)) {
            Some(entry) => entries.push(entry),
            None => bad += 1,
        }
    }
    let note = (bad > 0)
        .then(|| format!("{bad} 个所有权标记缺失或损坏，相关项目一律保留，不删除"))
        .to_owned();
    (entries, note)
}

/// 读取全部所有权标记（只读）。
pub fn load_registry(opt: &Options) -> (Vec<Entry>, Option<String>) {
    list_markers(&root(opt))
}

// ---------------------------------------------------------------------------
// 进程与链接判定
// ---------------------------------------------------------------------------

/// 创建进程是否仍存活：`Some(true)` 在用、`Some(false)` 已退出、
/// `None` 无法确认（按在用处理，保留）。
#[cfg(windows)]
fn process_alive(pid: u32) -> Option<bool> {
    if pid == std::process::id() {
        return Some(true);
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // 不存在的 PID → 参数错误（可确认已退出）；权限不足 → 无法确认。
        let last = std::io::Error::last_os_error().raw_os_error();
        return if last == Some(ERROR_INVALID_PARAMETER) {
            Some(false)
        } else {
            None
        };
    }
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    unsafe { CloseHandle(handle) };
    match wait {
        WAIT_OBJECT_0 => Some(false),
        WAIT_TIMEOUT => Some(true),
        _ => None,
    }
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> Option<bool> {
    if pid == std::process::id() {
        return Some(true);
    }
    if !Path::new("/proc").exists() {
        return None;
    }
    Some(Path::new("/proc").join(pid.to_string()).exists())
}

/// 是否重解析点（符号链接、junction 等）。元数据不可读按可疑处理。
fn is_reparse(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        fs::symlink_metadata(path)
            .map(|m| {
                m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    || m.file_type().is_symlink()
            })
            .unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true)
    }
}

fn in_use_error(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

fn is_dir_empty(path: &Path) -> Option<bool> {
    let mut children = fs::read_dir(path).ok()?;
    Some(children.next().is_none())
}

// ---------------------------------------------------------------------------
// 登记接口
// ---------------------------------------------------------------------------

/// 在专用子目录内登记一个已存在的自建项，并当场固化内容摘要。
/// 重解析点、类型不符、超大或不可读的文件一律拒绝登记（宁可漏登，不可误删）。
pub fn register(opt: &Options, name: &str, dir: bool, purpose: &str) -> Result<(), String> {
    let root = ensure_root(opt)?;
    if !valid_name(name) {
        return Err("登记名非法".to_owned());
    }
    let path = root.join(name);
    let meta = fs::symlink_metadata(&path).map_err(|_| "登记对象不存在".to_owned())?;
    if is_reparse(&path) {
        return Err("拒绝登记重解析点".to_owned());
    }
    if meta.is_dir() != dir {
        return Err("登记类型与实际不符".to_owned());
    }
    let (size, hash) = if dir {
        (0, 0) // 目录规则：仅当为空才可删除。
    } else {
        digest(&path).ok_or_else(|| "文件过大或不可读，无法固化摘要".to_owned())?
    };
    write_marker(
        &root,
        &Entry {
            name: name.to_owned(),
            dir,
            pid: std::process::id(),
            created_ms: now_ms(),
            purpose: purpose.to_owned(),
            keep: false,
            size,
            hash,
        },
    )
}

/// 创建并登记私有临时目录。返回的 `TempDir` 由调用方持有，正常路径靠它
/// 自动删除；进程崩溃后残留的**空**目录才会被 [`clean`] 回收。
pub fn create_temp_dir(opt: &Options, purpose: &str) -> Result<tempfile::TempDir, String> {
    let root = ensure_root(opt)?;
    capacity_check(opt)?;
    let temp = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempdir_in(&root)
        .map_err(|error| format!("无法创建临时目录：{error}"))?;
    let name = temp
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "临时目录名不可记录".to_owned())?
        .to_owned();
    if let Err(error) = register(opt, &name, true, purpose) {
        drop(temp); // 未登记成功：立刻收回，不留无主项。
        return Err(error);
    }
    Ok(temp)
}

/// 创建并登记私有临时文件（空文件 + 摘要），返回路径。仅测试直接使用：
/// 生产代码创建临时项一律经 [`create_temp_dir`]，此接口保留为兼容形态。
#[cfg(test)]
pub fn create_temp_file(opt: &Options, purpose: &str) -> Result<PathBuf, String> {
    let root = ensure_root(opt)?;
    capacity_check(opt)?;
    let file = tempfile::Builder::new()
        .prefix(PREFIX)
        .tempfile_in(&root)
        .map_err(|error| format!("无法创建临时文件：{error}"))?;
    let name = file
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "临时文件名不可记录".to_owned())?
        .to_owned();
    let (handle, path) = file
        .keep()
        .map_err(|error| format!("无法保留临时文件：{}", error.error))?;
    drop(handle);
    if let Err(error) = register(opt, &name, false, purpose) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// 任务正常结束：删除自有的文件（或已空目录）并销账。目录非空或对象在用
/// 时保留标记并返回错误，绝不递归删除。仅测试直接调用：生产代码由
/// `TempDir` 析构与 [`forget`] 完成销账。
#[cfg(test)]
pub fn release(opt: &Options, name: &str) -> Result<(), String> {
    let root = root(opt);
    let marker = marker_path(&root, name);
    let stem_ok = valid_name(name);
    let entry = stem_ok
        .then(|| {
            fs::read_to_string(&marker)
                .ok()
                .and_then(|t| parse_marker(&t, name))
        })
        .flatten();
    if entry.is_none() && !Path::new(&marker).exists() {
        return Err("清单项不存在".to_owned());
    }
    let path = root.join(name);
    if path.exists() {
        if is_reparse(&path) {
            return Err("重解析点已保留".to_owned());
        }
        let meta = fs::symlink_metadata(&path).map_err(|error| format!("无法访问：{error}"))?;
        let result = if meta.is_dir() {
            if is_dir_empty(&path) == Some(true) {
                fs::remove_dir(&path)
            } else {
                return Err("目录非空，保留登记；请由持有方释放".to_owned());
            }
        } else {
            fs::remove_file(&path)
        };
        match result {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if in_use_error(&error) => return Err("在用或被占用，已保留".to_owned()),
            Err(error) => return Err(format!("删除失败：{error}")),
        }
    }
    match fs::remove_file(&marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("销账失败：{error}")),
    }
}

/// 销账但保留文件（移交用户）。此后该项无标记 → [`clean`] 永远不再触碰。
pub fn forget(opt: &Options, name: &str) -> Result<(), String> {
    let marker = marker_path(&root(opt), name);
    match fs::remove_file(&marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("销账失败：{error}")),
    }
}

/// 移交保留：标记改为 keep，[`clean`] 与启动清理都不再删除；直到显式
/// 释放（测试用的 `release`）或 [`forget`]。用于外部编辑取回、拖出待完成等场景。
pub fn handoff(opt: &Options, name: &str) -> Result<(), String> {
    let root = root(opt);
    let marker = marker_path(&root, name);
    let mut entry = fs::read_to_string(&marker)
        .ok()
        .and_then(|t| parse_marker(&t, name))
        .ok_or_else(|| "清单项不存在".to_owned())?;
    entry.keep = true;
    write_marker(&root, &entry)
}

// ---------------------------------------------------------------------------
// 可删除性判定与报告
// ---------------------------------------------------------------------------

/// 逐项判定当前是否满足删除条件。
enum Verdict {
    Deletable,
    KeptHandoff,
    KeptBusy,
    KeptChanged,
    KeptLink,
    GcMarker,
}

fn verdict(root: &Path, entry: &Entry) -> Verdict {
    let path = root.join(&entry.name);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        // 对象已消失（NotFound）：无论是否移交保留，都只回收标记；这是唯一
        // 允许处理 keep 项的路径——先判 NotFound，再判 keep，否则目录已消失的
        // 移交项会永远滞留成幽灵标记。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Verdict::GcMarker,
        // 其它错误（权限、IO）：无法确认对象是否还在，一律保留。
        Err(_) => return Verdict::KeptChanged,
    };
    if entry.keep {
        return Verdict::KeptHandoff;
    }
    if is_reparse(&path) {
        return Verdict::KeptLink;
    }
    if matches!(process_alive(entry.pid), Some(true) | None) {
        return Verdict::KeptBusy;
    }
    if meta.is_dir() != entry.dir {
        return Verdict::KeptChanged; // 类型变了：归属存疑。
    }
    if entry.dir {
        match is_dir_empty(&path) {
            Some(true) => Verdict::Deletable,
            _ => Verdict::KeptChanged, // 非空或不可读：保留，绝不递归删。
        }
    } else {
        match digest(&path) {
            Some((size, hash)) if size == entry.size && hash == entry.hash => Verdict::Deletable,
            _ => Verdict::KeptChanged,
        }
    }
}

/// 所在卷可用空间（字节）。Windows 用 `GetDiskFreeSpaceExW`；失败返回 `None`。
pub fn volume_free(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                dir: *const u16,
                available: *mut u64,
                total: *mut u64,
                total_free: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let (mut avail, mut total, mut total_free) = (0u64, 0u64, 0u64);
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut total_free) };
        if ok != 0 { Some(avail) } else { None }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn gib(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= 1024 * MIB {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * MIB as f64))
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// 无标记的根内其它条目 = 受保护项（数量 + 浅层字节数），永不删除。
fn unmarked(opt: &Options, marker_names: &HashMap<String, ()>) -> (usize, u64) {
    let root = root(opt);
    let Ok(children) = fs::read_dir(&root) else {
        return (0, 0);
    };
    let mut items = 0usize;
    let mut bytes = 0u64;
    for child in children.flatten() {
        let Some(name) = child.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name == MARKS || marker_names.contains_key(&name) {
            continue;
        }
        items += 1;
        if let Ok(meta) = fs::symlink_metadata(child.path())
            && meta.is_file()
        {
            bytes += meta.len();
        }
    }
    (items, bytes)
}

/// 性能/安全页展示的缓存概览（纯文本、只读、不删除任何内容）。
pub fn inspect(opt: &Options) -> String {
    let root = root(opt);
    let mut out = format!("应用缓存目录：{}\n", root.display());
    if opt.temp_dir.trim().is_empty() {
        out.push_str("（未自定义临时目录，使用系统临时目录下的 NewZip 专用子目录）\n");
    }
    match volume_free(&root) {
        Some(free) => {
            out.push_str(&format!("所在卷可用空间：{}\n", gib(free)));
            let low = u64::from(opt.low_space_mib.max(1)) * 1024 * 1024;
            if free < low {
                out.push_str(&format!("⚠ 可用空间低于低空间提醒线（{}）\n", gib(low)));
            }
        }
        None => out.push_str("所在卷可用空间：无法估算\n"),
    }
    let (entries, note) = load_registry(opt);
    let mut freeable_bytes = 0u64;
    let mut freeable_items = 0usize;
    let mut inuse_bytes = 0u64;
    let mut busy = 0usize;
    let mut handoff_items = 0usize;
    let mut changed = 0usize;
    let mut names: HashMap<String, ()> = HashMap::new();
    for entry in &entries {
        names.insert(entry.name.clone(), ());
        match verdict(&root, entry) {
            Verdict::Deletable => {
                freeable_items += 1;
                // 可清理量按实际占用（含登记目录内的文件，限深统计）。
                freeable_bytes += live_bytes(&root, entry);
            }
            Verdict::KeptHandoff => {
                handoff_items += 1;
                inuse_bytes += live_bytes(&root, entry);
            }
            Verdict::KeptBusy => {
                busy += 1;
                inuse_bytes += live_bytes(&root, entry);
            }
            // 无法验证（含已改动、链接、权限不足）仍占用磁盘：计入在用字节。
            _ => {
                changed += 1;
                inuse_bytes += live_bytes(&root, entry);
            }
        }
    }
    let (protected_items, protected_bytes) = unmarked(opt, &names);
    out.push_str(&format!(
        "当前占用：在用总量 {}，可清理 {}（{} 项），移交保留 {} 项，进程在用 {} 项，待确认 {} 项，受保护（无标记，不触碰）{}（{} 项）\n",
        gib(inuse_bytes),
        gib(freeable_bytes),
        freeable_items,
        handoff_items,
        busy,
        changed,
        gib(protected_bytes),
        protected_items
    ));
    if opt.cache_mib > 0
        && freeable_bytes + protected_bytes > u64::from(opt.cache_mib) * 1024 * 1024
    {
        out.push_str(&format!(
            "⚠ 可清理缓存超过上限 {}：新建临时项前会自动回收已确认归属且闲置的数据，仍不足则拒绝新建\n",
            gib(u64::from(opt.cache_mib) * 1024 * 1024)
        ));
    }
    if let Some(note) = note {
        out.push_str(&format!("标记提示：{note}\n"));
    }
    out.push_str("清理只删除有所有权标记、进程已退出、未保留、无链接且确认未改动的文件或空目录；其余（含无标记项、原包、分卷、恢复清单、用户文件）始终保留。");
    out
}

/// 手动/启动清理：仅按标记逐项删除。释放量、跳过数与原因一并报告。
/// 调用前界面应先展示 [`inspect`] 并经用户确认（启动清理仅处理崩溃残留）。
pub fn clean(opt: &Options) -> String {
    let root = root(opt);
    let (entries, note) = load_registry(opt);
    let mut freed_bytes = 0u64;
    let mut removed = 0usize;
    let mut busy = 0usize;
    let mut kept = 0usize;
    let mut protected = 0usize;
    let mut links = 0usize;
    let mut gc = 0usize;
    let mut reasons: Vec<String> = Vec::new();
    for entry in entries {
        let path = root.join(&entry.name);
        match verdict(&root, &entry) {
            Verdict::GcMarker => {
                let _ = fs::remove_file(marker_path(&root, &entry.name));
                gc += 1;
            }
            Verdict::KeptHandoff => kept += 1,
            Verdict::KeptBusy => busy += 1,
            Verdict::KeptLink => {
                links += 1;
                reasons.push(format!("{}：链接/重解析点，保留", entry.name));
            }
            Verdict::KeptChanged => {
                protected += 1;
                reasons.push(format!("{}：非空或内容已改动，无法验证，保留", entry.name));
            }
            Verdict::Deletable => {
                let result = if entry.dir {
                    fs::remove_dir(&path).map(|()| 0u64)
                } else {
                    fs::remove_file(&path).map(|()| entry.size)
                };
                match result {
                    Ok(bytes) => {
                        freed_bytes += bytes;
                        removed += 1;
                        let _ = fs::remove_file(marker_path(&root, &entry.name));
                    }
                    Err(error) if in_use_error(&error) => {
                        busy += 1;
                        reasons.push(format!("{}：在用，已跳过", entry.name));
                    }
                    Err(error) => {
                        protected += 1;
                        reasons.push(format!("{}：删除失败（{error}），保留", entry.name));
                    }
                }
            }
        }
    }
    let mut out = String::from("缓存清理完成。\n");
    out.push_str(&format!(
        "已释放 {}（{} 项）；回收失效标记 {gc} 个；在用跳过 {busy} 项；移交保留 {kept} 项；无法验证保留 {protected} 项；链接跳过 {links} 个。\n",
        gib(freed_bytes),
        removed
    ));
    if let Some(note) = note {
        out.push_str(&format!("标记提示：{note}\n"));
    }
    for reason in reasons.iter().take(6) {
        out.push_str(&format!("· {reason}\n"));
    }
    if reasons.len() > 6 {
        out.push_str(&format!("…另有 {} 条原因未列出\n", reasons.len() - 6));
    }
    out.push_str("未删除根目录；无标记项一律保留。");
    out
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
// 测试逐字段校验默认值与回退行为：先取 `Options::default()` 再改单个字段，
// 这样每个用例只表达“这一项变了”，比逐个写结构体字面量更贴近阅读意图，
// 也便于将来默认值调整时测试不被整体重写。生产代码不受此抑制影响。
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    /// 每个测试用**专用根**：`base` 只作用户基底，真实工作目录是其下的
    /// `cache` 子目录，因此必须先创建它（否则写文件会 NotFound）。
    fn options(base: &Path) -> Options {
        let mut opt = Options::default();
        opt.temp_dir = base.to_string_lossy().to_string();
        opt.low_space_mib = 0; // 测试不做低空间拒绝，避免受宿主磁盘影响。
        let root = root(&opt);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(root.file_name().and_then(|n| n.to_str()), Some(SUBDIR));
        opt
    }

    /// 已退出进程的可信 PID：起一个立即退出的子进程并等待。
    fn dead_pid() -> Option<u32> {
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                ["/C", "exit"]
            } else {
                ["-c", "exit"]
            })
            .spawn()
            .ok()?;
        let pid = child.id();
        child.wait().ok()?;
        std::thread::sleep(std::time::Duration::from_millis(150));
        Some(pid)
    }

    fn marker_for(root: &Path, name: &str, pid: u32, dir: bool, size: u64, hash: u64) {
        write_marker(
            root,
            &Entry {
                name: name.to_owned(),
                dir,
                pid,
                created_ms: now_ms(),
                purpose: "测试".into(),
                keep: false,
                size,
                hash,
            },
        )
        .unwrap();
    }

    #[test]
    fn unsafe_temp_dirs_fall_back_and_root_is_dedicated_subdir() {
        let mut opt = Options::default();
        opt.temp_dir = if cfg!(windows) { "C:\\" } else { "/" }.to_owned();
        assert_eq!(root(&opt), default_root());
        opt.temp_dir = std::env::temp_dir()
            .join("..")
            .to_string_lossy()
            .to_string();
        assert_eq!(root(&opt), default_root());
        opt.temp_dir = std::env::temp_dir().to_string_lossy().to_string();
        assert_eq!(root(&opt), default_root());
        opt.temp_dir = "somewhere".to_owned();
        assert_eq!(root(&opt), default_root());
        // 自定义基底：清单目录 = base/cache，绝不等于 base 本身。
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let opt = options(&base);
        assert_eq!(root(&opt), base.join(SUBDIR));
        assert_ne!(root(&opt), base);
    }

    #[test]
    fn clean_never_touches_unmarked_or_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let root = root(&opt);
        fs::create_dir_all(&root).unwrap();
        // 典型风险：前缀与时间都“像自建”的孤儿名——新实现绝不据此删除。
        let fake_orphan = root.join("newzip-cache-abc123");
        fs::write(&fake_orphan, b"mine-not-yours").unwrap();
        let user = root.join("我的文档.txt");
        fs::write(&user, b"keep me").unwrap();
        let task = root.join("newzip-task-keep");
        fs::create_dir(&task).unwrap();
        let report = clean(&opt);
        assert!(fake_orphan.exists(), "无标记前缀名必须保留：{report}");
        assert!(user.exists(), "用户文件必须保留");
        assert!(task.exists(), "任务目录必须保留");
        assert!(root.is_dir(), "专用子目录本身不删");
        let _ = fs::remove_file(&fake_orphan);
        let _ = fs::remove_file(&user);
        let _ = fs::remove_dir(&task);
    }

    #[test]
    fn dead_process_marker_drives_delete_only_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let root = root(&opt);
        let Some(pid) = dead_pid() else { return };
        assert_eq!(process_alive(pid), Some(false));
        // 文件：摘要一致 → 删除；被改过 → 保留。
        let same = root.join("item-same.tmp");
        fs::write(&same, b"payload").unwrap();
        let (size, hash) = digest(&same).unwrap();
        marker_for(&root, "item-same.tmp", pid, false, size, hash);
        let changed = root.join("item-changed.tmp");
        fs::write(&changed, b"payload").unwrap();
        let (_, stale_hash) = digest(&changed).unwrap();
        fs::write(&changed, b"payload!!").unwrap();
        marker_for(&root, "item-changed.tmp", pid, false, 7, stale_hash);
        // 目录：空 → 删除；非空 → 保留（不递归）。
        let empty_dir = root.join("item-empty");
        fs::create_dir(&empty_dir).unwrap();
        marker_for(&root, "item-empty", pid, true, 0, 0);
        let full_dir = root.join("item-full");
        fs::create_dir(&full_dir).unwrap();
        fs::write(full_dir.join("inner.bin"), b"x").unwrap();
        marker_for(&root, "item-full", pid, true, 0, 0);
        let report = clean(&opt);
        assert!(!same.exists(), "摘要一致应删除：{report}");
        assert!(changed.exists(), "内容已改动必须保留：{report}");
        assert!(!empty_dir.exists(), "空目录应删除：{report}");
        assert!(full_dir.exists(), "非空目录绝不递归删除：{report}");
        assert!(inner_marker_gone(&root, "item-same.tmp"));
        assert!(marker_path(&root, "item-changed.tmp").exists());
    }

    fn inner_marker_gone(root: &Path, name: &str) -> bool {
        !marker_path(root, name).exists()
    }

    #[test]
    fn live_or_unknown_pid_and_handoff_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let root = root(&opt);
        let file = root.join("item-busy.tmp");
        fs::write(&file, b"z").unwrap();
        let (size, hash) = digest(&file).unwrap();
        marker_for(
            &root,
            "item-busy.tmp",
            std::process::id(),
            false,
            size,
            hash,
        );
        let report = clean(&opt);
        assert!(file.exists(), "本进程在用项不得删除：{report}");
        assert!(report.contains("在用跳过 1 项"));
        handoff(&opt, "item-busy.tmp").unwrap();
        let report2 = clean(&opt);
        assert!(file.exists(), "移交保留项不得删除：{report2}");
        assert!(report2.contains("移交保留 1 项"));
        // forget：销账留档，此后永不被触碰。
        assert!(handoff(&opt, "不存在的项").is_err());
        forget(&opt, "item-busy.tmp").unwrap();
        let report3 = clean(&opt);
        assert!(file.exists(), "forget 后无标记，保留：{report3}");
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn registry_roundtrip_and_stale_marker_gc() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let file = create_temp_file(&opt, "编辑").unwrap();
        let temp_dir = create_temp_dir(&opt, "拖出").unwrap();
        let name = file.file_name().unwrap().to_str().unwrap().to_owned();
        let dirname = temp_dir
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let (entries, note) = load_registry(&opt);
        assert!(note.is_none());
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.name == name && !e.dir && !e.keep));
        assert!(
            entries
                .iter()
                .any(|e| e.name == dirname && e.dir && e.purpose == "拖出")
        );
        // 正常结束：release 删除并销账。
        release(&opt, &name).unwrap();
        assert!(!file.exists());
        // TempDir 自行 drop 后目录消失，只剩失效标记 → clean 回收标记。
        drop(temp_dir);
        let report = clean(&opt);
        assert!(report.contains("回收失效标记 1 个"), "{report}");
        let (entries, _) = load_registry(&opt);
        assert!(entries.is_empty());
        assert!(release(&opt, "ghost").is_err());
        assert!(forget(&opt, "ghost").is_ok());
    }

    #[test]
    fn corrupt_marker_is_kept_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let root = root(&opt);
        let item = root.join("broken-item.bin");
        fs::write(&item, b"data").unwrap();
        fs::create_dir_all(root.join(MARKS)).unwrap();
        fs::write(marker_path(&root, "broken-item.bin"), "garbage!!").unwrap();
        let report = clean(&opt);
        assert!(item.exists(), "损坏标记对应项必须保留：{report}");
        let (entries, note) = load_registry(&opt);
        assert!(entries.is_empty());
        assert!(note.expect("提示").contains("保留"));
        // 名称与标记文件名不符也算无效。
        fs::write(marker_path(&root, "x.m"), "v=1\nname=other\n").unwrap();
        let (entries2, _) = load_registry(&opt);
        assert!(entries2.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn reparse_items_survive() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let root = root(&opt);
        fs::create_dir_all(&root).unwrap();
        let target = root.join("target.txt");
        fs::write(&target, b"t").unwrap();
        let link = root.join("newzip-cache-link");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            return;
        }
        let (_, hash) = digest(&link).unwrap_or((0, 0));
        marker_for(&root, "newzip-cache-link", 4_000_000_000, false, 1, hash);
        let report = clean(&opt);
        assert!(link.exists(), "重解析点必须保留：{report}");
        assert!(target.exists(), "链接目标必须保留：{report}");
        assert!(
            register(&opt, "newzip-cache-link", false, "x").is_err(),
            "拒绝登记链接"
        );
        fs::remove_file(&link).unwrap();
        fs::remove_file(&target).unwrap();
    }

    #[test]
    fn inspect_reports_root_limit_and_protection() {
        let dir = tempfile::tempdir().unwrap();
        let mut opt = options(dir.path());
        opt.cache_mib = 0;
        let text = inspect(&opt);
        assert!(text.contains("应用缓存目录"));
        assert!(text.contains("受保护"));
        fs::write(root(&opt).join("user.txt"), b"u").unwrap();
        assert!(inspect(&opt).contains("受保护"));
        assert!(root(&opt).join("user.txt").exists(), "inspect 只读不删");
        assert!(volume_free(Path::new(".")).is_some() == volume_free(&root(&opt)).is_some());
    }

    #[test]
    fn over_limit_auto_reclaims_only_confirmed_idle_items() {
        let dir = tempfile::tempdir().unwrap();
        let mut opt = options(dir.path());
        opt.low_space_mib = 0;
        opt.cache_mib = 1; // 1 MiB 上限
        let root = root(&opt);
        fs::create_dir_all(&root).unwrap();
        let Some(pid) = dead_pid() else { return };
        if process_alive(pid) != Some(false) {
            return; // 无法确认已退出：跳过该用例（判定为在用，保留）。
        }
        let stale = root.join("stale.bin");
        fs::write(&stale, vec![7u8; 2 * 1024 * 1024]).unwrap();
        let (size, hash) = digest(&stale).unwrap();
        marker_for(&root, "stale.bin", pid, false, size, hash);
        // 无标记的用户数据：即使前缀像自建项也绝不触碰。
        let user = root.join("newzip-cache-user.zip");
        fs::write(&user, vec![1u8; 3 * 1024 * 1024]).unwrap();
        let temp = create_temp_dir(&opt, "超限").expect("回收后应可创建");
        assert!(!stale.exists(), "超限时应自动回收已确认归属的闲置项");
        assert!(!marker_path(&root, "stale.bin").exists(), "回收后必须销账");
        assert!(user.exists(), "无标记用户数据不得删除");
        assert!(root.is_dir(), "专用子目录本身不删");
        assert!(temp.path().is_dir());
        drop(temp);
    }

    #[test]
    fn over_limit_without_reclaimable_items_reports_explicit_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut opt = options(dir.path());
        opt.low_space_mib = 0;
        opt.cache_mib = 1;
        let root = root(&opt);
        fs::create_dir_all(&root).unwrap();
        // 在用项（本进程）：不可自动回收。
        let busy = root.join("busy.bin");
        fs::write(&busy, vec![2u8; 2 * 1024 * 1024]).unwrap();
        let (size, hash) = digest(&busy).unwrap();
        marker_for(&root, "busy.bin", std::process::id(), false, size, hash);
        // 内容已改动（摘要不符）：无法验证，不可自动回收。
        let changed = root.join("changed.bin");
        fs::write(&changed, vec![3u8; 1024 * 1024]).unwrap();
        let (_, stale_hash) = digest(&changed).unwrap();
        fs::write(&changed, vec![4u8; 1024 * 1024]).unwrap();
        marker_for(
            &root,
            "changed.bin",
            4_000_000_000,
            false,
            1024 * 1024,
            stale_hash,
        );
        let error = create_temp_file(&opt, "超限").expect_err("必须明确报错");
        assert!(error.contains("上限"), "{error}");
        assert!(error.contains("不能自动删除"), "{error}");
        assert!(busy.exists(), "在用项必须保留");
        assert!(changed.exists(), "内容已改动项必须保留");
        assert!(marker_path(&root, "busy.bin").exists());
        assert!(marker_path(&root, "changed.bin").exists());
        // 关掉上限即恢复正常。
        opt.cache_mib = 0;
        assert!(create_temp_file(&opt, "不限").is_ok());
    }

    #[test]
    fn probe_writable_accepts_dirs_and_rejects_bad_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(probe_writable(dir.path()).is_ok());
        assert!(probe_writable(Path::new("relative")).is_err());
        let mut escaped = dir.path().to_path_buf();
        escaped.push("..");
        assert!(probe_writable(&escaped).is_err());
        assert!(
            probe_writable(&dir.path().join("missing")).is_ok(),
            "允许按需创建"
        );
        assert_eq!(
            fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{PREFIX}probe-")))
                .count(),
            0,
            "探针文件必须清干净"
        );
    }

    #[test]
    fn registered_directory_contents_count_toward_owned_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let session = create_temp_dir(&opt, "会话").unwrap();
        let name = session
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(owned_bytes(&opt), 0, "空目录不占字节");
        fs::write(session.path().join("document.txt"), vec![9u8; 4096]).unwrap();
        fs::create_dir(session.path().join("inner")).unwrap();
        fs::write(
            session.path().join("inner").join("more.bin"),
            vec![1u8; 2048],
        )
        .unwrap();
        assert_eq!(owned_bytes(&opt), 6144, "登记目录内的文件必须计入在用字节");
        let text = inspect(&opt);
        assert!(text.contains("在用"), "{text}");
        // 目录仍非空：clean 不递归，登记项与内容都保留。
        let report = clean(&opt);
        assert!(session.path().exists(), "{report}");
        assert!(session.path().join("inner").join("more.bin").exists());
        // 移交保留项不计入归属（但仍显示为在用）。
        handoff(&opt, &name).unwrap();
        assert_eq!(owned_bytes(&opt), 0);
        assert!(inspect(&opt).contains("移交保留"));
    }

    #[test]
    fn dir_bytes_is_bounded_and_never_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        fs::write(base.join("top.bin"), vec![0u8; 100]).unwrap();
        let mut deep = base.clone();
        for _ in 0..(SCAN_DEPTH + 3) {
            deep = deep.join("d");
            fs::create_dir(&deep).unwrap();
        }
        fs::write(deep.join("buried.bin"), vec![0u8; 4096]).unwrap();
        let bytes = dir_bytes(&base);
        assert!(bytes >= 100, "浅层文件必须计入：{bytes}");
        assert!(bytes < 4196, "超出限深的内容不计入：{bytes}");
        // 重解析点整体跳过（不统计目标大小）。
        #[cfg(windows)]
        {
            let target = tempfile::tempdir().unwrap();
            fs::write(target.path().join("big.bin"), vec![0u8; 1024 * 1024]).unwrap();
            let link = base.join("link-dir");
            if std::os::windows::fs::symlink_dir(target.path(), &link).is_ok() {
                assert_eq!(dir_bytes(&link), 0, "重解析点本身不统计");
                assert_eq!(dir_bytes(&base), bytes, "根内链接不得被跟随");
            }
        }
        // 不存在/不可读路径返回 0，不 panic。
        assert_eq!(dir_bytes(&base.join("missing")), 0);
    }

    #[test]
    fn vanished_keep_entry_is_gc_but_live_keep_entry_survives() {
        let dir = tempfile::tempdir().unwrap();
        let opt = options(dir.path());
        let root = root(&opt);
        // 存在且移交保留：绝不删除、也不回收标记。
        let kept = root.join("kept-item");
        fs::create_dir(&kept).unwrap();
        fs::write(kept.join("inner.txt"), b"x").unwrap();
        marker_for(&root, "kept-item", 4_000_000_000, true, 0, 0);
        handoff(&opt, "kept-item").unwrap();
        // keep 但目录已消失：应回收标记（否则永久滞留幽灵登记）。
        marker_for(&root, "gone-item", 4_000_000_000, true, 0, 0);
        handoff(&opt, "gone-item").unwrap();
        let report = clean(&opt);
        assert!(kept.exists(), "存活的保留项不得删除：{report}");
        assert!(kept.join("inner.txt").exists());
        assert!(
            marker_path(&root, "kept-item").exists(),
            "存活保留项标记保留"
        );
        assert!(
            !marker_path(&root, "gone-item").exists(),
            "目录已消失的保留项必须回收标记：{report}"
        );
        assert!(report.contains("回收失效标记 1 个"), "{report}");
        let (entries, _) = load_registry(&opt);
        assert!(entries.iter().all(|e| e.name != "gone-item"));
    }
}
