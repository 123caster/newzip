//! 独立的其他格式压缩对话框。
//!
//! 本模块只负责 ZIP / 7Z / TAR / GZIP / BZIP2 / XZ 的界面与后台调用，不修改
//! 主入口的快捷键或其它模块。真正压缩时使用 NewZip 同目录的 `7z.exe` 和
//! `7z.dll`：后台线程直接 `Command::new`，不经过 shell，Windows 下不创建控制台
//! 窗口；未设置密码时 stdin 为 null，设置密码时 stdin 为管道（只喂密码，随后
//! 关闭），并关闭 7z 的通配符解析。
//!
//! 安全约束：
//! * 输入全部规范化为绝对路径，并拒绝链接、重解析点以及目录树中的同类对象。
//! * 只把文件/文件夹的顶层名称交给 7z，避免把用户的绝对目录结构写进压缩包。
//! * 拒绝同名顶层输入，也拒绝输出位于任何输入目录树内。
//! * 输出先写进目标父目录中的临时子目录，自测通过后才以不覆盖方式落位。
//! * 仅 7Z 可选启用密码；命令行只出现裸 `-p`（不含值），真实密码通过
//!   piped stdin 写入：创建时写两行相同密码（输入 + 确认），自测时写一行。
//! * 密码使用 [`SecretString`] 包装，`Debug` 仅输出占位；不会写入命令行、日志、
//!   文件或环境变量；字节数受 [`MAX_PASSWORD_BYTES`] 限制，拒绝换行和 NUL。
//! * 需要加密 ZIP 时使用主界面的新建 ZIP 功能。
//!
//! 输入区：
//! * 复用共享的 `crate::input_picker`：计数、继续添加、滚动列表和逐项移除都由组件
//!   负责；组件回报列表是否变化，本模块据此重算预填的保存位置。
//!
//! 与设置中心（`crate::options::Options`）的对接方式：
//! * 菜单「其他格式压缩…」：主入口调用 `app.extra.advanced(&app.options)`，
//!   草稿按当前设置预填默认格式、压缩等级、固实、分卷大小、传统分卷与压缩后校验。
//! * **未指明格式的压缩入口**（首页「选择文件/选择文件夹」、Ctrl+N、拖入普通项目、
//!   资源管理器右键 `--pack`）：全局默认只有「ZIP + 标准等级 + 不分卷 + 不校验」时
//!   主入口沿用 [`crate::extras::uses_plain_zip_defaults`] 判定的主界面 ZIP 面板
//!   （可设 AES-256 密码）；其余默认值一律调用
//!   `app.extra.advanced_with(inputs, &app.options)`，由本模块按实际格式与参数建包，
//!   本批输入用现有 `add_inputs` 预填，保存位置照旧自动避让重名。
//! * 显式命令（如「新建 ZIP」「新建 7Z」「新建 TAR」）：主入口调用
//!   `app.extra.open_format(code, &app.options)`（可再加本批输入用
//!   `open_format_with`）；`code` 与 `options.format` 同义
//!   （0 ZIP / 1 7Z / 2 TAR / 3 GZIP / 4 BZIP2 / 5 XZ），未认识的编码回退 ZIP。
//!   显式命令只固定格式，其余参数仍取当前设置。
//! * 设置只在创建新草稿的那一刻读取；已打开的草稿、正在执行的任务和完成报告
//!   不受设置改动影响。草稿或报告尚未关闭时，重复的打开请求会被忽略，避免
//!   覆盖用户已经填写的输入。

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;
use zeroize::Zeroize as _;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Margin, RichText, ScrollArea, Stroke, Vec2,
};

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xA8, 0x95);
const PALE: Color32 = Color32::from_rgb(0xF4, 0xF8, 0xFF);
const ERROR: Color32 = Color32::from_rgb(0xC2, 0x4A, 0x35);
const ERROR_BG: Color32 = Color32::from_rgb(0xFD, 0xF2, 0xF3);
const WARN: Color32 = Color32::from_rgb(0xA8, 0x62, 0x00);
const WARN_BG: Color32 = Color32::from_rgb(0xFF, 0xF7, 0xE6);

/// 7z 分卷大小的上限（MiB）。
const MAX_SPLIT_MIB: u64 = 1_048_576;
/// 传统分卷单卷大小上限（MiB，严格小于 4 GiB）。
const MAX_CLASSIC_MIB: u64 = 4095;
/// 7z 进度轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(40);
/// 错误日志最多展示的字符数，避免界面被超长输出撑开。
const MAX_ERROR_CHARS: usize = 720;
/// 密码字节上限，防止超长输入撑满管道；与校验和界面提示共用。
const MAX_PASSWORD_BYTES: usize = 256;
/// 自动挑选保存名称时最多尝试的序号，避免病态目录下一直循环。
const MAX_NAME_ATTEMPTS: usize = 10_000;
/// `options.format` 的编码顺序：0 ZIP / 1 7Z / 2 TAR / 3 GZIP / 4 BZIP2 / 5 XZ。
const FORMAT_CODES: [Format; 6] = [
    Format::Zip,
    Format::SevenZ,
    Format::Tar,
    Format::Gzip,
    Format::Bzip2,
    Format::Xz,
];

type Outcome = Result<(String, Option<PathBuf>), String>;

/// 未指明格式的压缩入口是否可以沿用主界面 ZIP 面板（`jobs.pack`，含 AES-256 密码）：
/// 只有全局默认正好是「ZIP + 标准等级 + 不分卷 + 不校验」时才成立。
///
/// 这里的「标准」与 [`Level::from_code`] 一致：`compression_level` 落在 4..=6。
/// 其余任何默认值（7Z/TAR 等格式、快速或最大等级、分卷、传统分卷、压缩后校验）
/// 都改用 [`Extra::advanced_with`]，由本模块按实际格式与参数建包，绝不悄悄降级成
/// 普通 ZIP。纯函数，不读磁盘、不改任何设置。
pub(super) fn uses_plain_zip_defaults(options: &crate::options::Options) -> bool {
    options.format == 0
        && Level::from_code(options.compression_level) == Level::Standard
        && options.split_mib == 0
        && !options.verify_after
        && !options.classic_split
}

/// 密码的安全包装：`Debug` / `Display` 只输出占位；丢弃时归零内存。
///
/// 只能经由 [`SecretString::validate`] 从通过校验的明文构造。
/// 严禁将 `expose` 的内容放进日志、命令行、文件或环境变量。
struct SecretString(String);

impl SecretString {
    /// 校验密码草稿：非空、与确认一致、无 `\r`/`\n`/NUL、字节数受限。
    ///
    /// 校验失败不返回任何秘密内容。成功后调用方应清空输入框。
    fn validate(secret: &str, confirm: &str) -> Result<Self, String> {
        if secret.is_empty() {
            return Err("请输入密码，或取消勾选密码保护".to_owned());
        }
        if secret.len() > MAX_PASSWORD_BYTES {
            return Err(format!("密码不能超过 {MAX_PASSWORD_BYTES} 字节"));
        }
        if secret.contains(['\r', '\n', '\0']) {
            return Err("密码不能包含换行或空字节".to_owned());
        }
        if secret != confirm {
            return Err("两次输入的密码不一致".to_owned());
        }
        Ok(Self(secret.to_owned()))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // 归零堆缓冲，确保退出作用域后不残留明文。
        self.0.zeroize();
    }
}

/// 界面里的密码输入框：丢弃时清零，支持显隐切换。
#[derive(Default)]
struct SecretInput {
    text: String,
    visible: bool,
}

impl SecretInput {
    fn clear(&mut self) {
        self.text.zeroize();
    }
}

impl Drop for SecretInput {
    fn drop(&mut self) {
        self.clear();
    }
}

/// 7Z 密码选项：可选启用、需两次输入一致、可加密文件名。
#[derive(Default)]
struct PasswordDraft {
    enabled: bool,
    encrypt_names: bool,
    secret: SecretInput,
    confirm: SecretInput,
}

impl PasswordDraft {
    fn clear(&mut self) {
        self.secret.clear();
        self.confirm.clear();
        self.enabled = false;
        self.encrypt_names = false;
    }

    /// 只做校验、不消费输入框内容；用于在其它检查之前快速失败。
    fn check(&self) -> Result<(), String> {
        if self.enabled {
            SecretString::validate(&self.secret.text, &self.confirm.text)?;
        }
        Ok(())
    }

    /// 校验并取出密码；草稿里的输入随即被清零。
    fn take(&mut self) -> Result<Option<SecretString>, String> {
        if !self.enabled {
            self.clear();
            return Ok(None);
        }
        let password = SecretString::validate(&self.secret.text, &self.confirm.text);
        if password.is_ok() {
            self.clear();
        }
        password.map(Some)
    }

    fn show(&mut self, ui: &mut egui::Ui, allow_encrypt_names: bool) {
        let was_enabled = self.enabled;
        ui.checkbox(
            &mut self.enabled,
            RichText::new("使用密码保护（AES-256，可选）")
                .size(13.0)
                .color(NAVY),
        );
        if was_enabled && !self.enabled {
            self.clear();
        }
        if !self.enabled {
            return;
        }

        ui.add_space(4.0);
        let visible = self.secret.visible;
        ui.horizontal(|ui| {
            ui.label(RichText::new("密码").size(12.0).color(MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut self.secret.text)
                    .password(!visible)
                    .hint_text("输入密码")
                    .desired_width(240.0),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("确认").size(12.0).color(MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut self.confirm.text)
                    .password(!visible)
                    .hint_text("再次输入密码")
                    .desired_width(240.0),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut self.secret.visible,
                RichText::new("显示密码").size(12.0).color(MUTED),
            );
            if allow_encrypt_names {
                ui.checkbox(
                    &mut self.encrypt_names,
                    RichText::new("加密文件名（打开列表也需要密码）")
                        .size(12.0)
                        .color(MUTED),
                );
            }
        });
        note(
            ui,
            "密码仅通过 stdin 交给 7z，不出现在命令行或日志；创建时写两行相同密码（输入+确认），自测写一行。",
        );
    }
}

/// 已校验的密码配置，随 [`Plan`] 移入后台线程。
#[derive(Debug)]
struct PasswordSpec {
    secret: SecretString,
    encrypt_names: bool,
}

/// 其他格式压缩对话框的状态。默认关闭，可直接放进 GUI 的 `Default` 容器。
#[derive(Default)]
pub(super) struct Extra {
    /// 主入口自己绘制的确认/密码提示，本模块只读取其 `active` 状态。
    pub(super) prompt: super::actions::Prompt,
    open: bool,
    draft: Draft,
    worker: Option<Worker>,
    report: Option<Report>,
}

impl Drop for Extra {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::SeqCst);
        }
    }
}

impl Extra {
    pub(super) fn has_inputs(&self) -> bool {
        (self.open && !self.draft.inputs.is_empty())
            || self.worker.is_some()
            || self.report.is_some()
    }

    /// 是否有本模块的草稿、进度、结果，或主入口的提示框正在显示。
    pub(super) fn active(&self) -> bool {
        self.prompt.active() || self.open || self.worker.is_some() || self.report.is_some()
    }

    /// 是否接受新一批待压缩的输入（拖入或命令行打包）：
    /// 只有本模块的高级压缩草稿处于可编辑状态时才是真；提示框、后台进度或
    /// 完成报告期间一律拒绝，避免覆盖用户正在查看的内容。
    pub(super) fn accepts_pack_drop(&self) -> bool {
        !self.prompt.active() && self.open && self.worker.is_none() && self.report.is_none()
    }

    /// 把新一批输入并进当前草稿：单文件格式只留首个项目，其余去重追加。
    ///
    /// 只有可编辑的草稿才接受输入；列表真的变了才返回 `true`，此时按新输入
    /// 重算预填的保存位置，用户自己选过的路径保持不动。
    pub(super) fn append_pack_inputs(&mut self, paths: Vec<PathBuf>) -> bool {
        if !self.accepts_pack_drop() {
            return false;
        }
        let single = self.draft.format.single_only();
        let changed = crate::input_picker::append(
            &mut self.draft.inputs,
            paths,
            single,
            &mut self.draft.error,
        );
        if changed {
            prefill_destination(&mut self.draft);
        }
        changed
    }

    /// 从菜单“其他格式压缩…”打开新草稿：格式取设置中心的默认压缩格式，
    /// 等级 / 固实 / 分卷 / 校验等默认值同样来自当前 [`Options`](crate::options::Options)。
    ///
    /// 已有草稿、进度或报告时不重开，避免覆盖用户正在填写的内容。
    pub(super) fn advanced(&mut self, options: &crate::options::Options) {
        self.open_seed(None, options, Vec::new());
    }

    /// 未指明格式的压缩入口（首页压缩、Ctrl+N、普通拖入、右键 `--pack`）：
    /// 按全局默认格式与参数建草稿，并用现有 [`add_inputs`] 预填本批输入，
    /// 保存位置照旧自动避让重名。默认值正好是「ZIP + 标准 + 不分卷 + 不校验」时
    /// 主入口会改用主界面 ZIP 面板（见 [`uses_plain_zip_defaults`]），不会走到这里。
    pub(super) fn advanced_with(
        &mut self,
        inputs: Vec<PathBuf>,
        options: &crate::options::Options,
    ) {
        self.open_seed(None, options, inputs);
    }

    /// 显式命令入口（如「新建 7Z」「新建 TAR」）：只固定格式，其余参数取当前设置。
    ///
    /// `code` 与 `options.format` 同义（0 ZIP / 1 7Z / 2 TAR / 3 GZIP / 4 BZIP2 /
    /// 5 XZ）；未认识的编码回退 ZIP。主入口用法示例：
    ///
    /// ```ignore
    /// app.extra.open_format(1, &app.options); // 菜单「新建 7Z」
    /// ```
    ///
    /// 仅单测使用：生产路径统一走 [`Extra::open_format_with`]。
    #[cfg(test)]
    pub(super) fn open_format(&mut self, code: u32, options: &crate::options::Options) {
        self.open_seed(Some(Format::from_code(code)), options, Vec::new());
    }

    /// 显式命令 + 本批输入（如首页「新建 7Z」带上了刚选的文件）。
    pub(super) fn open_format_with(
        &mut self,
        code: u32,
        inputs: Vec<PathBuf>,
        options: &crate::options::Options,
    ) {
        self.open_seed(Some(Format::from_code(code)), options, inputs);
    }

    /// 共用入口：`format` 为 `Some` 时按显式命令固定，否则取默认格式。
    /// 设置只在创建草稿这一刻读取，已打开的草稿不随设置改动。
    fn open_seed(
        &mut self,
        format: Option<Format>,
        options: &crate::options::Options,
        inputs: Vec<PathBuf>,
    ) {
        if self.prompt.active() || self.open || self.worker.is_some() || self.report.is_some() {
            return;
        }
        self.draft = Draft::from_options(format, options);
        // 输入走与编辑器同一个入口：单文件格式只留首个项目，其余去重追加，
        // 并据此预填保存位置。
        add_inputs(&mut self.draft, inputs);
        self.open = true;
    }

    /// 每帧由主入口调用。完成报告被用户关闭时一次性返回结果：
    ///
    /// * `Ok((消息, 可自动打开的压缩包路径))`：仅 ZIP / 7Z 带路径。
    /// * `Err(消息)`：失败或用户取消了任务。
    pub(super) fn show(
        &mut self,
        ctx: &eframe::egui::Context,
    ) -> Option<Result<(String, Option<PathBuf>), String>> {
        self.poll(ctx);

        if self.worker.is_some() {
            self.show_progress(ctx);
            return None;
        }
        if self.report.is_some() {
            return self.show_report(ctx);
        }
        if self.open {
            self.show_editor(ctx);
        }
        None
    }

