//! 「更多」功能：本地设置、系统集成确认、剪贴板文件复制与内置文本编辑。
//!
//! 本模块只依赖入口模块提供的 [`App`]、[`Msg`] 与
//! [`integration`](super::integration)。所有会修改系统或压缩包的动作都先由
//! 用户明确确认；剪贴板文件先解压到隔离的临时目录，剪贴板里只放该目录下
//! `current_dir` 的直系文件/文件夹，绝不暴露临时目录之外的路径。
//!
//! 「拖出到资源管理器」复用同一套隔离解压与 [`layer_roots`] 校验：后台线程只负责
//! 把选中项解到临时目录并交回 [`DragReady`]，真正的原生 OLE 拖放由 GUI 线程在
//! 异步准备完成之后调用 [`dragout::drag_files`]。
//!
//! 剪贴板复制与拖出在解压完成后都会尽力把源包的下载来源标记（Mark-of-the-Web）
//! 带到临时目录里的文件上：临时目录只含本次解出的内容，因此整树遍历不会碰到
//! 用户自己的文件；标记写失败不影响复制或拖出本身。
//!
//! 内置文本查看/编辑的编码完全取自设置中心（`Options::text_encoding`）：
//! `0` 沿用原有行为（严格 UTF-8，自动识别并保留 BOM）、`1` 严格 UTF-8（额外拒绝
//! UTF-16 字节序标记）、`2` 按系统代码页 936（GBK）解码。GBK 先按字节结构严格检查：
//! 孤立的双字节首字节、非法尾字节、`0x80` 与 `0xFF` 都直接拒绝，绝不因为系统代码页
//! 把它们映射成私有区或替换字符就当成可编辑文本。任何"能解码但无法按同一编码逐字节
//! 无损写回"的情况都只读，绝不在保存时静默换编码或写入替换字符；无法用 GBK 表示的
//! 字符、替换字符与私有区字符都会让保存直接失败。所有写回仍需用户逐次点击确认。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, RichText};
use newzip::Entry;

use super::{App, Msg, integration};

/// 原生 OLE 拖出实现（由另一处提供，本模块只从 GUI 线程调用）。
#[path = "dragout.rs"]
mod dragout;
#[path = "external.rs"]
mod external;

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const ERROR: Color32 = Color32::from_rgb(0xD9, 0x3A, 0x4E);

/// 设置文件名固定，不保存密码、最近记录或任何路径。
const SETTINGS_FILE: &str = "settings-v1.txt";
/// 设置文件只接受少量纯文本；超过上限直接当作损坏，不读取。
const MAX_SETTINGS_BYTES: u64 = 4096;
/// 文本编辑上限：严格小于 2 MiB。
const MAX_EDIT_BYTES: u64 = 2 * 1024 * 1024;
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
/// UTF-16 字节序标记：严格 UTF-8 模式下要明确拒绝，避免被误当成普通文本。
const UTF16_LE_BOM: &[u8] = b"\xFF\xFE";
const UTF16_BE_BOM: &[u8] = b"\xFE\xFF";

/// 文本编码模式，取值与 `Options::text_encoding` 一致。
///
/// * [`ENCODING_AUTO`]：沿用原有行为——严格 UTF-8 解码，自动识别并保留 BOM。
/// * [`ENCODING_UTF8`]：严格 UTF-8；额外拒绝 UTF-16 字节序标记，绝不猜测编码。
/// * [`ENCODING_GBK`]：按系统代码页 936（GBK）解码；只有逐字节无损往返时才允许
///   写回，否则编辑器转为只读，避免把文本改写成乱码或替换字符。
const ENCODING_AUTO: u32 = 0;
const ENCODING_UTF8: u32 = 1;
const ENCODING_GBK: u32 = 2;
/// GBK 使用的系统代码页。
#[cfg(windows)]
const GBK_CODE_PAGE: u32 = 936;
const SEVENZ_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const RAR4_SIGNATURE: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
const RAR5_SIGNATURE: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];

#[derive(Default)]
pub(super) struct More {
    /// 需要系统级操作时显示一次模态确认。
    pending: Option<Pending>,
    /// 内置文本编辑器；只有用户点击保存才写回压缩包。
    editor: Option<Editor>,
    /// 外部编辑器会话；临时目录与会话一起存活到用户明确关闭。
    external: Option<external::Session>,
    /// 当前剪贴板文件所在的隔离临时目录，保留到下一次成功复制或 App 退出。
    clipboard_tmp: Option<tempfile::TempDir>,
    /// 后台复制完成后把 TempDir 交回 UI 线程；避免给外部 `Msg` 增加变体。
    tmp_slot: Arc<Mutex<Option<tempfile::TempDir>>>,
    /// 后台拖出准备完成后交回 UI 线程的临时目录与根路径；OLE 只能在 GUI 线程发起。
    drag_slot: Arc<Mutex<Option<DragReady>>>,
    /// 后台拖出准备尚未收尾：每帧都要观察左键，`App::busy` 期间绝不取走结果。
    drag_prep: bool,
    /// 准备期间只要观察到左键松开就置位；此后即使再次按下也不得复用旧结果。
    drag_released: bool,
    /// 上一次成功拖出使用的临时目录；保留到下一次成功拖出或 App 退出，
    /// 保证资源管理器在本次拖放之后仍能读到被放下的文件。
    drag_tmp: Option<tempfile::TempDir>,
    /// 上次保存的窗口正常尺寸（宽, 高）；只在非最大化/最小化时采样。
    window_size: Option<[u32; 2]>,
    /// 是否已经尝试过把保存的尺寸恢复给视口；只做一次，避免与用户调整打架。
    window_size_restored: bool,
    /// 省空间解压向导与后台任务；打开或运行期间同样阻止其它操作。
    pub(super) space: super::space::Space,
}

impl More {
    pub(super) fn active(&self) -> bool {
        self.pending.is_some()
            || self.editor.is_some()
            || self.external.is_some()
            || self.space.active()
    }
}

enum Pending {
    System,
    Admin,
}

#[derive(Clone, Copy)]
enum SystemAction {
    Install,
    Uninstall,
    Defaults,
}

struct Editor {
    index: usize,
    name: String,
    text: String,
    original: String,
    bom: bool,
    crlf: bool,
    /// 保存时使用的编码：`true` 为 GBK（代码页 936），否则按 UTF-8 写回。
    gbk: bool,
    /// 只读原因；`Some` 时禁止保存，避免把文本改写成另一种编码。
    read_only: Option<String>,
    /// 打开时的原包指纹（长度, CRC-32）；GBK 字节写回前核对，原包被外部改动就拒绝。
    fingerprint: Option<(u64, u64)>,
    error: Option<String>,
}

struct Decoded {
    text: String,
    bom: bool,
    crlf: bool,
    /// 保存时使用的编码：`true` 为 GBK（代码页 936）。
    gbk: bool,
    /// 只读原因；`Some` 表示这次只能查看，绝不写回。
    read_only: Option<String>,
}

/// 后台线程交回 UI 线程的一次拖出准备结果。
///
/// `temp` 必须与 `roots` 一起存活：OLE 拖放期间资源管理器会按需读取这些路径，
/// 所以只有在拖放真正结束之后才允许释放目录。
struct DragReady {
    temp: tempfile::TempDir,
    roots: Vec<PathBuf>,
}

/// 左键虚拟键码（`VK_LBUTTON`）。
const VK_LBUTTON: i32 = 0x01;

#[link(name = "user32")]
unsafe extern "system" {
    /// 返回值最高位为 1 表示按键当前处于按下状态。
    fn GetAsyncKeyState(v_key: i32) -> i16;
}

/// 读取真实的左键状态。绝不使用 egui 的指针状态：拖出准备是异步的，
/// 那一帧的输入快照早已过期，用它判断「是否仍按着」会得出错误结论。
fn left_button_down() -> bool {
    // SAFETY: `GetAsyncKeyState` 只读取键盘/鼠标全局状态，不要求任何前置条件。
    let state = unsafe { GetAsyncKeyState(VK_LBUTTON) };
    key_state_is_down(state)
}

/// `GetAsyncKeyState` 的纯函数判定：最高位（0x8000）置位即当前按下，
/// 对 `i16` 来说就是符号位为负。
fn key_state_is_down(state: i16) -> bool {
    state.is_negative()
}

/// 准备期间每帧观察左键：一旦看到松手就永久置位，之后即使又按下也作废。
///
/// 后台准备可能远慢于一帧，用户完全可能「松开、再按下」；只看取结果那一瞬间的
/// 按键状态会把这次新的按下误当成原来那次拖动，从而超时后误触发拖出。
fn observe_release(released: bool, button_down: bool) -> bool {
    released || !button_down
}

/// 是否允许处理准备结果：后台任务还在跑（`busy`）时只能等待。
///
/// 工作线程先写结果槽、再发送 `Msg::Done`，两者之间 `App::busy` 仍为真。若此时
/// 取走结果，这一次拖出会被误取消甚至误报「已取消」，所以忙碌时只等待并刷新。
fn drag_ready_to_take(busy: bool) -> bool {
    !busy
}

/// 是否还有上一次拖出没处理完：正在准备，或结果已写进槽里但尚未取走。
///
/// 两者都必须视为占用：既不能覆盖槽里待用的目录，也不能让新的一次按下与旧结果
/// 并存——旧结果一律作废，避免超时后误触发。
fn drag_pending(prep: bool, slot_filled: bool) -> bool {
    prep || slot_filled
}

