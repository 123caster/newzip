//! 拖放区域：路径分类与覆盖层绘制。
//!
//! [`classify`] 以路径判断为主，实际打开/压缩/解压/询问前仍由调用方确认。
//! 多卷归档按同目录、同前缀的命名规则归并到首卷；旧式传统 RAR 续卷
//! （`.r00` / `.r01` … 及进位后的 `.s00` … `.z99`）必须通过库的
//! [`newzip::legacy_rar_first`] 严格预检后才会指回首卷；带有 RAR 签名但预检
//! 无法确认完整分卷组的同名文件会按旧式 RAR 提示首卷名，绝不静默当普通文件
//! 打包。没有 RAR 签名的 `.r00` 或 `.z01` 仍按普通文件、传统 ZIP 分卷处理。
//! 这里只读取少量文件头，不合并、不解压、不执行归档内任何内容。
//! [`overlay`] 每帧读取 `RawInput::hovered_files`，不保存任何状态，
//! 因此文件离开窗口后不会残留“幽灵”覆盖层。

use std::path::{Path, PathBuf};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Id, LayerId, Order, Pos2, Rect, Shape, Stroke,
    StrokeKind, Vec2,
};

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const DARK_NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const ACCENT: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);
const PALE_BLUE: Color32 = Color32::from_rgb(0xF4, 0xF8, 0xFF);
const WARM_RED: Color32 = Color32::from_rgb(0xC2, 0x4A, 0x35);
const WARM_TEXT: Color32 = Color32::from_rgb(0x98, 0x3A, 0x29);

const TITLE_PACK: &str = "松开以创建压缩包";
/// 拖放源未提供路径时的中性提示，不承诺具体动作。
const TITLE_GENERIC: &str = "松开以识别文件";
const MSG_GENERIC_HINT: &str = "请从资源管理器拖入本地文件或文件夹";
const MSG_NO_PATH: &str = "未检测到可用的文件路径，请重新拖入文件或文件夹";
const MSG_BUSY: &str = "正在处理上一个任务，请稍候再拖入";
/// 拖入项缺少本地路径时的统一后缀，便于与“路径不存在”区分。
const MSG_NO_LOCAL_PATH: &str = "无法获取本地路径，请从资源管理器拖入本地文件或文件夹";

/// 支持的归档扩展名（均不含点）。
///
/// `jar` / `apk` / `war` 是 ZIP 容器；`001` 交给后续读取逻辑按内容识别。
/// `.tar.gz`、`.tar.bz2`、`.tar.xz` 分别按末段 `gz` / `bz2` / `xz` 识别。
/// 支持的读取格式扩展名（不含点）。
///
/// `jar` / `apk` / `war` 是 ZIP 容器；`zipx` 同样按 ZIP 读取，条目方法缺少
/// 解码器时由库报出具体方法；`lzh` / `lha` 交给随包引擎只读；`001` 交给后续
/// 读取逻辑按内容识别。`.tar.gz`、`.tar.bz2`、`.tar.xz` 分别按末段识别。
const SUPPORTED_ARCHIVES: &[&str] = &[
    "zip", "zipx", "7z", "rar", "tar", "gz", "gzip", "tgz", "bz2", "bzip2", "tbz", "tbz2", "xz",
    "txz", "001", "cab", "iso", "udf", "jar", "apk", "war", "lzh", "lha", "dmg", "pkg",
];

/// 已确认不支持、但足够常见、值得明确提示的归档扩展名（均不含点）。
const UNSUPPORTED_ARCHIVES: &[&str] = &["zst", "lz", "lzma", "arj", "ace", "deb", "rpm", "cpio"];

/// 错误提示中的支持范围；保持与 [`SUPPORTED_ARCHIVES`] 的前几项一致。
const SUPPORTED_LABEL: &str = "ZIP、7Z、RAR、TAR、GZ、BZ2、XZ、CAB、ISO、LZH、DMG、PKG 等";

/// RAR 4.x 与 5.x 文件头签名，仅用于区分“带 RAR 头但预检无法确认”的专用后缀。
const RAR4_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x00";
const RAR5_SIGNATURE: &[u8] = b"Rar!\x1a\x07\x01\x00";

/// 拖放分类结果。`Pack` / `PackMany` / `ExtractMany` 仍需要调用方选择目标位置，
/// `Mixed` 需要调用方询问用户如何处理，均不在此模块执行文件操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// 打开单个受支持的压缩包（ZIP / 7Z / RAR / TAR / GZ / …）。
    Open(PathBuf),
    /// 把单个普通文件或文件夹压缩为 ZIP。
    Pack(PathBuf),
    /// 把多个普通文件/文件夹合并打包为一个 ZIP。
    PackMany(Vec<PathBuf>),
    /// 多个受支持的压缩包，分别解压到各自的目标目录。
    ExtractMany(Vec<PathBuf>),
    /// 普通项目与受支持的压缩包混合，需要先询问处理方式。
    Mixed(Vec<PathBuf>),
    /// 明确拒绝，附带面向用户的说明。
    Reject(String),
}

/// 是否为受支持的归档：ZIP、7Z、RAR、TAR、GZ、BZ2、XZ、CAB、ISO 等，忽略大小写。
///
/// 目录即使名字以 `.zip` / `.7z` / `.rar` 等结尾也返回 `false`，
/// 因为它只是普通的待压缩输入。
pub(crate) fn is_archive(path: &Path) -> bool {
    if path.is_dir() {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            SUPPORTED_ARCHIVES
                .iter()
                .any(|wanted| ext.eq_ignore_ascii_case(wanted))
        })
}

/// 根据拖入路径判断可以执行的动作。只读取路径与必要的旧式 RAR 文件头，
/// 不做任何界面或文件系统写操作。
pub(crate) fn classify(paths: &[PathBuf], busy: bool) -> Action {
    if busy {
        return Action::Reject(MSG_BUSY.to_owned());
    }

    match paths {
        [] => Action::Reject(MSG_NO_PATH.to_owned()),
        [path] => classify_one(path),
        _ => classify_many(paths),
    }
}

fn classify_one(path: &Path) -> Action {
    if path_is_missing(path) {
        return Action::Reject(missing_message(path));
    }
    // 目录即使名字以 .zip / .part2.rar 结尾，也应当作为待压缩输入。
    if path.is_dir() {
        return Action::Pack(path.to_path_buf());
    }
    // 分卷成员统一映射到首卷/代表卷：首卷存在时直接打开，缺失时明确拒绝。
    // 这同时覆盖 `.z01` 与旧式 RAR `.r00` 这类自身不被识别为压缩包的扩展名。
    match volume_member(path) {
        Ok(Some(volume)) => {
            return if volume.first.is_file() {
                Action::Open(volume.first)
            } else {
                Action::Reject(continuation_message(path, &volume.first))
            };
        }
        Ok(None) => {}
        Err(reason) => return Action::Reject(reason),
    }
    if is_archive(path) {
        return Action::Open(path.to_path_buf());
    }
    if let Some(ext) = unsupported_archive(path) {
        return Action::Reject(unsupported_message(&ext));
    }
    Action::Pack(path.to_path_buf())
}