    fn start(&mut self, ctx: &egui::Context, plan: Plan) {
        if self.worker.is_some() {
            return;
        }

        let detail = plan.summary();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let wake = ctx.clone();

        self.open = false;
        self.report = None;
        self.draft = Draft::default();
        self.worker = Some(Worker {
            rx,
            cancel,
            stage: "准备中…".to_owned(),
            detail,
        });

        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute(&plan, &tx, &worker_cancel, &wake)
            }))
            .unwrap_or_else(|_| Err(JobError::Failed("后台压缩任务意外终止".to_owned())));

            let outcome = match result {
                Ok(done) => Ok(done),
                Err(JobError::Cancelled) => {
                    Err("已取消压缩，临时文件已清理，没有生成目标文件。".to_owned())
                }
                Err(JobError::Failed(message)) => Err(message),
            };
            let _ = tx.send(Event::Done(outcome));
            wake.request_repaint();
        });
        ctx.request_repaint();
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mut stage = None;
        let mut done = None;
        let mut disconnected = false;

        if let Some(worker) = self.worker.as_ref() {
            loop {
                match worker.rx.try_recv() {
                    Ok(Event::Stage(text)) => stage = Some(text),
                    Ok(Event::Done(outcome)) => {
                        done = Some(outcome);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        if let Some(text) = stage
            && let Some(worker) = self.worker.as_mut()
        {
            worker.stage = text;
        }

        if let Some(outcome) = done {
            self.worker = None;
            self.report = Some(Report { outcome });
            ctx.request_repaint();
        } else if disconnected && self.worker.is_some() {
            self.worker = None;
            self.report = Some(Report {
                outcome: Err("后台压缩任务意外结束，请重新尝试。".to_owned()),
            });
            ctx.request_repaint();
        }
    }

    fn show_editor(&mut self, ctx: &egui::Context) {
        let action = render_editor(ctx, &mut self.draft);
        match action {
            DraftAction::Keep => {}
            DraftAction::Close => {
                self.open = false;
                self.draft = Draft::default();
                ctx.request_repaint();
            }
            DraftAction::Start(plan) => self.start(ctx, plan),
        }
    }

    fn show_progress(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let stage = worker.stage.clone();
        let detail = worker.detail.clone();
        let mut cancel = false;

        modal(ctx, "newzip.extra.progress", 540.0, |ui| {
            heading(ui, "正在创建压缩包", "后台调用同目录的 7z.exe，请稍候");
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.add(
                    egui::Label::new(RichText::new(stage.as_str()).size(13.5).color(NAVY))
                        .truncate(),
                );
            });
            ui.add_space(8.0);
            text_row(ui, "任务", &detail, BLUE);
            ui.add_space(6.0);
            note(
                ui,
                "失败或取消时只会清理临时文件，绝不覆盖已有文件。取消会终止当前 7z 进程。",
            );

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if secondary(ui, "取消压缩", true).clicked() {
                    cancel = true;
                }
                note(ui, "取消后本次不会生成目标文件");
            });
        });

        if cancel && let Some(worker) = self.worker.as_mut() {
            worker.cancel.store(true, Ordering::SeqCst);
            worker.stage = "正在取消并清理临时文件…".to_owned();
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn show_report(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<Result<(String, Option<PathBuf>), String>> {
        let report = self.report.as_ref()?;
        let mut dismiss = false;

        modal(ctx, "newzip.extra.report", 600.0, |ui| {
            let (title, subtitle, message, color) = match &report.outcome {
                Ok((message, _)) => (
                    "压缩完成",
                    "请确认结果；文件已以不覆盖方式放置",
                    message.as_str(),
                    TEAL,
                ),
                Err(message) => ("压缩失败", "未生成目标文件", message.as_str(), ERROR),
            };

            heading(ui, title, subtitle);
            Frame::new()
                .fill(if color == TEAL { PALE } else { ERROR_BG })
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(message).size(12.5).color(NAVY)).wrap(),
                        );
                    });
                });

            if let Ok((_, Some(path))) = &report.outcome {
                ui.add_space(6.0);
                text_row(ui, "自动打开", &path.display().to_string(), BLUE);
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("按回车或 Esc 关闭").size(12.0).color(MUTED));
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, "完成", true).clicked() {
                        dismiss = true;
                    }
                    ui.label(RichText::new(title).size(12.0).color(color));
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

        if dismiss {
            self.report.take().map(|report| report.outcome)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 草稿与参数
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Format {
    #[default]
    Zip,
    SevenZ,
    Tar,
    Gzip,
    Bzip2,
    Xz,
}

impl Format {
    const ALL: [Self; 6] = FORMAT_CODES;

    /// 从 `options.format` 的编码映射到格式；未认识的编码回退 ZIP（模块默认）。
    fn from_code(code: u32) -> Self {
        FORMAT_CODES.get(code as usize).copied().unwrap_or_default()
    }

    fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::SevenZ => "7Z",
            Self::Tar => "TAR",
            Self::Gzip => "GZIP",
            Self::Bzip2 => "BZIP2",
            Self::Xz => "XZ",
        }
    }

    fn filter_name(self) -> &'static str {
        match self {
            Self::Zip => "ZIP 压缩包",
            Self::SevenZ => "7Z 压缩包",
            Self::Tar => "TAR 归档",
            Self::Gzip => "GZIP 文件",
            Self::Bzip2 => "BZIP2 文件",
            Self::Xz => "XZ 文件",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Tar => "tar",
            Self::Gzip => "gz",
            Self::Bzip2 => "bz2",
            Self::Xz => "xz",
        }
    }

    fn switch(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Tar => "tar",
            Self::Gzip => "gzip",
            Self::Bzip2 => "bzip2",
            Self::Xz => "xz",
        }
    }

    fn single_only(self) -> bool {
        matches!(self, Self::Gzip | Self::Bzip2 | Self::Xz)
    }

    fn supports_solid(self) -> bool {
        matches!(self, Self::SevenZ)
    }

    fn supports_split(self) -> bool {
        matches!(self, Self::SevenZ | Self::Zip)
    }

    fn supports_password(self) -> bool {
        matches!(self, Self::SevenZ)
    }

    /// ZIP 分卷（数字 `.zip.001 …` 与传统 `.z01 … .zip`）由原生库写入，
    /// 底层 `create_zip_split` / `create_zip_classic` 已接受 AES-256 密码；
    /// 不分卷的 ZIP 仍引导到主界面「新建 ZIP」。
    fn supports_zip_split_password(self) -> bool {
        matches!(self, Self::Zip)
    }

    fn auto_open(self) -> bool {
        matches!(self, Self::Zip | Self::SevenZ)
    }

    fn compression_level(self, level: Level) -> Option<u8> {
        if matches!(self, Self::Tar) {
            None
        } else {
            Some(level.mx())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Level {
    Fast,
    #[default]
    Standard,
    Maximum,
}

impl Level {
    const ALL: [Self; 3] = [Self::Fast, Self::Standard, Self::Maximum];

    /// `options.compression_level`：0–3 为快速，4–6 为标准，7 及以上为最大；
    /// 未支持的级别（如 TAR）在 `Format::compression_level` 中过滤，不强制映射。
    fn from_code(code: u32) -> Self {
        match code {
            0..=3 => Self::Fast,
            4..=6 => Self::Standard,
            _ => Self::Maximum,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Fast => "快速",
            Self::Standard => "标准",
            Self::Maximum => "最大",
        }
    }

    fn mx(self) -> u8 {
        match self {
            Self::Fast => 1,
            Self::Standard => 5,
            Self::Maximum => 9,
        }
    }

    /// 原生 ZIP 创建使用的 deflate 等级。默认档与库默认（flate2 等级 6）一致，
    /// 只有快速/最大档才显式传入。
    fn zip_level(self) -> Option<u32> {
        match self {
            Self::Fast => Some(1),
            Self::Standard => None,
            Self::Maximum => Some(9),
        }
    }
}

struct Draft {
    inputs: Vec<PathBuf>,
    format: Format,
    level: Level,
    solid: bool,
    split: String,
    /// ZIP 专用：勾选后分卷使用传统 `.z01 … .zip` 布局，否则为数字 `.zip.001 …`。
    classic: bool,
    /// 压缩完成后是否立即自测产物；默认由设置中心给出，用户可逐次改。
    verify: bool,
    password: PasswordDraft,
    destination: Option<PathBuf>,
    /// 保存位置是否还是自动预填的值；用户另行选择后为 `false`，预填提示随之消失。
    prefilled: bool,
    /// 是否展开低频选项（分卷、固实、密码）；默认折叠，只有默认值本身用到时才展开。
    more: bool,
    error: Option<String>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            format: Format::default(),
            level: Level::default(),
            // 7z 默认固实；用户取消勾选时显式传 -ms=off。
            solid: true,
            split: String::new(),
            classic: false,
            verify: true,
            password: PasswordDraft::default(),
            destination: None,
            prefilled: false,
            more: false,
            error: None,
        }
    }
}

impl Draft {
    /// 按设置中心当前偏好初始化草稿；`format` 为 `None` 时取全局默认格式。
    ///
    /// 只读取，不保存：用户在草稿里改的参数仅本次有效。分卷大小沿用
    /// `options.split_mib`（0 = 不分卷）；传统分卷与压缩后校验分别取自
    /// `options.classic_split` / `options.verify_after`。
    fn from_options(format: Option<Format>, options: &crate::options::Options) -> Self {
        let split = if options.split_mib == 0 {
            String::new()
        } else {
            options.split_mib.to_string()
        };
        Self {
            format: format.unwrap_or_else(|| Format::from_code(options.format)),
            level: Level::from_code(options.compression_level),
            // 固实默认值跟随设置；格式不支持时在准备计划时被忽略。
            solid: options.solid,
            // 默认已经用到分卷时才展开「更多选项」，否则低频项一律折叠。
            more: !split.is_empty(),
            split,
            classic: options.classic_split,
            verify: options.verify_after,
            ..Self::default()
        }
    }

    /// 关键参数一行摘要（格式、实际等级、分卷、校验、固实、是否加密）。
    ///
    /// 只用于界面展示，**绝不含密码本身**：加密状态只写"加密"。
    fn param_line(&self) -> String {
        let mut parts = vec![self.format.label().to_owned()];
        match self.format.compression_level(self.level) {
            Some(level) => parts.push(format!("{}等级 -mx={level}", self.level.label())),
            None => parts.push("仅打包（不压缩）".to_owned()),
        }
        if self.format.supports_solid() {
            parts.push(if self.solid { "固实" } else { "非固实" }.to_owned());
        }
        if self.format.supports_split() {
            let split = self.split.trim();
            if split.is_empty() {
                parts.push("不分卷".to_owned());
            } else if self.format == Format::Zip && self.classic {
                parts.push(format!("传统分卷 {split} MiB"));
            } else {
                parts.push(format!("分卷 {split} MiB"));
            }
        }
        parts.push(
            if self.verify {
                "压缩后校验"
            } else {
                "不校验"
            }
            .to_owned(),
        );
        let zip_split =
            self.format.supports_zip_split_password() && self.split_mib_parsed().is_some();
        if (self.format.supports_password() || zip_split) && self.password.enabled {
            parts.push("AES-256 加密".to_owned());
        }
        parts.join(" · ")
    }

    /// 当前格式的算法限制说明；没有限制时返回 `None`。纯展示，不改变任何参数。
    fn limitation(&self) -> Option<String> {
        match self.format {
            Format::Tar => Some("TAR 只打包、不压缩，等级不会改变结果大小。".to_owned()),
            Format::Gzip | Format::Bzip2 | Format::Xz => Some(format!(
                "{} 只压缩单个文件，不能选择文件夹，也不支持分卷与密码。",
                self.format.label()
            )),
            Format::Zip => Some(if self.uses_classic_split() {
                format!(
                    "ZIP 传统分卷由 NewZip 原生写入，整包须小于 4 GiB；单卷上限 {MAX_CLASSIC_MIB} MiB；可选用 AES-256 密码。"
                )
            } else if self.zip_split_password_allowed() {
                "ZIP 数字分卷由 NewZip 原生写入；可选用 AES-256 密码，密码只经内存传递，不写入命令行或日志。"
                    .to_owned()
            } else {
                "需要加密不分卷 ZIP 时请用主界面「新建 ZIP」的 AES-256 密码；ZIP 分卷可在此设置密码。"
                    .to_owned()
            }),
            Format::SevenZ => Some(
                "7Z 支持固实与可选 AES-256 密码；分卷会放入目标目录中新建的同名专用文件夹。"
                    .to_owned(),
            ),
        }
    }

    /// 是否显示「更多选项」里的低频内容：默认折叠；一旦在「更多选项」里勾上
    /// 密码保护，就始终显示，避免把已生效的加密设置藏起来。
    fn shows_more(&self) -> bool {
        self.more
            || (self.format.supports_password() && self.password.enabled)
            || (self.zip_split_password_allowed() && self.password.enabled)
    }

    /// 当前草稿是否为「ZIP 且已填写分卷大小」——只有这种组合允许在本对话框
    /// 收集密码；非分卷 ZIP 依旧由主界面「新建 ZIP」处理 AES-256。
    fn zip_split_password_allowed(&self) -> bool {
        self.format.supports_zip_split_password() && self.split_mib_parsed().is_some()
    }

    /// 解析分卷大小文本，只用于判断是否允许密码控件；语义与 `split_mib()`
    /// 保持一致，但不在这里报错。
    fn split_mib_parsed(&self) -> Option<u64> {
        if !self.format.supports_split() {
            return None;
        }
        let text = self.split.trim();
        if text.is_empty() {
            return None;
        }
        text.parse::<u64>().ok().filter(|value| *value > 0)
    }
}

impl Draft {
    fn prepare(&mut self) -> Result<Plan, String> {
        self.error = None;

        if self.inputs.is_empty() {
            return Err("请至少添加一个要压缩的文件或文件夹".to_owned());
        }
        if self.format.single_only() && self.inputs.len() != 1 {
            return Err(format!(
                "{} 只支持单个文件，请移除多余项目",
                self.format.label()
            ));
        }
        if self.format.supports_password() || self.zip_split_password_allowed() {
            self.password.check()?;
        } else {
            self.password.clear();
        }

        let requested = self
            .destination
            .clone()
            .ok_or_else(|| "请先选择压缩包的保存位置".to_owned())?;
        if !has_extension(&requested, self.format.extension()) {
            return Err(format!(
                "保存文件名必须以 .{} 结尾",
                self.format.extension()
            ));
        }
        let split_mib = self.split_mib()?;
        let inputs = canonical_inputs(&self.inputs)?;
        if self.format.single_only() && inputs.iter().any(|input| input.is_dir()) {
            return Err(format!(
                "{} 只能压缩单个文件，不能选择文件夹",
                self.format.label()
            ));
        }

        let destination = canonical_destination(&requested)?;
        if destination.exists() {
            return Err(format!("{} 已存在，未覆盖", destination.display()));
        }
        // 校验开关随草稿进入计划：默认值来自设置中心，用户可逐次改；
        // 原生 ZIP 分卷路径据此决定是否复核整组卷。
        let verify = self.verify;

        let volume_dir = if split_mib.is_some() {
            match self.format {
                Format::SevenZ => {
                    let dir = volume_directory(&destination)?;
                    if dir.exists() {
                        return Err(format!("分卷专用文件夹 {} 已存在，未覆盖", dir.display()));
                    }
                    Some(dir)
                }
                // ZIP 数字分卷直接写入目标所在目录，卷名以 <stem>.zip.001 起；
                // 不建专用文件夹，读取路径（other.rs）按同目录连续卷合并。
                Format::Zip => None,
                _ => None,
            }
        } else {
            None
        };

        for input in &inputs {
            if path_contains(input, &destination) {
                return Err(format!(
                    "保存位置 {} 位于输入 {} 内，请换到输入目录之外",
                    destination.display(),
                    input.display()
                ));
            }
            if let Some(dir) = &volume_dir
                && path_contains(input, dir)
            {
                return Err(format!(
                    "分卷文件夹 {} 位于输入 {} 内，请换到输入目录之外",
                    dir.display(),
                    input.display()
                ));
            }
        }

        // 放在最后取密码：前面的校验失败时密码仍留在输入框里，用户不必重打。
        let password = if self.format.supports_password() || self.zip_split_password_allowed() {
            let encrypt_names = self.password.encrypt_names && self.format.supports_password();
            self.password.take()?.map(|secret| PasswordSpec {
                secret,
                encrypt_names,
            })
        } else {
            self.password.clear();
            None
        };

        Ok(Plan {
            inputs,
            format: self.format,
            level: self.level,
            solid: self.solid && self.format.supports_solid(),
            split_mib,
            classic_split: self.uses_classic_split(),
            verify,
            password,
            destination,
            volume_dir,
        })
    }

