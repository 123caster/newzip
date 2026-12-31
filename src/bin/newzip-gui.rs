#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "desktop/actions.rs"]
mod actions;
#[path = "desktop/art.rs"]
mod art;
#[path = "desktop/browser.rs"]
mod browser;
#[path = "desktop/cache.rs"]
mod cache;
#[path = "desktop/chrome.rs"]
mod chrome;
#[path = "desktop/dropzone.rs"]
mod dropzone;
#[path = "desktop/extras.rs"]
mod extras;
#[path = "desktop/forms.rs"]
mod forms;
#[path = "desktop/games.rs"]
mod games;
#[path = "desktop/history.rs"]
mod history;
#[path = "desktop/home.rs"]
mod home;
#[path = "desktop/input_picker.rs"]
mod input_picker;
#[allow(dead_code)]
#[path = "desktop/integration.rs"]
mod integration;
#[path = "desktop/jobs.rs"]
mod jobs;
#[path = "desktop/merge.rs"]
mod merge;
#[path = "desktop/more.rs"]
mod more;
/// 原生文件/文件夹选择支持模块：非模态启动，选择结果在之后的帧里取回。
#[allow(dead_code)]
#[path = "desktop/native_pick.rs"]
mod native_pick;
#[path = "desktop/options.rs"]
mod options;
#[path = "desktop/presets.rs"]
mod presets;
#[path = "desktop/settings.rs"]
mod settings;
#[path = "desktop/space.rs"]
mod space;
#[path = "desktop/theme.rs"]
mod theme;
#[path = "desktop/viewer.rs"]
mod viewer;
/// AVIF 预览：借用系统 WIC 解码器，避免把 dav1d 打进安装包。
#[path = "desktop/wic.rs"]
mod wic;

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Label,
    Layout, Margin, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use zeroize::Zeroizing;

// 文件对话框由发起操作的窗口拥有。只在当前 UI 回调内保留原生句柄，
// 退出回调时恢复先前的模板，避免跨窗口或跨线程复用。
thread_local! {
    static DIALOG_OWNER: std::cell::RefCell<Option<rfd::FileDialog>> = const { std::cell::RefCell::new(None) };
}

fn with_dialog_owner(
    owner: &(impl raw_window_handle::HasWindowHandle + raw_window_handle::HasDisplayHandle),
    render: impl FnOnce(),
) {
    struct Restore(Option<rfd::FileDialog>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DIALOG_OWNER.replace(self.0.take());
        }
    }
    let _restore = Restore(DIALOG_OWNER.replace(Some(rfd::FileDialog::new().set_parent(owner))));
    render();
}

fn file_dialog() -> rfd::FileDialog {
    DIALOG_OWNER.with_borrow(|template| template.clone().unwrap_or_default())
}

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);
const ERROR: Color32 = Color32::from_rgb(0xD9, 0x3A, 0x4E);
const STATUS_BG: Color32 = Color32::from_rgb(0xF7, 0xF9, 0xFB);
const STATUS_H: f32 = 28.0;
const APP_TITLE: &str = concat!("NewZip ", env!("CARGO_PKG_VERSION"));

/// 主界面手绘配色：浅色沿用上面的原始常量（外观与历史版本逐像素一致），
/// 深色改取 [`theme::Palette::current`] 的语义槽位，因此首页、主窗口底、
/// 状态栏与弹窗在暗色下同步换色并保持文字可读，绝不留下白底浅字的死角。
#[derive(Clone, Copy, Debug)]
struct Skin {
    /// 页面 / 面板底。
    page: Color32,
    /// 卡片、弹窗底。
    card: Color32,
    /// 状态栏底。
    bar: Color32,
    /// 边框与分隔线。
    hairline: Color32,
    /// 主文本。
    ink: Color32,
    /// 次级文本。
    muted: Color32,
    /// 强调色（主按钮底）。
    accent: Color32,
    /// 强调色之上的文字。
    on_accent: Color32,
    /// 错误文本。
    error: Color32,
    /// 成功文本。
    ok: Color32,
    /// 模态遮罩。
    scrim: Color32,
}

impl Skin {
    fn current(ctx: &egui::Context) -> Self {
        let p = theme::Palette::current(ctx);
        if p.dark {
            Self {
                page: p.bg,
                card: p.panel,
                bar: p.panel,
                hairline: p.border,
                ink: p.text,
                muted: p.text_muted,
                accent: p.accent,
                on_accent: p.on_accent,
                error: p.error,
                ok: p.success,
                scrim: p.scrim,
            }
        } else {
            Self {
                page: WHITE,
                card: WHITE,
                bar: STATUS_BG,
                hairline: BORDER,
                ink: NAVY,
                muted: MUTED,
                accent: BLUE,
                on_accent: WHITE,
                error: ERROR,
                ok: TEAL,
                scrim: Color32::from_rgba_unmultiplied(5, 15, 28, 150),
            }
        }
    }
}

/// 「打开压缩包」对话框与空态展示的支持范围。
const OPEN_EXTENSIONS: &[&str] = &[
    "zip", "zipx", "7z", "rar", "tar", "gz", "gzip", "tgz", "bz2", "bzip2", "tbz", "tbz2", "xz",
    "txz", "001", "cab", "iso", "udf", "jar", "apk", "war", "lzh", "lha",
];

/// 「打开压缩包」过滤器使用的扩展名：首卷与常见旧式 RAR 续卷
/// （`.r00`…`.r99`，编号进位后的 `.s00`…`.s99`）。
///
/// 仅扩展文件选择对话框的可选项，绝不写入注册表、不注册系统关联；真正能否
/// 打开仍由库的严格预检决定。
fn open_filter_extensions() -> Vec<String> {
    let mut extensions: Vec<String> = OPEN_EXTENSIONS
        .iter()
        .map(|extension| (*extension).to_owned())
        .collect();
    for letter in ['r', 's'] {
        for number in 0..=99 {
            extensions.push(format!("{letter}{number:02}"));
        }
    }
    extensions
}

/// ZIP 型自解压包（.exe）的**只读**入口：与压缩包共用浏览/解压，但绝不执行。
const SFX_FILTER_LABEL: &str = "ZIP 自解压包 (仅浏览)";
const SFX_EXTENSIONS: &[&str] = &["exe"];
/// 自解压包的 EOCD 一定在文件尾部；22 字节记录加最多 65535 字节注释，128 KiB 足够。
const ZIP_TAIL_SCAN: u64 = 128 * 1024;
const EOCD_SIGNATURE: [u8; 4] = *b"PK\x05\x06";
const ZIP_HEAD_SIGNATURE: [u8; 4] = *b"PK\x03\x04";

/// 注册的压缩命令开关，必须与 `integration` 写入注册表的值完全一致。
const PACK_SWITCH: &str = integration::PACK_SWITCH;
/// 注册的解压命令开关，必须与 `integration` 写入注册表的值完全一致。
const EXTRACT_SWITCH: &str = integration::EXTRACT_SWITCH;
/// 注册的「解压到此处」开关，只用于预填解压面板。
const EXTRACT_HERE_SWITCH: &str = integration::EXTRACT_HERE_SWITCH;
/// 注册的「解压到同名文件夹」开关，只用于登记解压草稿。
const EXTRACT_NAMED_SWITCH: &str = integration::EXTRACT_NAMED_SWITCH;
/// 注册的「添加到已有 ZIP…」开关，先选目标 ZIP 再确认。
const APPEND_ZIP_SWITCH: &str = integration::APPEND_ZIP_SWITCH;
/// 注册的「按预设压缩…」开关，后面必须再跟一个 1 起的预设编号。
const PRESET_SWITCH: &str = integration::PRESET_SWITCH;
/// 启动参数不是合法绝对路径时的统一说明。
const INVALID_PATH_HINT: &str = "只接受一个绝对路径；相对路径、开关参数与多个路径都会被拒绝";
/// 压缩请求只登记草稿，绝不自动开始。
const PACK_STARTUP_HINT: &str =
    "已收到压缩请求：请选择压缩包保存位置并确认后才会开始，不会自动执行任何操作。";
/// 解压请求只登记草稿，绝不删除原包。
const EXTRACT_STARTUP_HINT: &str =
    "已收到解压请求：请选择解压的父文件夹并确认后才会开始，不会删除原压缩包。";
/// 「解压到此处」只在解压面板里预填目标目录，仍需用户确认。
const EXTRACT_HERE_STARTUP_HINT: &str =
    "已收到解压到此处的请求：下面已预填压缩包所在目录，确认后才会开始，不会删除原压缩包。";
/// 「解压到同名文件夹」只登记解压草稿并预填父目录，仍需用户确认。
const EXTRACT_NAMED_STARTUP_HINT: &str =
    "已收到解压到同名文件夹的请求：已登记解压草稿并预填父目录，确认后才会开始，不会删除原压缩包。";
/// 追加请求只打开 ZIP 选择器，成功加载并确认后才修改。
const APPEND_STARTUP_HINT: &str =
    "已收到添加请求：请选择要添加到的 ZIP 压缩包，成功加载并确认后才会修改。";
/// 追加目标选择取消后的说明。
const APPEND_CANCELLED: &str = "已取消添加，未修改任何压缩包";
/// 选择的目标 ZIP 不是可追加的普通 .zip。
const APPEND_TARGET_HINT: &str =
    "只能添加到普通单卷 .zip 压缩包；加密包、传统分卷与改名容器不可追加";
/// 按预设压缩：只登记带该方案参数的草稿，绝不自动开始。
const PRESET_STARTUP_HINT: &str =
    "已收到按预设压缩的请求：已按方案预填压缩参数，仍需选择保存位置并确认后才会开始。";
/// 预设编号在本地预设文件里不存在（多半是删掉方案后没重新登记菜单）。
const PRESET_MISSING_HINT: &str =
    "该预设编号在本机预设里不存在，请先在设置中心重新保存预设并登记菜单";

/// 启动参数解析结果：纯数据，不接触注册表、不创建进程、不启动任何外部程序。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Startup {
    /// 没有参数：正常打开空窗口。
    Empty,
    /// 资源管理器双击或「打开方式」：沿用原有入口，读取并列出压缩包。
    Open(PathBuf),
    /// 右键「使用 NewZip 压缩…」：只登记压缩草稿，等用户选保存位置并确认。
    Pack(PathBuf),
    /// 右键「使用 NewZip 解压…」：只登记解压草稿，等用户选父文件夹并确认。
    Extract(PathBuf),
    /// 右键「使用 NewZip 解压到此处」：打开解压面板并预填压缩包所在目录。
    ExtractHere(PathBuf),
    /// 右键「解压到同名文件夹」：登记解压草稿并默认父目录，仍需用户确认。
    ExtractNamed(PathBuf),
    /// 右键「添加到已有 ZIP…」：先选目标 ZIP，成功加载后才进入追加确认。
    AppendZip(PathBuf),
    /// 右键「使用预设 N 压缩…」：只登记带该方案参数的压缩草稿，仍需用户确认。
    ///
    /// 只携带编号（不携带方案内容）；编号在主程序里对照本地预设文件校验。
    PackPreset(u32, PathBuf),
    /// 参数不合规：只显示说明，不做任何文件操作。
    Invalid(String),
}

/// 严格解析启动参数（传入项已去掉程序自身路径）。
///
/// 只接受：无参数；一个指向文件的绝对路径（原有打开入口）；`--pack` / `--extract` /
/// `--extract-here` / `--extract-named` / `--append-zip` 后跟恰好一个绝对路径；
/// 以及 `--pack-preset <编号> <路径>` 这一三段形式。
/// 其他组合一律返回 [`Startup::Invalid`]，绝不猜测、不丢弃多余参数，也不执行目标程序。
fn route_args<I>(args: I) -> Startup
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    match args.as_slice() {
        [] => Startup::Empty,
        [single] => route_single(single),
        [switch, target] => route_switch(switch, target),
        [switch, number, target] => route_preset(switch, number, target),
        _ => Startup::Invalid("只接受一个开关和一个绝对路径，多余参数已拒绝".to_owned()),
    }
}

/// `--pack-preset <编号> <路径>`：编号必须是 1..=8 的十进制数，路径按压缩输入校验。
fn route_preset(switch: &OsStr, number: &OsStr, target: &OsStr) -> Startup {
    if switch != OsStr::new(PRESET_SWITCH) {
        return Startup::Invalid(format!("未知参数：{}", switch.to_string_lossy()));
    }
    // 只接受最短的十进制写法：`+1`、`01`、`0x1`、负数与空串都拒绝。
    let Some(text) = number.to_str() else {
        return Startup::Invalid("预设编号必须是十进制数字".to_owned());
    };
    let parsed = text.parse::<u32>();
    let Ok(value) = parsed else {
        return Startup::Invalid("预设编号必须是十进制数字".to_owned());
    };
    if text != value.to_string() {
        return Startup::Invalid("预设编号必须是十进制数字".to_owned());
    }
    if let Err(message) = integration::validate_preset_number(value) {
        return Startup::Invalid(message);
    }
    match strict_input(target) {
        Ok(path) => Startup::PackPreset(value, path),
        Err(message) => Startup::Invalid(message),
    }
}

/// 已知开关缺少路径时的说明；未知开关返回 None。
fn missing_target_hint(switch: &str) -> Option<String> {
    let name = match switch {
        PACK_SWITCH => "要压缩的路径",
        EXTRACT_SWITCH => "要解压的路径",
        EXTRACT_HERE_SWITCH => "要解压到此处压缩包的路径",
        EXTRACT_NAMED_SWITCH => "要解压到同名文件夹的压缩包路径",
        APPEND_ZIP_SWITCH => "要添加到已有 ZIP 的路径",
        PRESET_SWITCH => "按预设压缩的路径（格式为 --pack-preset <编号> <路径>）",
        _ => return None,
    };
    Some(format!("{switch} 缺少{name}"))
}

/// 单个参数：既可能是旧入口的压缩包路径，也可能是一个缺少路径的开关。
fn route_single(arg: &OsStr) -> Startup {
    if let Some(text) = arg.to_str()
        && let Some(hint) = missing_target_hint(text)
    {
        return Startup::Invalid(hint);
    }
    match strict_path(arg) {
        Some(path) if path.is_file() => Startup::Open(path),
        Some(path) => Startup::Invalid(format!("{} 不是文件", path.display())),
        None => Startup::Invalid(INVALID_PATH_HINT.to_owned()),
    }
}

/// 开关 + 路径：只认注册时写入的开关，其余一律拒绝。
fn route_switch(switch: &OsStr, target: &OsStr) -> Startup {
    let Some(name) = switch.to_str() else {
        return Startup::Invalid(format!("未知参数：{}", switch.to_string_lossy()));
    };
    match name {
        PACK_SWITCH => route_target(target, Startup::Pack),
        EXTRACT_SWITCH => route_archive_target(target, Startup::Extract),
        EXTRACT_HERE_SWITCH => route_archive_target(target, Startup::ExtractHere),
        EXTRACT_NAMED_SWITCH => route_archive_target(target, Startup::ExtractNamed),
        APPEND_ZIP_SWITCH => route_target(target, Startup::AppendZip),
        // 两段形式缺少编号：明确说明正确格式，绝不把路径当成编号。
        PRESET_SWITCH => Startup::Invalid(format!(
            "{PRESET_SWITCH} 需要预设编号：格式为 {PRESET_SWITCH} <编号> <路径>"
        )),
        _ => Startup::Invalid(format!("未知参数：{}", switch.to_string_lossy())),
    }
}

/// 已确认的开关加目标路径：路径不合规时只报告原因，不进入任何文件操作。
fn route_target(target: &OsStr, route: fn(PathBuf) -> Startup) -> Startup {
    match strict_input(target) {
        Ok(path) => route(path),
        Err(message) => Startup::Invalid(message),
    }
}

/// 解压类开关：目标必须是受支持的压缩包文件。
fn route_archive_target(target: &OsStr, route: fn(PathBuf) -> Startup) -> Startup {
    match strict_archive(target) {
        Ok(path) => route(path),
        Err(message) => Startup::Invalid(message),
    }
}

/// 严格解析单个路径参数：必须是非空绝对路径，且不是开关样式、盘符根或含 `.`/`..`。
fn strict_path(arg: &OsStr) -> Option<PathBuf> {
    if arg.is_empty() {
        return None;
    }
    // 开关样式的参数（例如重复传入 `--pack`）绝不能当成路径。
    if arg.to_str().is_some_and(|text| text.starts_with('-')) {
        return None;
    }
    let path = PathBuf::from(arg);
    if !path.is_absolute() || path.file_name().is_none() {
        return None;
    }
    if path
        .components()
        .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return None;
    }
    Some(path)
}

/// `--pack` 的目标：必须是存在的普通文件或文件夹（只跟随链接做只读检查）。
fn strict_input(arg: &OsStr) -> Result<PathBuf, String> {
    let path = strict_path(arg).ok_or_else(|| INVALID_PATH_HINT.to_owned())?;
    let Ok(metadata) = std::fs::metadata(&path) else {
        return Err(format!("找不到 {}，未压缩任何内容", path.display()));
    };
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(format!("{} 不是普通文件或文件夹", path.display()));
    }
    Ok(path)
}

/// `--extract` 的目标：必须是受支持的压缩包文件，绝不接受文件夹或未知扩展名。
fn strict_archive(arg: &OsStr) -> Result<PathBuf, String> {
    let path = strict_path(arg).ok_or_else(|| INVALID_PATH_HINT.to_owned())?;
    if !path.is_file() {
        return Err(format!("{} 不是文件，无法解压", path.display()));
    }
    if !dropzone::is_archive(&path) {
        return Err(format!(
            "{} 不是 NewZip 支持的压缩包扩展名，已拒绝解压",
            path.display()
        ));
    }
    Ok(path)
}

/// 拖入普通项目且已打开可编辑 ZIP 时的三选一结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppendChoice {
    /// 追加到当前包内目录，随后仍由 `actions::paste` 二次确认。
    Append,
    /// 沿用原有打包流程，另建 ZIP。
    Pack,
    /// 放弃本次拖入，不修改任何压缩包。
    Cancel,
}

/// 已打开归档的物理占用：打开成功时计算一次并缓存，之后每帧只读缓存，绝不
/// 遍历目录或重复扫卷。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Footprint {
    /// 汇总后的物理文件总字节数（多卷为各卷合计）。
    bytes: u64,
    /// 组成该归档的卷数；单个文件为 1。
    volumes: usize,
}

impl Footprint {
    /// 打开成功后只测量一次；失败返回 `None`，界面显示「未知」而不是旧值。
    fn measure(path: &Path) -> Option<Self> {
        newzip::archive_footprint(path)
            .ok()
            .map(|(bytes, volumes)| Self { bytes, volumes })
    }

    /// 状态栏片段：单卷沿用原样只显示大小，多卷额外标注卷数。
    fn status(self) -> String {
        if self.volumes > 1 {
            format!("{} 卷 · {}", self.volumes, human_size(self.bytes))
        } else {
            human_size(self.bytes)
        }
    }

    /// 属性页的「文件大小」行：单卷沿用原样，多卷标注卷数与合计字节。
    fn size_line(self) -> String {
        if self.volumes > 1 {
            format!(
                "文件大小：{}（{} 卷合计）",
                human_size(self.bytes),
                self.volumes
            )
        } else {
            format!("文件大小：{}", human_size(self.bytes))
        }
    }
}

