//! 桌面外壳的字符串动作路由与模态对话框。
//!
//! 入口模块把工具栏、列表和快捷键产生的动作统一交给 [`App::dispatch`]，
//! 由本模块完成文件对话框、确认、密码输入和后台任务编排。所有修改压缩包的
//! 动作都要求普通 `.zip`（UTF-8 浏览，`prefs.codepage == 0`），并在执行前
//! 自动把原包复制成同目录下唯一的 `.bak` 备份。
//!
//! egui 不能同步等待用户输入，因此对话框状态保存在
//! `self.extra.prompt`（类型即本模块的 [`Prompt`]）中。外层每帧调用
//! [`App::prompt_ui`] 绘制模态框；确认后由本模块继续启动后台任务。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use eframe::egui::{self, Align, Color32, Layout, RichText, Vec2};
use newzip::Entry;
use zeroize::{Zeroize, Zeroizing};

use super::{App, Footprint, Msg};

const WHITE: Color32 = Color32::WHITE;
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);

/// 自动避让重名时最多尝试的序号。
const MAX_NAME_ATTEMPTS: usize = 10_000;
const SEVENZ_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const RAR4_SIGNATURE: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
const RAR5_SIGNATURE: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];

const HELP: &str = "\
NewZip 使用帮助

• 打开：Ctrl+O，或把 ZIP / 7Z / RAR / TAR / GZ / BZ2 / XZ 等压缩包拖入窗口
• RAR：单卷 .rar 与旧式 .rar + .r00/.r01… 分卷都可整组只读浏览与解压；RAR 不支持编辑
• 浏览：点击表头排序，使用搜索框筛选文件名
• 解压：可只解压所选条目，也可解压全部到同级或桌面新文件夹
• 加密包：ZIP / 7Z / RAR 等所有已支持的加密压缩包都可在解压确认框中输入密码；密码不显示，也不会写入磁盘或日志
• 编辑：添加、删除、重命名、新建文件夹、修改注释、粘贴文件与编辑文本只支持普通 ZIP
• 剪贴板：编辑菜单可复制所选文件或粘贴文件；Ctrl+C 始终复制所选条目的包内路径
• 修改前会自动把原压缩包备份为同目录下唯一的 .bak 文件
• 自解压包：文件菜单可用「生成自解压包…」把未加密的普通 ZIP 生成为 .exe；生成过程不会运行该文件
• 打开对话框可只读浏览 ZIP 型自解压包（.exe），但本程序从不执行任何 EXE
• 选项菜单可打开「资源管理器与默认应用」；文件菜单可用管理员身份打开新窗口
• 文件菜单的「省空间解压 ZIP…」是实验性操作：边解压边逐项永久释放原包数据，完成后自动永久删除所有已确认的原卷，不可撤销，不经过回收站；仅限本机 NTFS 磁盘上的未加密 ZIP（存储/Deflate），支持单个 .zip、传统分卷（.zip + .z01/.z02…，支持常见 ZIP64 与校验通过的数据描述符，普通与 ZIP64 描述符均可）与按字节切分的 .zip.001/.002…（.7z.001 等其它格式的分卷不接管）
• 省空间解压选源后只枚举一次分卷并缓存，界面逐条列出会被永久更改的绝对路径与总卷数；单卷须输入「释放原包」，多卷必须重新输入「释放全部分卷」，源、卷清单、目标或方式一变就会清空已输入的确认词
• 省空间解压一旦中断，整组分卷往往都无法正常使用；必须完整备份，并保留全部原卷、输出目录与 .newzip-recovery，重新选择「继续」才能恢复

设置中的状态栏、窗口置顶与工具栏大小会保存到本地，下次启动继续生效；密码不会保存。";

#[derive(Default)]
pub(super) struct Prompt {
    dialog: Option<Dialog>,
}

impl Prompt {
    pub(super) fn active(&self) -> bool {
        self.dialog.is_some()
    }

    fn open(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
    }
}

/// 一个待确认的模态对话框。密码字段在丢弃时自动清零。
struct Dialog {
    title: String,
    message: String,
    value: String,
    field: Option<String>,
    secret: bool,
    confirm_label: String,
    kind: Kind,
    focused: bool,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if self.secret {
            self.value.zeroize();
        }
    }
}

impl Dialog {
    fn plain(title: &str, message: String, kind: Kind, confirm: &str) -> Self {
        Self {
            title: title.to_owned(),
            message,
            value: String::new(),
            field: None,
            secret: false,
            confirm_label: confirm.to_owned(),
            kind,
            focused: false,
        }
    }

    fn input(
        title: &str,
        message: String,
        kind: Kind,
        field: &str,
        initial: String,
        secret: bool,
        confirm: &str,
    ) -> Self {
        Self {
            title: title.to_owned(),
            message,
            value: initial,
            field: Some(field.to_owned()),
            secret,
            confirm_label: confirm.to_owned(),
            kind,
            focused: false,
        }
    }
}

struct SettingsDraft {
    status: bool,
    topmost: bool,
    toolbar: u8,
}

enum Kind {
    Add {
        dir: String,
        paths: Vec<PathBuf>,
    },
    AddDir {
        dir: String,
        paths: Vec<PathBuf>,
    },
    Delete {
        indices: Vec<usize>,
    },
    Rename {
        from: String,
    },
    Mkdir {
        dir: String,
    },
    Comment,
    Extract {
        archive: PathBuf,
        indices: Vec<usize>,
        dest: PathBuf,
    },
    /// 生成自解压包：`dest` 是用户在确认前选定的新文件，绝不复用原压缩包路径。
    Sfx {
        archive: PathBuf,
        dest: PathBuf,
    },
    Info,
    Help,
    About,
    Settings(SettingsDraft),
}