fn classify_many(paths: &[PathBuf]) -> Action {
    // 原始输入的缺失校验永远优先，不能被分卷归并绕开。
    if let Some(reason) = missing_reason(paths) {
        return Action::Reject(reason);
    }
    if let Some((name, ext)) = unsupported_in(paths) {
        return Action::Reject(format!(
            "仅支持 {SUPPORTED_LABEL}压缩包，暂不支持 {name} 的 .{ext} 格式，请先转换为 ZIP"
        ));
    }

    let mut items: Vec<PathBuf> = Vec::with_capacity(paths.len());
    let mut continuation_sample: Option<(PathBuf, PathBuf)> = None;
    let mut missing_firsts: Vec<PathBuf> = Vec::new();

    for path in paths {
        if path.is_dir() {
            if !items.contains(path) {
                items.push(path.clone());
            }
            continue;
        }
        let volume = match volume_member(path) {
            Ok(Some(volume)) => volume,
            Ok(None) => {
                // 旧式 RAR 首卷本身返回 None；此时它可能已由先拖入的续卷映射
                // 加入 items。这里按路径去重，避免同一首卷被解压两次。
                if !items.contains(path) {
                    items.push(path.clone());
                }
                continue;
            }
            // 旧式 RAR 续卷的严格预检失败（缺首卷、断号、伪装等）：整批拒绝，
            // 绝不把续卷悄悄转换成普通文件，也绝不猜一个不存在的首卷。
            Err(reason) => return Action::Reject(reason),
        };
        if volume.continuation && continuation_sample.is_none() {
            continuation_sample = Some((path.clone(), volume.first.clone()));
        }
        if !volume.first.is_file() {
            if !missing_firsts.contains(&volume.first) {
                missing_firsts.push(volume.first);
            }
            continue;
        }
        // 同一分卷组只保留首卷一次，位置沿用该组首次拖入的次序。
        if !items.contains(&volume.first) {
            items.push(volume.first);
        }
    }

    // 原始输入缺失已在上面处理；这里只处理“首卷不在同目录”的分卷组。
    if let Some(missing) = missing_firsts.first() {
        return Action::Reject(format!(
            "有 {} 组分卷缺少首卷（例如 {}），请把首卷与续卷放在同一目录后重新拖入",
            missing_firsts.len(),
            file_name(missing)
        ));
    }

    let archives = items
        .iter()
        .filter(|path| is_archive(path.as_path()))
        .count();
    if archives == 0 {
        return Action::PackMany(items);
    }
    if archives == items.len() {
        return Action::ExtractMany(items);
    }
    // 同时含续卷和普通文件时，无法安全区分“解压分卷组”与“把续卷当普通文件打包”，
    // 明确要求只拖首卷，避免静默丢掉用户实际拖入的续卷。
    if let Some((continuation, first)) = continuation_sample {
        return Action::Reject(format!(
            "拖入项包含分卷续卷（如 {}），无法同时判断解压或打包，请只拖入每组首卷（如 {}）后再试",
            file_name(&continuation),
            file_name(&first)
        ));
    }
    Action::Mixed(items)
}

/// 多卷归档中的一项：同目录同前缀的首卷路径，以及这一项本身是否为续卷。
#[derive(Clone, Debug, PartialEq, Eq)]
struct VolumeMember {
    first: PathBuf,
    continuation: bool,
}

/// 按命名规则判断多卷归档成员。
///
/// 识别 RAR 的 `name.part1.rar` / `name.part01.rar` 续卷，
/// `name.7z.001` / `name.zip.001` 这类数字分卷的 `.002` 等续卷，
/// 以及传统 ZIP 的 `.z01`/`.z02`。旧式传统 RAR 的 `.r00`、`.r01` …
/// （进位后的 `.s00` … `.z99`）只按扩展名初筛，随后交给
/// [`newzip::legacy_rar_first`] 严格预检；带 RAR 签名却无法确认分卷组的文件
/// 返回错误并提示首卷名，同名且无 RAR 签名的普通文件返回 `Ok(None)`。
/// 目录、`name.002` 这类没有分卷容器前缀的普通文件同样返回 `Ok(None)`。
fn volume_member(path: &Path) -> Result<Option<VolumeMember>, String> {
    if path.is_dir() {
        return Ok(None);
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    // 旧式 RAR 续卷优先：`.r00`…`.z99` 全部先由库按 RAR 4 签名严格预检。
    // 同名的普通文件与传统 ZIP 分卷（`.z01`…）会得到 `None`，此时**不能**
    // 提前返回，必须继续走下面的 `.partN` / 数字分卷 / 传统 ZIP 分卷规则。
    if legacy_rar_volume_name(name) {
        match newzip::legacy_rar_first(path) {
            Ok(Some(first)) => {
                return Ok(Some(VolumeMember {
                    first,
                    continuation: true,
                }));
            }
            // RAR 专用后缀带 RAR 签名说明它确实是分卷，只是库无法确认完整分卷组；
            // 此时既不能打开也不能当普通文件打包，必须按旧式 RAR 提示首卷名。
            Ok(None) => {
                if has_rar_signature(path) {
                    return Err(legacy_rar_unconfirmed(path));
                }
            }
            Err(error) => return Err(legacy_rar_error(path, &error)),
        }
    }
    if let Some((first_name, continuation)) = rar_part_volume(name)
        .or_else(|| numeric_split_volume(name))
        .or_else(|| split_zip_part_volume(name))
    {
        let dir = path.parent().unwrap_or(Path::new(""));
        return Ok(Some(VolumeMember {
            first: dir.join(first_name),
            continuation,
        }));
    }
    Ok(None)
}

/// 旧式传统 RAR 续卷的扩展名形态：`.r00`…`.r99`，编号用尽后进位为
/// `.s00` … `.z99`。这里只做初筛，是否为真实 RAR 分卷由库严格预检决定。
///
/// `.z01`…`.z99` 与传统 ZIP 分卷同名，因此不按名字排除：真正的 ZIP 分卷与
/// 同名普通文件同样先经过 [`newzip::legacy_rar_first`]，它按 RAR 4 签名判定
/// 后返回 `None`，再落回 [`split_zip_part_volume`] 映射到 `.zip` 尾卷。
/// 只有带 RAR 签名却没有有效分卷组的文件才会在此提前报错，见
/// [`legacy_rar_unconfirmed`]。
fn legacy_rar_volume_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    // 统一小写后再按字节判断，同一 `.R00` / `.Z01` 无需逐字节比较大小写。
    let ext = ext.to_ascii_lowercase();
    let bytes = ext.as_bytes();
    bytes.len() == 3
        && (b'r'..=b'z').contains(&bytes[0])
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
}

/// 旧式 RAR 续卷预检失败时的中文说明，保留库返回的缺卷/断号原因。
fn legacy_rar_error(path: &Path, error: &anyhow::Error) -> String {
    format!(
        "{} 看起来是旧式 RAR 分卷续卷，但严格预检失败：需要同目录完整的 {} 与连续的 .r00/.r01… 分卷（{error:#}）",
        file_name(path),
        legacy_rar_first_name(path)
    )
}

