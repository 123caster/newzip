//! 桌面任务面板：压缩、混合内容处理、批量解压与校验。
//!
//! 入口方法（[`Jobs::pack`] / [`Jobs::mixed`] / [`Jobs::extract`] / [`Jobs::verify`]）
//! 只登记草稿，不打开任何系统对话框，也不启动后台线程。真正的界面在每帧由
//! 上层调用 [`Jobs::show`] 时绘制。`rfd` 文件选择器只会在用户点击按钮时出现，
//! 因此测试可以完全通过纯状态驱动本模块。
//!
//! 批量解压只为每个压缩包**挑选**一个尚不存在的文件夹名，绝不预先 `create_dir`：
//! 底层解压在成功后原子地发布目标目录，因此目标已存在（含悬挂链接）时不会被触碰，
//! 失败、跳过或取消也绝不会删除已有路径。同名冲突按用户选择的策略处理：默认自动
//! 编号并保留已有文件夹，也可跳过该项或报错停止，任何策略都不覆盖已有内容。
//!
//! 密码只存在于本次进程内存中：输入框用 [`zeroize`] 清理，提交后立刻转移给
//! 后台线程，错误提示与进度事件都不包含密码，也没有任何持久化或日志输出。
//!
//! 「逐包校验后永久删除原包」默认关闭、也不记忆：必须在批量解压弹窗里手动勾选、
//! 逐个核对本批待处理的绝对路径，并原样输入确认词才允许开始。勾选后每个
//! [`ItemOp::Extract`] 都在真正解压前先锁定原包（[`verified::begin`]）；只有
//! 解压成功之后，才用同一个正确密码复核并删除。拿不到锁、解压失败、被跳过或
//! 取消都只解压并保留原包，绝不删除任何文件。

#[path = "verified.rs"]
mod verified;

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Margin, RichText, ScrollArea, Sense, Stroke, Vec2,
};
use zeroize::{Zeroize, Zeroizing};

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);
const PALE: Color32 = Color32::from_rgb(0xF4, 0xF8, 0xFF);
const PALE_BLUE: Color32 = Color32::from_rgb(0xEA, 0xF3, 0xFE);
const ERROR: Color32 = Color32::from_rgb(0xC2, 0x4A, 0x35);

/// 目标目录重名时最多尝试的序号数量。
const MAX_NAME_ATTEMPTS: usize = 10_000;
/// 单个项目允许的密码尝试次数，防止后台线程陷入无限循环。
const MAX_PASSWORD_TRIES: usize = 6;
/// 永久删除原包时必须由用户原样输入的确认词。
const PURGE_CONFIRMATION: &str = "删除原包";
/// 勾选永久删除原包时必须逐条展示的警告。
const PURGE_WARNINGS: [&str; 5] = [
    "删除不经回收站，也没有任何备份，删除后无法通过「还原」找回。",
    "取消只能阻止尚未开始的压缩包，已经删除的原包无法恢复。",
    "只处理本机磁盘上的单卷 .zip、.7z、.rar；网络路径、分卷、链接、硬链接与\
     其它格式一律只解压并保留原包。",
    "每个包解压后会重新完整校验压缩包，并逐文件比对大小与内容摘要。",
    "只有上面的复核全部通过才会删除，任何一步失败都会保留原包。",
];
/// 删除警告框的背景色。
const WARN_BG: Color32 = Color32::from_rgb(0xFD, 0xF3, 0xF0);
/// 删除授权输入框的普通边框色；输入正确后改用 [`TEAL`] 提示已授权。
const CONFIRM_BORDER: Color32 = Color32::from_rgb(0xC8, 0xD3, 0xDF);
/// 已勾选并授权永久删除时，开始按钮的危险色。
const DANGER: Color32 = Color32::from_rgb(0xB3, 0x2D, 0x2D);
/// 主按钮不可用时的灰色底与边框，让它一眼看出不能点击。
const DISABLED_BG: Color32 = Color32::from_rgb(0xDF, 0xE4, 0xEA);
const DISABLED_BORDER: Color32 = Color32::from_rgb(0xC5, 0xCE, 0xD8);

// ---------------------------------------------------------------------------
// 公共入口
// ---------------------------------------------------------------------------

/// 桌面任务面板的状态机。
///
/// 同一时间最多显示一个模态框：密码提示优先于进度，进度优先于完成报告，
/// 报告优先于尚未开始的草稿。
#[derive(Default)]
pub(crate) struct Jobs {
    draft: Option<Draft>,
    worker: Option<Worker>,
    prompt: Option<Prompt>,
    progress: Progress,
    report: Option<Report>,
}

impl Jobs {
    /// 登记“压缩”草稿。只更新状态，不弹对话框、不启动线程。
    pub fn pack(&mut self, inputs: Vec<PathBuf>) {
        self.begin(Draft::Pack(PackDraft::new(inputs)));
    }

    /// 登记“混合内容”草稿，由界面询问全部打包还是只解压压缩包。
    pub fn mixed(&mut self, inputs: Vec<PathBuf>) {
        self.begin(Draft::Mixed(MixedDraft::new(inputs)));
    }

    /// 登记“批量解压”草稿，非压缩包会作为跳过内容列出。
    pub fn extract(&mut self, inputs: Vec<PathBuf>) {
        let (archives, skipped) = split_mixed(&inputs);
        self.begin(Draft::Extract(ExtractDraft::new(archives, skipped)));
    }

    /// 登记“整包解压当前已成功列出的压缩包”草稿。
    ///
    /// 只供界面在压缩包已经成功列出条目之后调用：此时路径已被 [`newzip::list`]
    /// 证明是可读取的压缩包（包括 ZIP 型 `.exe` 自解压包），因此**不再按扩展名
    /// 识别**，也不会把它当作跳过项。本方法同样只登记状态，不打开对话框、不启动
    /// 线程，更不会执行任何 EXE。拖入的普通 `.exe` 仍走 [`Self::extract`] 的
    /// 扩展名识别，作为普通文件处理。
    pub fn extract_loaded(&mut self, archive: PathBuf) {
        self.begin(Draft::Extract(ExtractDraft::loaded(archive)));
    }

    /// 登记“校验”草稿。
    pub fn verify(&mut self, input: PathBuf) {
        self.begin(Draft::Verify(VerifyDraft { input }));
    }

    /// 是否有未关闭的草稿、后台任务、密码提示或完成报告。
    pub fn active(&self) -> bool {
        self.draft.is_some()
            || self.worker.is_some()
            || self.prompt.is_some()
            || self.report.is_some()
    }

    /// 仅供测试：当前解压草稿里登记的压缩包（不含跳过项）。
    #[cfg(test)]
    pub(crate) fn draft_extract_archives(&self) -> Option<Vec<PathBuf>> {
        match self.draft.as_ref()? {
            Draft::Extract(extract) => Some(extract.archives.clone()),
            _ => None,
        }
    }

    /// 每帧调用。返回 `Some` 表示用户已经关闭完成报告：
    ///
    /// * `Ok((消息, 可选的新压缩包路径))`：全部成功；路径供上层打开。
    /// * `Err(消息)`：失败、部分失败或用户取消了剩余任务，消息中保留已成功项。
    ///
    /// 草稿被用户取消、或任务仍在进行时返回 `None`。本方法不会主动弹出
    /// 系统文件对话框，只有在用户点击「选择…」按钮时才调用 `rfd`。
    pub fn show(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<Result<(String, Option<PathBuf>), String>> {
        self.poll(ctx);

        if self.prompt.is_some() {
            self.show_password(ctx);
        } else if self.worker.is_some() {
            self.show_progress(ctx);
        } else if self.report.is_some() {
            return self.show_report(ctx);
        } else if self.draft.is_some() {
            self.show_draft(ctx);
        }
        None
    }

    fn begin(&mut self, draft: Draft) {
        // 任务运行中或完成报告尚未确认时，不覆盖既有状态。
        if self.worker.is_none() && self.report.is_none() && self.prompt.is_none() {
            self.draft = Some(draft);
            self.progress = Progress::default();
        }
    }

    fn start(&mut self, ctx: &egui::Context, task: Task) {
        if self.worker.is_some() {
            return;
        }

        let total = task.total();
        let title = task.action_label();
        let (tx, rx) = channel();
        let events = tx.clone();
        let (answer_tx, answer_rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let thread_ctx = ctx.clone();

        self.draft = None;
        self.report = None;
        self.prompt = None;
        self.progress = Progress {
            done: 0,
            total,
            label: "准备中…".to_owned(),
        };
        self.worker = Some(Worker {
            rx,
            answer: answer_tx,
            cancel,
            title,
        });

        std::thread::spawn(move || {
            // 后台线程即使意外 panic 也必须回传一个结果，避免界面永远卡在进度框。
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_task(task, &events, &answer_rx, worker_cancel, &thread_ctx)
            }));
            let result = match result {
                Ok(result) => result,
                Err(_) => BatchResult {
                    total,
                    failures: vec!["后台任务意外终止".to_owned()],
                    ..BatchResult::default()
                },
            };
            let _ = tx.send(Event::Finished(result));
            thread_ctx.request_repaint();
        });
        ctx.request_repaint();
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(worker) = &self.worker {
            while let Ok(event) = worker.rx.try_recv() {
                events.push(event);
            }
        }