impl App {
    /// 统一动作入口。模态期间（`blocked`）直接忽略，避免误操作。
    pub(super) fn dispatch(&mut self, ctx: &eframe::egui::Context, action: &str) {
        if self.blocked() {
            return;
        }

        match action {
            "open" => self.pick_open(ctx),
            "clear_recent" => {
                self.prefs.recent.clear();
                note(self, "已清空最近打开记录");
            }
            "close" => {
                self.archive = None;
                self.files.clear();
                self.footprint = None;
                self.browser = Default::default();
                note(self, "就绪");
                ctx.send_viewport_cmd(egui::ViewportCommand::Title("NewZip".to_owned()));
            }
            "pack" => self.pick_compress(ctx, false),
            "pack_dir" => self.pick_compress(ctx, true),
            "advanced" => self.extra.advanced(),
            "new_window" => launch_new_window(self),
            "save_as" => save_archive_as(self, ctx),
            "sfx" => generate_sfx(self),
            // 实验性省空间解压：与是否已打开压缩包无关，由 space 模块自行校验路径。
            "space" => super::space::open(self, ctx),
            "location" => reveal_location(self),
            "verify" => self.pick_verify(ctx),
            "extract_all" => self.pick_extract(ctx),
            "extract" => extract_selected(self),
            "extract_here" => extract_all_to(self, false),
            "desktop" => extract_all_to(self, true),
            "quit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            "add" => add_entries(self, false),
            "add_dir" => add_entries(self, true),
            "delete" => delete_entries(self),
            "rename" => rename_entry(self),
            "mkdir" => make_directory(self),
            "comment" => edit_comment(self),
            "select_all" => self.browser.select_all(),
            "invert" => self.browser.invert_selection(),
            "copy" => copy_selected(self, ctx),
            "up" => self.browser.up(),
            "info" => show_properties(self),
            "search" => self.browser.focus_search(),
            "global" => {
                self.browser.toggle_global_search();
                self.browser.focus_search();
            }
            "settings" => show_settings(self),
            "system" | "admin" | "copy_files" | "paste_files" | "edit_text" => {
                self.more_action(ctx, action);
            }
            "tree" => self.browser.toggle_tree(),
            "details" => self.browser.toggle_details(),
            "sizes" => self.browser.toggle_sizes(),
            "status" => {
                self.prefs.status = !self.prefs.status;
                let state = if self.prefs.status {
                    "显示"
                } else {
                    "隐藏"
                };
                note(self, format!("状态栏已{state}"));
            }
            "topmost" => {
                self.prefs.topmost = !self.prefs.topmost;
                set_window_topmost(self, ctx);
                let state = if self.prefs.topmost {
                    "开启"
                } else {
                    "关闭"
                };
                note(self, format!("窗口置顶已{state}"));
            }
            "refresh" => refresh_archive(self, ctx),
            "help" => show_help(self),
            "about" => show_about(self),
            _ if action.starts_with("recent:") => load_recent(self, ctx, action),
            _ if action.starts_with("codepage:") => {
                let spec = action.strip_prefix("codepage:").unwrap_or_default();
                switch_codepage(self, ctx, spec);
            }
            _ if action.starts_with("toolbar:") => {
                let spec = action.strip_prefix("toolbar:").unwrap_or_default();
                set_toolbar(self, spec);
            }
            _ => complain(self, format!("未知操作：{action}")),
        }
    }

    /// 每帧绘制当前对话框；确认后继续对应的后台任务。
    pub(super) fn prompt_ui(&mut self, ctx: &eframe::egui::Context) {
        if !self.extra.prompt.active() {
            return;
        }
        let Some(mut dialog) = self.extra.prompt.dialog.take() else {
            return;
        };

        let mut confirm = false;
        let mut cancel = false;
        let informational = matches!(&dialog.kind, Kind::Info | Kind::Help | Kind::About);

        egui::Modal::new(egui::Id::new("newzip_action_dialog")).show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.set_max_width(560.0);
            ui.label(RichText::new(&dialog.title).size(17.0).strong().color(NAVY));
            ui.add_space(6.0);

            if !dialog.message.is_empty() {
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(&dialog.message).size(13.0).color(MUTED));
                    });
            }

            if let Some(field) = &dialog.field {
                ui.add_space(6.0);
                ui.label(RichText::new(field).size(13.0).color(NAVY));
                let width = ui.available_width();
                let response = ui.add(
                    egui::TextEdit::singleline(&mut dialog.value)
                        .password(dialog.secret)
                        .desired_width(width)
                        .hint_text("请输入"),
                );
                if !dialog.focused {
                    response.request_focus();
                    dialog.focused = true;
                }
            }

            if let Kind::Settings(draft) = &mut dialog.kind {
                ui.add_space(6.0);
                ui.checkbox(&mut draft.status, "显示状态栏");
                ui.checkbox(&mut draft.topmost, "窗口置顶");
                ui.horizontal(|ui| {
                    ui.label("工具栏大小：");
                    ui.radio_value(&mut draft.toolbar, 0, "小");
                    ui.radio_value(&mut draft.toolbar, 1, "中");
                    ui.radio_value(&mut draft.toolbar, 2, "大");
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new("点击「应用」后立即生效；状态栏、置顶和工具栏大小会保存到本地。")
                        .size(12.0)
                        .color(MUTED),
                );
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if !informational && ui.button("取消").clicked() {
                    cancel = true;
                }
                let confirm_button =
                    egui::Button::new(RichText::new(&dialog.confirm_label).color(WHITE))
                        .fill(BLUE)
                        .corner_radius(egui::CornerRadius::same(6))
                        .min_size(Vec2::new(84.0, 30.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(confirm_button).clicked() {
                        confirm = true;
                    }
                });
            });
        });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            confirm = true;
        }

        if cancel {
            return;
        }
        if confirm {
            if let Some(keep) = self.commit_dialog(ctx, dialog) {
                self.extra.prompt.dialog = Some(keep);
            }
        } else {
            self.extra.prompt.dialog = Some(dialog);
        }
    }

    fn commit_dialog(&mut self, ctx: &egui::Context, mut dialog: Dialog) -> Option<Dialog> {
        let extract = match &dialog.kind {
            Kind::Extract {
                archive,
                indices,
                dest,
            } => Some((archive.clone(), indices.clone(), dest.clone())),
            _ => None,
        };
        if let Some((archive, indices, dest)) = extract {
            let mut raw = std::mem::take(&mut dialog.value);
            let password = if raw.is_empty() {
                raw.zeroize();
                None
            } else {
                Some(Zeroizing::new(raw))
            };
            let files = self.files.clone();
            let count = indices.len();
            let task = format!("正在解压 {count} 个条目");
            self.spawn(ctx, &task, move || {
                newzip::extract_selected(
                    &archive,
                    &files,
                    &indices,
                    &dest,
                    password.as_ref().map(|value| value.as_str()),
                )
                .map_err(|error| error.to_string())?;
                Ok(Msg::Done(format!(
                    "已解压 {count} 个条目到 {}",
                    dest.display()
                )))
            });
            return None;
        }

        // 自解压包只写出用户确认过的新文件：不改原包、不开进程、不打开生成物。
        let sfx = match &dialog.kind {
            Kind::Sfx { archive, dest } => Some((archive.clone(), dest.clone())),
            _ => None,
        };
        if let Some((archive, dest)) = sfx {
            let output = dest.display().to_string();
            self.spawn(ctx, "正在生成自解压包", move || {
                if let Err(error) = newzip::create_sfx(&archive, &dest) {
                    let cleaned = std::fs::remove_file(&dest).is_ok();
                    let hint = if cleaned {
                        "（已删除未完成的输出文件）"
                    } else {
                        ""
                    };
                    return Err(format!("生成自解压包失败：{error:#}{hint}"));
                }
                Ok(Msg::Done(format!(
                    "已生成自解压包 {output}；NewZip 未运行它，请在分发前自行确认内容"
                )))
            });
            return None;
        }

        if let Kind::Settings(draft) = &dialog.kind {
            self.prefs.status = draft.status;
            self.prefs.toolbar = draft.toolbar.min(2);
            let topmost_changed = self.prefs.topmost != draft.topmost;
            self.prefs.topmost = draft.topmost;
            if topmost_changed {
                set_window_topmost(self, ctx);
            }
            note(self, "设置已应用");
            return None;
        }

        if matches!(&dialog.kind, Kind::Info | Kind::Help | Kind::About) {
            return None;
        }

        if matches!(
            &dialog.kind,
            Kind::Add { .. }
                | Kind::AddDir { .. }
                | Kind::Delete { .. }
                | Kind::Rename { .. }
                | Kind::Mkdir { .. }
                | Kind::Comment
        ) {
            let change = match build_change(&self.files, &dialog) {
                Ok(change) => change,
                Err(message) => {
                    complain(self, message);
                    return Some(dialog);
                }
            };
            let label = change_label(&dialog.kind);
            let archive = edit_archive(self)?;
            start_change(self, ctx, archive, change, label);
            return None;
        }

        None
    }
}