/// `.r00` … 等 RAR 专用后缀带有 RAR 签名，但库无法确认有效的分卷组。
///
/// 这既不是可打开的归档，也不能当普通文件打包；按旧式 RAR 明确提示所需首卷名。
fn legacy_rar_unconfirmed(path: &Path) -> String {
    format!(
        "{} 带有 RAR 签名，但无法确认有效的旧式 RAR 分卷组：需要同目录完整的 {} 首卷与连续的 .r00/.r01… 分卷",
        file_name(path),
        legacy_rar_first_name(path)
    )
}

/// 旧式 RAR 续卷对应的首卷名，如 `lost.r00` → `lost.rar`。
fn legacy_rar_first_name(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(|stem| format!("{stem}.rar"))
        .unwrap_or_else(|| "同名的 .rar 首卷".to_owned())
}

/// 只读取文件头判断是否为 RAR 4.x / 5.x 文件；读取失败按“无签名”处理。
fn has_rar_signature(path: &Path) -> bool {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0_u8; 8];
    let read = file.read(&mut head).unwrap_or(0);
    let head = &head[..read];
    head.starts_with(RAR4_SIGNATURE) || head.starts_with(RAR5_SIGNATURE)
}

/// RAR 分卷：`name.partN.rar`，编号为 1 的是首卷。
fn rar_part_volume(name: &str) -> Option<(String, bool)> {
    let (stem, ext) = name.rsplit_once('.')?;
    if !ext.eq_ignore_ascii_case("rar") {
        return None;
    }
    const MARKER: &str = ".part";
    let index = stem.to_ascii_lowercase().rfind(MARKER)?;
    let prefix = &stem[..index];
    if prefix.is_empty() {
        return None;
    }
    let marker = &stem[index..index + MARKER.len()];
    let digits = &stem[index + MARKER.len()..];
    let first = first_volume_number(digits)?;
    Some((format!("{prefix}{marker}{first}.{ext}"), first != digits))
}

/// 7Z / ZIP 数字分卷：`.001` 是首卷，`.002` 起是续卷。
fn numeric_split_volume(name: &str) -> Option<(String, bool)> {
    let (stem, digits) = name.rsplit_once('.')?;
    // 至少 3 位数字，避免把 `name.1`、`name.02` 之类的普通后缀当成卷号。
    if digits.len() < 3 {
        return None;
    }
    let (base, kind) = stem.rsplit_once('.')?;
    let split_container = kind.eq_ignore_ascii_case("7z") || kind.eq_ignore_ascii_case("zip");
    if base.is_empty() || !split_container {
        return None;
    }
    let first = first_volume_number(digits)?;
    Some((format!("{base}.{kind}.{first}"), first != digits))
}

/// 传统 ZIP 分卷：`.z01`/`.z02`/…/`.zip`。`.z01` 是首卷，`.zNN`（NN > 1)
/// 是续卷，统一映射到尾卷 `.zip`。`.zip` 本身按普通文件处理。
fn split_zip_part_volume(name: &str) -> Option<(String, bool)> {
    let (stem, ext) = name.rsplit_once('.')?;
    let lower = ext.to_ascii_lowercase();
    if lower.len() < 2 || !lower.starts_with('z') {
        return None;
    }
    let digits = &lower[1..];
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<u32>().ok()?;
    if number == 0 {
        return None;
    }
    if stem.is_empty() {
        return None;
    }
    Some((format!("{stem}.zip"), number != 1))
}

/// 校验卷号并给出同宽度的首卷编号；编号必须是 1..=999999。
///
/// 宽度必须一致，`.part01.rar` 才能找回同类命名的 `.part1.rar`。
fn first_volume_number(digits: &str) -> Option<String> {
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if digits.parse::<u32>().ok()? == 0 {
        return None;
    }
    Some(format!("{:0width$}", 1, width = digits.len()))
}

fn continuation_message(path: &Path, first: &Path) -> String {
    format!(
        "{} 是分卷续卷，但同目录缺少首卷 {}，请把首卷与续卷放在同一目录后重新拖入",
        file_name(path),
        file_name(first)
    )
}

fn path_is_missing(path: &Path) -> bool {
    path.as_os_str().is_empty() || !path.exists()
}

fn missing_message(path: &Path) -> String {
    format!("找不到 {}，请从本地磁盘重新拖入", file_name(path))
}

/// 批量中只要有一项缺失就整体拒绝，并说明缺失数量，绝不部分处理。
fn missing_reason(paths: &[PathBuf]) -> Option<String> {
    let missing: Vec<&Path> = paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| path_is_missing(path))
        .collect();
    let first = *missing.first()?;
    if paths.len() == 1 {
        return Some(missing_message(first));
    }
    Some(format!(
        "有 {} 个项目找不到（例如 {}），请从本地磁盘重新拖入",
        missing.len(),
        file_name(first)
    ))
}

fn unsupported_in(paths: &[PathBuf]) -> Option<(String, String)> {
    paths
        .iter()
        .filter(|path| !path.is_dir())
        .find_map(|path| unsupported_archive(path).map(|ext| (file_name(path), ext)))
}

fn unsupported_archive(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    UNSUPPORTED_ARCHIVES
        .contains(&ext.as_str())
        .then(|| ext.to_ascii_uppercase())
}

fn unsupported_message(ext: &str) -> String {
    format!("仅支持 {SUPPORTED_LABEL}压缩包，暂不支持 .{ext} 格式，请先转换为 ZIP")
}

/// 覆盖层标题用的归档类型，如 `ZIP` / `7Z` / `RAR` / `TAR`。
fn archive_kind(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map(|ext| ext.to_ascii_uppercase())
        .unwrap_or_else(|| "压缩包".to_owned())
}