        let had_events = !events.is_empty();
        for event in events {
            match event {
                Event::Progress { done, total, label } => {
                    self.progress = Progress { done, total, label };
                }
                Event::NeedPassword {
                    index,
                    total,
                    name,
                    can_reuse,
                    retry,
                } => {
                    self.progress.label = format!("等待输入密码：{name}");
                    self.prompt = Some(Prompt::new(index, total, name, can_reuse, retry));
                }
                Event::Finished(result) => {
                    self.worker = None;
                    self.prompt = None;
                    self.progress = Progress::default();
                    self.report = Some(Report::from_result(result));
                }
            }
        }
        if had_events {
            ctx.request_repaint();
        }
    }

    fn request_cancel(&mut self) {
        if let Some(worker) = &self.worker {
            worker.cancel.store(true, Ordering::SeqCst);
        }
        if self.prompt.is_some() {
            self.prompt = None;
            self.submit_answer(Answer::Cancel);
        }
    }

    fn submit_answer(&mut self, answer: Answer) {
        if let Some(worker) = &self.worker {
            let _ = worker.answer.send(answer);
        }
    }

    fn show_draft(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.draft.take() else {
            return;
        };

        let action = match &mut draft {
            Draft::Pack(pack) => render_pack(ctx, pack),
            Draft::Mixed(mixed) => render_mixed(ctx, mixed),
            Draft::Extract(extract) => render_extract(ctx, extract),
            Draft::Verify(verify) => render_verify(ctx, verify),
        };

        match action {
            DraftAction::Keep => self.draft = Some(draft),
            DraftAction::Close => {}
            DraftAction::Replace(next) => self.draft = Some(next),
            DraftAction::Start(task) => self.start(ctx, task),
        }
    }

    fn show_progress(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let title = worker.title;
        let done = self.progress.done;
        let total = self.progress.total;
        let label = self.progress.label.clone();

        let mut cancel = false;
        modal(ctx, "newzip.jobs.progress", 500.0, |ui| {
            heading(ui, title, &format!("共 {total} 项，逐个处理"));
            let fraction = if total == 0 {
                0.0
            } else {
                (done as f32 / total as f32).clamp(0.0, 1.0)
            };
            ui.add(egui::ProgressBar::new(fraction).text(format!("{done} / {total}")));
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(if label.is_empty() {
                        "准备中…".to_owned()
                    } else {
                        label
                    })
                    .size(12.5)
                    .color(MUTED),
                )
                .truncate(),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if secondary(ui, "取消剩余任务").clicked() {
                    cancel = true;
                }
                note(ui, "当前项目完成后停止，已完成的结果会保留");
            });
        });

        if cancel {
            self.request_cancel();
            self.progress.label = "正在取消剩余任务…".to_owned();
        }
    }

    fn show_password(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.prompt.take() else {
            return;
        };

        let mut answer = None;
        let mut skip = false;
        let mut cancel = false;
        modal(ctx, "newzip.jobs.password", 520.0, |ui| {
            heading(
                ui,
                "需要密码",
                &format!(
                    "压缩包「{}」已加密（{}/{}）",
                    prompt.name,
                    prompt.index + 1,
                    prompt.total
                ),
            );
            note(
                ui,
                "密码只在本次任务的内存中使用，不写入磁盘，也不会出现在错误提示或日志里。",
            );
            ui.add_space(8.0);

            let visible = prompt.secret.visible;
            ui.horizontal(|ui| {
                ui.label(RichText::new("密码").size(12.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut prompt.secret.text)
                        .password(!visible)
                        .hint_text("输入压缩包密码")
                        .desired_width(260.0),
                );
            });
            ui.checkbox(
                &mut prompt.secret.visible,
                RichText::new("显示密码").size(12.0).color(MUTED),
            );

            // 默认关闭；只有用户主动勾选，才会把密码复用于本批其余加密 ZIP。
            if prompt.can_reuse {
                ui.add_space(4.0);
                ui.checkbox(
                    &mut prompt.reuse,
                    RichText::new("对本批其余加密 ZIP 使用此密码")
                        .size(12.5)
                        .color(NAVY),
                );
            }

            if let Some(error) = &prompt.error {
                ui.add_space(4.0);
                ui.label(RichText::new(error).size(12.0).color(ERROR));
            } else if prompt.retry {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("密码不正确或压缩包已损坏，请重试、跳过或取消。")
                        .size(12.0)
                        .color(ERROR),
                );
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if secondary(ui, "取消剩余").clicked() {
                    cancel = true;
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, "解锁并重试").clicked()
                        && let Some(value) = prompt.answer()
                    {
                        answer = Some(value);
                    }
                    if secondary(ui, "跳过此项").clicked() {
                        skip = true;
                    }
                });
            });
        });

        if let Some(answer) = answer {
            self.progress.label = format!("正在处理 {}", prompt.name);
            self.submit_answer(answer);
        } else if skip {
            self.progress.label = format!("已跳过 {}", prompt.name);
            self.submit_answer(Answer::Skip);
        } else if cancel {
            self.progress.label = "正在取消剩余任务…".to_owned();
            self.prompt = Some(prompt);
            self.request_cancel();
        } else {
            self.prompt = Some(prompt);
        }
    }

    fn show_report(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<Result<(String, Option<PathBuf>), String>> {
        let report = self.report.as_ref()?;
        let mut dismiss = false;

        modal(ctx, "newzip.jobs.report", 580.0, |ui| {
            let (title, color) = if report.cancelled {
                ("已取消剩余任务", MUTED)
            } else if !report.failures.is_empty() {
                ("部分完成", ERROR)
            } else {
                ("任务完成", TEAL)
            };
            heading(
                ui,
                title,
                &format!(
                    "共 {} 项 · 完成 {} · 跳过 {} · 失败 {}",
                    report.total,
                    report.successes.len(),
                    report.skipped.len(),
                    report.failures.len()
                ),
            );

            if !report.successes.is_empty() {
                section(ui, "已完成");
                ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                    for line in &report.successes {
                        text_row(ui, "✓", line, TEAL);
                    }
                });
            }

            if !report.skipped.is_empty() {
                section(ui, "已跳过");
                ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                    for line in &report.skipped {
                        text_row(ui, "→", line, MUTED);
                    }
                });
            }

            if !report.failures.is_empty() {
                section(ui, "未完成");
                ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                    for line in &report.failures {
                        text_row(ui, "✗", line, ERROR);
                    }
                });
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, "完成").clicked() {
                        dismiss = true;
                    }
                    ui.label(RichText::new(title).size(12.0).color(color));
                });
            });
        });

        if dismiss {
            self.report.take().map(|report| report.outcome)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 草稿状态
// ---------------------------------------------------------------------------

enum Draft {
    Pack(PackDraft),
    Mixed(MixedDraft),
    Extract(ExtractDraft),
    Verify(VerifyDraft),
}

enum DraftAction {
    Keep,
    Close,
    Replace(Draft),
    Start(Task),
}

/// 通过草稿校验后的压缩参数：保存位置、输入项与可选密码。
type PackPlan = (PathBuf, Vec<PathBuf>, Option<Zeroizing<String>>);

/// 通过草稿校验后的批量解压参数：父文件夹、压缩包列表、同名策略与是否删除原包。
type ExtractPlan = (PathBuf, Vec<PathBuf>, NameStrategy, bool);

struct PackDraft {
    inputs: Vec<PathBuf>,
    archive: Option<PathBuf>,
    password: PackPassword,
    error: Option<String>,
}

impl PackDraft {
    fn new(inputs: Vec<PathBuf>) -> Self {
        Self {
            inputs,
            archive: None,
            password: PackPassword::default(),
            error: None,
        }
    }

    fn prepare(&mut self) -> Result<PackPlan, String> {
        self.error = None;
        if self.inputs.is_empty() {
            return Err("请至少选择一个要压缩的文件或文件夹".to_owned());
        }
        let archive = self
            .archive
            .clone()
            .ok_or_else(|| "请先选择压缩包的保存位置".to_owned())?;
        if !has_zip_extension(&archive) {
            return Err("保存文件名必须以 .zip 结尾".to_owned());
        }
        let password = self.password.validate_and_take()?;
        Ok((archive, self.inputs.clone(), password))
    }
}

struct MixedDraft {
    items: Vec<PathBuf>,
    archives: Vec<PathBuf>,
    skipped: Vec<PathBuf>,
}

impl MixedDraft {
    fn new(items: Vec<PathBuf>) -> Self {
        let (archives, skipped) = split_mixed(&items);
        Self {
            items,
            archives,
            skipped,
        }
    }

    fn to_pack(&self) -> Draft {
        Draft::Pack(PackDraft::new(self.items.clone()))
    }

    fn to_extract(&self) -> Draft {
        Draft::Extract(ExtractDraft::new(
            self.archives.clone(),
            self.skipped.clone(),
        ))
    }
}

/// 目标文件夹同名时的处理策略；三种策略都不会覆盖、清空或删除已有内容。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NameStrategy {
    /// 自动编号（`名称 (2)`、`名称 (3)`…），保留已有文件夹。
    #[default]
    Number,
    /// 跳过该项，保留已有文件夹。
    Skip,
    /// 报错并停止后续项目，不创建替代文件夹。
    Error,
}

impl NameStrategy {
    /// 界面按此顺序列出三种策略。
    const ALL: [Self; 3] = [Self::Number, Self::Skip, Self::Error];

    fn label(self) -> &'static str {
        match self {
            Self::Number => "自动编号，保留已有",
            Self::Skip => "跳过已有文件夹",
            Self::Error => "报错并停止",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Number => "同名时改用「名称 (2)」等新文件夹，原有文件夹保持不动。",
            Self::Skip => "同名文件夹已存在时跳过这个压缩包，报告中会列出跳过的项目。",
            Self::Error => "遇到同名文件夹立即报错并停止剩余项目，不会创建任何替代文件夹。",
        }
    }
}

/// 单个压缩包的目标目录选择结果。
enum Destination {
    /// 名字可用，交给底层解压原子发布。
    Extract(PathBuf),
    /// 名字已被占用且策略为跳过。
    Skip(PathBuf),
}

/// 预览行：解压目标与冲突说明（`None` 表示会正常解压）。
struct PreviewRow {
    archive: PathBuf,
    dest: PathBuf,
    conflict: Option<&'static str>,
}

struct ExtractDraft {
    archives: Vec<PathBuf>,
    skipped: Vec<PathBuf>,
    parent: Option<PathBuf>,
    existing: NameStrategy,
    /// 「逐包校验后永久删除原包」。默认关闭，每次新建草稿都重置，绝不记忆。
    purge: bool,
    /// 删除原包的授权词；只有与 [`PURGE_CONFIRMATION`] 一致才允许开始。
    purge_confirm: String,
    error: Option<String>,
}

impl ExtractDraft {
    fn new(archives: Vec<PathBuf>, skipped: Vec<PathBuf>) -> Self {
        Self {
            archives,
            skipped,
            parent: None,
            existing: NameStrategy::default(),
            purge: false,
            purge_confirm: String::new(),
            error: None,
        }
    }

    /// 已经成功列出的单个压缩包：绕过扩展名识别，直接作为唯一解压项目。
    fn loaded(archive: PathBuf) -> Self {
        Self::new(vec![archive], Vec::new())
    }

    /// 勾选永久删除原包时，只有原样输入确认词才算完成授权。
    fn purge_authorized(&self) -> bool {
        !self.purge || self.purge_confirm.trim() == PURGE_CONFIRMATION
    }

    /// 开始按钮不可用的原因；`None` 表示可以开始。
    ///
    /// 只用于按钮外观与提示文案，真正的校验仍由 [`Self::prepare`] 兜底。
    fn blocked_reason(&self) -> Option<&'static str> {
        if self.archives.is_empty() {
            Some("没有可解压的压缩包")
        } else if self.parent.is_none() {
            Some("请先选择父文件夹")
        } else if !self.purge_authorized() {
            Some("请先原样输入确认词，完成删除授权")
        } else {
            None
        }
    }

    fn prepare(&mut self) -> Result<ExtractPlan, String> {
        self.error = None;
        if self.archives.is_empty() {
            return Err("没有可解压的压缩包".to_owned());
        }
        let parent = self
            .parent
            .clone()
            .ok_or_else(|| "请先选择解压的父文件夹".to_owned())?;
        // 只按本次用户勾选与授权词决定是否删除原包，绝无默认值或记忆。
        if self.purge && self.purge_confirm.trim() != PURGE_CONFIRMATION {
            return Err(format!(
                "要永久删除原包，请在确认框里原样输入「{PURGE_CONFIRMATION}」"
            ));
        }
        Ok((parent, self.archives.clone(), self.existing, self.purge))
    }

    /// 目标目录预览：只读判断名字是否被占用，绝不创建、覆盖或删除任何路径。
    fn preview(&self) -> Vec<PreviewRow> {
        let Some(parent) = &self.parent else {
            return Vec::new();
        };
        let mut reserved: HashSet<PathBuf> = HashSet::new();
        let mut rows = Vec::with_capacity(self.archives.len());
        for archive in &self.archives {
            let stem = safe_stem(archive);
            let base = parent.join(destination_name(&stem, 0));
            // 无法判断时按“已存在”处理，宁可换名字也不冒覆盖的风险。
            let taken = reserved.contains(&base) || path_is_taken(&base).unwrap_or(true);
            let (dest, conflict) = if taken {
                match self.existing {
                    NameStrategy::Number => match free_destination(parent, &stem, &reserved) {
                        Ok(dest) => (dest, None),
                        Err(_) => (base, Some("无法确定新文件夹名")),
                    },
                    NameStrategy::Skip => (base, Some("已存在，将跳过")),
                    NameStrategy::Error => (base, Some("已存在，将报错停止")),
                }
            } else {
                (base, None)
            };
            reserved.insert(dest.clone());
            rows.push(PreviewRow {
                archive: archive.clone(),
                dest,
                conflict,
            });
        }
        rows
    }
}