enum Msg {
    /// 成功列出；路径随消息返回，只有在成功后才切换当前压缩包。
    Listed(PathBuf, Vec<newzip::Entry>),
    /// 代码页切换结果：只替换条目并重置浏览状态，不改变当前压缩包。
    Recoded(PathBuf, Vec<newzip::Entry>, u32),
    /// 读取失败且原因与密码有关：保留原压缩包，弹出密码模态等待重试。
    NeedPassword(PathBuf, String),
    /// 后台任务的文件级进度 `(已完成文件数, 文件总数, 已处理字节数)`。
    ///
    /// 只更新弹窗，**不结束**忙碌状态；文件总数为 `0` 表示该格式由随包引擎
    /// 处理，界面按不确定进度显示。
    Progress(usize, usize, u64),
    /// 后台任务结束，结果必须由用户点「完成」确认后才会继续其它操作。
    Confirm {
        title: String,
        message: String,
        ok: bool,
    },
    Done(String),
    Failed(String),
    /// 嵌套层打开成功：发起时快照的当前层、打开后的新帧、条目列表，
    /// 以及本层使用的密码（仅内存）。处理时仍必须校验当前界面
    /// 没有被用户切换，避免把过期结果压栈。
    NestedOpened {
        source: NestedLayer,
        frame: newzip::nested::NestedFrame,
        entries: Vec<newzip::Entry>,
        password: Option<Zeroizing<String>>,
    },
}

/// 后台任务的实时进度，显示在任务弹窗里。
#[derive(Default)]
struct TaskProgress {
    files_done: usize,
    files_total: usize,
    bytes: u64,
}

/// 完成后等待用户确认的结果弹窗。
struct Confirm {
    title: String,
    message: String,
    ok: bool,
}

/// 把库的进度回调转成 [`Msg::Progress`] 事件。
///
/// 库在多个工作线程上并发回调，所以这里用 `Mutex` 保护节流器；回调本身不加锁
/// 发送，节流后每 100 毫秒最多一条事件。
struct ProgressReporter {
    tx: Sender<Msg>,
    throttle: Mutex<jobs::ProgressThrottle>,
}

impl ProgressReporter {
    fn new(tx: Sender<Msg>) -> Self {
        Self {
            tx,
            throttle: Mutex::new(jobs::ProgressThrottle::default()),
        }
    }

    fn report(&self, files_done: usize, files_total: usize, bytes: u64) {
        let mut guard = self
            .throttle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !guard.allow(files_done, files_total) {
            return;
        }
        drop(guard);
        let _ = self.tx.send(Msg::Progress(files_done, files_total, bytes));
    }
}

struct Prefs {
    recent: Vec<PathBuf>,
    status: bool,
    topmost: bool,
    codepage: u32,
    /// 「退出后保留最近记录」；默认关闭，关闭时磁盘上不留任何路径。
    keep_recent: bool,
    /// 最后一次手选的非默认合法代码页；仅用于菜单显示，点击才重读。
    last_codepage: Option<u32>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            recent: Vec::new(),
            status: true,
            topmost: false,
            codepage: 0,
            keep_recent: false,
            last_codepage: None,
        }
    }
}

/// 加密压缩包的密码模态。输入用 [`Zeroizing`] 保存，关闭或提交后立即清零。
struct PasswordPrompt {
    path: PathBuf,
    input: Zeroizing<String>,
    message: String,
    focus: bool,
}

impl PasswordPrompt {
    fn new(path: PathBuf, message: String) -> Self {
        Self {
            path,
            input: Zeroizing::new(String::new()),
            message,
            focus: true,
        }
    }
}

