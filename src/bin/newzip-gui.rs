#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "desktop/actions.rs"]
mod actions;
#[path = "desktop/art.rs"]
mod art;
#[path = "desktop/browser.rs"]
mod browser;
#[path = "desktop/chrome.rs"]
mod chrome;
#[path = "desktop/dropzone.rs"]
mod dropzone;
#[path = "desktop/extras.rs"]
mod extras;
#[path = "desktop/games.rs"]
mod games;
#[allow(dead_code)]
#[path = "desktop/integration.rs"]
mod integration;
#[path = "desktop/jobs.rs"]
mod jobs;
#[path = "desktop/more.rs"]
mod more;
#[path = "desktop/space.rs"]
mod space;
#[path = "desktop/viewer.rs"]
mod viewer;

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Label,
    Layout, Margin, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use zeroize::Zeroizing;

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);
const ERROR: Color32 = Color32::from_rgb(0xD9, 0x3A, 0x4E);
const SURFACE: Color32 = Color32::from_rgb(0xFC, 0xFD, 0xFF);
const STATUS_BG: Color32 = Color32::from_rgb(0xF7, 0xF9, 0xFB);
const STATUS_H: f32 = 28.0;
const APP_TITLE: &str = concat!("NewZip ", env!("CARGO_PKG_VERSION"));

/// 「打开压缩包」对话框与空态展示的支持范围。
const OPEN_EXTENSIONS: &[&str] = &[
    "zip", "7z", "rar", "tar", "gz", "gzip", "tgz", "bz2", "bzip2", "tbz", "tbz2", "xz", "txz",
    "001", "cab", "iso", "udf", "jar", "apk", "war",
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
/// 启动参数不是合法绝对路径时的统一说明。
const INVALID_PATH_HINT: &str = "只接受一个绝对路径；相对路径、开关参数与多个路径都会被拒绝";
/// 压缩请求只登记草稿，绝不自动开始。
const PACK_STARTUP_HINT: &str =
    "已收到压缩请求：请选择压缩包保存位置并确认后才会开始，不会自动执行任何操作。";
/// 解压请求只登记草稿，绝不删除原包。
const EXTRACT_STARTUP_HINT: &str =
    "已收到解压请求：请选择解压的父文件夹并确认后才会开始，不会删除原压缩包。";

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
    /// 参数不合规：只显示说明，不做任何文件操作。
    Invalid(String),
}

/// 严格解析启动参数（传入项已去掉程序自身路径）。
///
/// 只接受三种形式：无参数、一个指向文件的绝对路径（原有打开入口），或
/// `--pack` / `--extract` 后跟恰好一个绝对路径。其他组合一律返回
/// [`Startup::Invalid`]，绝不猜测、不丢弃多余参数，也不执行目标程序。
fn route_args<I>(args: I) -> Startup
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    match args.as_slice() {
        [] => Startup::Empty,
        [single] => route_single(single),
        [switch, target] => route_switch(switch, target),
        _ => Startup::Invalid("只接受一个开关和一个绝对路径，多余参数已拒绝".to_owned()),
    }
}

/// 单个参数：既可能是旧入口的压缩包路径，也可能是一个缺少路径的开关。
fn route_single(arg: &OsStr) -> Startup {
    if arg.to_str() == Some(PACK_SWITCH) {
        return Startup::Invalid(format!("{PACK_SWITCH} 缺少要压缩的路径"));
    }
    if arg.to_str() == Some(EXTRACT_SWITCH) {
        return Startup::Invalid(format!("{EXTRACT_SWITCH} 缺少要解压的路径"));
    }
    match strict_path(arg) {
        Some(path) if path.is_file() => Startup::Open(path),
        Some(path) => Startup::Invalid(format!("{} 不是文件", path.display())),
        None => Startup::Invalid(INVALID_PATH_HINT.to_owned()),
    }
}

/// 开关 + 路径：只认注册时写入的两个开关，其余一律拒绝。
fn route_switch(switch: &OsStr, target: &OsStr) -> Startup {
    if switch.to_str() == Some(PACK_SWITCH) {
        return match strict_input(target) {
            Ok(path) => Startup::Pack(path),
            Err(message) => Startup::Invalid(message),
        };
    }
    if switch.to_str() == Some(EXTRACT_SWITCH) {
        return match strict_archive(target) {
            Ok(path) => Startup::Extract(path),
            Err(message) => Startup::Invalid(message),
        };
    }
    Startup::Invalid(format!("未知参数：{}", switch.to_string_lossy()))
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
    Done(String),
    Failed(String),
}