#[derive(Default)]
struct VerifyDraft {
    input: PathBuf,
}

impl VerifyDraft {
    fn prepare(&self) -> Task {
        Task::Verify {
            input: self.input.clone(),
        }
    }
}

/// 把输入拆成受支持的压缩包与需要跳过的普通项目。
fn split_mixed(items: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut archives = Vec::new();
    let mut skipped = Vec::new();
    for item in items {
        if super::dropzone::is_archive(item) {
            archives.push(item.clone());
        } else {
            skipped.push(item.clone());
        }
    }
    (archives, skipped)
}

// ---------------------------------------------------------------------------
// 密码输入
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SecretInput {
    text: String,
    visible: bool,
}

impl SecretInput {
    fn take(&mut self) -> String {
        std::mem::take(&mut self.text)
    }

    fn clear(&mut self) {
        self.text.zeroize();
        self.visible = false;
    }
}

impl Drop for SecretInput {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

#[derive(Default)]
struct PackPassword {
    enabled: bool,
    secret: SecretInput,
    confirm: SecretInput,
}

impl PackPassword {
    fn validate_and_take(&mut self) -> Result<Option<Zeroizing<String>>, String> {
        if !self.enabled {
            // 用户关闭了密码保护：把可能残留的输入清理干净。
            self.secret.clear();
            self.confirm.clear();
            return Ok(None);
        }
        if self.secret.text.is_empty() {
            return Err("请输入密码，或关闭 AES-256 密码保护".to_owned());
        }
        if self.secret.text != self.confirm.text {
            return Err("两次输入的密码不一致".to_owned());
        }
        let password = Zeroizing::new(self.secret.take());
        self.confirm.clear();
        Ok(Some(password))
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let was_enabled = self.enabled;
        ui.checkbox(
            &mut self.enabled,
            RichText::new("使用 AES-256 密码保护（可选）")
                .size(13.0)
                .color(NAVY),
        );
        if was_enabled && !self.enabled {
            // 关闭保护时立即清理已输入的内容，不留下明文密码。
            self.secret.clear();
            self.confirm.clear();
        }
        if !self.enabled {
            return;
        }

        ui.add_space(6.0);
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
        ui.checkbox(
            &mut self.secret.visible,
            RichText::new("显示密码").size(12.0).color(MUTED),
        );
    }
}

struct Prompt {
    index: usize,
    total: usize,
    name: String,
    can_reuse: bool,
    retry: bool,
    secret: SecretInput,
    reuse: bool,
    error: Option<String>,
}

impl Prompt {
    fn new(index: usize, total: usize, name: String, can_reuse: bool, retry: bool) -> Self {
        Self {
            index,
            total,
            name,
            can_reuse,
            retry,
            secret: SecretInput::default(),
            // 默认关闭：用户必须主动勾选才允许复用密码。
            reuse: false,
            error: None,
        }
    }

    fn answer(&mut self) -> Option<Answer> {
        self.error = None;
        if self.secret.text.is_empty() {
            self.error = Some("请输入密码".to_owned());
            return None;
        }
        let password = Zeroizing::new(self.secret.take());
        let reuse = self.reuse && self.can_reuse;
        Some(Answer::Password { password, reuse })
    }
}

// ---------------------------------------------------------------------------
// 后台任务协议
// ---------------------------------------------------------------------------

enum Event {
    Progress {
        done: usize,
        total: usize,
        label: String,
    },
    NeedPassword {
        index: usize,
        total: usize,
        name: String,
        can_reuse: bool,
        retry: bool,
    },
    Finished(BatchResult),
}

enum Answer {
    Password {
        password: Zeroizing<String>,
        reuse: bool,
    },
    Skip,
    Cancel,
}

struct Worker {
    rx: Receiver<Event>,
    answer: Sender<Answer>,
    cancel: Arc<AtomicBool>,
    title: &'static str,
}

#[derive(Default)]
struct Progress {
    done: usize,
    total: usize,
    label: String,
}

#[derive(Default)]
struct BatchResult {
    total: usize,
    cancelled: bool,
    successes: Vec<String>,
    skipped: Vec<String>,
    failures: Vec<String>,
    /// 新创建的压缩包，供上层在成功后打开。
    archive: Option<PathBuf>,
}

struct Report {
    outcome: Result<(String, Option<PathBuf>), String>,
    successes: Vec<String>,
    skipped: Vec<String>,
    failures: Vec<String>,
    cancelled: bool,
    total: usize,
}

impl Report {
    fn from_result(result: BatchResult) -> Self {
        let outcome = summarize(&result);
        Self {
            outcome,
            successes: result.successes,
            skipped: result.skipped,
            failures: result.failures,
            cancelled: result.cancelled,
            total: result.total,
        }
    }
}

/// 汇总后台结果：只有全部成功才返回 `Ok`；任何失败或取消都返回 `Err`，
/// 但错误文本中保留已完成与已跳过的项目。
fn summarize(result: &BatchResult) -> Result<(String, Option<PathBuf>), String> {
    let done = result.successes.len();
    let skipped = result.skipped.len();
    let failed = result.failures.len();

    if result.cancelled {
        let mut lines = vec![format!(
            "已取消剩余任务：完成 {done} 项，跳过 {skipped} 项，失败 {failed} 项"
        )];
        push_details(&mut lines, result);
        return Err(lines.join("\n"));
    }

    if failed == 0 {
        let headline = if done == 0 && skipped > 0 {
            format!("未处理任何项目（跳过 {skipped} 项）")
        } else if skipped > 0 {
            format!("完成 {done} 项，跳过 {skipped} 项")
        } else if done == 1 {
            result
                .successes
                .first()
                .cloned()
                .unwrap_or_else(|| "任务完成".to_owned())
        } else if done > 1 {
            format!("已完成 {done} 项")
        } else {
            "任务完成".to_owned()
        };

        let mut lines = vec![headline];
        if done > 1 {
            lines.extend(result.successes.iter().cloned());
        }
        if skipped > 0 {
            lines.extend(result.skipped.iter().map(|line| format!("跳过：{line}")));
        }
        return Ok((lines.join("\n"), result.archive.clone()));
    }

    let mut lines = vec![format!("完成 {done} 项，失败 {failed} 项")];
    push_details(&mut lines, result);
    Err(lines.join("\n"))
}

fn push_details(lines: &mut Vec<String>, result: &BatchResult) {
    if !result.successes.is_empty() {
        lines.push("已完成：".to_owned());
        lines.extend(result.successes.iter().map(|line| format!("✓ {line}")));
    }
    if !result.skipped.is_empty() {
        lines.push("已跳过：".to_owned());
        lines.extend(result.skipped.iter().map(|line| format!("→ {line}")));
    }
    if !result.failures.is_empty() {
        lines.push("失败：".to_owned());
        lines.extend(result.failures.iter().map(|line| format!("✗ {line}")));
    }
}

enum Task {
    Pack {
        archive: PathBuf,
        inputs: Vec<PathBuf>,
        password: Option<Zeroizing<String>>,
    },
    Extract {
        parent: PathBuf,
        archives: Vec<PathBuf>,
        strategy: NameStrategy,
        /// 是否在本批解压成功后逐包复核并永久删除原包（默认 `false`）。
        purge: bool,
    },
    Verify {
        input: PathBuf,
    },
}

impl Task {
    fn total(&self) -> usize {
        match self {
            Task::Pack { .. } => 1,
            Task::Extract { archives, .. } => archives.len(),
            Task::Verify { .. } => 1,
        }
    }

    fn action_label(&self) -> &'static str {
        match self {
            Task::Pack { .. } => "正在压缩",
            Task::Extract { purge: true, .. } => "正在解压并清理原包",
            Task::Extract { purge: false, .. } => "正在解压",
            Task::Verify { .. } => "正在校验",
        }
    }
}

enum ItemOp {
    Extract { archive: PathBuf, dest: PathBuf },
    Verify { archive: PathBuf },
}

impl ItemOp {
    fn run(&self, password: Option<&str>) -> anyhow::Result<()> {
        match self {
            ItemOp::Extract { archive, dest } => {
                newzip::extract_with_password(archive, dest, 4, password)
            }
            ItemOp::Verify { archive } => newzip::test_with_password(archive, password),
        }
    }

    fn name(&self) -> String {
        match self {
            ItemOp::Extract { archive, .. } | ItemOp::Verify { archive } => file_name(archive),
        }
    }

    fn success_message(&self) -> String {
        match self {
            ItemOp::Extract { archive, dest } => {
                format!("已解压 {} → {}", file_name(archive), dest.display())
            }
            ItemOp::Verify { archive } => format!("校验通过：{}", archive.display()),
        }
    }
}

/// 解压成功后对原压缩包做的清理动作。
///
/// 只有用户在本批勾选「逐包校验后永久删除原包」并输入确认词，才会在解压前尝试
/// [`verified::begin`]；拿不到锁时照常解压，但绝不会删除任何文件。
enum Cleanup {
    /// 未勾选删除原包：解压成功即可。
    Disabled,
    /// 已锁定原包；解压成功后复核全部通过才会删除。
    Locked(verified::Guard),
    /// 无法锁定（不支持的格式、网络路径、分卷等）；照常解压并保留原包。
    Unlocked(String),
}

impl Cleanup {
    /// 在 `op.run` 之前调用：只有勾选删除且当前是解压条目时才尝试锁定原包。
    fn begin(op: &ItemOp, purge: bool) -> Self {
        if !purge {
            return Self::Disabled;
        }
        let ItemOp::Extract { archive, .. } = op else {
            return Self::Disabled;
        };
        match verified::begin(archive) {
            Ok(guard) => Self::Locked(guard),
            Err(error) => Self::Unlocked(one_line(&error)),
        }
    }

    /// 取走清理状态，留下不会删除任何东西的 [`Cleanup::Disabled`]。
    fn take(&mut self) -> Self {
        std::mem::replace(self, Self::Disabled)
    }

    /// 解压成功后调用，返回最终的成功说明：删除结果或保留原因逐项可见。
    ///
    /// 只有解压确实成功、且清理状态已经拿到锁时才会尝试删除；复核失败、格式不
    /// 支持或已取消都只保留原包。这里的失败绝不会被当成密码问题再次重试。
    fn settle(self, op: &ItemOp, password: Option<&str>, cancel: &AtomicBool) -> String {
        let base = op.success_message();
        match self {
            Self::Disabled => base,
            Self::Unlocked(reason) => format!("{base}，原包已保留（{reason}）"),
            Self::Locked(guard) => {
                let ItemOp::Extract { dest, .. } = op else {
                    return format!("{base}，原包已保留（未解压，未清理）");
                };
                match guard.finish(dest, password, cancel) {
                    Ok(()) => format!("{base}，复核通过并已永久删除原包"),
                    Err(error) => format!("{base}，原包已保留（{}）", one_line(&error)),
                }
            }
        }
    }
}