/// 拖出前的闸门：模态/其它操作占用界面时取消；准备期间松过手说明用户已放弃拖动。
///
/// `released` 由 [`observe_release`] 每帧累计：它比「此刻是否按着」更严格，
/// 因此松开后再按下也取消旧拖出，绝不超时误触发。
fn drag_gate(blocked: bool, released: bool, button_down: bool) -> Result<(), &'static str> {
    if blocked {
        return Err("当前有其它操作在进行，已取消拖出");
    }
    if released || !button_down {
        return Err("已松手，拖出已取消");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PrefsPatch {
    status: Option<bool>,
}

impl App {
    /// 每帧调用：先接收后台复制完成的临时目录，再绘制自己的模态框。
    pub(super) fn more_ui(&mut self, ctx: &eframe::egui::Context) {
        poll_clipboard(self);
        start_drag(self, ctx);
        // 必须排在 `start_drag` 之后：本帧刚发起的准备要等后台收尾才允许取结果。
        poll_drag(self, ctx);

        // 读取一次以明确 TempDir 的生命周期：它必须活到下一次成功复制或退出。
        let _keepalive = self.more.clipboard_tmp.as_ref();

        apply_window_size(self, ctx);

        if self.more.pending.is_some() {
            show_pending(self, ctx);
        } else if self.more.editor.is_some() {
            show_editor(self, ctx);
        } else if self.more.external.is_some() {
            external::show(self, ctx);
        }

        // 省空间解压向导独立于批量清理，空窗口也能使用；运行时的进度、
        // 取消与结果页都由 space 模块自行绘制。
        super::space::show(self, ctx);
    }

    /// 只恢复三个非敏感字段；文件缺失、损坏或超大时保持当前值。
    pub(super) fn load_prefs(&mut self) {
        let Some(path) = settings_path() else {
            return;
        };
        let Ok(metadata) = std::fs::metadata(path.as_path()) else {
            return;
        };
        if !metadata.is_file() || metadata.len() > MAX_SETTINGS_BYTES {
            return;
        }
        let Ok(bytes) = std::fs::read(path.as_path()) else {
            return;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return;
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let patch = parse_prefs(text);
        if let Some(status) = patch.status {
            self.prefs.status = status;
        }
        // 视图与窗口尺寸是独立的 v2 字段：坏值一律忽略，保持当前状态。
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "view_v2" => {
                    if let Some(bits) = parse_view_bits(value) {
                        self.browser.restore_bits(bits);
                    }
                }
                "size_v2" => {
                    if let Some(size) = parse_window_size(value) {
                        self.more.window_size = Some(size);
                    }
                }
                _ => {}
            }
        }
    }

    /// 原子写入外观设置（状态栏、视图位、窗口尺寸），窗口置顶仅本次有效。
    /// 失败时保留旧文件，不向界面或日志泄露路径。
    ///
    /// **`options` 不在这里重写**：设置中心的长期偏好由 `settings::apply` 在用户
    /// 明确应用时调用 `Options::save()` 写入自己的独立文件；本函数每帧/退出都会
    /// 被调用（含保存窗口尺寸），若在这里再存一次 options，就会在窗口尺寸变化时
    /// 反复重写无关的偏好文件，也可能把尚未应用的草稿提前落盘。
    pub(super) fn save_prefs(&self) {
        let Some(path) = settings_path() else {
            return;
        };
        let mut body = settings_body(self.prefs.status);
        body.push_str(&format!("view_v2={}\n", self.browser.view_bits()));
        if let Some([width, height]) = self.more.window_size {
            body.push_str(&format!("size_v2={width},{height}\n"));
        }
        let _ = write_atomic(path.as_path(), body.as_str());
    }

    /// 菜单动作入口；调用方已经检查过阻塞条件。设置中心打开时仍允许它自己的
    /// 跳转动作（例如系统集成、清空历史）继续，其余操作由各自的确认框把关。
    pub(super) fn more_action(&mut self, ctx: &eframe::egui::Context, action: &str) {
        if self.blocked_core() {
            return;
        }
        match action {
            "system" => {
                self.more.pending = Some(Pending::System);
                ctx.request_repaint();
            }
            "admin" => {
                self.more.pending = Some(Pending::Admin);
                ctx.request_repaint();
            }
            "copy_files" => start_copy(self, ctx),
            "paste_files" => start_paste(self, ctx),
            "edit_text" => start_edit(self, ctx),
            "edit_external" => external::start(self),
            _ => fail(self, format!("未知操作：{action}")),
        }
        ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// 设置
// ---------------------------------------------------------------------------

/// 外观设置文件的路径。历史记录模块复用同一目录，但使用自己的独立文件名。
pub(super) fn settings_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    if base.as_os_str().is_empty() {
        return None;
    }
    Some(PathBuf::from(base).join("NewZip").join(SETTINGS_FILE))
}

fn settings_body(status: bool) -> String {
    format!("status={status}\n")
}

/// 视图位只占 12 位；超出或非纯数字的值一律忽略。
fn parse_view_bits(value: &str) -> Option<u16> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let bits = value.parse::<u16>().ok()?;
    (bits <= 4095).then_some(bits)
}

/// 窗口正常尺寸的可接受范围（像素）；过小或过大的值一律忽略。
const MIN_WINDOW_SIDE: u32 = 320;
const MAX_WINDOW_SIDE: u32 = 8192;

/// 解析 `w,h`；两边都必须是范围内的整数。
fn parse_window_size(value: &str) -> Option<[u32; 2]> {
    let (width, height) = value.trim().split_once(',')?;
    let width = width.trim();
    let height = height.trim();
    if !width.bytes().all(|byte| byte.is_ascii_digit())
        || !height.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let width = width.parse::<u32>().ok()?;
    let height = height.parse::<u32>().ok()?;
    let valid = (MIN_WINDOW_SIDE..=MAX_WINDOW_SIDE).contains(&width)
        && (MIN_WINDOW_SIDE..=MAX_WINDOW_SIDE).contains(&height);
    valid.then_some([width, height])
}

/// 首帧把保存的尺寸发给视口，之后只在窗口处于正常状态时采样当前尺寸。
///
/// 设置里关闭「记住窗口大小」时：既不恢复也不采样，磁盘上的旧尺寸也不再写回。
fn apply_window_size(app: &mut App, ctx: &eframe::egui::Context) {
    if !app.options.remember_size {
        app.more.window_size = None;
        app.more.window_size_restored = true;
        return;
    }
    if !app.more.window_size_restored {
        app.more.window_size_restored = true;
        if let Some([width, height]) = app.more.window_size {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                width as f32,
                height as f32,
            )));
        }
        return;
    }
    let (rect, maximized, minimized) = ctx.input(|input| {
        let viewport = input.viewport();
        (
            viewport.inner_rect,
            viewport.maximized.unwrap_or(false),
            viewport.minimized.unwrap_or(false),
        )
    });
    if maximized || minimized {
        return;
    }
    let Some(rect) = rect else {
        return;
    };
    let size = [rect.width().round(), rect.height().round()];
    let valid = size.iter().all(|side| {
        side.is_finite() && *side >= MIN_WINDOW_SIDE as f32 && *side <= MAX_WINDOW_SIDE as f32
    });
    if valid {
        app.more.window_size = Some([size[0] as u32, size[1] as u32]);
    }
}

fn parse_prefs(input: &str) -> PrefsPatch {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut patch = PrefsPatch::default();
    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        // 只恢复状态栏，忽略旧版工具栏和窗口置顶字段。
        if key == "status"
            && let Some(status) = parse_bool(value)
        {
            patch.status = Some(status);
        }
    }
    patch
}

fn parse_bool(value: &str) -> Option<bool> {
    if ["true", "1", "yes", "on"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        return Some(true);
    }
    if ["false", "0", "no", "off"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        return Some(false);
    }
    None
}

/// 原子写入：先写同目录临时文件再改名替换。历史记录模块复用同一写法。
pub(super) fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("设置路径没有父目录"))?;
    std::fs::create_dir_all(dir)?;

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("settings");
    let temp = dir.join(format!(".{name}.{pid}.{sequence}.tmp"));

    let result = write_settings_file(temp.as_path(), path, body);
    if result.is_err() {
        let _ = std::fs::remove_file(temp.as_path());
    }
    result
}

/// 先把完整内容刷入同目录临时文件，再用一次 rename 替换目标。
fn write_settings_file(temp: &Path, path: &Path, body: &str) -> std::io::Result<()> {
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(temp, path)
}

// ---------------------------------------------------------------------------
// 确认与系统集成
// ---------------------------------------------------------------------------