fn note(app: &mut App, message: impl Into<String>) {
    app.status = message.into();
    app.error = false;
}

fn complain(app: &mut App, message: impl Into<String>) {
    let message = message.into();
    app.status = format!("错误：{message}");
    app.error = true;
}

fn load_recent(app: &mut App, ctx: &egui::Context, action: &str) {
    let Some(index) = action
        .strip_prefix("recent:")
        .and_then(|value| value.parse::<usize>().ok())
    else {
        complain(app, "无效的最近打开记录");
        return;
    };
    let Some(path) = app.prefs.recent.get(index).cloned() else {
        complain(app, "最近打开记录不存在");
        return;
    };
    if !path.is_file() {
        app.prefs.recent.retain(|item| item != &path);
        complain(app, format!("文件已不存在：{}", path.display()));
        return;
    }
    app.load(path, ctx);
}

fn set_toolbar(app: &mut App, spec: &str) {
    match spec.parse::<u8>() {
        Ok(value) if value <= 2 => {
            app.prefs.toolbar = value;
            note(app, format!("工具栏大小已设为 {value}"));
        }
        _ => complain(app, "工具栏参数应为 0、1 或 2"),
    }
}

fn switch_codepage(app: &mut App, ctx: &egui::Context, spec: &str) {
    let Ok(codepage) = spec.parse::<u32>() else {
        complain(app, "无效的代码页");
        return;
    };
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开压缩包");
        return;
    };
    if !has_zip_ext(&archive) {
        complain(app, "代码页仅适用于 ZIP 压缩包，且只影响浏览显示");
        return;
    }
    let task = format!("正在按代码页 {codepage} 重新读取（仅影响浏览）");
    app.spawn(ctx, &task, move || {
        let list =
            newzip::list_codepage(&archive, codepage).map_err(|error| format!("{error:#}"))?;
        Ok(Msg::Recoded(archive, list, codepage))
    });
}

fn refresh_archive(app: &mut App, ctx: &egui::Context) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "尚未打开压缩包");
        return;
    };
    app.load(archive, ctx);
}

fn save_archive_as(app: &mut App, ctx: &egui::Context) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "尚未打开压缩包");
        return;
    };
    let file_name = archive.file_name().map_or_else(
        || "压缩包.zip".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let Some(dest) = rfd::FileDialog::new()
        .set_title("另存压缩包")
        .set_file_name(file_name.as_str())
        .save_file()
    else {
        return;
    };
    if dest.exists() {
        complain(app, format!("{} 已存在，未覆盖", dest.display()));
        return;
    }
    app.spawn(ctx, "正在另存压缩包", move || {
        copy_new(&archive, &dest)
            .map_err(|error| format!("无法另存到 {}：{error}", dest.display()))?;
        Ok(Msg::Done(format!("已另存到 {}", dest.display())))
    });
}

/// 「生成自解压包…」入口：先选输出路径，再由用户明确确认。
///
/// 只接受未加密的普通 ZIP；后续生成在后台线程调用库的 `create_sfx` 完成。
/// 本函数与后台任务都不会执行、打开或关联生成的 EXE。
fn generate_sfx(app: &mut App) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开压缩包");
        return;
    };
    if !is_plain_zip(&archive) {
        complain(
            app,
            "自解压包只能由普通 .zip 生成（7Z/RAR、改名容器以及已解压出的自解压包均不支持）",
        );
        return;
    }
    match super::more::archive_has_encrypted_entry(&archive) {
        Ok(true) => {
            complain(
                app,
                "压缩包包含加密条目，无法生成自解压包；请先创建未加密的普通 ZIP",
            );
            return;
        }
        Ok(false) => {}
        Err(error) => {
            complain(app, format!("无法检查压缩包加密状态：{error}"));
            return;
        }
    }

    let default_name = sfx_name(&archive);
    let mut picker = rfd::FileDialog::new()
        .set_title("生成自解压包")
        .add_filter("ZIP 自解压包", &["exe"])
        .set_file_name(default_name.as_str());
    if let Some(parent) = archive.parent() {
        picker = picker.set_directory(parent);
    }
    let Some(dest) = picker.save_file() else {
        return;
    };
    let dest = with_exe_ext(dest);
    if dest.exists() {
        complain(app, format!("{} 已存在，未覆盖", dest.display()));
        return;
    }

    let message = format!(
        "将用下面的压缩包生成自解压包（.exe）：\n{}\n\n输出到：\n{}\n\n\
         • 仅适用于未加密的普通 ZIP；加密压缩包会被拒绝。\n\
         • 生成的 EXE 双击即可自行解压，因此请只对可信来源的内容生成，并在分发前确认内容安全。\n\
         • 生成在后台进行；NewZip 不会自动打开或运行生成的 EXE。",
        archive.display(),
        dest.display()
    );
    app.extra.prompt.open(Dialog::plain(
        "生成自解压包",
        message,
        Kind::Sfx { archive, dest },
        "生成",
    ));
}