/// 绘制拖放覆盖层。仅在 `hovered_files` 非空时绘制，不产生持久状态。
pub(crate) fn overlay(ctx: &egui::Context, busy: bool) {
    let (files, time) = ctx.input(|input| (input.raw.hovered_files.clone(), input.time));
    if files.is_empty() {
        return;
    }

    // 动画只在悬停时请求重绘，离开后自然停止。
    ctx.request_repaint_after(std::time::Duration::from_millis(16));

    let paths: Vec<PathBuf> = files.iter().filter_map(|file| file.path.clone()).collect();

    let visual = if busy {
        Visual::Busy
    } else if paths.is_empty() {
        // Windows 上某些拖放源不提供路径；仍然显示提示，但无法判断类型。
        Visual::Generic
    } else if paths.len() < files.len() {
        Visual::Reject(format!(
            "有 {} 个拖入项{}",
            files.len() - paths.len(),
            MSG_NO_LOCAL_PATH
        ))
    } else {
        match classify(&paths, false) {
            Action::Open(path) => Visual::Open {
                kind: archive_kind(&path),
                name: file_name(&path),
            },
            Action::Pack(path) => Visual::Pack(file_name(&path)),
            Action::PackMany(items) => Visual::PackMany {
                count: items.len(),
                sample: item_sample(&items),
            },
            // 同一分卷组的多卷归并后只剩首卷，按“打开一个压缩包”提示更准确。
            Action::ExtractMany(items) if items.len() == 1 => Visual::Open {
                kind: archive_kind(&items[0]),
                name: file_name(&items[0]),
            },
            Action::ExtractMany(items) => Visual::ExtractMany {
                count: items.len(),
                sample: item_sample(&items),
            },
            Action::Mixed(items) => Visual::Mixed {
                count: items.len(),
                archives: items
                    .iter()
                    .filter(|path| is_archive(path.as_path()))
                    .count(),
                sample: item_sample(&items),
            },
            Action::Reject(reason) => Visual::Reject(reason),
        }
    };

    let content = ctx.content_rect();
    if content.width() < 64.0 || content.height() < 64.0 {
        return;
    }

    let scale = ((content.width() / 900.0).min(content.height() / 560.0)).clamp(0.62, 1.0);
    let inset = (content.width().min(content.height()) * 0.065).clamp(12.0, 40.0);
    let surface = content.shrink(inset);
    if surface.width() < 80.0 || surface.height() < 80.0 {
        return;
    }

    let radius = (22.0 * scale).clamp(10.0, 24.0);
    let cr = corner(radius);
    let rejected = matches!(&visual, Visual::Reject(_));
    let fill = if rejected {
        Color32::from_rgb(0xFF, 0xF4, 0xF0)
    } else {
        PALE_BLUE
    };
    let glow_color = if rejected { WARM_RED } else { ACCENT };

    let painter = ctx.layer_painter(LayerId::new(
        Order::Foreground,
        Id::new("newzip.dropzone.overlay"),
    ));

    // 半透明白色蒙层覆盖整个内容区，让底下的界面安静下来。
    painter.rect_filled(content, CornerRadius::same(0), alpha(WHITE, 202));

    let breath = ((time * 2.1).sin() * 0.5 + 0.5) as f32;

    // 柔和的呼吸光晕，由外向内叠加。
    for i in (1..=6).rev() {
        let grow = i as f32 * 4.0 + breath * 3.0;
        let alpha_value = ((27.0 - i as f32 * 3.5) * (0.55 + breath * 0.45)).round() as u8;
        painter.rect_filled(
            surface.expand(grow),
            corner(radius + grow * 0.55),
            alpha(glow_color, alpha_value.max(2)),
        );
    }

    // 极细的冷色外边，衬出蓝色主描边。
    painter.rect_stroke(
        surface.expand(1.0),
        corner(radius + 1.0),
        Stroke::new(1.0_f32, BORDER),
        StrokeKind::Inside,
    );
    painter.rect_filled(surface, cr, fill);
    painter.rect_stroke(
        surface,
        cr,
        Stroke::new(
            2.0_f32,
            alpha(if rejected { WARM_RED } else { ACCENT }, 175),
        ),
        StrokeKind::Inside,
    );

    let title_size = (24.0 * scale).max(14.0);
    let subtitle_size = (15.0 * scale).max(10.0);
    let hero_center = Pos2::new(surface.center().x, surface.center().y - 26.0 * scale);

    // 抬升英雄区：先画柔和投影，再交给共用插画模块。
    for i in (0..4).rev() {
        let grow = i as f32 * 7.0;
        let shadow_alpha = ((4 - i) as f32 * 4.0) as u8;
        painter.add(egui::Shape::ellipse_filled(
            Pos2::new(hero_center.x, hero_center.y + 72.0),
            Vec2::new(82.0 + grow, 10.0 + grow * 0.28),
            alpha(DARK_NAVY, shadow_alpha),
        ));
    }
    let progress = ((time * 1.35).sin() * 0.5 + 0.5) as f32;
    crate::art::hero(&painter, hero_center, progress);

    let title_y = hero_center.y + 73.0 + 23.0 * scale;
    let subtitle_y = title_y + 31.0 * scale;
    let max_text_width = (surface.width() * 0.78).max(80.0);

    let (title, subtitle, title_color, subtitle_color) = match &visual {
        Visual::Busy => (
            "正在处理，请稍候".to_owned(),
            "完成当前任务后可继续拖入".to_owned(),
            DARK_NAVY,
            MUTED,
        ),
        Visual::Generic => (
            TITLE_GENERIC.to_owned(),
            MSG_GENERIC_HINT.to_owned(),
            DARK_NAVY,
            MUTED,
        ),
        Visual::Open { kind, name } => {
            (format!("松开以打开 {kind}"), name.clone(), DARK_NAVY, MUTED)
        }
        Visual::Pack(name) => (TITLE_PACK.to_owned(), name.clone(), DARK_NAVY, MUTED),
        Visual::PackMany { count, sample } => (
            format!("松开以打包 {count} 个项目"),
            format!("{sample} 等 · 将合并压缩为一个 ZIP"),
            DARK_NAVY,
            MUTED,
        ),
        Visual::ExtractMany { count, sample } => (
            format!("松开以分别解压 {count} 个压缩包"),
            format!("{sample} 等 · 每个压缩包解压到各自目录"),
            DARK_NAVY,
            MUTED,
        ),
        Visual::Mixed {
            count,
            archives,
            sample,
        } => (
            format!("松开以处理 {count} 个混合项目"),
            format!("{sample} 等 · 含 {archives} 个压缩包，将先询问处理方式"),
            DARK_NAVY,
            MUTED,
        ),
        Visual::Reject(reason) => (
            "无法接收此文件".to_owned(),
            reason.clone(),
            WARM_TEXT,
            WARM_TEXT,
        ),
    };

    painter.text(
        Pos2::new(surface.center().x, title_y),
        Align2::CENTER_CENTER,
        elide_to_width(&title, title_size, max_text_width),
        FontId::proportional(title_size),
        title_color,
    );
    painter.text(
        Pos2::new(surface.center().x, subtitle_y),
        Align2::CENTER_CENTER,
        elide_to_width(&subtitle, subtitle_size, max_text_width),
        FontId::proportional(subtitle_size),
        subtitle_color,
    );

    draw_animated_corners(&painter, surface, radius, time, rejected, breath);
}

/// 覆盖层的显示状态，仅在本模块内部使用。
enum Visual {
    Busy,
    Generic,
    Open {
        kind: String,
        name: String,
    },
    Pack(String),
    PackMany {
        count: usize,
        sample: String,
    },
    ExtractMany {
        count: usize,
        sample: String,
    },
    Mixed {
        count: usize,
        archives: usize,
        sample: String,
    },
    Reject(String),
}

/// 批量提示只展示一个代表文件名，避免挤满覆盖层。
fn item_sample(items: &[PathBuf]) -> String {
    items
        .first()
        .map(|path| file_name(path))
        .unwrap_or_else(|| "文件或文件夹".to_owned())
}