fn show_pending(app: &mut App, ctx: &egui::Context) {
    let Some(pending) = app.more.pending.take() else {
        return;
    };
    let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    let mut system: Option<SystemAction> = None;
    let mut admin = false;

    let _ = egui::Modal::new(egui::Id::new("newzip_more_pending")).show(ctx, |ui| {
        ui.set_min_width(430.0);
        ui.set_max_width(560.0);
        match &pending {
            Pending::System => {
                ui.label(
                    RichText::new("资源管理器与默认应用")
                        .size(17.0)
                        .strong()
                        .color(NAVY),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "将只在当前用户下写入本程序的注册表项，并且只新增右键命令：\n\
                         • 「使用 NewZip 打开」与各压缩包的「打开方式」候选；\n\
                         • 文件与文件夹的「使用 NewZip 压缩…」（--pack）；\n\
                         • ZIP / 7Z / RAR / TAR 等已支持压缩包的「使用 NewZip 解压…」\
                         （--extract）。\n\
                         压缩与解压命令只登记草稿，仍需你在 NewZip 里选择位置并确认，\
                         不会自动执行、不删除原包、不启动目标程序。\n\
                         不修改系统默认程序；注销只清除本安装自己写入的键值，\
                         其他路径或程序的同名注册保持不动。\n\
                         请明确选择一项；注销可撤销本安装之前的注册。",
                    )
                    .size(13.0)
                    .color(MUTED),
                );
                ui.add_space(10.0);
                if ui
                    .add(primary_button("确认注册右键菜单与打开方式"))
                    .clicked()
                {
                    system = Some(SystemAction::Install);
                }
                ui.add_space(4.0);
                if ui
                    .add(secondary_button("确认注销右键菜单与打开方式"))
                    .clicked()
                {
                    system = Some(SystemAction::Uninstall);
                }
                ui.add_space(4.0);
                if ui
                    .add(secondary_button("打开 Windows 默认应用设置"))
                    .clicked()
                {
                    system = Some(SystemAction::Defaults);
                }
            }
            Pending::Admin => {
                ui.label(
                    RichText::new("以管理员身份打开")
                        .size(17.0)
                        .strong()
                        .color(NAVY),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "将启动一个新的 NewZip 窗口并请求管理员权限。\n\
                         只有在你信任当前程序文件时才继续；系统会显示 UAC 提示。",
                    )
                    .size(13.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new("取消 UAC 会保留当前窗口，不会执行压缩、解压或系统修改。")
                        .size(12.0)
                        .color(MUTED),
                );
                ui.add_space(10.0);
                if ui.add(primary_button("确认以管理员身份打开")).clicked() {
                    admin = true;
                }
            }
        }
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        if ui.add(secondary_button("取消")).clicked() {
            cancel = true;
        }
    });

    if cancel {
        note(app, "已取消该操作");
        ctx.request_repaint();
        return;
    }
    if let Some(action) = system {
        apply_system(app, ctx, action);
    } else if admin {
        apply_admin(app, ctx);
    } else {
        app.more.pending = Some(pending);
    }
    ctx.request_repaint();
}

fn apply_system(app: &mut App, ctx: &egui::Context, action: SystemAction) {
    let (result, success) = match action {
        SystemAction::Install => (
            integration::install(),
            "已注册右键菜单与打开方式（含「使用 NewZip 压缩…」「使用 NewZip 解压…」命令）",
        ),
        SystemAction::Uninstall => (
            integration::uninstall(),
            "已注销本安装的右键菜单与打开方式（含压缩、解压命令）",
        ),
        SystemAction::Defaults => (integration::defaults(), "已打开 Windows 默认应用设置"),
    };
    match result {
        Ok(()) => note(app, success),
        Err(error) => fail(app, format!("系统集成失败：{error}")),
    }
    ctx.request_repaint();
}

fn apply_admin(app: &mut App, ctx: &egui::Context) {
    match integration::admin() {
        Ok(()) => note(app, "已请求以管理员身份打开新窗口"),
        Err(error) => fail(app, format!("无法以管理员身份打开：{error}")),
    }
    ctx.request_repaint();
}

// ---------------------------------------------------------------------------
// 剪贴板文件
// ---------------------------------------------------------------------------