/// 默认输出名：取原包主名并换成 `.exe`（`示例.zip` → `示例.exe`）。
fn sfx_name(archive: &Path) -> String {
    let stem = archive
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem.trim();
    if stem.is_empty() {
        "自解压包.exe".to_owned()
    } else {
        format!("{stem}.exe")
    }
}

/// 用户没写扩展名时补上 `.exe`；确认框里显示的始终是最终路径。
fn with_exe_ext(path: PathBuf) -> PathBuf {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return path;
    }
    let mut name = path.file_name().map_or_else(
        || "自解压包".to_owned(),
        |value| value.to_string_lossy().into_owned(),
    );
    name.push_str(".exe");
    path.with_file_name(name)
}

fn reveal_location(app: &mut App) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "尚未打开压缩包");
        return;
    };
    let mut command = Command::new("explorer.exe");
    command.arg(format!("/select,{}", archive.display()));
    configure_detached(&mut command);
    match command.spawn() {
        Ok(_) => note(app, "已在资源管理器中定位压缩包"),
        Err(error) => complain(app, format!("无法打开所在目录：{error}")),
    }
}

fn launch_new_window(app: &mut App) {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            complain(app, format!("无法确定程序位置：{error}"));
            return;
        }
    };
    let mut command = Command::new(executable);
    configure_detached(&mut command);
    match command.spawn() {
        Ok(_) => note(app, "已打开新窗口"),
        Err(error) => complain(app, format!("无法打开新窗口：{error}")),
    }
}

/// 非默认代码页下，列表是按该代码页重新解码出的快照；`extract_selected` 会按默认
/// 解码重新列出压缩包并逐项核对快照名称，两者必然不同，解压会直接失败。这里在动手
/// 之前就说明原因并要求先切回默认代码页，绝不用未核对的解码名称落盘。
fn require_default_codepage(app: &mut App) -> bool {
    if app.prefs.codepage == 0 {
        return true;
    }
    complain(
        app,
        "当前使用非默认代码页，解压需要按默认解码的条目名核对快照；请先在工具栏切回「默认」代码页，再重新选择解压。",
    );
    false
}

fn extract_selected(app: &mut App) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开压缩包");
        return;
    };
    if !require_default_codepage(app) {
        return;
    }
    let indices = app.browser.selection();
    if indices.is_empty() {
        complain(app, "请先选择要解压的条目");
        return;
    }

    let mut picker = rfd::FileDialog::new().set_title("选择解压到的文件夹");
    if let Some(parent) = archive.parent() {
        picker = picker.set_directory(parent);
    }
    let Some(parent) = picker.pick_folder() else {
        return;
    };
    let dest = unique_dir(&parent, &folder_name(&archive));
    open_extract_dialog(app, archive, indices, dest, "解压所选条目");
}

fn extract_all_to(app: &mut App, to_desktop: bool) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开压缩包");
        return;
    };
    if !require_default_codepage(app) {
        return;
    }
    if app.files.is_empty() {
        complain(app, "压缩包为空");
        return;
    }
    let parent = if to_desktop {
        match desktop_dir() {
            Some(path) => path,
            None => {
                complain(app, "找不到桌面目录");
                return;
            }
        }
    } else {
        archive
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let dest = unique_dir(&parent, &folder_name(&archive));
    let indices: Vec<usize> = (0..app.files.len()).collect();
    let title = if to_desktop {
        "解压到桌面"
    } else {
        "解压到同级文件夹"
    };
    open_extract_dialog(app, archive, indices, dest, title);
}

fn open_extract_dialog(
    app: &mut App,
    archive: PathBuf,
    indices: Vec<usize>,
    dest: PathBuf,
    title: &str,
) {
    let message = format!(
        "将解压 {} 个条目到：\n{}\n\n如压缩包已加密，请在下方输入密码；ZIP、7Z、RAR 等所有已支持的加密压缩包均可使用。密码不会显示，也不会写入磁盘或日志。",
        indices.len(),
        dest.display()
    );
    let dialog = Dialog::input(
        title,
        message,
        Kind::Extract {
            archive,
            indices,
            dest,
        },
        "密码（可留空，不显示、不记录）",
        String::new(),
        true,
        "解压",
    );
    app.extra.prompt.open(dialog);
}

fn add_entries(app: &mut App, folders: bool) {
    let Some(archive) = edit_archive(app) else {
        return;
    };
    let mut picker = rfd::FileDialog::new().set_title(if folders {
        "添加文件夹到压缩包"
    } else {
        "添加文件到压缩包"
    });
    if let Some(parent) = archive.parent() {
        picker = picker.set_directory(parent);
    }
    let picked = if folders {
        picker.pick_folders()
    } else {
        picker.pick_files()
    };
    let Some(paths) = picked.filter(|items| !items.is_empty()) else {
        return;
    };

    let dir = app.browser.current_dir();
    let noun = if folders { "文件夹" } else { "文件" };
    let count = paths.len();
    let message = format!(
        "将 {count} 个{noun}添加到「{}」。\n\n此操作会修改原压缩包，修改前会自动备份为同目录下的 .bak 文件。",
        display_dir(&dir)
    );
    let kind = if folders {
        Kind::AddDir { dir, paths }
    } else {
        Kind::Add { dir, paths }
    };
    let title = if folders {
        "添加文件夹"
    } else {
        "添加文件"
    };
    app.extra
        .prompt
        .open(Dialog::plain(title, message, kind, "添加"));
}