struct App {
    files: Vec<newzip::Entry>,
    archive: Option<PathBuf>,
    /// 嵌套浏览层栈：最外层在前，栈顶是当前临时层。为空表示普通单层浏览。
    /// 每层保存进入该层时的条目快照，返回时直接恢复，不重新读盘。
    /// 仅在 `load_nested` 成功后压栈；任何失败都保持原层不动。
    nested_stack: Vec<NestedLayer>,
    /// 最近一次成功嵌套浏览的密码（只保存在内存里，用于下一层重试；不写盘）。
    nested_password: Option<Zeroizing<String>>,
    /// 当前归档的物理占用；与 `archive` 同时切换，绝不留到新归档上。
    footprint: Option<Footprint>,
    browser: browser::Browser,
    home: home::Home,
    jobs: jobs::Jobs,
    viewer: viewer::Viewer,
    games: games::Games,
    extra: extras::Extra,
    more: more::More,
    /// 合并解压面板（「解压到此处」等入口共用）；打开期间阻止其它操作。
    merge: merge::Merge,
    /// 右键「添加到已有 ZIP…」带来的待追加项目：等第一帧再弹 ZIP 选择器，
    /// 避免在窗口创建前同步打开原生对话框；取消或失败后立即清空。
    append_request: Option<PathBuf>,
    /// 已选定追加目标、正在后台读取该 ZIP 时暂存的（目标，待追加项目）；只有后台
    /// 成功列出**同一个目标**（`Msg::Listed`）才会真正进入粘贴确认，失败、取消、
    /// 目标不匹配或需要密码都会清空，绝不写入任何归档。
    append_after_load: Option<(PathBuf, PathBuf)>,
    /// 拖入普通项目且当前已打开可编辑 ZIP 时的三选一：追加到当前目录 / 另建 ZIP / 取消。
    append_choice: Option<Vec<PathBuf>>,
    prefs: Prefs,
    /// 设置中心的长期偏好草稿；任务创建时只读取，不自动改动已登记的草稿。
    options: options::Options,
    /// 设置中心窗口状态（打开与否、当前分类、搜索词与未保存草稿）。
    settings: settings::Center,
    /// 下一次成功列出时使用的代码页（来自设置里的「文件名代码页」）；`None` 为默认。
    /// 只在 `load` 里装载一次，成功后立即取走，避免残留到后续的编辑刷新。
    pending_codepage: Option<u32>,
    /// 用户明确「退出」时置位：即使设置了「关闭窗口时最小化」也真退出。
    quitting: bool,
    password: Option<PasswordPrompt>,
    status: String,
    error: bool,
    busy: bool,
    task: String,
    /// 当前后台任务是否带进度弹窗（只有 [`App::spawn_tracked`] 会置位）。
    tracked: bool,
    /// 进度弹窗是否已被用户收起到右下角；任务结束后照样弹出确认框。
    task_folded: bool,
    progress: TaskProgress,
    /// 已结束、等待用户确认的任务结果。
    confirm: Option<Confirm>,
    /// 启动时后台缓存清理的回报；未释放任何内容时不会收到消息。
    cleanup_rx: Receiver<String>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        if let Ok(bytes) = std::fs::read("C:/Windows/Fonts/msyh.ttc") {
            let mut fonts = FontDefinitions::default();
            fonts
                .font_data
                .insert("msyh".to_owned(), FontData::from_owned(bytes).into());
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .push("msyh".to_owned());
            }
            cc.egui_ctx.set_fonts(fonts);
        }

        let mut visuals = egui::Visuals::light();
        visuals.panel_fill = WHITE;
        visuals.window_fill = WHITE;
        visuals.override_text_color = Some(NAVY);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
        cc.egui_ctx.set_visuals(visuals);
        cc.egui_ctx
            .style_mut(|s| s.spacing.item_spacing = Vec2::new(8.0, 6.0));
        // 上面的浅色只是首帧回退基线；紧跟的 theme::apply 会按偏好整体覆盖
        // （深色模式连同面板、菜单与文字一起换色）。

        // 长期偏好：读取失败或校验失败时一律回落到默认值，绝不带病运行。
        let options = options::Options::load();
        // 字体与配色以用户偏好为准；浅色常量只作为回退基线。
        theme::apply(&cc.egui_ctx, &options);

        let (tx, rx) = channel();
        // 启动清理：只在「临时明文清理」开启时到后台线程里做，首帧立刻可见，
        // 不读盘阻塞 UI；结果只作为状态栏说明，绝不弹窗、绝不删除无标记项。
        let cleanup_rx = start_cleanup(&options, &cc.egui_ctx);
        let mut app = App {
            files: Vec::new(),
            archive: None,
            nested_stack: Vec::new(),
            nested_password: None,
            footprint: None,
            browser: browser::Browser::default(),
            home: home::Home::default(),
            jobs: jobs::Jobs::default(),
            viewer: viewer::Viewer::default(),
            games: games::Games::default(),
            extra: extras::Extra::default(),
            more: more::More::default(),
            // 合并解压面板：默认关闭，只有右键「解压到此处」或菜单主动打开。
            merge: merge::Merge::default(),
            append_request: None,
            append_after_load: None,
            append_choice: None,
            prefs: Prefs::default(),
            options,
            settings: settings::Center::default(),
            pending_codepage: None,
            quitting: false,
            password: None,
            status: "就绪".to_owned(),
            error: false,
            busy: false,
            task: String::new(),
            tracked: false,
            task_folded: false,
            progress: TaskProgress::default(),
            confirm: None,
            cleanup_rx,
            tx,
            rx,
        };
        // 新建任务的默认参数只读取一次偏好；已有草稿不受影响。
        app.jobs.apply_options(&app.options);
        // 偏好由 more 模块持久化；必须先恢复，再处理命令行里的压缩包或注册命令。
        app.load_prefs();
        // 状态栏与「保留最近记录」沿用原有存储（Prefs），不进 Options。
        // 顶部文字菜单始终展开，不再有「启动显示首页」开关需要应用。
        // 最近记录与上次代码页：只读独立文件本身，绝不访问、不打开其中列出的路径。
        app.load_history();
        let startup = route_args(std::env::args_os().skip(1));
        with_dialog_owner(cc, || app.apply_startup(startup, &cc.egui_ctx));
        app
    }

    /// 仅供测试：不依赖 `CreationContext`，也不加载系统字体或处理启动参数。
    #[cfg(test)]
    fn headless() -> Self {
        let (tx, rx) = channel();
        // 测试环境不启动清理线程：留一个永不发送的通道，避免写盘。
        let (_cleanup_tx, cleanup_rx) = channel::<String>();
        App {
            files: Vec::new(),
            archive: None,
            nested_stack: Vec::new(),
            nested_password: None,
            footprint: None,
            browser: browser::Browser::default(),
            home: home::Home::default(),
            jobs: jobs::Jobs::default(),
            viewer: viewer::Viewer::default(),
            games: games::Games::default(),
            extra: extras::Extra::default(),
            more: more::More::default(),
            // 合并解压面板：默认关闭，只有右键「解压到此处」或菜单主动打开。
            merge: merge::Merge::default(),
            append_request: None,
            append_after_load: None,
            append_choice: None,
            prefs: Prefs::default(),
            options: options::Options::default(),
            settings: settings::Center::default(),
            pending_codepage: None,
            quitting: false,
            password: None,
            status: "就绪".to_owned(),
            error: false,
            busy: false,
            task: String::new(),
            tracked: false,
            task_folded: false,
            progress: TaskProgress::default(),
            confirm: None,
            cleanup_rx,
            tx,
            rx,
        }
    }

    /// 把启动参数落到对应入口：只登记草稿或读取列表，
    /// 不启动后台任务、不弹系统对话框、不传递删除开关、不执行任何目标程序。
    fn apply_startup(&mut self, startup: Startup, ctx: &egui::Context) {
        match startup {
            Startup::Empty => {}
            // 原有打开路径入口保持不变：单个文件参数照旧只读取并列出条目。
            Startup::Open(path) => self.load(path, ctx),
            Startup::Pack(path) => {
                self.error = false;
                // 右键 `--pack` 没有指明格式：走与首页/Ctrl+N 相同的全局默认值分流。
                let label = self.pack_with_defaults(ctx, vec![path]);
                self.status = match label {
                    Some(label) => format!("{PACK_STARTUP_HINT}（本次按默认格式 {label}）"),
                    None => PACK_STARTUP_HINT.to_owned(),
                };
                ctx.request_repaint();
            }
            Startup::Extract(path) => {
                self.error = false;
                self.status = EXTRACT_STARTUP_HINT.to_owned();
                // 只登记草稿；父文件夹、同名策略与是否删除原包都由用户自己选择。
                self.jobs.extract(vec![path]);
                ctx.request_repaint();
            }
            Startup::ExtractHere(path) => {
                self.error = false;
                self.status = EXTRACT_HERE_STARTUP_HINT.to_owned();
                // 合并解压面板预填压缩包所在目录；仍在面板里等用户确认后才开始。
                let parent = path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.clone());
                self.merge.open_with_options(path, parent, &self.options);
                ctx.request_repaint();
            }
            Startup::ExtractNamed(path) => {
                self.error = false;
                self.status = EXTRACT_NAMED_STARTUP_HINT.to_owned();
                // 只登记草稿；父目录由 jobs 默认设为压缩包所在目录，仍需用户确认。
                self.jobs.extract_named(path);
                ctx.request_repaint();
            }
            Startup::AppendZip(path) => {
                self.error = false;
                self.status = APPEND_STARTUP_HINT.to_owned();
                // 只登记待追加请求；真正的 ZIP 选择器在第一帧界面里打开，
                // 取消、目标不合格或加载失败都会立即清空，绝不修改任何归档。
                self.append_request = Some(path);
                ctx.request_repaint();
            }
            Startup::PackPreset(number, path) => {
                self.error = false;
                // 编号在这里再对照本地预设文件校验一次：文件缺失、编号越界或
                // 内容损坏都只报错，绝不回退到默认参数开始压缩。
                let preset = presets::load()
                    .into_iter()
                    .nth(number.saturating_sub(1) as usize);
                match preset {
                    Some(preset) if !self.blocked() => {
                        let options = preset.apply_to(&self.options);
                        self.extra.advanced_with(vec![path], &options);
                        self.status = format!(
                            "{PRESET_STARTUP_HINT}（预设 {number}：{}，{}）",
                            preset.name,
                            home::format_label(preset.format)
                        );
                    }
                    // 已有草稿或后台任务：保留现场，只说明本次请求未登记。
                    Some(_) => {
                        self.status =
                            "已有未完成的压缩或解压草稿，本次按预设压缩的请求未登记".to_owned();
                        self.error = true;
                    }
                    None => {
                        self.status = format!("预设编号 {number} 不可用：{PRESET_MISSING_HINT}");
                        self.error = true;
                    }
                }
                ctx.request_repaint();
            }
            Startup::Invalid(message) => {
                self.status = format!("启动参数无效：{message}");
                self.error = true;
                ctx.request_repaint();
            }
        }
    }

    /// 选择一个已有 ZIP 并把 `input` 追加进去：只有目标成功加载进可编辑视图后
    /// 才走 [`actions::paste`] 的二次确认；取消、加载失败或目标不合格都不做任何修改。
    fn pick_append_target(&mut self, ctx: &egui::Context, input: PathBuf) {
        if self.blocked() {
            self.status = APPEND_CANCELLED.to_owned();
            self.error = false;
            ctx.request_repaint();
            return;
        }
        let Some(target) = crate::file_dialog()
            .add_filter("ZIP 压缩包", &["zip"])
            .set_title("添加到已有 ZIP")
            .pick_file()
        else {
            self.status = APPEND_CANCELLED.to_owned();
            self.error = false;
            ctx.request_repaint();
            return;
        };
        // 目标必须是可编辑的普通 .zip；不合格时明确拒绝，绝不尝试写入。
        if !appendable_zip(&target) {
            self.status = format!("错误：{} 不能追加；{APPEND_TARGET_HINT}", target.display());
            self.error = true;
            ctx.request_repaint();
            return;
        }
        // 只登记（目标，输入）并走原有的后台加载：GUI 线程绝不调用 `newzip::list`。
        // 只有后台成功列出同一个目标（`Msg::Listed` 且路径匹配）才进入追加确认；
        // 失败、取消、需要密码或路径不匹配都会清空暂存，绝不写入任何归档。
        self.append_after_load = Some((target.clone(), input));
        self.load(target, ctx);
    }

    /// 目标 ZIP 已加载：直接把所选项目加入当前目录。
    ///
    /// 此时系统文件选择框（目标 ZIP 与待追加项目）都已完成，拖放三选一也已由
    /// 用户明确点选，确认信息在上一处已经说清；因此不再叠一层确认框，直接走
    /// [`actions::apply_add`]（校验、`.bak` 备份与原子写回与粘贴完全一致）。
    fn append_to_target(&mut self, ctx: &egui::Context, input: PathBuf) {
        let dir = self.browser.current_dir();
        actions::apply_add(self, ctx, dir, vec![input]);
        ctx.request_repaint();
    }

    /// 放弃尚未完成的追加：清空待追加项目、目标读取暂存和拖放三选一。
    /// 返回之前是否存在待处理的追加，供调用方决定提示文字。
    fn abort_append(&mut self) -> bool {
        let requested = self.append_request.take().is_some();
        let loading = self.append_after_load.take().is_some();
        let choosing = self.append_choice.take().is_some();
        requested || loading || choosing
    }

    /// 任务、预览、密码、附加窗口、设置中心、合并解压面板或追加选择窗口存在时，
    /// 其余操作与拖放都不可用。
    fn blocked(&self) -> bool {
        self.blocked_core() || self.settings.is_open()
    }

    /// 除设置中心以外的阻塞条件：设置窗口自己发出的动作（例如系统集成确认）
    /// 必须还能继续走 [`App::dispatch`]，其余操作仍被禁用。
    fn blocked_core(&self) -> bool {
        self.busy
            || self.confirm.is_some()
            || self.jobs.active()
            || self.viewer.is_open()
            || self.games.modal()
            || self.extra.active()
            || self.more.active()
            || self.merge.active()
            || self.append_choice.is_some()
            || self.password.is_some()
    }

    /// 当前能否把拖入的项目并入压缩草稿：只要求存在可编辑的压缩草稿，
    /// 且没有任何其它模态、任务或设置在占用界面。
    ///
    /// 这里刻意不看 `jobs.active` / `extra.active`：草稿本身就摆在这两个面板里，
    /// 拿它们当条件会让草稿永远收不到拖入。其余阻塞条件与 `blocked_core` 一致。
    fn can_drop_into_pack(&self) -> bool {
        if self.busy
            || self.confirm.is_some()
            || self.settings.is_open()
            || self.viewer.is_open()
            || self.games.modal()
            || self.more.active()
            || self.merge.active()
            || self.password.is_some()
            || self.append_choice.is_some()
        {
            return false;
        }
        self.jobs.has_pack_draft() || self.extra.accepts_pack_drop()
    }

    fn spawn<F>(&mut self, ctx: &egui::Context, label: &str, f: F)
    where
        F: FnOnce() -> Result<Msg, String> + Send + 'static,
    {
        if self.busy {
            return;
        }
        self.busy = true;
        self.tracked = false;
        self.task = label.to_owned();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let msg = f().unwrap_or_else(Msg::Failed);
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    /// 启动一个**带进度弹窗、完成后必须确认**的后台任务。
    ///
    /// 与 [`App::spawn`] 的区别：任务运行期间显示模态进度框（库回调的文件级
    /// 进度经 [`ProgressReporter`] 节流后送到界面），用户可以把它收起到右下角
    /// 继续看主界面；结束时不写状态栏了事，而是弹出结果框等用户点「完成」——
    /// 成功与失败都要确认，收起状态也不影响这个确认框。
    ///
    /// 闭包返回 `(标题, 正文)`；返回 `Err` 时按失败弹窗处理。
    fn spawn_tracked<F>(&mut self, ctx: &egui::Context, label: &str, f: F)
    where
        F: FnOnce(&ProgressReporter) -> Result<(String, String), String> + Send + 'static,
    {
        if self.busy || self.confirm.is_some() {
            return;
        }
        self.busy = true;
        self.tracked = true;
        self.task_folded = false;
        self.task = label.to_owned();
        self.progress = TaskProgress::default();
        let (tx, worker_ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let reporter = ProgressReporter::new(tx.clone());
            let message = match f(&reporter) {
                Ok((title, message)) => Msg::Confirm {
                    title,
                    message,
                    ok: true,
                },
                Err(error) => Msg::Confirm {
                    title: "任务未完成".to_owned(),
                    message: error,
                    ok: false,
                },
            };
            let _ = tx.send(message);
            worker_ctx.request_repaint();
        });
        ctx.request_repaint();
    }

    fn load(&mut self, path: PathBuf, ctx: &egui::Context) {
        // 已有任务在跑时不登记新的读取，也不留下待用代码页。
        if self.busy {
            return;
        }
        // 设置里的「文件名代码页」只用于新打开的 ZIP，且只影响浏览显示；
        // 其它格式或默认值时仍走原来的读取入口。
        let is_zip = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
        let codepage = if is_zip { self.options.codepage } else { 0 };
        self.pending_codepage = if codepage == 0 { None } else { Some(codepage) };
        self.spawn(ctx, "正在读取压缩包", move || {
            if codepage == 0 {
                return match newzip::list(&path) {
                    Ok(list) => Ok(Msg::Listed(path, list)),
                    Err(error) => classify_load_error(path, &error),
                };
            }
            match newzip::list_codepage(&path, codepage) {
                Ok(list) => Ok(Msg::Listed(path, list)),
                Err(error) => classify_load_error(path, &error),
            }
        });
    }

    /// 用一次性密码重试读取。密码通过 [`Zeroizing`] 移入后台线程，调用返回后清零。
    fn load_with_password(
        &mut self,
        path: PathBuf,
        password: Zeroizing<String>,
        ctx: &egui::Context,
    ) {
        // 密码重试沿用默认解码，不套用设置里的代码页。
        self.pending_codepage = None;
        self.spawn(
            ctx,
            "正在读取加密压缩包",
            move || match newzip::list_with_password(&path, Some(password.as_str())) {
                Ok(list) => Ok(Msg::Listed(path, list)),
                Err(error) => classify_load_error(path, &error),
            },
        );
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            if let Msg::Progress(files_done, files_total, bytes) = msg {
                // 进度事件不结束任务：弹窗继续显示，忙碌状态保持。
                self.progress = TaskProgress {
                    files_done,
                    files_total,
                    bytes,
                };
                ctx.request_repaint();
                continue;
            }
            self.busy = false;
            self.tracked = false;
            self.task.clear();
            match msg {
                Msg::Listed(path, list) => {
                    // 先取出追加暂存：只有成功列出的正是所选目标时才允许进入追加确认。
                    let pending = self.append_after_load.take();
                    self.password = None;
                    self.remember(&path);
                    // 成功打开后才同步磁盘；保留关闭时不会写出任何路径。
                    self.save_history();
                    // 体积只在这里计算一次并缓存（多卷只读元数据与卷签名）；
                    // 之后每帧只读缓存，切换归档时与列表同时更新。
                    self.footprint = Footprint::measure(&path);
                    self.home.loaded();
                    self.archive = Some(path.clone());
                    self.files = list;
                    self.browser.clear_archive();
                    // 打开新的最外层包时清空嵌套栈与内存密码，绝不留到新包上。
                    self.nested_stack.clear();
                    self.nested_password = None;
                    // 按设置里的代码页解码时，非默认代码页仍是只读浏览快照。
                    self.prefs.codepage = self.pending_codepage.take().unwrap_or(0);
                    let total = self.files.len();
                    // 按设置里的代码页解码时明确说明「仅浏览」，避免误以为可编辑。
                    self.status = if self.prefs.codepage == 0 {
                        format!("共 {total} 个条目")
                    } else {
                        format!(
                            "共 {total} 个条目（代码页 {}，仅浏览）",
                            self.prefs.codepage
                        )
                    };
                    self.error = false;
                    self.sync_title(ctx);
                    // 目标是右键追加选中的 ZIP：只有成功列出的正是该目标时才进入二次确认。
                    match pending {
                        Some((target, input)) if target.as_path() == path.as_path() => {
                            self.append_to_target(ctx, input);
                        }
                        Some(_) => {
                            // 后台列出的不是所选目标：放弃追加，绝不写到别的包里。
                            self.status = "错误：目标压缩包加载结果不一致，已取消添加".to_owned();
                            self.error = true;
                        }
                        None => {}
                    }
                }
                // 只用于代码页切换：覆盖条目、重置浏览状态，当前压缩包保持不变。
                Msg::Recoded(_path, list, codepage) => {
                    self.files = list;
                    self.browser.clear_archive();
                    // 手选代码页后，不再有「新打开」遗留的待用代码页。
                    self.pending_codepage = None;
                    self.prefs.codepage = codepage;
                    let total = self.files.len();
                    // 显示识别/选择后的实际代码页：0 表示默认列表，其余为具体代码页。
                    self.status = if codepage == 0 {
                        format!("共 {total} 个条目（代码页：默认）")
                    } else {
                        format!("共 {total} 个条目（代码页 {codepage}，仅浏览）")
                    };
                    self.error = false;
                }
                // 加密包只弹密码模态，绝不动当前压缩包、条目或正在进行的状态。
                // 追加目标若需要密码，先放弃追加，避免在未确认的归档上操作。
                Msg::NeedPassword(path, message) => {
                    let was_append = self.abort_append();
                    // 重试走默认解码：这次装载的代码页不再沿用。
                    self.pending_codepage = None;
                    self.password = Some(PasswordPrompt::new(path, message));
                    self.status = if was_append {
                        "压缩包已加密，已取消添加，请输入密码".to_owned()
                    } else {
                        "压缩包已加密，请输入密码".to_owned()
                    };
                    self.error = false;
                }
                Msg::Confirm { title, message, ok } => {
                    // 结果先落到状态栏，再弹确认框；用户确认前其它操作都不可用。
                    self.status = if ok {
                        message.clone()
                    } else {
                        format!("错误：{message}")
                    };
                    self.error = !ok;
                    self.confirm = Some(Confirm { title, message, ok });
                }
                Msg::Done(s) => {
                    self.status = s;
                    self.error = false;
                }
                // 失败时保留原压缩包与原条目，绝不在新路径下展示旧文件列表
                Msg::Failed(e) => {
                    // 读取失败不切换压缩包：这次装载的代码页一并作废。
                    self.pending_codepage = None;
                    if self.append_after_load.take().is_some() {
                        self.status = format!("错误：无法加载目标压缩包，已取消添加：{e}");
                    } else {
                        self.status = format!("错误：{e}");
                    }
                    self.error = true;
                }
                // 嵌套层成功打开后压栈；发起时快照的当前层直接入栈，再切换到临时副本。
                // 后台任务期间用户可能已关闭或切换压缩包，因此必须先核对界面仍停在
                // 发起时的同一层；不一致就丢弃这次结果，绝不把过期快照压栈。
                Msg::NestedOpened {
                    source,
                    frame,
                    entries,
                    password,
                } => {
                    if self.archive.as_deref() != Some(source.archive.as_path()) {
                        self.status = "嵌套压缩包已失效：当前压缩包已切换，结果已丢弃".to_owned();
                        self.error = true;
                        ctx.request_repaint();
                        continue;
                    }
                    self.nested_stack.push(source);
                    self.nested_password = password;
                    self.archive = Some(frame.archive().to_path_buf());
                    self.files = entries;
                    self.browser.clear_archive();
                    let total = self.files.len();
                    self.status =
                        format!("共 {total} 个条目（嵌套浏览，第 {} 层）", frame.depth() + 1);
                    self.error = false;
                    self.sync_title(ctx);
                }
                // 已在循环开头处理；这里只为穷尽匹配。
                Msg::Progress(..) => {}
            }
            ctx.request_repaint();
        }
    }

    /// 最近打开的压缩包只保留内存中的前 10 条，重复打开时提到最前。
    fn remember(&mut self, path: &Path) {
        history::push_recent(&mut self.prefs.recent, path);
    }

    /// 启动时恢复独立历史文件：只解析文本，不触碰、不打开任何历史路径，
    /// 也不把上次代码页自动应用到任何压缩包。
    fn load_history(&mut self) {
        let snapshot = history::load();
        self.prefs.keep_recent = snapshot.store.keep_recent;
        self.prefs.last_codepage = snapshot.store.last_codepage;
        if snapshot.store.keep_recent {
            self.prefs.recent = snapshot.recent;
        } else {
            // 保留关闭：磁盘上不得残留任何路径，立即重写。
            self.save_history();
        }
    }

    /// 立即把开关与（仅在开启时）最近记录写盘；关闭保留时不写出任何路径。
    /// 写失败则直接删除文件，确保磁盘上不残留路径。
    fn save_history(&self) {
        let Some(path) = history::store_path() else {
            return;
        };
        let store = history::Store {
            keep_recent: self.prefs.keep_recent,
            last_codepage: self.prefs.last_codepage,
        };
        if history::save_to(&path, &store, &self.prefs.recent).is_err() {
            history::purge(&path);
        }
    }

    /// 记下最后一次手选的非默认合法代码页（只存数字）；非法值一律忽略。
    fn note_codepage(&mut self, codepage: u32) {
        if history::is_valid_codepage(codepage) {
            self.prefs.last_codepage = Some(codepage);
            self.save_history();
        }
    }

    fn window_title(&self) -> String {
        let name = self
            .archive
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy());
        match name {
            Some(name) => format!("{name} - {APP_TITLE}"),
            None => APP_TITLE.to_owned(),
        }
    }

    fn sync_title(&self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(self.window_title()));
    }

    /// 快捷键只在没有模态且键盘不归输入框时消费，避免抢搜索/密码框的按键。
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.blocked() || ctx.wants_keyboard_input() {
            return;
        }
        use egui::{Key, Modifiers};

        let mut actions: Vec<&'static str> = Vec::new();
        ctx.input_mut(|input| {
            if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::N) {
                actions.push("new_window");
            }
            if input.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::A) {
                actions.push("admin");
            }
            if input.consume_key(Modifiers::COMMAND, Key::O) {
                actions.push("open");
            }
            if input.consume_key(Modifiers::COMMAND, Key::N) {
                actions.push("pack");
            }
            if input.consume_key(Modifiers::COMMAND, Key::T) {
                actions.push("verify");
            }
            if input.consume_key(Modifiers::COMMAND, Key::E) {
                actions.push("extract_all");
            }
            if input.consume_key(Modifiers::COMMAND, Key::W) {
                actions.push("quit");
            }
            if input.consume_key(Modifiers::COMMAND, Key::F) {
                actions.push("search");
            }
            if input.consume_key(Modifiers::COMMAND, Key::A) {
                actions.push("select_all");
            }
            if input.consume_key(Modifiers::COMMAND, Key::C) {
                actions.push("copy");
            }
            if input.consume_key(Modifiers::NONE, Key::F1) {
                actions.push("help");
            }
            if input.consume_key(Modifiers::NONE, Key::F2) {
                actions.push("rename");
            }
            if input.consume_key(Modifiers::NONE, Key::F4) {
                actions.push("close");
            }
            if input.consume_key(Modifiers::NONE, Key::F5) {
                actions.push("settings");
            }
            if input.consume_key(Modifiers::NONE, Key::F7) {
                actions.push("tree");
            }
            if input.consume_key(Modifiers::NONE, Key::F8) {
                actions.push("comment");
            }
            if input.consume_key(Modifiers::NONE, Key::Insert) {
                actions.push("add");
            }
            if input.consume_key(Modifiers::NONE, Key::Delete) {
                actions.push("delete");
            }
        });
        for action in actions {
            self.dispatch(ctx, action);
        }
    }

    /// 启动一次非模态原生选择：用途不同会先取消在途的另一种会话（它的迟到结果
    /// 无处可送），用途相同则直接忽略，绝不叠开第二个对话框。
    fn start_pick(&mut self, ctx: &egui::Context, mode: crate::native_pick::PickMode) {
        if self.blocked() {
            return;
        }
        if let Some(pending) = crate::native_pick::pending_mode(ctx) {
            if pending == mode {
                return;
            }
            crate::native_pick::cancel(ctx);
        }
        if let Err(message) = crate::native_pick::start_mode(ctx, mode) {
            self.status = format!("错误：{message}");
            self.error = true;
            ctx.request_repaint();
        }
    }

    /// 「打开压缩包」（Ctrl+O / 文件菜单）：原生选择器非模态启动，拖入与其它操作
    /// 都不必等对话框关闭；结果在之后的帧里取回，仍先过 [`check_open_candidate`]
    /// 再 [`App::load`]。打开模式为单选并沿用压缩包 / 自解压过滤器。
    fn pick_open(&mut self, ctx: &egui::Context) {
        self.start_pick(ctx, crate::native_pick::PickMode::OpenArchive);
    }

    /// 压缩入口：选择一批文件或文件夹后，后续保存位置、覆盖确认、进度和结果均由
    /// jobs 负责。
    ///
    /// 未指明格式（首页「选择文件 / 选择文件夹」、Ctrl+N）时按设置中心的全局默认值
    /// 分流：默认正好是 ZIP + 标准等级 + 不分卷 + 不校验时沿用原有 `jobs.pack`
    /// 面板（可设 AES-256 密码）；其余默认值交给 [`extras::Extra::advanced_with`]
    /// 按实际格式与参数建草稿，并用本批输入预填。显式命令（菜单「新建 ZIP」、
    /// 「新建 7Z」）仍由各自入口固定格式。
    fn pick_compress(&mut self, ctx: &egui::Context, dir: bool) {
        if self.blocked() {
            return;
        }
        let dialog = crate::file_dialog().set_title(if dir {
            "压缩文件夹（可多选）"
        } else {
            "压缩文件（可多选）"
        });
        let picked = if dir {
            dialog.pick_folders()
        } else {
            dialog.pick_files()
        };
        if let Some(inputs) = picked.filter(|items| !items.is_empty()) {
            let _ = self.pack_with_defaults(ctx, inputs);
        }
    }

    /// 「添加文件或文件夹…」：原生选择器非模态启动，结果在之后的帧里取回，
    /// 按全局默认格式建压缩草稿；启动失败时把原因写进状态栏。
    fn pick_mixed_inputs(&mut self, ctx: &egui::Context) {
        self.start_pick(ctx, crate::native_pick::PickMode::Compress);
    }

    /// 未指明格式的压缩入口的统一分流（首页压缩、Ctrl+N、普通拖入、右键 `--pack`）。
    ///
    /// 全局默认正好是「ZIP + 标准等级 + 不分卷 + 不校验」时沿用原 `jobs.pack`
    /// 面板（可设 AES-256 密码）；其余默认值交给
    /// [`extras::Extra::advanced_with`] 按实际格式与参数建草稿，并用本批输入预填。
    /// 返回实际采用的格式名，供首页与状态栏明确写出；被模态占用时返回 `None`
    /// 且不做任何事。
    fn pack_with_defaults(
        &mut self,
        ctx: &egui::Context,
        inputs: Vec<PathBuf>,
    ) -> Option<&'static str> {
        if inputs.is_empty() || self.blocked() {
            return None;
        }
        self.error = false;
        let label = if extras::uses_plain_zip_defaults(&self.options) {
            self.jobs.pack(inputs);
            "ZIP"
        } else {
            self.extra.advanced_with(inputs, &self.options);
            if !self.extra.active() {
                return None;
            }
            home::format_label(self.options.format)
        };
        ctx.request_repaint();
        Some(label)
    }

    /// 整包解压当前压缩包。路径已经成功列出过条目，因此走专用入口、不再按扩展名
    /// 识别（ZIP 型 `.exe` 自解压包也能整包解压），并且绝不执行该文件。
    fn pick_extract(&mut self, ctx: &egui::Context) {
        if self.blocked() {
            return;
        }
        let Some(archive) = self.archive.clone() else {
            return;
        };
        self.error = false;
        self.jobs.extract_loaded(archive);
        ctx.request_repaint();
    }

    fn pick_verify(&mut self, ctx: &egui::Context) {
        if self.blocked() {
            return;
        }
        let Some(archive) = self.archive.clone() else {
            return;
        };
        self.error = false;
        self.jobs.verify(archive, ctx);
        ctx.request_repaint();
    }

    /// 普通项目拖入 / 追加三选一里的「另建压缩包」：未指明格式，按全局默认值分流。
    fn start_pack(&mut self, ctx: &egui::Context, inputs: Vec<PathBuf>) {
        if inputs.is_empty() || self.blocked() {
            return;
        }
        let _ = self.pack_with_defaults(ctx, inputs);
    }

    fn start_extract(&mut self, ctx: &egui::Context, inputs: Vec<PathBuf>) {
        if inputs.is_empty() || self.blocked() {
            return;
        }
        self.error = false;
        self.jobs.extract(inputs);
        ctx.request_repaint();
    }

    fn start_mixed(&mut self, ctx: &egui::Context, inputs: Vec<PathBuf>) {
        if inputs.is_empty() || self.blocked() {
            return;
        }
        self.error = false;
        self.jobs.mixed(inputs);
        ctx.request_repaint();
    }

    /// 未匹配预览器或游戏的条目：让用户选择位置另存，绝不覆盖已有文件。
    fn save_entry(&mut self, ctx: &egui::Context, archive: PathBuf, index: usize) {
        if self.blocked() {
            return;
        }
        let Some(entry) = self.files.get(index) else {
            return;
        };
        let default = entry
            .name
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("entry")
            .to_owned();
        let dest = crate::file_dialog()
            .set_title("另存压缩包条目")
            .set_file_name(default.as_str())
            .save_file();
        let Some(dest) = dest else {
            return;
        };
        if dest.exists() {
            self.status = format!("{} 已存在，未覆盖", dest.display());
            self.error = true;
            return;
        }

        self.spawn(ctx, "正在另存条目", move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .map_err(|e| format!("无法创建 {}：{e}", dest.display()))?;
            let mut file = std::io::BufWriter::new(file);
            let streamed: anyhow::Result<()> =
                newzip::stream_entry(&archive, index, None, &mut file)
                    .and_then(|()| file.flush().map_err(anyhow::Error::from));
            if let Err(error) = streamed {
                drop(file);
                let _ = std::fs::remove_file(&dest);
                return Err(error.to_string());
            }
            drop(file);
            // 另存出来的文件同样带上源包的下载来源标记（Mark-of-the-Web），
            // 这样"从网上下载的压缩包里取出单个文件"仍然保留来源提示。写失败
            // 不影响另存结果。
            let zone_note = if newzip::zone::zone_of(&archive).is_some() {
                let applied =
                    newzip::zone::propagate_zone_files(&archive, std::slice::from_ref(&dest));
                if applied > 0 {
                    "；已把下载来源标记带到该文件".to_owned()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            Ok(Msg::Done(format!("已另存到 {}{zone_note}", dest.display())))
        });
    }

    /// 拖入路由：可编辑压缩草稿存在时，普通项目直接并入草稿输入（含已有压缩包），
    /// 不弹三选一、不打开/另建；原生选择器在途时先取消它，再按会话用途分流：
    /// 打开压缩包模式下按普通路由立即响应（压缩包打开、普通文件建草稿），
    /// 压缩选择模式下仍强制压缩拖入的项目。
    fn handle_dropped(&mut self, ctx: &egui::Context) {
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut missing = 0usize;
        ctx.input(|i| {
            for f in &i.raw.dropped_files {
                match &f.path {
                    Some(p) => paths.push(p.clone()),
                    None => missing += 1,
                }
            }
        });
        if paths.is_empty() && missing == 0 {
            return;
        }
        // 批量拖入必须是完整的一批：任一项无本地路径就整体拒绝，绝不部分处理。
        if missing > 0 {
            self.status =
                format!("有 {missing} 个拖入项无法获取本地路径，请从资源管理器拖入文件或文件夹");
            self.error = true;
            return;
        }

        // 可编辑压缩草稿打开时允许接收拖入：所有项目（含已有压缩包）作为输入
        // 追加，不走打开/另建；组件自带拖入高亮，这里不再弹全屏忙碌遮罩。
        if self.can_drop_into_pack() {
            // 草稿自己的选择器若还在途，先取消，免得迟到的结果重复加入。
            crate::native_pick::cancel(ctx);
            let count = paths.len();
            let accepted =
                self.jobs.has_pack_draft() && self.jobs.append_pack_inputs(paths.clone());
            let accepted = accepted || self.extra.append_pack_inputs(paths);
            if accepted {
                self.status = format!("已把 {count} 个拖入项目加入压缩草稿");
                self.error = false;
                ctx.request_repaint();
            }
            return;
        }

        // 原生选择器在途时：立即取消，按会话用途分流。
        if !self.blocked()
            && let Some(mode) = crate::native_pick::pending_mode(ctx)
        {
            crate::native_pick::cancel(ctx);
            match mode {
                // 压缩选择：拖入项直接按默认格式压缩，即使拖入的是压缩包也只压缩、不打开。
                crate::native_pick::PickMode::Compress => {
                    let _ = self.pack_with_defaults(ctx, paths);
                }
                // 打开压缩包：与普通拖入完全一致，压缩包打开、普通文件建压缩草稿，
                // 绝不把拖入项误当成「选择压缩输入」的结果。
                crate::native_pick::PickMode::OpenArchive => {
                    self.route_dropped_paths(ctx, paths);
                }
            }
            return;
        }

        self.route_dropped_paths(ctx, paths);
    }

    /// 普通拖入（没有可追加草稿、也没有在途选择器）的既有分类与执行。
    fn route_dropped_paths(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        match route_drop(self, &paths) {
            DropRoute::Open(path) => self.load(path, ctx),
            DropRoute::Pack(items) => self.start_pack(ctx, items),
            DropRoute::ChooseAppend(items) => {
                // 已打开可编辑 ZIP：先弹三选一，绝不直接改包。
                self.error = false;
                self.append_choice = Some(items);
                ctx.request_repaint();
            }
            DropRoute::ExtractMany(items) => self.start_extract(ctx, items),
            DropRoute::Mixed(items) => self.start_mixed(ctx, items),
            DropRoute::Reject(msg) => {
                self.status = msg;
                self.error = true;
            }
        }
    }

    /// 非模态原生选择器的结果在之后的帧里才到：每帧取一次结果，
    /// 空列表（用户取消）不做任何事，失败写状态栏。
    ///
    /// 结果带着发起时的用途（打开压缩包 / 压缩输入）：打开结果先过
    /// [`check_open_candidate`] 再 [`App::load`]，压缩结果才进入压缩草稿，
    /// 迟到的结果绝不会被当成另一种输入。
    fn take_native_pick(&mut self, ctx: &egui::Context) {
        if self.blocked() || !crate::native_pick::pending(ctx) {
            return;
        }
        let Some((mode, result)) = crate::native_pick::take_with_mode(ctx) else {
            return;
        };
        match result {
            Ok(paths) if !paths.is_empty() => match mode {
                crate::native_pick::PickMode::OpenArchive => self.open_picked(ctx, paths),
                crate::native_pick::PickMode::Compress => {
                    let _ = self.pack_with_defaults(ctx, paths);
                }
            },
            // 用户取消：不做任何事，也不改状态栏。
            Ok(_) => {}
            Err(message) => {
                // 打开模式失败时不切换当前压缩包，只报告原因。
                self.status = format!("错误：{message}");
                self.error = true;
                ctx.request_repaint();
            }
        }
    }

    /// 已取回「打开压缩包」选择结果：只接受单个候选，先做只读校验再读取列表。
    fn open_picked(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        let Some(path) = paths.into_iter().next() else {
            return;
        };
        // 自解压包只当压缩包读取；任何情况下都不创建进程或运行 EXE。
        if let Err(message) = check_open_candidate(&path) {
            self.status = message;
            self.error = true;
            ctx.request_repaint();
            return;
        }
        self.load(path, ctx);
    }

    /// 每帧处理右键「添加到已有 ZIP…」留下的待追加请求，再绘制拖放三选一。
    ///
    /// 只在本帧没有其它模态时打开 ZIP 选择器；取消、目标不合格或加载失败都会
    /// 清空请求，绝不写入任何归档。
    fn append_ui(&mut self, ctx: &egui::Context) {
        // 被其它模态占用时保留请求，等模态关闭后的下一帧再弹选择器。
        if !self.blocked()
            && let Some(input) = self.append_request.take()
        {
            self.pick_append_target(ctx, input);
        }
        self.show_append_choice(ctx);
    }

    /// 拖入普通项目且当前已打开可编辑 ZIP 时的三选一：
    /// 追加到当前目录、另建 ZIP 或取消。追加直接在同一个弹窗里确认，不再叠二次确认。
    fn show_append_choice(&mut self, ctx: &egui::Context) {
        // 先取出整批项目，未点按钮时再放回，避免每帧克隆路径列表。
        let Some(items) = self.append_choice.take() else {
            return;
        };
        let count = items.len();
        let current = self.browser.current_dir();
        let dir = if current.is_empty() {
            "根目录".to_owned()
        } else {
            current.clone()
        };
        let target = self
            .archive
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut choice: Option<AppendChoice> = None;
        // 弹窗底色与文字跟随主题，暗色下不再白底。
        let skin = Skin::current(ctx);

        egui::Modal::new(egui::Id::new("newzip_append_choice")).show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.set_max_width(540.0);
            ui.label(
                RichText::new(format!("把 {count} 个项目添加到哪里？"))
                    .size(17.0)
                    .strong()
                    .color(skin.ink),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "当前已打开「{target}」，包内目录「{dir}」。追加会修改原压缩包，确认后、写回前会自动备份为同目录下的 .bak 文件。"
                ))
                .size(13.0)
                .color(skin.muted),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let add =
                    egui::Button::new(RichText::new("追加到当前目录").size(13.0).color(skin.on_accent))
                        .fill(skin.accent)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(126.0, 30.0));
                if ui.add(add).clicked() {
                    choice = Some(AppendChoice::Append);
                }
                let pack = egui::Button::new(RichText::new("另建压缩包").size(13.0).color(skin.accent))
                    .fill(skin.card)
                    .stroke(Stroke::new(1.0_f32, skin.hairline))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(92.0, 30.0));
                if ui.add(pack).clicked() {
                    choice = Some(AppendChoice::Pack);
                }
                let cancel = egui::Button::new(RichText::new("取消").size(13.0).color(skin.muted))
                    .fill(skin.card)
                    .stroke(Stroke::new(1.0_f32, skin.hairline))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(76.0, 30.0));
                if ui.add(cancel).clicked() {
                    choice = Some(AppendChoice::Cancel);
                }
            });
        });

        // 键盘与按钮等价：回车取默认的「追加到当前目录」，Esc 取消。
        if choice.is_none() {
            if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                choice = Some(AppendChoice::Cancel);
            } else if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
                choice = Some(AppendChoice::Append);
            }
        }

        let Some(choice) = choice else {
            // 没有选择就原样放回，下一帧继续显示。
            self.append_choice = Some(items);
            return;
        };
        match choice {
            AppendChoice::Append => {
                // 已经在上一行的提示里说明会改包并备份，不再叠二次确认框。
                actions::apply_add(self, ctx, current, items);
            }
            AppendChoice::Pack => self.start_pack(ctx, items),
            AppendChoice::Cancel => {
                self.status = "已取消，未修改任何压缩包".to_owned();
                self.error = false;
            }
        }
        ctx.request_repaint();
    }

    /// 原压缩包在执行编辑/清理后可能已不存在；此时清空列表，避免展示过期条目。
    /// 嵌套浏览时原包被删，整条嵌套栈一并清空：内层临时副本已脱离外层，
    /// 不能继续停留在一个已失效的会话里。
    fn clear_if_stale(&mut self) -> bool {
        if !self.archive.as_ref().is_some_and(|path| !path.exists()) {
            return false;
        }
        self.archive = None;
        self.files.clear();
        self.footprint = None;
        self.browser.clear_archive();
        self.pending_codepage = None;
        self.prefs.codepage = 0;
        self.nested_stack.clear();
        self.nested_password = None;
        true
    }

    /// 加密包密码模态：取消不动原包，重试成功后由 `Msg::Listed` 切换压缩包。
    fn password_ui(&mut self, ctx: &egui::Context) {
        if self.password.is_none() {
            return;
        }
        ctx.request_repaint();

        let (escape, enter) = ctx.input_mut(|input| {
            (
                input.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                input.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
            )
        });
        if escape {
            self.cancel_password(ctx);
            return;
        }
        if enter {
            self.submit_password(ctx);
            return;
        }

        let screen = ctx.content_rect();
        if screen.width() < 64.0 || screen.height() < 64.0 {
            return;
        }
        // 密码卡片同样跟随主题：深色下卡片、边框、文字都换色，保持可读。
        let skin = Skin::current(ctx);

        egui::Area::new(egui::Id::new("newzip_gui_password_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(0), skin.scrim);
            });

        let card_w = (screen.width() - 48.0).clamp(300.0, 460.0);
        let card_h = 232.0_f32.min((screen.height() - 24.0).max(180.0));
        let card = egui::Rect::from_center_size(screen.center(), Vec2::new(card_w, card_h));

        let mut submit = false;
        let mut cancel = false;
        let Some(prompt) = self.password.as_mut() else {
            return;
        };
        egui::Area::new(egui::Id::new("newzip_gui_password_card"))
            .order(egui::Order::Foreground)
            .fixed_pos(card.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(card.size(), Sense::hover());
                let painter = ui.painter().clone();
                painter.rect_filled(rect, CornerRadius::same(14), skin.card);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(14),
                    Stroke::new(1.0_f32, skin.hairline),
                    StrokeKind::Inside,
                );
                painter.rect_filled(
                    egui::Rect::from_min_size(rect.min, Vec2::new(rect.width(), 3.0)),
                    CornerRadius {
                        nw: 14,
                        ne: 14,
                        sw: 0,
                        se: 0,
                    },
                    skin.accent,
                );

                let content = rect.shrink2(Vec2::new(20.0, 16.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
                    ui.set_width(content.width());
                    ui.label(
                        RichText::new("压缩包已加密")
                            .size(17.0)
                            .strong()
                            .color(skin.ink),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("请输入密码后重试。密码仅用于本次读取，输入框关闭即清零。")
                            .size(12.0)
                            .color(skin.muted),
                    );
                    ui.add_space(9.0);
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut *prompt.input)
                            .password(true)
                            .hint_text("压缩包密码")
                            .desired_width(content.width())
                            .margin(Margin::symmetric(9, 6)),
                    );
                    if prompt.focus {
                        edit.request_focus();
                        prompt.focus = false;
                    }
                    ui.add_space(6.0);
                    ui.add(
                        Label::new(RichText::new(&prompt.message).size(11.0).color(skin.error))
                            .wrap(),
                    );
                    ui.add_space(9.0);
                    ui.horizontal(|ui| {
                        let retry = egui::Button::new(
                            RichText::new("解密").size(13.0).color(skin.on_accent),
                        )
                        .fill(skin.accent)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(88.0, 30.0));
                        if ui.add_enabled(!prompt.input.is_empty(), retry).clicked() {
                            submit = true;
                        }
                        let cancel_button =
                            egui::Button::new(RichText::new("取消").size(13.0).color(skin.accent))
                                .fill(skin.card)
                                .stroke(Stroke::new(1.0_f32, skin.hairline))
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(76.0, 30.0));
                        if ui.add(cancel_button).clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        if cancel {
            self.cancel_password(ctx);
        } else if submit {
            self.submit_password(ctx);
        }
    }

    fn submit_password(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.password.take() else {
            return;
        };
        if prompt.input.is_empty() {
            prompt.message = "请输入密码".to_owned();
            prompt.focus = true;
            self.password = Some(prompt);
            ctx.request_repaint();
            return;
        }
        if self.busy {
            prompt.message = "正在处理上一个任务，请稍候再试".to_owned();
            prompt.focus = true;
            self.password = Some(prompt);
            ctx.request_repaint();
            return;
        }

        // 输入内容移入 Zeroizing 并交给后台线程，失败消息与界面都不保留密码。
        let entered = std::mem::take(&mut *prompt.input);
        let password = Zeroizing::new(entered);
        let path = prompt.path;
        self.error = false;
        self.status = "正在验证密码…".to_owned();
        self.load_with_password(path, password, ctx);
        ctx.request_repaint();
    }

    fn cancel_password(&mut self, ctx: &egui::Context) {
        if self.password.take().is_some() {
            self.status = "已取消输入密码".to_owned();
            self.error = false;
            ctx.request_repaint();
        }
    }

    /// 绘制带进度的后台任务弹窗，以及完成后必须由用户确认的结果弹窗。
    ///
    /// 进度弹窗只在 [`App::spawn_tracked`] 启动的任务运行期间出现；结果弹窗在
    /// 任务结束后一直停留，直到用户点「完成」，期间 [`App::blocked`] 为真。
    fn task_ui(&mut self, ctx: &egui::Context) {
        // 任务弹窗同样跟随主题，暗色下不再白底深字。
        let skin = Skin::current(ctx);
        if let Some(confirm) = self.confirm.take() {
            let mut dismiss = false;
            egui::Modal::new(egui::Id::new("newzip_task_confirm")).show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.set_max_width(560.0);
                ui.label(
                    RichText::new(&confirm.title)
                        .size(17.0)
                        .strong()
                        .color(if confirm.ok { skin.ok } else { skin.error }),
                );
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(&confirm.message).size(13.0).color(skin.ink));
                    });
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("按回车或 Esc 关闭；关闭后才会继续其它操作")
                            .size(12.0)
                            .color(skin.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("完成").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
            // 回车或 Esc 与点「完成」等价：结果已经显示过，关闭只是继续操作。
            if !dismiss
                && ctx.input(|input| {
                    input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Escape)
                })
            {
                dismiss = true;
            }
            if !dismiss {
                self.confirm = Some(confirm);
            }
            return;
        }

        if !(self.busy && self.tracked) {
            return;
        }
        let TaskProgress {
            files_done,
            files_total,
            bytes,
        } = self.progress;
        let label = self.task.clone();

        // 收起后只在右下角留一条窄条：任务仍在后台运行，结束后照样弹出确认框。
        if self.task_folded {
            egui::Area::new(egui::Id::new("newzip_task_folded"))
                .order(egui::Order::Foreground)
                .movable(false)
                .anchor(egui::Align2::RIGHT_BOTTOM, [-24.0, -45.0])
                .show(ctx, |ui| {
                    Frame::new()
                        .fill(skin.card)
                        .corner_radius(12)
                        .stroke(Stroke::new(1.0_f32, skin.hairline))
                        .inner_margin(10)
                        .show(ui, |ui| {
                            if ui.button(format!("{label}…    展开")).clicked() {
                                self.task_folded = false;
                            }
                        });
                });
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }

        let mut fold = false;
        egui::Modal::new(egui::Id::new("newzip_task_progress")).show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.set_max_width(560.0);
            ui.label(
                RichText::new(format!("{label}…"))
                    .size(17.0)
                    .strong()
                    .color(skin.ink),
            );
            ui.add_space(8.0);
            if files_total > 0 {
                let fraction = (files_done as f32 / files_total as f32).clamp(0.0, 1.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .fill(skin.accent)
                            .desired_width(360.0)
                            .desired_height(8.0),
                    );
                    ui.label(
                        RichText::new(format!("{:.0}%", fraction * 100.0))
                            .size(15.0)
                            .color(skin.ink),
                    );
                });
                ui.label(
                    RichText::new(format!(
                        "{files_done} / {files_total} 个文件，已处理 {}",
                        jobs::human_bytes(bytes)
                    ))
                    .size(12.0)
                    .color(skin.muted),
                );
            } else {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.label(RichText::new("正在处理…").size(13.0).color(skin.ink));
                });
                ui.label(
                    RichText::new("该格式由随包引擎处理，无法提供文件级进度。")
                        .size(12.0)
                        .color(skin.muted),
                );
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("任务结束后会弹出结果，需要你点「完成」确认")
                        .size(12.0)
                        .color(skin.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("后台运行").clicked() {
                        fold = true;
                    }
                });
            });
        });
        if fold {
            self.task_folded = true;
        }
        // 进度由后台线程推送；这里再主动要一次重绘，保证进度条不会停住。
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    /// 双击压缩包条目：预览器识别的扩展优先，其次是游戏，最后让用户另存。
    ///
    /// `.exe` 只有在设置里开启「实验性功能」时才交给游戏模块的现有确认框处理；
    /// 关闭时按普通文件另存，绝不执行、绝不跳过确认。
    fn open_entry(
        &mut self,
        ctx: &egui::Context,
        archive: PathBuf,
        index: usize,
        order: Vec<usize>,
    ) {
        let Some(name) = self.files.get(index).map(|entry| entry.name.clone()) else {
            return;
        };
        match self.open_route(&name) {
            OpenRoute::Viewer => {
                self.viewer.open(ctx, archive, &self.files, index, order);
            }
            // 即使开启实验性功能，也仍然走 games.open 里的逐次确认框，从不直接运行。
            OpenRoute::Game => self.games.open(ctx, archive, index),
            OpenRoute::Save => self.save_entry(ctx, archive, index),
            OpenRoute::Nested => self.load_nested(ctx, archive, index),
        }
    }

    /// 条目打开方式的纯路由（不接触文件系统、不弹任何对话框）。
    ///
    /// `.exe` 必须同时满足两件事才走游戏入口：设置里开启了实验性功能，
    /// 且确实是可执行扩展；随后仍由 `games.open` 的确认框把关。
    /// 实验性功能关闭时 `.exe` 与普通文件一样，只能另存。
    fn open_route(&self, name: &str) -> OpenRoute {
        if viewer::supports(name) {
            OpenRoute::Viewer
        } else if self.options.experimental && is_game_entry(name) {
            OpenRoute::Game
        } else if newzip::is_supported_read(Path::new(name)) {
            OpenRoute::Nested
        } else {
            OpenRoute::Save
        }
    }

    /// 把当前层压入嵌套栈并切换到临时副本；成功时栈深 +1，失败时原层不动。
    ///
    /// 条目打开路径中只有「识别为受支持归档」的条目才走这里；深度、字节、时间
    /// 预算全部由 [`newzip::nested::open`] 把关，本函数不重复判断。
    ///
    /// `current` 必须是当前正在浏览的归档路径（外层真实路径或当前临时副本）。
    /// 这里把当前层完整快照随任务一起带往后台，成功消息返回时再核对界面没有
    /// 被切换，避免把过期层压栈。
    fn load_nested(&mut self, ctx: &egui::Context, current: PathBuf, index: usize) {
        // 深度由当前嵌套栈长度唯一决定：栈顶就是当前层，栈长即当前层深度。
        // 绝不能再用栈顶重新构造 root，否则每次深入都把深度重置为 0，
        // 直接绕过 nested::MAX_DEPTH 预算。
        let depth = u32::try_from(self.nested_stack.len()).unwrap_or(u32::MAX);
        let frame = newzip::nested::NestedFrame::at(current.clone(), depth);
        let source = NestedLayer::new(current, &self.files);
        // 读取内层条目需要把数据写进临时副本；这一步在后台线程执行，避免阻塞 UI。
        // 密码只从内存里取，不写盘、不进日志。spawn 的闭包返回 Result<Msg, String>，
        // anyhow 错误在这里一次性转成字符串。
        let password = self.nested_password.clone();
        self.spawn(ctx, "正在打开嵌套压缩包", move || {
            let pass = password.as_ref().map(|p| p.as_str());
            let open =
                newzip::nested::open(&frame, index, pass).map_err(|error| format!("{error:#}"))?;
            // 成功打开临时副本后立刻列出条目；列表失败时把临时层丢弃，不压栈。
            let entries =
                newzip::nested::list(&open, pass).map_err(|error| format!("{error:#}"))?;
            Ok(Msg::NestedOpened {
                source,
                frame: open,
                entries,
                password,
            })
        });
    }

    /// 从嵌套栈弹出当前层的上层快照，并直接恢复它。
    ///
    /// 栈里保存的是「进入当前层之前的上一层」；返回时把 `archive` 与 `files`
    /// 切回这个被弹出的快照，临时副本不再被本进程引用，进程退出时由操作
    /// 系统回收。密码只在内存里随层切换，不写盘。
    fn up_nested(&mut self, ctx: &egui::Context) {
        // 弹出的就是上层快照；只弹出而不查看剩余栈顶，否则只剩一层时
        // 永远无法回到外层包。
        let Some(layer) = self.nested_stack.pop() else {
            return;
        };
        self.archive = Some(layer.archive);
        self.files = layer.entries.iter().map(newzip::Entry::from).collect();
        self.browser.clear_archive();
        let total = self.files.len();
        self.status = format!("共 {total} 个条目（返回第 {} 层）", self.nested_stack.len());
        self.error = false;
        self.sync_title(ctx);
    }

    /// 状态栏右侧文案：条目数 + 卷数与合计字节。体积来自打开时缓存的
    /// [`Footprint`]，这里不再读任何文件；计算失败时明确显示「大小未知」。
    /// 没有当前压缩包时返回空串，底栏因此不残留上一个包的计数。
    fn status_counts(&self) -> String {
        if self.archive.is_none() {
            return String::new();
        }
        let (files, dirs) = self.browser.counts();
        match self.footprint {
            Some(footprint) => {
                format!("{files} 个文件 · {dirs} 个文件夹 · {}", footprint.status())
            }
            None => format!("{files} 个文件 · {dirs} 个文件夹 · 大小未知"),
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        let right = self.status_counts();
        // 底栏、分隔线与文字全部取自当前主题：暗色下不再留白条 + 深字。
        let skin = Skin::current(ui.ctx());

        let jobs_active = self.jobs.active();
        let extra_active = self.extra.active();
        let more_active = self.more.active();
        let busy = self.busy || jobs_active || extra_active || more_active;
        let dot = if busy {
            skin.accent
        } else if self.error {
            skin.error
        } else {
            skin.ok
        };
        let (text, color) = if self.busy {
            let task = self.task.as_str();
            (format!("{task}…"), skin.muted)
        } else if jobs_active || extra_active || more_active {
            ("任务进行中…".to_owned(), skin.muted)
        } else if self.error {
            (self.status.clone(), skin.error)
        } else {
            (self.status.clone(), skin.muted)
        };

        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(0), skin.bar);
        painter.hline(
            rect.x_range(),
            rect.top() + 0.5,
            Stroke::new(1.0_f32, skin.hairline),
        );

        let pad = 12.0;
        let right_width = (rect.width() * 0.5).min(430.0);
        let right_rect = egui::Rect::from_min_max(
            egui::pos2(rect.right() - pad - right_width, rect.top()),
            egui::pos2(rect.right() - pad, rect.bottom()),
        );
        let left_rect = egui::Rect::from_min_max(
            egui::pos2(rect.left() + pad, rect.top()),
            egui::pos2(
                (right_rect.left() - 8.0).max(rect.left() + pad),
                rect.bottom(),
            ),
        );

        ui.scope_builder(egui::UiBuilder::new().max_rect(left_rect), |ui| {
            ui.horizontal_centered(|ui| {
                let (mark, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(mark.center(), 3.5, dot);
                ui.add_space(2.0);
                ui.add(Label::new(RichText::new(text).size(12.0).color(color)).truncate());
            });
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect), |ui| {
            // 没有当前压缩包时右侧为空：不画空标签，避免残留旧包的计数。
            if right.is_empty() {
                return;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(Label::new(RichText::new(right).size(12.0).color(skin.muted)).truncate());
            });
        });
    }

    fn render(&mut self, ctx: &egui::Context) {
        // 启动清理只在后台进行，这里只取结果写状态栏，绝不打断其它操作；
        // 状态栏已有更重要的信息时保留消息，等下一次回到「就绪」再显示。
        if !self.error
            && self.status == "就绪"
            && let Some(notice) = take_cleanup(self)
        {
            self.status = notice;
        }
        self.poll(ctx);
        self.handle_shortcuts(ctx);

        // 每帧把已应用的设置同步给任务面板：只影响尚未登记的草稿，
        // 不触碰正在填写的草稿、运行中的任务与未确认的报告。
        self.jobs.apply_options(&self.options);

        // 可编辑压缩草稿存在时允许接收拖入（handle_dropped 内分流）；其余模态与
        // 忙碌仍在这里拦截，绝不让拖入被设置中心等附带窗口偷走或误进草稿。
        if !self.blocked() || self.can_drop_into_pack() {
            self.handle_dropped(ctx);
        }

        // 原生选择器是非模态的：结果在之后的帧里才到，这里每帧取一次。
        self.take_native_pick(ctx);

        let mut chrome_action: Option<String> = None;
        // 底层面板跟随主题：暗色下首页与主窗口底不再留白色画布。
        let skin = Skin::current(ctx);
        egui::CentralPanel::default()
            .frame(Frame::new().fill(skin.page).inner_margin(Margin::same(0)))
            .show(ctx, |ui| {
                // 顶部菜单常驻，侧栏和状态栏按设置显示。
                let full = ui.max_rect();
                // 顶部文字菜单始终展开，不再受侧栏「菜单」按钮或首页开关影响。
                let bar_height = chrome::MENU_H;
                let show_status = self.prefs.status
                    && (self.archive.is_some() || self.status != "就绪" || self.busy)
                    || self.error;
                let bar = egui::Rect::from_min_size(full.min, Vec2::new(full.width(), bar_height));
                let status_height = if show_status { STATUS_H } else { 0.0 };
                let center = egui::Rect::from_min_max(
                    egui::pos2(full.left(), bar.bottom()),
                    egui::pos2(full.right(), full.bottom() - status_height),
                );

                let loaded = self.archive.is_some();
                let writable = self.prefs.codepage == 0
                    && self.archive.as_ref().is_some_and(|path| {
                        path.extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                    });
                let selected = loaded && self.browser.has_selection();
                let enabled = !self.blocked();

                // 这里的 max_rect 必须正好等于 chrome 的约定总高度，不能收缩或留内边距。
                ui.scope_builder(egui::UiBuilder::new().max_rect(bar), |ui| {
                    let menu_action = chrome::show(
                        ui,
                        chrome::State {
                            loaded,
                            writable,
                            selected,
                            enabled,
                            recent: &self.prefs.recent,
                            topmost: self.prefs.topmost,
                            status: self.prefs.status,
                            codepage: self.prefs.codepage,
                            keep_recent: self.prefs.keep_recent,
                            last_codepage: self.prefs.last_codepage,
                        },
                    );
                    chrome_action = menu_action.or(chrome_action.take());
                });
                ui.scope_builder(egui::UiBuilder::new().max_rect(center), |ui| {
                    if !enabled {
                        ui.disable();
                    }
                    chrome_action = self.home_view(ui).or(chrome_action.take());
                });
                if show_status {
                    let status = egui::Rect::from_min_size(
                        egui::pos2(full.left(), full.bottom() - STATUS_H),
                        Vec2::new(full.width(), STATUS_H),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(status), |ui| {
                        self.status_bar(ui)
                    });
                }
            });

        // chrome 与 browser 的动作只在未阻塞时执行；模态期间直接丢弃，避免稍后误触发。
        let browser_action = self.browser.take_action();
        // 双击/回车打开条目同样每帧只取一次；模态期间丢弃，不再残留到模态关闭后误触发。
        let pending_open = self.browser.take_open();
        let mut handled = false;
        if !self.blocked()
            && let Some(action) = chrome_action
        {
            self.dispatch(ctx, &action);
            ctx.request_repaint();
            handled = true;
        }
        if !self.blocked()
            && let Some(action) = browser_action
        {
            self.dispatch(ctx, action);
            ctx.request_repaint();
            handled = true;
        }
        // 打开条目（图片预览、游戏确认或另存）只在没有其它动作同时触发时执行，且必须在
        // 渲染 viewer 之前消费，否则本帧双击要等到下一帧才生效。
        if !handled
            && !self.blocked()
            && let Some((index, order)) = pending_open
            && let Some(archive) = self.archive.clone()
        {
            self.open_entry(ctx, archive, index, order);
            ctx.request_repaint();
        }

        if self.viewer.is_open() {
            self.viewer.show(ctx);
        }

        // 组件自己的「继续添加」由组件负责取结果：草稿在渲染期间消失时，
        // 迟到的选择结果必须丢弃，否则会被当成新的压缩输入。
        let draft_before = self.jobs.has_pack_draft() || self.extra.accepts_pack_drop();

        if let Some(result) = self.jobs.show(ctx) {
            match result {
                Ok((message, path)) => {
                    self.status = message;
                    self.error = false;
                    // 编辑/清理后原包可能已被删除：立即丢掉过期列表，绝不继续展示。
                    if self.clear_if_stale() {
                        self.status = format!("{}；原压缩包已不存在，已清空列表", self.status);
                    }
                    if let Some(path) = path {
                        self.load(path, ctx);
                    }
                }
                Err(error) => {
                    self.status = format!("错误：{error}");
                    self.error = true;
                }
            }
            ctx.request_repaint();
        }

        // more 模块每帧绘制自己的界面；必须早于 actions 的对话框。
        self.more_ui(ctx);

        // 设置中心是独立窗口，与首页「设置」、菜单与 F5 共用同一入口。
        settings::show(self, ctx);

        // 对话框由 actions 拥有，必须每帧绘制，并先于附加功能窗口。
        self.prompt_ui(ctx);

        // 加密压缩包的密码模态置顶；取消或重试都不改变已打开的包。
        self.password_ui(ctx);

        // 带进度的后台任务弹窗，以及完成后必须确认的结果弹窗。
        self.task_ui(ctx);

        // 附加功能与 jobs 同样处理成功消息；成功返回路径即切换打开包。
        if let Some(result) = self.extra.show(ctx) {
            match result {
                Ok((message, path)) => {
                    self.status = message;
                    self.error = false;
                    if let Some(path) = path {
                        self.load(path, ctx);
                    }
                }
                Err(error) => {
                    self.status = format!("错误：{error}");
                    self.error = true;
                }
            }
            ctx.request_repaint();
        }

        // 草稿已消失（例如已提交压缩）：组件不会再接收选择结果，
        // 取消仍在途的压缩选择，避免迟到结果被当成新的压缩输入；
        // 在途的是「打开压缩包」时不受影响，用户已经明确要打开。
        if draft_before
            && !(self.jobs.has_pack_draft() || self.extra.accepts_pack_drop())
            && crate::native_pick::pending_mode(ctx) == Some(crate::native_pick::PickMode::Compress)
        {
            crate::native_pick::cancel(ctx);
        }

        // 合并解压面板由 merge 模块绘制；打开期间 blocked() 为真，其它操作都不可用。
        self.merge.show(ctx);

        // 右键「添加到已有 ZIP…」与拖入三选一：只在没有其它模态时处理。
        self.append_ui(ctx);

        // 游戏入口：有任何模态或后台任务在跑时一律禁用，绝不打断其它操作。
        let games_busy = self.busy
            || self.confirm.is_some()
            || self.jobs.active()
            || self.viewer.is_open()
            || self.extra.active()
            || self.more.active()
            || self.settings.is_open()
            || self.merge.active()
            || self.append_choice.is_some()
            || self.password.is_some();
        if let Some(path) = self.games.show(ctx, games_busy)
            && !games_busy
        {
            self.error = false;
            self.jobs.extract(vec![path]);
            ctx.request_repaint();
        }

        // 首页卡片自带拖入反馈；其它模态/忙碌才画全局遮罩。可编辑压缩草稿存在、
        // 或原生选择器在途时不画遮罩，否则拖入落不到窗口上。
        if self.archive.is_some() || self.blocked() {
            let drop_ready = self.can_drop_into_pack() || crate::native_pick::pending(ctx);
            if !drop_ready {
                dropzone::overlay(ctx, self.blocked() && !drop_ready);
            }
        }

        // 平台可能每帧重设像素缩放：末尾用零开销量把字号设置重新压回去。
        theme::sync_scale(ctx);

        if self.busy
            || self.confirm.is_some()
            || self.jobs.active()
            || self.extra.active()
            || self.more.active()
            || self.settings.is_open()
            || self.merge.active()
            || self.append_choice.is_some()
            || self.viewer.is_open()
            || self.games.modal()
            || self.password.is_some()
            || crate::native_pick::pending(ctx)
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

// winit 只在缓存的窗口级别发生变化时调用 SetWindowPos。系统实际置顶位
// 与缓存不一致时，重复发送 WindowLevel::Normal 无法恢复普通层级。
#[cfg(windows)]
fn restore_normal_z_order(frame: &eframe::Frame, lost_focus: bool) {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use std::ffi::c_void;
    type Hwnd = *mut c_void;
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOPMOST: i32 = 0x0008;
    const HWND_NOTOPMOST: Hwnd = -2_isize as Hwnd;
    const GW_HWNDPREV: u32 = 3;
    const GA_ROOTOWNER: u32 = 3;
    // SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOOWNERZORDER
    const KEEP_GEOMETRY_AND_FOCUS: u32 = 0x0013 | 0x0200;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongW(hwnd: Hwnd, index: i32) -> i32;
        fn GetForegroundWindow() -> Hwnd;
        fn GetAncestor(hwnd: Hwnd, flags: u32) -> Hwnd;
        fn GetWindow(hwnd: Hwnd, cmd: u32) -> Hwnd;
        fn SetWindowPos(
            hwnd: Hwnd,
            after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }
    let Ok(handle) = frame.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return;
    };
    let hwnd = win.hwnd.get() as Hwnd;
    // SAFETY: 仅在主窗口 UI 回调内使用借用的 HWND。其它窗口只查询，
    // 只移动本窗口的 Z 序，不激活、最小化或改变其它程序。
    unsafe {
        let pinned = GetWindowLongW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST != 0;
        if pinned {
            SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, KEEP_GEOMETRY_AND_FOCUS);
        }
        if !lost_focus && !pinned {
            return;
        }
        let foreground = GetForegroundWindow();
        if foreground.is_null()
            || foreground == hwnd
            || GetAncestor(foreground, GA_ROOTOWNER) == hwnd
            || GetWindowLongW(foreground, GWL_EXSTYLE) & WS_EX_TOPMOST != 0
        {
            return;
        }
        // 如果前台普通窗口已在上面，不改变现有堆叠次序。
        let mut above = foreground;
        for _ in 0..128 {
            above = GetWindow(above, GW_HWNDPREV);
            if above.is_null() {
                break;
            }
            if above == hwnd {
                if GetForegroundWindow() == foreground
                    && GetWindowLongW(foreground, GWL_EXSTYLE) & WS_EX_TOPMOST == 0
                {
                    SetWindowPos(hwnd, foreground, 0, 0, 0, 0, KEEP_GEOMETRY_AND_FOCUS);
                }
                break;
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // 「关闭窗口时最小化」：只在用户真的点退出（`quitting`）时才允许关闭，
        // 否则取消这次关闭并最小化窗口，任务与状态全部保留。
        if self.options.minimize_on_close
            && !self.quitting
            && ctx.input(|input| input.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        // 把当前窗口句柄交给游戏模块，供隐藏期间的 Win32 唤醒/恢复使用。
        self.games.attach(frame);
        #[cfg(windows)]
        if !self.prefs.topmost {
            let lost_focus = ctx.input(|i| {
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::WindowFocused(false)))
            });
            restore_normal_z_order(frame, lost_focus);
        }
        with_dialog_owner(frame, || self.render(ctx));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_prefs();
        // 仅在保留开关开启时才会写出路径；关闭时不写任何路径。
        self.save_history();
    }
}