    fn split_mib(&self) -> Result<Option<u64>, String> {
        if !self.format.supports_split() {
            return Ok(None);
        }
        let text = self.split.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("分卷大小必须是整数（MiB）".to_owned());
        }
        let value = text
            .parse::<u64>()
            .map_err(|_| "分卷大小超出范围".to_owned())?;
        // 传统分卷是 32 位布局：单卷必须明显小于 4 GiB，超出时引导改用数字分卷。
        let max = if self.uses_classic_split() {
            MAX_CLASSIC_MIB
        } else {
            MAX_SPLIT_MIB
        };
        if !(1..=max).contains(&value) {
            if self.uses_classic_split() && value > MAX_CLASSIC_MIB {
                return Err(format!(
                    "传统分卷单卷不能超过 {MAX_CLASSIC_MIB} MiB；更大的卷请取消勾选传统分卷"
                ));
            }
            return Err(format!("分卷大小应在 1 到 {max} MiB 之间"));
        }
        Ok(Some(value))
    }

    /// 本次草稿是否请求 ZIP 传统分卷（`.z01 … .zip`）布局。
    fn uses_classic_split(&self) -> bool {
        self.format == Format::Zip && self.classic && !self.split.trim().is_empty()
    }
}

#[derive(Debug)]
struct Plan {
    inputs: Vec<PathBuf>,
    format: Format,
    level: Level,
    solid: bool,
    split_mib: Option<u64>,
    /// ZIP 分卷使用传统 `.z01 … .zip` 布局（仅 ZIP 有意义）。
    classic_split: bool,
    /// 完成后是否立即自测压缩包；与 `options.verify_after` 对应，只影响本次任务。
    verify: bool,
    /// 仅 7Z 或 ZIP 分卷可设置；`Debug` 经 [`SecretString`] 脱敏。
    password: Option<PasswordSpec>,
    destination: PathBuf,
    volume_dir: Option<PathBuf>,
}

impl Plan {
    fn summary(&self) -> String {
        let split = match self.split_mib {
            Some(mib) if self.classic_split => format!(" · 传统分卷 {mib} MiB"),
            Some(mib) => format!(" · 分卷 {mib} MiB"),
            None => String::new(),
        };
        let verification = if self.verify { " · 校验" } else { "" };
        // 只记录“是否加密”，绝不写入密码本身。
        let encryption = match &self.password {
            Some(spec) if spec.encrypt_names => " · 加密（含文件名）",
            Some(_) => " · 加密",
            None => "",
        };
        format!(
            "{} 个项目 · {}{encryption}{split}{verification} → {}",
            self.inputs.len(),
            self.format.label(),
            user_path(&self.destination).display()
        )
    }
}

enum DraftAction {
    Keep,
    Close,
    Start(Plan),
}

struct Worker {
    rx: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    stage: String,
    detail: String,
}

struct Report {
    outcome: Outcome,
}

enum Event {
    Stage(String),
    Done(Outcome),
}

#[derive(Debug)]
enum JobError {
    Cancelled,
    Failed(String),
}

// ---------------------------------------------------------------------------
// 输入检查
// ---------------------------------------------------------------------------

fn canonical_inputs(raw: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut inputs = Vec::with_capacity(raw.len());
    let mut names = HashSet::with_capacity(raw.len());

    for path in raw {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("无法读取 {}：{error}", path.display()))?;
        reject_reparse(path, &metadata)?;

        let canonical = std::fs::canonicalize(path)
            .map_err(|error| format!("无法规范化路径 {}：{error}", path.display()))?;
        let metadata = std::fs::metadata(&canonical)
            .map_err(|error| format!("无法读取 {}：{error}", canonical.display()))?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(format!(
                "{} 不是普通文件或文件夹，已拒绝",
                canonical.display()
            ));
        }

        let name = canonical
            .file_name()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("不能选择磁盘根目录：{}", canonical.display()))?;
        let key = text_key(&name.to_string_lossy());
        if key.starts_with('@') {
            return Err(format!(
                "顶层名称不能以 @ 开头，避免被 7z 当作列表文件：{}",
                canonical.display()
            ));
        }
        if !names.insert(key) {
            return Err(format!(
                "存在同名顶层输入：{}。请重命名后再压缩，避免 7z 合并同名项目",
                name.to_string_lossy()
            ));
        }
        inputs.push(canonical);
    }

    Ok(inputs)
}

fn canonical_destination(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "保存位置缺少文件名".to_owned())?;
    if name == OsStr::new(".") || name == OsStr::new("..") {
        return Err("保存文件名不能是 . 或 ..".to_owned());
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = std::fs::canonicalize(parent)
        .map_err(|error| format!("无法规范化保存目录 {}：{error}", parent.display()))?;
    if !parent.is_dir() {
        return Err(format!("保存目录不是文件夹：{}", parent.display()));
    }
    Ok(parent.join(name))
}

fn validate_tree(root: &Path, cancel: &AtomicBool) -> Result<(), JobError> {
    let metadata = std::fs::symlink_metadata(root)
        .map_err(|error| JobError::Failed(format!("无法读取 {}：{error}", root.display())))?;
    reject_reparse(root, &metadata).map_err(JobError::Failed)?;

    if metadata.is_file() {
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(JobError::Failed(format!(
            "{} 不是普通文件或文件夹，已拒绝",
            root.display()
        )));
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::SeqCst) {
            return Err(JobError::Cancelled);
        }
        let entries = std::fs::read_dir(&dir).map_err(|error| {
            JobError::Failed(format!("无法读取文件夹 {}：{error}", dir.display()))
        })?;
        for entry in entries {
            if cancel.load(Ordering::SeqCst) {
                return Err(JobError::Cancelled);
            }
            let entry = entry.map_err(|error| {
                JobError::Failed(format!("无法读取文件夹 {}：{error}", dir.display()))
            })?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
                JobError::Failed(format!("无法读取 {}：{error}", path.display()))
            })?;
            reject_reparse(&path, &metadata).map_err(JobError::Failed)?;
            if metadata.is_dir() {
                stack.push(path);
            } else if !metadata.is_file() {
                return Err(JobError::Failed(format!(
                    "{} 不是普通文件或文件夹，已拒绝",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn reject_reparse(path: &Path, metadata: &std::fs::Metadata) -> Result<(), String> {
    if metadata.file_type().is_symlink() {
        return Err(format!("输入包含链接，已拒绝：{}", path.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!("输入包含重解析点，已拒绝：{}", path.display()));
        }
    }
    Ok(())
}

fn path_contains(parent: &Path, child: &Path) -> bool {
    let parent = path_parts(parent);
    let child = path_parts(child);
    if parent.is_empty() || parent.len() > child.len() {
        return false;
    }
    parent.iter().zip(child.iter()).all(|(a, b)| a == b)
}

fn path_parts(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| text_key(&part.as_os_str().to_string_lossy()))
        .collect()
}

fn text_key(text: &str) -> String {
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.to_owned()
    }
}

/// 去掉 Windows 规范路径的 `\\?\` 前缀，仅用于展示与返回给主入口。
///
/// 实际文件操作仍使用规范路径；普通绝对路径在 Windows 上指向同一个对象。
#[cfg(windows)]
fn user_path(path: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};

    const PREFIX: [u16; 4] = [0x5C, 0x5C, 0x3F, 0x5C];
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if !wide.starts_with(&PREFIX) {
        return path.to_path_buf();
    }
    let rest = &wide[PREFIX.len()..];
    const UNC: [u16; 3] = [0x55, 0x4E, 0x43];
    if rest.starts_with(&UNC) {
        let mut out = Vec::with_capacity(rest.len());
        out.push(0x5C);
        out.extend_from_slice(&rest[UNC.len()..]);
        return PathBuf::from(OsString::from_wide(&out));
    }
    PathBuf::from(OsString::from_wide(rest))
}

#[cfg(not(windows))]
fn user_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|value| value.eq_ignore_ascii_case(extension))
}

fn with_format_extension(path: PathBuf, format: Format) -> PathBuf {
    if has_extension(&path, format.extension()) {
        path
    } else {
        path.with_extension(format.extension())
    }
}

fn default_destination(inputs: &[PathBuf], format: Format) -> Option<PathBuf> {
    let first = inputs.first()?;
    let name = if first.is_dir() {
        first.file_name()
    } else {
        first.file_stem()
    };
    let name = name.filter(|name| !name.is_empty())?;
    let parent = first
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Some(parent.join(format!("{}.{}", name.to_string_lossy(), format.extension())))
}

/// 在默认保存名上再避开重名：`报表.zip` 已存在就试 `报表 (2).zip`、`报表 (3).zip`…
///
/// 只挑选名字，不创建文件；创建时仍会拒绝已存在的目标，二者互为双保险。
/// 读不到目录信息时退回默认名，由用户在对话框里自行确认。
fn unique_destination(inputs: &[PathBuf], format: Format) -> Option<PathBuf> {
    let suggested = default_destination(inputs, format)?;
    let parent = suggested.parent()?;
    let stem = suggested.file_stem().and_then(|stem| stem.to_str())?;
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{stem}.{}", format.extension())
        } else {
            format!("{stem} ({}).{}", attempt + 1, format.extension())
        };
        let candidate = parent.join(name);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(candidate),
            Err(_) => return Some(suggested),
        }
    }
    Some(suggested)
}

/// 用户还没自己选过保存位置时，按当前输入重算默认值。
///
/// 手动选择的路径保持不动；输入清空时默认值也随之清空。
fn prefill_destination(draft: &mut Draft) {
    if draft.destination.is_some() && !draft.prefilled {
        return;
    }
    draft.destination = unique_destination(&draft.inputs, draft.format);
    draft.prefilled = draft.destination.is_some();
}

fn volume_directory(destination: &Path) -> Result<PathBuf, String> {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| "保存位置缺少父目录".to_owned())?;
    let stem = destination
        .file_stem()
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| "分卷目标缺少可用名称".to_owned())?;
    Ok(parent.join(stem))
}

// ---------------------------------------------------------------------------
// 后台执行
// ---------------------------------------------------------------------------

struct ToolPaths {
    exe: PathBuf,
}

fn tool_paths() -> Result<ToolPaths, String> {
    let current =
        std::env::current_exe().map_err(|error| format!("无法确定当前程序位置：{error}"))?;
    let dir = current
        .parent()
        .ok_or_else(|| "当前程序没有所在目录".to_owned())?;
    let exe = dir.join("7z.exe");
    let dll = dir.join("7z.dll");
    if !exe.is_file() {
        return Err(format!("缺少 7z.exe：请把它放在 {}", dir.display()));
    }
    if !dll.is_file() {
        return Err(format!("缺少 7z.dll：请把它放在 {}", dir.display()));
    }
    Ok(ToolPaths { exe })
}

fn execute(
    plan: &Plan,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<(String, Option<PathBuf>), JobError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }

    // ZIP 分卷走原生切分，不经过 7z：7z 的 `-tzip -v` 生成数字卷而非 NewZip
    // 的 `.zip.001` 读取路径；传统布局由 `create_zip_classic` 原生生成。
    if plan.format == Format::Zip && plan.split_mib.is_some() {
        if plan.classic_split {
            return execute_zip_classic_split(plan, tx, cancel, ctx);
        }
        return execute_zip_split(plan, tx, cancel, ctx);
    }

    send_stage(tx, ctx, "正在检查输入…")?;
    let tool = tool_paths().map_err(JobError::Failed)?;
    for input in &plan.inputs {
        validate_tree(input, cancel)?;
    }

    if plan.destination.exists() {
        return Err(JobError::Failed(format!(
            "{} 已存在，未覆盖",
            plan.destination.display()
        )));
    }
    if let Some(dir) = &plan.volume_dir
        && dir.exists()
    {
        return Err(JobError::Failed(format!(
            "分卷专用文件夹 {} 已存在，未覆盖",
            dir.display()
        )));
    }

    let parent = plan
        .destination
        .parent()
        .ok_or_else(|| JobError::Failed("保存位置缺少父目录".to_owned()))?;
    let workspace = tempfile::Builder::new()
        .prefix(".newzip-extra-")
        .tempdir_in(parent)
        .map_err(|error| JobError::Failed(format!("无法在目标目录创建临时工作区：{error}")))?;

    let file_name = plan
        .destination
        .file_name()
        .ok_or_else(|| JobError::Failed("保存位置缺少文件名".to_owned()))?;
    let base = workspace.path().join(file_name);
    let groups = group_inputs(&plan.inputs)?;
    let total = groups.len();

    for (index, (cwd, names)) in groups.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err(JobError::Cancelled);
        }
        let (args, stdin) = add_args(plan, &base, names);
        let stage = format!("正在压缩（{}/{}）…", index + 1, total);
        let log = workspace.path().join(format!("7z-add-{index}.log"));
        run_tool(
            &CommandSpec {
                exe: tool.exe.as_path(),
                args: args.as_slice(),
                cwd: cwd.as_path(),
                log: log.as_path(),
                stage: stage.as_str(),
                password: stdin,
                confirm_password: true,
            },
            cancel,
            tx,
            ctx,
        )?;
    }

    let (test_target, volumes) = locate_output(plan, &base)?;
    if plan.verify {
        send_stage(tx, ctx, "正在自测压缩包…")?;
        let (test_args, test_stdin) = test_args(&test_target, plan.password.as_ref());
        let test_log = workspace.path().join("7z-test.log");
        run_tool(
            &CommandSpec {
                exe: tool.exe.as_path(),
                args: test_args.as_slice(),
                cwd: workspace.path(),
                log: test_log.as_path(),
                stage: "正在自测压缩包…",
                password: test_stdin,
                confirm_password: false,
            },
            cancel,
            tx,
            ctx,
        )?;
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    send_stage(tx, ctx, "正在放置文件…")?;

    if let Some(dir) = &plan.volume_dir {
        if cancel.load(Ordering::SeqCst) {
            return Err(JobError::Cancelled);
        }
        std::fs::create_dir(dir).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                JobError::Failed(format!("分卷专用文件夹 {} 已存在，未覆盖", dir.display()))
            } else {
                JobError::Failed(format!("无法创建分卷专用文件夹 {}：{error}", dir.display()))
            }
        })?;

        for source in &volumes {
            if cancel.load(Ordering::SeqCst) {
                let _ = std::fs::remove_dir_all(dir);
                return Err(JobError::Cancelled);
            }
            let Some(name) = source.file_name() else {
                let _ = std::fs::remove_dir_all(dir);
                return Err(JobError::Failed("分卷文件缺少文件名，已取消".to_owned()));
            };
            let target = dir.join(name);
            if let Err(error) = install_file_no_replace(source, &target) {
                let _ = std::fs::remove_dir_all(dir);
                return Err(JobError::Failed(format!(
                    "无法放置分卷 {}（目标可能已存在，绝不覆盖）：{error}",
                    target.display()
                )));
            }
        }

        let first = volumes
            .first()
            .and_then(|volume| volume.file_name())
            .map(|name| dir.join(name))
            .ok_or_else(|| JobError::Failed("没有生成分卷文件".to_owned()))?;
        let visible = user_path(&first);
        let message = format!(
            "已创建分卷 {}：{}（共 {} 卷，位于 {}{}）",
            plan.format.label(),
            visible.display(),
            volumes.len(),
            user_path(dir).display(),
            if plan.verify {
                "，校验通过"
            } else {
                "，已跳过压缩后校验"
            }
        );
        return Ok((message, Some(visible)));
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    install_file_no_replace(&test_target, &plan.destination).map_err(|error| {
        JobError::Failed(format!(
            "无法放置压缩包 {}（目标可能已存在，绝不覆盖）：{error}",
            plan.destination.display()
        ))
    })?;

    let visible = user_path(&plan.destination);
    let auto_open = if plan.format.auto_open() {
        Some(visible.clone())
    } else {
        None
    };
    let noun = if plan.format.auto_open() {
        "压缩包"
    } else {
        "文件"
    };
    let message = format!(
        "已创建 {} {noun}：{}{}",
        plan.format.label(),
        visible.display(),
        if plan.verify {
            "，校验通过"
        } else {
            "，已跳过压缩后校验"
        }
    );
    Ok((message, auto_open))
}