fn draw_animated_corners(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    time: f64,
    rejected: bool,
    breath: f32,
) {
    use std::f32::consts::{FRAC_PI_2, PI};

    let r = radius.max(2.0);
    let quarter = FRAC_PI_2;
    let corners = [
        (rect.left() + r, rect.top() + r, PI),
        (rect.right() - r, rect.top() + r, PI + FRAC_PI_2),
        (rect.right() - r, rect.bottom() - r, 0.0),
        (rect.left() + r, rect.bottom() - r, FRAC_PI_2),
    ];

    for (index, (cx, cy, start)) in corners.into_iter().enumerate() {
        let phase = (time * 0.32 + index as f64 * 0.17).rem_euclid(1.0) as f32;
        let from = start + phase * quarter * 0.68;
        let to = (from + quarter * 0.32).min(start + quarter);

        let points: Vec<Pos2> = (0..=10)
            .map(|step| {
                let angle = from + (to - from) * (step as f32 / 10.0);
                Pos2::new(cx + r * angle.cos(), cy + r * angle.sin())
            })
            .collect();

        let base = if index % 2 == 0 { ACCENT } else { TEAL };
        let glow = if rejected { WARM_RED } else { base };
        let core = mix(base, WHITE, 0.18 + breath * 0.32);

        painter.add(Shape::line(
            points.clone(),
            Stroke::new(10.0_f32, alpha(glow, 24)),
        ));
        painter.add(Shape::line(
            points.clone(),
            Stroke::new(4.5_f32, alpha(glow, 58)),
        ));
        painter.add(Shape::line(points, Stroke::new(2.2_f32, core)));

        let mid = (from + to) * 0.5;
        let dot = Pos2::new(cx + r * mid.cos(), cy + r * mid.sin());
        painter.circle_filled(dot, 2.2 + breath * 0.9, alpha(mix(core, WHITE, 0.25), 230));
    }
}

fn file_name(path: &Path) -> String {
    let name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    if name.is_empty() {
        "文件或文件夹".to_owned()
    } else {
        name
    }
}

fn elide_to_width(text: &str, size: f32, max_width: f32) -> String {
    if text_width(text, size) <= max_width {
        return text.to_owned();
    }

    const ELLIPSIS: &str = "…";
    let ellipsis_width = text_width(ELLIPSIS, size);
    let mut out = String::new();
    let mut width = 0.0;
    for ch in text.chars() {
        let char_width = char_width(ch, size);
        if width + char_width + ellipsis_width > max_width {
            break;
        }
        out.push(ch);
        width += char_width;
    }
    out.push('…');
    out
}

fn text_width(text: &str, size: f32) -> f32 {
    text.chars().map(|ch| char_width(ch, size)).sum()
}

fn char_width(ch: char, size: f32) -> f32 {
    if ch.is_ascii() { size * 0.56 } else { size }
}

fn corner(radius: f32) -> CornerRadius {
    CornerRadius::same(radius.round().clamp(0.0, 255.0) as u8)
}