fn start_copy(app: &mut App, ctx: &egui::Context) {
    let Some(archive) = app.archive.clone() else {
        fail(app, "请先打开压缩包");
        return;
    };
    if app.prefs.codepage != 0 {
        fail(
            app,
            "当前不是默认代码页；请先切回默认代码页再复制，避免按错误名称解压",
        );
        return;
    }
    let indices = app.browser.selection();
    if indices.is_empty() {
        fail(app, "请先选择要复制的文件或文件夹");
        return;
    }

    let temp = match super::cache::create_temp_dir(&app.options, "clip") {
        Ok(temp) => temp,
        Err(error) => {
            fail(app, error);
            return;
        }
    };
    let dest = temp.path().join("payload");
    let files = app.files.clone();
    let current = app.browser.current_dir();
    let slot = Arc::clone(&app.more.tmp_slot);

    // 复制前先解压到隔离目录：全程带进度，完成后必须由用户确认。
    app.spawn_tracked(ctx, "正在准备剪贴板文件", move |report| {
        newzip::extract_selected_with_progress(
            &archive,
            &files,
            &indices,
            &dest,
            None,
            &|files_done, files_total, bytes| report.report(files_done, files_total, bytes),
        )
        .map_err(|error| format!("复制准备失败：{error}"))?;
        let roots = layer_roots(&dest, &current, &files, &indices)?;
        if roots.is_empty() {
            return Err("所选条目没有可复制的文件或文件夹".to_owned());
        }
        // 临时目录里只有本次解出的内容，尽力把源包的下载来源标记带上去，
        // 这样粘贴出去的文件仍然带着"来自互联网"的提示。失败只影响提示，
        // 不影响复制本身。
        let zone_note = if newzip::zone::zone_of(&archive).is_some() {
            let (applied, _skipped) = newzip::zone::propagate_zone(&archive, &dest);
            if applied > 0 {
                format!("；已把下载来源标记带到 {applied} 个文件")
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let count = roots.len();
        integration::set_clipboard_files(&roots)?;

        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = guard.replace(temp);
        drop(guard);
        drop(previous);

        Ok((
            "已复制到剪贴板".to_owned(),
            format!(
                "已复制 {count} 项到剪贴板{zone_note}；请在本程序关闭前粘贴，剪贴板为明文，其他程序可读取。"
            ),
        ))
    });
    ctx.request_repaint();
}

/// 只返回临时解压根目录下、当前目录的直系文件/文件夹。
fn layer_roots(
    dest: &Path,
    current: &str,
    files: &[Entry],
    indices: &[usize],
) -> Result<Vec<PathBuf>, String> {
    let current_parts = name_parts(current);
    let mut base = dest.to_path_buf();
    for part in &current_parts {
        if !is_single_normal(part) {
            return Err("当前目录包含非法路径段，已拒绝复制".to_owned());
        }
        base.push(*part);
    }
    let mut roots: Vec<String> = Vec::new();

    for &index in indices {
        let entry = files
            .get(index)
            .ok_or_else(|| "所选条目已不存在，请刷新后重试".to_owned())?;
        let parts = name_parts(&entry.name);
        let matches_layer = current_parts
            .iter()
            .zip(parts.iter())
            .all(|(expected, actual)| *expected == *actual);
        if parts.len() <= current_parts.len() || !matches_layer {
            return Err("所选条目不在当前目录，无法生成剪贴板根路径".to_owned());
        }
        let root = parts[current_parts.len()];
        if root == ".." {
            return Err("条目名称包含非法路径段，已拒绝复制".to_owned());
        }
        if !roots.iter().any(|known| known.as_str() == root) {
            roots.push(root.to_owned());
        }
    }

    let mut paths = Vec::with_capacity(roots.len());
    for root in roots {
        if !is_single_normal(root.as_str()) {
            return Err("条目名称不是单一文件名，已拒绝复制".to_owned());
        }
        let path = base.join(root.as_str());
        if path.parent() != Some(base.as_path()) {
            return Err("条目根路径越出临时目录，已拒绝复制".to_owned());
        }
        let metadata = std::fs::symlink_metadata(path.as_path())
            .map_err(|_| "解压结果中找不到所选条目".to_owned())?;
        if metadata.file_type().is_symlink() {
            return Err("解压结果包含符号链接，已拒绝复制".to_owned());
        }
        if !metadata.is_file() && !metadata.is_dir() {
            return Err("解压结果不是普通文件或文件夹，已拒绝复制".to_owned());
        }
        paths.push(path);
    }
    Ok(paths)
}

fn is_single_normal(part: &str) -> bool {
    if part == ".." {
        return false;
    }
    let mut components = Path::new(part).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

fn name_parts(name: &str) -> Vec<&str> {
    name.split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect()
}

fn poll_clipboard(app: &mut App) {
    let fresh = {
        let mut guard = app
            .more
            .tmp_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    };
    if let Some(fresh) = fresh {
        // 替换时自动删除上一份临时目录；失败任务不会走到这里，旧剪贴板保持有效。
        app.more.clipboard_tmp = Some(fresh);
    }
}

/// 消费一次 [`Browser::take_drag`] 请求：只做入口校验并启动后台解压准备。
///
/// 请求一律消费掉，绝不积压到下一帧；被拒绝时不创建临时目录、不解压、不启动 OLE。
fn start_drag(app: &mut App, ctx: &egui::Context) {
    let Some(indices) = app.browser.take_drag() else {
        return;
    };
    // 上一份准备尚未收尾时又来了一次按下：旧快照一律作废，绝不复用或覆盖它。
    // 这样「准备中松开再按下」不会让旧结果在超时后误触发拖出。
    let pending = drag_pending(
        app.more.drag_prep,
        app.more
            .drag_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some(),
    );
    if pending {
        app.more.drag_released = true;
        note(app, "上一次拖出尚未完成，已忽略本次拖动");
        ctx.request_repaint();
        return;
    }
    if app.blocked() {
        note(app, "当前有其它操作在进行，已取消拖出");
        ctx.request_repaint();
        return;
    }
    let Some(archive) = app.archive.clone() else {
        fail(app, "请先打开压缩包");
        return;
    };
    if app.prefs.codepage != 0 {
        fail(
            app,
            "当前不是默认代码页；请先切回默认代码页再拖出，避免按错误名称解压",
        );
        return;
    }
    if indices.is_empty() {
        fail(app, "请先选择要拖出的文件或文件夹");
        return;
    }

    let temp = match super::cache::create_temp_dir(&app.options, "drag") {
        Ok(temp) => temp,
        Err(error) => {
            fail(app, error);
            return;
        }
    };
    let dest = temp.path().join("payload");
    let files = app.files.clone();
    let current = app.browser.current_dir();
    let slot = Arc::clone(&app.more.drag_slot);

    // 与剪贴板复制完全相同的解压与根路径校验；后台线程绝不触碰 OLE 或剪贴板。
    app.spawn(ctx, "正在准备拖出文件", move || {
        let result = (|| {
            newzip::extract_selected(&archive, &files, &indices, &dest, None)
                .map_err(|error| format!("拖出准备失败：{error}"))?;
            // 临时目录里只有本次解出的内容，尽力把源包的下载来源标记带上去，
            // 这样放到资源管理器里的文件仍然带着"来自互联网"的提示。
            if newzip::zone::zone_of(&archive).is_some() {
                let (_applied, _skipped) = newzip::zone::propagate_zone(&archive, &dest);
            }
            layer_roots(&dest, &current, &files, &indices)
        })();
        let roots = result?;
        if roots.is_empty() {
            return Err("所选条目没有可拖出的文件或文件夹".to_owned());
        }
        // 校验全部通过后才把 TempDir 交出；失败时它随闭包一起释放。
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(DragReady { temp, roots });
        drop(guard);
        Ok(Msg::Done("拖出准备完成".to_owned()))
    });
    // `blocked()` 已保证 `spawn` 会受理；受理即进入准备状态，直到后台收尾。
    app.more.drag_prep = true;
    app.more.drag_released = false;
    ctx.request_repaint();
}

/// 异步准备完成后，在 GUI 线程发起一次原生 OLE 拖放。
///
/// 工作线程先写结果槽、后发 `Msg::Done`，因此结果可能在 `App::busy` 仍为真时
/// 已经可见：此时只等待并请求重绘，绝不取走结果——否则这次拖出会被误取消。
/// 收尾之后按「准备期间是否见过松手」重新判定：松手后再按下也取消。
/// 成功后目录交给 [`More::drag_tmp`]，活到下一次成功拖出或 App 退出。
fn poll_drag(app: &mut App, ctx: &egui::Context) {
    if !app.more.drag_prep {
        return;
    }
    // 每帧采样真实左键；准备耗时可能跨越多帧，松手必须被记住。
    let button_down = left_button_down();
    app.more.drag_released = observe_release(app.more.drag_released, button_down);

    // 只等后台任务本身收尾（`App::busy`）；其它模态仍由下面的闸门取消并清理。
    if !drag_ready_to_take(app.busy) {
        // 忙碌时结果槽可能已有内容：只定时刷新继续采样左键，绝不取走或丢弃结果。
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
        return;
    }

    let ready = {
        let mut guard = app
            .more
            .drag_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    };
    app.more.drag_prep = false;
    let released = std::mem::take(&mut app.more.drag_released);
    // 后台任务失败时不会写入结果槽，`Msg::Failed` 已说明原因，这里不再重复提示。
    let Some(ready) = ready else {
        return;
    };
    let DragReady { temp, roots } = ready;

    if let Err(message) = drag_gate(app.blocked(), released, button_down) {
        drop(temp);
        note(app, message);
        ctx.request_repaint();
        return;
    }

    match dragout::drag_files(&roots) {
        Ok(true) => {
            // 先换下旧目录再丢弃：被放下的文件在本次拖放结束后仍需可读。
            let previous = app.more.drag_tmp.replace(temp);
            drop(previous);
            note(app, "已拖出所选文件；请在目标位置确认放下结果");
        }
        Ok(false) => {
            drop(temp);
            note(app, "已取消拖出");
        }
        Err(error) => {
            drop(temp);
            fail(app, format!("拖出失败：{error}"));
        }
    }
    ctx.request_repaint();
}

fn start_paste(app: &mut App, ctx: &egui::Context) {
    let paths = match integration::clipboard_files() {
        Ok(paths) => paths,
        Err(error) => {
            fail(app, format!("读取系统剪贴板失败：{error}"));
            return;
        }
    };
    if paths.is_empty() {
        fail(app, "系统剪贴板中没有可粘贴的文件或文件夹");
        return;
    }

    if app.archive.is_none() {
        app.error = false;
        app.jobs.pack(paths);
        ctx.request_repaint();
        return;
    }

    if app.prefs.codepage != 0 {
        fail(app, "当前不是默认代码页；请先切回默认代码页再粘贴文件");
        return;
    }
    let Some(archive) = app.archive.clone() else {
        return;
    };
    if !is_plain_zip(&archive) {
        fail(app, "仅普通 .zip 压缩包支持粘贴文件");
        return;
    }

    // `actions::paste` 自己会显示确认框并负责备份与原子写回；这里只做入口校验。
    super::actions::paste(app, ctx, paths);
    ctx.request_repaint();
}

// ---------------------------------------------------------------------------
// 文本编辑
// ---------------------------------------------------------------------------

fn start_edit(app: &mut App, ctx: &egui::Context) {
    let Some(archive) = app.archive.clone() else {
        fail(app, "请先打开压缩包");
        return;
    };
    if app.prefs.codepage != 0 {
        fail(app, "当前不是默认代码页；请先切回默认代码页再编辑文本");
        return;
    }
    if !is_plain_zip(&archive) {
        fail(app, "仅普通 .zip 压缩包支持内置文本编辑");
        return;
    }

    let indices = app.browser.selection();
    let index = match pick_text_index(&app.files, &indices) {
        Ok(index) => index,
        Err(message) => {
            fail(app, message);
            return;
        }
    };

    match archive_has_encrypted_entry(&archive) {
        Ok(false) => {}
        Ok(true) => {
            // 混合包里仍可编辑未加密条目；只有选中的条目本身加密时才拒绝。
            // 判定只读中央目录，不解压、不需要密码。
            match entry_read_only(&archive, &app.files, index) {
                Ok(true) => {
                    fail(
                        app,
                        "所选条目已加密，加密条目只读；请选择未加密的条目，或先解除加密",
                    );
                    return;
                }
                Ok(false) => {}
                Err(error) => {
                    fail(app, format!("无法检查条目的加密状态：{error}"));
                    return;
                }
            }
        }
        Err(error) => {
            fail(app, format!("无法检查压缩包加密状态：{error}"));
            return;
        }
    }

    let bytes = match newzip::read_entry(&archive, index, None, MAX_EDIT_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            fail(app, format!("读取文本失败：{error}"));
            return;
        }
    };
    // 编码完全由设置中心决定：0 沿用原有（严格 UTF-8）、1 严格 UTF-8、2 GBK。
    // 其它值（理论上已被校验挡掉）一律退回原有行为，绝不猜测。
    let encoding = match app.options.text_encoding {
        ENCODING_UTF8 => ENCODING_UTF8,
        ENCODING_GBK => ENCODING_GBK,
        _ => ENCODING_AUTO,
    };
    let decoded = match decode_text(&bytes, encoding) {
        Ok(decoded) => decoded,
        Err(message) => {
            fail(app, format!("无法编辑：{message}"));
            return;
        }
    };
    let name = app.files[index]
        .name
        .trim_end_matches(['/', '\\'])
        .to_owned();
    // GBK 字节写回不能先转成 String，因此记下原包指纹，写回前再由后台核对一次；
    // 取不到指纹时写回只做普通 ZIP 校验，仍会先备份原包。
    let gbk = decoded.gbk;
    let fingerprint = if gbk {
        external::fingerprint(&archive).ok()
    } else {
        None
    };
    let read_only = decoded.read_only;
    app.more.editor = Some(Editor {
        index,
        name,
        original: decoded.text.clone(),
        text: decoded.text,
        bom: decoded.bom,
        crlf: decoded.crlf,
        gbk,
        read_only: read_only.clone(),
        fingerprint,
        error: None,
    });
    let encoding_label = if gbk { "GBK" } else { "UTF-8" };
    match read_only {
        Some(reason) => note(
            app,
            format!("已按 {encoding_label} 打开文本（只读）：{reason}；保存已禁用，不会改写内容"),
        ),
        None => note(
            app,
            format!("已按 {encoding_label} 打开文本编辑器；保存前不会修改压缩包"),
        ),
    }
    ctx.request_repaint();
}

fn show_editor(app: &mut App, ctx: &egui::Context) {
    let Some(mut editor) = app.more.editor.take() else {
        return;
    };
    let mut save = false;
    let mut cancel = false;
    let read_only = editor.read_only.is_some();
    // 闭包里只可变借用 `editor.text`，其余字段先在闭包外取好值，
    // 避免同时对 `editor` 的同一结构体做可变与不可变借用。
    let name = editor.name.clone();
    let gbk = editor.gbk;
    let bom_flag = editor.bom;
    let crlf = editor.crlf;
    let read_only_reason = editor.read_only.clone();
    let error = editor.error.clone();

    let _ = egui::Modal::new(egui::Id::new("newzip_more_editor")).show(ctx, |ui| {
        ui.set_min_width(680.0);
        ui.set_max_width(760.0);
        ui.label(
            RichText::new("编辑压缩包内文本")
                .size(17.0)
                .strong()
                .color(NAVY),
        );
        ui.add_space(2.0);
        ui.label(RichText::new(name.as_str()).size(12.5).color(MUTED));
        ui.add_space(6.0);

        let encoding = if gbk { "GBK" } else { "UTF-8" };
        let bom = if gbk {
            String::new()
        } else if bom_flag {
            " · BOM：有（保存时保留）".to_owned()
        } else {
            " · BOM：无".to_owned()
        };
        let ending = if crlf { "CRLF" } else { "LF" };
        let mode = if read_only { "（只读）" } else { "" };
        ui.label(
            RichText::new(format!("{encoding}{bom} · 行尾：{ending}{mode}"))
                .size(12.0)
                .color(MUTED),
        );
        ui.add_space(4.0);

        if let Some(reason) = &read_only_reason {
            ui.label(RichText::new(reason.as_str()).size(12.0).color(ERROR));
            ui.add_space(4.0);
        }

        ui.add_enabled_ui(!read_only, |ui| {
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut editor.text)
                            .code_editor()
                            .desired_width(f32::INFINITY)
                            .desired_rows(16)
                            .hint_text("在此编辑文本"),
                    );
                });
        });

        if let Some(error) = &error {
            ui.add_space(4.0);
            ui.label(RichText::new(error.as_str()).size(12.0).color(ERROR));
        }

        ui.add_space(6.0);
        let hint = if read_only {
            "本文件无法按当前编码无损写回，已改为只读：内容不会被改写，也不会保存。".to_owned()
        } else if gbk {
            "保存会按 GBK 写回并修改压缩包：NewZip 会先备份原包，再原子替换。\
             只允许完全能用 GBK 表示的字符，否则拒绝保存；行尾保持不变。"
                .to_owned()
        } else {
            "保存会按 UTF-8 写回并修改压缩包：NewZip 会先备份原包，再原子替换。\
             BOM 与原始行尾保持不变；请勿在其它程序中同时修改此压缩包。"
                .to_owned()
        };
        ui.label(RichText::new(hint).size(12.0).color(MUTED));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if !read_only && ui.add(primary_button("保存并替换")).clicked() {
                save = true;
            }
            if ui.add(secondary_button("取消")).clicked() {
                cancel = true;
            }
        });
    });

    if save {
        // 只读会话绝不写回，即使按钮状态被绕过也在这里再挡一次。
        if let Some(reason) = &editor.read_only {
            editor.error = Some(reason.clone());
            app.more.editor = Some(editor);
            ctx.request_repaint();
            return;
        }
        let restored = match restore_bytes(&editor.text, editor.bom, editor.crlf, editor.gbk) {
            Ok(bytes) => bytes,
            Err(message) => {
                editor.error = Some(message);
                app.more.editor = Some(editor);
                ctx.request_repaint();
                return;
            }
        };
        let size = restored.len();
        if u64::try_from(size).unwrap_or(u64::MAX) >= MAX_EDIT_BYTES {
            editor.error = Some(format!("编辑后大小 {size} 字节，达到 2 MiB 上限"));
            app.more.editor = Some(editor);
            ctx.request_repaint();
            return;
        }
        if editor.text == editor.original {
            note(app, "文本未修改，未写入压缩包");
            ctx.request_repaint();
            return;
        }
        // GBK 会话写回的字节不是 UTF-8，必须走按字节写回的通道（同样有 .bak
        // 备份、原子替换与列表刷新），绝不先转成 String 再变成别的编码。
        if editor.gbk {
            let editor_fingerprint = editor.fingerprint;
            // 写回副本放在独立临时目录里（不登记缓存清单）：成功随任务释放，
            // 失败由 replace_external 保留并报出路径，内容不丢。
            let temp = match tempfile::Builder::new().prefix("newzip-text-").tempdir() {
                Ok(temp) => temp,
                Err(error) => {
                    editor.error = Some(format!("无法创建写回临时目录：{error}"));
                    app.more.editor = Some(editor);
                    ctx.request_repaint();
                    return;
                }
            };
            if let Err(error) = std::fs::write(temp.path().join("document.txt"), &restored) {
                editor.error = Some(format!("无法准备写回内容：{error}"));
                app.more.editor = Some(editor);
                ctx.request_repaint();
                return;
            }
            super::actions::replace_external(
                app,
                ctx,
                editor.index,
                restored,
                temp,
                move |archive: &Path| match editor_fingerprint {
                    Some(expected) => external::verify_unchanged(archive, expected),
                    // 打不开原包时取不到指纹：只用普通 ZIP 校验，写回仍会再备份。
                    None => {
                        if is_plain_zip(archive) {
                            Ok(())
                        } else {
                            Err("压缩包已不是可编辑的普通 .zip，已拒绝写回".to_owned())
                        }
                    }
                },
            );
            ctx.request_repaint();
            return;
        }
        let text = match String::from_utf8(restored) {
            Ok(text) => text,
            Err(_) => {
                editor.error = Some("内部编码错误，未保存".to_owned());
                app.more.editor = Some(editor);
                ctx.request_repaint();
                return;
            }
        };
        // 由 actions 统一完成原包备份、原子替换与列表刷新。
        super::actions::replace_text(app, ctx, editor.index, text);
        ctx.request_repaint();
        return;
    }

    if cancel {
        note(app, "已取消文本编辑");
        ctx.request_repaint();
        return;
    }
    app.more.editor = Some(editor);
}

