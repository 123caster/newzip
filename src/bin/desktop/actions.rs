//! 桌面外壳的字符串动作路由与模态对话框。
//!
//! 入口模块把菜单、列表和快捷键产生的动作统一交给 [`App::dispatch`]，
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
• 解压：可只解压所选条目，也可解压全部到同级或桌面新文件夹；未加密的 ZIP 直接开始
• 加密包：确认需要密码时，ZIP / 7Z / RAR 等加密压缩包会先弹出输入框；密码不显示，也不会写入磁盘或日志
• 编辑：添加、删除、重命名、新建文件夹、修改注释、粘贴文件与编辑文本只支持普通 ZIP
• 加密条目只读：包内含加密条目时，仍可添加、新建文件夹与编辑未加密条目；删除、改名或替换加密条目会被拒绝，既不要求也不需要输入密码，加密数据原样保留
• 剪贴板：编辑菜单可复制所选文件或粘贴文件；Ctrl+C 始终复制所选条目的包内路径
• 修改前会自动把原压缩包备份为同目录下唯一的 .bak 文件；每次运行首次修改前会显示备份位置，可在提示里勾选「不再提示」，也可在设置中心重新打开
• 自解压包：文件菜单可用「生成自解压包…」把未加密的普通 ZIP 生成为 .exe；生成过程不会运行该文件
• 打开对话框可只读浏览 ZIP 型自解压包（.exe），但本程序从不执行任何 EXE
• 选项菜单可打开「资源管理器与默认应用」；文件菜单可用管理员身份打开新窗口
• 文件菜单的「省空间解压 ZIP…」是实验性操作：边解压边逐项永久释放原包数据，完成后自动永久删除所有已确认的原卷，不可撤销，不经过回收站；仅限本机 NTFS 磁盘上的未加密 ZIP（存储/Deflate），支持单个 .zip、传统分卷（.zip + .z01/.z02…，支持常见 ZIP64 与校验通过的数据描述符，普通与 ZIP64 描述符均可）与按字节切分的 .zip.001/.002…（.7z.001 等其它格式的分卷不接管）
• 省空间解压选源后只枚举一次分卷并缓存，界面逐条列出会被永久更改的绝对路径与总卷数；单卷须输入「释放原包」，多卷必须重新输入「释放全部分卷」，源、卷清单、目标或方式一变就会清空已输入的确认词
• 省空间解压一旦中断，整组分卷往往都无法正常使用；必须完整备份，并保留全部原卷、输出目录与 .newzip-recovery，重新选择「继续」才能恢复
• 工具菜单可「修复损坏的 ZIP…」：只读源包，把可独立验证的条目写入新包，逐项报告已恢复、损坏和无法确认；绝不改动或覆盖源包
• 工具菜单可「恶意软件扫描（AMSI）…」：把当前包的原始字节交给系统防护软件判定，如实显示未检出、发现威胁或不可用；未检出不等于文件可信

设置中的状态栏设置会保存到本地。窗口置顶仅本次有效，密码不会保存。";

#[derive(Default)]
pub(super) struct Prompt {
    dialog: Option<Dialog>,
    /// 首次包内编辑前的备份位置提示；确认前不做任何写盘。
    notice: Option<BackupNotice>,
    /// 本次运行已经展示过备份提示：即使保持提示开启，每个运行期也最多提示一次。
    notice_shown: bool,
}

impl Prompt {
    pub(super) fn active(&self) -> bool {
        self.dialog.is_some() || self.notice.is_some()
    }

    fn open(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
    }
}

/// 一次等待「备份位置」提示确认的包内编辑。
struct BackupNotice {
    archive: PathBuf,
    /// 预览时将要创建的 `.bak` 路径；真正备份时会重新避让，绝不覆盖已有文件。
    backup: PathBuf,
    label: &'static str,
    /// 「不再提示」勾选；确认时才写入偏好。
    never: bool,
    /// 「不再提示」保存失败时的说明；为空表示没有错误。
    error: Option<String>,
    /// 确认后继续执行的编辑；取消时按变体决定如何处置临时文件。
    resume: Resume,
}

/// 外部编辑写回用的「原包未变动」校验闭包；写回前在后台线程执行一次。
type VerifyFn = Box<dyn FnOnce(&Path) -> Result<(), String> + Send>;

/// 提示背后待执行的写回。
enum Resume {
    /// 普通包内编辑（新增、删除、改名、建目录、注释、文本替换）。
    Plain(newzip::edit::Change),
    /// 外部编辑写回：临时目录与「原包未变动」校验闭包随提示一起等待。
    Guarded {
        change: newzip::edit::Change,
        temp: tempfile::TempDir,
        verify: VerifyFn,
    },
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
    /// 「另存为 ZIP」的「用同一密码加密新 ZIP」勾选；其它对话框恒为 `false`。
    encrypt: bool,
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
            encrypt: false,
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
            encrypt: false,
        }
    }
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
    /// 修复损坏的 ZIP：`archive` 只读，`dest` 是确认前选定的新文件，绝不覆盖。
    Repair {
        archive: PathBuf,
        dest: PathBuf,
    },
    /// 另存为 ZIP：源包只读，`dest` 是确认前选定的新文件，绝不覆盖。
    Convert {
        archive: PathBuf,
        dest: PathBuf,
    },
    Info,
    Help,
    About,
}

