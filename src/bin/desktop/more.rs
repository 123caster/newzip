//! 「更多」功能：本地设置、系统集成确认、剪贴板文件复制与内置文本编辑。
//!
//! 本模块只依赖入口模块提供的 [`App`]、[`Msg`] 与
//! [`integration`](super::integration)。所有会修改系统或压缩包的动作都先由
//! 用户明确确认；剪贴板文件先解压到隔离的临时目录，剪贴板里只放该目录下
//! `current_dir` 的直系文件/文件夹，绝不暴露临时目录之外的路径。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, RichText};
use newzip::Entry;

use super::{App, Msg, integration};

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
const SEVENZ_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const RAR4_SIGNATURE: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
const RAR5_SIGNATURE: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];

#[derive(Default)]
pub(super) struct More {
    /// 需要系统级操作时显示一次模态确认。
    pending: Option<Pending>,
    /// 内置文本编辑器；只有用户点击保存才写回压缩包。
    editor: Option<Editor>,
    /// 当前剪贴板文件所在的隔离临时目录，保留到下一次成功复制或 App 退出。
    clipboard_tmp: Option<tempfile::TempDir>,
    /// 后台复制完成后把 TempDir 交回 UI 线程；避免给外部 `Msg` 增加变体。
    tmp_slot: Arc<Mutex<Option<tempfile::TempDir>>>,
    /// 已经发送给视口的置顶状态，避免每帧重复发送。
    applied_topmost: Option<bool>,
    /// 省空间解压向导与后台任务；打开或运行期间同样阻止其它操作。
    pub(super) space: super::space::Space,
}