struct Prefs {
    recent: Vec<PathBuf>,
    toolbar: u8,
    status: bool,
    topmost: bool,
    codepage: u32,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            recent: Vec::new(),
            toolbar: 2,
            status: true,
            topmost: false,
            codepage: 0,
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
    /// 当前归档的物理占用；与 `archive` 同时切换，绝不留到新归档上。
    footprint: Option<Footprint>,
    browser: browser::Browser,
    jobs: jobs::Jobs,
    viewer: viewer::Viewer,
    games: games::Games,
    extra: extras::Extra,
    more: more::More,
    prefs: Prefs,
    password: Option<PasswordPrompt>,
    status: String,
    error: bool,
    busy: bool,
    task: String,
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

        let (tx, rx) = channel();
        let mut app = App {
            files: Vec::new(),
            archive: None,
            footprint: None,
            browser: browser::Browser::default(),
            jobs: jobs::Jobs::default(),
            viewer: viewer::Viewer::default(),
            games: games::Games::default(),
            extra: extras::Extra::default(),
            more: more::More::default(),
            prefs: Prefs::default(),
            password: None,
            status: "就绪".to_owned(),
            error: false,
            busy: false,
            task: String::new(),
            tx,
            rx,
        };
        // 偏好由 more 模块持久化；必须先恢复，再处理命令行里的压缩包或注册命令。
        app.load_prefs();
        let startup = route_args(std::env::args_os().skip(1));
        app.apply_startup(startup, &cc.egui_ctx);
        app
    }

    /// 仅供测试：不依赖 `CreationContext`，也不加载系统字体或处理启动参数。
    #[cfg(test)]
    fn headless() -> Self {
        let (tx, rx) = channel();
        App {
            files: Vec::new(),
            archive: None,
            footprint: None,
            browser: browser::Browser::default(),
            jobs: jobs::Jobs::default(),
            viewer: viewer::Viewer::default(),
            games: games::Games::default(),
            extra: extras::Extra::default(),
            more: more::More::default(),
            prefs: Prefs::default(),
            password: None,
            status: "就绪".to_owned(),
            error: false,
            busy: false,
            task: String::new(),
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
                self.status = PACK_STARTUP_HINT.to_owned();
                // 只登记草稿；保存位置、覆盖确认与进度仍由 jobs 面板交给用户决定。
                self.jobs.pack(vec![path]);
                ctx.request_repaint();
            }
            Startup::Extract(path) => {
                self.error = false;
                self.status = EXTRACT_STARTUP_HINT.to_owned();
                // 只登记草稿；父文件夹、同名策略与是否删除原包都由用户自己选择。
                self.jobs.extract(vec![path]);
                ctx.request_repaint();
            }
            Startup::Invalid(message) => {
                self.status = format!("启动参数无效：{message}");
                self.error = true;
                ctx.request_repaint();
            }
        }
    }

    /// 任务、预览、密码、附加窗口或游戏确认窗口存在时，其余操作与拖放都不可用。
    fn blocked(&self) -> bool {
        self.busy
            || self.jobs.active()
            || self.viewer.is_open()
            || self.games.modal()
            || self.extra.active()
            || self.more.active()
            || self.password.is_some()
    }

    fn spawn<F>(&mut self, ctx: &egui::Context, label: &str, f: F)
    where
        F: FnOnce() -> Result<Msg, String> + Send + 'static,
    {
        if self.busy {
            return;
        }
        self.busy = true;
        self.task = label.to_owned();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let msg = f().unwrap_or_else(Msg::Failed);
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    fn load(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.spawn(ctx, "正在读取压缩包", move || {
            match newzip::list(&path) {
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
            self.busy = false;
            self.task.clear();
            match msg {
                Msg::Listed(path, list) => {
                    self.password = None;
                    self.remember(&path);
                    // 体积只在这里计算一次并缓存（多卷只读元数据与卷签名）；
                    // 之后每帧只读缓存，切换归档时与列表同时更新。
                    self.footprint = Footprint::measure(&path);
                    self.archive = Some(path);
                    self.files = list;
                    self.browser = browser::Browser::default();
                    self.prefs.codepage = 0;
                    let total = self.files.len();
                    self.status = format!("共 {total} 个条目");
                    self.error = false;
                    self.sync_title(ctx);
                }
                // 只用于代码页切换：覆盖条目、重置浏览状态，当前压缩包保持不变。
                Msg::Recoded(_path, list, codepage) => {
                    self.files = list;
                    self.browser = browser::Browser::default();
                    self.prefs.codepage = codepage;
                    let total = self.files.len();
                    self.status = format!("共 {total} 个条目");
                    self.error = false;
                }
                // 加密包只弹密码模态，绝不动当前压缩包、条目或正在进行的状态。
                Msg::NeedPassword(path, message) => {
                    self.password = Some(PasswordPrompt::new(path, message));
                    self.status = "压缩包已加密，请输入密码".to_owned();
                    self.error = false;
                }
                Msg::Done(s) => {
                    self.status = s;
                    self.error = false;
                }
                // 失败时保留原压缩包与原条目，绝不在新路径下展示旧文件列表
                Msg::Failed(e) => {
                    self.status = format!("错误：{e}");
                    self.error = true;
                }
            }
            ctx.request_repaint();
        }
    }

    /// 最近打开的压缩包只保留内存中的前 10 条，重复打开时提到最前。
    fn remember(&mut self, path: &Path) {
        self.prefs.recent.retain(|known| known.as_path() != path);
        self.prefs.recent.insert(0, path.to_path_buf());
        self.prefs.recent.truncate(10);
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

    fn pick_open(&mut self, ctx: &egui::Context) {
        if self.blocked() {
            return;
        }
        let extensions = open_filter_extensions();
        let picked = rfd::FileDialog::new()
            .add_filter("压缩包", extensions.as_slice())
            .add_filter(SFX_FILTER_LABEL, SFX_EXTENSIONS)
            .set_title("打开压缩包")
            .pick_file();
        let Some(path) = picked else {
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

    /// 压缩入口：选择一批文件或文件夹后，后续保存位置、覆盖确认、进度和结果均由 jobs 负责。
    fn pick_compress(&mut self, ctx: &egui::Context, dir: bool) {
        if self.blocked() {
            return;
        }
        let dialog = rfd::FileDialog::new().set_title(if dir {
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
            self.error = false;
            self.jobs.pack(inputs);
            ctx.request_repaint();
        }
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
        self.jobs.verify(archive);
        ctx.request_repaint();
    }

    fn start_pack(&mut self, ctx: &egui::Context, inputs: Vec<PathBuf>) {
        if inputs.is_empty() || self.blocked() {
            return;
        }
        self.error = false;
        self.jobs.pack(inputs);
        ctx.request_repaint();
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
        let dest = rfd::FileDialog::new()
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
            Ok(Msg::Done(format!("已另存到 {}", dest.display())))
        });
    }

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

        match dropzone::classify(&paths, self.blocked()) {
            dropzone::Action::Open(path) => self.load(path, ctx),
            dropzone::Action::Pack(path) => self.start_pack(ctx, vec![path]),
            dropzone::Action::PackMany(items) => self.start_pack(ctx, items),
            dropzone::Action::ExtractMany(items) => self.start_extract(ctx, items),
            dropzone::Action::Mixed(items) => self.start_mixed(ctx, items),
            dropzone::Action::Reject(msg) => {
                self.status = msg;
                self.error = true;
            }
        }
    }

    /// 原压缩包在执行编辑/清理后可能已不存在；此时清空列表，避免展示过期条目。
    fn clear_if_stale(&mut self) -> bool {
        if !self.archive.as_ref().is_some_and(|path| !path.exists()) {
            return false;
        }
        self.archive = None;
        self.files.clear();
        self.footprint = None;
        self.browser = browser::Browser::default();
        self.prefs.codepage = 0;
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

        egui::Area::new(egui::Id::new("newzip_gui_password_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::same(0),
                    Color32::from_rgba_unmultiplied(5, 15, 28, 150),
                );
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
                painter.rect_filled(rect, CornerRadius::same(14), WHITE);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(14),
                    Stroke::new(1.0_f32, BORDER),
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
                    BLUE,
                );

                let content = rect.shrink2(Vec2::new(20.0, 16.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
                    ui.set_width(content.width());
                    ui.label(
                        RichText::new("压缩包已加密")
                            .size(17.0)
                            .strong()
                            .color(NAVY),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("请输入密码后重试。密码仅用于本次读取，输入框关闭即清零。")
                            .size(12.0)
                            .color(MUTED),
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
                        Label::new(RichText::new(&prompt.message).size(11.0).color(ERROR)).wrap(),
                    );
                    ui.add_space(9.0);
                    ui.horizontal(|ui| {
                        let retry =
                            egui::Button::new(RichText::new("解密").size(13.0).color(WHITE))
                                .fill(BLUE)
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(88.0, 30.0));
                        if ui.add_enabled(!prompt.input.is_empty(), retry).clicked() {
                            submit = true;
                        }
                        let cancel_button =
                            egui::Button::new(RichText::new("取消").size(13.0).color(BLUE))
                                .fill(WHITE)
                                .stroke(Stroke::new(1.0_f32, BORDER))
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

    /// 双击压缩包条目：预览器识别的扩展优先，其次是游戏，最后让用户另存。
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
        if viewer::supports(&name) {
            self.viewer.open(ctx, archive, &self.files, index, order);
        } else if is_game_entry(&name) {
            self.games.open(ctx, archive, index);
        } else {
            self.save_entry(ctx, archive, index);
        }
    }

    /// 状态栏右侧文案：条目数 + 卷数与合计字节。体积来自打开时缓存的
    /// [`Footprint`]，这里不再读任何文件；计算失败时明确显示「大小未知」。
    fn status_counts(&self) -> String {
        let (files, dirs) = if self.archive.is_some() {
            self.browser.counts()
        } else {
            (0, 0)
        };
        match (self.archive.is_some(), self.footprint) {
            (false, _) => format!("{files} 个文件 · {dirs} 个文件夹"),
            (true, Some(footprint)) => {
                format!("{files} 个文件 · {dirs} 个文件夹 · {}", footprint.status())
            }
            (true, None) => format!("{files} 个文件 · {dirs} 个文件夹 · 大小未知"),
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        let right = self.status_counts();

        let jobs_active = self.jobs.active();
        let extra_active = self.extra.active();
        let more_active = self.more.active();
        let busy = self.busy || jobs_active || extra_active || more_active;
        let dot = if busy {
            BLUE
        } else if self.error {
            ERROR
        } else {
            TEAL
        };
        let (text, color) = if self.busy {
            let task = self.task.as_str();
            (format!("{task}…"), MUTED)
        } else if jobs_active || extra_active || more_active {
            ("任务进行中…".to_owned(), MUTED)
        } else if self.error {
            (self.status.clone(), ERROR)
        } else {
            (self.status.clone(), MUTED)
        };

        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(0), STATUS_BG);
        painter.hline(
            rect.x_range(),
            rect.top() + 0.5,
            Stroke::new(1.0_f32, BORDER),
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
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(Label::new(RichText::new(right).size(12.0).color(MUTED)).truncate());
            });
        });
    }

    fn empty_state(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let surface = ui
            .available_rect_before_wrap()
            .shrink2(Vec2::new(26.0, 16.0));
        let accent = Color32::from_rgba_unmultiplied(0x12, 0x64, 0xE8, 74);
        let painter = ui.painter();
        painter.rect(
            surface,
            CornerRadius::same(18),
            SURFACE,
            Stroke::new(1.0_f32, BORDER),
            StrokeKind::Inside,
        );
        let (l, t) = (surface.left() + 20.0, surface.top() + 20.0);
        let (r, b) = (surface.right() - 20.0, surface.bottom() - 20.0);
        let len = 18.0;
        for (corner, dx, dy) in [
            (egui::pos2(l, t), 1.0, 1.0),
            (egui::pos2(r, t), -1.0, 1.0),
            (egui::pos2(l, b), 1.0, -1.0),
            (egui::pos2(r, b), -1.0, -1.0),
        ] {
            painter.line_segment(
                [corner, egui::pos2(corner.x + dx * len, corner.y)],
                Stroke::new(1.5_f32, accent),
            );
            painter.line_segment(
                [corner, egui::pos2(corner.x, corner.y + dy * len)],
                Stroke::new(1.5_f32, accent),
            );
        }
        // 空态左上角保留品牌标记，不额外占用垂直排版空间。
        art::logo(
            painter,
            egui::pos2(surface.left() + 52.0, surface.top() + 52.0),
        );

        let busy = self.blocked();
        ui.scope_builder(egui::UiBuilder::new().max_rect(surface), |ui| {
            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                let pad = ((ui.available_height() - 344.0) * 0.5).max(4.0);
                ui.add_space(pad);
                let (hero, _) = ui.allocate_exact_size(Vec2::new(250.0, 146.0), Sense::hover());
                art::hero(ui.painter(), hero.center(), 0.0);
                ui.add_space(14.0);
                ui.label(
                    RichText::new("拖放文件到这里")
                        .size(26.0)
                        .strong()
                        .color(NAVY),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "支持 ZIP / 7Z / RAR / TAR / GZ / GZIP / TGZ / BZ2 / BZIP2 / TBZ / TBZ2 / XZ / TXZ / 001 / CAB / ISO / UDF",
                    )
                    .size(15.0)
                    .color(MUTED),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "ZIP 容器：JAR / APK / WAR；可一次拖入多个文件或文件夹；.exe 自解压包仅只读浏览，不会运行",
                    )
                    .size(13.0)
                    .color(MUTED),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("双击压缩包内文件：预览、打开游戏或另存")
                        .size(13.5)
                        .color(MUTED),
                );
                ui.add_space(18.0);
                let btn = egui::Button::new(RichText::new("打开压缩包").size(15.0).color(WHITE))
                    .fill(BLUE)
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(156.0, 42.0));
                if ui
                    .add_enabled(!busy, btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.pick_open(ctx);
                }
                ui.add_space(10.0);
                ui.label(RichText::new("Ctrl+O").size(13.0).color(MUTED));
            });
        });
    }

    fn render(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
        self.handle_shortcuts(ctx);

        if !self.blocked() {
            self.handle_dropped(ctx);
        }

        let mut chrome_action: Option<String> = None;
        egui::CentralPanel::default()
            .frame(Frame::new().fill(WHITE).inner_margin(Margin::same(0)))
            .show(ctx, |ui| {
                // 主屏从窗口最顶部开始：顶部只有 chrome，中间紧贴其下，底部可选状态栏。
                let full = ui.max_rect();
                let bar_height = chrome_height(self.prefs.toolbar);
                let bar = egui::Rect::from_min_size(full.min, Vec2::new(full.width(), bar_height));
                let status_height = if self.prefs.status { STATUS_H } else { 0.0 };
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
                    chrome_action = chrome::show(
                        ui,
                        chrome::State {
                            loaded,
                            writable,
                            selected,
                            enabled,
                            recent: &self.prefs.recent,
                            toolbar: self.prefs.toolbar,
                            topmost: self.prefs.topmost,
                            status: self.prefs.status,
                            codepage: self.prefs.codepage,
                        },
                    );
                });

                ui.scope_builder(egui::UiBuilder::new().max_rect(center), |ui| {
                    if !enabled {
                        ui.disable();
                    }
                    match self.archive.clone() {
                        Some(archive) => self.browser.show(ui, &archive, &self.files),
                        None => self.empty_state(ui, ctx),
                    }
                });

                if self.prefs.status {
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

        // 对话框由 actions 拥有，必须每帧绘制，并先于附加功能窗口。
        self.prompt_ui(ctx);

        // 加密压缩包的密码模态置顶；取消或重试都不改变已打开的包。
        self.password_ui(ctx);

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

        // 托盘必须每帧推进；即使忙碌也调用，由 games 自己禁用确认。
        let games_busy = self.busy
            || self.jobs.active()
            || self.viewer.is_open()
            || self.extra.active()
            || self.more.active()
            || self.password.is_some();
        if let Some(path) = self.games.show(ctx, games_busy)
            && !games_busy
        {
            self.error = false;
            self.jobs.extract(vec![path]);
            ctx.request_repaint();
        }

        dropzone::overlay(ctx, self.blocked());

        if self.busy
            || self.jobs.active()
            || self.extra.active()
            || self.more.active()
            || self.viewer.is_open()
            || self.games.modal()
            || self.password.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // 只把当前窗口句柄交给游戏模块，供隐藏期间的 Win32 唤醒/恢复使用。
        self.games.attach(frame);
        self.render(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_prefs();
    }
}

/// 菜单 + 工具栏的约定总高度。
fn chrome_height(toolbar: u8) -> f32 {
    match toolbar {
        0 => 26.0,
        1 => 84.0,
        _ => 114.0,
    }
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

        assert_eq!(app.status_counts(), "0 个文件 · 0 个文件夹");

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
        assert_eq!(app.status_counts(), "0 个文件 · 0 个文件夹");
    }
}