fn pick_text_index(files: &[Entry], indices: &[usize]) -> Result<usize, String> {
    if indices.len() != 1 {
        return Err("请只选择一个文本文件".to_owned());
    }
    let index = indices[0];
    let entry = files
        .get(index)
        .ok_or_else(|| "所选条目已不存在，请刷新后重试".to_owned())?;
    if entry.is_dir {
        return Err("文件夹不能作为文本编辑".to_owned());
    }
    if entry.size >= MAX_EDIT_BYTES {
        let size = entry.size;
        return Err(format!("文件大小 {size} 字节，不小于 2 MiB 编辑上限"));
    }
    Ok(index)
}

/// 按设置里的编码解码文本。
///
/// `encoding` 与 `Options::text_encoding` 同值：[`ENCODING_AUTO`] 沿用原有行为
/// （严格 UTF-8，自动识别并保留 BOM）；[`ENCODING_UTF8`] 严格 UTF-8，并且明确
/// 拒绝 UTF-16 字节序标记；[`ENCODING_GBK`] 按代码页 936 解码。
///
/// 任何"解码成功但无法逐字节无损写回"的情况都不会报错退出，而是返回带
/// `read_only` 的结果：用户仍能查看与对照，但保存被禁用，绝不会把内容改写成
/// 另一种编码或替换字符。
fn decode_text(bytes: &[u8], encoding: u32) -> Result<Decoded, String> {
    if encoding == ENCODING_GBK {
        return decode_gbk(bytes);
    }
    let strict = encoding == ENCODING_UTF8;
    if strict && (bytes.starts_with(UTF16_LE_BOM) || bytes.starts_with(UTF16_BE_BOM)) {
        return Err("文件带 UTF-16 字节序标记，不是 UTF-8 文本；请改用自动或 GBK".to_owned());
    }
    let (bom, body) = match bytes.strip_prefix(UTF8_BOM) {
        Some(body) => (true, body),
        None => (false, bytes),
    };
    let raw = std::str::from_utf8(body).map_err(|_| "不是有效的 UTF-8 文本".to_owned())?;
    let (text, crlf) = normalize_text(raw)?;
    Ok(Decoded {
        text,
        bom,
        crlf,
        gbk: false,
        read_only: None,
    })
}

/// 按 GBK（代码页 936）解码；在 Windows 上走系统代码页，不引入新依赖。
///
/// 只有"字节结构合法，且解码后再按 GBK 编码得到的字节与原文件完全一致"时才允许
/// 写回；否则（含带 UTF-8 BOM、包含替换字符/私有区字符、无法回写字符等）返回只读
/// 结果或直接报错，绝不把非法字节当成普通文本编辑。
fn decode_gbk(bytes: &[u8]) -> Result<Decoded, String> {
    // 带 UTF-8 BOM 的内容编码明确，按 UTF-8 打开并保持 UTF-8 写回，绝不改名换码。
    if let Some(body) = bytes.strip_prefix(UTF8_BOM) {
        let raw =
            std::str::from_utf8(body).map_err(|_| "带 BOM 但不是有效的 UTF-8 文本".to_owned())?;
        let (text, crlf) = normalize_text(raw)?;
        return Ok(Decoded {
            text,
            bom: true,
            crlf,
            gbk: false,
            read_only: Some("文件带 UTF-8 BOM，已按 UTF-8 打开".to_owned()),
        });
    }
    if bytes.starts_with(UTF16_LE_BOM) || bytes.starts_with(UTF16_BE_BOM) {
        return Err("文件带 UTF-16 字节序标记，不是 GBK 文本；请改用自动或 UTF-8".to_owned());
    }
    let raw = gbk_decode(bytes).map_err(|error| format!("不是有效的 GBK 文本：{error}"))?;
    let (text, crlf) = normalize_text(raw.as_str())?;
    // 逐字节无损判定用的是**原始解码结果**，与行尾归一化无关。另外拒绝私有区字符：
    // Windows 936 会把未定义的双字节映射到 U+E000..U+F8FF，这类内容同样不可编辑。
    let has_private_use = raw
        .chars()
        .any(|ch| matches!(ch, '\u{E000}'..='\u{F8FF}') || ch == '\u{FFFD}');
    let read_only = if has_private_use {
        Some("包含未定义的 GBK 字节（私有区字符），已改为只读".to_owned())
    } else if gbk_encode(raw.as_str()).ok().as_deref() == Some(bytes) {
        None
    } else {
        Some("内容无法按 GBK 逐字节无损写回，已改为只读".to_owned())
    };
    Ok(Decoded {
        text,
        bom: false,
        crlf,
        gbk: true,
        read_only,
    })
}