impl More {
    pub(super) fn active(&self) -> bool {
        self.pending.is_some() || self.editor.is_some() || self.space.active()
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
    error: Option<String>,
}

struct Decoded {
    text: String,
    bom: bool,
    crlf: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PrefsPatch {
    toolbar: Option<u8>,
    status: Option<bool>,
    topmost: Option<bool>,
}

impl App {
    /// 每帧调用：先接收后台复制完成的临时目录，再绘制自己的模态框。
    pub(super) fn more_ui(&mut self, ctx: &eframe::egui::Context) {
        poll_clipboard(self);

        // 设置恢复或菜单切换后，把持久化的置顶状态真正应用到窗口。
        if self.more.applied_topmost != Some(self.prefs.topmost) {
            let level = if self.prefs.topmost {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            self.more.applied_topmost = Some(self.prefs.topmost);
        }

        // 读取一次以明确 TempDir 的生命周期：它必须活到下一次成功复制或退出。
        let _keepalive = self.more.clipboard_tmp.as_ref();

        if self.more.pending.is_some() {
            show_pending(self, ctx);
        } else if self.more.editor.is_some() {
            show_editor(self, ctx);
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
        if let Some(toolbar) = patch.toolbar {
            self.prefs.toolbar = toolbar;
        }
        if let Some(status) = patch.status {
            self.prefs.status = status;
        }
        if let Some(topmost) = patch.topmost {
            self.prefs.topmost = topmost;
        }
    }

    /// 原子写入三个字段。失败时保留旧文件，不向界面或日志泄露路径。
    pub(super) fn save_prefs(&self) {
        let Some(path) = settings_path() else {
            return;
        };
        let body = settings_body(self.prefs.toolbar, self.prefs.status, self.prefs.topmost);
        let _ = write_atomic(path.as_path(), body.as_str());
    }

    /// 菜单与工具栏动作入口；调用方已经检查过 `blocked()`。
    pub(super) fn more_action(&mut self, ctx: &eframe::egui::Context, action: &str) {
        if self.blocked() {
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
            _ => fail(self, format!("未知操作：{action}")),
        }
        ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------
// 设置
// ---------------------------------------------------------------------------

fn settings_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    if base.as_os_str().is_empty() {
        return None;
    }
    Some(PathBuf::from(base).join("NewZip").join(SETTINGS_FILE))
}

fn settings_body(toolbar: u8, status: bool, topmost: bool) -> String {
    let toolbar = toolbar.min(2);
    format!("toolbar={toolbar}\nstatus={status}\ntopmost={topmost}\n")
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
        match key {
            "toolbar" => {
                if let Ok(toolbar) = value.parse::<u8>()
                    && toolbar <= 2
                {
                    patch.toolbar = Some(toolbar);
                }
            }
            "status" => {
                if let Some(status) = parse_bool(value) {
                    patch.status = Some(status);
                }
            }
            "topmost" => {
                if let Some(topmost) = parse_bool(value) {
                    patch.topmost = Some(topmost);
                }
            }
            // 旧版本或手工写入的密码、最近记录、代码页等一律忽略，绝不回写。
            _ => {}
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

fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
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

    let temp = match tempfile::Builder::new().prefix("newzip-clip-").tempdir() {
        Ok(temp) => temp,
        Err(error) => {
            fail(app, format!("无法创建隔离临时目录：{error}"));
            return;
        }
    };
    let dest = temp.path().join("payload");
    let files = app.files.clone();
    let current = app.browser.current_dir();
    let slot = Arc::clone(&app.more.tmp_slot);

    app.spawn(ctx, "正在准备剪贴板文件", move || {
        newzip::extract_selected(&archive, &files, &indices, &dest, None)
            .map_err(|error| format!("复制准备失败：{error}"))?;
        let roots = layer_roots(&dest, &current, &files, &indices)?;
        if roots.is_empty() {
            return Err("所选条目没有可复制的文件或文件夹".to_owned());
        }
        let count = roots.len();
        integration::set_clipboard_files(&roots)?;

        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = guard.replace(temp);
        drop(guard);
        drop(previous);

        Ok(Msg::Done(format!(
            "已复制 {count} 项到剪贴板；请在本程序关闭前粘贴，剪贴板为明文，其他程序可读取。"
        )))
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
        Ok(true) => {
            fail(app, "压缩包包含加密条目，已拒绝文本编辑");
            return;
        }
        Ok(false) => {}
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
    let decoded = match decode_text(&bytes) {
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
    app.more.editor = Some(Editor {
        index,
        name,
        original: decoded.text.clone(),
        text: decoded.text,
        bom: decoded.bom,
        crlf: decoded.crlf,
        error: None,
    });
    note(app, "已打开文本编辑器；保存前不会修改压缩包");
    ctx.request_repaint();
}

fn show_editor(app: &mut App, ctx: &egui::Context) {
    let Some(mut editor) = app.more.editor.take() else {
        return;
    };
    let mut save = false;
    let mut cancel = false;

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
        ui.label(RichText::new(editor.name.as_str()).size(12.5).color(MUTED));
        ui.add_space(6.0);

        let bom = if editor.bom {
            "有（保存时保留）"
        } else {
            "无"
        };
        let ending = if editor.crlf { "CRLF" } else { "LF" };
        ui.label(
            RichText::new(format!("UTF-8 · BOM：{bom} · 行尾：{ending}"))
                .size(12.0)
                .color(MUTED),
        );
        ui.add_space(4.0);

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

        if let Some(error) = &editor.error {
            ui.add_space(4.0);
            ui.label(RichText::new(error.as_str()).size(12.0).color(ERROR));
        }

        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "保存会修改压缩包：NewZip 会先备份原包，再原子替换。BOM 与原始行尾保持不变；\
                 请勿在其它程序中同时修改此压缩包。",
            )
            .size(12.0)
            .color(MUTED),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add(primary_button("保存并替换")).clicked() {
                save = true;
            }
            if ui.add(secondary_button("取消")).clicked() {
                cancel = true;
            }
        });
    });

    if save {
        let restored = restore_text(&editor.text, editor.bom, editor.crlf);
        if let Err(message) = validate_text(&restored) {
            editor.error = Some(message);
            app.more.editor = Some(editor);
            ctx.request_repaint();
            return;
        }
        let size = restored.len();
        if u64::try_from(size).unwrap_or(u64::MAX) > MAX_EDIT_BYTES {
            editor.error = Some(format!("编辑后大小 {size} 字节，超过 2 MiB 上限"));
            app.more.editor = Some(editor);
            ctx.request_repaint();
            return;
        }
        if editor.text == editor.original {
            note(app, "文本未修改，未写入压缩包");
            ctx.request_repaint();
            return;
        }
        // 由 actions 统一完成原包备份、原子替换与列表刷新。
        super::actions::replace_text(app, ctx, editor.index, restored);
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

fn decode_text(bytes: &[u8]) -> Result<Decoded, String> {
    let (bom, body) = match bytes.strip_prefix(UTF8_BOM) {
        Some(body) => (true, body),
        None => (false, bytes),
    };
    let raw = std::str::from_utf8(body).map_err(|_| "不是有效的 UTF-8 文本".to_owned())?;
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
    Ok(Decoded {
        text,
        bom,
        crlf: crlf > 0,
    })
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
    fn settings_parse_and_body_only_cover_three_fields() {
        let body = settings_body(9, true, false);
        assert_eq!(body, "toolbar=2\nstatus=true\ntopmost=false\n");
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
                toolbar: Some(1),
                status: Some(false),
                topmost: Some(true),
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
                toolbar: None,
                status: Some(false),
                topmost: Some(false),
            }
        );
        assert_eq!(parse_bool("YES"), Some(true));
        assert_eq!(parse_bool("nonsense"), None);
    }

    #[test]
    fn settings_write_replaces_atomically_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("NewZip").join(SETTINGS_FILE);
        let first = settings_body(0, false, true);
        write_atomic(path.as_path(), first.as_str()).unwrap();
        assert_eq!(std::fs::read_to_string(path.as_path()).unwrap(), first);

        let second = settings_body(2, true, false);
        write_atomic(path.as_path(), second.as_str()).unwrap();
        assert_eq!(std::fs::read_to_string(path.as_path()).unwrap(), second);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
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
        let decoded = decode_text(b"\xEF\xBB\xBFa\r\nb").unwrap();
        assert_eq!(decoded.text, "a\nb");
        assert!(decoded.bom);
        assert!(decoded.crlf);
        assert_eq!(restore_text(&decoded.text, true, true), "\u{feff}a\r\nb");
        assert_eq!(restore_text("a\nb", false, false), "a\nb");

        assert!(decode_text(b"a\r\nb\nc").is_err(), "混用行尾必须拒绝");
        assert!(decode_text(b"a\rb").is_err(), "孤立 CR 必须拒绝");
        assert!(decode_text(b"a\0b").is_err(), "NUL 必须拒绝");
        assert!(decode_text(b"a\x01b").is_err(), "控制字符必须拒绝");
        assert!(decode_text(&[0xFF, 0xFE]).is_err(), "非 UTF-8 必须拒绝");
        assert!(validate_text("\u{feff}a\r\nb").is_ok());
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