fn alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |x: u8, y: u8| {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{FullOutput, HoveredFile, RawInput};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 每个测试独占一个临时目录，Drop 时清理；归档内容对分类不重要。
    struct Scratch {
        root: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "newzip_dropzone_{}_{}_{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            std::fs::write(&path, b"newzip").unwrap();
            path
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        /// 仅拼出路径，不在磁盘上创建。
        fn missing(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn hovered(path: &Path) -> HoveredFile {
        HoveredFile {
            path: Some(path.to_path_buf()),
            ..Default::default()
        }
    }

    fn run_frame_with(
        ctx: &egui::Context,
        hovered_files: Vec<HoveredFile>,
        busy: bool,
    ) -> FullOutput {
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0))),
            hovered_files,
            ..Default::default()
        };
        ctx.run(raw, |ctx| overlay(ctx, busy))
    }

    fn run_frame(ctx: &egui::Context, hovered_files: Vec<HoveredFile>) -> FullOutput {
        run_frame_with(ctx, hovered_files, false)
    }

    fn shape_contains_text(shape: &Shape, needle: &str) -> bool {
        match shape {
            Shape::Text(text) => text.galley.text().contains(needle),
            Shape::Vec(shapes) => shapes
                .iter()
                .any(|shape| shape_contains_text(shape, needle)),
            _ => false,
        }
    }

    fn has_text(output: &FullOutput, needle: &str) -> bool {
        output
            .shapes
            .iter()
            .any(|clipped| shape_contains_text(&clipped.shape, needle))
    }

    fn reject_reason(action: Action) -> String {
        match action {
            Action::Reject(reason) => reason,
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[test]
    fn is_archive_accepts_three_kinds_ignoring_case() {
        let scratch = Scratch::new();
        for name in [
            "a.zip", "b.ZIP", "c.7z", "d.7Z", "e.rar", "f.RaR", "g.tar", "h.tar.gz", "i.gzip",
            "j.TGZ", "k.bz2", "l.BZIP2", "m.tbz", "n.tbz2", "o.xz", "p.txz", "q.001", "r.cab",
            "s.ISO", "t.udf", "u.jar", "v.APK", "w.war", "x.zipx", "y.LZH", "z.lha",
        ] {
            assert!(
                is_archive(&scratch.file(name)),
                "{name} should be an archive"
            );
        }
        assert!(!is_archive(&scratch.file("note.txt")));
        assert!(!is_archive(&scratch.file("no_extension")));
        assert!(!is_archive(&scratch.missing("ghost_outside")));
    }

    #[test]
    fn directories_are_plain_even_with_archive_name() {
        let scratch = Scratch::new();
        let dir_zip = scratch.dir("folder.zip");
        assert!(!is_archive(&dir_zip));
        assert_eq!(
            classify(std::slice::from_ref(&dir_zip), false),
            Action::Pack(dir_zip.clone())
        );

        let dir_rar = scratch.dir("备份.RAR");
        assert!(!is_archive(&dir_rar));
        assert_eq!(
            classify(std::slice::from_ref(&dir_rar), false),
            Action::Pack(dir_rar.clone())
        );
    }

    #[test]
    fn single_supported_archive_opens_for_every_kind() {
        let scratch = Scratch::new();
        for name in [
            "archive.ZIP",
            "archive.7z",
            "archive.RAR",
            "archive.tar",
            "archive.tar.gz",
            "archive.tgz",
            "archive.bz2",
            "archive.tbz2",
            "archive.xz",
            "archive.txz",
            "archive.001",
            "archive.CAB",
            "archive.iso",
            "archive.udf",
            "archive.jar",
            "archive.apk",
            "archive.war",
            "archive.zipx",
            "archive.lzh",
            "archive.lha",
            "archive.dmg",
            "archive.PKG",
        ] {
            let path = scratch.file(name);
            assert_eq!(
                classify(std::slice::from_ref(&path), false),
                Action::Open(path.clone()),
                "{name} should open"
            );
        }
    }

    #[test]
    fn single_plain_file_is_packed() {
        let scratch = Scratch::new();
        let path = scratch.file("report.txt");
        assert_eq!(
            classify(std::slice::from_ref(&path), false),
            Action::Pack(path.clone())
        );
    }

    #[test]
    fn unsupported_archive_is_clearly_rejected() {
        let scratch = Scratch::new();
        for name in ["a.ace", "c.zst", "d.lzma", "e.arj", "f.cpio"] {
            let path = scratch.file(name);
            let reason = reject_reason(classify(std::slice::from_ref(&path), false));
            assert!(reason.contains("不支持"), "{name}: {reason}");
            assert!(reason.contains("ZIP"), "{name}: {reason}");
            assert!(
                reason.contains("7Z") && reason.contains("RAR"),
                "{name}: {reason}"
            );
        }

        let ace = scratch.file("plain.ace");
        let reason = reject_reason(classify(std::slice::from_ref(&ace), false));
        assert!(reason.contains(".ACE"), "{reason}");
    }

    #[test]
    fn multiple_plain_items_ask_to_pack_them_together() {
        let scratch = Scratch::new();
        let file = scratch.file("report.txt");
        let dir = scratch.dir("照片");
        let note = scratch.file("note.md");
        assert_eq!(
            classify(&[file.clone(), dir.clone(), note.clone()], false),
            Action::PackMany(vec![file, dir, note])
        );
    }

    #[test]
    fn multiple_archives_ask_to_extract_each_separately() {
        let scratch = Scratch::new();
        let zip = scratch.file("one.zip");
        let seven = scratch.file("two.7z");
        let rar = scratch.file("three.rar");
        let tar = scratch.file("four.tar.gz");
        let iso = scratch.file("five.iso");
        assert_eq!(
            classify(
                &[
                    zip.clone(),
                    seven.clone(),
                    rar.clone(),
                    tar.clone(),
                    iso.clone()
                ],
                false
            ),
            Action::ExtractMany(vec![zip, seven, rar, tar, iso])
        );
    }

    #[test]
    fn mixed_batch_asks_before_doing_anything() {
        let scratch = Scratch::new();
        let plain = scratch.file("report.txt");
        let archive = scratch.file("backup.rar");
        let dir = scratch.dir("folder.7z");
        let xz = scratch.file("new-format.tar.xz");
        assert_eq!(
            classify(
                &[plain.clone(), archive.clone(), dir.clone(), xz.clone()],
                false
            ),
            Action::Mixed(vec![plain, archive, dir, xz])
        );
    }

    #[test]
    fn unsupported_archive_inside_batch_rejects_whole_batch() {
        let scratch = Scratch::new();
        let ok = scratch.file("report.txt");
        let ace = scratch.file("legacy.ace");
        let reason = reject_reason(classify(&[ok, ace], false));
        assert!(reason.contains("不支持"), "{reason}");
        assert!(reason.contains("legacy.ace"), "{reason}");
        assert!(reason.contains(".ACE"), "{reason}");

        // 目录名带不支持的扩展名时仍然是普通输入。
        let dir = scratch.dir("looks_like.ace");
        assert_eq!(
            classify(std::slice::from_ref(&dir), false),
            Action::Pack(dir.clone())
        );
    }

    #[test]
    fn missing_paths_are_rejected_clearly() {
        let scratch = Scratch::new();
        let ghost = scratch.missing("gone.zip");
        let reason = reject_reason(classify(std::slice::from_ref(&ghost), false));
        assert!(reason.contains("找不到"), "{reason}");
        assert!(reason.contains("gone.zip"), "{reason}");

        let empty = PathBuf::new();
        let reason = reject_reason(classify(std::slice::from_ref(&empty), false));
        assert!(reason.contains("找不到"), "{reason}");

        let real = scratch.file("real.txt");
        let reason = reject_reason(classify(&[real, ghost.clone()], false));
        assert!(reason.contains("1 个项目找不到"), "{reason}");
        assert!(reason.contains("gone.zip"), "{reason}");

        let other = scratch.missing("also_gone.7z");
        let reason = reject_reason(classify(&[ghost, other], false));
        assert!(reason.contains("2 个项目找不到"), "{reason}");
    }

    #[test]
    fn busy_and_empty_are_rejected() {
        let scratch = Scratch::new();
        let zip = scratch.file("a.zip");
        let reason = reject_reason(classify(std::slice::from_ref(&zip), true));
        assert!(reason.contains("稍候"), "{reason}");

        let reason = reject_reason(classify(&[], false));
        assert!(reason.contains("路径"), "{reason}");

        // busy 优先于任何分类结果。
        let reason = reject_reason(classify(&[scratch.file("a.txt")], true));
        assert!(reason.contains("稍候"), "{reason}");
    }

    #[test]
    fn overlay_draws_supported_archive_kind_and_disappears_on_leave() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();

        for (name, kind) in [
            ("archive.ZIP", "ZIP"),
            ("archive.7z", "7Z"),
            ("archive.RAR", "RAR"),
            ("archive.tar", "TAR"),
            ("archive.tar.gz", "GZ"),
            ("archive.001", "001"),
            ("archive.jar", "JAR"),
        ] {
            let path = scratch.file(name);
            let output = run_frame(&ctx, vec![hovered(&path)]);
            assert!(
                output.shapes.len() > 8,
                "overlay should paint multiple shapes"
            );
            assert!(has_text(&output, &format!("松开以打开 {kind}")), "{name}");
            assert!(has_text(&output, name), "{name}");
        }

        let second = run_frame(&ctx, Vec::new());
        assert!(second.shapes.is_empty(), "no phantom overlay after leave");
    }

    #[test]
    fn overlay_draws_pack_hint_for_single_plain_file() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();
        let path = scratch.file("report.txt");
        let output = run_frame(&ctx, vec![hovered(&path)]);
        assert!(has_text(&output, TITLE_PACK));
        assert!(has_text(&output, "report.txt"));
    }

    #[test]
    fn overlay_shows_count_and_sample_for_batches() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();

        let a = scratch.file("report.txt");
        let b = scratch.file("note.md");
        let packed = run_frame(&ctx, vec![hovered(&a), hovered(&b)]);
        assert!(has_text(&packed, "松开以打包 2 个项目"));
        assert!(has_text(&packed, "report.txt"));
        assert!(has_text(&packed, "合并压缩"));

        let zip = scratch.file("one.zip");
        let rar = scratch.file("two.rar");
        let extracted = run_frame(&ctx, vec![hovered(&zip), hovered(&rar)]);
        assert!(has_text(&extracted, "松开以分别解压 2 个压缩包"));
        assert!(has_text(&extracted, "one.zip"));
        assert!(has_text(&extracted, "各自目录"));
    }

    #[test]
    fn overlay_shows_mixed_batch_and_archive_count() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();
        let plain = scratch.file("report.txt");
        let archive = scratch.file("backup.7z");
        let output = run_frame(&ctx, vec![hovered(&plain), hovered(&archive)]);
        assert!(has_text(&output, "松开以处理 2 个混合项目"));
        assert!(has_text(&output, "含 1 个压缩包"));
        assert!(has_text(&output, "询问"));
    }

    #[test]
    fn overlay_still_draws_when_path_is_unavailable() {
        let ctx = egui::Context::default();
        let output = run_frame(&ctx, vec![HoveredFile::default()]);
        assert!(output.shapes.len() > 8);
        // 无路径信息时只给中性提示，不承诺创建压缩包。
        assert!(has_text(&output, TITLE_GENERIC));
        assert!(has_text(&output, MSG_GENERIC_HINT));
        assert!(!has_text(&output, TITLE_PACK));

        // 混合批次里有条目缺少路径：整批拒绝，不猜类型。
        let scratch = Scratch::new();
        let zip = scratch.file("one.zip");
        let partial = run_frame(&ctx, vec![hovered(&zip), HoveredFile::default()]);
        assert!(has_text(&partial, "无法获取本地路径"));
        assert!(!has_text(&partial, "松开以打开 ZIP"));
    }

    #[test]
    fn overlay_marks_unsupported_archive() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();
        let path = scratch.file("backup.ace");
        let output = run_frame(&ctx, vec![hovered(&path)]);
        assert!(has_text(&output, "无法接收此文件"));
        assert!(has_text(&output, "仅支持 ZIP、7Z、RAR"));
    }

    #[test]
    fn overlay_shows_busy_state_before_classifying() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();
        let zip = scratch.file("one.zip");
        let output = run_frame_with(&ctx, vec![hovered(&zip)], true);
        assert!(has_text(&output, "正在处理，请稍候"));
        assert!(!has_text(&output, "松开以打开 ZIP"));
    }

    #[test]
    fn rar_continuation_single_opens_first_volume() {
        let scratch = Scratch::new();
        let first = scratch.file("备份.part1.rar");
        let second = scratch.file("备份.part2.rar");
        assert_eq!(
            classify(std::slice::from_ref(&second), false),
            Action::Open(first.clone())
        );

        let padded = scratch.file("相册.part01.rar");
        let padded_later = scratch.file("相册.part07.rar");
        assert_eq!(
            classify(std::slice::from_ref(&padded_later), false),
            Action::Open(padded)
        );
    }

    #[test]
    fn rar_continuation_without_first_volume_is_rejected() {
        let scratch = Scratch::new();
        let second = scratch.file("lost.part2.rar");
        let reason = reject_reason(classify(std::slice::from_ref(&second), false));
        assert!(reason.contains("续卷"), "{reason}");
        assert!(reason.contains("首卷"), "{reason}");
        assert!(reason.contains("lost.part1.rar"), "{reason}");

        let padded = scratch.file("lost2.part03.rar");
        let reason = reject_reason(classify(std::slice::from_ref(&padded), false));
        assert!(reason.contains("lost2.part01.rar"), "{reason}");
    }

    #[test]
    fn numeric_split_continuation_opens_first_volume() {
        let scratch = Scratch::new();
        for (first_name, later_name) in [
            ("movie.7z.001", "movie.7z.002"),
            ("movie.7z.001", "movie.7z.010"),
            ("photos.zip.001", "photos.zip.003"),
            ("photos.ZIP.001", "photos.ZIP.002"),
        ] {
            let first = scratch.file(first_name);
            let later = scratch.file(later_name);
            assert_eq!(
                classify(std::slice::from_ref(&later), false),
                Action::Open(first.clone()),
                "{later_name} 应指回 {first_name}"
            );
        }
    }

    #[test]
    fn split_zip_part_volume_opens_zip_tail() {
        let scratch = Scratch::new();
        // .z01 首卷直接映射到 .zip。
        let zip = scratch.file("backup.zip");
        let first = scratch.file("backup.z01");
        assert_eq!(
            classify(std::slice::from_ref(&first), false),
            Action::Open(zip.clone())
        );

        // .z02 续卷同样映射到 .zip。
        let second = scratch.file("backup.z02");
        assert_eq!(
            classify(std::slice::from_ref(&second), false),
            Action::Open(zip)
        );
    }

    #[test]
    fn split_zip_part_volume_without_zip_tail_is_rejected() {
        let scratch = Scratch::new();
        let later = scratch.file("missing.z02");
        let reason = reject_reason(classify(std::slice::from_ref(&later), false));
        assert!(reason.contains("首卷"), "{reason}");
        assert!(reason.contains("missing.zip"), "{reason}");
    }

    #[test]
    fn numeric_split_continuation_without_first_volume_is_rejected() {
        let scratch = Scratch::new();
        let later = scratch.file("missing.7z.002");
        let reason = reject_reason(classify(std::slice::from_ref(&later), false));
        assert!(reason.contains("首卷"), "{reason}");
        assert!(reason.contains("missing.7z.001"), "{reason}");
    }

    #[test]
    fn first_volumes_still_open_themselves() {
        let scratch = Scratch::new();
        for name in [
            "set.part1.rar",
            "set.part01.rar",
            "clip.7z.001",
            "clip.zip.001",
        ] {
            let path = scratch.file(name);
            assert_eq!(
                classify(std::slice::from_ref(&path), false),
                Action::Open(path.clone()),
                "{name}"
            );
        }
    }

    #[test]
    fn non_rar_r00_is_not_swallowed_as_a_volume() {
        let scratch = Scratch::new();
        let plain = scratch.file("notes.r00");
        assert_eq!(
            classify(std::slice::from_ref(&plain), false),
            Action::Pack(plain.clone()),
            "普通 .r00 仍是普通文件，不能按文件名当成 RAR 续卷"
        );

        let archive = scratch.file("backup.zip");
        assert_eq!(
            classify(&[plain.clone(), archive.clone()], false),
            Action::Mixed(vec![plain, archive]),
            "普通 .r00 与归档混合时也不能被静默丢弃"
        );
    }

    #[test]
    fn rar_like_r00_without_first_volume_reports_a_real_error() {
        let scratch = Scratch::new();
        let later = scratch.root.join("lost.r00");
        let mut bytes = [0_u8; 64];
        bytes[..7].copy_from_slice(b"Rar!\x1a\x07\x00");
        std::fs::write(&later, bytes).unwrap();
        let reason = reject_reason(classify(std::slice::from_ref(&later), false));
        assert!(reason.contains("旧式 RAR"), "{reason}");
        assert!(reason.contains("lost.rar"), "{reason}");
    }

    /// 真实旧式 RAR 样本：首卷 + `.r00`…`.r05`，总长 10000 × 6 + 623。
    ///
    /// 原件只读取、复制到临时目录，绝不执行压缩包内的任何文件。
    #[test]
    #[ignore = "需 NEWZIP_V10_FIXTURES 中的真实 Rar2.multi.rar/.r00..r05 样本"]
    fn real_legacy_rar_volumes_dedupe_and_missing_volume_errors() {
        let Some(fixtures) = std::env::var_os("NEWZIP_V10_FIXTURES") else {
            eprintln!("跳过：未设置 NEWZIP_V10_FIXTURES");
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
        let mut paths = Vec::with_capacity(names.len());
        let mut total = 0_u64;
        for name in names {
            let path = fixtures.join(name);
            assert!(path.is_file(), "缺少真实样本 {}", path.display());
            total += std::fs::metadata(&path).unwrap().len();
            paths.push(path);
        }
        assert_eq!(total, 10_000 * 6 + 623, "真实样本总长不符");
        let first = paths[0].clone();

        // 首卷与全部续卷乱序拖入：同组只保留首卷一次。
        let dragged = [
            paths[4].clone(),
            paths[2].clone(),
            first.clone(),
            paths[6].clone(),
            paths[1].clone(),
            paths[5].clone(),
            paths[3].clone(),
        ];
        assert_eq!(
            classify(&dragged, false),
            Action::ExtractMany(vec![first.clone()])
        );

        // 单独拖入续卷：定位到同一首卷。
        assert_eq!(
            classify(std::slice::from_ref(&paths[3]), false),
            Action::Open(first.clone())
        );

        // 续卷与其它归档同时拖入：同组去重，其它归档不丢失。
        let scratch = Scratch::new();
        let other = scratch.file("other.zip");
        let mut mixed = dragged.to_vec();
        mixed.push(other.clone());
        assert_eq!(
            classify(&mixed, false),
            Action::ExtractMany(vec![first.clone(), other])
        );

        // 缺卷：临时副本删掉 .r02，必须报错而不是只处理剩余卷。
        let work = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::copy(fixtures.join(name), work.path().join(name)).unwrap();
        }
        let copy_first = work.path().join(names[0]);
        let copy_r00 = work.path().join(names[1]);
        let note = work.path().join("note.txt");
        std::fs::write(&note, b"plain").unwrap();
        // 首卷 + 续卷 + 普通文件：要求只拖首卷，不能静默丢掉普通文件或续卷。
        let reason = reject_reason(classify(
            &[copy_first.clone(), copy_r00.clone(), note],
            false,
        ));
        assert!(reason.contains("首卷"), "{reason}");

        std::fs::remove_file(work.path().join("Rar2.multi.r02")).unwrap();
        let reason = reject_reason(classify(std::slice::from_ref(&copy_r00), false));
        assert!(reason.contains("旧式 RAR"), "{reason}");
        assert!(reason.contains("Rar2.multi.rar"), "{reason}");
        assert!(copy_first.is_file(), "缺卷报错时不得删除或改写首卷");
    }

    #[test]
    fn plain_numeric_suffixes_and_directories_are_not_volumes() {
        let scratch = Scratch::new();
        // 有 .001 邻居的普通 .002 文件仍是普通文件：只有 .7z/.zip 分卷才归并。
        let _neighbour = scratch.file("archive.001");
        let plain = scratch.file("archive.002");
        assert_eq!(
            classify(std::slice::from_ref(&plain), false),
            Action::Pack(plain.clone())
        );

        let report = scratch.file("report.002");
        assert_eq!(
            classify(std::slice::from_ref(&report), false),
            Action::Pack(report.clone())
        );

        for name in ["folder.part2.rar", "folder.7z.002"] {
            let dir = scratch.dir(name);
            assert_eq!(
                classify(std::slice::from_ref(&dir), false),
                Action::Pack(dir.clone()),
                "{name}"
            );
        }
    }

    #[test]
    fn same_volume_group_opens_first_volume_once() {
        let scratch = Scratch::new();
        let first = scratch.file("set.part1.rar");
        let second = scratch.file("set.part2.rar");
        let third = scratch.file("set.part3.rar");
        assert_eq!(
            classify(&[second, first.clone(), third], false),
            Action::ExtractMany(vec![first])
        );
    }

    #[test]
    fn several_volume_groups_keep_drag_order() {
        let scratch = Scratch::new();
        let a_first = scratch.file("alpha.part1.rar");
        let a_second = scratch.file("alpha.part2.rar");
        let b_first = scratch.file("beta.7z.001");
        let b_second = scratch.file("beta.7z.002");
        assert_eq!(
            classify(
                &[a_second, b_second, a_first.clone(), b_first.clone()],
                false
            ),
            Action::ExtractMany(vec![a_first, b_first])
        );
    }

    #[test]
    fn batch_with_missing_first_volume_is_rejected() {
        let scratch = Scratch::new();
        let a_later = scratch.file("alpha.part3.rar");
        let b_first = scratch.file("beta.part1.rar");
        let c_later = scratch.file("gamma.zip.005");
        let reason = reject_reason(classify(&[a_later, b_first, c_later], false));
        assert!(reason.contains("2 组"), "{reason}");
        assert!(reason.contains("首卷"), "{reason}");
        assert!(reason.contains("alpha.part1.rar"), "{reason}");
    }

    #[test]
    fn mixed_batch_keeps_every_dragged_item_without_adding_volumes() {
        let scratch = Scratch::new();
        let first = scratch.file("set.part1.rar");
        // 未拖入的续卷不能被自动加入混合打包。
        let _second = scratch.file("set.part2.rar");
        let plain = scratch.file("report.txt");
        assert_eq!(
            classify(&[first.clone(), plain.clone()], false),
            Action::Mixed(vec![first, plain])
        );

        let z_first = scratch.file("clip.zip.001");
        let _z_second = scratch.file("clip.zip.002");
        let note = scratch.file("note.md");
        assert_eq!(
            classify(&[note.clone(), z_first.clone()], false),
            Action::Mixed(vec![note, z_first])
        );
    }

    #[test]
    fn continuation_in_mixed_batch_asks_for_first_volumes_only() {
        let scratch = Scratch::new();
        let first = scratch.file("set.part1.rar");
        let second = scratch.file("set.part2.rar");
        let plain = scratch.file("report.txt");
        let reason = reject_reason(classify(&[first, second, plain], false));
        assert!(reason.contains("首卷"), "{reason}");
        assert!(reason.contains("set.part1.rar"), "{reason}");
        assert!(reason.contains("set.part2.rar"), "{reason}");
    }

    #[test]
    fn mixed_batch_with_undragged_first_volume_is_not_silently_merged() {
        let scratch = Scratch::new();
        let _first = scratch.file("set.part1.rar");
        let second = scratch.file("set.part2.rar");
        let plain = scratch.file("report.txt");
        let reason = reject_reason(classify(&[second, plain], false));
        assert!(reason.contains("首卷"), "{reason}");
        assert!(reason.contains("set.part1.rar"), "{reason}");
    }

    #[test]
    fn missing_input_wins_over_volume_resolution() {
        let scratch = Scratch::new();
        let _first = scratch.file("set.part1.rar");
        let second = scratch.file("set.part2.rar");
        let ghost = scratch.missing("gone.txt");
        let reason = reject_reason(classify(&[second, ghost], false));
        assert!(reason.contains("找不到"), "{reason}");
        assert!(reason.contains("gone.txt"), "{reason}");
        assert!(!reason.contains("首卷"), "{reason}");

        // 续卷本身缺失时也先报缺失，而不是先引导到首卷。
        let ghost_volume = scratch.missing("lost.part2.rar");
        let reason = reject_reason(classify(std::slice::from_ref(&ghost_volume), false));
        assert!(reason.contains("找不到"), "{reason}");
        assert!(reason.contains("lost.part2.rar"), "{reason}");
        assert!(!reason.contains("首卷"), "{reason}");
    }

    #[test]
    fn overlay_shows_first_volume_for_continuation() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();
        let first = scratch.file("backup.part1.rar");
        let second = scratch.file("backup.part2.rar");
        let output = run_frame(&ctx, vec![hovered(&second)]);
        assert!(has_text(&output, "松开以打开 RAR"));
        assert!(has_text(&output, "backup.part1.rar"));
        assert!(!has_text(&output, "backup.part2.rar"));

        let grouped = run_frame(&ctx, vec![hovered(&second), hovered(&first)]);
        assert!(has_text(&grouped, "松开以打开 RAR"));
        assert!(has_text(&grouped, "backup.part1.rar"));
    }

    #[test]
    fn overlay_rejects_continuation_without_first_volume() {
        let scratch = Scratch::new();
        let ctx = egui::Context::default();
        let second = scratch.file("lost.part2.rar");
        let output = run_frame(&ctx, vec![hovered(&second)]);
        assert!(has_text(&output, "无法接收此文件"));
        assert!(has_text(&output, "首卷"));
    }
}