/// 粘贴本机文件或文件夹到当前包内目录。
///
/// 与 [`add_entries`] 使用同一套校验和确认流程：必须是普通 ZIP、默认 UTF-8
/// 代码页，并沿用现有 [`Kind::Add`] 对话框；确认后由 [`start_change`] 统一备份、
/// 写回与刷新。路径数量与原样路径都会显示在确认框中，避免误粘贴。
pub(super) fn paste(app: &mut App, _ctx: &egui::Context, paths: Vec<PathBuf>) {
    let Some(_archive) = edit_archive(app) else {
        return;
    };
    if paths.is_empty() {
        complain(app, "没有可粘贴的项目");
        return;
    }
    if let Some(missing) = paths.iter().find(|path| !path.exists()) {
        complain(app, format!("粘贴失败，路径不存在：{}", missing.display()));
        return;
    }

    let dir = app.browser.current_dir();
    let count = paths.len();
    let mut lines: Vec<String> = paths
        .iter()
        .take(20)
        .map(|path| path.display().to_string())
        .collect();
    if count > lines.len() {
        lines.push(format!("… 另有 {} 项", count - lines.len()));
    }
    let message = format!(
        "将 {count} 个项目粘贴到「{}」：\n\n{}\n\n此操作会修改原压缩包，修改前会自动备份为同目录下的 .bak 文件。",
        display_dir(&dir),
        lines.join("\n")
    );
    app.extra.prompt.open(Dialog::plain(
        "粘贴文件",
        message,
        Kind::Add { dir, paths },
        "粘贴",
    ));
}

/// 文本编辑器确认保存后调用：用新内容替换包内第 `index` 个条目。
///
/// 校验、`.bak` 备份、原子替换与列表刷新都复用 [`start_change`]，不另写一份写回逻辑。
pub(super) fn replace_text(app: &mut App, ctx: &egui::Context, index: usize, text: String) {
    let Some(archive) = edit_archive(app) else {
        return;
    };
    if index >= app.files.len() {
        complain(app, "要保存的条目已不存在，请刷新后重试");
        return;
    }
    if app.files[index].is_dir {
        complain(app, "文件夹不能作为文本编辑保存");
        return;
    }

    let change = newzip::edit::Change::Replace {
        index,
        bytes: text.into_bytes(),
    };
    start_change(app, ctx, archive, change, "编辑文本");
}

fn delete_entries(app: &mut App) {
    let Some(_archive) = edit_archive(app) else {
        return;
    };
    let mut indices = app.browser.selection();
    indices.retain(|index| *index < app.files.len());
    indices.sort_unstable();
    indices.dedup();
    if indices.is_empty() {
        complain(app, "请先选择要删除的条目");
        return;
    }

    let names: Vec<String> = indices
        .iter()
        .filter_map(|index| app.files.get(*index))
        .map(|entry| display_name(&entry.name))
        .filter(|name| !name.is_empty())
        .collect();
    let message = format!(
        "将从压缩包中删除 {} 个条目：\n\n{}\n\n此操作会修改原压缩包，修改前会自动备份为同目录下的 .bak 文件。",
        indices.len(),
        names.join("\n")
    );
    app.extra.prompt.open(Dialog::plain(
        "删除条目",
        message,
        Kind::Delete { indices },
        "删除",
    ));
}

fn rename_entry(app: &mut App) {
    let Some(_archive) = edit_archive(app) else {
        return;
    };
    let indices = app.browser.selection();
    if indices.is_empty() {
        complain(app, "请先选择要重命名的条目");
        return;
    }
    let names: Vec<String> = indices
        .iter()
        .filter_map(|index| app.files.get(*index))
        .map(|entry| normalize_path(&entry.name))
        .filter(|name| !name.is_empty())
        .collect();
    let current = app.browser.current_dir();
    let from = match rename_source(&current, &names) {
        Ok(from) => from,
        Err(message) => {
            complain(app, message);
            return;
        }
    };
    let initial = rename_leaf(&from).to_owned();
    let message = format!(
        "将重命名：\n{from}\n\n请输入新名称（仅名称，不包含路径）。\n\n此操作会修改原压缩包，修改前会自动备份为同目录下的 .bak 文件。"
    );
    app.extra.prompt.open(Dialog::input(
        "重命名",
        message,
        Kind::Rename { from },
        "新名称",
        initial,
        false,
        "重命名",
    ));
}

fn make_directory(app: &mut App) {
    let Some(_archive) = edit_archive(app) else {
        return;
    };
    let dir = app.browser.current_dir();
    let message = format!(
        "在「{}」中新建文件夹，请输入名称：\n\n此操作会修改原压缩包，修改前会自动备份为同目录下的 .bak 文件。",
        display_dir(&dir)
    );
    app.extra.prompt.open(Dialog::input(
        "新建文件夹",
        message,
        Kind::Mkdir { dir },
        "文件夹名称",
        "新建文件夹".to_owned(),
        false,
        "创建",
    ));
}

fn edit_comment(app: &mut App) {
    let Some(archive) = edit_archive(app) else {
        return;
    };
    let comment = match newzip::edit::comment(&archive) {
        Ok(comment) => comment,
        Err(error) => {
            complain(app, format!("读取注释失败：{error}"));
            return;
        }
    };
    let message = "修改 ZIP 注释（留空可清除）。\n\n此操作会修改原压缩包，修改前会自动备份为同目录下的 .bak 文件。";
    app.extra.prompt.open(Dialog::input(
        "压缩包注释",
        message.to_owned(),
        Kind::Comment,
        "注释",
        comment,
        false,
        "保存",
    ));
}