/// 启动清理：`cleanup` 开启时在后台线程里调用 [`cache::clean`]，绝不阻塞首帧。
///
/// 只处理本程序自己登记过、创建进程已退出、未移交保留、无链接且内容未改动的
/// 临时项；无标记项、原包、分卷与用户文件一律保留。关闭开关时直接返回一个
/// 永不发送的通道，既不清理也不写盘。
fn start_cleanup(options: &options::Options, ctx: &egui::Context) -> Receiver<String> {
    let (tx, rx) = channel();
    if !options.cleanup {
        return rx;
    }
    let options = options.clone();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let report = cache::clean(&options);
        // 只有确实删除了内容才回报，避免每次启动都刷状态栏。
        if let Some(notice) = cleanup_notice(&report) {
            let _ = tx.send(notice);
            ctx.request_repaint();
        }
    });
    rx
}

/// 从 [`cache::clean`] 的报告里挑一行作启动提示；什么都没释放时返回 `None`。
///
/// 纯文本处理，不访问文件系统：只取「已释放」汇总行，绝不展示被保留项的细节。
fn cleanup_notice(report: &str) -> Option<String> {
    if report.contains("已释放 0 B（0 项）") {
        return None;
    }
    let summary = report
        .lines()
        .find(|line| line.starts_with("已释放"))
        .unwrap_or("缓存清理完成");
    Some(format!("启动清理：{summary}"))
}