/// 把多行错误压成一行，便于在成功说明里显示保留原因。
fn one_line(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

enum ItemOutcome {
    Done(String),
    Skipped,
    Failed(String),
    Cancelled,
}

fn run_task(
    task: Task,
    tx: &Sender<Event>,
    answers: &Receiver<Answer>,
    cancel: Arc<AtomicBool>,
    ctx: &egui::Context,
) -> BatchResult {
    let total = task.total();
    let mut result = BatchResult {
        total,
        ..BatchResult::default()
    };

    match task {
        Task::Pack {
            archive,
            inputs,
            password,
        } => {
            if cancel.load(Ordering::SeqCst) {
                result.cancelled = true;
                return result;
            }
            let _ = tx.send(Event::Progress {
                done: 0,
                total: 1,
                label: format!("正在创建 {}", file_name(&archive)),
            });
            ctx.request_repaint();

            match newzip::create_many(
                &archive,
                &inputs,
                password.as_ref().map(|value| value.as_str()),
            ) {
                Ok(()) => {
                    result.successes.push(format!(
                        "已创建 {}（{} 个项目）",
                        archive.display(),
                        inputs.len()
                    ));
                    result.archive = Some(archive);
                }
                Err(error) => result
                    .failures
                    .push(format!("{}：{error:#}", file_name(&archive))),
            }

            let _ = tx.send(Event::Progress {
                done: 1,
                total: 1,
                label: "压缩结束".to_owned(),
            });
            ctx.request_repaint();
        }

        Task::Extract {
            parent,
            archives,
            strategy,
            purge,
        } => {
            let mut reusable: Option<Zeroizing<String>> = None;
            let mut reuse_active = false;
            // 本批已经分配给前面压缩包的名字，避免两个压缩包抢同一个新名字。
            let mut reserved: HashSet<PathBuf> = HashSet::new();

            for (index, archive) in archives.iter().enumerate() {
                if cancel.load(Ordering::SeqCst) {
                    result.cancelled = true;
                    break;
                }

                let name = file_name(archive);
                let _ = tx.send(Event::Progress {
                    done: index,
                    total,
                    label: format!("正在解压 {name}"),
                });
                ctx.request_repaint();

                // 只挑一个尚不存在的名字：目标存在时由策略决定跳过、换名或报错，
                // 绝不创建空目录，也绝不触碰已有路径。
                let dest = match plan_destination(&parent, &safe_stem(archive), strategy, &reserved)
                {
                    Ok(Destination::Extract(dest)) => dest,
                    Ok(Destination::Skip(dest)) => {
                        result.skipped.push(format!(
                            "{name}（目标文件夹 {} 已存在，未覆盖）",
                            file_name(&dest)
                        ));
                        let _ = tx.send(Event::Progress {
                            done: index + 1,
                            total,
                            label: format!("已跳过 {name}"),
                        });
                        ctx.request_repaint();
                        continue;
                    }
                    Err(error) => {
                        result.failures.push(format!("{name}：{error}"));
                        let stop = strategy == NameStrategy::Error;
                        if stop {
                            let remaining = total.saturating_sub(index + 1);
                            if remaining > 0 {
                                result
                                    .skipped
                                    .push(format!("已按设置停止，其余 {remaining} 项未处理"));
                            }
                        }
                        let _ = tx.send(Event::Progress {
                            done: index + 1,
                            total,
                            label: format!("已处理 {}/{}", index + 1, total),
                        });
                        ctx.request_repaint();
                        if stop {
                            break;
                        }
                        continue;
                    }
                };

                // 占住名字，但不创建目录；该项没有成功时撤销占位，
                // 让后面的压缩包仍可使用这个尚未落盘的名字。
                reserved.insert(dest.clone());

                let op = ItemOp::Extract {
                    archive: archive.clone(),
                    dest: dest.clone(),
                };
                // 勾选删除原包时，先在真正解压之前锁定原包；锁不住就照常解压、
                // 并在成功说明里写明保留原因，绝不删除任何文件。
                let mut cleanup = Cleanup::begin(&op, purge);
                match run_with_password(
                    &op,
                    &mut cleanup,
                    &mut reusable,
                    &mut reuse_active,
                    index,
                    total,
                    tx,
                    answers,
                    &cancel,
                    ctx,
                ) {
                    ItemOutcome::Done(message) => result.successes.push(message),
                    ItemOutcome::Skipped => {
                        reserved.remove(&dest);
                        result.skipped.push(format!("{name}（未提供密码）"));
                    }
                    ItemOutcome::Failed(error) => {
                        reserved.remove(&dest);
                        result.failures.push(format!("{name}：{error}"));
                    }
                    ItemOutcome::Cancelled => {
                        reserved.remove(&dest);
                        result.cancelled = true;
                        break;
                    }
                }

                let _ = tx.send(Event::Progress {
                    done: index + 1,
                    total,
                    label: format!("已处理 {}/{}", index + 1, total),
                });
                ctx.request_repaint();
            }
        }

        Task::Verify { input } => {
            if cancel.load(Ordering::SeqCst) {
                result.cancelled = true;
                return result;
            }

            let name = file_name(&input);
            let _ = tx.send(Event::Progress {
                done: 0,
                total: 1,
                label: format!("正在校验 {name}"),
            });
            ctx.request_repaint();

            let op = ItemOp::Verify {
                archive: input.clone(),
            };
            let mut reusable: Option<Zeroizing<String>> = None;
            let mut reuse_active = false;
            // 校验流程从不删除任何文件。
            let mut cleanup = Cleanup::Disabled;
            match run_with_password(
                &op,
                &mut cleanup,
                &mut reusable,
                &mut reuse_active,
                0,
                1,
                tx,
                answers,
                &cancel,
                ctx,
            ) {
                ItemOutcome::Done(message) => result.successes.push(message),
                ItemOutcome::Skipped => result.skipped.push(format!("{name}（未提供密码）")),
                ItemOutcome::Failed(error) => result.failures.push(format!("{name}：{error}")),
                ItemOutcome::Cancelled => result.cancelled = true,
            }

            let _ = tx.send(Event::Progress {
                done: 1,
                total: 1,
                label: "校验结束".to_owned(),
            });
            ctx.request_repaint();
        }
    }

    result
}

/// 执行单个条目。遇到需要密码的错误时暂停后台线程，等待界面回答：
/// 重试（可复用密码）、跳过或取消剩余任务。
///
/// `cleanup` 在 `op.run` 之前就准备好，并且跨越所有密码重试一直持有；只有
/// `op.run` 成功之后才调用它，此时密码仍然有效。清理失败只作为保留原包的原因
/// 写进成功说明，绝不会被当作密码错误重新进入重试流程。
#[allow(clippy::too_many_arguments)]
fn run_with_password(
    op: &ItemOp,
    cleanup: &mut Cleanup,
    reusable: &mut Option<Zeroizing<String>>,
    reuse_active: &mut bool,
    index: usize,
    total: usize,
    tx: &Sender<Event>,
    answers: &Receiver<Answer>,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> ItemOutcome {
    // `from_reuse` 表示当前密码是本批已确认的共享密码（来自 `reusable`）。
    // 只有这类密码才会在与密码无关的失败或跳过之后保留给后面的压缩包。
    let mut password = if *reuse_active { reusable.take() } else { None };
    let mut from_reuse = *reuse_active;
    let mut tries = 0usize;

    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(password.take());
            *reuse_active = false;
            *reusable = None;
            return ItemOutcome::Cancelled;
        }

        match op.run(password.as_ref().map(|value| value.as_str())) {
            Ok(()) => {
                // 密码在复核与删除期间必须仍然可用：先清理，再归还或释放密码。
                let message = cleanup.take().settle(
                    op,
                    password.as_ref().map(|value| value.as_str()),
                    cancel,
                );
                if *reuse_active {
                    if let Some(secret) = password.take() {
                        *reusable = Some(secret);
                    } else {
                        // 勾选了复用却没有可复用的密码，后续项目重新询问。
                        *reuse_active = false;
                    }
                } else {
                    drop(password.take());
                }
                return ItemOutcome::Done(message);
            }
            Err(error) => {
                let text = format!("{error:#}");
                if !requires_password(&text) {
                    // 与密码无关的失败（损坏、权限等）不应连累本批共享密码，
                    // 否则后面的加密压缩包会被迫重新输入。
                    if from_reuse && password.is_some() {
                        *reusable = password.take();
                    } else {
                        drop(password.take());
                        *reuse_active = false;
                        *reusable = None;
                    }
                    return ItemOutcome::Failed(text);
                }

                tries += 1;
                if tries > MAX_PASSWORD_TRIES {
                    drop(password.take());
                    *reuse_active = false;
                    *reusable = None;
                    return ItemOutcome::Failed("多次密码尝试失败，已停止此项".to_owned());
                }

                // 旧密码先留在 `password` 里：无论用户随后重试、跳过还是取消，
                // 它都会在离开本函数时由 `Zeroizing` 归零，不会残留明文。
                let had_password = password.is_some();
                let can_reuse = index + 1 < total;
                if tx
                    .send(Event::NeedPassword {
                        index,
                        total,
                        name: op.name(),
                        can_reuse,
                        retry: tries > 1 || had_password,
                    })
                    .is_err()
                {
                    return ItemOutcome::Cancelled;
                }
                ctx.request_repaint();

                let answer = match answers.recv() {
                    Ok(answer) => answer,
                    Err(_) => return ItemOutcome::Cancelled,
                };

                match answer {
                    Answer::Password {
                        password: typed,
                        reuse,
                    } => {
                        // 旧密码被新输入替换，随即由 `Zeroizing` 归零。
                        password = Some(typed);
                        *reuse_active = reuse && can_reuse;
                        from_reuse = *reuse_active;
                        if !*reuse_active {
                            *reusable = None;
                        }
                    }
                    Answer::Skip => {
                        // 跳过这一项不等于放弃本批共享密码。
                        if from_reuse && password.is_some() {
                            *reusable = password.take();
                        } else {
                            drop(password.take());
                            *reuse_active = false;
                            *reusable = None;
                        }
                        return ItemOutcome::Skipped;
                    }
                    Answer::Cancel => {
                        cancel.store(true, Ordering::SeqCst);
                        drop(password.take());
                        *reuse_active = false;
                        *reusable = None;
                        return ItemOutcome::Cancelled;
                    }
                }
            }
        }
    }
}

/// 错误链中含“密码”或 `encrypted` / `password` 时，认为可以请用户输入密码。
fn requires_password(error: &str) -> bool {
    let lower = error.to_lowercase();
    error.contains("密码") || lower.contains("encrypted") || lower.contains("password")
}

/// 判断 `path` 是否已被占用；悬挂链接、junction 等一切“看得见”的路径都算存在。
///
/// 只读判定，绝不创建、覆盖或删除任何东西。
fn path_is_taken(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// 在父目录下选一个既不存在、也没有被本批占用的新名字。
///
/// 只挑选名字，不创建目录：目标目录由底层解压在全部条目写入并校验完成后
/// 一次性原子发布；这里提前建空目录反而会让底层拒绝发布。
fn free_destination(parent: &Path, stem: &str, reserved: &HashSet<PathBuf>) -> io::Result<PathBuf> {
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let candidate = parent.join(destination_name(stem, attempt));
        if reserved.contains(&candidate) || path_is_taken(&candidate)? {
            continue;
        }
        return Ok(candidate);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "找不到可用的新目录名",
    ))
}

/// 按用户选择的策略决定单个压缩包的目标目录，不触碰任何已有路径。
fn plan_destination(
    parent: &Path,
    stem: &str,
    strategy: NameStrategy,
    reserved: &HashSet<PathBuf>,
) -> Result<Destination, String> {
    let base = parent.join(destination_name(stem, 0));
    let taken = reserved.contains(&base)
        || path_is_taken(&base)
            .map_err(|error| format!("无法检查目标文件夹 {}（{error}）", base.display()))?;
    if !taken {
        return Ok(Destination::Extract(base));
    }
    match strategy {
        NameStrategy::Number => free_destination(parent, stem, reserved)
            .map(Destination::Extract)
            .map_err(|error| format!("无法为新文件夹找到可用名称（{error}）")),
        NameStrategy::Skip => Ok(Destination::Skip(base)),
        NameStrategy::Error => Err(format!(
            "目标文件夹 {} 已存在，按设置停止（未覆盖）",
            base.display()
        )),
    }
}