fn group_inputs(inputs: &[PathBuf]) -> Result<Vec<(PathBuf, Vec<OsString>)>, JobError> {
    let mut groups: BTreeMap<PathBuf, Vec<OsString>> = BTreeMap::new();
    for input in inputs {
        let parent = input
            .parent()
            .ok_or_else(|| JobError::Failed(format!("输入缺少父目录：{}", input.display())))?;
        let name = input
            .file_name()
            .ok_or_else(|| JobError::Failed(format!("输入缺少文件名：{}", input.display())))?;
        groups
            .entry(parent.to_path_buf())
            .or_default()
            .push(name.to_os_string());
    }
    Ok(groups.into_iter().collect())
}

/// 构造一次 `a` 调用的参数与 stdin 密码。
///
/// 带密码时命令行只出现裸开关 `-p`（绝不含值），7z 会从 stdin 读取提示；
/// `Option` 里的 `&str` 是同一密码，由 `run_tool` 按确认标志写一行或两行。
fn add_args<'a>(
    plan: &'a Plan,
    output: &Path,
    names: &[OsString],
) -> (Vec<OsString>, Option<&'a str>) {
    let mut args = vec![
        OsString::from("a"),
        OsString::from(format!("-t{}", plan.format.switch())),
        // 固定 UTF-8 诊断输出，并关闭进度输出，避免管道/日志被刷屏。
        OsString::from("-sccUTF-8"),
        OsString::from("-bd"),
        // stdin 驱动所有确认（含密码提示），绝不触碰最终目标。
        OsString::from("-y"),
    ];
    if let Some(level) = plan.format.compression_level(plan.level) {
        args.push(OsString::from(format!("-mx={level}")));
    }
    if plan.format.supports_solid() {
        args.push(OsString::from(if plan.solid {
            "-ms=on"
        } else {
            "-ms=off"
        }));
    }
    if let Some(mib) = plan.split_mib {
        args.push(OsString::from(format!("-v{mib}m")));
    }
    let password = plan.password.as_ref().map(|spec| {
        // 裸 `-p`：7z 提示输入密码，值只经 stdin 传递。
        args.push(OsString::from("-p"));
        if spec.encrypt_names {
            args.push(OsString::from("-mhe=on"));
        }
        spec.secret.expose()
    });
    // 关闭通配符；-- 之后的项目一律按文件名处理，避免以 - 开头的名称被当成开关。
    args.push(OsString::from("-spd"));
    args.push(OsString::from("--"));
    args.push(output.as_os_str().to_owned());
    args.extend(names.iter().cloned());
    (args, password)
}

/// 构造自测 `t` 调用的参数与 stdin 密码；密码只经 stdin 传递，不附带 `-p`。
fn test_args<'a>(
    archive: &Path,
    password: Option<&'a PasswordSpec>,
) -> (Vec<OsString>, Option<&'a str>) {
    let mut args = vec![
        OsString::from("t"),
        OsString::from("-sccUTF-8"),
        OsString::from("-bd"),
        OsString::from("-y"),
    ];
    let stdin_password = password.map(|spec| spec.secret.expose());
    args.push(OsString::from("-spd"));
    args.push(OsString::from("--"));
    args.push(archive.as_os_str().to_owned());
    (args, stdin_password)
}

struct CommandSpec<'a> {
    exe: &'a Path,
    args: &'a [OsString],
    cwd: &'a Path,
    log: &'a Path,
    stage: &'a str,
    /// 需要写入 stdin 的密码明文；None 表示 stdin 为 null。
    password: Option<&'a str>,
    /// true 时写两行相同密码（创建提示输入 + 确认），false 时写一行（自测）。
    confirm_password: bool,
}

fn run_tool(
    spec: &CommandSpec<'_>,
    cancel: &AtomicBool,
    tx: &Sender<Event>,
    ctx: &egui::Context,
) -> Result<(), JobError> {
    send_stage(tx, ctx, spec.stage)?;
    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }

    let log_file = std::fs::File::create(spec.log).map_err(|error| {
        JobError::Failed(format!("无法创建 7z 日志 {}：{error}", spec.log.display()))
    })?;
    let mut command = Command::new(spec.exe);
    let stdin = if spec.password.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    command
        .args(spec.args)
        .current_dir(spec.cwd)
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    configure_no_window(&mut command);

    let mut child = command
        .spawn()
        .map_err(|error| JobError::Failed(format!("无法启动 7z.exe：{error}")))?;

    // 密码只写进子进程的 stdin 管道：不落命令行、不落日志、不落文件。
    // 写完后立即关闭管道，7z 读不到第二行时会自行退出，绝不挂起等待终端。
    if let Some(secret) = spec.password {
        let mut pipe = child
            .stdin
            .take()
            .ok_or_else(|| JobError::Failed("无法打开通往 7z 的密码管道".to_owned()))?;
        let write = (|| -> io::Result<()> {
            pipe.write_all(secret.as_bytes())?;
            pipe.write_all(b"\n")?;
            if spec.confirm_password {
                pipe.write_all(secret.as_bytes())?;
                pipe.write_all(b"\n")?;
            }
            pipe.flush()
        })();
        drop(pipe);
        if let Err(error) = write {
            let _ = child.kill();
            let _ = child.wait();
            return Err(JobError::Failed(format!("向 7z 写入密码失败：{error}")));
        }
    }

    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(JobError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(JobError::Failed(format!("等待 7z 进程失败：{error}")));
            }
        }
    };

    if !status.success() {
        let detail = read_log(spec.log).unwrap_or_else(|| "没有可读的错误输出".to_owned());
        let code = status
            .code()
            .map_or_else(|| "未知".to_owned(), |code| code.to_string());
        return Err(JobError::Failed(format!(
            "7z 执行失败（退出码 {code}）：{detail}"
        )));
    }
    Ok(())
}

fn send_stage(tx: &Sender<Event>, ctx: &egui::Context, stage: &str) -> Result<(), JobError> {
    tx.send(Event::Stage(stage.to_owned()))
        .map_err(|_| JobError::Cancelled)?;
    ctx.request_repaint();
    Ok(())
}