fn build_change(files: &[Entry], dialog: &Dialog) -> Result<newzip::edit::Change, String> {
    match &dialog.kind {
        Kind::Add { dir, paths } | Kind::AddDir { dir, paths } => {
            if paths.is_empty() {
                return Err("没有可添加的项目".to_owned());
            }
            Ok(newzip::edit::Change::Add {
                dir: dir.clone(),
                paths: paths.clone(),
            })
        }
        Kind::Delete { indices } => {
            if indices.is_empty() {
                return Err("没有可删除的条目".to_owned());
            }
            Ok(newzip::edit::Change::Delete(indices.clone()))
        }
        Kind::Rename { from } => {
            let name = dialog.value.trim();
            validate_name(name)?;
            let to = rename_target(from, name);
            if to == from.as_str() {
                return Err("新名称与原名称相同".to_owned());
            }
            if package_name_taken(files, &to, Some(from)) {
                return Err(format!("压缩包中已存在同名条目：{to}"));
            }
            Ok(newzip::edit::Change::Rename {
                from: from.clone(),
                to,
            })
        }
        Kind::Mkdir { dir } => {
            let name = dialog.value.trim();
            validate_name(name)?;
            let target = join_under(dir, name);
            if package_name_taken(files, &target, None) {
                return Err(format!("压缩包中已存在同名条目：{target}"));
            }
            Ok(newzip::edit::Change::Mkdir(target))
        }
        Kind::Comment => Ok(newzip::edit::Change::Comment(dialog.value.clone())),
        _ => Err("当前对话框不是编辑操作".to_owned()),
    }
}

fn change_label(kind: &Kind) -> &'static str {
    match kind {
        Kind::Add { .. } => "添加文件",
        Kind::AddDir { .. } => "添加文件夹",
        Kind::Delete { .. } => "删除条目",
        Kind::Rename { .. } => "重命名",
        Kind::Mkdir { .. } => "新建文件夹",
        Kind::Comment => "修改注释",
        _ => "修改压缩包",
    }
}

fn start_change(
    app: &mut App,
    ctx: &egui::Context,
    archive: PathBuf,
    change: newzip::edit::Change,
    label: &'static str,
) {
    let expected = app.files.clone();
    let task = format!("正在{label}");
    app.spawn(ctx, &task, move || {
        let backup = backup_archive(&archive)
            .map_err(|error| format!("备份原压缩包失败，已取消修改：{error}"))?;
        if let Err(error) = newzip::edit::apply(&archive, &expected, change) {
            return Err(format!(
                "{label}失败（原包已备份为 {}）：{error}",
                backup.display()
            ));
        }
        let list = newzip::list(&archive)
            .map_err(|error| format!("{label}完成，但刷新列表失败：{error}"))?;
        Ok(Msg::Listed(archive, list))
    });
}

fn edit_archive(app: &mut App) -> Option<PathBuf> {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开压缩包");
        return None;
    };
    if !is_plain_zip(&archive) {
        complain(
            app,
            "仅普通 .zip 压缩包支持修改（7Z/RAR 及改名容器不可编辑）",
        );
        return None;
    }
    if app.prefs.codepage != 0 {
        complain(
            app,
            "当前使用非 UTF-8 编码浏览，切回 UTF-8 后才能修改压缩包",
        );
        return None;
    }
    Some(archive)
}

fn copy_selected(app: &mut App, ctx: &egui::Context) {
    let indices = app.browser.selection();
    if indices.is_empty() {
        complain(app, "请先选择要复制的条目");
        return;
    }
    let names: Vec<String> = indices
        .iter()
        .filter_map(|index| app.files.get(*index))
        .map(|entry| display_name(&entry.name))
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        complain(app, "所选条目没有可复制的路径");
        return;
    }
    let count = names.len();
    ctx.copy_text(names.join("\r\n"));
    note(app, format!("已复制 {count} 个路径"));
}

fn show_properties(app: &mut App) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "尚未打开压缩包");
        return;
    };
    let total: u64 = app.files.iter().map(|entry| entry.size).sum();
    let compressed: u64 = app.files.iter().map(|entry| entry.compressed_size).sum();
    // 体积在打开成功时已缓存（多卷为各卷合计）；单卷沿用原样，失败显示未知。
    let size_line = app
        .footprint
        .map_or_else(|| "文件大小：未知".to_owned(), Footprint::size_line);
    let current = app.browser.current_dir();
    let selected = app.browser.selection();

    let mut lines = vec![
        format!("压缩包：{}", archive.display()),
        size_line,
        format!("条目总数：{}", app.files.len()),
        format!("原始大小：{}", human(total)),
        format!("压缩后：{}", human(compressed)),
        format!("当前目录：{}", display_dir(&current)),
    ];

    if let Some(&index) = selected.first()
        && let Some(entry) = app.files.get(index)
    {
        lines.push(String::new());
        lines.push(format!("所选条目：{}", display_name(&entry.name)));
        lines.push(format!(
            "类型：{}",
            if entry.is_dir { "文件夹" } else { "文件" }
        ));
        if !entry.is_dir {
            lines.push(format!("大小：{}", human(entry.size)));
            lines.push(format!("压缩后：{}", human(entry.compressed_size)));
            lines.push(format!("压缩方式：{}", entry.method));
        }
        if selected.len() > 1 {
            lines.push(format!("共选择 {} 个条目：", selected.len()));
            for &index in selected.iter().take(50) {
                if let Some(entry) = app.files.get(index) {
                    lines.push(format!("  {}", display_name(&entry.name)));
                }
            }
            if selected.len() > 50 {
                lines.push(format!("  … 另有 {} 项", selected.len() - 50));
            }
        }
    }

    app.extra
        .prompt
        .open(Dialog::plain("属性", lines.join("\n"), Kind::Info, "关闭"));
}

fn show_settings(app: &mut App) {
    let draft = SettingsDraft {
        status: app.prefs.status,
        topmost: app.prefs.topmost,
        toolbar: app.prefs.toolbar.min(2),
    };
    app.extra.prompt.open(Dialog::plain(
        "设置",
        "外观与窗口选项\n\n状态栏、窗口置顶和工具栏大小会保存到本地，下次启动继续生效；密码不会保存。".to_owned(),
        Kind::Settings(draft),
        "应用",
    ));
}

fn show_help(app: &mut App) {
    app.extra
        .prompt
        .open(Dialog::plain("帮助", HELP.to_owned(), Kind::Help, "关闭"));
}

fn show_about(app: &mut App) {
    let message = format!(
        "NewZip {}\n\n轻量压缩包管理工具，支持 ZIP / 7Z / RAR / TAR / GZ / BZ2 / XZ 等格式的浏览、预览、解压与校验，并可编辑普通 ZIP。",
        env!("CARGO_PKG_VERSION")
    );
    app.extra
        .prompt
        .open(Dialog::plain("关于 NewZip", message, Kind::About, "关闭"));
}