fn destination_name(stem: &str, attempt: usize) -> String {
    if attempt == 0 {
        stem.to_owned()
    } else {
        format!("{stem} ({})", attempt + 1)
    }
}

/// 由压缩包名得到安全的新目录名（去掉 Windows 禁用字符与尾部点/空格）。
fn safe_stem(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .filter(|ch| {
            !matches!(*ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !ch.is_control()
        })
        .collect();
    let trimmed = cleaned.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "解压结果".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn has_zip_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

/// 用户可能没写扩展名；保存前统一补成 `.zip`，与 `create_many` 的约束一致。
fn ensure_zip_name(path: &Path) -> PathBuf {
    if has_zip_extension(path) {
        path.to_path_buf()
    } else {
        path.with_extension("zip")
    }
}

fn default_archive_path(inputs: &[PathBuf]) -> Option<PathBuf> {
    let first = inputs.first()?;
    let stem = first
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty() && *stem != "." && *stem != "..")
        .unwrap_or("新建压缩包");
    let parent = first
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Some(parent.join(format!("{stem}.zip")))
}

/// 把路径补成绝对路径，只用于在弹窗里展示待处理清单；不访问磁盘、不做规范化。
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|dir| dir.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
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

// ---------------------------------------------------------------------------
// 界面
// ---------------------------------------------------------------------------

fn render_pack(ctx: &egui::Context, draft: &mut PackDraft) -> DraftAction {
    let mut action = DraftAction::Keep;

    modal(ctx, "newzip.jobs.pack", 560.0, |ui| {
        heading(
            ui,
            "创建 ZIP 压缩包",
            &format!("将 {} 个项目打包为一个 ZIP", draft.inputs.len()),
        );

        if draft.inputs.is_empty() {
            ui.label(RichText::new("没有可压缩的项目").size(13.0).color(ERROR));
        } else {
            ScrollArea::vertical().max_height(168.0).show(ui, |ui| {
                for path in &draft.inputs {
                    let (badge, color) = if path.is_dir() {
                        ("文件夹", TEAL)
                    } else if super::dropzone::is_archive(path) {
                        ("压缩包", BLUE)
                    } else {
                        ("文件", MUTED)
                    };
                    item_row(ui, path, badge, color);
                }
            });
        }

        ui.add_space(10.0);
        draft.password.show(ui);

        ui.add_space(10.0);
        section(ui, "保存位置");
        ui.horizontal(|ui| {
            let (text, color) = match &draft.archive {
                Some(path) => (path.display().to_string(), NAVY),
                None => ("尚未选择保存路径".to_owned(), MUTED),
            };
            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).truncate());
        });
        if secondary(ui, "选择保存路径…").clicked() {
            let mut dialog = rfd::FileDialog::new()
                .add_filter("ZIP 压缩包", &["zip"])
                .set_title("保存 ZIP 压缩包");
            if let Some(suggested) = draft
                .archive
                .clone()
                .or_else(|| default_archive_path(&draft.inputs))
            {
                if let Some(name) = suggested.file_name() {
                    dialog = dialog.set_file_name(name.to_string_lossy().into_owned());
                }
                if let Some(parent) = suggested.parent() {
                    dialog = dialog.set_directory(parent);
                }
            }
            if let Some(path) = dialog.save_file() {
                draft.archive = Some(ensure_zip_name(&path));
                draft.error = None;
            }
        }

        if let Some(error) = &draft.error {
            ui.add_space(6.0);
            ui.label(RichText::new(error).size(12.5).color(ERROR));
        }

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "开始压缩").clicked() {
                    match draft.prepare() {
                        Ok((archive, inputs, password)) => {
                            action = DraftAction::Start(Task::Pack {
                                archive,
                                inputs,
                                password,
                            });
                        }
                        Err(error) => draft.error = Some(error),
                    }
                }
            });
        });
    });

    action
}

fn render_mixed(ctx: &egui::Context, draft: &mut MixedDraft) -> DraftAction {
    let mut action = DraftAction::Keep;

    modal(ctx, "newzip.jobs.mixed", 560.0, |ui| {
        heading(
            ui,
            "混合内容如何处理？",
            &format!(
                "共 {} 个项目：{} 个压缩包，{} 个普通项目",
                draft.items.len(),
                draft.archives.len(),
                draft.skipped.len()
            ),
        );

        if !draft.archives.is_empty() {
            section(ui, &format!("可解压的压缩包（{}）", draft.archives.len()));
            ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                for path in &draft.archives {
                    item_row(ui, path, "压缩包", BLUE);
                }
            });
        }

        if !draft.skipped.is_empty() {
            section(
                ui,
                &format!("跳过内容（仅解压时忽略，{}）", draft.skipped.len()),
            );
            ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                for path in &draft.skipped {
                    item_row(ui, path, "跳过", MUTED);
                }
            });
        }

        ui.add_space(8.0);
        note(
            ui,
            "「全部打包」会把所有项目合并为一个 ZIP；「只解压压缩包」会跳过上面列出的普通项目。",
        );

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "全部打包").clicked() {
                    action = DraftAction::Replace(draft.to_pack());
                }
                ui.add_enabled_ui(!draft.archives.is_empty(), |ui| {
                    if secondary(ui, "只解压压缩包").clicked() {
                        action = DraftAction::Replace(draft.to_extract());
                    }
                });
            });
        });
    });

    action
}

fn render_extract(ctx: &egui::Context, draft: &mut ExtractDraft) -> DraftAction {
    let mut action = DraftAction::Keep;
    let mut preview = draft.preview();
    // 标题与底部按钮固定；其余内容共用一个滚动区域，小窗口里也不会把按钮挤出屏幕。
    let body_height = (ctx.content_rect().height() - 210.0).max(240.0);

    modal(ctx, "newzip.jobs.extract", 620.0, |ui| {
        heading(
            ui,
            "分别解压压缩包",
            &format!(
                "{} 个压缩包，各自解压到独立的新文件夹，绝不覆盖已有内容",
                draft.archives.len()
            ),
        );

        ScrollArea::vertical()
            .max_height(body_height)
            .show(ui, |ui| {
                if draft.archives.is_empty() {
                    ui.label(RichText::new("没有可解压的压缩包").size(13.0).color(ERROR));
                } else {
                    for path in &draft.archives {
                        item_row(ui, path, "压缩包", BLUE);
                    }
                }

                if !draft.skipped.is_empty() {
                    section(ui, &format!("已跳过（非压缩包，{}）", draft.skipped.len()));
                    for path in &draft.skipped {
                        item_row(ui, path, "跳过", MUTED);
                    }
                }

                ui.add_space(6.0);
                note(
                    ui,
                    "支持 ZIP、7Z、RAR、TAR、GZ、BZ2、XZ、CAB、ISO 与分卷 .001；\
                 其他文件不会解压，只会列在跳过清单里。",
                );

                ui.add_space(10.0);
                section(ui, "解压到");
                ui.horizontal(|ui| {
                    let (text, color) = match &draft.parent {
                        Some(path) => (path.display().to_string(), NAVY),
                        None => ("尚未选择父文件夹".to_owned(), MUTED),
                    };
                    ui.add(
                        egui::Label::new(RichText::new(text).size(12.5).color(color)).truncate(),
                    );
                });
                if secondary(ui, "选择父文件夹…").clicked()
                    && let Some(parent) = rfd::FileDialog::new()
                        .set_title("选择解压父文件夹")
                        .pick_folder()
                {
                    draft.parent = Some(parent);
                    draft.error = None;
                    preview = draft.preview();
                }

                ui.add_space(10.0);
                section(ui, "同名文件夹");
                let previous = draft.existing;
                ui.horizontal_wrapped(|ui| {
                    for strategy in NameStrategy::ALL {
                        ui.radio_value(
                            &mut draft.existing,
                            strategy,
                            RichText::new(strategy.label()).size(12.5).color(NAVY),
                        );
                    }
                });
                if draft.existing != previous {
                    preview = draft.preview();
                }
                note(ui, draft.existing.hint());

                if !preview.is_empty() {
                    section(ui, "目标文件夹预览");
                    for row in &preview {
                        Frame::new()
                            .fill(PALE)
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(file_name(&row.archive))
                                            .size(12.0)
                                            .color(MUTED),
                                    );
                                    ui.label(RichText::new("→").size(12.0).color(BLUE));
                                    ui.label(
                                        RichText::new(file_name(&row.dest))
                                            .size(12.5)
                                            .strong()
                                            .color(NAVY),
                                    );
                                    if let Some(conflict) = row.conflict {
                                        ui.label(RichText::new(conflict).size(11.5).color(ERROR));
                                    }
                                });
                            });
                    }
                    note(
                        ui,
                        "预览只读取目录名，不会预先创建空文件夹；解压成功后由底层一次性提交，\
                     已有内容绝不会被覆盖、清空或删除。",
                    );
                }

                ui.add_space(10.0);
                section(ui, "解压后清理");
                let toggled = ui
                    .checkbox(
                        &mut draft.purge,
                        RichText::new("逐包校验后永久删除原包")
                            .size(13.0)
                            .color(NAVY),
                    )
                    .changed();
                if toggled && !draft.purge {
                    // 取消勾选时立即清空授权词，不留任何残留的删除意图。
                    draft.purge_confirm.clear();
                }
                note(
                    ui,
                    "默认关闭，也不会记住：每次打开本弹窗都要重新勾选并重新输入确认词。",
                );

                if draft.purge {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(WARN_BG)
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF1, 0xD5, 0xCB)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("永久删除原包：不可撤销")
                                    .size(13.0)
                                    .strong()
                                    .color(ERROR),
                            );
                            ui.add_space(4.0);
                            for line in PURGE_WARNINGS {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("• {line}")).size(11.5).color(NAVY),
                                    )
                                    .wrap(),
                                );
                            }
                        });

                    ui.add_space(8.0);
                    section(
                        ui,
                        &format!("本批待处理的原包（{} 个，绝对路径）", draft.archives.len()),
                    );
                    ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                        for path in &draft.archives {
                            let absolute = absolute_path(path).display().to_string();
                            Frame::new()
                                .fill(PALE)
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(absolute).size(11.5).color(NAVY),
                                        )
                                        .wrap(),
                                    );
                                });
                        }
                    });
                    note(
                        ui,
                        "逐个核对这些绝对路径：只有上列的压缩包会被解压并清理，\
                     未列出的文件不会被删除。",
                    );

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("输入「{PURGE_CONFIRMATION}」才能开始"))
                                .size(12.0)
                                .color(MUTED),
                        );
                        // 输入框加可见边框：未授权时是中性灰框，输对后变绿并提示已确认。
                        let authorized = draft.purge_authorized();
                        let border = if authorized { TEAL } else { CONFIRM_BORDER };
                        Frame::new()
                            .fill(WHITE)
                            .stroke(Stroke::new(1.5_f32, border))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.scope(|ui| {
                                    // 输入框自带的边框与底色也一并固定，避免浅色主题下看不见。
                                    let style = ui.style_mut();
                                    style.visuals.extreme_bg_color = WHITE;
                                    for widget in [
                                        &mut style.visuals.widgets.inactive,
                                        &mut style.visuals.widgets.hovered,
                                        &mut style.visuals.widgets.active,
                                    ] {
                                        widget.bg_stroke = Stroke::new(1.0_f32, border);
                                    }
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.purge_confirm)
                                            .hint_text(PURGE_CONFIRMATION)
                                            .desired_width(150.0),
                                    );
                                });
                            });
                        if authorized {
                            ui.label(RichText::new("已确认").size(12.0).color(TEAL));
                        } else {
                            ui.label(RichText::new("未授权").size(12.0).color(ERROR));
                        }
                    });
                }
            });

        if let Some(error) = &draft.error {
            ui.add_space(6.0);
            ui.label(RichText::new(error).size(12.5).color(ERROR));
        }

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let start_label = if draft.purge {
                    "解压并删除原包"
                } else {
                    "开始解压"
                };
                // 未选父文件夹、未输入确认词或没有可解压内容时，按钮真正禁用并显示
                // 灰色，而不是可点击的蓝色；prepare 里的检查仍然保留作为兜底。
                let blocked = draft.blocked_reason();
                let clicked = match blocked {
                    Some(_) => {
                        disabled_primary(ui, start_label);
                        false
                    }
                    // 已授权永久删除是危险动作，用红色按钮与普通解压区分。
                    None if draft.purge => danger(ui, start_label).clicked(),
                    None => primary(ui, start_label).clicked(),
                };
                if let Some(reason) = blocked {
                    ui.label(RichText::new(reason).size(11.5).color(MUTED));
                }
                if clicked {
                    match draft.prepare() {
                        Ok((parent, archives, strategy, purge)) => {
                            action = DraftAction::Start(Task::Extract {
                                parent,
                                archives,
                                strategy,
                                purge,
                            });
                        }
                        Err(error) => draft.error = Some(error),
                    }
                }
            });
        });
    });

    action
}