/// 取回启动清理的结果（若有）：只写状态栏，不弹窗、不阻塞任何操作。
fn take_cleanup(app: &App) -> Option<String> {
    let mut report = None;
    while let Ok(message) = app.cleanup_rx.try_recv() {
        report = Some(message);
    }
    report
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let unit_name = UNITS[unit];
    format!("{value:.1} {unit_name}")
}

fn is_exe_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

/// 打开前的只读校验：普通压缩包直接放行；`.exe` 只有在确实是 ZIP 容器时才按压缩包浏览。
///
/// 这里只读取文件头尾判断签名，不创建进程、不调用 ShellExecute、不关联任何程序。
fn check_open_candidate(path: &Path) -> Result<(), String> {
    if !is_exe_path(path) || is_zip_container(path) {
        return Ok(());
    }
    Err(format!(
        "{} 不是 ZIP 型自解压包，已拒绝打开；NewZip 不会运行任何 EXE。",
        path.display()
    ))
}

/// 是否为 ZIP 容器（含自解压包）：开头是本地文件头，或尾部存在 EOCD 记录。
fn is_zip_container(path: &Path) -> bool {
    use std::io::{Read, Seek};

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0_u8; 4];
    let mut len = 0;
    while len < head.len() {
        match file.read(&mut head[len..]) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    let head = &head[..len];
    if head.starts_with(&ZIP_HEAD_SIGNATURE) || head.starts_with(&EOCD_SIGNATURE) {
        return true;
    }

    let Ok(size) = file.metadata().map(|meta| meta.len()) else {
        return false;
    };
    let start = size.saturating_sub(ZIP_TAIL_SCAN);
    if file.seek(std::io::SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if file.take(ZIP_TAIL_SCAN).read_to_end(&mut tail).is_err() {
        return false;
    }
    tail.windows(EOCD_SIGNATURE.len())
        .any(|window| window == EOCD_SIGNATURE.as_slice())
}

/// 可追加的目标准则：扩展名为 `.zip`、确实是文件、文件头尾确认是 ZIP 容器，
/// 且同目录下没有同名 `.z01` 传统分卷首卷。
///
/// 只读少量文件头尾；真正能否读取仍由后台的 `newzip::list` 决定，加密包会在加载时
/// 失败。传统分卷（`.z01` + `.zip`）的尾卷 `.zip` 绝不直接修改：它只是分卷组的
/// 一部分，直接写入会破坏整组数据。
fn appendable_zip(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let is_zip_name = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
    if !is_zip_name {
        return false;
    }
    if has_split_zip_first_volume(path) {
        return false;
    }
    // 必须是真正的 ZIP 容器：开头是本地文件头，或尾部存在 EOCD 记录。
    is_zip_container(path)
}

/// 同目录下是否存在与 `path` 同名的 `.z01` 传统分卷首卷（大小写不敏感）。
///
/// 只看文件名，不解析内容；完整连续性校验仍由分卷读取逻辑负责。
fn has_split_zip_first_volume(path: &Path) -> bool {
    path.with_extension("z01").is_file() || path.with_extension("Z01").is_file()
}

/// 一次拖放的路由结果：只记录下一步，不在这里执行任何文件操作。
#[derive(Clone, Debug, PartialEq, Eq)]
enum DropRoute {
    /// 打开已有归档（保留原有分类）。
    Open(PathBuf),
    /// 当前已打开可编辑 ZIP：弹出三选一，等用户决定。
    ChooseAppend(Vec<PathBuf>),
    /// 没有可追加目标：沿用原有打包流程。
    Pack(Vec<PathBuf>),
    /// 多个受支持压缩包，分别解压。
    ExtractMany(Vec<PathBuf>),
    /// 普通项目与压缩包混合，先询问处理方式。
    Mixed(Vec<PathBuf>),
    /// 明确拒绝。
    Reject(String),
}

/// 纯路由：普通文件/文件夹拖入已打开的可编辑 ZIP 时，先询问追加方式；
/// 打开归档、批量解压、混合包等原有分类保持不变。
fn route_drop(app: &App, paths: &[PathBuf]) -> DropRoute {
    match dropzone::classify(paths, app.blocked()) {
        dropzone::Action::Pack(path) => route_plain_drop(app, vec![path]),
        dropzone::Action::PackMany(items) => route_plain_drop(app, items),
        dropzone::Action::Open(path) => DropRoute::Open(path),
        dropzone::Action::ExtractMany(items) => DropRoute::ExtractMany(items),
        dropzone::Action::Mixed(items) => DropRoute::Mixed(items),
        dropzone::Action::Reject(msg) => DropRoute::Reject(msg),
    }
}

/// 只有当前包明确可编辑（普通单卷 `.zip`、默认 UTF-8 代码页）时才要求三选一；
/// 非默认代码页或其它容器一律保持原有打包行为，绝不主动建议追加。
fn route_plain_drop(app: &App, items: Vec<PathBuf>) -> DropRoute {
    match app.archive.as_deref() {
        Some(archive) if app.prefs.codepage == 0 && appendable_zip(archive) => {
            DropRoute::ChooseAppend(items)
        }
        _ => DropRoute::Pack(items),
    }
}

/// 打开条目时选择的入口（纯数据，便于单测；不执行任何操作）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenRoute {
    /// 预览器识别的图片/文本等。
    Viewer,
    /// 交给游戏模块——它自己还会弹一次确认框，绝不直接运行。
    Game,
    /// 让用户选择位置另存。
    Save,
    /// 以只读方式进入一个嵌套压缩包浏览层。
    Nested,
}