/// ZIP 数字分卷的原生执行：调用 `newzip::create_zip_split`，全程不经过 7z。
///
/// 密码只在本进程内传给创建引擎，绝不写入命令行、日志或文件。卷先写临时名，
/// 复核通过后以不覆盖方式落位（与 `newzip::split` 模块的边界一致）；取消或
/// 失败时由库层清理临时卷，已放置的正式卷保留并在错误里写明位置。
fn execute_zip_split(
    plan: &Plan,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<(String, Option<PathBuf>), JobError> {
    if let Some(spec) = &plan.password {
        // ZIP 分卷已由草稿层校验；encrypt_names 在 prepare 中已被强制为 false，
        // 这里只把秘密经内存传给原生库，绝不写入日志或命令行。
        let _ = spec;
    }
    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    send_stage(tx, ctx, "正在压缩并切分 ZIP 分卷…")?;
    let mib = plan
        .split_mib
        .ok_or_else(|| JobError::Failed("缺少分卷大小".to_owned()))?;
    // 回调在压缩线程池与切卷线程上并发触发，因此状态放 Mutex 后必须保持
    // Sync；Sender 本身不是 Sync，也一并包起来。
    let throttle = std::sync::Mutex::new((std::time::Instant::now(), String::new()));
    let forward = std::sync::Mutex::new(tx.clone());
    let progress = {
        let ctx = ctx.clone();
        move |done: usize, total: usize, bytes: u64| {
            let label = format!("已写入 {done}/{total} · {} MiB", bytes / (1024 * 1024));
            let allow = {
                let Ok(mut guard) = throttle.lock() else {
                    return;
                };
                if guard.1 == label || (done < total && guard.0.elapsed() < POLL_INTERVAL) {
                    false
                } else {
                    guard.0 = std::time::Instant::now();
                    guard.1 = label.clone();
                    true
                }
            };
            if allow && let Ok(sender) = forward.lock() {
                let _ = sender.send(Event::Stage(label));
            }
            ctx.request_repaint();
        }
    };
    let report = newzip::create_zip_split_with_options(
        &plan.destination,
        &plan.inputs,
        plan.password.as_ref().map(|spec| spec.secret.expose()),
        mib * 1024 * 1024,
        &progress,
        cancel,
        newzip::ZipOptions {
            compression_level: plan.level.zip_level(),
        },
    )
    .map_err(|error| JobError::Failed(format!("{error:#}")))?;
    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    let verify_note = verify_zip_volume_group(plan, &report.first_volume, tx, ctx)?;
    let visible = user_path(&report.first_volume);
    let message = format!(
        "已创建分卷 ZIP：{}（共 {} 卷，合计 {} 字节{}）",
        visible.display(),
        report.volume_count,
        report.total_bytes,
        verify_note
    );
    Ok((message, Some(visible)))
}

/// 原生 ZIP 分卷的压缩后校验：从首卷读取整组卷并交给 `newzip::test` 复核。
///
/// 数字分卷以 `<名称>.zip.001` 为首卷（`other` 流式合并路径）；传统分卷以
/// `<名称>.zip` 为首卷（`seven` 跨卷路径）。`plan.destination` 指向尚未实际
/// 生成的 `<名称>.zip`，不能直接校验。校验只读，不改动任何卷；失败时保留已
/// 放置的卷并在错误中说明，由用户决定是否删除重做。`plan.verify` 为 `false`
/// 时明确跳过，并在完成信息里注明。
fn verify_zip_volume_group(
    plan: &Plan,
    first_volume: &Path,
    tx: &Sender<Event>,
    ctx: &egui::Context,
) -> Result<String, JobError> {
    if !plan.verify {
        return Ok("，已跳过压缩后校验".to_owned());
    }
    send_stage(tx, ctx, "正在校验分卷 ZIP…")?;
    let password = plan.password.as_ref().map(|spec| spec.secret.expose());
    newzip::test_with_password(first_volume, password).map_err(|error| {
        JobError::Failed(format!(
            "压缩后校验失败，已放置的分卷保留在 {} 供排查：{error:#}",
            user_path(first_volume).display()
        ))
    })?;
    Ok("，校验通过".to_owned())
}

/// ZIP 传统分卷的原生执行：调用 `newzip::create_zip_classic`，全程不经过 7z。
///
/// 布局为 `<名称>.z01 … <名称>.zip`（WinRAR/Bandizip 传统布局），卷直接落在
/// 目标所在目录；密码与校验边界沿用库层的独立卷组校验。取消或失败时库层
/// 清理临时卷，已放置的正式卷保留并在错误里写明位置。
fn execute_zip_classic_split(
    plan: &Plan,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<(String, Option<PathBuf>), JobError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    send_stage(tx, ctx, "正在压缩并切分 ZIP 传统分卷…")?;
    let mib = plan
        .split_mib
        .ok_or_else(|| JobError::Failed("缺少分卷大小".to_owned()))?;
    let throttle = std::sync::Mutex::new((std::time::Instant::now(), String::new()));
    let forward = std::sync::Mutex::new(tx.clone());
    let progress = {
        let ctx = ctx.clone();
        move |done: usize, total: usize, bytes: u64| {
            let label = format!("已写入 {done}/{total} · {} MiB", bytes / (1024 * 1024));
            let allow = {
                let Ok(mut guard) = throttle.lock() else {
                    return;
                };
                if guard.1 == label || (done < total && guard.0.elapsed() < POLL_INTERVAL) {
                    false
                } else {
                    guard.0 = std::time::Instant::now();
                    guard.1 = label.clone();
                    true
                }
            };
            if allow && let Ok(sender) = forward.lock() {
                let _ = sender.send(Event::Stage(label));
            }
            ctx.request_repaint();
        }
    };
    let report = newzip::create_zip_classic_with_options(
        &plan.destination,
        &plan.inputs,
        plan.password.as_ref().map(|spec| spec.secret.expose()),
        mib * 1024 * 1024,
        &progress,
        cancel,
        newzip::ZipOptions {
            compression_level: plan.level.zip_level(),
        },
    )
    .map_err(|error| JobError::Failed(format!("{error:#}")))?;
    if cancel.load(Ordering::SeqCst) {
        return Err(JobError::Cancelled);
    }
    let verify_note = verify_zip_volume_group(plan, &report.zip_volume, tx, ctx)?;
    let visible = user_path(report.volumes.first().unwrap_or(&report.zip_volume));
    let message = format!(
        "已创建传统分卷 ZIP：{}（共 {} 卷，合计 {} 字节{}）",
        visible.display(),
        report.volume_count,
        report.total_bytes,
        verify_note
    );
    Ok((message, Some(visible)))
}

fn read_log(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(12);
    let joined = lines[start..].join("\n");
    let mut shortened: String = joined.chars().take(MAX_ERROR_CHARS).collect();
    if joined.chars().count() > MAX_ERROR_CHARS {
        shortened.push('…');
    }
    Some(shortened)
}

fn locate_output(plan: &Plan, base: &Path) -> Result<(PathBuf, Vec<PathBuf>), JobError> {
    if plan.split_mib.is_some() {
        let name = base
            .file_name()
            .ok_or_else(|| JobError::Failed("分卷目标缺少文件名".to_owned()))?
            .to_string_lossy()
            .into_owned();
        let volumes = collect_volumes(
            base.parent()
                .ok_or_else(|| JobError::Failed("分卷目标缺少父目录".to_owned()))?,
            &name,
        )?;
        if volumes.is_empty() {
            // 内容小于一个分卷时，部分 7z 版本会只生成普通压缩包。
            if base.is_file() {
                return Ok((base.to_path_buf(), vec![base.to_path_buf()]));
            }
            return Err(JobError::Failed("7z 没有生成分卷文件".to_owned()));
        }
        let first = volumes
            .first()
            .cloned()
            .ok_or_else(|| JobError::Failed("7z 没有生成分卷文件".to_owned()))?;
        Ok((first, volumes))
    } else {
        if !base.is_file() {
            return Err(JobError::Failed(format!(
                "7z 没有生成目标文件：{}",
                base.display()
            )));
        }
        Ok((base.to_path_buf(), vec![base.to_path_buf()]))
    }
}

fn collect_volumes(dir: &Path, base_name: &str) -> Result<Vec<PathBuf>, JobError> {
    let prefix = format!("{base_name}.");
    let mut volumes: Vec<(u64, PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|error| {
        JobError::Failed(format!("无法读取临时工作区 {}：{error}", dir.display()))
    })?;

    for entry in entries {
        let entry = entry.map_err(|error| {
            JobError::Failed(format!("无法读取临时工作区 {}：{error}", dir.display()))
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(suffix) = name.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(index) = suffix.parse::<u64>() else {
            continue;
        };
        volumes.push((index, path));
    }

    volumes.sort_by_key(|(index, _)| *index);
    if volumes.is_empty() {
        return Ok(Vec::new());
    }
    if volumes[0].0 != 1 {
        return Err(JobError::Failed(
            "7z 生成的分卷不是从 .001 开始，已取消".to_owned(),
        ));
    }
    for (offset, (index, _)) in volumes.iter().enumerate() {
        let expected = offset as u64 + 1;
        if *index != expected {
            return Err(JobError::Failed(format!(
                "7z 生成的分卷不连续，缺少 .{expected:03}"
            )));
        }
    }
    Ok(volumes.into_iter().map(|(_, path)| path).collect())
}

fn install_file_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    match std::fs::hard_link(source, destination) {
        Ok(()) => {
            let _ = std::fs::remove_file(source);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
        Err(_) => copy_new(source, destination),
    }
}

fn copy_new(source: &Path, destination: &Path) -> io::Result<()> {
    let mut input = std::fs::File::open(source)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;

    let copied = io::copy(&mut input, &mut output);
    let copied = match copied {
        Ok(_) => output.sync_all(),
        Err(error) => Err(error),
    };
    if let Err(error) = copied {
        drop(output);
        let _ = std::fs::remove_file(destination);
        return Err(error);
    }
    drop(output);
    let _ = std::fs::remove_file(source);
    Ok(())
}

#[cfg(windows)]
fn configure_no_window(command: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_no_window(_command: &mut Command) {}

// ---------------------------------------------------------------------------
// 界面
// ---------------------------------------------------------------------------

fn render_editor(ctx: &egui::Context, draft: &mut Draft) -> DraftAction {
    let mut action = DraftAction::Keep;
    let tools = tool_paths();

    modal(ctx, "newzip.extra.editor", 700.0, |ui| {
        heading(
            ui,
            "其他格式压缩",
            "ZIP / 7Z / TAR / GZIP / BZIP2 / XZ · 调用同目录 7z.exe",
        );

        // 执行前明确写出实际生效的关键参数：真实格式、映射后的 -mx 等级、固实、
        // 分卷、校验与是否加密。低频选项仍折叠在「更多选项」下，但这里始终可见。
        text_row(ui, "当前参数", &draft.param_line(), BLUE);
        if let Some(text) = draft.limitation() {
            note(ui, &text);
        }
        ui.add_space(8.0);

        let body_height = (ctx.content_rect().height() - 300.0).clamp(220.0, 560.0);
        ScrollArea::vertical()
            .max_height(body_height)
            .show(ui, |ui| {
                // 输入区交给共享组件：计数、继续添加、滚动列表和逐项移除都在那里，
                // 这里只在列表真的变了之后重算预填的保存位置。
                let single = draft.format.single_only();
                if crate::input_picker::edit(ui, &mut draft.inputs, single, &mut draft.error) {
                    // 预填的保存名跟着第一个输入走，列表变了就重算。
                    prefill_destination(draft);
                }
                if single {
                    note(
                        ui,
                        "GZIP / BZIP2 / XZ 只能压缩一个文件；添加新文件会替换当前列表。",
                    );
                }

                ui.add_space(8.0);
                section(ui, "格式");
                let previous = draft.format;
                ui.horizontal_wrapped(|ui| {
                    for format in Format::ALL {
                        ui.selectable_value(&mut draft.format, format, format.label());
                    }
                });
                if draft.format != previous {
                    if draft.prefilled {
                        // 预填的名字跟着格式换扩展名，并重新避让重名。
                        draft.destination = None;
                        prefill_destination(draft);
                    } else if let Some(path) = draft.destination.take() {
                        draft.destination = Some(with_format_extension(path, draft.format));
                    }
                    if !draft.format.supports_split() {
                        draft.split.clear();
                    }
                    if !draft.format.supports_password() && !draft.zip_split_password_allowed() {
                        // 切到不支持密码的组合时立即丢弃密码输入，不留明文。
                        draft.password.enabled = false;
                        draft.password.encrypt_names = false;
                        draft.password.clear();
                    }
                    draft.error = None;
                }
                if draft.format.single_only() {
                    note(
                        ui,
                        "当前格式只允许单个文件；文件夹请选择 TAR、ZIP 或 7Z。",
                    );
                }

                ui.add_space(8.0);
                section(ui, "压缩级别");
                ui.horizontal_wrapped(|ui| {
                    for level in Level::ALL {
                        ui.selectable_value(&mut draft.level, level, level.label());
                    }
                });
                if draft.format == Format::Tar {
                    note(ui, "TAR 只打包、不压缩，级别不会改变大小。");
                }

                ui.add_space(4.0);
                ui.checkbox(
                    &mut draft.verify,
                    RichText::new("压缩完成后校验压缩包（推荐）")
                        .size(12.5)
                        .color(NAVY),
                );
                if !draft.verify {
                    note(ui, "已按本次选择跳过压缩后校验；该偏好来自设置中心的默认值。");
                }

                // 低频选项（分卷、固实、密码）折叠到「更多选项」；默认值本身用到
                // 分卷或密码时自动展开，避免藏起用户已经生效的设置。
                let foldable = draft.format.supports_split() || draft.format.supports_solid();
                if foldable {
                    ui.add_space(4.0);
                    let mut open = draft.shows_more();
                    if ui
                        .checkbox(
                            &mut open,
                            RichText::new(if draft.shows_more() {
                                "收起更多选项（分卷 / 固实 / 密码）"
                            } else {
                                "更多选项（分卷 / 固实 / 密码）"
                            })
                            .size(12.5)
                            .color(BLUE),
                        )
                        .changed()
                    {
                        // 折叠只影响显示，绝不清空已经填写的分卷或密码；
                        // 已生效的分卷/加密仍会写在上面的「当前参数」里。
                        draft.more = open;
                    }
                }
                let show_more = draft.shows_more();

                if show_more && draft.format.supports_split() {
                    ui.add_space(8.0);
                    section(ui, "分卷");
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("分卷大小").size(12.0).color(MUTED));
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.split)
                                .hint_text("留空不分卷")
                                .desired_width(110.0),
                        );
                        ui.label(RichText::new("MiB").size(12.0).color(MUTED));
                    });
                    match draft.format {
                        Format::SevenZ => note(
                            ui,
                            "分卷会放入目标父目录中新建的同名专用文件夹，绝不覆盖已有目录。",
                        ),
                        Format::Zip => {
                            ui.add_space(4.0);
                            if ui
                                .checkbox(
                                    &mut draft.classic,
                                    RichText::new("使用传统分卷（.z01 … .zip，兼容 WinRAR 布局）")
                                        .size(12.5)
                                        .color(NAVY),
                                )
                                .changed()
                                && draft.classic
                                && draft
                                    .split
                                    .trim()
                                    .parse::<u64>()
                                    .is_ok_and(|value| value > MAX_CLASSIC_MIB)
                            {
                                draft.error = Some(format!(
                                    "传统分卷单卷不能超过 {MAX_CLASSIC_MIB} MiB，请改小分卷大小"
                                ));
                            }
                            note(
                                ui,
                                if draft.classic {
                                    "传统分卷由 NewZip 原生写入 <名称>.z01 … <名称>.zip，直接落在目标所在目录；不覆盖已有卷。整包须小于 4 GiB。"
                                } else {
                                    "ZIP 分卷由 NewZip 原生写入 <名称>.zip.001 …，直接落在目标所在目录；不覆盖已有卷。"
                                },
                            );
                        }
                        _ => {}
                    }
                }

                if show_more && draft.format.supports_solid() {
                    ui.add_space(8.0);
                    section(ui, "7Z 选项");
                    ui.checkbox(
                        &mut draft.solid,
                        RichText::new("固实压缩（通常更小，但随机读取较慢）")
                            .size(12.5)
                            .color(NAVY),
                    );
                    ui.add_space(4.0);
                    draft.password.show(ui, true);
                }

                if show_more && draft.zip_split_password_allowed() {
                    ui.add_space(8.0);
                    section(ui, "ZIP 分卷加密");
                    draft.password.show(ui, false);
                }

                ui.add_space(8.0);
                section(ui, "保存位置");
                let (text, color) = match &draft.destination {
                    Some(path) => (path.display().to_string(), NAVY),
                    None => ("尚未选择保存位置".to_owned(), MUTED),
                };
                Frame::new()
                    .fill(PALE)
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(text).size(12.5).color(color))
                                .truncate(),
                        );
                    });

                if secondary(ui, "选择保存位置…", true).clicked()
                    && let Some(path) = choose_destination(draft)
                {
                    draft.destination = Some(with_format_extension(path, draft.format));
                    draft.prefilled = false;
                    draft.error = None;
                }
                if draft.prefilled {
                    note(ui, "已按第一个输入预填保存位置，可另行选择。");
                }

                if let Some(path) = &draft.destination
                    && draft.format.supports_split()
                    && !draft.split.trim().is_empty()
                {
                    match draft.format {
                        Format::SevenZ => {
                            if let Ok(dir) = volume_directory(path) {
                                note(ui, &format!("分卷将放入新文件夹：{}", dir.display()));
                            }
                        }
                        Format::Zip => {
                            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                                let dir = path.parent().unwrap_or(std::path::Path::new("."));
                                if draft.classic {
                                    note(
                                        ui,
                                        &format!(
                                            "传统分卷将直接写入 {}：{stem}.z01 … {stem}.zip",
                                            dir.display()
                                        ),
                                    );
                                } else {
                                    note(
                                        ui,
                                        &format!(
                                            "分卷将直接写入 {}：{stem}.zip.001 起",
                                            dir.display()
                                        ),
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }

                let native_zip_split =
                    draft.format == Format::Zip && draft.zip_split_password_allowed();
                if let Err(reason) = &tools
                    && !native_zip_split
                {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(WARN_BG)
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF3, 0xDE, 0xB2)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.label(RichText::new(reason).size(12.0).color(WARN));
                        });
                }

                if let Some(error) = &draft.error {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(ERROR_BG)
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF2, 0xC9, 0xCE)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(error).size(12.0).color(ERROR),
                                )
                                .wrap(),
                            );
                        });
                }

                ui.add_space(8.0);
                note(
                    ui,
                    "7Z 与 ZIP 分卷支持可选 AES-256 密码；密码只经内存或 stdin 传递，不写入命令行、日志或文件。需要加密不分卷 ZIP 时请使用主界面的「新建 ZIP」功能。",
                );
                note(
                    ui,
                    "输出先写入目标目录内的临时文件夹，自测通过后才以不覆盖方式落位；ZIP / 7Z 完成后会自动打开。",
                );
                note(
                    ui,
                    "包含链接、重解析点、同名顶层项目，或输出位于输入目录树内时会被拒绝。",
                );
            });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消", true).clicked() {
                action = DraftAction::Close;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                // ZIP 分卷走原生切分，不依赖随包 7z；其余路径仍要求引擎就位。
                let native_zip_split =
                    draft.format == Format::Zip && draft.zip_split_password_allowed();
                let enabled = tools.is_ok() || native_zip_split;
                if primary(ui, "开始压缩", enabled).clicked() {
                    match draft.prepare() {
                        Ok(plan) => action = DraftAction::Start(plan),
                        Err(error) => draft.error = Some(error),
                    }
                }
            });
        });
    });

    action
}

fn add_inputs(draft: &mut Draft, picked: Vec<PathBuf>) {
    if picked.is_empty() {
        return;
    }
    if draft.format.single_only() {
        draft.inputs = picked.into_iter().take(1).collect();
    } else {
        for path in picked {
            if !draft.inputs.contains(&path) {
                draft.inputs.push(path);
            }
        }
    }
    prefill_destination(draft);
    draft.error = None;
}

fn choose_destination(draft: &Draft) -> Option<PathBuf> {
    let mut dialog = crate::file_dialog()
        .add_filter(draft.format.filter_name(), &[draft.format.extension()])
        .set_title("选择目标压缩包");
    if let Some(suggested) = draft
        .destination
        .clone()
        .or_else(|| default_destination(&draft.inputs, draft.format))
    {
        if let Some(name) = suggested.file_name() {
            dialog = dialog.set_file_name(name.to_string_lossy().into_owned());
        }
        if let Some(parent) = suggested
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            dialog = dialog.set_directory(parent);
        }
    }
    dialog.save_file()
}

fn modal<R>(
    ctx: &egui::Context,
    id: &'static str,
    width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Modal::new(egui::Id::new(id))
        .frame(
            Frame::new()
                .fill(WHITE)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(22, 18)),
        )
        .show(ctx, |ui| {
            let available = (ctx.content_rect().width() - 48.0).max(240.0);
            ui.set_width(width.min(available));
            add(ui)
        })
        .inner
}

fn heading(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(Vec2::new(4.0, 22.0), egui::Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::same(2), BLUE);
        ui.label(RichText::new(title).size(19.0).strong().color(NAVY));
    });
    if !subtitle.is_empty() {
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(subtitle).size(13.0).color(MUTED)).truncate());
    }
    ui.add_space(12.0);
}

fn section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(RichText::new(text).size(12.5).strong().color(BLUE));
    ui.add_space(3.0);
}

fn note(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(11.5).color(MUTED)).wrap());
}

fn text_row(ui: &mut egui::Ui, badge: &str, text: &str, color: Color32) {
    Frame::new()
        .fill(PALE)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(badge).size(11.0).color(color));
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(NAVY)).wrap());
            });
        });
}

fn primary(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(14.0).color(WHITE))
            .fill(BLUE)
            .stroke(Stroke::new(1.0_f32, BLUE))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(96.0, 34.0)),
    )
}