fn render_verify(ctx: &egui::Context, draft: &mut VerifyDraft) -> DraftAction {
    let mut action = DraftAction::Keep;

    modal(ctx, "newzip.jobs.verify", 520.0, |ui| {
        heading(ui, "校验压缩包", "逐条检查完整性，不修改任何文件");
        item_row(ui, &draft.input, "压缩包", BLUE);
        ui.add_space(8.0);
        note(ui, "如果压缩包已加密，校验过程中会弹出密码输入框。");

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "开始校验").clicked() {
                    action = DraftAction::Start(draft.prepare());
                }
            });
        });
    });

    action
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
        let (bar, _) = ui.allocate_exact_size(Vec2::new(4.0, 22.0), Sense::hover());
        ui.painter().rect_filled(bar, CornerRadius::same(2), BLUE);
        ui.label(RichText::new(title).size(19.0).strong().color(NAVY));
    });
    if !subtitle.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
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
                ui.label(RichText::new(text).size(12.5).color(NAVY));
            });
        });
}

fn item_row(ui: &mut egui::Ui, path: &Path, badge: &str, color: Color32) {
    Frame::new()
        .fill(PALE_BLUE)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.label(RichText::new(badge).size(11.0).color(color));
                ui.add(
                    egui::Label::new(RichText::new(file_name(path)).size(12.5).color(NAVY))
                        .truncate(),
                );
                if let Some(parent) = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(parent.display().to_string())
                                    .size(11.0)
                                    .color(MUTED),
                            )
                            .truncate(),
                        );
                    });
                }
            });
        });
}

fn primary(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(14.0).color(WHITE))
            .fill(BLUE)
            .stroke(Stroke::new(1.0_f32, BLUE))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(96.0, 34.0)),
    )
}

fn secondary(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(13.5).color(NAVY))
            .fill(WHITE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(88.0, 34.0)),
    )
}

/// 不可用的主按钮：明确灰色、不接受点击，避免误以为还能继续。
fn disabled_primary(ui: &mut egui::Ui, label: &str) {
    let button = egui::Button::new(RichText::new(label).size(14.0).color(MUTED))
        .fill(DISABLED_BG)
        .stroke(Stroke::new(1.0_f32, DISABLED_BORDER))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(96.0, 34.0));
    let _ = ui.add_enabled(false, button);
}