impl App {
    /// 统一动作入口。模态期间（`blocked`）直接忽略，避免误操作。
    /// 设置中心打开时仍允许它自己的动作（如系统集成确认）继续执行。
    pub(super) fn dispatch(&mut self, ctx: &eframe::egui::Context, action: &str) {
        if self.blocked_core() {
            return;
        }

        match action {
            "open" => self.pick_open(ctx),
            "clear_recent" => {
                self.prefs.recent.clear();
                // 清空历史必须立即从磁盘抹掉路径。
                self.save_history();
                note(self, "已清空最近打开记录");
            }
            "toggle_keep_recent" => {
                self.prefs.keep_recent = !self.prefs.keep_recent;
                // 关闭时立即重写并抹掉磁盘上的全部路径；开启时才允许后续落盘。
                self.save_history();
                let state = if self.prefs.keep_recent {
                    "开启"
                } else {
                    "关闭"
                };
                note(self, format!("退出后保留最近记录已{state}"));
            }
            // 「关闭压缩包」（F4 与文件菜单同一条路径）：只清空界面状态，
            // 绝不删除文件、不清空最近记录；有任务或模态时 dispatch 已经拦下。
            "close" => {
                self.archive = None;
                self.files.clear();
                self.footprint = None;
                self.browser.clear_archive();
                // 嵌套浏览的栈与内存密码随关闭一并清空；临时副本由进程退出时回收。
                self.nested_stack.clear();
                self.nested_password = None;
                // 临时待用的代码页与已应用的代码页一并复位，避免残留到下一个包。
                self.pending_codepage = None;
                self.prefs.codepage = 0;
                note(self, "就绪");
                // 标题还原成程序标题，而不是最后一个包名。
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(crate::APP_TITLE.to_owned()));
            }
            // Ctrl+N / 首页压缩：未指明格式，按设置中心的全局压缩默认值分流。
            "pack" => self.pick_compress(ctx, false),
            "pack_dir" => self.pick_compress(ctx, true),
            // 首页混合输入：原生选择器同时挑文件与文件夹，取消不做事，
            // 非空结果直接按全局默认值建草稿，不再有二次清单/下一步。
            "pack_mixed" => self.pick_mixed_inputs(ctx),
            // 菜单明示「新建 ZIP」：即使全局默认是 7Z 等，也强制走主界面 ZIP 面板。
            "pack_zip" => self.pick_compress_zip(ctx, false),
            "pack_zip_dir" => self.pick_compress_zip(ctx, true),
            // 菜单明示「新建 7Z」：固定格式，其余参数仍取当前设置。
            "pack_7z" => self.pick_compress_format(ctx, 1, false),
            "pack_7z_dir" => self.pick_compress_format(ctx, 1, true),
            "advanced" => self.extra.advanced(&self.options),
            "new_window" => launch_new_window(self),
            "save_as" => save_archive_as(self, ctx),
            "convert" => convert_to_zip(self),
            "sfx" => generate_sfx(self),
            // 实验性省空间解压：与是否已打开压缩包无关，由 space 模块自行校验路径。
            "space" => super::space::open(self, ctx),
            // 修复损坏的 ZIP：与是否已打开压缩包无关，源包只读，输出必须不存在。
            "repair" => repair_archive(self),
            // AMSI 扫描：只读当前已打开的压缩包原始字节，判定交给系统防护软件。
            "scan" => scan_archive(self, ctx),
            // 逐项扫描：解出每个文件条目再送 AMSI，跳过项单独计数、单独说明。
            "scan_entries" => scan_entries(self, ctx),
            "location" => reveal_location(self),
            "verify" => self.pick_verify(ctx),
            "extract_all" => self.pick_extract(ctx),
            "extract" => extract_selected(self, ctx),
            "extract_here" => extract_all_to(self, ctx, false),
            "desktop" => extract_all_to(self, ctx, true),
            "merge_extract" => merge_extract(self),
            "smart_extract" => smart_extract(self, ctx),
            "quit" => {
                // 明确退出：即使设置了「关闭窗口时最小化」也真退出。
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            "add" => add_entries(self, false),
            "add_dir" => add_entries(self, true),
            "delete" => delete_entries(self),
            "rename" => rename_entry(self),
            "mkdir" => make_directory(self),
            "comment" => edit_comment(self),
            "select_all" => self.browser.select_all(),
            "invert" => self.browser.invert_selection(),
            "copy" => copy_selected(self, ctx),
            "up" => {
                if self.nested_stack.is_empty() {
                    self.browser.up();
                } else {
                    self.up_nested(ctx);
                }
            }
            "info" => show_properties(self),
            "search" => self.browser.focus_search(),
            "global" => {
                self.browser.toggle_global_search();
                self.browser.focus_search();
            }
            "settings" => show_settings(self),
            "system" | "admin" | "copy_files" | "paste_files" | "edit_text" | "edit_external" => {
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
            _ => complain(self, format!("未知操作：{action}")),
        }
    }

    /// 菜单明示「新建 ZIP」：无论设置里的默认格式是什么，都强制走主界面 ZIP 面板
    /// （可设 AES-256 密码）。只挑选输入文件，后续保存位置与确认仍由 jobs 负责。
    pub(super) fn pick_compress_zip(&mut self, ctx: &egui::Context, dir: bool) {
        if self.blocked() {
            return;
        }
        let dialog = crate::file_dialog().set_title(if dir {
            "压缩文件夹（可多选，生成 ZIP）"
        } else {
            "压缩文件（可多选，生成 ZIP）"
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

    /// 菜单明示具体格式（如「新建 7Z」）：格式固定，其余参数仍取当前设置。
    /// 显式命令不读取 `options.format`；用户取消选择文件时不做任何事。
    pub(super) fn pick_compress_format(&mut self, ctx: &egui::Context, code: u32, dir: bool) {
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
        let Some(inputs) = picked.filter(|items| !items.is_empty()) else {
            return;
        };
        self.error = false;
        self.extra.open_format_with(code, inputs, &self.options);
        ctx.request_repaint();
    }

    /// 每帧绘制当前对话框；确认后继续对应的后台任务。
    pub(super) fn prompt_ui(&mut self, ctx: &eframe::egui::Context) {
        if !self.extra.prompt.active() {
            return;
        }
        if self.extra.prompt.notice.is_some() {
            self.backup_notice_ui(ctx);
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

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if !informational && ui.button("取消").clicked() {
                    cancel = true;
                }
                // 另存为 ZIP：源包已加密时才提供「用同一密码加密新 ZIP」，
                // 默认不勾选，绝不替用户决定输出是否加密。
                if matches!(dialog.kind, Kind::Convert { .. }) && dialog.secret {
                    ui.checkbox(
                        &mut dialog.encrypt,
                        RichText::new("用同一密码加密新 ZIP").size(13.0),
                    );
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
            let output = dest.display().to_string();
            // 带进度弹窗，结束后弹出结果框等用户确认。
            self.spawn_tracked(ctx, &task, move |report| {
                newzip::extract_selected_with_progress(
                    &archive,
                    &files,
                    &indices,
                    &dest,
                    password.as_ref().map(|value| value.as_str()),
                    &|files_done, files_total, bytes| report.report(files_done, files_total, bytes),
                )
                .map_err(|error| error.to_string())?;
                // 选中解压同样保留下载来源提示，与「全部解压」/智能解压一致。
                let zone_note = zone_note_after_extract(&archive, &dest);
                Ok((
                    "解压完成".to_owned(),
                    format!("已解压 {count} 个条目到 {output}{zone_note}"),
                ))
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
            // 自解压没有文件级进度，弹窗按不确定进度显示；完成后同样需要确认。
            self.spawn_tracked(ctx, "正在生成自解压包", move |_report| {
                if let Err(error) = newzip::create_sfx(&archive, &dest) {
                    let cleaned = std::fs::remove_file(&dest).is_ok();
                    let hint = if cleaned {
                        "（已删除未完成的输出文件）"
                    } else {
                        ""
                    };
                    return Err(format!("生成自解压包失败：{error:#}{hint}"));
                }
                Ok((
                    "自解压包已生成".to_owned(),
                    format!("已生成自解压包 {output}；NewZip 未运行它，请在分发前自行确认内容"),
                ))
            });
            return None;
        }

        // 修复损坏的 ZIP：源包只读、输出是用户确认过的新文件。密码留空按
        // 未加密处理；库把不能确认的条目分类报告，绝不猜测写入。
        let repair = match &dialog.kind {
            Kind::Repair { archive, dest } => Some((archive.clone(), dest.clone())),
            _ => None,
        };
        if let Some((archive, dest)) = repair {
            let mut raw = std::mem::take(&mut dialog.value);
            let password = if raw.is_empty() {
                raw.zeroize();
                None
            } else {
                Some(Zeroizing::new(raw))
            };
            let shown = dest.display().to_string();
            let source = archive.display().to_string();
            self.spawn_tracked(ctx, "正在修复损坏的 ZIP", move |progress| {
                let result = newzip::repair_zip(
                    &archive,
                    &dest,
                    password.as_ref().map(|value| value.as_str()),
                    &|done, total, bytes| progress.report(done, total, bytes),
                    &std::sync::atomic::AtomicBool::new(false),
                )
                .map_err(|error| format!("修复失败：{error:#}"))?;
                if result.recovered.is_empty() {
                    return Ok((
                        "修复完成：没有可恢复的条目".to_owned(),
                        format!(
                            "源包 {source} 未改动，未写出任何文件。\n{}\n{}",
                            result.summary(),
                            repair_details(&result),
                        ),
                    ));
                }
                // 修复产物是一个新文件：把源包的下载来源标记带到这个新包上，
                // 与「另存单个条目」的行为一致。失败只影响提示，不改变修复结果。
                let zone_note = if newzip::zone::zone_of(&archive).is_some() {
                    let applied =
                        newzip::zone::propagate_zone_files(&archive, std::slice::from_ref(&dest));
                    if applied > 0 {
                        "；已把下载来源标记带到修复产物".to_owned()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                Ok((
                    "ZIP 修复完成".to_owned(),
                    format!(
                        "{}。\n输出：{shown}\n源包未改动。{zone_note}\n{}",
                        result.summary(),
                        repair_details(&result),
                    ),
                ))
            });
            return None;
        }

        // 另存为 ZIP：源包只读，输出是用户确认过的新文件。源密码与新 ZIP 的
        // 密码都只在本进程内存里流转；是否加密输出由确认框里的勾选决定。
        let convert = match &dialog.kind {
            Kind::Convert { archive, dest } => Some((archive.clone(), dest.clone())),
            _ => None,
        };
        if let Some((archive, dest)) = convert {
            let mut raw = std::mem::take(&mut dialog.value);
            let password = if raw.is_empty() {
                raw.zeroize();
                None
            } else {
                Some(Zeroizing::new(raw))
            };
            let encrypt = dialog.encrypt;
            let shown = dest.display().to_string();
            let source = archive.display().to_string();
            self.spawn_tracked(ctx, "正在另存为 ZIP", move |progress| {
                let pass = password.as_ref().map(|value| value.as_str());
                let output_password = if encrypt { pass } else { None };
                let report = newzip::convert_to_zip(
                    &archive,
                    &dest,
                    pass,
                    output_password,
                    newzip::ZipOptions::default(),
                    &|done, total, bytes| progress.report(done, total, bytes),
                    &std::sync::atomic::AtomicBool::new(false),
                )
                .map_err(|error| format!("另存为 ZIP 失败：{error:#}"))?;
                // 新 ZIP 是用户要求的新文件：把源包的下载来源标记带过去。
                let zone_note = if newzip::zone::zone_of(&archive).is_some() {
                    let applied =
                        newzip::zone::propagate_zone_files(&archive, std::slice::from_ref(&dest));
                    if applied > 0 {
                        "；已把下载来源标记带到新 ZIP".to_owned()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                let notes = if report.notes.is_empty() {
                    String::new()
                } else {
                    format!("\n\n转换说明：\n• {}", report.notes.join("\n• "))
                };
                Ok((
                    "已另存为 ZIP".to_owned(),
                    format!(
                        "{}\n输出：{shown}\n源包 {source} 未改动。{zone_note}{notes}",
                        report.summary(),
                    ),
                ))
            });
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
            let archive = edit_archive(self)?;
            if let Err(message) = guard_read_only(&self.files, &dialog, &archive) {
                complain(self, message);
                return Some(dialog);
            }
            let change = match build_change(&self.files, &dialog) {
                Ok(change) => change,
                Err(message) => {
                    complain(self, message);
                    return Some(dialog);
                }
            };
            let label = change_label(&dialog.kind);
            self.begin_change(ctx, archive, change, label);
            return None;
        }

        None
    }
}

/// 只读（加密）条目的界面预检：在弹出备份提示、启动后台任务之前就拒绝。
///
/// 与写盘时的判断完全一致：删除或改名只要涉及加密条目（含含加密后代的目录）
/// 就整次拒绝，绝不启动任务。新增、新建文件夹与改注释不动任何条目，照常允许。
/// 检查失败按不可写处理并说明原因。
fn guard_read_only(files: &[Entry], dialog: &Dialog, archive: &Path) -> Result<(), String> {
    if !matches!(dialog.kind, Kind::Delete { .. } | Kind::Rename { .. }) {
        return Ok(());
    }
    let Some(read_only) = read_only_entries(archive) else {
        return Err("无法确认条目的加密状态，已取消修改；请重新打开压缩包后再试".to_owned());
    };
    let blocked = |index: usize| read_only.get(index).copied().unwrap_or(true);

    match &dialog.kind {
        Kind::Delete { indices } => {
            if let Some(entry) = indices
                .iter()
                .filter(|index| blocked(**index))
                .find_map(|index| files.get(*index))
            {
                return Err(format!(
                    "「{}」已加密（或含加密条目），加密条目只读，不能删除；请先解除加密",
                    display_name(&entry.name)
                ));
            }
        }
        Kind::Rename { from } => {
            let moved = files.iter().enumerate().any(|(index, entry)| {
                let rel = normalize_path(&entry.name);
                blocked(index) && (rel == *from || rel.starts_with(&format!("{from}/")))
            });
            if moved {
                return Err(format!(
                    "「{from}」已加密（或含加密条目），加密条目只读，不能改名；请先解除加密"
                ));
            }
        }
        _ => {}
    }
    Ok(())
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
        // 记录变化后立即同步磁盘（保留关闭时不会写出任何路径）。
        app.save_history();
        complain(app, format!("文件已不存在：{}", path.display()));
        return;
    }
    app.load(path, ctx);
}

fn switch_codepage(app: &mut App, ctx: &egui::Context, spec: &str) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开压缩包");
        return;
    };
    if !has_zip_ext(&archive) {
        complain(app, "代码页仅适用于 ZIP 压缩包，且只影响浏览显示");
        return;
    }

    // 「自动检测（仅浏览）」：一次开档识别实际代码页，识别不出或存在歧义时由
    // 库函数报错并提示手动选择，绝不返回猜测列表。
    if spec == "auto" {
        let task = "正在自动检测条目名编码（仅影响浏览）".to_owned();
        app.spawn(ctx, &task, move || {
            let listing =
                newzip::list_auto_codepage(&archive).map_err(|error| format!("{error:#}"))?;
            Ok(Msg::Recoded(archive, listing.entries, listing.codepage))
        });
        return;
    }

    let Ok(codepage) = spec.parse::<u32>() else {
        complain(app, "无效的代码页");
        return;
    };
    let task = format!("正在按代码页 {codepage} 重新读取（仅影响浏览）");
    // 记住这次**手选**的非默认合法代码页（只存数字）；仅用于菜单里的
    // 「上次代码页 N」，绝不会自动应用到任何压缩包。
    app.note_codepage(codepage);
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
    let Some(dest) = crate::file_dialog()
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

/// 「另存为 ZIP…」入口：把已打开的 RAR / 7Z / TAR 等容器转换为新 ZIP。
///
/// 只读源包；输出必须不存在。源包已加密时确认框会提供密码输入与「用同一
/// 密码加密新 ZIP」勾选（默认不勾选）。转换在后台任务执行，失败不发布任何
/// 输出，转换说明（会丢失的属性）随结果一起展示。
fn convert_to_zip(app: &mut App) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "尚未打开压缩包");
        return;
    };
    // 嵌套层是临时副本，不能当成用户的源包转换；先判这一条，避免再读盘。
    if !app.nested_stack.is_empty() {
        complain(app, "嵌套层暂不支持另存为 ZIP");
        return;
    }
    match newzip::convertible_source(&archive) {
        Ok(true) => {}
        Ok(false) => {
            complain(
                app,
                format!(
                    "{} 已经是普通 ZIP 容器，无需另存为 ZIP；如需压缩到别处可用「另存压缩包…」",
                    archive.display()
                ),
            );
            return;
        }
        Err(error) => {
            complain(app, format!("无法读取源包：{error:#}"));
            return;
        }
    }
    let file_name = archive.file_stem().map_or_else(
        || "转换.zip".to_owned(),
        |stem| format!("{}.zip", stem.to_string_lossy()),
    );
    let Some(dest) = crate::file_dialog()
        .set_title("另存为 ZIP")
        .set_file_name(file_name.as_str())
        .add_filter("ZIP 压缩包", &["zip"])
        .save_file()
    else {
        return;
    };
    let dest = with_zip_ext(dest);
    if dest.exists() {
        complain(app, format!("{} 已存在，未覆盖", dest.display()));
        return;
    }
    if std::path::absolute(&archive).ok() == std::path::absolute(&dest).ok() {
        complain(app, "输出不能与源包相同");
        return;
    }
    // 源包是否加密只能靠一次列表试探：只有错误确实提到密码/加密时才提供
    // 密码输入与加密勾选；其它读取错误留给转换阶段如实报告。
    let needs_password = newzip::list(&archive)
        .err()
        .is_some_and(|error| crate::mentions_password(&format!("{error:#}")));
    let message = if needs_password {
        format!(
            "将只读读取源包并重新打包为新的 ZIP：\n{}\n\n输出到：\n{}\n\n\
             源包看起来已加密：请在下方输入源包密码；如还需要加密新 ZIP，\n\
             勾选「用同一密码加密新 ZIP」（默认不勾选）。\n\n\
             转换会重新编码，注释、UNIX 权限与外部属性不会保留，完成报告会逐条列出。",
            archive.display(),
            dest.display(),
        )
    } else {
        format!(
            "将只读读取源包并重新打包为新的 ZIP：\n{}\n\n输出到：\n{}\n\n\
             源包不会被改动，输出文件必须不存在。\n\
             转换会重新编码，注释、UNIX 权限与外部属性不会保留，完成报告会逐条列出。",
            archive.display(),
            dest.display(),
        )
    };
    let dialog = if needs_password {
        Dialog::input(
            "另存为 ZIP",
            message,
            Kind::Convert {
                archive: archive.clone(),
                dest,
            },
            "源包密码（可留空）",
            String::new(),
            true,
            "开始转换",
        )
    } else {
        Dialog::plain(
            "另存为 ZIP",
            message,
            Kind::Convert {
                archive: archive.clone(),
                dest,
            },
            "开始转换",
        )
    };
    app.extra.prompt.open(dialog);
}

/// 用户没写扩展名时补上 `.zip`。
fn with_zip_ext(path: PathBuf) -> PathBuf {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
    {
        return path;
    }
    let mut name = path.file_name().map_or_else(
        || "转换".to_owned(),
        |value| value.to_string_lossy().into_owned(),
    );
    name.push_str(".zip");
    path.with_file_name(name)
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
    let mut picker = crate::file_dialog()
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
        "当前使用非默认代码页，解压需要按默认解码的条目名核对快照；请先在「选项 → 代码页」切回「默认」，再重新选择解压。",
    );
    false
}

/// 解压成功后尽力把源包的下载来源标记（Mark-of-the-Web）带到解出内容。
///
/// 目标目录此时是本次操作全新创建的，整树遍历不会碰到用户自己的文件。失败
/// 只影响安全提示，不改变解压结果（与智能解压、批量解压的行为一致）。源包
/// 没有标记、文件系统不支持 ADS 或目标树过大时返回空串。
fn zone_note_after_extract(archive: &Path, dest: &Path) -> String {
    if newzip::zone::zone_of(archive).is_none() {
        return String::new();
    }
    let (applied, _skipped) = newzip::zone::propagate_zone(archive, dest);
    if applied > 0 {
        format!("；已把下载来源标记带到 {applied} 个文件")
    } else {
        String::new()
    }
}

fn extract_selected(app: &mut App, ctx: &egui::Context) {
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

    let mut picker = crate::file_dialog().set_title("选择解压到的文件夹");
    if let Some(parent) = archive.parent() {
        picker = picker.set_directory(parent);
    }
    let Some(parent) = picker.pick_folder() else {
        return;
    };
    let dest = unique_dir(&parent, &folder_name(&archive));
    start_or_ask_extract(app, ctx, archive, indices, dest, "解压所选条目");
}

fn extract_all_to(app: &mut App, ctx: &egui::Context, to_desktop: bool) {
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
    start_or_ask_extract(app, ctx, archive, indices, dest, title);
}

/// 「合并解压到已有文件夹…」的前置校验：必须已打开压缩包，且代码页为默认。
///
/// 返回原包路径；条件不满足时返回要展示给用户的提示，不做任何界面或磁盘操作。
fn merge_archive(archive: Option<&Path>, codepage: u32) -> Result<PathBuf, &'static str> {
    let Some(archive) = archive else {
        return Err("请先打开压缩包");
    };
    if codepage != 0 {
        return Err(
            "当前使用非默认代码页，合并解压需要按默认解码的条目名核对快照；请先在「选项 → 代码页」切回「默认」，再重新选择合并解压。",
        );
    }
    Ok(archive.to_path_buf())
}

/// 询问一个**已有**的目标目录，把整包合并解压进去。
///
/// 只负责选目录并把 `(原包, 目标目录)` 交给合并面板；面板自己负责预览与确认，
/// 这里不启动任何任务、不创建或删除任何路径。用户取消选择时没有任何影响。
fn merge_extract(app: &mut App) {
    let archive = match merge_archive(app.archive.as_deref(), app.prefs.codepage) {
        Ok(archive) => archive,
        Err(message) => {
            complain(app, message);
            return;
        }
    };

    let mut picker = crate::file_dialog().set_title("选择已有的目标文件夹");
    if let Some(parent) = archive.parent() {
        picker = picker.set_directory(parent);
    }
    let Some(dest) = picker.pick_folder() else {
        return;
    };
    // 同名文件初始策略与并发、完成后打开目录都取自设置中心；覆盖仍需逐项确认。
    app.merge.open_with_options(archive, dest, &app.options);
}

/// 智能解压的路由结果。纯函数 [`smart_route`] 负责判定，便于脱离窗口单测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmartRoute {
    /// 目标已是真实目录：交给合并面板做冲突预览，不直接写入。
    Merge,
    /// 目标不存在：先让用户确认完整路径，确认后才允许后台解压。
    Confirm,
}

/// 目标路径的三项事实，全部来自 `symlink_metadata`（不跟随链接）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SmartTarget {
    exists: bool,
    is_dir: bool,
    is_reparse: bool,
}

/// 路由决策：不存在→确认；已存在且是真实目录→合并预览；同名文件或重解析点→拒绝。
fn smart_route(target: SmartTarget) -> Result<SmartRoute, &'static str> {
    if !target.exists {
        return Ok(SmartRoute::Confirm);
    }
    if target.is_reparse {
        return Err("目标是重解析点（符号链接/目录联接），已拒绝智能解压；请手动选择普通解压");
    }
    if !target.is_dir {
        return Err("目标已存在且不是目录（同名文件），已拒绝智能解压；不会覆盖任何文件");
    }
    Ok(SmartRoute::Merge)
}

fn smart_target(dest: &Path) -> Result<SmartTarget, String> {
    match std::fs::symlink_metadata(dest) {
        Ok(meta) => Ok(SmartTarget {
            exists: true,
            is_dir: meta.is_dir(),
            is_reparse: is_reparse_point(&meta),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SmartTarget {
            exists: false,
            is_dir: false,
            is_reparse: false,
        }),
        Err(error) => Err(format!("无法检查目标 {}：{error}", dest.display())),
    }
}

#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// 「设置 → 智能解压」是否允许使用本入口。纯函数，便于单测；关闭时返回提示，
/// 绝不悄悄退化成别的解压方式，也不影响任何显式命令（解压全部/所选/合并）。
fn smart_allowed(options: &crate::options::Options) -> Result<(), &'static str> {
    if options.smart {
        Ok(())
    } else {
        Err(
            "设置中已关闭「智能解压」；请改用「解压全部」或「解压所选条目」，或先在设置中心重新开启智能解压",
        )
    }
}

/// 「智能解压到此处…」：按包内结构挑目标，不覆盖、不删原包。
///
/// 「设置 → 智能解压」关闭时本入口只提示改用普通解压，绝不悄悄退化成别的
/// 解压方式；显式命令（解压全部、解压所选、合并解压）完全不受该开关影响。
/// 目标已存在且是真实目录时只交给合并面板预览；目标不存在时必须先由用户在系统
/// 对话框里确认完整路径，取消则不创建任何路径。加密包无法直接解出时提示改走普通解压。
fn smart_extract(app: &mut App, ctx: &egui::Context) {
    if let Err(message) = smart_allowed(&app.options) {
        complain(app, message);
        return;
    }
    let archive = match merge_archive(app.archive.as_deref(), app.prefs.codepage) {
        Ok(archive) => archive,
        Err(message) => {
            complain(app, message);
            return;
        }
    };
    let dest = match newzip::smart_destination(&archive, &app.files) {
        Ok(dest) => dest,
        Err(error) => {
            complain(app, format!("无法确定智能解压目标：{error:#}"));
            return;
        }
    };
    let target = match smart_target(&dest) {
        Ok(target) => target,
        Err(message) => {
            complain(app, message);
            return;
        }
    };
    match smart_route(target) {
        Err(message) => {
            complain(app, message);
            return;
        }
        Ok(SmartRoute::Merge) => {
            // 同名文件初始策略取自设置中心（询问/跳过/编号），覆盖仍需逐项确认。
            app.merge.open_with_options(archive, dest, &app.options);
            return;
        }
        Ok(SmartRoute::Confirm) => {}
    }

    let shown = dest.display().to_string();
    let answer = rfd::MessageDialog::new()
        .set_title("智能解压到此处")
        .set_description(format!(
            "将把压缩包解压到下面的新目录：\n{shown}\n\n目标尚不存在，确认后才会创建并写入；不会覆盖已有文件，也不会删除原压缩包。\n\n若压缩包已加密，请改用普通解压并输入密码。"
        ))
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show();
    if !matches!(answer, rfd::MessageDialogResult::Ok) {
        // 取消：不做任何磁盘操作。
        return;
    }

    app.spawn_tracked(ctx, "正在智能解压", move |_report| {
        if let Err(error) = newzip::extract_with_password(&archive, &dest, 4, None) {
            let encrypted = super::more::archive_has_encrypted_entry(&archive).unwrap_or(false);
            if encrypted {
                return Err(format!(
                    "压缩包已加密，无法直接智能解压；请使用普通解压并输入密码：{error:#}"
                ));
            }
            return Err(format!("智能解压失败：{error:#}"));
        }
        // 智能解压与「全部解压」、选中解压共用同一条来源标记传播路径。
        let zone_note = zone_note_after_extract(&archive, &dest);
        Ok((
            "智能解压完成".to_owned(),
            format!("已解压到 {shown}；原压缩包保持不变{zone_note}"),
        ))
    });
}

/// 解压前的分流：能确认“没有任何加密条目”的 ZIP 直接开始，只有可能需要密码的
/// 容器（7Z/RAR/分卷等）或确实含加密条目的 ZIP 才弹出带密码框的确认框。
///
/// 判定只读中央目录、不解压任何数据；拿不准（检查失败、不是可读的 ZIP）一律按
/// “可能需要密码”处理，宁可多问一次，也不让密码输入无路可走。
fn start_or_ask_extract(
    app: &mut App,
    ctx: &egui::Context,
    archive: PathBuf,
    indices: Vec<usize>,
    dest: PathBuf,
    title: &str,
) {
    if !matches!(
        super::more::archive_has_encrypted_entry(&archive),
        Ok(false)
    ) {
        open_extract_dialog(app, archive, indices, dest, title);
        return;
    }

    let files = app.files.clone();
    let count = indices.len();
    let task = format!("正在解压 {count} 个条目");
    let output = dest.display().to_string();
    // 与确认框里的「解压」完全同一条路径，只是密码为空：带进度弹窗，结束后
    // 弹出结果框等用户确认。
    app.spawn_tracked(ctx, &task, move |report| {
        newzip::extract_selected_with_progress(
            &archive,
            &files,
            &indices,
            &dest,
            None,
            &|files_done, files_total, bytes| report.report(files_done, files_total, bytes),
        )
        .map_err(|error| error.to_string())?;
        // 与确认框里的「解压」路径一致：成功后尽力传播下载来源标记。
        let zone_note = zone_note_after_extract(&archive, &dest);
        Ok((
            "解压完成".to_owned(),
            format!("已解压 {count} 个条目到 {output}{zone_note}"),
        ))
    });
}

fn open_extract_dialog(
    app: &mut App,
    archive: PathBuf,
    indices: Vec<usize>,
    dest: PathBuf,
    title: &str,
) {
    let message = format!(
        "将解压 {} 个条目到：\n{}\n\n如果该压缩包已加密，请在下方输入密码；ZIP、7Z、RAR 等所有已支持的加密压缩包均可使用。密码不会显示，也不会写入磁盘或日志。",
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
    let mut picker = crate::file_dialog().set_title(if folders {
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

/// 把本机路径直接加入当前包内目录 `dir`，不再单独弹出确认框。
///
/// 只供“确认信息已经在上一处说清楚”的入口使用：拖入三选一里的「追加到当前目录」
/// 已在那一个弹窗里写明会修改原包并备份 `.bak`，右键「添加到已有 ZIP」则由系统
/// 文件选择框本身就是确认。校验与写回仍与 [`paste`] 完全一致：必须是普通 ZIP、
/// 默认代码页，路径必须存在；由 [`start_change`] 统一备份、写回与刷新。
pub(super) fn apply_add(app: &mut App, ctx: &egui::Context, dir: String, paths: Vec<PathBuf>) {
    let Some(archive) = edit_archive(app) else {
        return;
    };
    if paths.is_empty() {
        complain(app, "没有可添加的项目");
        return;
    }
    if let Some(missing) = paths.iter().find(|path| !path.exists()) {
        complain(app, format!("添加失败，路径不存在：{}", missing.display()));
        return;
    }
    let change = newzip::edit::Change::Add {
        dir,
        paths: paths.clone(),
    };
    let count = paths.len();
    note(app, format!("正在添加 {count} 个项目"));
    app.begin_change(ctx, archive, change, "添加文件");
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
    if is_read_only(&archive, index) {
        complain(app, READ_ONLY_ENTRY);
        return;
    }

    let change = newzip::edit::Change::Replace {
        index,
        bytes: text.into_bytes(),
    };
    app.begin_change(ctx, archive, change, "编辑文本");
}

/// 外部编辑器二次确认后调用：把新内容替换进第 `index` 个条目。
///
/// `temp` 是会话临时目录的所有权，`verify` 是「原包是否仍未变动」的校验闭包（由调用方
/// 传入，本模块不依赖外部编辑子模块）。校验、备份、改包与重读全部在后台线程完成，
/// UI 线程不再做整包 CRC 扫描；任何失败都保留临时文件并在消息里报出路径。
pub(super) fn replace_external<F>(
    app: &mut App,
    ctx: &egui::Context,
    index: usize,
    bytes: Vec<u8>,
    temp: tempfile::TempDir,
    verify: F,
) where
    F: FnOnce(&Path) -> Result<(), String> + Send + 'static,
{
    let Some(archive) = edit_archive(app) else {
        return;
    };
    if index >= app.files.len() {
        complain(app, "要保存的条目已不存在，请刷新后重试");
        return;
    }
    if app.files[index].is_dir {
        complain(app, "文件夹不能用外部编辑器保存");
        return;
    }
    if bytes.len() as u64 >= MAX_EDIT_BYTES {
        complain(app, "修改后的大小不小于 2 MiB 编辑上限，已拒绝写回");
        return;
    }
    if is_read_only(&archive, index) {
        complain(app, READ_ONLY_ENTRY);
        return;
    }

    let change = newzip::edit::Change::Replace { index, bytes };
    app.begin_guarded_change(ctx, archive, change, "外部编辑", temp, verify);
}

fn delete_entries(app: &mut App) {
    let Some(archive) = edit_archive(app) else {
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
    // 加密条目只读：在弹出确认框之前就拒绝，绝不让用户确认完才失败。
    let Some(read_only) = read_only_entries(&archive) else {
        complain(
            app,
            "无法确认条目的加密状态，已取消删除；请重新打开压缩包后再试",
        );
        return;
    };
    if let Some(entry) = indices
        .iter()
        .filter(|index| read_only.get(**index).copied().unwrap_or(true))
        .find_map(|index| app.files.get(*index))
    {
        complain(
            app,
            format!(
                "「{}」已加密（或含加密条目），加密条目只读，不能删除；请先解除加密",
                display_name(&entry.name)
            ),
        );
        return;
    }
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
    let Some(archive) = edit_archive(app) else {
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
    // 改名会移动整棵子树：只要其中含加密条目就提前拒绝；查不清加密状态同样拒绝。
    let Some(read_only) = read_only_entries(&archive) else {
        complain(
            app,
            "无法确认条目的加密状态，已取消重命名；请重新打开压缩包后再试",
        );
        return;
    };
    if indices
        .iter()
        .any(|index| read_only.get(*index).copied().unwrap_or(true))
    {
        complain(
            app,
            format!("「{from}」已加密（或含加密条目），加密条目只读，不能改名；请先解除加密"),
        );
        return;
    }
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

/// 「工具 → 修复损坏的 ZIP…」入口：先选源包与全新的输出包，再由用户在确认框
/// 里授权（加密包可输入密码，留空按未加密处理）。
///
/// 源包始终以只读方式打开，绝不改动；输出必须是一个尚不存在的 `.zip` 文件，
/// 库侧同样拒绝覆盖。确认框只说明会做什么，真正修复在后台线程完成后弹出
/// 结果框等用户点「完成」。
fn repair_archive(app: &mut App) {
    let Some(archive) = crate::file_dialog()
        .set_title("选择要修复的 ZIP")
        .add_filter("ZIP 压缩包", &["zip"])
        .add_filter("所有文件", &["*"])
        .pick_file()
    else {
        return;
    };
    if !archive.is_file() {
        complain(app, format!("源包不存在或不是文件：{}", archive.display()));
        return;
    }
    let stem = archive.file_stem().map_or_else(
        || "修复".to_owned(),
        |value| value.to_string_lossy().into_owned(),
    );
    let Some(dest) = crate::file_dialog()
        .set_title("修复输出到")
        .set_file_name(format!("{stem}-修复.zip"))
        .add_filter("ZIP 压缩包", &["zip"])
        .save_file()
    else {
        return;
    };
    if dest.exists() {
        complain(app, format!("输出文件已存在，未覆盖：{}", dest.display()));
        return;
    }
    if std::path::absolute(&archive).ok() == std::path::absolute(&dest).ok() {
        complain(app, "输出不能与源包相同");
        return;
    }
    let message = format!(
        "将只读扫描源包：\n{}\n\n可独立验证的条目会写入下面的新包：\n{}\n\n\
         源包不会被改动，已损坏的数据无法还原，逐项原因会写进完成报告；\n\
         输出文件必须不存在，修复过程绝不覆盖任何已有文件。\n\n\
         若源包（或部分条目）已加密，可在下方输入密码；留空按未加密处理。",
        archive.display(),
        dest.display(),
    );
    app.extra.prompt.open(Dialog::input(
        "修复损坏的 ZIP",
        message,
        Kind::Repair {
            archive: archive.clone(),
            dest,
        },
        "密码（可留空）",
        String::new(),
        true,
        "开始修复",
    ));
}

/// 「工具 → 恶意软件扫描（AMSI）…」：把当前已打开压缩包的**原始字节**交给
/// Windows AMSI，判定完全由系统已安装的防护软件给出。
///
/// 只读当前包，不写出任何文件，不执行任何内容；结果分「未检出 / 发现威胁 /
/// 不可用」如实报告。「未检出」不代表文件可信，只代表防护软件没有命中，与
/// CRC 完整性互不背书。
fn scan_archive(app: &mut App, ctx: &egui::Context) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开要扫描的压缩包");
        return;
    };
    let shown = archive.display().to_string();
    // 扫描上限来自设置（MiB）；0 或越界时回落到库默认值，绝不扫无穷。
    let cap_mib = u64::from(app.options.scan_mib);
    let max_bytes = if cap_mib == 0 {
        newzip::amsi::DEFAULT_MAX_BYTES
    } else {
        cap_mib.saturating_mul(1024 * 1024)
    };
    app.spawn_tracked(ctx, "正在通过 AMSI 扫描", move |progress| {
        let (outcome, limit) = newzip::amsi::scan_file_capped(&archive, max_bytes)
            .map_err(|error| format!("扫描未完成：{error:#}"))?;
        // AMSI 没有文件级进度；按已扫描字节推一个粗略比例（上限由设置决定）。
        let total = limit.total_bytes.max(1);
        let steps = (limit.scanned_bytes * 100 / total).min(100) as usize;
        progress.report(steps, 100, limit.scanned_bytes);
        let note = limit.note();
        match &outcome {
            newzip::amsi::AmsiOutcome::Clean { .. } => Ok((
                "AMSI 扫描：未检出".to_owned(),
                format!(
                    "{shown}\n\n未检出已知威胁。{note}\n\n\
                        注意：这不代表文件可信；判定来自系统防护软件，与完整性校验互不背书。"
                ),
            )),
            newzip::amsi::AmsiOutcome::Threat {
                description,
                offset,
            } => Ok((
                "AMSI 扫描：发现威胁".to_owned(),
                format!(
                    "{shown}\n\n{description}（偏移 {offset}）。{note}\n\n\
                        NewZip 不会删除、隔离或执行任何内容，请自行决定处置。"
                ),
            )),
            newzip::amsi::AmsiOutcome::Unavailable { reason } => Ok((
                "AMSI 扫描：不可用".to_owned(),
                format!("{shown}\n\n本机无法使用 AMSI：{reason}\n\n未扫描不等于安全。"),
            )),
        }
    });
}

/// 「工具 → 逐项扫描包内文件（AMSI）…」：把包内每个文件条目解出来送 AMSI。
///
/// 与 [`scan_archive`] 的区别是扫描对象：那个只看归档文件的原始字节，压缩之后
/// 特征就藏起来了；这里看解出后的内容。三道预算（单条 32 MiB、总量 512 MiB、
/// 条目数上限）由 [`newzip::amsi::scan_entries`] 执行；加密条目、超限条目与解码
/// 失败一律记为**跳过**并写明原因，绝不并入「未检出」。只要有跳过项或提前停止，
/// 结果标题就写「未完整」，绝不显示「全包通过」。
fn scan_entries(app: &mut App, ctx: &egui::Context) {
    let Some(archive) = app.archive.clone() else {
        complain(app, "请先打开要扫描的压缩包");
        return;
    };
    let shown = archive.display().to_string();
    // 设置里的扫描上限在这里约束「每一条解出多少」；总量取单条的 4 倍，
    // 既允许几条大文件，也仍然有界，绝不无限解出。
    let cap_mib = u64::from(app.options.scan_mib);
    let entry_cap = if cap_mib == 0 {
        newzip::amsi::DEFAULT_ENTRY_MAX_BYTES
    } else {
        cap_mib.saturating_mul(1024 * 1024)
    };
    let options = newzip::amsi::EntryScanOptions {
        entry_max_bytes: entry_cap,
        total_bytes: entry_cap.saturating_mul(4),
        ..newzip::amsi::EntryScanOptions::default()
    };
    // 密码只在本任务内存里，任务结束（含失败）即清零；它来自本次运行输入的
    // 嵌套层密码，绝不读盘、不写盘、不进日志。最外层加密包在打开时就已经
    // 解出条目，这里传 None 即可（条目数据本身是明文）。
    let password = app.nested_password.clone();
    app.spawn_tracked(ctx, "正在逐项扫描包内文件", move |progress| {
        let report = newzip::amsi::scan_entries(
            &archive,
            password.as_ref().map(|secret| secret.as_str()),
            &options,
            &|done, total| {
                progress.report(done, total.max(1), 0);
            },
        )
        .map_err(|error| format!("逐项扫描未完成：{error:#}"))?;
        Ok(entry_scan_dialog(&shown, &report))
    });
}

/// 逐项扫描结果的标题与正文：标题先给结论，正文只列未检出以外的条目。
fn entry_scan_dialog(shown: &str, report: &newzip::amsi::EntryScanReport) -> (String, String) {
    use newzip::amsi::{AmsiOutcome, EntryVerdict};

    const LIMIT: usize = 20;
    let mut lines: Vec<String> = Vec::new();
    for item in &report.items {
        let line = match &item.verdict {
            EntryVerdict::Scanned(AmsiOutcome::Clean { .. }) => continue,
            EntryVerdict::Scanned(AmsiOutcome::Threat { description, .. }) => {
                format!("发现威胁 · {}：{description}", item.name)
            }
            EntryVerdict::Scanned(AmsiOutcome::Unavailable { reason }) => {
                format!("不可用 · {}：{reason}", item.name)
            }
            EntryVerdict::Skipped(reason) => format!("跳过 · {}：{reason}", item.name),
        };
        lines.push(line);
    }
    if lines.len() > LIMIT {
        let rest = lines.len() - LIMIT;
        lines.truncate(LIMIT);
        lines.push(format!("……其余 {rest} 项从略"));
    }
    let details = if lines.is_empty() {
        "每个文件条目都已送检且未命中。".to_owned()
    } else {
        lines.join("\n")
    };
    let title = if report.threats() > 0 {
        format!("逐项扫描：发现威胁（{} 项）", report.threats())
    } else if report.unavailable() > 0 {
        format!("逐项扫描：不可用（{} 项）", report.unavailable())
    } else if report.is_complete() {
        "逐项扫描：未检出".to_owned()
    } else {
        // 有跳过项：既不能说「未检出」，也不能说「发现威胁」。
        format!("逐项扫描：未完整（{} 项未送检）", report.skipped())
    };
    let caution = if report.threats() > 0 {
        "NewZip 不会删除、隔离或执行任何内容，请自行决定处置。"
    } else if report.is_complete() {
        "这不代表文件可信；判定来自系统防护软件，与完整性校验互不背书。"
    } else {
        "有条目未送检，不能据此认为整包干净。"
    };
    (
        title,
        format!("{shown}\n\n{}\n\n{details}\n\n{caution}", report.summary()),
    )
}

/// 修复报告的逐项摘要（最多 12 行，其余合并为一条"从略"），供结果弹窗显示。
/// 只包含条目名与原因文本，不包含密码或源文件内容。
fn repair_details(report: &newzip::RepairReport) -> String {
    const LIMIT: usize = 12;
    let mut lines: Vec<String> = report
        .corrupted
        .iter()
        .map(|(name, reason)| format!("损坏 · {name}：{reason}"))
        .chain(
            report
                .unverifiable
                .iter()
                .map(|(name, reason)| format!("无法确认 · {name}：{reason}")),
        )
        .collect();
    if lines.len() > LIMIT {
        let rest = lines.len() - LIMIT;
        lines.truncate(LIMIT);
        lines.push(format!("……其余 {rest} 项从略"));
    }
    if lines.is_empty() {
        "全部条目均已恢复".to_owned()
    } else {
        lines.join("\n")
    }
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

const MAX_EDIT_BYTES: u64 = 2 * 1024 * 1024;

/// 带变动保护与临时文件保留的写回：后台先校验原包，再备份、改包并重读。
///
/// `temp` 随闭包移入后台任务：只有全部步骤成功才释放；任何失败都调用 `keep()` 保留
/// 临时目录，并把路径附在错误消息里，用户仍可手工取回编辑内容。
fn start_guarded_change<F>(
    app: &mut App,
    ctx: &egui::Context,
    archive: PathBuf,
    change: newzip::edit::Change,
    label: &'static str,
    temp: tempfile::TempDir,
    verify: F,
) where
    F: FnOnce(&Path) -> Result<(), String> + Send + 'static,
{
    let expected = app.files.clone();
    let task = format!("正在{label}");
    app.spawn(ctx, &task, move || {
        let written = (|| {
            verify(&archive)?;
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
        })();

        match written {
            Ok(message) => Ok(message),
            Err(error) => Err(format!(
                "{error}；临时文件已保留在 {}",
                temp.keep().display()
            )),
        }
    });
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

/// 本次修改是否需要先展示备份位置提示：用户没关提示，且本次运行还没提示过。
fn needs_backup_notice(options: &crate::options::Options, shown: bool) -> bool {
    options.backup_prompt && !shown
}

/// 应用「不再提示」：先写盘、写成功才改内存。
///
/// 写盘失败时内存保持提示开启，调用方把错误显示在提示框里，绝不出现
/// 「这一轮不再提示、下次启动又提示」的半吊子状态。`save` 由调用方传入，
/// 生产代码用 [`crate::options::Options::save`]，测试可以验证失败分支而不写真实文件。
fn persist_backup_prompt_off(
    options: &mut crate::options::Options,
    save: impl FnOnce(&crate::options::Options) -> Result<(), String>,
) -> Result<(), String> {
    let mut updated = options.clone();
    updated.backup_prompt = false;
    save(&updated)?;
    *options = updated;
    Ok(())
}

impl App {
    /// 包内编辑的统一入口：首次修改前先展示一次 `.bak` 位置提示。
    ///
    /// `options.backup_prompt` 关闭、或本次运行已经提示过时直接写回；
    /// 否则只登记等待确认的 [`BackupNotice`]，确认后由
    /// [`App::backup_notice_ui`] 继续调用 [`start_change`]。
    /// 取消时绝不写盘、不改包，状态栏说明「未做任何修改」。
    fn begin_change(
        &mut self,
        ctx: &egui::Context,
        archive: PathBuf,
        change: newzip::edit::Change,
        label: &'static str,
    ) {
        if needs_backup_notice(&self.options, self.extra.prompt.notice_shown) {
            let backup = unique_backup(&archive);
            self.extra.prompt.notice = Some(BackupNotice {
                archive,
                backup,
                label,
                never: false,
                error: None,
                resume: Resume::Plain(change),
            });
            return;
        }
        start_change(self, ctx, archive, change, label);
    }

    /// 带外部编辑临时目录与指纹校验的写回：与 [`App::begin_change`] 共用提示，
    /// 取消时临时目录照常删除（调用方已把内容交回会话）。
    fn begin_guarded_change(
        &mut self,
        ctx: &egui::Context,
        archive: PathBuf,
        change: newzip::edit::Change,
        label: &'static str,
        temp: tempfile::TempDir,
        verify: impl FnOnce(&Path) -> Result<(), String> + Send + 'static,
    ) {
        let verify: VerifyFn = Box::new(verify);
        if needs_backup_notice(&self.options, self.extra.prompt.notice_shown) {
            let backup = unique_backup(&archive);
            self.extra.prompt.notice = Some(BackupNotice {
                archive,
                backup,
                label,
                never: false,
                error: None,
                resume: Resume::Guarded {
                    change,
                    temp,
                    verify,
                },
            });
            return;
        }
        start_guarded_change(self, ctx, archive, change, label, temp, verify);
    }

    /// 绘制「即将修改压缩包」的备份位置提示；确认后继续写回。
    ///
    /// 取消时普通包内编辑什么都不做；外部编辑写回则保留临时目录并报出路径，
    /// 绝不静默丢掉用户刚改好的内容。
    fn backup_notice_ui(&mut self, ctx: &eframe::egui::Context) {
        let Some(mut notice) = self.extra.prompt.notice.take() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = false;

        egui::Modal::new(egui::Id::new("newzip_backup_notice")).show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.set_max_width(560.0);
            ui.label(
                RichText::new(format!("即将{}", notice.label))
                    .size(17.0)
                    .strong()
                    .color(NAVY),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "修改前会先把原压缩包完整复制成同目录下的备份文件；\
                     修改失败时原包保持不变，备份可用于手工找回。",
                )
                .size(13.0)
                .color(MUTED),
            );
            ui.add_space(6.0);
            ui.label(RichText::new("备份位置").size(13.0).color(NAVY));
            ui.label(
                RichText::new(notice.backup.display().to_string())
                    .size(12.5)
                    .color(MUTED),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("备份文件已存在时会自动改用带序号的名称，不会覆盖已有文件。")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(8.0);
            ui.checkbox(&mut notice.never, "不再提示备份位置");
            if let Some(error) = &notice.error {
                ui.colored_label(
                    super::ERROR,
                    format!("「不再提示」未能保存（{error}）；本次仍会继续。"),
                );
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    cancel = true;
                }
                let button = egui::Button::new(RichText::new("继续并备份").color(WHITE))
                    .fill(BLUE)
                    .corner_radius(egui::CornerRadius::same(6))
                    .min_size(Vec2::new(96.0, 30.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(button).clicked() {
                        confirm = true;
                    }
                });
            });
        });

        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            confirm = true;
        }

        if cancel {
            // 外部编辑的临时目录里放着用户刚改好的内容：取消写回时保留，
            // 只报出路径，绝不静默删掉；普通包内编辑没有临时内容可留。
            match notice.resume {
                Resume::Guarded { temp, .. } => note(
                    self,
                    format!(
                        "已取消修改，原压缩包未改动；编辑内容仍在 {}",
                        temp.keep().display()
                    ),
                ),
                Resume::Plain(_) => note(self, "已取消修改，原压缩包未改动"),
            }
            return;
        }
        if !confirm {
            self.extra.prompt.notice = Some(notice);
            return;
        }

        if notice.never && self.options.backup_prompt {
            // 先写盘再继续；写不进去只提示，绝不因此拦下用户已经确认的修改。
            if let Err(error) =
                persist_backup_prompt_off(&mut self.options, |options| options.save())
            {
                self.extra.prompt.notice = Some(BackupNotice {
                    error: Some(error),
                    never: false,
                    ..notice
                });
                return;
            }
        }
        self.extra.prompt.notice_shown = true;

        let BackupNotice {
            archive,
            label,
            resume,
            ..
        } = notice;
        match resume {
            Resume::Plain(change) => start_change(self, ctx, archive, change, label),
            Resume::Guarded {
                change,
                temp,
                verify,
            } => start_guarded_change(self, ctx, archive, change, label, temp, verify),
        }
    }
}

/// 逐条报告包的条目是否只读（加密条目本身，以及包含加密后代的目录）。
///
/// 只读中央目录，不解压、不需要密码。读取失败返回 `None`，调用方必须按
/// 「无法确认」处理：至少整包拒绝，绝不因为检查失败就放行。
fn read_only_entries(archive: &Path) -> Option<Vec<bool>> {
    let flags = newzip::zip_encryption_flags(archive).ok()?;
    let files = newzip::list(archive).ok()?;
    Some(newzip::edit::read_only_entries(&files, &flags))
}

/// 按索引取出只读标记；检查失败一律返回 `true`（不可写）。
fn is_read_only(archive: &Path, index: usize) -> bool {
    match read_only_entries(archive) {
        Some(flags) => flags.get(index).copied().unwrap_or(true),
        None => true,
    }
}

const READ_ONLY_ENTRY: &str = "所选条目已加密，加密条目只读；请选择未加密的条目，或先解除加密";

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
    // 设置中心是独立窗口：入口只做打开，草稿由 settings 模块自己维护。
    super::settings::open(app);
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
    use crate::NestedLayer;
    use newzip::amsi::{AmsiOutcome, EntryScanItem, EntryScanReport, EntryVerdict};

    fn clean_item(name: &str, size: u64) -> EntryScanItem {
        EntryScanItem {
            name: name.to_owned(),
            size,
            verdict: EntryVerdict::Scanned(AmsiOutcome::Clean {
                scanned_bytes: size,
            }),
        }
    }

    /// 逐项扫描结果框：只要有一条发现威胁，标题必须直说，不能被「未检出」盖过。
    #[test]
    fn entry_scan_dialog_never_calls_a_threat_clean() {
        let report = EntryScanReport {
            items: vec![
                clean_item("a.txt", 3),
                EntryScanItem {
                    name: "evil.exe".to_owned(),
                    size: 9,
                    verdict: EntryVerdict::Scanned(AmsiOutcome::Threat {
                        description: "防护软件判定为恶意（AMSI_RESULT 0x8000）".to_owned(),
                        offset: 0,
                    }),
                },
            ],
            directories: 0,
            scanned_bytes: 12,
            stop_reason: None,
        };
        let (title, body) = entry_scan_dialog("demo.zip", &report);
        assert!(title.contains("发现威胁"), "{title}");
        assert!(title.contains('1'), "标题要给出威胁数量: {title}");
        assert!(body.contains("evil.exe"), "正文要指出具体条目: {body}");
        assert!(body.contains("请自行决定处置"), "{body}");
        assert!(!body.contains("a.txt"), "未检出的条目不必再列: {body}");
    }

    /// 有跳过项但没有威胁时，标题只能是「未完整」，绝不能是「未检出」。
    #[test]
    fn entry_scan_dialog_marks_incomplete_scans() {
        let report = EntryScanReport {
            items: vec![
                clean_item("ok.txt", 3),
                EntryScanItem {
                    name: "locked.txt".to_owned(),
                    size: 64,
                    verdict: EntryVerdict::Skipped("无法解出：条目已加密".to_owned()),
                },
            ],
            directories: 1,
            scanned_bytes: 3,
            stop_reason: None,
        };
        let (title, body) = entry_scan_dialog("demo.zip", &report);
        assert!(title.contains("未完整"), "{title}");
        assert!(!title.contains("未检出"), "有跳过项时不得说未检出: {title}");
        assert!(body.contains("locked.txt"), "{body}");
        assert!(body.contains("不能据此认为整包干净"), "{body}");
    }

    /// 全部送检且未命中才允许「未检出」。
    #[test]
    fn entry_scan_dialog_reports_a_complete_clean_scan() {
        let report = EntryScanReport {
            items: vec![clean_item("ok.txt", 3)],
            directories: 0,
            scanned_bytes: 3,
            stop_reason: None,
        };
        let (title, body) = entry_scan_dialog("demo.zip", &report);
        assert_eq!(title, "逐项扫描：未检出");
        assert!(body.contains("这不代表文件可信"), "{body}");
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn backup_notice_gate_shows_once_and_honours_the_setting() {
        let mut options = crate::options::Options::default();
        assert!(options.backup_prompt, "默认必须提示一次");
        assert!(needs_backup_notice(&options, false));
        assert!(
            !needs_backup_notice(&options, true),
            "同一次运行最多提示一次"
        );
        options.backup_prompt = false;
        assert!(
            !needs_backup_notice(&options, false),
            "用户关掉提示后不再打扰，备份照旧执行"
        );
    }

    #[test]
    fn unchecking_the_notice_persists_only_after_a_successful_save() {
        let mut options = crate::options::Options::default();
        // 写盘失败：内存保持提示开启，绝不出现「这轮关了、下次又开」的状态。
        let error = persist_backup_prompt_off(&mut options, |_| Err("磁盘只读".to_owned()));
        assert_eq!(error, Err("磁盘只读".to_owned()));
        assert!(options.backup_prompt);

        // 写盘成功才同步内存，并且保存的正是「提示关闭」的那份设置。
        let mut saved = None;
        persist_backup_prompt_off(&mut options, |candidate| {
            saved = Some(candidate.clone());
            Ok(())
        })
        .unwrap();
        assert!(!options.backup_prompt);
        assert_eq!(saved.map(|value| value.backup_prompt), Some(false));
    }

    /// 备份位置提示：确认后真的先备份再改包，取消则原包一字不动。
    #[test]
    fn backup_notice_confirms_before_touching_the_archive() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("示例.zip");
        let input = temp.path().join("a.txt");
        std::fs::write(&input, b"original").unwrap();
        newzip::create(&archive, &input).unwrap();
        let before = std::fs::read(&archive).unwrap();

        let mut app = App::headless();
        app.archive = Some(archive.clone());
        app.files = newzip::list(&archive).unwrap();
        let ctx = egui::Context::default();

        app.begin_change(
            &ctx,
            archive.clone(),
            newzip::edit::Change::Mkdir("新目录".to_owned()),
            "新建文件夹",
        );
        let notice = app.extra.prompt.notice.as_ref().expect("必须先弹提示");
        assert_eq!(notice.backup, temp.path().join("示例.zip.bak"));
        assert!(!notice.never, "「不再提示」默认不勾选，绝不替用户决定");
        assert_eq!(
            std::fs::read(&archive).unwrap(),
            before,
            "提示期间不得改动原包"
        );

        // Esc 取消：不写包、不写备份，状态栏说明原包未改动。
        let _ = ctx.run(escape_input(), |ctx| app.backup_notice_ui(ctx));
        assert!(app.extra.prompt.notice.is_none());
        assert!(!app.busy, "取消后不得启动写回任务");
        assert!(app.status.contains("未改动"), "{}", app.status);
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert!(!temp.path().join("示例.zip.bak").exists());

        // 再次发起并回车确认：先备份、再改包，最后刷新列表。
        app.begin_change(
            &ctx,
            archive.clone(),
            newzip::edit::Change::Mkdir("新目录".to_owned()),
            "新建文件夹",
        );
        let _ = ctx.run(enter_input(), |ctx| app.backup_notice_ui(ctx));
        assert!(app.busy, "确认后必须启动后台写回");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.busy && std::time::Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!app.busy, "写回任务必须结束");
        assert_eq!(
            std::fs::read(temp.path().join("示例.zip.bak")).unwrap(),
            before,
            "备份必须逐字节等于修改前的原包"
        );
        assert!(
            app.files
                .iter()
                .any(|entry| entry.name.starts_with("新目录")),
            "确认后必须真的写入新条目：{:?}",
            app.files
                .iter()
                .map(|entry| &entry.name)
                .collect::<Vec<_>>()
        );
        assert!(app.extra.prompt.notice_shown, "同一轮运行不再重复提示");
    }

    /// 验收要点：模拟程序在改包途中中断，能从备份位置找回原件。
    #[test]
    fn interrupted_edit_is_recoverable_from_the_backup_location() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("资料.zip");
        let input = temp.path().join("原件.txt");
        std::fs::write(&input, "原始内容").unwrap();
        newzip::create(&archive, &input).unwrap();
        let before = std::fs::read(&archive).unwrap();
        let before_names = newzip::list(&archive).unwrap();

        // 备份先行：这正是 `start_change` 在改包之前做的那一步。
        let backup = backup_archive(&archive).unwrap();
        assert_eq!(backup, temp.path().join("资料.zip.bak"));

        // 模拟中断：写回只落了一半，原包已损坏。
        std::fs::write(&archive, b"PK\x03\x04half-written").unwrap();
        assert!(newzip::list(&archive).is_err(), "中断后的原包应不可读");

        // 备份位置仍能读出原件：内容与条目名逐项一致。
        let recovered = newzip::list(&backup).unwrap();
        assert_eq!(
            recovered
                .iter()
                .map(|entry| &entry.name)
                .collect::<Vec<_>>(),
            before_names
                .iter()
                .map(|entry| &entry.name)
                .collect::<Vec<_>>()
        );
        assert_eq!(std::fs::read(&backup).unwrap(), before);
        let index = recovered
            .iter()
            .position(|entry| entry.name == "原件.txt")
            .expect("备份里必须有原条目");
        assert_eq!(
            newzip::read_entry(&backup, index, None, 1 << 20).unwrap(),
            "原始内容".as_bytes()
        );
    }