/// 行尾归一化与安全检查：控制字符、孤立 CR、混用行尾都拒绝，
/// 以免保存时把行尾改掉。返回 `(LF 文本, 是否 CRLF)`。
fn normalize_text(raw: &str) -> Result<(String, bool), String> {
    if raw
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err("包含二进制或控制字符，已拒绝编辑".to_owned());
    }
    let crlf = raw.matches("\r\n").count();
    let lf = raw.matches('\n').count();
    let cr = raw.matches('\r').count();
    if cr != crlf {
        return Err("包含孤立的回车符（旧式 Mac 行尾），无法安全保留行尾".to_owned());
    }
    let lf_only = lf - crlf;
    if crlf > 0 && lf_only > 0 {
        return Err("文件混用 CRLF 与 LF 行尾，无法安全保留行尾".to_owned());
    }
    let text = if crlf > 0 {
        raw.replace("\r\n", "\n")
    } else {
        raw.to_owned()
    };
    Ok((text, crlf > 0))
}

fn restore_text(text: &str, bom: bool, crlf: bool) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let body = if crlf {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    };
    let mut out = String::with_capacity(body.len() + 3);
    if bom {
        out.push('\u{feff}');
    }
    out.push_str(&body);
    out
}

/// 按打开时的编码把编辑结果还原成待写回的字节。
///
/// GBK 会话在编码前先校验：任何一个字符无法用 GBK 表示都直接拒绝保存，
/// 绝不写入 `?` 之类的替换字符；行尾与 BOM 沿用原有规则。
fn restore_bytes(text: &str, bom: bool, crlf: bool, gbk: bool) -> Result<Vec<u8>, String> {
    if gbk {
        if bom {
            return Err("GBK 文本不支持 BOM，未保存".to_owned());
        }
        // 替换字符与私有区字符都不是文本内容：宁可拒绝保存，也不写回未定义的字节。
        if text
            .chars()
            .any(|ch| ch == '\u{FFFD}' || matches!(ch, '\u{E000}'..='\u{F8FF}'))
        {
            return Err("包含替换字符或未定义的 GBK 字符，未保存".to_owned());
        }
        let body = restore_text(text, false, crlf);
        validate_text(body.as_str())?;
        let bytes = gbk_encode(body.as_str())
            .map_err(|error| format!("有字符无法用 GBK 表示，未保存：{error}"))?;
        // 写回前再按字节结构核对一次：编码结果必须仍是合法 GBK 序列。
        gbk_bytes_valid(bytes.as_slice())
            .map_err(|error| format!("编码结果不是合法 GBK，未保存：{error}"))?;
        return Ok(bytes);
    }
    let restored = restore_text(text, bom, crlf);
    validate_text(restored.as_str())?;
    Ok(restored.into_bytes())
}

fn validate_text(text: &str) -> Result<(), String> {
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err("文本包含二进制或控制字符，未保存".to_owned());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// GBK（代码页 936）：只调用系统 API，不引入新的 crate
// ---------------------------------------------------------------------------

/// 按 GBK（代码页 936）字节结构做严格校验，绝不依赖系统代码页的宽松映射。
///
/// Windows 的 936 代码页会把 `0xFF`、`0x80` 这类非法字节以及部分未定义的双字节
/// 映射成私有区字符，并且**能原样往返**；单看往返判定就会把它们误认为可保存。
/// 因此这里先按 GBK 的字节结构逐字节检查：
///
/// * `0x00..=0x7F`：ASCII 单字节；
/// * `0x81..=0xFE`：双字节首字节，后面必须紧跟一个 `0x40..=0xFE`（`0x7F` 除外）的
///   尾字节；
/// * `0x80`、`0xFF` 以及任何非法尾字节、孤立首字节一律拒绝。
fn gbk_bytes_valid(bytes: &[u8]) -> Result<(), &'static str> {
    let mut index = 0;
    while index < bytes.len() {
        let lead = bytes[index];
        if lead <= 0x7F {
            index += 1;
            continue;
        }
        if !(0x81..=0xFE).contains(&lead) {
            // 0x80 与 0xFF 既不是 ASCII，也不是合法的 GBK 首字节。
            return Err("包含非法的 GBK 首字节");
        }
        let Some(&trail) = bytes.get(index + 1) else {
            return Err("GBK 双字节序列缺少尾字节（孤立首字节）");
        };
        if !(0x40..=0xFE).contains(&trail) || trail == 0x7F {
            return Err("包含非法的 GBK 尾字节");
        }
        index += 2;
    }
    Ok(())
}

/// 严格解码：非法 GBK 字节序列直接失败，绝不产出替换字符。
///
/// 旧系统若不支持 `MB_ERR_INVALID_CHARS`，退化为宽松解码；此时非法字节会变成
/// U+FFFD，[`decode_gbk`] 会直接拒绝（不进入编辑器）。字节结构本身先由
/// [`gbk_bytes_valid`] 检查，不依赖代码页是否为非法字节编造私有区字符。
#[cfg(windows)]
fn gbk_decode(bytes: &[u8]) -> Result<String, String> {
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;
    // 空文件在两种标志下都会得到 0 个单元，必须单独放行，否则空文本无法打开。
    if bytes.is_empty() {
        return Ok(String::new());
    }
    // 先按 GBK 字节结构严格检查：系统代码页会把 0xFF 等非法字节映射成私有区字符
    // 且能原样往返，只靠往返判定发现不了它们。
    gbk_bytes_valid(bytes).map_err(|error| error.to_owned())?;
    let text = match gbk_decode_with(bytes, MB_ERR_INVALID_CHARS) {
        Some(text) => text,
        // 严格标志不被支持时退化为宽松解码，但字节结构已通过检查。
        None => gbk_decode_with(bytes, 0).ok_or_else(|| "字节序列不符合 GBK".to_owned())?,
    };
    // 解码结果里出现替换字符说明系统其实没读懂这段字节：直接拒绝，绝不显示成文本。
    if text.contains('\u{FFFD}') {
        return Err("字节序列不符合 GBK".to_owned());
    }
    Ok(text)
}

/// 用给定标志做一次完整解码；返回 `None` 表示本次调用失败（例如标志不被支持）。
#[cfg(windows)]
fn gbk_decode_with(bytes: &[u8], flags: u32) -> Option<String> {
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: 只读借用 `bytes`，长度取自同一个切片；首次调用传入空输出缓冲区。
    let units = unsafe {
        MultiByteToWideChar(
            GBK_CODE_PAGE,
            flags,
            bytes.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
        )
    };
    if units <= 0 {
        return None;
    }
    let mut wide = vec![0_u16; units as usize];
    // SAFETY: `wide` 容量恰为 `units` 个 UTF-16 单元，写入不越界。
    let written = unsafe {
        MultiByteToWideChar(
            GBK_CODE_PAGE,
            flags,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            units,
        )
    };
    if written != units {
        return None;
    }
    String::from_utf16(&wide).ok()
}

/// 严格编码：出现无法用 GBK 表示的字符即失败（不产生 `?` 替换）。
#[cfg(windows)]
fn gbk_encode(text: &str) -> Result<Vec<u8>, String> {
    /// 禁止"最佳匹配"映射，配合 `used_default` 检测不可表示字符。
    const WC_NO_BEST_FIT_CHARS: u32 = 0x0000_0400;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let wide: Vec<u16> = text.encode_utf16().collect();
    let len = i32::try_from(wide.len()).map_err(|_| "文本过大".to_owned())?;
    let mut used_default = 0_i32;
    // SAFETY: 只读借用 `wide`；输出缓冲区为空，仅查询所需字节数。
    let bytes = unsafe {
        WideCharToMultiByte(
            GBK_CODE_PAGE,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            &mut used_default,
        )
    };
    if bytes <= 0 {
        return Err("文本无法转换为 GBK".to_owned());
    }
    if used_default != 0 {
        return Err("包含无法用 GBK 表示的字符".to_owned());
    }
    let mut out = vec![0_u8; bytes as usize];
    used_default = 0;
    // SAFETY: `out` 容量恰为查询到的字节数；再次检测替换字符。
    let written = unsafe {
        WideCharToMultiByte(
            GBK_CODE_PAGE,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            len,
            out.as_mut_ptr(),
            bytes,
            std::ptr::null(),
            &mut used_default,
        )
    };
    if written != bytes || used_default != 0 {
        return Err("包含无法用 GBK 表示的字符".to_owned());
    }
    Ok(out)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn MultiByteToWideChar(
        code_page: u32,
        flags: u32,
        multi_byte_str: *const u8,
        cb_multi_byte: i32,
        wide_char_str: *mut u16,
        cch_wide_char: i32,
    ) -> i32;
    fn WideCharToMultiByte(
        code_page: u32,
        flags: u32,
        wide_char_str: *const u16,
        cch_wide_char: i32,
        multi_byte_str: *mut u8,
        cb_multi_byte: i32,
        default_char: *const u8,
        used_default_char: *mut i32,
    ) -> i32;
}