fn is_game_entry(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['/', '\\']);
    // 目录条目不是可执行的游戏文件。
    if trimmed.len() != name.len() {
        return false;
    }
    Path::new(trimmed)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn main() -> eframe::Result {
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1150.0, 780.0])
        .with_min_inner_size([800.0, 540.0])
        .with_title(APP_TITLE)
        .with_icon(art::window_icon())
        .with_drag_and_drop(true);
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        APP_TITLE,
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

/// 嵌套浏览的一层：进入该层时的归档路径与条目快照。
/// `archive` 是最外层真实路径或上一层的临时副本；`entries` 是进入该层时的条目列表，
/// 返回时直接恢复，避免重复读盘或丢失展开状态。
struct NestedLayer {
    archive: PathBuf,
    entries: Vec<newzip::EntryRef>,
}

impl NestedLayer {
    fn new(archive: PathBuf, entries: &[newzip::Entry]) -> Self {
        Self {
            archive,
            entries: entries.iter().map(newzip::EntryRef::from).collect(),
        }
    }
}

/// 读取失败时只把与密码有关的错误转成模态通知，其余错误保持原有失败路径。
fn classify_load_error(path: PathBuf, error: &anyhow::Error) -> Result<Msg, String> {
    let message = format!("{error:#}");
    if mentions_password(&message) {
        Ok(Msg::NeedPassword(path, message))
    } else {
        Err(message)
    }
}