fn set_window_topmost(app: &App, ctx: &egui::Context) {
    let level = if app.prefs.topmost {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    };
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
}

fn normalize_path(value: &str) -> String {
    value.trim_end_matches(['/', '\\']).replace('\\', "/")
}

fn display_name(value: &str) -> String {
    value.trim_end_matches(['/', '\\']).to_owned()
}

fn display_dir(dir: &str) -> String {
    if dir.is_empty() {
        "根目录".to_owned()
    } else {
        dir.to_owned()
    }
}

fn folder_name(archive: &Path) -> String {
    let stem = archive
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem.trim();
    if stem.is_empty() {
        "解压".to_owned()
    } else {
        stem.to_owned()
    }
}

fn join_under(dir: &str, name: &str) -> String {
    let dir = normalize_path(dir);
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// 输入框只显示末级原名；`Kind::Rename::from` 始终保留完整包内路径。
fn rename_leaf(from: &str) -> &str {
    from.rsplit('/').next().unwrap_or(from)
}

fn rename_target(from: &str, name: &str) -> String {
    match from.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => format!("{parent}/{name}"),
        _ => name.to_owned(),
    }
}

/// 从当前目录下的选中项推导唯一的顶层重命名目标。
///
/// 选择目录时，列表会展开所有后代而不提供目录自身的索引；这些后代在
/// `current_dir` 下共享同一个顶层名称，因此归并成一条。跨越多个顶层名称
/// 的批量选择会被拒绝，避免误改多个条目。
fn rename_source(current_dir: &str, names: &[String]) -> Result<String, String> {
    let current = normalize_path(current_dir);
    let prefix = if current.is_empty() {
        None
    } else {
        Some(format!("{current}/"))
    };
    let mut roots: Vec<String> = Vec::new();

    for name in names {
        let full = normalize_path(name);
        let relative = match &prefix {
            Some(prefix) => match full.strip_prefix(prefix) {
                Some(relative) => relative,
                None => return Err(format!("条目不在当前目录中：{full}")),
            },
            None => full.as_str(),
        };
        let root = relative.split('/').next().unwrap_or_default();
        if root.is_empty() {
            return Err("无法推导重命名目标".to_owned());
        }
        if !roots.iter().any(|known| known == root) {
            roots.push(root.to_owned());
        }
    }

    match roots.len() {
        0 => Err("请先选择要重命名的条目".to_owned()),
        1 => {
            let root = &roots[0];
            if current.is_empty() {
                Ok(root.clone())
            } else {
                Ok(format!("{current}/{root}"))
            }
        }
        _ => Err("所选条目跨越多个顶层名称，请只选择一个文件或文件夹".to_owned()),
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim().is_empty() {
        return Err("名称不能为空".to_owned());
    }
    if name == "." || name == ".." {
        return Err("名称不能是 . 或 ..".to_owned());
    }
    if name.chars().any(|character| {
        matches!(
            character,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
        ) || character.is_control()
    }) {
        return Err("名称不能包含路径分隔符或 Windows 禁用字符".to_owned());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("名称不能以点或空格结尾".to_owned());
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        return Err("名称是 Windows 保留设备名".to_owned());
    }
    Ok(())
}

fn package_name_taken(files: &[Entry], target: &str, ignored: Option<&str>) -> bool {
    let target = normalize_path(target).to_ascii_lowercase();
    if target.is_empty() {
        return false;
    }
    let ignored = ignored.map(|value| normalize_path(value).to_ascii_lowercase());
    let prefix = format!("{target}/");
    files.iter().any(|entry| {
        let name = normalize_path(&entry.name).to_ascii_lowercase();
        if ignored.as_deref() == Some(name.as_str()) {
            return false;
        }
        name == target || name.starts_with(&prefix)
    })
}

fn human(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if size < 1024 {
        return format!("{size} B");
    }
    let mut value = size as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn has_zip_ext(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
}

/// 普通 ZIP：扩展名是 `.zip`，且文件签名不是 7Z/RAR（防止改名容器被误编辑）。
fn is_plain_zip(path: &Path) -> bool {
    if !has_zip_ext(path) {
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

/// 在 `parent` 下选择 `base`、`base (2)`… 中第一个不存在的目录。
pub(super) fn unique_dir(parent: &Path, base: &str) -> PathBuf {
    let base = base.trim();
    let base = if base.is_empty() { "解压" } else { base };
    let first = parent.join(base);
    if !first.exists() {
        return first;
    }
    for index in 2..=MAX_NAME_ATTEMPTS {
        let candidate = parent.join(format!("{base} ({index})"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{base} ({})", std::process::id()))
}

/// 原包旁侧唯一的 `.bak` 备份路径。
fn unique_backup(archive: &Path) -> PathBuf {
    let parent = archive
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = archive.file_name().map_or_else(
        || "archive".to_owned(),
        |value| value.to_string_lossy().into_owned(),
    );
    let first = parent.join(format!("{name}.bak"));
    if !first.exists() {
        return first;
    }
    for index in 2..=MAX_NAME_ATTEMPTS {
        let candidate = parent.join(format!("{name}.{index}.bak"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{name}.{}.bak", std::process::id()))
}

fn backup_archive(archive: &Path) -> std::io::Result<PathBuf> {
    let backup = unique_backup(archive);
    copy_new(archive, &backup)?;
    Ok(backup)
}

/// 复制到新文件；目标已存在时失败，绝不覆盖。
fn copy_new(source: &Path, dest: &Path) -> std::io::Result<()> {
    let mut input = std::fs::File::open(source)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    // 备份必须真正落盘后再改原包：只 flush 到页缓存时掉电会得到残缺的 .bak。
    let copied = std::io::copy(&mut input, &mut output).and_then(|_| output.sync_all());
    if copied.is_err() {
        drop(output);
        let _ = std::fs::remove_file(dest);
    }
    copied
}

fn desktop_dir() -> Option<PathBuf> {
    for key in ["OneDrive", "OneDriveCommercial", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(key) {
            let candidate = PathBuf::from(value).join("Desktop");
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    match (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
        (Some(drive), Some(home)) => {
            let mut combined = drive;
            combined.push(home);
            let candidate = PathBuf::from(combined).join("Desktop");
            candidate.is_dir().then_some(candidate)
        }
        _ => None,
    }
}

#[cfg(windows)]
fn configure_detached(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_detached(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn rename_source_merges_directory_descendants_into_one_top_level() {
        let selected = names(&["docs/a.txt", "docs/sub/", "docs/sub/b.txt"]);
        assert_eq!(rename_source("", &selected).unwrap(), "docs");

        let selected = names(&["docs/sub/", "docs/sub/b.txt"]);
        assert_eq!(rename_source("docs", &selected).unwrap(), "docs/sub");

        let selected = names(&["docs/readme.txt"]);
        assert_eq!(rename_source("docs", &selected).unwrap(), "docs/readme.txt");
    }

    #[test]
    fn rename_dialog_shows_leaf_but_change_uses_full_path() {
        let selected = names(&["docs/sub/", "docs/sub/b.txt"]);
        let from = rename_source("docs", &selected).unwrap();
        assert_eq!(from, "docs/sub");
        assert_eq!(rename_leaf(&from), "sub");

        let files = vec![
            entry("docs/", true),
            entry("docs/sub/", true),
            entry("docs/sub/b.txt", false),
        ];
        let dialog = Dialog::input(
            "重命名",
            String::new(),
            Kind::Rename { from },
            "新名称",
            "sub2".to_owned(),
            false,
            "重命名",
        );
        match build_change(&files, &dialog).unwrap() {
            newzip::edit::Change::Rename { from, to } => {
                assert_eq!(from, "docs/sub");
                assert_eq!(to, "docs/sub2");
            }
            _ => panic!("重命名应生成 Rename 变更"),
        }
    }

    #[test]
    fn rename_source_rejects_multiple_top_levels() {
        let selected = names(&["a.txt", "b.txt"]);
        assert!(rename_source("", &selected).is_err());

        let selected = names(&["docs/a.txt", "images/b.png"]);
        assert!(rename_source("", &selected).is_err());
    }

    #[test]
    fn rename_target_keeps_parent_directory() {
        assert_eq!(rename_target("docs/a.txt", "b.txt"), "docs/b.txt");
        assert_eq!(rename_target("a.txt", "b.txt"), "b.txt");
        assert_eq!(rename_target("docs/sub", "sub2"), "docs/sub2");
    }

    fn entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.to_owned(),
            size: if is_dir { 0 } else { 10 },
            compressed_size: if is_dir { 0 } else { 5 },
            method: "Deflated".to_owned(),
            is_dir,
        }
    }

    #[test]
    fn rename_change_keeps_parent_and_rejects_existing_name() {
        let files = vec![
            entry("docs/", true),
            entry("docs/a.txt", false),
            entry("docs/b.txt", false),
        ];
        let dialog = Dialog::input(
            "重命名",
            String::new(),
            Kind::Rename {
                from: "docs/a.txt".to_owned(),
            },
            "新名称",
            "c.txt".to_owned(),
            false,
            "重命名",
        );
        match build_change(&files, &dialog).unwrap() {
            newzip::edit::Change::Rename { from, to } => {
                assert_eq!(from, "docs/a.txt");
                assert_eq!(to, "docs/c.txt");
            }
            _ => panic!("重命名应生成 Rename 变更"),
        }

        let duplicate = Dialog::input(
            "重命名",
            String::new(),
            Kind::Rename {
                from: "docs/a.txt".to_owned(),
            },
            "新名称",
            "b.txt".to_owned(),
            false,
            "重命名",
        );
        assert!(
            build_change(&files, &duplicate).is_err(),
            "目标名称已存在时必须拒绝"
        );
    }

    #[test]
    fn unique_dir_skips_existing_sibling_names() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("包");
        std::fs::create_dir(&base).unwrap();
        assert_eq!(unique_dir(temp.path(), "包"), temp.path().join("包 (2)"));

        std::fs::create_dir(temp.path().join("包 (2)")).unwrap();
        assert_eq!(unique_dir(temp.path(), "包"), temp.path().join("包 (3)"));

        assert_eq!(
            unique_dir(temp.path(), "另一个"),
            temp.path().join("另一个")
        );
    }

    #[test]
    fn unique_backup_and_copy_do_not_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("示例.zip");
        std::fs::write(&archive, b"payload").unwrap();

        let backup = unique_backup(&archive);
        assert_eq!(backup, temp.path().join("示例.zip.bak"));
        std::fs::write(&backup, b"old backup").unwrap();
        assert_eq!(unique_backup(&archive), temp.path().join("示例.zip.2.bak"));
        let backed_up = backup_archive(&archive).unwrap();
        assert_eq!(
            std::fs::read(&backed_up).unwrap(),
            b"payload",
            "备份应包含原压缩包的完整内容"
        );

        let copy = temp.path().join("副本.zip");
        copy_new(&archive, &copy).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"payload");
        assert!(copy_new(&archive, &copy).is_err(), "目标存在时不得覆盖");
    }

    #[test]
    fn sfx_default_name_and_extension_are_exe() {
        assert_eq!(sfx_name(Path::new("C:/包/示例.zip")), "示例.exe");
        assert_eq!(sfx_name(Path::new("无扩展名")), "无扩展名.exe");
        assert_eq!(
            with_exe_ext(PathBuf::from("C:/包/示例")),
            PathBuf::from("C:/包/示例.exe")
        );
        assert_eq!(
            with_exe_ext(PathBuf::from("C:/包/示例.EXE")),
            PathBuf::from("C:/包/示例.EXE"),
            "已有 .exe 扩展名时保持用户输入"
        );
        assert_eq!(
            with_exe_ext(PathBuf::from("C:/包/示例.zip")),
            PathBuf::from("C:/包/示例.zip.exe"),
            "非 exe 扩展名会补成 .exe，不在原包上生成"
        );
    }

    #[test]
    fn name_validation_rejects_paths_and_reserved_devices() {
        for bad in [
            "", "  ", "a/b", "a\\b", "a:b", "bad.", "bad ", "CON", "com1.txt",
        ] {
            assert!(validate_name(bad).is_err(), "应拒绝名称：{bad:?}");
        }
        for good in ["文档", "a.txt", "a b", "COM10.txt"] {
            assert!(validate_name(good).is_ok(), "不应拒绝名称：{good}");
        }
    }
}