/// 非 Windows 平台没有代码页 936：明确报错，绝不猜测编码。
#[cfg(not(windows))]
fn gbk_decode(_bytes: &[u8]) -> Result<String, String> {
    Err("当前平台不支持 GBK（代码页 936）".to_owned())
}

#[cfg(not(windows))]
fn gbk_encode(_text: &str) -> Result<Vec<u8>, String> {
    Err("当前平台不支持 GBK（代码页 936）".to_owned())
}

// ---------------------------------------------------------------------------
// 普通 ZIP 检查
// ---------------------------------------------------------------------------

fn is_plain_zip(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    if !extension.eq_ignore_ascii_case("zip") {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut signature = [0_u8; 8];
    let mut len = 0;
    while len < signature.len() {
        match file.read(&mut signature[len..]) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    let signature = &signature[..len];
    !(signature.starts_with(&SEVENZ_SIGNATURE)
        || signature.starts_with(&RAR4_SIGNATURE)
        || signature.starts_with(&RAR5_SIGNATURE))
}

/// 只判断是否含加密条目，供文本编辑与 actions 的自解压包前置校验共用。
pub(super) fn archive_has_encrypted_entry(archive: &Path) -> Result<bool, String> {
    let file = std::fs::File::open(archive).map_err(|error| format!("无法打开压缩包：{error}"))?;
    let zip = zip::ZipArchive::new(file).map_err(|error| format!("无法读取 ZIP 结构：{error}"))?;
    for index in 0..zip.len() {
        let entry = zip
            .by_index_data(index)
            .map_err(|error| format!("无法读取第 {index} 个条目：{error}"))?;
        if entry.encrypted() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 第 `index` 个条目是否只读（加密条目，或含加密后代的目录）。
///
/// 只读中央目录，不需要密码；读取失败如实报错，由调用方拒绝操作。
fn entry_read_only(archive: &Path, files: &[Entry], index: usize) -> Result<bool, String> {
    let flags = newzip::zip_encryption_flags(archive)
        .map_err(|error| format!("无法读取加密状态：{error}"))?;
    let read_only = newzip::edit::read_only_entries(files, &flags);
    read_only
        .get(index)
        .copied()
        .ok_or_else(|| "所选条目已不存在，请重新列表".to_owned())
}

// ---------------------------------------------------------------------------
// 界面小工具
// ---------------------------------------------------------------------------

fn primary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label).size(13.0).color(WHITE))
        .fill(BLUE)
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::Vec2::new(120.0, 30.0))
}

fn secondary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label).size(13.0).color(NAVY))
        .fill(WHITE)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::Vec2::new(82.0, 30.0))
}

fn note(app: &mut App, message: impl Into<String>) {
    app.status = message.into();
    app.error = false;
}