fn mentions_password(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "encrypted",
        "encryption",
        "密码",
        "加密",
        "口令",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{DroppedFile, HoveredFile, RawInput};
    use std::time::{Duration, Instant};

    struct Fixture {
        _dir: tempfile::TempDir,
        archive: PathBuf,
    }

    /// 真实 ZIP：只含一个 `中文.txt`，可按任意扩展名写出（内容仍是 ZIP）。
    fn zip_named(name: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("中文.txt");
        std::fs::write(&input, "你好 NewZip").unwrap();
        let archive = dir.path().join(name);
        newzip::create(&archive, &input).unwrap();
        Fixture { _dir: dir, archive }
    }

    fn zip_fixture() -> Fixture {
        zip_named("中文.zip")
    }

    fn hovered(path: &std::path::Path) -> HoveredFile {
        HoveredFile {
            path: Some(path.to_path_buf()),
            ..Default::default()
        }
    }

    fn dropped(path: Option<PathBuf>) -> DroppedFile {
        DroppedFile {
            path,
            ..Default::default()
        }
    }

    /// 用真实 UI 代码跑一帧：`App::render` 与 `eframe::App::update` 共用同一实现。
    fn frame(
        ctx: &egui::Context,
        app: &mut App,
        hovered_files: Vec<HoveredFile>,
        dropped_files: Vec<DroppedFile>,
    ) {
        let raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 600.0),
            )),
            hovered_files,
            dropped_files,
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.render(ctx));
    }

    /// 收集一帧里所有文字，附带左上角坐标，供按文字定位并点击。
    ///
    /// 弹窗第一帧只做尺寸测算、不输出任何图形，所以这里连跑几帧再取最后一帧。
    fn frame_texts(ctx: &egui::Context, app: &mut App) -> Vec<(String, egui::Pos2)> {
        let raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run(raw.clone(), |ctx| app.render(ctx));
        for _ in 0..2 {
            output = ctx.run(raw.clone(), |ctx| app.render(ctx));
        }
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::epaint::Shape::Text(text) => Some((text.galley.text().to_owned(), text.pos)),
                _ => None,
            })
            .collect()
    }

    /// 在 `pos` 处真实点一次左键（移动 → 按下 → 松开）。
    fn click_at(ctx: &egui::Context, app: &mut App, pos: egui::Pos2) {
        for pressed in [true, false] {
            let mut raw = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 600.0),
                )),
                ..Default::default()
            };
            raw.events.push(egui::Event::PointerMoved(pos));
            raw.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            let _ = ctx.run(raw, |ctx| app.render(ctx));
        }
    }

    /// 真实按一次单键（按下 → 松开各一帧），与 `click_at` 一样走 `RawInput`。
    fn press_key(ctx: &egui::Context, app: &mut App, key: egui::Key) {
        for pressed in [true, false] {
            let mut raw = RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 600.0),
                )),
                ..Default::default()
            };
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            let _ = ctx.run(raw, |ctx| app.render(ctx));
        }
    }

    /// 有界等待后台加载完成，期间使用真实的 `App::poll`。
    fn wait_until_loaded(ctx: &egui::Context, app: &mut App) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            app.poll(ctx);
            if !app.busy {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// 带进度的后台任务：运行期间显示进度弹窗，结束后停在结果弹窗，
    /// 直到用户点「完成」——无论过了多久都不会自动消失。
    #[test]
    fn tracked_task_shows_progress_then_waits_for_confirmation() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        app.spawn_tracked(&ctx, "正在解压 1 个条目", {
            let gate = std::sync::Arc::clone(&gate);
            move |report| {
                report.report(1, 4, 4096);
                // 停在半路，等测试看过进度弹窗再放行。
                while !gate.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(("解压完成".to_owned(), "已解压 1 个条目".to_owned()))
            }
        });

        assert!(app.busy && app.tracked, "任务必须进入带进度的忙碌状态");
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.progress.files_total == 0 && Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            (
                app.progress.files_done,
                app.progress.files_total,
                app.progress.bytes
            ),
            (1, 4, 4096),
            "库的进度必须显示在弹窗里"
        );
        let texts = frame_texts(&ctx, &mut app);
        assert!(
            texts.iter().any(|(text, _)| text.contains("1 / 4 个文件")),
            "进度弹窗必须显示文件级进度：{texts:?}"
        );
        assert!(
            texts.iter().any(|(text, _)| text.contains("25%")),
            "进度弹窗必须显示百分比：{texts:?}"
        );
        assert!(app.blocked(), "任务运行期间其它操作不可用");

        gate.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.busy && Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.busy, "后台任务必须结束");
        assert!(app.confirm.is_some(), "完成后必须弹出结果确认框");
        assert!(app.blocked(), "确认前其它操作仍不可用");

        // 确认框不会自动消失。
        for _ in 0..5 {
            let _ = frame_texts(&ctx, &mut app);
            assert!(app.confirm.is_some(), "结果确认框不得自动关闭");
        }
        let texts = frame_texts(&ctx, &mut app);
        let done = texts
            .iter()
            .find(|(text, _)| text == "完成")
            .map(|(_, pos)| *pos)
            .unwrap_or_else(|| panic!("确认框必须有「完成」按钮：{texts:?}"));
        click_at(&ctx, &mut app, done + egui::vec2(4.0, 4.0));

        assert!(app.confirm.is_none(), "点「完成」后确认框才关闭");
        assert!(!app.blocked(), "确认后其它操作恢复可用");
    }

    /// 失败的任务同样必须弹确认框，不能只写状态栏了事。
    #[test]
    fn tracked_task_failure_still_requires_confirmation() {
        let ctx = egui::Context::default();
        let mut app = App::headless();

        app.spawn_tracked(&ctx, "正在解压 1 个条目", |_report| {
            Err("磁盘空间不足".to_owned())
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        while app.busy && Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.busy, "后台任务必须结束");
        let confirm = app.confirm.as_ref().expect("失败也必须弹确认框");
        assert!(!confirm.ok);
        assert!(confirm.message.contains("磁盘空间不足"));
        assert!(app.error, "失败时状态栏标红");
    }

    /// 结果确认框：回车与 Esc 都和点「完成」等价，不需要再去找按钮。
    #[test]
    fn task_confirm_closes_on_enter_or_escape() {
        for key in [egui::Key::Enter, egui::Key::Escape] {
            let ctx = egui::Context::default();
            let mut app = App::headless();
            app.spawn_tracked(&ctx, "正在解压 1 个条目", |_report| {
                Ok(("解压完成".to_owned(), "已解压 1 个条目".to_owned()))
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.busy && Instant::now() < deadline {
                app.poll(&ctx);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(app.confirm.is_some(), "完成后必须先弹确认框");
            let texts = frame_texts(&ctx, &mut app);
            assert!(
                texts.iter().any(|(text, _)| text.contains("回车或 Esc")),
                "确认框要写明键盘也能关闭：{texts:?}"
            );

            press_key(&ctx, &mut app, key);

            assert!(app.confirm.is_none(), "{key:?} 应关闭确认框");
            assert!(!app.blocked(), "{key:?} 关闭后其它操作恢复可用");
        }
    }

    /// 进度弹窗可以收起到右下角；收起后任务照常运行，结束后仍必须确认。
    #[test]
    fn tracked_task_can_be_folded_and_still_confirms() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        app.spawn_tracked(&ctx, "正在解压 1 个条目", {
            let gate = std::sync::Arc::clone(&gate);
            move |report| {
                report.report(1, 4, 4096);
                while !gate.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(("解压完成".to_owned(), "已解压 1 个条目".to_owned()))
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.progress.files_total == 0 && Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }

        // 点「后台运行」把弹窗收起来。
        let texts = frame_texts(&ctx, &mut app);
        let fold = texts
            .iter()
            .find(|(text, _)| text == "后台运行")
            .map(|(_, pos)| *pos)
            .unwrap_or_else(|| panic!("进度弹窗必须有「后台运行」按钮：{texts:?}"));
        click_at(&ctx, &mut app, fold + egui::vec2(4.0, 4.0));
        assert!(app.task_folded, "点「后台运行」后弹窗必须收起");

        let texts = frame_texts(&ctx, &mut app);
        assert!(
            texts.iter().any(|(text, _)| text.contains("展开")),
            "收起后必须留一条可展开的窄条：{texts:?}"
        );
        assert!(
            !texts.iter().any(|(text, _)| text.contains("1 / 4 个文件")),
            "收起后不再显示整块进度：{texts:?}"
        );

        gate.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.busy && Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.confirm.is_some(), "收起状态下完成后仍必须确认");
    }

    #[test]
    fn appendable_zip_rejects_renamed_and_missing_targets() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = zip_fixture();
        assert!(appendable_zip(&fixture.archive));

        let renamed = dir.path().join("改名.7z");
        std::fs::copy(&fixture.archive, &renamed).unwrap();
        // 内容仍是 ZIP：扩展名不是 .zip 时不允许追加。
        assert!(!appendable_zip(&renamed));

        let fake = dir.path().join("伪装.zip");
        std::fs::write(&fake, b"MZ\x90\x00").unwrap();
        assert!(!appendable_zip(&fake), "不是 ZIP 容器的内容不能追加");

        let rar = dir.path().join("其实是.rar.zip");
        std::fs::write(&rar, [b"Rar!\x1a\x07\x00".as_slice(), &[0u8; 8]].concat()).unwrap();
        assert!(!appendable_zip(&rar), "改名的 RAR 不能当作可追加 ZIP");

        let seven = dir.path().join("伪装2.zip");
        std::fs::write(
            &seven,
            [&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C][..], &[0u8; 8]].concat(),
        )
        .unwrap();
        assert!(!appendable_zip(&seven), "改名的 7Z 不能当作可追加 ZIP");
        assert!(!appendable_zip(&dir.path().join("不存在.zip")));
        assert!(!appendable_zip(dir.path()));
    }

    /// 传统分卷的主 `.zip` 尾卷不可直接修改：同目录存在同名 `.z01` 时一律拒绝。
    #[test]
    fn appendable_zip_rejects_traditional_split_main_zip() {
        let fixture = zip_fixture();
        let parent = fixture.archive.parent().unwrap();
        let stem = fixture
            .archive
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        std::fs::write(parent.join(format!("{stem}.z01")), b"PK\x07\x08split").unwrap();
        assert!(
            !appendable_zip(&fixture.archive),
            "有 .z01 首卷的主 .zip 不得直接追加"
        );

        // 换一个扩展名大小写不同的首卷名仍然拒绝。
        std::fs::remove_file(parent.join(format!("{stem}.z01"))).unwrap();
        std::fs::write(parent.join(format!("{stem}.Z01")), b"PK\x07\x08split").unwrap();
        assert!(!appendable_zip(&fixture.archive));

        // 首卷消失后，同一个单卷 .zip 恢复可追加。
        std::fs::remove_file(parent.join(format!("{stem}.Z01"))).unwrap();
        assert!(appendable_zip(&fixture.archive));

        // 别的包的 .z01 不影响当前包。
        std::fs::write(parent.join("别的.z01"), b"x").unwrap();
        assert!(appendable_zip(&fixture.archive));
    }

    /// 追加入口不再叠一层确认框：加载成功后直接写包并备份，界面进入忙碌状态。
    #[test]
    fn append_target_applies_directly_after_target_is_loaded() {
        let target = zip_fixture();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待追加 中文.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        // 本条测的是「追加不叠第二次确认」；备份位置提示有自己的用例，这里先关掉，
        // 免得一次运行只提示一次的提示框混进追加流程的断言里。
        app.options.backup_prompt = false;

        app.load(target.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert_eq!(app.files.len(), 1);

        app.append_to_target(&ctx, input);
        assert!(
            !app.extra.prompt.active(),
            "追加不应再弹二次确认框：{}",
            app.status
        );
        assert!(!app.error, "{}", app.status);
        assert!(wait_until_loaded(&ctx, &mut app), "async change timed out");

        assert!(!app.error, "{}", app.status);
        assert_eq!(app.files.len(), 2, "加载完成后应已直接写入新条目");
        assert!(
            target.archive.with_extension("zip.bak").exists(),
            "修改前必须已备份原包"
        );
    }

    /// 拖放路由：已打开可编辑 ZIP 时普通项目走三选一，其它分类保持原样。
    #[test]
    fn drop_routes_plain_items_to_append_choice_only_for_writable_zip() {
        let target = zip_fixture();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("新增.txt");
        std::fs::write(&file, b"x").unwrap();
        let folder = dir.path().join("照片");
        std::fs::create_dir_all(&folder).unwrap();
        let ctx = egui::Context::default();
        let mut app = App::headless();

        // 没有打开任何包：普通项目仍按原有方式打包。
        assert_eq!(
            route_drop(&app, std::slice::from_ref(&file)),
            DropRoute::Pack(vec![file.clone()])
        );

        app.load(target.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert_eq!(
            route_drop(&app, std::slice::from_ref(&file)),
            DropRoute::ChooseAppend(vec![file.clone()]),
            "单个普通文件应询问追加方式"
        );
        assert_eq!(
            route_drop(&app, std::slice::from_ref(&folder)),
            DropRoute::ChooseAppend(vec![folder.clone()]),
            "文件夹应询问追加方式"
        );
        assert_eq!(
            route_drop(&app, &[file.clone(), folder.clone()]),
            DropRoute::ChooseAppend(vec![file, folder]),
            "多个普通项目同样需要选择"
        );

        // 打开的是不可编辑的容器时仍按原逻辑打包，绝不尝试追加。
        let other = zip_named("示例.exe");
        app.load(other.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        let another = dir.path().join("另一个.txt");
        std::fs::write(&another, b"y").unwrap();
        assert_eq!(
            route_drop(&app, std::slice::from_ref(&another)),
            DropRoute::Pack(vec![another.clone()]),
            "不可编辑容器不能走追加"
        );

        // 非默认代码页浏览时不主动建议追加，沿用原有打包流程。
        app.load(target.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app));
        app.prefs.codepage = 936;
        assert_eq!(
            route_drop(&app, std::slice::from_ref(&another)),
            DropRoute::Pack(vec![another.clone()]),
            "非默认代码页不得建议追加"
        );
        app.prefs.codepage = 0;

        // 传统分卷的主 .zip 尾卷不得直接修改，拖入普通项目仍按原逻辑打包。
        let stem = target
            .archive
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let first = target.archive.with_file_name(format!("{stem}.z01"));
        std::fs::write(&first, b"PK\x07\x08split").unwrap();
        assert_eq!(
            route_drop(&app, std::slice::from_ref(&another)),
            DropRoute::Pack(vec![another]),
            "传统分卷主 .zip 不能走追加"
        );
    }

    /// 右键追加：后台列出的必须正是所选目标；成功匹配才直接写入，不叠二次确认。
    #[test]
    fn append_waits_for_matching_background_listing() {
        let target = zip_fixture();
        let other = zip_named("别的.zip");
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待追加.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        // 备份位置提示单独覆盖；这里只验证追加不再叠加确认。
        app.options.backup_prompt = false;

        // 选好目标后只登记暂存并走后台加载；加载完成前不得改包。
        app.append_after_load = Some((target.archive.clone(), input.clone()));
        app.load(target.archive.clone(), &ctx);
        assert!(app.busy, "必须在后台线程读取目标");
        assert!(!app.extra.prompt.active(), "追加不再需要二次确认");
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert!(app.append_after_load.is_none());
        // 匹配成功：加载完成后紧接着执行写入，同样不弹确认框。
        assert!(wait_until_loaded(&ctx, &mut app), "async change timed out");
        assert!(!app.extra.prompt.active(), "追加不再需要二次确认");
        assert!(!app.error, "{}", app.status);
        assert_eq!(app.files.len(), 2, "成功匹配后必须直接写入新条目");

        // 后台列出的不是所选目标：放弃追加，不写包，暂存清空。
        let mut app = App::headless();
        app.append_after_load = Some((target.archive.clone(), input.clone()));
        app.tx
            .send(Msg::Listed(other.archive.clone(), Vec::new()))
            .unwrap();
        app.poll(&ctx);
        assert!(!app.extra.prompt.active(), "目标不匹配时不得追加");
        assert!(app.append_after_load.is_none());
        assert!(app.error, "{}", app.status);

        // 加载失败：暂存清空，不写包。
        let mut app = App::headless();
        app.append_after_load = Some((target.archive.clone(), input));
        app.tx.send(Msg::Failed("读取失败".to_owned())).unwrap();
        app.poll(&ctx);
        assert!(!app.extra.prompt.active(), "加载失败时不得追加");
        assert!(app.append_after_load.is_none());
        assert!(app.error);
    }

    /// 拖入归档本身仍走打开流程，不因已打开 ZIP 而变成追加。
    #[test]
    fn dropping_an_archive_still_opens_it() {
        let target = zip_fixture();
        let second = zip_named("另一个.zip");
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.load(target.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");

        assert_eq!(
            route_drop(&app, std::slice::from_ref(&second.archive)),
            DropRoute::Open(second.archive.clone())
        );
    }

    /// 可编辑压缩草稿存在时，真实 egui 拖入直接并入草稿：重复项去重，不再二次追加；
    /// 忙碌等其它模态下不得接收拖入。
    #[test]
    fn pack_draft_accepts_real_egui_drop_dedup_and_rejects_other_modal() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, b"a").unwrap();
        let b = dir.path().join("b.txt");
        std::fs::write(&b, b"b").unwrap();

        // 先登记一个可编辑压缩草稿（jobs 的 pack 面板）。
        app.jobs.pack(vec![a]);

        // 真实拖入：b 并入草稿。
        frame(&ctx, &mut app, Vec::new(), vec![dropped(Some(b.clone()))]);

        // 重复项：b 已在草稿里，再次追加必须返回 false（去重）。
        assert!(!app.jobs.append_pack_inputs(vec![b]), "重复拖入必须去重");

        // 忙碌时不得接收拖入。
        app.busy = true;
        assert!(!app.can_drop_into_pack(), "忙碌时不得接收拖入");
    }

    /// 原生选择器在途时拖入：取消在途的选择，拖入项（含 .zip）按默认格式进入
    /// jobs 压缩草稿而绝不解压；随后拖入普通文件则追加到同一草稿。
    #[test]
    fn drop_while_native_pick_pending_packs_instead_of_extracting() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let dir = tempfile::tempdir().unwrap();
        let fixture = zip_fixture();

        // 模拟系统选择器已经打开：只建立会话，不弹任何窗口。
        let _pending_tx = crate::native_pick::install_pending_for_test();
        assert!(crate::native_pick::pending(&ctx), "测试前必须处于选择中");

        // 从系统选择器样式拖入一个 .zip：先取消在途选择，再按默认格式压缩。
        let raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 600.0),
            )),
            dropped_files: vec![dropped(Some(fixture.archive.clone()))],
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.handle_dropped(ctx));

        assert!(
            !crate::native_pick::pending(&ctx),
            "拖入必须取消在途的系统选择"
        );
        assert!(
            app.jobs.has_pack_draft(),
            "拖入项必须进入压缩草稿：{}",
            app.status
        );
        assert!(
            app.jobs.draft_extract_archives().is_none(),
            ".zip 拖入不得登记解压草稿"
        );
        assert!(app.archive.is_none(), ".zip 拖入不得被打开");
        assert!(!app.busy, "不得自动启动任何后台任务");

        // 草稿打开后再次拖入普通文件：追加进同一草稿，状态栏给出条数。
        let plain = dir.path().join("补充.txt");
        std::fs::write(&plain, b"b").unwrap();
        let raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 600.0),
            )),
            dropped_files: vec![dropped(Some(plain.clone()))],
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.handle_dropped(ctx));

        assert!(!app.error, "{}", app.status);
        assert_eq!(app.status, "已把 1 个拖入项目加入压缩草稿");
        assert!(app.jobs.has_pack_draft(), "追加后草稿仍在");
        assert!(app.archive.is_none());
    }

    /// Ctrl+O（打开压缩包）非模态在途时拖入 .zip：立即取消在途选择并马上按普通路由
    /// 打开该压缩包，绝不当成「选择压缩输入」去建草稿；普通文件拖入则建压缩草稿。
    #[test]
    fn ctrl_o_pending_drop_routes_by_session_mode() {
        use crate::native_pick::{PickMode, install_pending_mode_for_test};

        let fixture = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let _pending = install_pending_mode_for_test(PickMode::OpenArchive);
        assert_eq!(
            crate::native_pick::pending_mode(&ctx),
            Some(PickMode::OpenArchive),
            "Ctrl+O 必须登记为打开压缩包会话"
        );

        frame(
            &ctx,
            &mut app,
            Vec::new(),
            vec![dropped(Some(fixture.archive.clone()))],
        );
        assert!(
            !crate::native_pick::pending(&ctx),
            "拖入必须立即取消在途的打开选择"
        );
        assert!(
            !app.jobs.has_pack_draft() && !app.extra.accepts_pack_drop(),
            "打开模式下的 .zip 拖入不得转成压缩草稿：{}",
            app.status
        );
        assert!(app.busy, "拖入压缩包必须马上开始后台读取");
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert_eq!(app.archive.as_deref(), Some(fixture.archive.as_path()));
        assert_eq!(app.files.len(), 1);

        // 打开模式在途时拖入普通文件：沿用普通路由建压缩草稿，不打开任何包。
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("普通.txt");
        std::fs::write(&plain, b"x").unwrap();
        let mut app = App::headless();
        let _pending = install_pending_mode_for_test(PickMode::OpenArchive);
        frame(&ctx, &mut app, Vec::new(), vec![dropped(Some(plain))]);
        assert!(!crate::native_pick::pending(&ctx));
        assert!(
            app.jobs.has_pack_draft(),
            "普通文件拖入必须建压缩草稿：{}",
            app.status
        );
        assert!(app.archive.is_none(), "普通文件不得被打开");
        assert!(!app.busy, "登记草稿不得自动开始任务");
    }

    /// 压缩选择在途时拖入仍强制压缩；迟到的打开模式结果不会被当成压缩输入。
    #[test]
    fn pick_results_follow_their_session_mode() {
        use crate::native_pick::{
            PickMode, install_pending_mode_for_test, pending, pending_mode, take_with_mode,
        };

        // 压缩选择模式：拖入 .zip 仍只压缩，不打开。
        let fixture = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let _pending = install_pending_mode_for_test(PickMode::Compress);
        frame(
            &ctx,
            &mut app,
            Vec::new(),
            vec![dropped(Some(fixture.archive.clone()))],
        );
        assert!(!pending(&ctx));
        assert!(app.jobs.has_pack_draft(), "{}", app.status);
        assert!(app.archive.is_none(), "压缩模式拖入不得被打开");
        assert!(!app.busy);

        // 迟到的打开结果：上下文里取回时带着 OpenArchive 用途。
        let tx = install_pending_mode_for_test(PickMode::OpenArchive);
        tx.send(Ok(vec![fixture.archive.clone()])).unwrap();
        let (mode, result) = take_with_mode(&ctx).expect("结果已就绪");
        assert_eq!(mode, PickMode::OpenArchive);
        assert_eq!(result.unwrap(), vec![fixture.archive.clone()]);
        assert!(!pending(&ctx));

        // 界面上同样按用途分流：打开结果走 check_open_candidate + load，不建草稿。
        let mut app = App::headless();
        let tx = install_pending_mode_for_test(PickMode::OpenArchive);
        tx.send(Ok(vec![fixture.archive.clone()])).unwrap();
        frame(&ctx, &mut app, Vec::new(), Vec::new());
        assert!(!pending(&ctx), "取回结果后会话必须结束");
        assert!(app.busy, "打开结果必须马上开始后台读取");
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert_eq!(app.archive.as_deref(), Some(fixture.archive.as_path()));
        assert!(!app.jobs.has_pack_draft(), "打开结果不得转成压缩草稿");

        // 已取消的会话：结果无处可送，不会被任何草稿取走。
        let tx = install_pending_mode_for_test(PickMode::OpenArchive);
        crate::native_pick::cancel(&ctx);
        assert_eq!(pending_mode(&ctx), None);
        assert!(tx.send(Ok(vec![fixture.archive.clone()])).is_err());
        let mut app = App::headless();
        frame(&ctx, &mut app, Vec::new(), Vec::new());
        assert!(app.archive.is_none(), "取消后不得打开任何东西");
        assert!(!app.jobs.has_pack_draft(), "取消后不得建草稿");
        assert!(!app.busy);
        assert_eq!(app.status, "就绪", "取消不改状态栏");
    }

    /// 普通文件 + 目录混合拖入：没有可追加目标时进入压缩分流（pack_with_defaults）。
    #[test]
    fn mixed_plain_drop_routes_to_pack() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("普通.txt");
        std::fs::write(&file, b"x").unwrap();
        let folder = dir.path().join("照片");
        std::fs::create_dir_all(&folder).unwrap();
        let app = App::headless();

        let route = route_drop(&app, &[file.clone(), folder.clone()]);
        assert!(
            matches!(route, DropRoute::Pack(_)),
            "混合拖入应进入压缩：{route:?}"
        );
        match route {
            DropRoute::Pack(items) => {
                assert_eq!(items.len(), 2);
                assert!(items.contains(&file));
                assert!(items.contains(&folder));
            }
            _ => unreachable!(),
        }
    }

    /// 压缩包拖入仍走打开分类，绝不进入压缩或追加。
    #[test]
    fn archive_drop_routes_to_open_not_pack() {
        let fixture = zip_fixture();
        let app = App::headless();
        let route = route_drop(&app, std::slice::from_ref(&fixture.archive));
        assert_eq!(
            route,
            DropRoute::Open(fixture.archive.clone()),
            "压缩包拖入必须走打开"
        );
    }

    /// 新增启动开关：合法路径正确路由，缺参/相对路径/错误目标一律拒绝且没有副作用。
    #[test]
    fn new_switches_route_strictly_without_side_effects() {
        let fixture = zip_fixture();
        let archive = fixture.archive.clone();
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("普通.txt");
        std::fs::write(&plain, b"newzip").unwrap();

        let here = OsString::from(EXTRACT_HERE_SWITCH);
        let named = OsString::from(EXTRACT_NAMED_SWITCH);
        let append = OsString::from(APPEND_ZIP_SWITCH);

        assert_eq!(
            route_args(vec![here.clone(), archive.clone().into_os_string()]),
            Startup::ExtractHere(archive.clone())
        );
        assert_eq!(
            route_args(vec![named.clone(), archive.clone().into_os_string()]),
            Startup::ExtractNamed(archive.clone())
        );
        assert_eq!(
            route_args(vec![append.clone(), plain.clone().into_os_string()]),
            Startup::AppendZip(plain.clone())
        );
        assert_eq!(
            route_args(vec![append.clone(), dir.path().as_os_str().to_owned()]),
            Startup::AppendZip(dir.path().to_path_buf())
        );

        // 缺参：要有明确说明而不是当成打开路径。
        for switch in [&here, &named, &append] {
            let routed = route_args(vec![switch.clone()]);
            match routed {
                Startup::Invalid(message) => {
                    assert!(message.contains(switch.to_str().unwrap()), "{message}")
                }
                other => panic!("{switch:?} 缺参必须拒绝：{other:?}"),
            }
        }
        // 相对路径与未知开关一律拒绝。
        assert!(matches!(
            route_args(vec![here.clone(), OsString::from(r"relative\a.zip")]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![append.clone(), OsString::from(r"relative\a.txt")]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![OsString::from("--append"), plain.into_os_string()]),
            Startup::Invalid(_)
        ));
        // 解压类开关只接受受支持压缩包：普通文件与文件夹都被拒绝。
        for switch in [&here, &named] {
            assert!(matches!(
                route_args(vec![switch.clone(), dir.path().as_os_str().to_owned()]),
                Startup::Invalid(_)
            ));
            let note = dir.path().join("说明.txt");
            std::fs::write(&note, b"newzip").unwrap();
            assert!(matches!(
                route_args(vec![switch.clone(), note.into_os_string()]),
                Startup::Invalid(_)
            ));
        }
        assert!(fixture.archive.is_file(), "路由不能改动压缩包");
    }

    /// 新开关只预填或登记草稿：不自动解压、不创建目录、不修改任何压缩包。
    #[test]
    fn new_startup_routes_register_drafts_only() {
        let fixture = zip_fixture();
        let ctx = egui::Context::default();

        let mut app = App::headless();
        app.apply_startup(Startup::ExtractHere(fixture.archive.clone()), &ctx);
        assert!(app.merge.active(), "解压到此处必须打开合并解压面板");
        assert!(!app.busy, "不得自动开始后台任务");
        assert!(app.archive.is_none(), "预填目标不等于打开压缩包");

        let mut app = App::headless();
        app.apply_startup(Startup::ExtractNamed(fixture.archive.clone()), &ctx);
        assert!(app.jobs.active(), "同名解压必须登记草稿等待确认");
        assert!(!app.busy);
        assert!(!app.error, "{}", app.status);
        assert!(app.status.contains("确认"), "{}", app.status);
        let expected = fixture
            .archive
            .with_extension("")
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(
            !fixture.archive.parent().unwrap().join(&expected).exists(),
            "登记草稿不得创建任何目录"
        );

        // 追加：登记说明但尚未选择目标 ZIP，不修改任何文件。
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待追加.txt");
        std::fs::write(&input, b"x").unwrap();
        let before = std::fs::metadata(&fixture.archive).unwrap().len();
        let mut app = App::headless();
        app.apply_startup(Startup::AppendZip(input), &ctx);
        assert!(app.archive.is_none(), "未选择目标前不得切换压缩包");
        assert!(!app.busy);
        assert_eq!(std::fs::metadata(&fixture.archive).unwrap().len(), before);
    }

    /// `--pack-preset`：只认 `--pack-preset <1..=8> <绝对路径>`，编号必须是规范十进制数。
    #[test]
    fn preset_switch_routes_only_with_a_valid_number() {
        let fixture = zip_fixture();
        let archive = fixture.archive.clone();
        let switch = OsString::from(PRESET_SWITCH);
        let route = |number: &str, target: &OsStr| {
            route_args(vec![
                switch.clone(),
                OsString::from(number),
                target.to_owned(),
            ])
        };

        assert_eq!(
            route("1", archive.as_os_str()),
            Startup::PackPreset(1, archive.clone())
        );
        assert_eq!(
            route("8", archive.as_os_str()),
            Startup::PackPreset(8, archive.clone())
        );

        // 越界、非数字、非规范写法（前导零、加号、负数、空串）一律拒绝。
        for bad in ["0", "9", "01", "+1", "-1", "", "1.0", "0x1", "一"] {
            assert!(
                matches!(route(bad, archive.as_os_str()), Startup::Invalid(_)),
                "{bad:?} 必须拒绝"
            );
        }
        // 两段形式缺少编号、三段但开关不对、路径相对或不存在，都只报错。
        assert!(matches!(
            route_args(vec![switch.clone(), archive.as_os_str().to_owned()]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![
                OsString::from("--pack-preset-x"),
                OsString::from("1"),
                archive.as_os_str().to_owned(),
            ]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route("1", OsStr::new(r"relative\a.zip")),
            Startup::Invalid(_)
        ));
        let missing = tempfile::tempdir()
            .unwrap()
            .path()
            .join("不存在.zip")
            .into_os_string();
        assert!(matches!(route("1", &missing), Startup::Invalid(_)));
        // 四个参数同样拒绝，绝不丢弃多余项。
        assert!(matches!(
            route_args(vec![
                switch,
                OsString::from("1"),
                archive.as_os_str().to_owned(),
                archive.as_os_str().to_owned(),
            ]),
            Startup::Invalid(_)
        ));
        assert!(fixture.archive.is_file(), "路由不能改动压缩包");
    }

    /// 预设压缩只登记草稿：编号在本地预设里不存在时只报错，绝不开始压缩。
    #[test]
    fn preset_startup_registers_a_draft_or_reports_a_missing_preset() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待压缩.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let ctx = egui::Context::default();

        // 编号不存在（测试环境没有预设文件）：报错、不开草稿、不起任务。
        let mut app = App::headless();
        app.apply_startup(Startup::PackPreset(3, input.clone()), &ctx);
        assert!(app.error, "缺少预设时必须报错");
        assert!(app.status.contains('3'), "{}", app.status);
        assert!(!app.extra.active(), "不得打开压缩面板");
        assert!(!app.busy, "不得自动开始后台任务");
    }

    #[test]
    fn hover_does_not_open_and_drop_loads_real_zip() {
        let fixture = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();

        frame(&ctx, &mut app, vec![hovered(&fixture.archive)], Vec::new());
        assert!(!app.busy, "hover must not start a task");
        assert!(app.archive.is_none(), "hover must not open the archive");
        assert!(app.files.is_empty());
        assert!(!app.error);

        frame(
            &ctx,
            &mut app,
            Vec::new(),
            vec![dropped(Some(fixture.archive.clone()))],
        );
        assert!(app.busy, "drop should trigger an async load");
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");

        assert_eq!(app.archive.as_deref(), Some(fixture.archive.as_path()));
        assert_eq!(app.files.len(), 1);
        assert_eq!(app.files[0].name, "中文.txt");
        assert_eq!(app.files[0].size, "你好 NewZip".len() as u64);
        assert!(!app.busy);
        assert!(!app.error);
        assert!(app.status.contains('1'), "{}", app.status);
    }

    /// 7Z / RAR 扩展名现在与 ZIP 一样直接打开；测试只用真实 ZIP 内容，不弹任何原生对话框。
    #[test]
    fn seven_z_and_rar_extensions_open_without_dialogs() {
        for name in ["示例.7z", "示例.RAR"] {
            let fixture = zip_named(name);
            let ctx = egui::Context::default();
            let mut app = App::headless();

            frame(
                &ctx,
                &mut app,
                Vec::new(),
                vec![dropped(Some(fixture.archive.clone()))],
            );
            assert!(app.busy, "{name}: drop should start async load");
            assert!(
                wait_until_loaded(&ctx, &mut app),
                "{name}: async load timed out"
            );

            assert_eq!(app.archive.as_deref(), Some(fixture.archive.as_path()));
            assert_eq!(app.files.len(), 1);
            assert_eq!(app.files[0].name, "中文.txt");
            assert!(!app.error, "{name}: {}", app.status);
            assert!(!app.busy);
        }
    }

    /// 多项拖入现在分类为批量动作；这里只验证纯分类结果，避免测试触发原生对话框。
    #[test]
    fn multiple_drops_map_to_batch_actions_without_dialogs() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        assert_eq!(
            dropzone::classify(&[a.clone(), b.clone()], false),
            dropzone::Action::PackMany(vec![a.clone(), b.clone()])
        );

        let one = dir.path().join("one.zip");
        let two = dir.path().join("two.7z");
        let three = dir.path().join("three.rar");
        let four = dir.path().join("four.tar.gz");
        let five = dir.path().join("five.001");
        for path in [&one, &two, &three, &four, &five] {
            std::fs::write(path, b"not needed for classification").unwrap();
        }
        assert_eq!(
            dropzone::classify(
                &[
                    one.clone(),
                    two.clone(),
                    three.clone(),
                    four.clone(),
                    five.clone()
                ],
                false
            ),
            dropzone::Action::ExtractMany(vec![one.clone(), two, three, four, five])
        );

        assert_eq!(
            dropzone::classify(&[a, one], false),
            dropzone::Action::Mixed(vec![dir.path().join("a.txt"), dir.path().join("one.zip")])
        );
    }

    #[test]
    fn unsupported_archive_is_rejected_without_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let ace = dir.path().join("legacy.ace");
        std::fs::write(&ace, b"not a zip").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::headless();

        frame(&ctx, &mut app, Vec::new(), vec![dropped(Some(ace))]);
        assert!(
            !app.busy,
            "rejection must not start a task or open a dialog"
        );
        assert!(app.archive.is_none());
        assert!(app.files.is_empty());
        assert!(app.error);
        assert!(
            app.status.contains("不支持") && app.status.contains("ACE"),
            "{}",
            app.status
        );
    }

    #[test]
    fn mixed_batch_with_missing_path_is_rejected_as_a_whole() {
        let fixture = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();

        // 一个可用 ZIP + 一个无本地路径的拖入项：整批拒绝，绝不只处理可用项。
        frame(
            &ctx,
            &mut app,
            Vec::new(),
            vec![dropped(Some(fixture.archive)), dropped(None)],
        );
        assert!(!app.busy, "mixed batch must not start a partial load");
        assert!(app.archive.is_none());
        assert!(app.files.is_empty());
        assert!(app.error);
        assert!(app.status.contains("无法获取本地路径"), "{}", app.status);
    }

    /// 自解压包入口只做只读校验：真 ZIP 容器放行，原生 EXE 直接拒绝且不产生任何进程。
    #[test]
    fn exe_candidates_are_accepted_only_as_read_only_zip_containers() {
        let fixture = zip_named("示例.exe");
        assert!(is_zip_container(&fixture.archive));
        assert!(check_open_candidate(&fixture.archive).is_ok());

        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("原生程序.exe");
        std::fs::write(&program, b"MZ\x90\x00 native binary payload").unwrap();
        assert!(!is_zip_container(&program));
        let refused = check_open_candidate(&program).unwrap_err();
        assert!(refused.contains("不会运行"), "{refused}");

        assert!(!is_exe_path(&dir.path().join("普通.zip")));
        assert!(check_open_candidate(&dir.path().join("普通.zip")).is_ok());
    }

    #[test]
    fn only_exe_entries_are_dispatched_to_games() {
        assert!(is_game_entry("game.EXE"));
        assert!(!is_game_entry("game.exe/"));
        assert!(!is_game_entry("readme.md"));
        assert!(!is_game_entry("rom.nes"));
        assert!(!is_game_entry("notes.txt"));
    }

    /// `.exe` 只有在实验性功能开启时才进入游戏确认框；关闭时一律按普通文件另存。
    #[test]
    fn exe_entries_need_experimental_option_before_reaching_games() {
        let mut app = App::headless();
        assert!(!app.options.experimental);
        assert_eq!(app.open_route("game.exe"), OpenRoute::Save);
        assert_eq!(app.open_route("GAME.EXE"), OpenRoute::Save);
        assert_eq!(app.open_route("readme.txt"), OpenRoute::Save);
        // 实验性功能只放开 .exe，其余条目路由不变，也绝不影响预览器优先级。
        app.options.experimental = true;
        assert_eq!(app.open_route("game.exe"), OpenRoute::Game);
        assert_eq!(app.open_route("readme.txt"), OpenRoute::Save);
        assert_eq!(app.open_route("game.exe/"), OpenRoute::Save);
        app.options.experimental = false;
        assert_eq!(app.open_route("game.exe"), OpenRoute::Save);
    }

    /// 从文件菜单打开并成功列出的 ZIP 型 EXE：Ctrl+E 走专用入口，不会再被扩展名跳过。
    #[test]
    fn extract_shortcut_accepts_the_loaded_zip_exe() {
        let fixture = zip_named("示例.exe");
        assert!(check_open_candidate(&fixture.archive).is_ok());
        let ctx = egui::Context::default();
        let mut app = App::headless();

        app.load(fixture.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert_eq!(app.files.len(), 1, "{}", app.status);
        assert!(!app.error, "{}", app.status);

        app.pick_extract(&ctx);
        assert_eq!(
            app.jobs.draft_extract_archives(),
            Some(vec![fixture.archive.clone()]),
            "已列出的压缩包必须整包解压，不得按扩展名识别为跳过项"
        );
        assert!(
            fixture.archive.is_file(),
            "登记解压不会执行、改名或删除该 EXE"
        );
    }

    /// 启动路由纯测试：只解析参数，不写注册表、不创建进程、不弹原生对话框。
    #[test]
    fn startup_args_route_strictly_without_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待压缩 中文.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let fixture = zip_fixture();
        let archive = fixture.archive.clone();

        assert_eq!(route_args(Vec::new()), Startup::Empty);
        // 原有打开入口：单个文件参数照旧打开。
        assert_eq!(
            route_args(vec![input.clone().into_os_string()]),
            Startup::Open(input.clone())
        );
        assert_eq!(
            route_args(vec![archive.clone().into_os_string()]),
            Startup::Open(archive.clone())
        );

        let pack = OsString::from(PACK_SWITCH);
        let extract = OsString::from(EXTRACT_SWITCH);
        assert_eq!(
            route_args(vec![pack.clone(), input.clone().into_os_string()]),
            Startup::Pack(input.clone())
        );
        // 文件夹也是合法的压缩输入。
        assert_eq!(
            route_args(vec![pack.clone(), dir.path().as_os_str().to_owned()]),
            Startup::Pack(dir.path().to_path_buf())
        );
        assert_eq!(
            route_args(vec![extract.clone(), archive.clone().into_os_string()]),
            Startup::Extract(archive.clone())
        );

        // 缺少路径、未知开关、多余参数、相对路径、开关当路径都必须被拒绝。
        assert!(matches!(
            route_args(vec![pack.clone()]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![extract.clone()]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![
                OsString::from("--delete"),
                archive.clone().into_os_string()
            ]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![
                pack.clone(),
                archive.clone().into_os_string(),
                OsString::from("extra")
            ]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![pack.clone(), OsString::from(r"relative\待压缩.txt")]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![
                OsString::from("--pack --pack"),
                input.clone().into_os_string()
            ]),
            Startup::Invalid(_)
        ));
        // 不存在的路径、以及被当作打包目标的开关都不能通过。
        assert!(matches!(
            route_args(vec![
                pack.clone(),
                dir.path().join("不存在.txt").into_os_string()
            ]),
            Startup::Invalid(_)
        ));
        assert!(matches!(
            route_args(vec![pack.clone(), OsString::from(EXTRACT_SWITCH)]),
            Startup::Invalid(_)
        ));

        // 解压只接受受支持的压缩包扩展名，普通文件与文件夹都被拒绝。
        let note = dir.path().join("说明.txt");
        std::fs::write(&note, b"newzip").unwrap();
        let refused = route_args(vec![extract.clone(), note.into_os_string()]);
        match refused {
            Startup::Invalid(message) => assert!(message.contains("压缩包"), "{message}"),
            other => panic!("普通文件不能作为解压目标：{other:?}"),
        }
        assert!(matches!(
            route_args(vec![extract, dir.path().as_os_str().to_owned()]),
            Startup::Invalid(_)
        ));
    }

    /// 启动路由只登记草稿：不自动压缩、不自动解压、不删除原包、不启动任务。
    #[test]
    fn startup_pack_and_extract_only_register_drafts() {
        let ctx = egui::Context::default();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待压缩 中文.txt");
        std::fs::write(&input, b"newzip").unwrap();

        let mut app = App::headless();
        app.apply_startup(Startup::Pack(input.clone()), &ctx);
        assert!(app.jobs.active(), "压缩请求必须登记草稿等待用户确认");
        assert!(app.archive.is_none());
        assert!(!app.busy, "不得自动启动任何后台任务");
        assert!(!app.error, "{}", app.status);
        assert!(app.status.contains("确认"), "{}", app.status);
        assert!(
            !dir.path().join("待压缩 中文.zip").exists(),
            "不得自动创建压缩包"
        );

        let fixture = zip_fixture();
        let mut app = App::headless();
        app.apply_startup(Startup::Extract(fixture.archive.clone()), &ctx);
        assert_eq!(
            app.jobs.draft_extract_archives(),
            Some(vec![fixture.archive.clone()]),
            "解压请求只能登记草稿"
        );
        assert!(fixture.archive.is_file(), "登记解压不会执行、删除或改名");
        assert!(app.archive.is_none());
        assert!(!app.busy);
        assert!(!app.error, "{}", app.status);
        assert!(app.status.contains("不会删除原压缩包"), "{}", app.status);

        // 无效参数只报告原因，不登记任何草稿，也不碰任何文件。
        let mut app = App::headless();
        app.apply_startup(Startup::Invalid("测试参数".to_owned()), &ctx);
        assert!(!app.jobs.active());
        assert!(app.error);
        assert!(app.status.contains("启动参数无效"), "{}", app.status);
        assert!(app.status.contains("测试参数"), "{}", app.status);
    }

    /// 体积只在打开成功后计算并缓存：状态栏不再每帧读元数据或扫分卷；单卷沿用
    /// 原样，多卷显示卷数与合计字节，计算失败或关闭时绝不沿用旧值。
    #[test]
    fn footprint_is_measured_once_and_never_reused_across_archives() {
        let fixture = zip_fixture();
        let len = std::fs::metadata(&fixture.archive).unwrap().len();
        let ctx = egui::Context::default();
        let mut app = App::headless();

        assert_eq!(app.status_counts(), "", "没有当前包时不显示任何包计数");

        app.load(fixture.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert_eq!(
            app.footprint,
            Some(Footprint {
                bytes: len,
                volumes: 1
            }),
            "单卷沿用原样：体积为该文件长度，卷数为 1"
        );
        assert!(
            app.status_counts().ends_with(human_size(len).as_str()),
            "{}",
            app.status_counts()
        );

        // 多卷：状态栏与属性都显示卷数和合计字节。
        let multi = Footprint {
            bytes: 20432,
            volumes: 3,
        };
        assert_eq!(multi.status(), "3 卷 · 20.0 KB");
        assert_eq!(multi.size_line(), "文件大小：20.0 KB（3 卷合计）");
        assert_eq!(
            Footprint {
                bytes: 0,
                volumes: 1
            }
            .size_line(),
            "文件大小：0 B"
        );

        // 计算失败时显示未知；关闭归档后彻底清空，绝不复用旧值。
        app.footprint = None;
        assert!(
            app.status_counts().contains("大小未知"),
            "{}",
            app.status_counts()
        );
        std::fs::remove_file(&fixture.archive).unwrap();
        assert!(app.clear_if_stale());
        assert_eq!(app.footprint, None);
        assert_eq!(app.status_counts(), "", "清空后底栏不再显示旧包计数");
    }

    /// 「关闭压缩包」（F4 / 文件菜单）复用同一个 `close` 动作：只清空列表、缓存、
    /// 状态与临时代码页并还原标题，绝不删除文件、不清空最近记录。
    #[test]
    fn close_action_clears_state_without_touching_files_or_history() {
        let fixture = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();

        app.load(fixture.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app), "async load timed out");
        assert!(app.archive.is_some());
        assert!(!app.files.is_empty());
        app.pending_codepage = Some(936);
        app.prefs.codepage = 936;
        let recent = app.prefs.recent.clone();
        assert!(!recent.is_empty(), "打开成功后应有最近记录");
        assert_ne!(app.window_title(), APP_TITLE, "打开后标题带上包名");

        app.dispatch(&ctx, "close");

        assert!(app.archive.is_none(), "关闭后不得保留当前包");
        assert!(app.files.is_empty(), "关闭后不得残留条目");
        assert_eq!(app.footprint, None, "关闭后不得残留体积缓存");
        assert_eq!(app.status_counts(), "", "关闭后底栏不显示旧包计数");
        assert!(app.pending_codepage.is_none() && app.prefs.codepage == 0);
        assert_eq!(app.status, "就绪");
        assert!(!app.error);
        assert!(
            app.window_title().ends_with(APP_TITLE),
            "标题必须还原：{}",
            app.window_title()
        );
        assert_eq!(app.window_title(), APP_TITLE, "标题回到程序标题");
        assert_eq!(app.prefs.recent, recent, "关闭压缩包不得清空最近记录");
        assert!(fixture.archive.is_file(), "关闭压缩包不得删除任何文件");

        // 阻塞期间（例如确认框存在）关闭动作被拦下，界面状态原样保留。
        app.load(fixture.archive.clone(), &ctx);
        assert!(wait_until_loaded(&ctx, &mut app));
        app.confirm = Some(Confirm {
            title: "任务未完成".to_owned(),
            message: "测试".to_owned(),
            ok: false,
        });
        app.dispatch(&ctx, "close");
        assert_eq!(
            app.archive.as_deref(),
            Some(fixture.archive.as_path()),
            "有确认框时不得关闭"
        );
    }

    /// 启动清理只回报「确实释放了内容」的那一行；空转、无标记项都不刷状态栏。
    /// 主题皮肤：浅色与历史常量逐值一致，深色取调色板语义槽位且对比度达标。
    #[test]
    fn skin_keeps_light_identical_and_follows_dark_palette() {
        let ctx = egui::Context::default();
        // egui 默认风格可能是深色：先显式应用浅色设置再取皮肤。
        theme::apply(&ctx, &crate::options::Options::default());
        let light = Skin::current(&ctx);
        assert_eq!(light.page, WHITE);
        assert_eq!(light.bar, STATUS_BG);
        assert_eq!(light.hairline, BORDER);
        assert_eq!(light.ink, NAVY);
        assert_eq!(light.muted, MUTED);
        assert_eq!(light.accent, BLUE);
        assert_eq!(light.on_accent, WHITE);

        theme::apply(
            &ctx,
            &crate::options::Options {
                dark: true,
                ..crate::options::Options::default()
            },
        );
        let dark = Skin::current(&ctx);
        let p = theme::Palette::current(&ctx);
        assert!(p.dark);
        assert_eq!(dark.page, p.bg);
        assert_eq!(dark.card, p.panel);
        assert_eq!(dark.ink, p.text);
        assert_eq!(dark.muted, p.text_muted);
        // 首页 / 主窗口 / 状态栏 / 弹窗的文字都必须比深色底更亮可读。
        for ink in [dark.ink, dark.muted, dark.accent] {
            assert!(
                theme::contrast_ratio(ink, dark.page) >= 3.0,
                "{ink:?} 在 {:?} 上不可读",
                dark.page
            );
        }
        assert!(theme::contrast_ratio(dark.on_accent, dark.accent) >= 3.0);
    }

    /// 未指明格式的压缩入口按全局默认值分流：默认 ZIP（标准等级、不分卷、不校验）
    /// 沿用主界面 ZIP 面板；其它默认值交给 extras 草稿并按实际格式预填输入。
    #[test]
    fn pack_entries_follow_global_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待压缩 中文.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let ctx = egui::Context::default();

        let mut app = App::headless();
        assert!(extras::uses_plain_zip_defaults(&app.options));
        assert_eq!(
            app.pack_with_defaults(&ctx, vec![input.clone()]),
            Some("ZIP")
        );
        assert!(app.jobs.active(), "默认 ZIP 应沿用主界面 ZIP 面板");
        assert!(!app.extra.active());

        // 默认格式改成 7Z：不再走主界面 ZIP 面板，而是 extras 草稿（含输入）。
        let mut app = App::headless();
        app.options.format = 1;
        app.jobs.apply_options(&app.options);
        assert_eq!(
            app.pack_with_defaults(&ctx, vec![input.clone()]),
            Some("7Z")
        );
        assert!(app.extra.active(), "非 ZIP 默认值必须交给 extras 草稿");
        assert!(!app.jobs.active());
        assert!(!app.error, "{}", app.status);

        // 仍是 ZIP，但设置里要求压缩后校验：同样不能静默降级成主界面 ZIP 面板。
        let mut app = App::headless();
        app.options.verify_after = true;
        assert_eq!(
            app.pack_with_defaults(&ctx, vec![input.clone()]),
            Some("ZIP")
        );
        assert!(app.extra.active());
        assert!(!app.jobs.active());

        // 空输入不登记任何草稿。
        let mut app = App::headless();
        assert_eq!(app.pack_with_defaults(&ctx, Vec::new()), None);
        assert!(!app.jobs.active() && !app.extra.active());
    }

    /// 右键 `--pack` 只登记草稿：默认 ZIP 时按原来的 jobs 面板，状态栏说明仍在确认后才开始。
    #[test]
    fn startup_pack_uses_global_defaults_and_still_waits_for_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("待压缩.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let ctx = egui::Context::default();

        let mut app = App::headless();
        app.apply_startup(Startup::Pack(input.clone()), &ctx);
        assert!(app.jobs.active());
        assert!(!app.busy, "不得自动开始压缩");
        assert!(
            app.status.contains("确定") || app.status.contains("确认"),
            "{}",
            app.status
        );
        assert!(
            !dir.path().join("待压缩.zip").exists(),
            "不得自动创建压缩包"
        );

        let mut app = App::headless();
        app.options.format = 2;
        app.jobs.apply_options(&app.options);
        app.apply_startup(Startup::Pack(input), &ctx);
        assert!(app.extra.active(), "TAR 默认值必须按实际格式建草稿");
        assert!(!app.jobs.active());
        assert!(app.status.contains("TAR"), "{}", app.status);
    }

    #[test]
    fn cleanup_notice_only_reports_released_bytes() {
        assert_eq!(
            cleanup_notice(
                "缓存清理完成。\n已释放 0 B（0 项）；回收失效标记 0 个；在用跳过 0 项；移交保留 1 项；无法验证保留 2 项；链接跳过 0 个。\n未删除根目录；无标记项一律保留。"
            ),
            None
        );
        assert_eq!(
            cleanup_notice("缓存清理完成。\n已释放 1.5 MiB（2 项）；回收失效标记 1 个；在用跳过 0 项；移交保留 0 项；无法验证保留 0 项；链接跳过 0 个。\n未删除根目录；无标记项一律保留。"),
            Some("启动清理：已释放 1.5 MiB（2 项）；回收失效标记 1 个；在用跳过 0 项；移交保留 0 项；无法验证保留 0 项；链接跳过 0 个。".to_owned())
        );
        // 报告缺少汇总行时也不 panic，只给通用说明。
        assert_eq!(
            cleanup_notice("缓存清理完成。\n"),
            Some("启动清理：缓存清理完成".to_owned())
        );
    }

    /// 「临时明文清理」关闭时绝不启动清理线程：通道永远是空的。
    #[test]
    fn cleanup_is_skipped_when_disabled() {
        let mut app = App::headless();
        app.options.cleanup = false;
        let ctx = egui::Context::default();
        let rx = start_cleanup(&app.options, &ctx);
        assert!(rx.try_recv().is_err(), "关闭清理时不得产生任何回报");
        assert_eq!(take_cleanup(&app), None);
    }
}