fn secondary(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(13.5).color(NAVY))
            .fill(WHITE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(88.0, 34.0)),
    )
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// 设置中心恢复默认后的新安装默认（plan.md 第 3 节）：
    /// 默认压缩格式 ZIP、压缩等级标准（5）、7Z 固实开、不分卷、压缩后校验开。
    fn pack_options() -> crate::options::Options {
        crate::options::Options {
            format: 0,
            compression_level: 5,
            solid: true,
            classic_split: false,
            verify_after: true,
            split_mib: 0,
            ..Default::default()
        }
    }

    #[test]
    fn idle_extra_is_inactive_until_advanced() {
        let mut extra = Extra::default();
        assert!(!extra.active());
        assert!(!extra.open);
        assert!(!extra.prompt.active());

        extra.advanced(&pack_options());
        assert!(extra.active(), "打开草稿后必须阻塞主界面");
        assert!(extra.open);
        assert!(extra.draft.solid, "7Z 固实选项默认开启");
    }

    /// 未指明格式的压缩入口：按全局默认建草稿，并用现有 add_inputs 预填输入，
    /// 默认参数（等级/分卷/校验）与设置一致；显式命令仍然固定格式。
    #[test]
    fn advanced_with_prefills_inputs_and_keeps_global_defaults() {
        let temp = scratch();
        let input = temp.path().join("报表.xlsx");
        std::fs::write(&input, b"newzip").unwrap();
        let folder = temp.path().join("照片");
        std::fs::create_dir(&folder).unwrap();

        let options = crate::options::Options {
            format: 1,
            compression_level: 9,
            split_mib: 64,
            verify_after: true,
            ..pack_options()
        };
        let mut extra = Extra::default();
        extra.advanced_with(vec![input.clone(), folder.clone()], &options);
        assert!(extra.open);
        assert_eq!(extra.draft.format, Format::SevenZ, "格式取全局默认值");
        assert_eq!(extra.draft.level, Level::Maximum);
        assert_eq!(extra.draft.split, "64");
        assert!(extra.draft.verify);
        assert_eq!(
            extra.draft.inputs,
            vec![input.clone(), folder.clone()],
            "本批输入必须预填进草稿"
        );
        assert_eq!(
            extra.draft.destination,
            Some(temp.path().join("报表.7z")),
            "保存位置按第一个输入自动预填"
        );
        assert!(extra.draft.shows_more(), "已生效的分卷必须自动展开更多选项");

        // 单文件格式只保留首个项目，避免静默忽略多余输入。
        let mut extra = Extra::default();
        let second = temp.path().join("另一个.xlsx");
        std::fs::write(&second, b"newzip").unwrap();
        let options = crate::options::Options {
            format: 3,
            ..pack_options()
        };
        extra.open_format_with(3, vec![input.clone(), second], &options);
        assert_eq!(extra.draft.format, Format::Gzip);
        assert_eq!(extra.draft.inputs, vec![input], "GZIP 只留首个文件");
        assert!(
            extra
                .draft
                .destination
                .as_deref()
                .is_some_and(|path| path.extension().is_some_and(|ext| ext == "gz")),
            "保存位置应使用实际格式扩展名"
        );

        // 显式命令与「其他格式压缩…」都不受输入缺失影响（无输入时留空待用户添加）。
        let mut extra = Extra::default();
        extra.advanced(&options);
        assert!(extra.draft.inputs.is_empty());
        assert!(extra.draft.destination.is_none());
    }

    /// 拖入或命令行带来的一批输入只交给可编辑的高级压缩草稿；接受后按新输入
    /// 预填保存位置，用户自己选过的路径不受影响。
    #[test]
    fn pack_inputs_reach_only_an_editable_draft() {
        let temp = scratch();
        let input = temp.path().join("报表.xlsx");
        std::fs::write(&input, b"newzip").unwrap();

        let mut extra = Extra::default();
        assert!(!extra.accepts_pack_drop(), "没有草稿时不得接收输入");
        assert!(
            !extra.append_pack_inputs(vec![input.clone()]),
            "没有草稿时不得改动输入"
        );
        assert!(extra.draft.inputs.is_empty());

        extra.advanced(&pack_options());
        assert!(extra.accepts_pack_drop(), "草稿打开且可编辑");
        assert!(extra.append_pack_inputs(vec![input.clone()]));
        assert_eq!(extra.draft.inputs, vec![input.clone()]);
        assert_eq!(
            extra.draft.destination,
            Some(temp.path().join("报表.zip")),
            "新输入必须预填保存位置"
        );

        // 手动选过保存位置后，新输入不再改动它。
        let manual = temp.path().join("我的名字.zip");
        let another = temp.path().join("另一个.xlsx");
        std::fs::write(&another, b"newzip").unwrap();
        extra.draft.destination = Some(manual.clone());
        extra.draft.prefilled = false;
        extra.append_pack_inputs(vec![another]);
        assert_eq!(extra.draft.destination, Some(manual));
    }

    /// 默认参数判定：只有 ZIP + 标准等级 + 不分卷 + 不校验才走主界面 ZIP 面板。
    #[test]
    fn plain_zip_defaults_only_for_zip_standard_without_split_or_verify() {
        let plain = crate::options::Options {
            verify_after: false,
            ..pack_options()
        };
        assert!(uses_plain_zip_defaults(&plain));
        // 4..=6 都映射到标准档，仍算「标准等级」。
        for level in [4, 5, 6] {
            let options = crate::options::Options {
                compression_level: level,
                ..plain.clone()
            };
            assert!(uses_plain_zip_defaults(&options), "等级 {level} 属于标准档");
        }
        for level in [0, 3, 7, 9] {
            let options = crate::options::Options {
                compression_level: level,
                ..plain.clone()
            };
            assert!(
                !uses_plain_zip_defaults(&options),
                "等级 {level} 不是标准档"
            );
        }
        assert!(
            !uses_plain_zip_defaults(&pack_options()),
            "压缩后校验默认打开时不能走主界面 ZIP 面板"
        );
        assert!(!uses_plain_zip_defaults(&crate::options::Options {
            format: 1,
            ..plain.clone()
        }));
        assert!(!uses_plain_zip_defaults(&crate::options::Options {
            format: 3,
            ..plain.clone()
        }));
        assert!(!uses_plain_zip_defaults(&crate::options::Options {
            split_mib: 8,
            ..plain.clone()
        }));
        assert!(!uses_plain_zip_defaults(&crate::options::Options {
            classic_split: true,
            ..plain
        }));
    }

    /// 关键参数摘要必须写明真实格式与实际 -mx 等级，且绝不包含密码。
    #[test]
    fn param_line_names_the_actual_format_and_limits() {
        let mut draft = Draft {
            format: Format::SevenZ,
            level: Level::Maximum,
            solid: true,
            split: "16".to_owned(),
            verify: true,
            password: PasswordDraft {
                enabled: true,
                encrypt_names: false,
                ..PasswordDraft::default()
            },
            ..Draft::default()
        };
        let line = draft.param_line();
        assert!(line.contains("7Z"), "{line}");
        assert!(line.contains("-mx=9"), "{line}");
        assert!(line.contains("固实"), "{line}");
        assert!(line.contains("分卷 16 MiB"), "{line}");
        assert!(line.contains("校验"), "{line}");
        assert!(line.contains("加密"), "{line}");
        assert!(!line.contains("密码"), "摘要只说明加密状态：{line}");

        // TAR 没有等级：摘要写明只打包，并给出格式限制。
        draft.format = Format::Tar;
        draft.split.clear();
        draft.password.enabled = false;
        let line = draft.param_line();
        assert!(line.contains("TAR"), "{line}");
        assert!(line.contains("仅打包"), "{line}");
        assert!(
            draft
                .limitation()
                .is_some_and(|text| text.contains("不压缩")),
            "TAR 必须说明不压缩"
        );

        // GZIP 只允许单文件；ZIP 说明密码边界。
        draft.format = Format::Gzip;
        assert!(
            draft
                .limitation()
                .is_some_and(|text| text.contains("单个文件")),
            "GZIP 必须说明只能单文件"
        );
        draft.format = Format::Zip;
        assert!(
            draft
                .limitation()
                .is_some_and(|text| text.contains("新建 ZIP")),
            "ZIP 必须引导到主界面密码功能"
        );
        // 默认折叠更多选项：未用分卷/密码时不展开。
        assert!(!Draft::default().shows_more());
    }

    // 设置中心默认值：菜单「其他格式压缩…」与显式命令（open_format）共用
    // 同一份 Options 草稿，格式、等级、固实、分卷与校验全部对齐。
    #[test]
    fn defaults_follow_options_and_explicit_commands() {
        let options = crate::options::Options {
            format: 1,
            compression_level: 9,
            split_mib: 128,
            ..pack_options()
        };
        let mut extra = Extra::default();
        extra.advanced(&options);
        assert!(extra.open);
        assert_eq!(
            extra.draft.format,
            Format::SevenZ,
            "默认格式来自 options.format"
        );
        assert_eq!(extra.draft.level, Level::Maximum, "等级映射到三档");
        assert!(extra.draft.solid, "固实默认值跟随设置");
        assert_eq!(extra.draft.split, "128", "分卷大小预填为 MiB 文本");
        assert!(!extra.draft.classic, "传统分卷默认关闭");
        assert!(extra.draft.verify, "压缩后校验默认开启");

        // split_mib=0 表示不分卷：分卷框保持留空。
        let mut extra = Extra::default();
        let no_split = crate::options::Options {
            split_mib: 0,
            ..options.clone()
        };
        extra.advanced(&no_split);
        assert!(extra.draft.split.is_empty(), "0 = 不分卷");

        // 显式命令（如「新建 TAR」）：格式固定，其余参数仍取设置中心默认值。
        let mut extra = Extra::default();
        extra.open_format(2, &options);
        assert!(extra.open);
        assert_eq!(extra.draft.format, Format::Tar, "显式命令固定格式");
        assert_eq!(extra.draft.level, Level::Maximum, "等级仍来自设置");
        assert!(extra.draft.solid);
        assert!(extra.draft.verify);

        // 显式命令：GZIP 单文件；分卷文本保留（TAR/GZIP 不显示分卷区，
        // 准备计划时按格式忽略），不影响其它默认值。
        let mut extra = Extra::default();
        extra.open_format(3, &options);
        assert_eq!(extra.draft.format, Format::Gzip);

        // 未认识的格式编码回退 ZIP。
        let mut extra = Extra::default();
        extra.open_format(255, &options);
        assert_eq!(extra.draft.format, Format::Zip, "未认识编码回退 ZIP");
    }

    // 打开中的草稿不被覆盖：设置改动只影响下一次新建，不重开、不重置输入。
    #[test]
    fn open_requests_do_not_replace_a_live_draft() {
        let options = pack_options();
        let mut extra = Extra::default();
        extra.advanced(&options);
        extra
            .draft
            .inputs
            .push(PathBuf::from("C:/用户已选/报表.xlsx"));

        extra.advanced(&options);
        assert_eq!(
            extra.draft.inputs,
            vec![PathBuf::from("C:/用户已选/报表.xlsx")],
            "再次打开不得清空已填写的输入"
        );
        extra.open_format(2, &options);
        assert_eq!(extra.draft.format, Format::Zip, "草稿仍是最初预填的格式");
    }

    // 连续两个任务：第一个临时改值（或不打开新草稿），第二个仍采用全局默认值。
    #[test]
    fn settings_changes_never_touch_an_open_draft_or_a_finished_task() {
        let options = pack_options();
        let mut extra = Extra::default();
        extra.advanced(&options);
        extra.draft.format = Format::Tar;
        extra.draft.level = Level::Fast;
        extra.draft.solid = false;
        extra.draft.verify = false;

        // 设置改了（默认格式改 7Z、等级改最大），打开中的草稿纹丝不动。
        let later = crate::options::Options {
            format: 1,
            compression_level: 9,
            ..options
        };
        extra.advanced(&later);
        assert_eq!(extra.draft.format, Format::Tar);
        assert_eq!(extra.draft.level, Level::Fast);
        assert!(!extra.draft.solid);
        assert!(!extra.draft.verify);

        // 关闭草稿后再新建（start/关闭会重置并允许重开），新草稿取最新设置。
        extra.open = false;
        extra.draft = Draft::default();
        extra.advanced(&later);
        assert_eq!(extra.draft.format, Format::SevenZ, "下一次仍取全局默认格式");
        assert_eq!(extra.draft.level, Level::Maximum);
        assert!(extra.draft.solid);
        assert!(extra.draft.verify);
    }

    // 压缩等级映射：0–3 快速、4–6 标准、7+ 最大；options.compression_level 是
    // 数值等级，对话框仍只呈现三档。
    #[test]
    fn compression_level_maps_to_three_buckets() {
        assert_eq!(Level::from_code(0), Level::Fast);
        assert_eq!(Level::from_code(3), Level::Fast);
        assert_eq!(Level::from_code(4), Level::Standard);
        assert_eq!(Level::from_code(6), Level::Standard);
        assert_eq!(Level::from_code(7), Level::Maximum);
        assert_eq!(Level::from_code(9), Level::Maximum);
        assert_eq!(
            Level::from_code(42),
            Level::Maximum,
            "未知高位值按最大档处理"
        );
    }

    // 校验开关进入计划并反映在摘要里；默认开，关掉只影响本次。
    #[test]
    fn verify_flag_flows_into_plan_and_summary() {
        let temp = scratch();
        let input = temp.path().join("数据.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let destination = temp.path().join("结果.7z");
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::SevenZ,
            destination: Some(destination),
            ..Draft::default()
        };
        assert!(draft.verify, "草稿默认开启压缩后校验");
        let plan = draft.prepare().expect("默认计划");
        assert!(plan.verify);
        assert!(plan.summary().contains("校验"), "{}", plan.summary());

        draft.verify = false;
        let plan = draft.prepare().expect("关闭校验仍可准备");
        assert!(!plan.verify);
        assert!(!plan.summary().contains("校验"), "{}", plan.summary());
    }

    #[test]
    fn formats_have_expected_capabilities_and_extensions() {
        assert_eq!(Format::Zip.extension(), "zip");
        assert_eq!(Format::SevenZ.extension(), "7z");
        assert_eq!(Format::Tar.extension(), "tar");
        assert_eq!(Format::Gzip.extension(), "gz");
        assert_eq!(Format::Bzip2.extension(), "bz2");
        assert_eq!(Format::Xz.extension(), "xz");

        assert!(Format::Zip.auto_open());
        assert!(Format::SevenZ.auto_open());
        assert!(!Format::Tar.auto_open());
        assert!(!Format::Gzip.auto_open());
        assert!(!Format::Bzip2.auto_open());
        assert!(!Format::Xz.auto_open());

        for format in [Format::Gzip, Format::Bzip2, Format::Xz] {
            assert!(format.single_only(), "{} 必须只允许单文件", format.label());
        }
        for format in [Format::Zip, Format::SevenZ, Format::Tar] {
            assert!(!format.single_only());
        }
        assert!(Format::SevenZ.supports_solid());
        assert!(Format::SevenZ.supports_split());
        assert!(Format::Zip.supports_split());
        assert!(!Format::Tar.supports_split());
        assert!(!Format::Gzip.supports_split());
        assert_eq!(Level::Fast.mx(), 1);
        assert_eq!(Level::Standard.mx(), 5);
        assert_eq!(Level::Maximum.mx(), 9);
    }

    #[test]
    fn extensions_are_normalised_for_the_selected_format() {
        assert_eq!(
            with_format_extension(PathBuf::from("报表.zip"), Format::SevenZ),
            PathBuf::from("报表.7z")
        );
        assert_eq!(
            with_format_extension(PathBuf::from("报表.ZIP"), Format::Zip),
            PathBuf::from("报表.ZIP")
        );
        assert_eq!(
            with_format_extension(PathBuf::from("报表"), Format::Gzip),
            PathBuf::from("报表.gz")
        );
    }

    #[test]
    fn adding_inputs_prefills_a_free_destination() {
        let temp = scratch();
        let input = temp.path().join("报表.xlsx");
        std::fs::write(&input, b"newzip").unwrap();

        let mut draft = Draft::default();
        add_inputs(&mut draft, vec![input.clone()]);
        let first = temp.path().join("报表.zip");
        assert_eq!(
            draft.destination.as_ref(),
            Some(&first),
            "应按第一个输入预填"
        );
        assert!(draft.prefilled);
        assert!(!first.exists(), "只挑选名字，不创建文件");

        // 默认名已被占用时自动换序号。
        std::fs::write(&first, b"old").unwrap();
        prefill_destination(&mut draft);
        assert_eq!(draft.destination, Some(temp.path().join("报表 (2).zip")));
    }

    #[test]
    fn prefill_never_overrides_a_manual_choice_and_clears_with_inputs() {
        let temp = scratch();
        let input = temp.path().join("报告.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let manual = temp.path().join("我的名字.zip");

        let mut draft = Draft {
            inputs: vec![input],
            destination: Some(manual.clone()),
            ..Draft::default()
        };
        prefill_destination(&mut draft);
        assert_eq!(draft.destination, Some(manual), "用户选过的位置不能再改");
        assert!(!draft.prefilled);

        // 预填值跟着输入走：输入清空后预填值也清空。
        let mut draft = Draft::default();
        add_inputs(&mut draft, vec![temp.path().join("报告.txt")]);
        assert!(draft.destination.is_some());
        draft.inputs.clear();
        prefill_destination(&mut draft);
        assert!(draft.destination.is_none());
        assert!(!draft.prefilled);
        assert_eq!(
            draft.prepare().expect_err("没有输入必须拒绝"),
            "请至少添加一个要压缩的文件或文件夹"
        );
    }

    #[test]
    fn unique_destination_uses_the_selected_format_extension() {
        let temp = scratch();
        let input = temp.path().join("相册");
        std::fs::create_dir(&input).unwrap();
        assert_eq!(
            unique_destination(std::slice::from_ref(&input), Format::SevenZ),
            Some(temp.path().join("相册.7z"))
        );
        std::fs::write(temp.path().join("相册.7z"), b"old").unwrap();
        assert_eq!(
            unique_destination(&[input], Format::SevenZ),
            Some(temp.path().join("相册 (2).7z"))
        );
    }

    #[test]
    fn prepare_accepts_a_single_file_and_rejects_existing_target() {
        let temp = scratch();
        let input = temp.path().join("报告.txt");
        std::fs::write(&input, b"newzip").unwrap();
        let destination = temp.path().join("结果.zip");

        let mut draft = Draft {
            inputs: vec![input.clone()],
            destination: Some(destination.clone()),
            ..Draft::default()
        };
        let plan = draft.prepare().expect("有效草稿");
        assert_eq!(plan.inputs.len(), 1);
        assert_eq!(plan.format, Format::Zip);
        assert_eq!(
            plan.destination,
            canonical_destination(&destination).expect("规范目标")
        );
        assert!(plan.inputs[0].is_absolute());

        std::fs::write(&destination, b"old").unwrap();
        let error = draft.prepare().expect_err("不得覆盖已有文件");
        assert!(error.contains("已存在"), "{error}");
        assert_eq!(std::fs::read(&destination).unwrap(), b"old");
    }

    #[test]
    fn single_only_formats_reject_multiple_inputs_and_folders() {
        let temp = scratch();
        let a = temp.path().join("a.txt");
        let b = temp.path().join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let mut draft = Draft {
            inputs: vec![a.clone(), b],
            format: Format::Gzip,
            destination: Some(temp.path().join("out.gz")),
            ..Draft::default()
        };
        let error = draft.prepare().expect_err("多文件必须拒绝");
        assert!(error.contains("单个文件"), "{error}");

        let folder = temp.path().join("照片");
        std::fs::create_dir(&folder).unwrap();
        draft.inputs = vec![folder];
        let error = draft.prepare().expect_err("文件夹必须拒绝");
        assert!(error.contains("不能选择文件夹"), "{error}");
    }

    #[test]
    fn duplicate_top_level_names_are_rejected() {
        let temp = scratch();
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        let a = left.join("同名.txt");
        let b = right.join("同名.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let mut draft = Draft {
            inputs: vec![a, b],
            destination: Some(temp.path().join("out.zip")),
            ..Draft::default()
        };
        let error = draft.prepare().expect_err("同名顶层输入必须拒绝");
        assert!(error.contains("同名"), "{error}");
    }

    #[test]
    fn output_inside_input_tree_is_rejected() {
        let temp = scratch();
        let input = temp.path().join("素材");
        std::fs::create_dir(&input).unwrap();
        std::fs::write(input.join("a.txt"), b"a").unwrap();

        let mut draft = Draft {
            inputs: vec![input.clone()],
            destination: Some(input.join("out.7z")),
            format: Format::SevenZ,
            ..Draft::default()
        };
        let error = draft.prepare().expect_err("输出不得位于输入树内");
        assert!(error.contains("位于输入"), "{error}");
        assert!(!input.join("out.7z").exists());
    }

    #[test]
    fn split_size_is_validated_and_offered_for_zip_and_7z() {
        let mut draft = Draft {
            format: Format::SevenZ,
            split: "10".to_owned(),
            ..Draft::default()
        };
        assert_eq!(draft.split_mib().unwrap(), Some(10));

        draft.split = " 0 ".to_owned();
        assert!(draft.split_mib().is_err());
        draft.split = "1.5".to_owned();
        assert!(draft.split_mib().is_err());
        draft.split = "abc".to_owned();
        assert!(draft.split_mib().is_err());
        draft.split = MAX_SPLIT_MIB.to_string();
        assert_eq!(draft.split_mib().unwrap(), Some(MAX_SPLIT_MIB));
        draft.split = (MAX_SPLIT_MIB + 1).to_string();
        assert!(draft.split_mib().is_err());

        // ZIP 现在也支持数字分卷（原生 .zip.001 布局），同样的范围校验适用。
        draft.format = Format::Zip;
        draft.split = "10".to_owned();
        assert_eq!(draft.split_mib().unwrap(), Some(10));
        draft.split = "0".to_owned();
        assert!(draft.split_mib().is_err());

        // ZIP 分卷允许密码；非分卷 ZIP 仍拒绝。
        draft.split = "10".to_owned();
        assert!(draft.zip_split_password_allowed());
        draft.split.clear();
        assert!(!draft.zip_split_password_allowed());
        draft.split = "abc".to_owned();
        assert!(!draft.zip_split_password_allowed());

        // TAR/GZIP 等不支持分卷的格式直接忽略输入框。
        draft.format = Format::Tar;
        draft.split = "10".to_owned();
        assert_eq!(draft.split_mib().unwrap(), None);
    }

    #[test]
    fn zip_split_plan_uses_destination_directory_not_a_special_folder() {
        let mut draft = Draft {
            format: Format::Zip,
            split: "1".to_owned(),
            ..Draft::default()
        };
        let temp = scratch();
        let input = temp.path().join("in.bin");
        std::fs::write(&input, vec![9_u8; 10_000]).unwrap();
        draft.inputs = vec![input];
        let destination = temp.path().join("输出.zip");
        draft.destination = Some(destination.clone());
        let plan = draft.prepare().expect("ZIP 分卷草稿应可准备");
        assert_eq!(plan.split_mib, Some(1));
        assert!(!plan.classic_split, "默认仍是数字分卷");
        assert!(plan.volume_dir.is_none(), "ZIP 分卷直接写入目标目录");
        // 同名 .zip 整包存在时仍拒绝。
        std::fs::write(&destination, b"x").unwrap();
        assert!(draft.prepare().is_err(), "整包路径已存在必须拒绝");
    }

    #[test]
    fn zip_classic_split_flag_bounds_and_plan() {
        let temp = scratch();
        let input = temp.path().join("in.bin");
        std::fs::write(&input, vec![7_u8; 10_000]).unwrap();
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::Zip,
            split: "1".to_owned(),
            classic: true,
            destination: Some(temp.path().join("传统.zip")),
            ..Draft::default()
        };
        let plan = draft.prepare().expect("传统分卷草稿应可准备");
        assert_eq!(plan.split_mib, Some(1));
        assert!(plan.classic_split);
        assert!(plan.volume_dir.is_none(), "传统分卷同样直接写入目标目录");
        // 传统布局的单卷上限比数字分卷严格：超过 4095 MiB 报错并引导取消勾选。
        draft.split = (MAX_CLASSIC_MIB + 1).to_string();
        let error = draft.split_mib().expect_err("传统单卷必须小于 4 GiB");
        assert!(error.contains("传统分卷"), "{error}");
        // 关掉传统勾选后同一数字仍可按数字分卷使用。
        draft.classic = false;
        assert_eq!(draft.split_mib().unwrap(), Some(MAX_CLASSIC_MIB + 1));
        // 未填大小则 classic 勾选不生效，保持普通计划。
        draft.classic = true;
        draft.split.clear();
        let plan = draft.prepare().expect("不分卷时传统勾选应忽略");
        assert!(!plan.classic_split);

        // ZIP 分卷带密码：计划应携带密码，且 encrypt_names 被强制为 false。
        draft.classic = false;
        draft.split = "1".to_owned();
        draft.password.enabled = true;
        draft.password.encrypt_names = true;
        draft.password.secret.text = "分卷秘密".to_owned();
        draft.password.confirm.text = "分卷秘密".to_owned();
        let plan = draft.prepare().expect("ZIP 数字分卷可带密码");
        assert_eq!(plan.password.as_ref().unwrap().secret.expose(), "分卷秘密");
        assert!(
            !plan.password.as_ref().unwrap().encrypt_names,
            "ZIP 分卷不支持加密文件名"
        );
        assert!(draft.password.secret.text.is_empty());
        assert!(draft.password.confirm.text.is_empty());
    }

    #[test]
    fn command_arguments_harden_wildcards_and_separator() {
        let plan = Plan {
            inputs: vec![PathBuf::from("C:/输入/a.txt")],
            format: Format::SevenZ,
            level: Level::Maximum,
            solid: true,
            split_mib: Some(10),
            classic_split: false,
            verify: true,
            password: None,
            destination: PathBuf::from("C:/输出/结果.7z"),
            volume_dir: Some(PathBuf::from("C:/输出/结果")),
        };
        let (args, stdin_password) = add_args(
            &plan,
            Path::new("C:/输出/临时/结果.7z"),
            &[OsString::from("a.txt")],
        );
        assert!(stdin_password.is_none(), "无密码计划不写 stdin");
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(text.contains(&"-spd".to_owned()), "{text:?}");
        assert!(text.contains(&"-mx=9".to_owned()), "{text:?}");
        assert!(text.contains(&"-ms=on".to_owned()), "{text:?}");
        assert!(text.contains(&"-v10m".to_owned()), "{text:?}");
        let separator = text.iter().position(|arg| arg == "--").expect("--");
        assert_eq!(
            text.get(separator + 1).map(String::as_str),
            Some("C:/输出/临时/结果.7z")
        );
        assert_eq!(text.last().map(String::as_str), Some("a.txt"));

        let (test, test_stdin) = test_args(Path::new("C:/输出/临时/结果.7z"), None);
        assert!(test_stdin.is_none(), "无密码自测不写 stdin");
        let test: Vec<String> = test
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(test.contains(&"-spd".to_owned()), "{test:?}");
        assert_eq!(test.first().map(String::as_str), Some("t"));
        assert_eq!(
            test.last().map(String::as_str),
            Some("C:/输出/临时/结果.7z")
        );
    }

    #[test]
    fn volume_directory_uses_target_stem() {
        assert_eq!(
            volume_directory(Path::new("C:/输出/备份.7z")).unwrap(),
            PathBuf::from("C:/输出").join("备份")
        );
    }

    #[test]
    fn only_at_prefixed_top_names_are_rejected() {
        let temp = scratch();
        let bad = temp.path().join("@清单.txt");
        std::fs::write(&bad, b"data").unwrap();
        let mut draft = Draft {
            inputs: vec![bad],
            destination: Some(temp.path().join("out.zip")),
            ..Draft::default()
        };
        let error = draft.prepare().expect_err("@ 名称必须拒绝");
        assert!(error.contains('@'), "{error}");

        let good = temp.path().join("-普通.txt");
        std::fs::write(&good, b"data").unwrap();
        draft.inputs = vec![good];
        assert!(draft.prepare().is_ok(), "短横线名称可由 -- 保护，不应拒绝");
    }

    #[test]
    fn path_containment_respects_component_boundaries() {
        assert!(path_contains(
            Path::new("/tmp/输入"),
            Path::new("/tmp/输入/子目录/a.txt")
        ));
        assert!(path_contains(
            Path::new("/tmp/输入"),
            Path::new("/tmp/输入")
        ));
        assert!(!path_contains(
            Path::new("/tmp/输入"),
            Path::new("/tmp/输入2/a.txt")
        ));
        assert!(!path_contains(Path::new(""), Path::new("/tmp/a")));
    }

    #[test]
    fn install_never_overwrites_an_existing_file() {
        let temp = scratch();
        let source = temp.path().join("new.bin");
        let destination = temp.path().join("target.bin");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&destination, b"old").unwrap();

        assert!(install_file_no_replace(&source, &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"old");
        assert!(source.exists(), "失败时不应删除源文件");

        std::fs::remove_file(&destination).unwrap();
        install_file_no_replace(&source, &destination).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        assert!(!source.exists());
    }

    #[test]
    fn volume_names_are_sorted_and_must_be_contiguous() {
        let temp = scratch();
        let base = "备份.7z";
        for suffix in ["002", "001", "003"] {
            std::fs::write(temp.path().join(format!("{base}.{suffix}")), b"x").unwrap();
        }
        std::fs::write(temp.path().join("无关.log"), b"x").unwrap();

        let volumes = collect_volumes(temp.path(), base).expect("连续分卷");
        assert_eq!(volumes.len(), 3);
        assert!(volumes[0].to_string_lossy().ends_with(".001"));
        assert!(volumes[2].to_string_lossy().ends_with(".003"));

        std::fs::remove_file(temp.path().join(format!("{base}.002"))).unwrap();
        assert!(collect_volumes(temp.path(), base).is_err());
    }

    #[test]
    fn secret_string_debug_and_display_never_leak_the_password() {
        let secret = SecretString::validate("s3cret-确认", "s3cret-确认").expect("合法密码");
        let debug = format!("{secret:?}");
        let display = format!("{secret}");
        assert!(!debug.contains("s3cret"), "{debug}");
        assert!(!display.contains("s3cret"), "{display}");
        assert!(debug.contains("redacted"), "{debug}");
        assert!(display.contains("redacted"), "{display}");
        assert_eq!(secret.expose(), "s3cret-确认");
    }

    #[test]
    fn plan_debug_redacts_the_password() {
        let plan = Plan {
            inputs: Vec::new(),
            format: Format::SevenZ,
            level: Level::Standard,
            solid: true,
            split_mib: None,
            classic_split: false,
            verify: true,
            password: Some(PasswordSpec {
                secret: SecretString::validate("pw-value", "pw-value").unwrap(),
                encrypt_names: true,
            }),
            destination: PathBuf::from("C:/输出/结果.7z"),
            volume_dir: None,
        };
        let text = format!("{plan:?}");
        assert!(!text.contains("pw-value"), "{text}");
        assert!(text.contains("redacted"), "{text}");
        // 摘要只说明加密状态，不泄露秘密。
        let summary = plan.summary();
        assert!(summary.contains("加密（含文件名）"), "{summary}");
        assert!(!summary.contains("pw-value"), "{summary}");
    }

    #[test]
    fn password_validation_rejects_bad_inputs() {
        assert!(SecretString::validate("", "").is_err(), "空密码必须拒绝");
        assert!(
            SecretString::validate("same", "other").is_err(),
            "确认不一致必须拒绝"
        );
        for bad in ["line\nbreak", "line\rbreak", "nul\0byte"] {
            let error = SecretString::validate(bad, bad).expect_err("换行与空字节必须拒绝");
            assert!(
                error.contains("换行") || error.contains("空字节"),
                "{error}"
            );
        }

        let long = "あ".repeat(MAX_PASSWORD_BYTES / 3 + 1);
        assert!(
            SecretString::validate(&long, &long).is_err(),
            "超过字节上限必须拒绝"
        );
        let boundary = "a".repeat(MAX_PASSWORD_BYTES);
        assert!(SecretString::validate(&boundary, &boundary).is_ok());
    }

    #[test]
    fn seeded_sample_passwords_round_trip_and_stay_redacted() {
        // 简单可复现的伪随机序列（xorshift，非敏感样例）：字节全部避开
        // 换行与 NUL，保证长度在上限内；校验、暴露、Debug 脱敏必须一致成立。
        let mut state = 0x2545_F491_u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % 94) as u8 + 0x21
        };
        for length in [1_usize, 7, 64, MAX_PASSWORD_BYTES] {
            let bytes: Vec<u8> = (0..length).map(|_| next()).collect();
            let text = String::from_utf8(bytes).expect("样例必须是合法 UTF-8");
            let secret = SecretString::validate(&text, &text)
                .unwrap_or_else(|error| panic!("样例 {length} 字节应通过：{error}"));
            assert_eq!(secret.expose(), text);
            assert!(
                !format!("{secret:?}").contains(text.as_str()),
                "Debug 不得含明文"
            );
        }
    }

    #[test]
    fn password_flags_use_bare_switch_and_never_carry_the_value() {
        let plan = Plan {
            inputs: vec![PathBuf::from("C:/输入/a.txt")],
            format: Format::SevenZ,
            level: Level::Standard,
            solid: true,
            split_mib: Some(10),
            classic_split: false,
            verify: true,
            password: Some(PasswordSpec {
                secret: SecretString::validate("管道密码pw", "管道密码pw").unwrap(),
                encrypt_names: true,
            }),
            destination: PathBuf::from("C:/输出/结果.7z"),
            volume_dir: Some(PathBuf::from("C:/输出/结果")),
        };
        let (args, stdin) = add_args(
            &plan,
            Path::new("C:/临时/结果.7z"),
            &[OsString::from("a.txt")],
        );
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert_eq!(stdin, Some("管道密码pw"), "密码经 stdin 传递");
        assert!(text.iter().any(|arg| arg == "-p"), "{text:?}");
        assert!(text.iter().any(|arg| arg == "-mhe=on"), "{text:?}");
        assert!(text.contains(&"-v10m".to_owned()), "密码必须保留分卷开关");
        for arg in &text {
            assert!(!arg.contains("管道密码pw"), "命令行参数不得携带密码：{arg}");
            assert!(!arg.starts_with("-p") || arg == "-p", "只允许裸 -p：{arg}");
        }

        let (test, test_stdin) = test_args(Path::new("C:/临时/结果.7z"), plan.password.as_ref());
        let test: Vec<String> = test
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(test_stdin, Some("管道密码pw"), "自测用 stdin 单行密码");
        assert!(!test.iter().any(|arg| arg == "-p"), "{test:?}");
        assert!(
            !test.iter().any(|arg| arg == "-mhe=on"),
            "自测不需要 -mhe：{test:?}"
        );
        for arg in &test {
            assert!(!arg.contains("管道密码pw"), "自测命令行不得携带密码：{arg}");
        }

        // 不带加密文件名时：只有裸 -p，没有 -mhe=on。
        let plain = Plan {
            password: Some(PasswordSpec {
                secret: SecretString::validate("只加密数据", "只加密数据").unwrap(),
                encrypt_names: false,
            }),
            ..plan
        };
        let (plain_args, plain_stdin) = add_args(
            &plain,
            Path::new("C:/临时/结果.7z"),
            &[OsString::from("a.txt")],
        );
        assert_eq!(plain_stdin, Some("只加密数据"));
        assert!(!plain_args.is_empty());
        let plain: Vec<String> = plain_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(plain.iter().any(|arg| arg == "-p"), "{plain:?}");
        assert!(
            !plain.iter().any(|arg| arg == "-mhe=on"),
            "未勾选加密文件名时不得传 -mhe：{plain:?}"
        );
    }

    #[test]
    fn non_7z_formats_never_receive_password_arguments() {
        let temp = scratch();
        std::fs::write(temp.path().join("a.txt"), b"a").unwrap();
        let mut draft = Draft {
            inputs: vec![temp.path().join("a.txt")],
            format: Format::Zip,
            destination: Some(temp.path().join("out.zip")),
            ..Draft::default()
        };
        // 用户在 ZIP 上勾选密码也必须拒绝执行并清零输入。
        draft.password.enabled = true;
        draft.password.encrypt_names = true;
        draft.password.secret.text = "不该出现".to_owned();
        draft.password.confirm.text = "不该出现".to_owned();
        let plan = draft.prepare().expect("非 7Z 忽略密码仍可压缩");
        assert!(plan.password.is_none(), "非 7Z 计划不得携带密码");
        assert!(draft.password.secret.text.is_empty(), "输入框必须清零");
        assert!(draft.password.confirm.text.is_empty());
        assert!(!draft.password.enabled);

        let (args, stdin) = add_args(
            &plan,
            Path::new("C:/临时/out.zip"),
            &[OsString::from("a.txt")],
        );
        assert!(stdin.is_none());
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!text.iter().any(|arg| arg == "-p"), "{text:?}");
        assert!(!text.iter().any(|arg| arg.starts_with("-p")), "{text:?}");
        assert!(!text.iter().any(|arg| arg == "-mhe=on"), "{text:?}");
    }

    #[test]
    fn zip_split_password_prepares_plan_and_clears_input() {
        let temp = scratch();
        let input = temp.path().join("in.bin");
        std::fs::write(&input, vec![5_u8; 10_000]).unwrap();
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::Zip,
            split: "1".to_owned(),
            destination: Some(temp.path().join("加密分卷.zip")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.encrypt_names = true;
        draft.password.secret.text = "分卷密码pw".to_owned();
        draft.password.confirm.text = "分卷密码pw".to_owned();
        let plan = draft.prepare().expect("ZIP 分卷带密码应可准备");
        assert_eq!(
            plan.password.as_ref().unwrap().secret.expose(),
            "分卷密码pw"
        );
        assert!(
            !plan.password.as_ref().unwrap().encrypt_names,
            "ZIP 分卷强制不加密文件名"
        );
        assert!(draft.password.secret.text.is_empty());
        assert!(draft.password.confirm.text.is_empty());

        // 传统分卷同样允许密码。
        let mut draft = Draft {
            inputs: vec![temp.path().join("in.bin")],
            format: Format::Zip,
            split: "1".to_owned(),
            classic: true,
            destination: Some(temp.path().join("传统加密分卷.zip")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.secret.text = "传统密码".to_owned();
        draft.password.confirm.text = "传统密码".to_owned();
        let plan = draft.prepare().expect("ZIP 传统分卷带密码应可准备");
        assert_eq!(plan.password.as_ref().unwrap().secret.expose(), "传统密码");
        assert!(plan.classic_split);
    }

    #[test]
    fn zip_split_password_mismatch_is_rejected_before_files() {
        let temp = scratch();
        let input = temp.path().join("in.bin");
        std::fs::write(&input, b"a").unwrap();
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::Zip,
            split: "1".to_owned(),
            destination: Some(temp.path().join("out.zip")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.secret.text = "left".to_owned();
        draft.password.confirm.text = "right".to_owned();
        let error = draft.prepare().expect_err("两次密码不一致必须拒绝");
        assert!(error.contains("不一致"), "{error}");
        assert_eq!(draft.password.secret.text, "left");
        assert_eq!(draft.password.confirm.text, "right");
    }

    #[test]
    fn zip_split_without_password_prepares_empty() {
        let temp = scratch();
        let input = temp.path().join("in.bin");
        std::fs::write(&input, b"a").unwrap();
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::Zip,
            split: "1".to_owned(),
            destination: Some(temp.path().join("普通分卷.zip")),
            ..Draft::default()
        };
        let plan = draft.prepare().expect("无密码分卷应可准备");
        assert!(plan.password.is_none());
        assert!(draft.password.secret.text.is_empty());
    }

    #[test]
    fn draft_rejects_mismatched_password_before_touching_files() {
        let temp = scratch();
        let input = temp.path().join("a.txt");
        std::fs::write(&input, b"a").unwrap();
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::SevenZ,
            destination: Some(temp.path().join("out.7z")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.secret.text = "left".to_owned();
        draft.password.confirm.text = "right".to_owned();
        let error = draft.prepare().expect_err("两次密码不一致必须拒绝");
        assert!(error.contains("不一致"), "{error}");
        // 校验失败时保留输入，方便用户改正（仅确认框内容原样）。
        assert_eq!(draft.password.secret.text, "left");
        assert_eq!(draft.password.confirm.text, "right");

        draft.password.confirm.text = "left".to_owned();
        let plan = draft.prepare().expect("一致的密码应通过");
        assert_eq!(
            plan.password.as_ref().expect("有密码").secret.expose(),
            "left"
        );
        assert!(
            draft.password.secret.text.is_empty(),
            "取用后输入框必须清零"
        );
        assert!(draft.password.confirm.text.is_empty());
    }

    #[test]
    fn normal_directory_tree_is_accepted() {
        let temp = scratch();
        let root = temp.path().join("资料");
        std::fs::create_dir_all(root.join("子目录")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("子目录").join("b.txt"), b"b").unwrap();

        let cancel = AtomicBool::new(false);
        validate_tree(&root, &cancel).expect("普通目录树应通过");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_in_directory_tree_is_rejected() {
        use std::os::unix::fs::symlink;

        let temp = scratch();
        let root = temp.path().join("资料");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(temp.path().join("外部.txt"), b"outside").unwrap();
        symlink(temp.path().join("外部.txt"), root.join("链接.txt")).unwrap();

        let cancel = AtomicBool::new(false);
        let error = validate_tree(&root, &cancel).expect_err("链接必须拒绝");
        assert!(matches!(error, JobError::Failed(_)));
    }
}

#[cfg(test)]
mod real_engine_tests {
    use super::*;

    fn chinese_tree(root: &Path) -> PathBuf {
        let dir = root.join("中文素材");
        std::fs::create_dir_all(dir.join("子目录")).unwrap();
        std::fs::write(dir.join("说明.txt"), "第一份中文内容\n".repeat(64)).unwrap();
        std::fs::write(
            dir.join("子目录").join("数据.txt"),
            "第二份中文内容\n".repeat(64),
        )
        .unwrap();
        dir
    }

    fn chinese_file(root: &Path) -> PathBuf {
        let file = root.join("单文件中文.txt");
        std::fs::write(&file, "单文件中文内容\n".repeat(64)).unwrap();
        file
    }

    fn large_binary(root: &Path) -> PathBuf {
        let path = root.join("大文件.bin");
        let mut state = 0x9E37_79B9_u32;
        let mut data = vec![0_u8; 2 * 1024 * 1024 + 512 * 1024];
        for byte in &mut data {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        std::fs::write(&path, data).unwrap();
        path
    }

    fn run(plan: &Plan) -> Outcome {
        let (tx, _rx) = mpsc::channel::<Event>();
        let cancel = AtomicBool::new(false);
        let ctx = egui::Context::default();
        execute(plan, &tx, &cancel, &ctx).map_err(|error| match error {
            JobError::Cancelled => "已取消".to_owned(),
            JobError::Failed(message) => message,
        })
    }

    #[test]
    #[ignore = "requires 7z.exe and 7z.dll next to test binary"]
    fn real_engine_produces_all_formats_and_split_volumes() {
        let temp = tempfile::tempdir().unwrap();
        let tree = chinese_tree(temp.path());
        let file = chinese_file(temp.path());

        for format in Format::ALL {
            let inputs = if format.single_only() {
                vec![file.clone()]
            } else {
                vec![tree.clone()]
            };
            let destination =
                temp.path()
                    .join(format!("真实{}.{}", format.label(), format.extension()));
            let mut draft = Draft {
                inputs,
                format,
                level: Level::Maximum,
                solid: true,
                destination: Some(destination),
                ..Draft::default()
            };
            let plan = draft.prepare().expect("真实草稿应能生成计划");
            run(&plan).expect("真实 7z 引擎应完成压缩");

            let metadata = std::fs::metadata(&plan.destination).expect("产物必须存在");
            assert!(metadata.is_file(), "{} 产物必须是文件", format.label());
            assert!(metadata.len() > 0, "{} 产物不能为空", format.label());

            if matches!(format, Format::Zip | Format::SevenZ) {
                newzip::test(&plan.destination).expect("NewZip 应能读取并校验产物");
            }
        }

        let destination = temp.path().join("真实分卷.7z");
        let mut draft = Draft {
            inputs: vec![large_binary(temp.path())],
            format: Format::SevenZ,
            level: Level::Standard,
            solid: true,
            split: "1".to_owned(),
            destination: Some(destination),
            ..Draft::default()
        };
        let plan = draft.prepare().expect("分卷草稿应能生成计划");
        let outcome = run(&plan).expect("真实 7z 引擎应完成分卷压缩");
        assert!(outcome.1.as_ref().is_some_and(|path| path.is_file()));

        let volume_dir = plan.volume_dir.clone().expect("分卷专用目录");
        let volumes: Vec<PathBuf> = std::fs::read_dir(&volume_dir)
            .expect("分卷目录必须存在")
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .collect();
        assert!(
            volumes.len() > 1,
            "2.5 MiB 输入按 1 MiB 分卷应生成多卷，实际 {} 卷",
            volumes.len()
        );
        for volume in &volumes {
            let metadata = std::fs::metadata(volume).unwrap();
            assert!(metadata.len() > 0, "分卷 {} 不能为空", volume.display());
        }
        assert!(!plan.destination.exists(), "分卷结果不应留下单文件");
    }

    #[test]
    fn native_zip_split_with_password_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let input = large_binary(temp.path());
        let password = "原生分卷密码-秘密";
        let wrong = "原生分卷密码-错误";

        // 数字分卷走原生路径（other.rs 合并），不依赖随包 7z。
        let mut draft = Draft {
            inputs: vec![input],
            format: Format::Zip,
            split: "1".to_owned(),
            destination: Some(temp.path().join("数字加密.zip")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.secret.text = password.to_owned();
        draft.password.confirm.text = password.to_owned();
        let plan = draft.prepare().expect("数字分卷加密草稿应可准备");
        let outcome = run(&plan).expect("原生数字分卷加密应成功");
        assert!(outcome.1.is_some());

        let first = plan.destination.with_file_name("数字加密.zip.001");
        assert!(first.exists(), "首卷应存在");
        assert!(
            newzip::test_with_password(&first, Some(wrong)).is_err(),
            "错误密码必须被拒绝"
        );
        newzip::test_with_password(&first, Some(password)).expect("正确密码应校验成功");
    }

    #[test]
    #[ignore = "classic split verification routes through 7z.exe and 7z.dll"]
    fn native_classic_zip_split_with_password_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let input = large_binary(temp.path());
        let password = "传统分卷密码-秘密";
        let wrong = "传统分卷密码-错误";

        let mut draft = Draft {
            inputs: vec![input],
            format: Format::Zip,
            split: "1".to_owned(),
            classic: true,
            destination: Some(temp.path().join("传统加密.zip")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.secret.text = password.to_owned();
        draft.password.confirm.text = password.to_owned();
        let plan = draft.prepare().expect("传统分卷加密草稿应可准备");
        let outcome = run(&plan).expect("原生传统分卷加密应成功");
        assert!(outcome.1.is_some());

        let zip_volume = plan.destination.clone();
        assert!(zip_volume.exists(), "传统分卷 .zip 应存在");
        assert!(
            newzip::test_with_password(&zip_volume, Some(wrong)).is_err(),
            "错误密码必须被拒绝"
        );
        newzip::test_with_password(&zip_volume, Some(password)).expect("正确密码应校验成功");
    }

    #[test]
    #[ignore = "requires 7z.exe and 7z.dll next to test binary"]
    fn real_engine_encrypted_names_require_password() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("隐藏名称.txt");
        std::fs::write(&input, "需要保护的内容\n".repeat(16)).unwrap();

        // 口令只在测试进程内临时构造，不写入日志或命令行。
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let password = format!("pw-{stamp}-秘密");
        let wrong = format!("{password}-错误");

        let mut draft = Draft {
            inputs: vec![input],
            format: Format::SevenZ,
            level: Level::Standard,
            solid: true,
            destination: Some(temp.path().join("加密.7z")),
            ..Draft::default()
        };
        draft.password.enabled = true;
        draft.password.encrypt_names = true;
        draft.password.secret.text = password.clone();
        draft.password.confirm.text = password.clone();
        let plan = draft.prepare().expect("加密草稿应能生成计划");
        run(&plan).expect("真实 7z 引擎应完成加密压缩");

        // 加密文件名后，无密码不能列出条目。
        assert!(
            newzip::list(&plan.destination).is_err(),
            "隐藏文件名时无密码不得列出"
        );
        // 错误密码必须被拒绝。
        assert!(
            newzip::test_with_password(&plan.destination, Some(&wrong)).is_err(),
            "错误密码必须被拒绝"
        );
        // 正确密码验证成功。
        newzip::test_with_password(&plan.destination, Some(&password)).expect("正确密码应验证成功");
    }
}