/// 不可逆动作（解压并永久删除原包）的红色按钮；只在用户完成授权后使用。
fn danger(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(14.0).color(WHITE))
            .fill(DANGER)
            .stroke(Stroke::new(1.0_f32, DANGER))
            .corner_radius(CornerRadius::same(8))
            .min_size(Vec2::new(96.0, 34.0)),
    )
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc::channel};
    use std::time::Duration;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// 用真实文件生成真实 ZIP；`entry` 是压缩包内唯一的文件名。
    fn sample_zip(dir: &Path, entry: &str, content: &str) -> PathBuf {
        std::fs::create_dir_all(dir).expect("create archive dir");
        let source = dir.join(entry);
        std::fs::write(&source, content).expect("write source file");
        let archive = dir.join("pack.zip");
        newzip::create(&archive, &source).expect("create real zip");
        archive
    }

    /// 真实 ZIP 内容写成任意文件名：内容仍是 ZIP，但扩展名可能不是受支持的压缩包。
    fn sample_zip_named(dir: &Path, name: &str, content: &str) -> PathBuf {
        std::fs::create_dir_all(dir).expect("create archive dir");
        let source = dir.join("payload.txt");
        std::fs::write(&source, content).expect("write source file");
        let archive = dir.join(name);
        newzip::create(&archive, &source).expect("create real zip");
        archive
    }

    /// 直接在本模块的 [`run_task`] 上跑一次批量解压。
    fn run_extract(task: Task, cancelled: bool) -> BatchResult {
        let (tx, _rx) = channel();
        let (_answer_tx, answer_rx) = channel();
        let cancel = Arc::new(AtomicBool::new(cancelled));
        let ctx = egui::Context::default();
        run_task(task, &tx, &answer_rx, cancel, &ctx)
    }

    #[test]
    fn idle_jobs_are_inactive() {
        let jobs = Jobs::default();
        assert!(!jobs.active());
        assert!(jobs.draft.is_none());
        assert!(jobs.worker.is_none());
        assert!(jobs.prompt.is_none());
        assert!(jobs.report.is_none());
    }

    #[test]
    fn pack_only_records_a_draft() {
        let inputs = paths(&["报告.txt", "照片"]);
        let mut jobs = Jobs::default();

        jobs.pack(inputs.clone());

        assert!(jobs.active());
        assert!(jobs.worker.is_none(), "pack() 不得启动后台任务");
        match jobs.draft.as_ref().expect("pack draft") {
            Draft::Pack(pack) => {
                assert_eq!(pack.inputs, inputs);
                assert!(pack.archive.is_none());
                assert!(!pack.password.enabled);
            }
            _ => panic!("expected pack draft"),
        }
    }

    #[test]
    fn mixed_separates_archives_and_skipped_content() {
        let inputs = paths(&["a.zip", "笔记.txt", "b.7z", "文件夹", "c.RAR"]);
        let mut jobs = Jobs::default();

        jobs.mixed(inputs.clone());

        match jobs.draft.as_ref().expect("mixed draft") {
            Draft::Mixed(mixed) => {
                assert_eq!(mixed.items, inputs);
                assert_eq!(mixed.archives, paths(&["a.zip", "b.7z", "c.RAR"]));
                assert_eq!(mixed.skipped, paths(&["笔记.txt", "文件夹"]));
            }
            _ => panic!("expected mixed draft"),
        }
    }

    #[test]
    fn mixed_can_turn_into_pack_or_extract_draft() {
        let mixed = MixedDraft::new(paths(&["a.zip", "笔记.txt", "b.rar"]));

        match mixed.to_pack() {
            Draft::Pack(pack) => {
                assert_eq!(pack.inputs, paths(&["a.zip", "笔记.txt", "b.rar"]));
            }
            _ => panic!("expected pack draft"),
        }

        match mixed.to_extract() {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, paths(&["a.zip", "b.rar"]));
                assert_eq!(extract.skipped, paths(&["笔记.txt"]));
                assert!(extract.parent.is_none());
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn extract_keeps_only_archives_and_lists_skips() {
        let mut jobs = Jobs::default();

        jobs.extract(paths(&["a.zip", "readme.md", "b.7z", "folder"]));

        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, paths(&["a.zip", "b.7z"]));
                assert_eq!(extract.skipped, paths(&["readme.md", "folder"]));
                assert!(extract.parent.is_none());
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn extract_loaded_uses_the_listed_archive_without_extension_rules() {
        let mut jobs = Jobs::default();
        jobs.extract_loaded(PathBuf::from("D:/下载/自解压.exe"));

        assert!(jobs.active());
        assert!(jobs.worker.is_none(), "extract_loaded 不得启动后台任务");
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, paths(&["D:/下载/自解压.exe"]));
                assert!(extract.skipped.is_empty(), "已成功列出的包不得被当作跳过项");
                assert_eq!(extract.existing, NameStrategy::Number);
                assert!(extract.parent.is_none());
                assert!(!extract.purge, "「删除原包」默认必须关闭");
            }
            _ => panic!("expected extract draft"),
        }

        // 普通入口仍然按扩展名识别：同一个 .exe 会被列为跳过，说明只有专用入口绕过识别。
        let mut plain = Jobs::default();
        plain.extract(paths(&["D:/下载/自解压.exe"]));
        match plain.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert!(extract.archives.is_empty());
                assert_eq!(extract.skipped, paths(&["D:/下载/自解压.exe"]));
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn loaded_zip_exe_is_extracted_as_zip_content_and_never_runs() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip_named(&td.path().join("src"), "示例.exe", "自解压包里的内容");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let mut draft = ExtractDraft::loaded(archive.clone());
        draft.parent = Some(out.clone());
        let (parent, archives, strategy, purge) =
            draft.prepare().expect("已成功列出的包可以直接整包解压");
        assert_eq!(archives, vec![archive.clone()]);
        assert!(!purge);

        let result = run_extract(
            Task::Extract {
                parent,
                archives,
                strategy,
                purge,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert_eq!(
            std::fs::read_to_string(out.join("示例").join("payload.txt")).unwrap(),
            "自解压包里的内容"
        );
        assert!(archive.is_file(), "整包解压只读原包，绝不执行或删除 EXE");
    }

    /// 勾选清理也不能删除 `.exe`：锁定由 verified 守卫负责，它只接受 zip/7z/rar。
    #[test]
    fn loaded_exe_purge_is_refused_and_the_original_is_kept() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip_named(&td.path().join("src"), "示例.exe", "只解压不删除");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let mut draft = ExtractDraft::loaded(archive.clone());
        draft.parent = Some(out.clone());
        draft.purge = true;
        draft.purge_confirm = PURGE_CONFIRMATION.to_owned();
        let (parent, archives, strategy, purge) = draft.prepare().expect("已输入确认词");
        assert!(purge, "授权后应把删除意图带入任务");

        let result = run_extract(
            Task::Extract {
                parent,
                archives,
                strategy,
                purge,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert!(
            result.successes[0].contains("原包已保留"),
            "{}",
            result.successes[0]
        );
        assert!(
            archive.is_file(),
            "verified 只允许 zip/7z/rar，EXE 绝不能被删除"
        );
    }

    #[test]
    fn verify_records_a_single_input() {
        let mut jobs = Jobs::default();
        jobs.verify(PathBuf::from("D:/备份/资料.zip"));

        match jobs.draft.as_ref().expect("verify draft") {
            Draft::Verify(verify) => {
                assert_eq!(verify.input, PathBuf::from("D:/备份/资料.zip"));
            }
            _ => panic!("expected verify draft"),
        }
        assert!(jobs.worker.is_none(), "verify() 不得启动后台任务");
    }

    #[test]
    fn pack_password_requires_confirmation_and_is_zeroized() {
        let mut draft = PackDraft::new(paths(&["a.txt"]));
        draft.archive = Some(PathBuf::from("out.zip"));
        draft.password.enabled = true;
        draft.password.secret.text = "s3cret".to_owned();
        draft.password.confirm.text = "other".to_owned();

        assert!(draft.prepare().is_err(), "两次密码不一致必须拒绝");

        draft.password.confirm.text = "s3cret".to_owned();
        let (archive, inputs, password) = draft.prepare().expect("valid pack draft");
        assert_eq!(archive, PathBuf::from("out.zip"));
        assert_eq!(inputs, vec![PathBuf::from("a.txt")]);
        assert_eq!(
            password.as_ref().map(|value| value.as_str()),
            Some("s3cret")
        );
        assert!(draft.password.secret.text.is_empty(), "密码输入框应被清空");
        assert!(draft.password.confirm.text.is_empty(), "确认框应被清空");
    }

    #[test]
    fn pack_password_can_be_disabled_or_must_not_be_empty() {
        let mut password = PackPassword::default();
        password.secret.text = "residual".to_owned();
        assert!(password.validate_and_take().unwrap().is_none());
        assert!(password.secret.text.is_empty());

        password.enabled = true;
        assert!(password.validate_and_take().is_err(), "空密码必须拒绝");

        password.secret.text = "same".to_owned();
        password.confirm.text = "same".to_owned();
        assert_eq!(
            password
                .validate_and_take()
                .unwrap()
                .as_ref()
                .map(|value| value.as_str()),
            Some("same")
        );
    }

    #[test]
    fn pack_requires_archive_and_inputs() {
        let mut draft = PackDraft::new(Vec::new());
        assert!(draft.prepare().is_err());

        let mut draft = PackDraft::new(paths(&["a.txt"]));
        assert!(draft.prepare().is_err(), "未选择保存路径必须拒绝");
        draft.archive = Some(PathBuf::from("a.7z"));
        assert!(draft.prepare().is_err(), "非 .zip 后缀必须拒绝");
    }

    #[test]
    fn password_prompt_requires_input_and_defaults_to_no_reuse() {
        let mut prompt = Prompt::new(0, 3, "a.zip".to_owned(), true, false);
        assert!(!prompt.reuse, "复用密码的复选框默认必须关闭");
        assert!(prompt.can_reuse);

        assert!(prompt.answer().is_none(), "空密码不能提交");
        assert!(prompt.error.is_some());

        prompt.secret.text = "pw".to_owned();
        match prompt.answer().expect("valid password") {
            Answer::Password { password, reuse } => {
                assert_eq!(password.as_str(), "pw");
                assert!(!reuse, "未勾选时不得复用密码");
            }
            _ => panic!("expected password answer"),
        }
        assert!(prompt.secret.text.is_empty(), "提交后必须清空密码");
        assert!(prompt.error.is_none());
    }

    #[test]
    fn reuse_requires_opt_in_and_remaining_items() {
        let mut prompt = Prompt::new(0, 3, "a.zip".to_owned(), true, false);
        prompt.secret.text = "pw".to_owned();
        prompt.reuse = true;
        match prompt.answer().expect("valid password") {
            Answer::Password { reuse, .. } => assert!(reuse),
            _ => panic!("expected password answer"),
        }

        // 最后一项没有“其余”可复用，即使勾选也不允许复用。
        let mut last = Prompt::new(2, 3, "b.zip".to_owned(), false, true);
        last.secret.text = "pw".to_owned();
        last.reuse = true;
        match last.answer().expect("valid password") {
            Answer::Password { reuse, .. } => assert!(!reuse),
            _ => panic!("expected password answer"),
        }
    }

    #[test]
    fn encrypted_errors_are_detected_in_the_chained_message() {
        let nested = anyhow::anyhow!("zip error: invalid password").context("解压 a.zip 失败");
        assert!(requires_password(&format!("{nested:#}")));
        assert!(requires_password(
            "压缩包 a.zip 中的条目 \"x\" 已加密，必须提供密码才能解压或校验"
        ));
        assert!(requires_password("AES encrypted entry"));
        assert!(!requires_password("CRC 校验失败"));
    }

    #[test]
    fn free_destination_skips_existing_and_reserved_names() {
        let td = tempfile::tempdir().unwrap();
        let parent = td.path();
        std::fs::create_dir(parent.join("报表")).unwrap();
        std::fs::create_dir(parent.join("报表 (2)")).unwrap();

        let reserved = HashSet::new();
        let first = free_destination(parent, "报表", &reserved).expect("free name");
        assert_eq!(first, parent.join("报表 (3)"));

        let mut reserved = HashSet::new();
        reserved.insert(first);
        let second = free_destination(parent, "报表", &reserved).expect("free name");
        assert_eq!(second, parent.join("报表 (4)"));
        assert!(
            !parent.join("报表 (3)").exists() && !parent.join("报表 (4)").exists(),
            "只挑选名字，绝不提前创建目录"
        );
    }

    #[test]
    fn plan_destination_follows_the_selected_strategy() {
        let td = tempfile::tempdir().unwrap();
        let parent = td.path();
        std::fs::create_dir(parent.join("报表")).unwrap();
        let reserved = HashSet::new();

        match plan_destination(parent, "报表", NameStrategy::Number, &reserved) {
            Ok(Destination::Extract(dest)) => assert_eq!(dest, parent.join("报表 (2)")),
            _ => panic!("默认策略应换用新名字"),
        }
        match plan_destination(parent, "报表", NameStrategy::Skip, &reserved) {
            Ok(Destination::Skip(dest)) => assert_eq!(dest, parent.join("报表")),
            _ => panic!("跳过策略应保留原有文件夹"),
        }
        match plan_destination(parent, "报表", NameStrategy::Error, &reserved) {
            Err(message) => assert!(message.contains("已存在"), "{message}"),
            _ => panic!("报错策略必须拒绝已存在的目标"),
        }
        assert!(
            !parent.join("报表 (2)").exists(),
            "选择目标时绝不能创建目录"
        );
    }

    #[test]
    fn extract_draft_defaults_to_numbered_folders() {
        let mut jobs = Jobs::default();
        jobs.extract(paths(&["a.zip"]));

        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => assert_eq!(extract.existing, NameStrategy::Number),
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn preview_marks_conflicts_without_creating_directories() {
        let td = tempfile::tempdir().unwrap();
        let parent = td.path().join("out");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(parent.join("报表")).unwrap();

        let mut draft = ExtractDraft::new(paths(&["D:/x/报表.zip"]), Vec::new());
        draft.parent = Some(parent.clone());

        let rows = draft.preview();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].dest, parent.join("报表 (2)"));
        assert!(rows[0].conflict.is_none());

        draft.existing = NameStrategy::Skip;
        let rows = draft.preview();
        assert_eq!(rows[0].dest, parent.join("报表"));
        assert_eq!(rows[0].conflict, Some("已存在，将跳过"));
        assert!(
            !parent.join("报表 (2)").exists(),
            "预览绝不能创建任何文件夹"
        );
    }

    #[test]
    fn archive_stems_are_sanitised_for_directory_names() {
        assert_eq!(safe_stem(Path::new("D:/x/报表.zip")), "报表");
        assert_eq!(safe_stem(Path::new("D:/x/a:b?.7z")), "ab");
        assert_eq!(safe_stem(Path::new("D:/x/...")), "解压结果");
        assert_eq!(safe_stem(Path::new("D:/x/存档. ")), "存档");
    }

    #[test]
    fn zip_names_are_normalised() {
        assert_eq!(ensure_zip_name(Path::new("a.zip")), PathBuf::from("a.zip"));
        assert_eq!(ensure_zip_name(Path::new("a.ZIP")), PathBuf::from("a.ZIP"));
        assert_eq!(ensure_zip_name(Path::new("a.tar")), PathBuf::from("a.zip"));
        assert_eq!(ensure_zip_name(Path::new("a")), PathBuf::from("a.zip"));
    }

    #[test]
    fn default_archive_path_keeps_parent_and_stem() {
        assert_eq!(
            default_archive_path(&paths(&["工作/报表.xlsx"])),
            Some(PathBuf::from("工作/报表.zip"))
        );
        assert_eq!(default_archive_path(&[]), None);
    }

    #[test]
    fn partial_failure_keeps_successful_items_in_the_error() {
        let result = BatchResult {
            total: 2,
            successes: vec!["已解压 a.zip → C:/输出/a".to_owned()],
            failures: vec!["b.zip：CRC 校验失败".to_owned()],
            ..BatchResult::default()
        };

        let report = Report::from_result(result);
        match &report.outcome {
            Err(message) => {
                assert!(message.contains("完成 1 项"), "{message}");
                assert!(message.contains("a.zip"), "{message}");
                assert!(message.contains("b.zip"), "{message}");
                assert!(message.contains("CRC"), "{message}");
            }
            Ok(_) => panic!("部分失败必须返回错误"),
        }
        assert_eq!(report.successes.len(), 1);
        assert_eq!(report.failures.len(), 1);
    }

    #[test]
    fn full_success_returns_message_and_archive_path() {
        let archive = PathBuf::from("C:/输出/a.zip");
        let result = BatchResult {
            total: 1,
            successes: vec![format!("已创建 {}", archive.display())],
            archive: Some(archive.clone()),
            ..BatchResult::default()
        };

        let report = Report::from_result(result);
        match report.outcome {
            Ok((message, Some(path))) => {
                assert!(message.contains("已创建"), "{message}");
                assert_eq!(path, archive);
            }
            _ => panic!("全部成功应返回 Ok 与压缩包路径"),
        }
    }

    #[test]
    fn cancellation_is_reported_as_error_with_finished_work() {
        let result = BatchResult {
            total: 3,
            cancelled: true,
            successes: vec!["校验通过：a.zip".to_owned()],
            skipped: vec!["b.zip（未提供密码）".to_owned()],
            ..BatchResult::default()
        };

        let report = Report::from_result(result);
        match report.outcome {
            Err(message) => {
                assert!(message.contains("已取消剩余任务"), "{message}");
                assert!(message.contains("a.zip"), "{message}");
                assert!(message.contains("b.zip"), "{message}");
            }
            Ok(_) => panic!("取消必须返回错误"),
        }
    }

    #[test]
    fn skipped_only_batch_is_still_ok_with_a_note() {
        let result = BatchResult {
            total: 1,
            skipped: vec!["a.zip（未提供密码）".to_owned()],
            ..BatchResult::default()
        };

        let report = Report::from_result(result);
        match report.outcome {
            Ok((message, None)) => assert!(message.contains("跳过"), "{message}"),
            _ => panic!("跳过不应被当作失败"),
        }
    }

    #[test]
    fn cancelling_clears_prompt_and_notifies_paused_worker() {
        let mut jobs = Jobs::default();
        let (_event_tx, event_rx) = channel();
        let (answer_tx, answer_rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));

        jobs.worker = Some(Worker {
            rx: event_rx,
            answer: answer_tx,
            cancel: Arc::clone(&cancel),
            title: "正在解压",
        });
        jobs.prompt = Some(Prompt::new(0, 2, "a.zip".to_owned(), true, false));

        jobs.request_cancel();

        assert!(cancel.load(Ordering::SeqCst));
        assert!(jobs.prompt.is_none(), "取消后必须关闭密码框");
        assert!(matches!(
            answer_rx.recv_timeout(Duration::from_millis(200)),
            Ok(Answer::Cancel)
        ));
        assert!(jobs.active());
    }

    #[test]
    fn extract_task_publishes_a_real_zip() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path(), "hello.txt", "你好，NewZip 0.5.0");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(!result.cancelled);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert_eq!(
            std::fs::read_to_string(out.join("pack").join("hello.txt")).unwrap(),
            "你好，NewZip 0.5.0",
            "真实 ZIP 必须真正落盘"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-"))
            .collect();
        assert!(leftovers.is_empty(), "不应留下临时目录：{leftovers:?}");
    }

    #[test]
    fn existing_folder_is_preserved_and_numbered() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "新的内容");
        let out = td.path().join("out");
        let existing = out.join("pack");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep.txt"), "原有内容").unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt")).unwrap(),
            "原有内容",
            "同名文件夹里的原有文件必须保持不动"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("pack (2)").join("hello.txt")).unwrap(),
            "新的内容",
            "默认策略应解压到自动编号的新文件夹"
        );
    }

    #[test]
    fn archives_with_the_same_stem_get_distinct_folders() {
        let td = tempfile::tempdir().unwrap();
        let first = sample_zip(&td.path().join("a"), "one.txt", "第一个");
        let second = sample_zip(&td.path().join("b"), "two.txt", "第二个");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![first, second],
                strategy: NameStrategy::Number,
                purge: false,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 2, "{:?}", result.successes);
        assert_eq!(
            std::fs::read_to_string(out.join("pack").join("one.txt")).unwrap(),
            "第一个"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("pack (2)").join("two.txt")).unwrap(),
            "第二个"
        );
    }

    #[test]
    fn skip_strategy_leaves_the_existing_folder_alone() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "新的内容");
        let out = td.path().join("out");
        let existing = out.join("pack");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep.txt"), "原有内容").unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive],
                strategy: NameStrategy::Skip,
                purge: false,
            },
            false,
        );

        assert!(result.successes.is_empty());
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.skipped.len(), 1, "{:?}", result.skipped);
        assert!(result.skipped[0].contains("pack"), "{:?}", result.skipped);
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt")).unwrap(),
            "原有内容"
        );
        assert!(!out.join("pack (2)").exists(), "跳过时不得创建新文件夹");
    }

    #[test]
    fn error_strategy_reports_and_stops_without_overwriting() {
        let td = tempfile::tempdir().unwrap();
        let first = sample_zip(&td.path().join("a"), "one.txt", "一");
        let second = sample_zip(&td.path().join("b"), "two.txt", "二");
        let out = td.path().join("out");
        let existing = out.join("pack");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep.txt"), "原有内容").unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![first, second],
                strategy: NameStrategy::Error,
                purge: false,
            },
            false,
        );

        assert!(result.successes.is_empty());
        assert_eq!(result.failures.len(), 1, "{:?}", result.failures);
        assert!(
            result.failures[0].contains("已存在"),
            "{:?}",
            result.failures
        );
        assert_eq!(result.skipped.len(), 1, "应说明剩余项目未处理");
        assert!(result.skipped[0].contains("未处理"), "{:?}", result.skipped);
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt")).unwrap(),
            "原有内容"
        );
        assert!(!out.join("pack (2)").exists(), "报错策略不得创建替代文件夹");
    }

    #[test]
    fn failed_extraction_never_deletes_an_existing_folder() {
        let td = tempfile::tempdir().unwrap();
        let out = td.path().join("out");
        let existing = out.join("pack");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep.txt"), "原有内容").unwrap();
        // 伪造损坏的 ZIP：以 PK 开头但结构无效，解压必然失败。
        let broken = td.path().join("pack.zip");
        std::fs::write(&broken, b"PK\x03\x04broken").unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![broken],
                strategy: NameStrategy::Number,
                purge: false,
            },
            false,
        );

        assert_eq!(result.failures.len(), 1, "{:?}", result.failures);
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt")).unwrap(),
            "原有内容",
            "失败后不得删除任何已有目录"
        );
        assert!(!out.join("pack (2)").exists(), "失败不应留下目标目录");
    }

    #[test]
    fn cancellation_keeps_existing_folders() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "新的内容");
        let out = td.path().join("out");
        let existing = out.join("pack");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("keep.txt"), "原有内容").unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
            },
            true,
        );

        assert!(result.cancelled);
        assert!(result.successes.is_empty());
        assert!(result.skipped.is_empty());
        assert!(result.failures.is_empty());
        assert_eq!(
            std::fs::read_to_string(existing.join("keep.txt")).unwrap(),
            "原有内容"
        );
        assert!(!out.join("pack (2)").exists(), "取消时不得创建或删除目录");
    }

    #[test]
    fn purge_defaults_off_and_is_never_remembered() {
        let mut jobs = Jobs::default();
        jobs.extract(paths(&["a.zip"]));

        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert!(!extract.purge, "「删除原包」默认必须关闭");
                assert!(extract.purge_confirm.is_empty(), "不得预填确认词");
            }
            _ => panic!("expected extract draft"),
        }

        // 重新打开一个草稿仍然是关闭状态：不记忆上一次的勾选。
        let mut again = Jobs::default();
        again.extract(paths(&["b.zip"]));
        match again.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => assert!(!extract.purge),
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn purge_requires_the_exact_confirmation_word() {
        let mut draft = ExtractDraft::new(paths(&["D:/x/a.zip"]), Vec::new());
        draft.parent = Some(PathBuf::from("D:/输出"));
        let (_, _, _, purge) = draft.prepare().expect("未勾选删除原包时可以直接开始");
        assert!(!purge, "未勾选时任务不能带删除意图");

        draft.purge = true;
        assert!(draft.prepare().is_err(), "未输入确认词必须拒绝");
        draft.purge_confirm = "删除".to_owned();
        assert!(draft.prepare().is_err(), "确认词不完整必须拒绝");
        draft.purge_confirm = format!(" {PURGE_CONFIRMATION} ");
        let (_, _, _, purge) = draft.prepare().expect("输入确认词后可以开始");
        assert!(purge, "输入确认词后必须把删除意图带入任务");
    }

    #[test]
    fn start_button_stays_disabled_until_parent_and_purge_are_ready() {
        let mut draft = ExtractDraft::new(paths(&["D:/x/a.zip"]), Vec::new());
        assert_eq!(draft.blocked_reason(), Some("请先选择父文件夹"));

        draft.parent = Some(PathBuf::from("D:/输出"));
        assert!(draft.blocked_reason().is_none(), "选好父文件夹后应可开始");

        // 勾选清理但没输入确认词：按钮必须仍然不可用，prepare 也要拒绝。
        draft.purge = true;
        assert_eq!(
            draft.blocked_reason(),
            Some("请先原样输入确认词，完成删除授权")
        );
        assert!(draft.prepare().is_err(), "prepare 的兜底检查必须保留");

        draft.purge_confirm = "删除".to_owned();
        assert!(draft.blocked_reason().is_some(), "确认词不完整仍不可用");

        draft.purge_confirm = PURGE_CONFIRMATION.to_owned();
        assert!(draft.blocked_reason().is_none(), "授权后应可开始");
        assert!(draft.prepare().is_ok());

        // 没有可解压内容时按钮不可用，不受父文件夹影响。
        let empty = ExtractDraft::new(Vec::new(), Vec::new());
        assert_eq!(empty.blocked_reason(), Some("没有可解压的压缩包"));
    }

    #[test]
    fn cleanup_without_opt_in_never_touches_the_archive() {
        let op = ItemOp::Extract {
            archive: PathBuf::from("C:/数据/a.zip"),
            dest: PathBuf::from("C:/输出/a"),
        };
        let cleanup = Cleanup::begin(&op, false);
        assert!(
            matches!(cleanup, Cleanup::Disabled),
            "未勾选时不得锁定或删除任何文件"
        );

        let message = Cleanup::Disabled.settle(&op, None, &AtomicBool::new(false));
        assert!(message.contains("已解压"), "{message}");
        assert!(!message.contains("保留"), "{message}");
        assert!(!message.contains("删除"), "{message}");
    }

    #[test]
    fn unlockable_archive_is_extracted_but_kept_with_the_reason() {
        let op = ItemOp::Extract {
            archive: PathBuf::from("C:/数据/备份.tar"),
            dest: PathBuf::from("C:/输出/备份"),
        };
        let message = Cleanup::Unlocked("仅支持 .zip、.7z、.rar 单卷压缩包".to_owned()).settle(
            &op,
            None,
            &AtomicBool::new(false),
        );
        assert!(message.contains("已解压"), "{message}");
        assert!(message.contains("原包已保留"), "{message}");
        assert!(message.contains("单卷"), "{message}");
    }

    #[test]
    fn extract_without_opt_in_keeps_the_original_archive() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "保留原包");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive.clone()],
                strategy: NameStrategy::Number,
                purge: false,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert!(archive.is_file(), "未勾选删除原包时必须保留原包");
        assert!(
            !result.successes[0].contains("删除"),
            "{}",
            result.successes[0]
        );
        assert_eq!(
            std::fs::read_to_string(out.join("pack").join("hello.txt")).unwrap(),
            "保留原包"
        );
    }

    #[test]
    fn opt_in_purge_deletes_the_original_after_real_extraction() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "复核后删除");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive.clone()],
                strategy: NameStrategy::Number,
                purge: true,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert!(
            result.successes[0].contains("永久删除原包"),
            "{}",
            result.successes[0]
        );
        assert!(!archive.exists(), "复核通过后应永久删除原包");
        assert_eq!(
            std::fs::read_to_string(out.join("pack").join("hello.txt")).unwrap(),
            "复核后删除"
        );
    }

    #[test]
    fn cancelled_purge_batch_keeps_every_original_archive() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "取消");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive.clone()],
                strategy: NameStrategy::Number,
                purge: true,
            },
            true,
        );

        assert!(result.cancelled);
        assert!(result.successes.is_empty());
        assert!(archive.is_file(), "取消后不得删除原包");
        assert!(!out.join("pack").exists(), "取消时不得解压或创建目标");
    }

    #[test]
    fn purge_refused_lock_still_extracts_and_keeps_the_archive() {
        let td = tempfile::tempdir().unwrap();
        let source = td.path().join("src");
        sample_zip(&source, "hello.txt", "照常解压");
        // 单文件内容仍是普通 ZIP，但保留清理模块明确拒绝的分卷式文件名。
        // 不能用伪造的 pack.z01：0.6.1 会把真实 ZIP 与相邻 z01 一起交给
        // 分卷引擎，而该伪造卷组本来就必须在解压前被拒绝。
        let archive = source.join("pack.part1.zip");
        std::fs::rename(source.join("pack.zip"), &archive).unwrap();
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive.clone()],
                strategy: NameStrategy::Number,
                purge: true,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert!(
            result.successes[0].contains("原包已保留"),
            "{}",
            result.successes[0]
        );
        assert!(archive.is_file(), "拿不到锁时必须保留原包");
        assert_eq!(
            std::fs::read_to_string(out.join("pack.part1").join("hello.txt")).unwrap(),
            "照常解压"
        );
    }

    #[test]
    fn skipped_purge_item_never_deletes_the_archive() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "新内容");
        let out = td.path().join("out");
        std::fs::create_dir_all(out.join("pack")).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out,
                archives: vec![archive.clone()],
                strategy: NameStrategy::Skip,
                purge: true,
            },
            false,
        );

        assert_eq!(result.skipped.len(), 1, "{:?}", result.skipped);
        assert!(result.successes.is_empty());
        assert!(archive.is_file(), "跳过时绝不能删除原包");
    }

    #[test]
    fn failed_purge_extraction_never_deletes_the_archive() {
        let td = tempfile::tempdir().unwrap();
        let broken = td.path().join("pack.zip");
        std::fs::write(&broken, b"PK\x03\x04broken").unwrap();
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out,
                archives: vec![broken.clone()],
                strategy: NameStrategy::Number,
                purge: true,
            },
            false,
        );

        assert_eq!(result.failures.len(), 1, "{:?}", result.failures);
        assert!(result.successes.is_empty());
        assert!(broken.is_file(), "报错时必须保留原包");
    }
}