    /// 只携带一个按键事件的 `RawInput`，用于驱动提示框的 Esc / Enter。
    fn key_input(key: egui::Key) -> egui::RawInput {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 600.0),
            )),
            ..Default::default()
        };
        raw.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        raw
    }

    fn escape_input() -> egui::RawInput {
        key_input(egui::Key::Escape)
    }

    fn enter_input() -> egui::RawInput {
        key_input(egui::Key::Enter)
    }

    /// 只读预检：混合包里能改未加密条目，动到加密条目在弹确认框/启动任务前就被拒绝。
    #[test]
    fn encrypted_entries_are_blocked_before_any_task_starts() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("混合.zip");
        let file = std::fs::File::create(&archive).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        use std::io::Write as _;
        let secret = zip::write::SimpleFileOptions::default()
            .with_aes_encryption(zip::AesMode::Aes256, "pw");
        writer.start_file("secret.txt", secret).unwrap();
        writer.write_all(b"hidden").unwrap();
        writer
            .start_file("plain.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"visible").unwrap();
        writer.finish().unwrap();

        let mut app = App::headless();
        // 关掉备份提示，确保结论来自只读预检而不是提示框。
        app.options.backup_prompt = false;
        app.archive = Some(archive.clone());
        app.files = newzip::list(&archive).unwrap();
        let secret = app
            .files
            .iter()
            .position(|entry| entry.name == "secret.txt")
            .unwrap();
        let plain = app
            .files
            .iter()
            .position(|entry| entry.name == "plain.txt")
            .unwrap();
        let ctx = egui::Context::default();

        // 删除加密条目：确认框都不会弹出，任务也不会启动。
        let before = std::fs::read(&archive).unwrap();
        app.extra.prompt.open(Dialog::plain(
            "删除条目",
            "确认".to_owned(),
            Kind::Delete {
                indices: vec![secret],
            },
            "删除",
        ));
        let dialog = app.extra.prompt.dialog.take().unwrap();
        let message = guard_read_only(&app.files, &dialog, &archive).unwrap_err();
        assert!(message.contains("加密条目只读"), "{message}");
        assert!(!app.busy);
        assert_eq!(std::fs::read(&archive).unwrap(), before);

        // 改名含加密条目的子树同样被拒绝。
        let dialog = Dialog::input(
            "重命名",
            "确认".to_owned(),
            Kind::Rename {
                from: "secret.txt".to_owned(),
            },
            "新名称",
            "moved.txt".to_owned(),
            false,
            "重命名",
        );
        let message = guard_read_only(&app.files, &dialog, &archive).unwrap_err();
        assert!(message.contains("加密条目只读"), "{message}");

        // 未加密条目照常通过预检，并真的写入成功。
        let dialog = Dialog::plain(
            "删除条目",
            "确认".to_owned(),
            Kind::Delete {
                indices: vec![plain],
            },
            "删除",
        );
        assert_eq!(guard_read_only(&app.files, &dialog, &archive), Ok(()));
        app.begin_change(
            &ctx,
            archive.clone(),
            newzip::edit::Change::Delete(vec![plain]),
            "删除条目",
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.busy && std::time::Instant::now() < deadline {
            app.poll(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!app.busy, "写回任务必须结束");
        assert_eq!(
            app.files
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["secret.txt"],
            "只应删除未加密条目：{:?}",
            app.status
        );
        // 加密条目仍能用原口令读出。
        let index = app
            .files
            .iter()
            .position(|entry| entry.name == "secret.txt")
            .unwrap();
        assert_eq!(
            newzip::read_entry(&archive, index, Some("pw"), 1 << 20).unwrap(),
            b"hidden"
        );
    }

    #[test]
    fn merge_archive_requires_a_loaded_archive_and_default_codepage() {
        let path = Path::new("D:/下载/资料.zip");
        assert_eq!(merge_archive(Some(path), 0).unwrap(), path.to_path_buf());
        assert!(merge_archive(None, 0).is_err());
        assert!(merge_archive(Some(path), 936).is_err());
    }

    #[test]
    fn smart_route_confirms_missing_and_merges_into_real_directory() {
        let missing = SmartTarget {
            exists: false,
            is_dir: false,
            is_reparse: false,
        };
        assert_eq!(smart_route(missing).unwrap(), SmartRoute::Confirm);

        let dir = SmartTarget {
            exists: true,
            is_dir: true,
            is_reparse: false,
        };
        assert_eq!(smart_route(dir).unwrap(), SmartRoute::Merge);
    }

    #[test]
    fn smart_route_rejects_same_name_file_and_reparse_points() {
        let file = SmartTarget {
            exists: true,
            is_dir: false,
            is_reparse: false,
        };
        assert!(smart_route(file).is_err());

        let link_dir = SmartTarget {
            exists: true,
            is_dir: true,
            is_reparse: true,
        };
        assert!(smart_route(link_dir).is_err());

        let link_file = SmartTarget {
            exists: true,
            is_dir: false,
            is_reparse: true,
        };
        assert!(smart_route(link_file).is_err());
    }

    #[test]
    fn smart_option_gates_only_the_smart_entry() {
        let mut options = crate::options::Options::default();
        assert!(options.smart, "智能解压默认开启");
        assert_eq!(smart_allowed(&options), Ok(()));

        options.smart = false;
        let error = smart_allowed(&options).unwrap_err();
        assert!(error.contains("智能解压"), "{error}");
        assert!(error.contains("解压全部"), "必须提示改用普通解压：{error}");
    }

    #[test]
    fn smart_target_reports_missing_destination_without_creating_it() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("尚未创建");
        let target = smart_target(&dest).unwrap();
        assert!(!target.exists);
        assert!(!dest.exists(), "检查目标不得创建目录");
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

    #[test]
    fn settings_action_opens_the_center_without_touching_the_package() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        assert!(!app.settings.is_open());

        app.dispatch(&ctx, "settings");
        assert!(app.settings.is_open(), "「设置」必须打开设置中心窗口");
        assert!(
            !app.extra.prompt.active(),
            "设置不再是 actions 的确认对话框"
        );
        assert!(app.blocked(), "设置中心打开时其它操作不可用");
        assert_eq!(app.options, crate::options::Options::default());
        assert!(!app.error, "{}", app.status);
    }

    #[test]
    fn quit_action_bypasses_minimize_on_close() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.options.minimize_on_close = true;
        assert!(!app.quitting);
        app.dispatch(&ctx, "quit");
        assert!(app.quitting, "明确退出时必须真退出，而不是最小化到托盘");
    }

    #[test]
    fn convert_menu_is_disabled_for_plain_zip_and_nested_layers() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("示例.zip");
        // 只写 ZIP 本地头签名：`convertible_source` 只看文件头，走拒绝分支，
        // 不会弹出任何原生保存对话框（测试进程里不能有交互对话框）。
        std::fs::write(&archive, b"PK\x03\x04payload").unwrap();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.archive = Some(archive.clone());

        // 普通 ZIP 不需要转换：说明里必须指出「已经是普通 ZIP」。
        app.dispatch(&ctx, "convert");
        assert!(app.error, "{}", app.status);
        assert!(app.status.contains("已经是普通 ZIP"), "{}", app.status);
        assert!(app.extra.prompt.dialog.is_none(), "拒绝时不得弹确认框");

        // 嵌套层（临时副本路径）同样拒绝，避免把临时文件当成用户源包。
        app.error = false;
        app.archive = None;
        app.nested_stack.push(NestedLayer::new(
            archive.clone(),
            &[Entry {
                name: "a.txt".to_owned(),
                size: 1,
                compressed_size: 1,
                method: "Stored".to_owned(),
                is_dir: false,
            }],
        ));
        app.archive = Some(archive);
        app.dispatch(&ctx, "convert");
        assert!(app.error, "{}", app.status);
        assert!(app.status.contains("嵌套层"), "{}", app.status);
    }

    #[test]
    fn convert_default_name_and_extension_are_safe() {
        assert_eq!(
            with_zip_ext(PathBuf::from("C:/x/示例")),
            PathBuf::from("C:/x/示例.zip")
        );
        assert_eq!(
            with_zip_ext(PathBuf::from("C:/x/示例.ZIP")),
            PathBuf::from("C:/x/示例.ZIP"),
            "已有 .zip 后缀不再叠加"
        );
    }

    #[test]
    fn repair_details_summarizes_and_truncates() {
        let clean = newzip::RepairReport {
            recovered: vec!["a.txt".to_owned()],
            ..Default::default()
        };
        assert_eq!(repair_details(&clean), "全部条目均已恢复");

        let report = newzip::RepairReport {
            corrupted: (0..8)
                .map(|i| (format!("坏{i}.txt"), format!("原因 {i}")))
                .collect(),
            unverifiable: (0..8)
                .map(|i| (format!("密{i}.txt"), "条目已加密，未提供密码".to_owned()))
                .collect(),
            ..Default::default()
        };
        let text = repair_details(&report);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 13, "12 行明细 + 1 行从略：{text}");
        assert!(lines[0].starts_with("损坏 · 坏0.txt"), "{text}");
        assert_eq!(lines[7], "损坏 · 坏7.txt：原因 7");
        assert!(lines[8].starts_with("无法确认 · 密0.txt"), "{text}");
        assert_eq!(lines[12], "……其余 4 项从略");
        // 结果文本只含条目名与原因，不含任何密码内容。
        assert!(!text.contains("密码内容"), "{text}");
    }
}