fn fail(app: &mut App, message: impl Into<String>) {
    let message = message.into();
    app.status = format!("错误：{message}");
    app.error = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, size: u64) -> Entry {
        Entry {
            name: name.to_owned(),
            size,
            compressed_size: if is_dir { 0 } else { size / 2 },
            method: if is_dir {
                "Stored".to_owned()
            } else {
                "Deflated".to_owned()
            },
            is_dir,
        }
    }

    #[test]
    fn settings_ignore_legacy_toolbar_and_topmost() {
        let body = settings_body(true);
        assert_eq!(body, "status=true\n");
        assert!(!body.contains("recent"));
        assert!(!body.contains("password"));
        assert!(!body.contains("codepage"));

        let parsed = parse_prefs(
            "\u{feff}version=1\r\n\
             toolbar = 1\r\n\
             status=false\r\n\
             topmost=TRUE\r\n\
             recent=C:\\Users\\example\\secret.zip\r\n\
             password=hidden\r\n\
             codepage=936\r\n",
        );
        assert_eq!(
            parsed,
            PrefsPatch {
                status: Some(false),
            }
        );
    }

    #[test]
    fn settings_reject_invalid_values_without_resetting_others() {
        assert_eq!(
            parse_prefs("toolbar=3\nstatus=maybe\ntopmost=\nunknown=1\n"),
            PrefsPatch::default()
        );
        assert_eq!(
            parse_prefs("status=0\ntopmost=off\n"),
            PrefsPatch {
                status: Some(false),
            }
        );
        assert_eq!(parse_bool("YES"), Some(true));
        assert_eq!(parse_bool("nonsense"), None);
    }

    #[test]
    fn settings_write_replaces_atomically_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("NewZip").join(SETTINGS_FILE);
        let first = settings_body(false);
        write_atomic(path.as_path(), first.as_str()).unwrap();
        assert_eq!(std::fs::read_to_string(path.as_path()).unwrap(), first);

        let second = settings_body(true);
        write_atomic(path.as_path(), second.as_str()).unwrap();
        assert_eq!(std::fs::read_to_string(path.as_path()).unwrap(), second);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn appearance_settings_never_carry_options_keys() {
        // `save_prefs` 只写外观三项；长期偏好有自己的独立文件（`options-v1.txt`），
        // 因此保存窗口尺寸等外观变化绝不会重写 options 文件。
        let mut body = settings_body(true);
        body.push_str("view_v2=123\nsize_v2=800,600\n");
        for key in [
            "text_encoding",
            "font_size",
            "row_height",
            "compression_level",
            "temp_dir",
            "editor",
            "output_dir",
            "dark",
            "show_sidebar",
            "diagnostics",
            "experimental",
        ] {
            assert!(
                !body.contains(key),
                "外观设置文件不得包含偏好键 {key}：{body}"
            );
        }
    }

    #[test]
    fn text_edit_requires_exactly_one_small_file() {
        let files = [
            entry("ok.txt", false, MAX_EDIT_BYTES - 1),
            entry("too-big.txt", false, MAX_EDIT_BYTES),
            entry("folder/", true, 0),
        ];
        assert_eq!(pick_text_index(&files, &[0]).unwrap(), 0);
        assert!(pick_text_index(&files, &[1]).is_err());
        assert!(pick_text_index(&files, &[2]).is_err());
        assert!(pick_text_index(&files, &[0, 1]).is_err());
        assert!(pick_text_index(&files, &[]).is_err());
        assert!(pick_text_index(&files, &[99]).is_err());
    }

    #[test]
    fn text_decode_preserves_bom_and_rejects_unsafe_inputs() {
        let decoded = decode_text(b"\xEF\xBB\xBFa\r\nb", ENCODING_AUTO).unwrap();
        assert_eq!(decoded.text, "a\nb");
        assert!(decoded.bom);
        assert!(decoded.crlf);
        assert!(!decoded.gbk);
        assert!(decoded.read_only.is_none());
        assert_eq!(restore_text(&decoded.text, true, true), "\u{feff}a\r\nb");
        assert_eq!(restore_text("a\nb", false, false), "a\nb");

        assert!(
            decode_text(b"a\r\nb\nc", ENCODING_AUTO).is_err(),
            "混用行尾必须拒绝"
        );
        assert!(
            decode_text(b"a\rb", ENCODING_AUTO).is_err(),
            "孤立 CR 必须拒绝"
        );
        assert!(decode_text(b"a\0b", ENCODING_AUTO).is_err(), "NUL 必须拒绝");
        assert!(
            decode_text(b"a\x01b", ENCODING_AUTO).is_err(),
            "控制字符必须拒绝"
        );
        assert!(
            decode_text(&[0xFF, 0xFE], ENCODING_AUTO).is_err(),
            "非 UTF-8 必须拒绝"
        );
        assert!(validate_text("\u{feff}a\r\nb").is_ok());
    }

    #[test]
    fn auto_and_strict_utf8_keep_the_old_behaviour_for_utf8_text() {
        let bytes = "中文\r\n第二行".as_bytes();
        for mode in [ENCODING_AUTO, ENCODING_UTF8] {
            let decoded = decode_text(bytes, mode).unwrap();
            assert_eq!(decoded.text, "中文\n第二行");
            assert!(decoded.crlf && !decoded.bom && !decoded.gbk);
            assert!(decoded.read_only.is_none());
            assert_eq!(
                restore_bytes(&decoded.text, decoded.bom, decoded.crlf, decoded.gbk).unwrap(),
                bytes
            );
        }
        // BOM 在两种 UTF-8 模式下都保留，且能原样写回。
        let bom_text = "\u{feff}abc".as_bytes();
        for mode in [ENCODING_AUTO, ENCODING_UTF8] {
            let decoded = decode_text(bom_text, mode).unwrap();
            assert!(decoded.bom);
            assert_eq!(
                restore_bytes(&decoded.text, decoded.bom, decoded.crlf, decoded.gbk).unwrap(),
                bom_text
            );
        }
        // 严格 UTF-8 明确拒绝 UTF-16 字节序标记，绝不猜测编码。
        assert!(decode_text(&[0xFF, 0xFE, b'a', 0x00], ENCODING_UTF8).is_err());
        assert!(decode_text(&[0xFE, 0xFF, 0x00, b'a'], ENCODING_UTF8).is_err());
        // 非 UTF-8 字节在严格模式下同样拒绝。
        assert!(decode_text(&[0xD6, 0xD0, 0xCE, 0xC4], ENCODING_UTF8).is_err());
    }

    #[test]
    fn restore_bytes_rejects_control_characters_and_bom_for_gbk() {
        assert!(restore_bytes("a\x01b", false, false, false).is_err());
        assert!(restore_bytes("a\x01b", false, false, true).is_err());
        // GBK 文本从不带 BOM：即使误传也拒绝写回。
        assert!(restore_bytes("a", true, false, true).is_err());
        assert_eq!(
            restore_bytes("a\nb", false, true, false).unwrap(),
            b"a\r\nb".to_vec()
        );
    }

    #[test]
    fn gbk_byte_structure_check_does_not_need_the_code_page() {
        // 纯字节检查在所有平台都可用：非法序列一律拒绝，合法序列一律通过。
        for bad in [
            &[0xFFu8][..],
            &[0x80][..],
            &[0xD6][..],
            &[0xD6, 0x7F][..],
            &[0xD6, 0xFF][..],
            &[b'a', 0xD6][..],
        ] {
            assert!(
                gbk_bytes_valid(bad).is_err(),
                "必须拒绝非法 GBK 序列：{bad:?}"
            );
        }
        for good in [
            &b""[..],
            &b"plain ascii \r\n"[..],
            &[0xD6, 0xD0, 0xCE, 0xC4][..],
            &[0x81, 0x40][..],
            &[0xFE, 0xFE][..],
        ] {
            assert!(
                gbk_bytes_valid(good).is_ok(),
                "必须接受合法 GBK 序列：{good:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn gbk_roundtrip_is_lossless_and_unsafe_bytes_become_read_only() {
        // "中文" 的 GBK 编码。
        let gbk_bytes = [0xD6u8, 0xD0, 0xCE, 0xC4];
        assert_eq!(gbk_encode("中文").unwrap(), gbk_bytes.to_vec());
        assert_eq!(gbk_decode(&gbk_bytes).unwrap(), "中文");

        let decoded = decode_text(&gbk_bytes, ENCODING_GBK).unwrap();
        assert_eq!(decoded.text, "中文");
        assert!(decoded.gbk && !decoded.bom);
        assert!(
            decoded.read_only.is_none(),
            "可无损往返的 GBK 文本必须可保存"
        );
        assert_eq!(
            restore_bytes(&decoded.text, decoded.bom, decoded.crlf, decoded.gbk).unwrap(),
            gbk_bytes.to_vec()
        );

        // 孤立 CR 在 GBK 下同样拒绝，绝不改掉行尾。
        assert!(decode_text(&[0xD6, 0xD0, b'\r'], ENCODING_GBK).is_err());
        // Windows 936 会把 0xFF 映射成私有区字符且能原样往返，因此必须直接拒绝：
        // 既不能进入编辑器，也不能在保存时被静默改写。
        assert!(
            gbk_bytes_valid(&[0xFF, 0xFF, 0xFF]).is_err(),
            "0xFF 不是合法 GBK 首字节"
        );
        assert!(
            gbk_decode(&[0xFF, 0xFF, 0xFF]).is_err(),
            "0xFF 不得被解码成私有区字符"
        );
        assert!(decode_text(&[0xFF, 0xFF, 0xFF], ENCODING_GBK).is_err());
        // 严格编码拒绝 GBK 无法表示的字符（这里是希伯来字母），而不是写入 '?'。
        assert!(gbk_encode("中文\u{05D0}").is_err());
        assert!(restore_bytes("中文\u{05D0}", false, false, true).is_err());
        // 替换字符与私有区字符同样拒绝保存，绝不写回未定义字节。
        assert!(restore_bytes("中文\u{FFFD}", false, false, true).is_err());
        assert!(restore_bytes("中文\u{E5E5}", false, false, true).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn gbk_rejects_isolated_lead_and_bad_trail_bytes() {
        // 孤立首字节：后面没有尾字节。
        assert!(gbk_bytes_valid(&[0xD6]).is_err(), "孤立首字节必须拒绝");
        assert!(decode_text(&[0xD6], ENCODING_GBK).is_err());
        assert!(gbk_bytes_valid(&[0xD6, 0xD0, 0xCE]).is_err());
        assert!(decode_text(&[0xD6, 0xD0, 0xCE], ENCODING_GBK).is_err());
        // 非法尾字节：0x7F 与 0xFF 都不是合法尾字节。
        assert!(gbk_bytes_valid(&[0xD6, 0x7F]).is_err());
        assert!(gbk_bytes_valid(&[0xD6, 0xFF]).is_err());
        assert!(decode_text(&[0xD6, 0x7F], ENCODING_GBK).is_err());
        assert!(decode_text(&[0xD6, 0xFF], ENCODING_GBK).is_err());
        // 0x80 既不是 ASCII 也不是首字节。
        assert!(gbk_bytes_valid(&[0x80]).is_err());
        assert!(decode_text(&[0x80], ENCODING_GBK).is_err());
        // 合法序列不受影响，混在文本中间也照样逐字节往返。
        assert!(gbk_bytes_valid(b"abc\r\n").is_ok());
        assert!(gbk_bytes_valid(&[0xD6, 0xD0, 0xCE, 0xC4]).is_ok());
        let decoded = decode_text(b"a\xD6\xD0\xCE\xC4b", ENCODING_GBK).unwrap();
        assert!(decoded.read_only.is_none(), "合法 GBK 仍可保存");
        assert_eq!(
            restore_bytes(&decoded.text, decoded.bom, decoded.crlf, decoded.gbk).unwrap(),
            b"a\xD6\xD0\xCE\xC4b".to_vec()
        );
    }

    #[cfg(windows)]
    #[test]
    fn gbk_mode_keeps_utf8_bom_files_as_utf8_and_read_only() {
        let bytes = "\u{feff}中文".as_bytes();
        let decoded = decode_text(bytes, ENCODING_GBK).unwrap();
        assert_eq!(decoded.text, "中文");
        assert!(decoded.bom, "BOM 必须保留，写回仍是 UTF-8");
        assert!(!decoded.gbk, "带 BOM 的文件按 UTF-8 写回");
        assert!(decoded.read_only.is_some(), "编码与设置不一致时只读");
    }

    #[test]
    fn left_button_state_uses_the_high_bit_only() {
        assert!(key_state_is_down(i16::MIN), "0x8000 表示当前按下");
        assert!(key_state_is_down(-1));
        // 低 15 位只表示「自上次查询后按过」，不能当作当前按下。
        assert!(!key_state_is_down(0));
        assert!(!key_state_is_down(1));
        assert!(!key_state_is_down(i16::MAX));
    }

    #[test]
    fn release_is_sticky_so_pressing_again_cancels_the_old_drag() {
        // 准备期间一直按住：没有松手。
        assert!(!observe_release(false, true));
        // 松手那一帧起永久置位，之后的重新按下都不再清零。
        assert!(observe_release(false, false));
        assert!(observe_release(true, true));
        assert!(observe_release(observe_release(false, false), true));
        // 一旦置位，闸门一律取消，即使此刻左键是按下状态。
        assert!(drag_gate(false, true, true).is_err());
        assert!(drag_gate(false, false, true).is_ok());
        assert!(drag_gate(false, false, false).is_err());
        // 模态/其它操作占用界面时即使按着也取消。
        assert!(drag_gate(true, false, true).is_err());
    }

    #[test]
    fn busy_result_waits_instead_of_being_cancelled() {
        // 工作线程先写结果槽、后发 Done：busy 期间绝不能处理，否则会被误取消。
        assert!(!drag_ready_to_take(true));
        assert!(drag_ready_to_take(false));
    }

    #[test]
    fn new_press_while_a_result_is_pending_voids_the_old_snapshot() {
        // 准备中或槽里已有结果都算「尚未完成」：新按下只能忽略并作废旧快照。
        assert!(drag_pending(true, false));
        assert!(drag_pending(false, true));
        assert!(drag_pending(true, true));
        assert!(!drag_pending(false, false));
    }

    #[test]
    fn clipboard_roots_stay_inside_current_layer_and_deduplicate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a").join("b")).unwrap();
        std::fs::write(dir.path().join("a").join("b").join("c.txt"), b"c").unwrap();
        std::fs::write(dir.path().join("a").join("d.txt"), b"d").unwrap();

        let files = [entry("a/b/c.txt", false, 1), entry("a/d.txt", false, 1)];
        let roots = layer_roots(dir.path(), "a", &files, &[0, 1, 0]).unwrap();
        assert_eq!(
            roots,
            vec![
                dir.path().join("a").join("b"),
                dir.path().join("a").join("d.txt")
            ]
        );

        let outside = [entry("x/y.txt", false, 1)];
        assert!(layer_roots(dir.path(), "a", &outside, &[0]).is_err());
        assert!(layer_roots(dir.path(), "", &outside, &[0]).is_err());
    }
}
