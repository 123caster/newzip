//! 安全合并解压面板。
//!
//! 流程固定为四步，任何一步都不会删除或修改原压缩包：
//! 1. 用户点「开始合并解压」后，后台线程用 [`newzip::extract_with_password_progress`]
//!    把整包解压到目标盘上一个独立的 `TempDir` 子目录（`<目标>/.newzip-merge-*`），
//!    绝不解压到目标目录本身；解压时按文件数与字节数回报进度。
//! 2. 解压完成后在后台比对暂存内容与目标目录，只把**同名已有文件**列为冲突，
//!    并默认选择「跳过」。归档时间只取 ZIP 中央目录记录的本地时间，再经 Windows
//!    本地时区 API 换成系统时间与目标文件的最后写入时间比较；其它格式、无效
//!    日期或读取失败一律标为「未知」，绝不拿刚解压出来的时间冒充。
//! 3. 用户逐项选择策略（跳过 / 自动编号 / 覆盖 / 仅较新时覆盖），可一键应用到
//!    全部；随后还要再点一次「确认合并」才会写入。
//! 4. 提交在后台线程逐文件进行：先在同目录写临时文件并刷盘，再用重命名发布；
//!    被覆盖的原文件先移动到备份目录，失败或取消时按相反顺序回滚。回滚失败的
//!    内容留在备份目录里并明确告知路径，绝不静默丢弃。
//!    暂存里的空目录（含嵌套）也会合并过去：确认后先逐级创建并记入回滚日志，
//!    目标同名位置是文件、链接或重解析点时在预览阶段就拒绝。
//!    写入过程中按已处理文件数回报进度。
//!
//! 写入前拒绝：路径逃逸、暂存或目标里的链接/重解析点、文件与目录类型冲突、
//! 覆盖原压缩包或它的分卷、预览之后目标文件被改动。
//!
//! 合并成功后尽力把源包的下载来源标记（Mark-of-the-Web）带到**本次发布出去
//! 的那些文件**上：只按发布日志里的路径传播，目标目录里用户自己原有的文件
//! 不会被顺手标记；标记写失败不影响合并结果。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, RichText, ScrollArea, Vec2};
use tempfile::{Builder, NamedTempFile, TempDir};
use walkdir::WalkDir;
use zeroize::Zeroizing;

const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);
const ERROR: Color32 = Color32::from_rgb(0xC2, 0x4A, 0x35);

/// 合并解压使用的默认并行线程数（与库的 1..=32 约定一致）。
/// 设置中心未指定并发（`threads = 0`）时沿用该值。
const MERGE_JOBS: usize = 4;
/// 合并解压并发允许的上限；手动设置超出范围时收进来。
const MERGE_JOBS_MAX: usize = 32;
/// 自动编号最多尝试的序号。
const MAX_NAME_ATTEMPTS: usize = 10_000;
/// 暂存目录前缀。
const STAGING_PREFIX: &str = ".newzip-merge-";
/// 备份目录前缀；只在确实需要替换已有文件时创建。
const BACKUP_PREFIX: &str = ".newzip-merge-backup-";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

// ---------------------------------------------------------------------------
// 公共入口
// ---------------------------------------------------------------------------

/// 面板状态机。所有窗口、后台线程与结果都由它自己持有，集成方只需每帧调用
/// [`Merge::show`]，并用 [`Merge::active`] 判断是否挡住了其它操作。
#[derive(Default)]
pub(super) struct Merge {
    panel: Option<Panel>,
}

impl Merge {
    /// 登记一次合并解压请求。`dest` 必须是**已存在**的目录；这里只记录参数，
    /// 不解压、不创建目录、不碰任何文件。
    /// 仅单测使用；生产路径走 [`Merge::open_with_options`]。
    #[cfg(test)]
    pub(super) fn open(&mut self, archive: PathBuf, dest: PathBuf) {
        self.open_with_options(archive, dest, &crate::options::Options::default());
    }

    /// 按设置中心的偏好登记请求：同名文件的初始策略与 ZIP 并发、完成后打开目录。
    ///
    /// 同名文件默认策略只作为冲突清单的**初始值**：`file_conflict = 1` 跳过、
    /// `2` 自动编号、`0` 视为「询问」保持逐项人工选择（仍显示为默认跳过）。
    /// 无论哪种默认值，覆盖都必须由用户在预览后逐项或批量明确选择并确认，
    /// 绝不静默覆盖；面板随后打开或合并进行中时不再跟随新设置。
    pub(super) fn open_with_options(
        &mut self,
        archive: PathBuf,
        dest: PathBuf,
        options: &crate::options::Options,
    ) {
        if let Some(cancel) = self.panel.as_ref().and_then(|panel| panel.cancel.clone()) {
            cancel.store(true, Ordering::SeqCst);
        }
        let mut panel = Panel::new(archive, dest);
        panel.apply_options(options);
        self.panel = Some(panel);
    }

    /// 面板是否仍在使用中（含后台任务、冲突清单和结果页）。
    pub(super) fn active(&self) -> bool {
        self.panel.is_some()
    }

    /// 每帧绘制；用户关闭后自动清空状态。
    pub(super) fn show(&mut self, ctx: &egui::Context) {
        let Some(panel) = self.panel.as_mut() else {
            return;
        };
        // 提交阶段可能正在回滚，此时不能让窗口直接退出，否则回滚会被中断。
        if matches!(panel.phase, Phase::Extracting | Phase::Committing)
            && ctx.input(|input| input.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        panel.poll(ctx);
        if panel.ui(ctx) {
            if let Some(cancel) = &panel.cancel {
                cancel.store(true, Ordering::SeqCst);
            }
            self.panel = None;
        }
    }
}

// ---------------------------------------------------------------------------
// 冲突策略与时间判定
// ---------------------------------------------------------------------------

/// 目标已有同名文件时的处理方式；默认跳过。任何策略都不会删除目标目录里的
/// 其它文件。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Policy {
    /// 保留目标文件，不写入这一项。
    #[default]
    Skip,
    /// 自动编号（`名称 (2).ext`），两份都保留。
    Number,
    /// 覆盖目标文件；原文件先备份，失败可回滚。
    Overwrite,
    /// 仅当归档时间晚于目标文件时覆盖；时间未知或不新则跳过。
    Newer,
}

impl Policy {
    const ALL: [Policy; 4] = [
        Policy::Skip,
        Policy::Number,
        Policy::Overwrite,
        Policy::Newer,
    ];

    fn label(self) -> &'static str {
        match self {
            Policy::Skip => "跳过",
            Policy::Number => "自动编号",
            Policy::Overwrite => "覆盖",
            Policy::Newer => "仅较新时覆盖",
        }
    }
}

/// 归档时间与目标文件时间的比较结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TimeVerdict {
    /// 归档时间更晚，可以覆盖。
    ArchiveNewer,
    /// 归档时间不晚于目标文件。
    NotNewer,
    /// 时间未知（非 ZIP、日期无效或读取失败）；「仅较新时覆盖」必须跳过。
    #[default]
    Unknown,
}

impl TimeVerdict {
    fn label(self) -> &'static str {
        match self {
            TimeVerdict::ArchiveNewer => "归档较新",
            TimeVerdict::NotNewer => "目标较新或不旧",
            TimeVerdict::Unknown => "时间未知",
        }
    }
}

fn verdict_of(archive: Option<SystemTime>, target: Option<SystemTime>) -> TimeVerdict {
    match (archive, target) {
        (Some(archive), Some(target)) if archive > target => TimeVerdict::ArchiveNewer,
        (Some(_), Some(_)) => TimeVerdict::NotNewer,
        _ => TimeVerdict::Unknown,
    }
}

/// 目标文件在预览时的指纹：长度、最后写入时间与属性。提交前必须仍然一致。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sig {
    len: u64,
    modified: Option<SystemTime>,
    attrs: u32,
}

impl Sig {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            attrs: attributes(meta),
        }
    }
}

/// 一个同名冲突项。只有目标已存在同名文件的条目才会进入清单。
#[derive(Clone, Debug)]
struct Item {
    rel: PathBuf,
    policy: Policy,
    verdict: TimeVerdict,
    sig: Option<Sig>,
    archive_time: Option<SystemTime>,
    target_time: Option<SystemTime>,
}

impl Item {
    fn new(rel: PathBuf, sig: Sig, archive_time: Option<SystemTime>) -> Self {
        let target_time = sig.modified;
        Self {
            rel,
            policy: Policy::Skip,
            verdict: verdict_of(archive_time, target_time),
            sig: Some(sig),
            archive_time,
            target_time,
        }
    }
}

/// 后台比对的结果：只有冲突需要用户决定，其余文件在提交时直接写入。
#[derive(Debug, Default)]
struct Plan {
    conflicts: Vec<Item>,
    new_count: usize,
}

/// Review 页的预计写入统计，口径与提交时 `commit` 的实际分支一致：
/// 「仅较新时覆盖」只在判定为 `ArchiveNewer` 时计入覆盖，`NotNewer` 与
/// `Unknown` 在提交时都会跳过，因此计入跳过。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PlannedTally {
    /// 无冲突、提交时直接写入的新文件数。
    added: usize,
    /// 实际会覆盖目标的冲突数（含 Newer 且归档较新）。
    overwrite: usize,
    /// 实际会以自动编号写出的冲突数。
    numbered: usize,
    /// 跳过（含用户选跳过与 Newer 未通过时间判定）的冲突数。
    skipped: usize,
}

impl PlannedTally {
    fn of(new_count: usize, items: &[Item]) -> Self {
        let mut tally = Self {
            added: new_count,
            ..Self::default()
        };
        for item in items {
            match item.policy {
                Policy::Skip => tally.skipped += 1,
                Policy::Number => tally.numbered += 1,
                Policy::Overwrite => tally.overwrite += 1,
                Policy::Newer => match item.verdict {
                    TimeVerdict::ArchiveNewer => tally.overwrite += 1,
                    TimeVerdict::NotNewer | TimeVerdict::Unknown => tally.skipped += 1,
                },
            }
        }
        tally
    }

    /// 确认后写出的文件总数：新增 + 覆盖 + 自动编号。
    fn writing(self) -> usize {
        self.added + self.overwrite + self.numbered
    }
}

/// 当前冲突清单所有条目 policy 一致时返回该 policy；清单为空或混合时返回
/// `None`，用于决定「应用到全部」按钮是否高亮。
fn uniform_policy(items: &[Item]) -> Option<Policy> {
    let first = items.first()?.policy;
    items
        .iter()
        .all(|item| item.policy == first)
        .then_some(first)
}

// ---------------------------------------------------------------------------
// 面板状态
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Ready,
    Extracting,
    Review,
    Committing,
    Done,
}

enum Msg {
    Extracted(Result<Plan, String>),
    Committed(Box<Report>),
    Cancelled,
    /// 解压阶段的文件级进度 `(已完成文件数, 文件总数, 已处理字节数)`；
    /// `files_total == 0` 表示该格式由随包引擎处理，给不出文件级数字。
    ExtractProgress {
        files_done: usize,
        files_total: usize,
        bytes: u64,
    },
    /// 提交阶段的进度 `(已处理文件数, 文件总数)`。
    CommitProgress {
        done: usize,
        total: usize,
    },
}

struct Panel {
    archive: PathBuf,
    dest: PathBuf,
    phase: Phase,
    use_password: bool,
    password: Zeroizing<String>,
    staging: Option<TempDir>,
    /// 暂存目录里实际存放解压结果的位置，提交时从这里逐文件发布。
    payload: Option<PathBuf>,
    items: Vec<Item>,
    new_count: usize,
    report: Option<Report>,
    cancel: Option<Arc<AtomicBool>>,
    /// 解压阶段的实时进度；开始新一轮时清零。
    extract_progress: (usize, usize, u64),
    /// 提交阶段的实时进度；开始新一轮时清零。
    commit_progress: (usize, usize),
    /// 后台解压的并行线程数：来自设置（1..=32），未指定时沿用默认 4。
    merge_jobs: usize,
    /// 同名文件的初始默认策略：设置里的「自动编号」或「跳过」；默认跳过。
    /// 任何值都只是**初始**选择，提交仍须逐项/批量明确确认。
    default_policy: Policy,
    /// 完成后是否用系统文件管理器打开目标目录；只在成功合并后触发一次。
    open_dest: bool,
    /// 打开目标目录的执行器；默认用系统文件管理器，测试注入记录器。
    reveal: fn(&Path) -> Result<(), String>,
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
}

impl Panel {
    fn new(archive: PathBuf, dest: PathBuf) -> Self {
        let (tx, rx) = channel();
        Self {
            archive,
            dest,
            phase: Phase::Ready,
            use_password: false,
            password: Zeroizing::new(String::new()),
            staging: None,
            payload: None,
            items: Vec::new(),
            new_count: 0,
            report: None,
            cancel: None,
            extract_progress: (0, 0, 0),
            commit_progress: (0, 0),
            merge_jobs: MERGE_JOBS,
            default_policy: Policy::Skip,
            open_dest: false,
            reveal: crate::jobs::reveal_folder,
            rx,
            tx,
        }
    }

    /// 把设置中心的偏好应用到即将开始的面板上：ZIP 并发、同名文件初始策略、
    /// 完成后打开目标目录。只在登记请求时调用一次；面板打开后不再跟随设置。
    fn apply_options(&mut self, options: &crate::options::Options) {
        // 未指定（0 自动）沿用默认 4；手动值收进 1..=32。
        if options.threads > 0 {
            self.merge_jobs = (options.threads as usize).clamp(1, MERGE_JOBS_MAX);
        }
        // 同名文件默认值：只作为冲突清单的初始选择；「询问」仍按逐项人工处理。
        self.default_policy = match options.file_conflict {
            1 => Policy::Skip,
            2 => Policy::Number,
            _ => Policy::Skip,
        };
        self.open_dest = options.open_folder;
    }

    /// 取出一次性密码；未勾选或为空时返回 `None`（空密码交给库按无密码处理）。
    /// 未使用的输入包在 [`Zeroizing`] 里，离开作用域即清零。
    fn take_password(&mut self) -> Option<Zeroizing<String>> {
        let entered = Zeroizing::new(std::mem::take(&mut *self.password));
        if !self.use_password || entered.is_empty() {
            return None;
        }
        Some(entered)
    }

    fn finish(&mut self, report: Report) {
        self.staging = None;
        self.payload = None;
        self.items.clear();
        self.cancel = None;
        self.report = Some(report);
        self.phase = Phase::Done;
    }

    fn fail(&mut self, message: String) {
        let mut report = Report::default();
        report.lines.push(message);
        self.finish(report);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mut messages = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            messages.push(msg);
        }
        for msg in messages {
            match msg {
                Msg::Extracted(Ok(plan)) => {
                    // 应用初始默认策略：只在进入预览时套一次，之后用户逐项修改。
                    let mut items = plan.conflicts;
                    for item in &mut items {
                        item.policy = self.default_policy;
                    }
                    self.items = items;
                    self.new_count = plan.new_count;
                    self.cancel = None;
                    self.phase = Phase::Review;
                }
                Msg::Extracted(Err(message)) => {
                    self.fail(format!("解压到暂存目录失败：{message}"));
                }
                Msg::Committed(report) => {
                    let done = self.open_dest && report.ok;
                    let dest = self.dest.clone();
                    let reveal = self.reveal;
                    self.finish(*report);
                    if done {
                        // 偏好「完成后打开目录」：合并成功后尽力打开目标目录，
                        // 失败不影响合并结果，也不弹出额外提示。
                        let _ = reveal(&dest);
                    }
                }
                Msg::Cancelled => {
                    let mut report = Report {
                        cancelled: true,
                        ..Report::default()
                    };
                    report
                        .lines
                        .push("已取消，未向目标目录写入任何内容".to_owned());
                    self.finish(report);
                }
                // 进度事件不改变阶段，只更新数字。
                Msg::ExtractProgress {
                    files_done,
                    files_total,
                    bytes,
                } => {
                    self.extract_progress = (files_done, files_total, bytes);
                }
                Msg::CommitProgress { done, total } => {
                    self.commit_progress = (done, total);
                }
            }
            ctx.request_repaint();
        }
    }

    fn start_extract(&mut self, ctx: &egui::Context) {
        if self.phase != Phase::Ready {
            return;
        }
        if let Err(message) = check_dest_dir(&self.dest) {
            self.fail(message);
            return;
        }
        let temp = match Builder::new().prefix(STAGING_PREFIX).tempdir_in(&self.dest) {
            Ok(temp) => temp,
            Err(error) => {
                self.fail(format!(
                    "无法在 {} 创建暂存目录：{error}",
                    self.dest.display()
                ));
                return;
            }
        };
        let payload = temp.path().join("payload");
        self.staging = Some(temp);
        self.payload = Some(payload.clone());
        let password = self.take_password();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.phase = Phase::Extracting;

        let archive = self.archive.clone();
        let dest = self.dest.clone();
        let jobs = self.merge_jobs;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let bg = ctx.clone();
        self.extract_progress = (0, 0, 0);
        std::thread::spawn(move || {
            let msg = extract_and_plan(
                &archive,
                &dest,
                &payload,
                jobs,
                password.as_ref(),
                &cancel,
                &tx,
            );
            let _ = tx.send(msg);
            bg.request_repaint();
        });
        ctx.request_repaint();
    }

    fn start_commit(&mut self, ctx: &egui::Context) {
        if self.phase != Phase::Review {
            return;
        }
        let Some(payload) = self.payload.clone() else {
            self.fail("暂存目录已丢失，未写入任何内容".to_owned());
            return;
        };
        if self
            .items
            .iter()
            .any(|item| item.sig.is_none() && item.policy != Policy::Skip)
        {
            self.fail("冲突清单缺少目标指纹，已拒绝提交".to_owned());
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.phase = Phase::Committing;

        let archive = self.archive.clone();
        let dest = self.dest.clone();
        let items = self.items.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let bg = ctx.clone();
        self.commit_progress = (0, 0);
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                commit_with_progress(
                    &archive,
                    &dest,
                    &payload,
                    &items,
                    &cancel,
                    &move |done, total| {
                        let _ = progress_tx.send(Msg::CommitProgress { done, total });
                    },
                )
            }))
            .unwrap_or_else(|_| {
                let mut report = Report::default();
                report
                    .lines
                    .push("提交线程意外终止，请检查目标目录与备份目录".to_owned());
                report
            });
            let _ = tx.send(Msg::Committed(Box::new(report)));
            bg.request_repaint();
        });
        ctx.request_repaint();
    }

    /// 绘制整个面板；返回 `true` 表示需要关闭。
    fn ui(&mut self, ctx: &egui::Context) -> bool {
        let mut close = false;
        let mut start = false;
        let mut confirm = false;
        let mut cancel_job = false;

        egui::Window::new("安全合并解压")
            .id(egui::Id::new("newzip.merge.panel"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .show(ctx, |ui| {
                ui.set_max_width(720.0);
                ui.label(
                    RichText::new("把压缩包内容合并到已有文件夹，原压缩包始终保留")
                        .size(13.0)
                        .color(MUTED),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("压缩包：{}", self.archive.display()))
                        .size(12.5)
                        .color(NAVY),
                );
                ui.label(
                    RichText::new(format!("目标文件夹：{}", self.dest.display()))
                        .size(12.5)
                        .color(NAVY),
                );
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                match self.phase {
                    Phase::Ready => {
                        ui.checkbox(&mut self.use_password, "压缩包需要密码");
                        if self.use_password {
                            ui.add_space(4.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut *self.password)
                                    .password(true)
                                    .hint_text("压缩包密码")
                                    .desired_width(240.0),
                            );
                            ui.label(
                                RichText::new("密码只用于本次解压，提交后立即从内存清零")
                                    .size(11.5)
                                    .color(MUTED),
                            );
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("开始合并解压").clicked() {
                                start = true;
                            }
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                            note(ui, "先解压到临时目录，确认冲突后才写入目标");
                        });
                    }
                    Phase::Extracting => {
                        ui.add(egui::Spinner::new());
                        ui.label(RichText::new("正在解压到暂存目录…").size(12.5).color(NAVY));
                        let (files_done, files_total, bytes) = self.extract_progress;
                        if files_total > 0 {
                            let fraction = (files_done as f32 / files_total as f32).clamp(0.0, 1.0);
                            ui.add(
                                egui::ProgressBar::new(fraction)
                                    .fill(egui::Color32::from_rgb(0x12, 0x64, 0xE8))
                                    .desired_width(560.0)
                                    .desired_height(8.0),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{files_done} / {files_total} 个文件，已处理 {}",
                                    crate::jobs::human_bytes(bytes)
                                ))
                                .size(12.0)
                                .color(MUTED),
                            );
                        } else {
                            note(ui, "该格式由随包引擎处理，无法提供文件级进度。");
                        }
                        ui.add_space(4.0);
                        note(ui, "取消会在当前解压结束后丢弃暂存内容，不会改动目标目录");
                        ui.add_space(8.0);
                        if ui.button("取消").clicked() {
                            cancel_job = true;
                        }
                    }
                    Phase::Review => {
                        let selected_all = uniform_policy(&self.items);
                        ui.label(
                            RichText::new(format!(
                                "同名文件 {} 项，另有 {} 个新文件将直接写入。",
                                self.items.len(),
                                self.new_count
                            ))
                            .size(12.5)
                            .color(NAVY),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("应用到全部：").size(12.0).color(MUTED));
                            for policy in Policy::ALL {
                                if ui
                                    .selectable_label(selected_all == Some(policy), policy.label())
                                    .clicked()
                                {
                                    for item in &mut self.items {
                                        item.policy = policy;
                                    }
                                }
                            }
                        });
                        ui.add_space(6.0);
                        ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                            for item in &mut self.items {
                                let id = item.rel.clone();
                                let resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(item.rel.display().to_string())
                                            .size(12.0)
                                            .color(NAVY),
                                    )
                                    .truncate(),
                                );
                                resp.on_hover_text(self.dest.join(&item.rel).display().to_string());
                                ui.indent(id, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "归档 {} · 目标 {} · {}",
                                            format_stamp(item.archive_time),
                                            format_stamp(item.target_time),
                                            item.verdict.label()
                                        ))
                                        .size(11.0)
                                        .color(MUTED),
                                    );
                                    ui.horizontal(|ui| {
                                        for policy in Policy::ALL {
                                            if ui
                                                .selectable_label(
                                                    item.policy == policy,
                                                    policy.label(),
                                                )
                                                .clicked()
                                            {
                                                item.policy = policy;
                                            }
                                        }
                                        if item.policy == Policy::Newer
                                            && item.verdict == TimeVerdict::Unknown
                                        {
                                            ui.label(
                                                RichText::new("时间未知，将跳过")
                                                    .size(11.0)
                                                    .color(ERROR),
                                            );
                                        }
                                    });
                                });
                                ui.separator();
                            }
                        });
                        ui.add_space(8.0);
                        let tally = PlannedTally::of(self.new_count, &self.items);
                        ui.label(
                            RichText::new(format!(
                                "预计写入 {} 个文件，其中新增 {} 个、覆盖 {} 个、自动编号 {} 个，跳过 {} 个；目标里的其它文件不会被删除。",
                                tally.writing(),
                                tally.added,
                                tally.overwrite,
                                tally.numbered,
                                tally.skipped
                            ))
                            .size(12.0)
                            .color(MUTED),
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("确认合并").clicked() {
                                confirm = true;
                            }
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                        });
                    }
                    Phase::Committing => {
                        ui.add(egui::Spinner::new());
                        ui.label(RichText::new("正在写入目标目录…").size(12.5).color(NAVY));
                        let (done, total) = self.commit_progress;
                        if total > 0 {
                            let fraction = (done as f32 / total as f32).clamp(0.0, 1.0);
                            ui.add(
                                egui::ProgressBar::new(fraction)
                                    .fill(TEAL)
                                    .desired_width(560.0)
                                    .desired_height(8.0),
                            );
                            ui.label(
                                RichText::new(format!("{done} / {total} 个文件"))
                                    .size(12.0)
                                    .color(MUTED),
                            );
                        }
                        ui.add_space(4.0);
                        note(ui, "取消会回滚本次已写入的项目，目标原有文件会还原");
                        ui.add_space(8.0);
                        if ui.button("取消").clicked() {
                            cancel_job = true;
                        }
                    }
                    Phase::Done => {
                        let report = self.report.get_or_insert_with(Report::default);
                        let (title, color) = if report.cancelled {
                            ("已取消", MUTED)
                        } else if report.ok {
                            ("合并完成", TEAL)
                        } else {
                            ("合并未完成", ERROR)
                        };
                        ui.label(RichText::new(title).size(16.0).strong().color(color));
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "写入 {} · 覆盖 {} · 自动编号 {} · 跳过 {} · 时间未知跳过 {}",
                                report.published,
                                report.replaced,
                                report.numbered,
                                report.skipped,
                                report.unknown_time_skipped
                            ))
                            .size(12.5)
                            .color(NAVY),
                        );
                        if report.zone_applied > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "已把下载来源标记带到 {} 个文件",
                                    report.zone_applied
                                ))
                                .size(12.5)
                                .color(NAVY),
                            );
                        }
                        if !report.lines.is_empty() {
                            ui.add_space(6.0);
                            ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                                for line in &report.lines {
                                    ui.label(RichText::new(line).size(11.5).color(ERROR));
                                }
                            });
                        }
                        if let Some(backup) = &report.backup {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "备份保留在：{}（回滚未完成的部分可从该目录手工恢复）",
                                    backup.display()
                                ))
                                .size(11.5)
                                .color(ERROR),
                            );
                        }
                        ui.label(
                            RichText::new("原压缩包未被删除或修改。")
                                .size(11.5)
                                .color(MUTED),
                        );
                        ui.add_space(8.0);
                        if ui.button("关闭").clicked() {
                            close = true;
                        }
                    }
                }
            });

        if start {
            self.start_extract(ctx);
        }
        if confirm {
            self.start_commit(ctx);
        }
        if cancel_job && let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::SeqCst);
        }
        close
    }
}

fn note(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.5).color(MUTED));
}

// ---------------------------------------------------------------------------
// 后台：解压 + 比对
// ---------------------------------------------------------------------------

fn extract_and_plan(
    archive: &Path,
    dest: &Path,
    payload: &Path,
    jobs: usize,
    password: Option<&Zeroizing<String>>,
    cancel: &AtomicBool,
    tx: &Sender<Msg>,
) -> Msg {
    if cancel.load(Ordering::SeqCst) {
        return Msg::Cancelled;
    }
    // 解压进度由库回调；库在多线程上并发回调，这里统一节流后再发给界面。
    let throttle = std::sync::Mutex::new(crate::jobs::ProgressThrottle::default());
    let extracted = newzip::extract_with_password_progress(
        archive,
        payload,
        jobs.clamp(1, MERGE_JOBS_MAX),
        password.map(|entry| entry.as_str()),
        &|files_done, files_total, bytes| {
            let mut guard = throttle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.allow(files_done, files_total) {
                return;
            }
            drop(guard);
            let _ = tx.send(Msg::ExtractProgress {
                files_done,
                files_total,
                bytes,
            });
        },
    );
    if let Err(error) = extracted {
        return Msg::Extracted(Err(format!("{error:#}")));
    }
    if cancel.load(Ordering::SeqCst) {
        return Msg::Cancelled;
    }
    Msg::Extracted(build_plan(archive, payload, dest))
}

fn check_dest_dir(dest: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() && !is_link(&meta) => Ok(()),
        Ok(_) => Err(format!(
            "目标 {} 不是普通文件夹，已拒绝合并",
            dest.display()
        )),
        Err(error) => Err(format!("目标文件夹 {} 不可用：{error}", dest.display())),
    }
}

/// 比对暂存目录与目标目录；任何拒绝项都会整体失败，不写入任何文件。
fn build_plan(archive: &Path, staging: &Path, dest: &Path) -> Result<Plan, String> {
    check_dest_dir(dest)?;
    let times = archive_times(archive);
    let archive_canonical = fs::canonicalize(archive).ok();
    let protected = protected_paths(archive);

    let mut plan = Plan::default();
    let mut issues = Vec::new();

    for entry in WalkDir::new(staging)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(format!("遍历暂存目录失败：{error}"));
                break;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let file_type = entry.file_type();
        let rel = match entry.path().strip_prefix(staging) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => {
                issues.push(format!(
                    "无法确定暂存内容的相对路径：{}",
                    entry.path().display()
                ));
                continue;
            }
        };
        if let Err(message) = check_rel(&rel) {
            issues.push(message);
            continue;
        }
        if file_type.is_dir() {
            if is_link_path(entry.path()) {
                issues.push(format!(
                    "暂存内容含链接或重解析点，已拒绝：{}",
                    entry.path().display()
                ));
                continue;
            }
            // 空目录也要在目标里出现：这里只检查整条目录链，确认后才创建。
            check_dir_chain(dest, &dest.join(&rel), &mut issues);
            continue;
        }
        if file_type.is_symlink() {
            issues.push(format!(
                "暂存内容含链接或重解析点，已拒绝：{}",
                entry.path().display()
            ));
            continue;
        }
        if !file_type.is_file() {
            issues.push(format!(
                "暂存内容不是普通文件，已拒绝：{}",
                entry.path().display()
            ));
            continue;
        }

        let archive_time = times
            .as_ref()
            .and_then(|map| map.get(&rel_key(&rel)).copied());
        let target = dest.join(&rel);

        if let Some(parent) = target.parent() {
            check_dir_chain(dest, parent, &mut issues);
        }

        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if is_link(&meta) {
                    issues.push(format!(
                        "目标是链接或重解析点，已拒绝覆盖：{}",
                        target.display()
                    ));
                    continue;
                }
                if meta.is_dir() {
                    issues.push(format!(
                        "文件与目录类型冲突：{} 在目标中已是文件夹",
                        target.display()
                    ));
                    continue;
                }
                if is_archive_itself(&target, archive_canonical.as_ref())
                    || is_protected(&target, &protected)
                {
                    issues.push(format!("拒绝覆盖原压缩包或其分卷：{}", target.display()));
                    continue;
                }
                plan.conflicts
                    .push(Item::new(rel, Sig::of(&meta), archive_time));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                plan.new_count += 1;
            }
            Err(error) => issues.push(format!("无法检查目标文件 {}：{error}", target.display())),
        }
    }

    if issues.is_empty() {
        Ok(plan)
    } else {
        Err(issues.join("\n"))
    }
}

fn is_archive_itself(target: &Path, archive_canonical: Option<&PathBuf>) -> bool {
    match (archive_canonical, fs::canonicalize(target)) {
        (Some(archive), Ok(canonical)) => &canonical == archive,
        _ => false,
    }
}

fn is_protected(target: &Path, protected: &[PathBuf]) -> bool {
    match fs::canonicalize(target) {
        Ok(canonical) => protected.contains(&canonical),
        Err(_) => false,
    }
}

/// 目录项是否为链接或重解析点（Windows 上 junction 不以符号链接形式报告）。
fn is_link_path(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => is_link(&meta),
        Err(_) => false,
    }
}

/// 相对路径不得含 `..`、根或盘符段。
fn check_rel(rel: &Path) -> Result<(), String> {
    if rel.as_os_str().is_empty() {
        return Err("暂存内容含空路径".to_owned());
    }
    if rel.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!("拒绝路径逃逸：{}", rel.display()));
    }
    Ok(())
}

/// `parent` 到 `root`（不含）之间的每一级目录，从浅到深。
fn parents_under(root: &Path, parent: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut current = Some(parent);
    while let Some(dir) = current {
        if dir == root {
            break;
        }
        chain.push(dir.to_path_buf());
        current = dir.parent();
    }
    chain.reverse();
    chain
}

/// 预览阶段检查 `[dir]` 到 `dest`（不含）之间的目录链：已存在必须是普通目录，
/// 不存在留给提交阶段按需创建；链接、重解析点或同名文件一律拒绝。
fn check_dir_chain(dest: &Path, dir: &Path, issues: &mut Vec<String>) {
    for ancestor in parents_under(dest, dir) {
        match fs::symlink_metadata(&ancestor) {
            Ok(meta) if is_link(&meta) => push_issue(
                issues,
                format!("目标目录含链接或重解析点，已拒绝：{}", ancestor.display()),
            ),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => push_issue(
                issues,
                format!(
                    "文件与目录类型冲突：{} 已存在且不是文件夹",
                    ancestor.display()
                ),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => push_issue(
                issues,
                format!("无法检查目标路径 {}：{error}", ancestor.display()),
            ),
        }
    }
}

/// 同一目录链会被多个条目重复检查，提示只保留一条。
fn push_issue(issues: &mut Vec<String>, message: String) {
    if !issues.contains(&message) {
        issues.push(message);
    }
}

fn rel_key(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

// ---------------------------------------------------------------------------
// 归档时间
// ---------------------------------------------------------------------------

/// 读取 ZIP 中央目录里记录的本地时间。非 ZIP（或打不开）返回 `None`，所有条目
/// 都按「未知」处理：不猜测，也不用刚解压出来的文件时间。
fn archive_times(archive: &Path) -> Option<HashMap<String, SystemTime>> {
    let file = File::open(archive).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut map = HashMap::new();
    for index in 0..zip.len() {
        let Ok(entry) = zip.by_index(index) else {
            // 加密条目的元数据可能不可读：留给「未知」，不猜时间。
            continue;
        };
        let Ok(name) = entry.name() else {
            continue;
        };
        let Some(key) = entry_key(&name) else {
            continue;
        };
        if let Some(stamp) = entry.last_modified().stamp_opt()
            && let Some(time) = zip_datetime_to_system(&stamp)
        {
            map.insert(key, time);
        }
    }
    Some(map)
}

/// 兼容 `last_modified()` 返回 `DateTime` 或 `Option<DateTime>` 两种签名：只有
/// 实际返回类型对应的实现会被用到。
trait StampOpt {
    fn stamp_opt(self) -> Option<zip::DateTime>;
}

impl StampOpt for zip::DateTime {
    fn stamp_opt(self) -> Option<zip::DateTime> {
        Some(self)
    }
}

impl StampOpt for Option<zip::DateTime> {
    fn stamp_opt(self) -> Option<zip::DateTime> {
        self
    }
}

/// 中央目录里的条目名 → 与暂存相对路径一致的键（`/` 分隔，去掉尾部斜杠）。
fn entry_key(name: &str) -> Option<String> {
    let trimmed = name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// 把 ZIP 条目时间换算成本地时区对应的系统时间。条目时间是 DOS 本地时间；
/// 这里通过它的标准显示形式 `YYYY-MM-DD HH:MM:SS` 读取字段，避免依赖不同
/// zip 版本的取值器签名。
fn zip_datetime_to_system(stamp: &zip::DateTime) -> Option<SystemTime> {
    let text = stamp.to_string();
    let (year, month, day, hour, minute, second) = parse_stamp(&text)?;
    local_dos_to_system(year, month, day, hour, minute, second)
}

/// 解析 `YYYY-MM-DD HH:MM:SS`（也接受 `T` 分隔符）。
fn parse_stamp(text: &str) -> Option<(u16, u8, u8, u8, u8, u8)> {
    let text = text.trim();
    let (date, time) = text.split_once([' ', 'T'])?;
    let mut date_parts = date.split('-');
    let year: u16 = date_parts.next()?.parse().ok()?;
    let month: u8 = date_parts.next()?.parse().ok()?;
    let day: u8 = date_parts.next()?.parse().ok()?;
    let mut time_parts = time.split(':');
    let hour: u8 = time_parts.next()?.parse().ok()?;
    let minute: u8 = time_parts.next()?.parse().ok()?;
    let second: u8 = time_parts.next()?.parse().ok()?;
    Some((year, month, day, hour, minute, second))
}

fn valid_dos_fields(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> bool {
    (1980..=2107).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour <= 23
        && minute <= 59
        && second <= 59
}

/// ZIP 的 DOS 时间是**本地时间**。Windows 上走 `TzSpecificLocalTimeToSystemTime`
/// 换成 UTC 再比较；其它平台没有可靠的时区来源，按 UTC 解释（只用于本机自测）。
fn local_dos_to_system(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<SystemTime> {
    if !valid_dos_fields(year, month, day, hour, minute, second) {
        return None;
    }
    #[cfg(windows)]
    {
        utc_from_local(year, month, day, hour, minute, second)
    }
    #[cfg(not(windows))]
    {
        system_from_fields(year, month, day, hour, minute, second)
    }
}

fn system_from_fields(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<SystemTime> {
    let days = days_from_civil(i64::from(year), u32::from(month), u32::from(day));
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?;
    if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    }
}

/// Howard Hinnant 的 days_from_civil：公历日期 → 1970-01-01 起的天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * i64::from(mp) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 反向换算，用于界面显示（统一标注 UTC，避免误导）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month as u32, day as u32)
}

fn format_stamp(stamp: Option<SystemTime>) -> String {
    let Some(stamp) = stamp else {
        return "未知".to_owned();
    };
    let Ok(duration) = stamp.duration_since(UNIX_EPOCH) else {
        return "未知".to_owned();
    };
    let seconds = duration.as_secs();
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3600,
        (rest % 3600) / 60
    )
}

#[cfg(windows)]
fn utc_from_local(
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
) -> Option<SystemTime> {
    #[repr(C)]
    struct SystemTimeRaw {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn TzSpecificLocalTimeToSystemTime(
            info: *const std::ffi::c_void,
            local: *const SystemTimeRaw,
            utc: *mut SystemTimeRaw,
        ) -> i32;
    }

    let source = SystemTimeRaw {
        year,
        month: u16::from(month),
        day_of_week: 0,
        day: u16::from(day),
        hour: u16::from(hour),
        minute: u16::from(minute),
        second: u16::from(second),
        milliseconds: 0,
    };
    let mut utc = SystemTimeRaw {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    let ok = unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &source, &raw mut utc) };
    if ok == 0 {
        return None;
    }
    system_from_fields(
        utc.year,
        utc.month as u8,
        utc.day as u8,
        utc.hour as u8,
        utc.minute as u8,
        utc.second as u8,
    )
}

// ---------------------------------------------------------------------------
// 提交：逐文件原子发布 + 逆序回滚
// ---------------------------------------------------------------------------

#[derive(Default, Debug)]
struct Report {
    ok: bool,
    cancelled: bool,
    published: usize,
    replaced: usize,
    numbered: usize,
    skipped: usize,
    unknown_time_skipped: usize,
    /// 本次发布出去、并被带上下载来源标记的文件数。
    zone_applied: usize,
    backup: Option<PathBuf>,
    lines: Vec<String>,
}

#[derive(Default)]
struct Journal {
    backup_root: Option<PathBuf>,
    backups: Vec<(PathBuf, PathBuf)>,
    /// 每次成功发布的文件及其发布后的指纹，回滚时用它判断文件是否仍未被改动。
    published: Vec<(PathBuf, Sig)>,
    dirs: Vec<PathBuf>,
}

enum Stop {
    Cancel,
    Fail(String),
}

/// 不带进度回调的提交入口，仅供测试直接断言报告用。
#[cfg(test)]
fn commit(
    archive: &Path,
    dest: &Path,
    staging: &Path,
    items: &[Item],
    cancel: &AtomicBool,
) -> Report {
    commit_with_progress(archive, dest, staging, items, cancel, &|_, _| {})
}

/// 与 [`commit`] 相同，但每处理完一个文件就回调 `(已完成, 总数)`。
///
/// 回调只用于界面上的进度条，不影响任何写入决策。
fn commit_with_progress(
    archive: &Path,
    dest: &Path,
    staging: &Path,
    items: &[Item],
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize),
) -> Report {
    let mut report = Report::default();
    let mut journal = Journal::default();
    let result = commit_inner(
        archive,
        dest,
        staging,
        items,
        cancel,
        &mut journal,
        &mut report,
        progress,
    );
    match result {
        Ok(()) => {
            report.ok = true;
            // 合并成功后尽力把源包的下载来源标记带到**本次发布出去的**文件上。
            // 只按 journal 里记录的已发布文件传播：目标目录里用户自己原有的
            // 文件与本次操作无关，绝不能被顺手标记。失败只影响安全提示，
            // 不改变合并结果。
            let published: Vec<PathBuf> = journal
                .published
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            report.zone_applied = newzip::zone::propagate_zone_files(archive, &published);
            if let Some(root) = journal.backup_root.take()
                && let Err(error) = fs::remove_dir_all(&root)
            {
                report.lines.push(format!(
                    "合并已完成，但备份目录 {} 未能删除：{error}；可手工确认后删除",
                    root.display()
                ));
                report.backup = Some(root);
            }
        }
        Err(stop) => match stop {
            Stop::Cancel => {
                report.cancelled = true;
                let issues = rollback(&mut journal);
                if issues.is_empty() {
                    report.lines.push("已取消，本次写入的内容已回滚".to_owned());
                } else {
                    report.lines.extend(issues);
                    report.backup = journal.backup_root.clone();
                }
            }
            Stop::Fail(message) => {
                report.lines.push(message);
                let issues = rollback(&mut journal);
                if issues.is_empty() {
                    report
                        .lines
                        .push("已回滚本次写入的内容，目标原有文件已还原".to_owned());
                } else {
                    report.lines.extend(issues);
                    report.backup = journal.backup_root.clone();
                }
            }
        },
    }
    report
}

// 提交需要的上下文（归档、目标、暂存、冲突项、取消标志、回滚日志、报告、进度）
// 各有各的来源与生命周期，不适合为凑参数个数再包一层。
#[allow(clippy::too_many_arguments)]
fn commit_inner(
    archive: &Path,
    dest: &Path,
    staging: &Path,
    items: &[Item],
    cancel: &AtomicBool,
    journal: &mut Journal,
    report: &mut Report,
    progress: &dyn Fn(usize, usize),
) -> Result<(), Stop> {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in WalkDir::new(staging)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|error| Stop::Fail(format!("遍历暂存目录失败：{error}")))?;
        if entry.depth() == 0 {
            continue;
        }
        let file_type = entry.file_type();
        let rel = entry
            .path()
            .strip_prefix(staging)
            .map_err(|_| Stop::Fail("暂存路径无法换算".to_owned()))?
            .to_path_buf();
        check_rel(&rel).map_err(Stop::Fail)?;
        if file_type.is_dir() {
            if is_link_path(entry.path()) {
                return Err(Stop::Fail(format!(
                    "暂存内容含链接或重解析点，已拒绝：{}",
                    entry.path().display()
                )));
            }
            // 目录（含空目录）也纳入提交：确认后逐级创建，失败或取消时回滚。
            dirs.push(rel);
            continue;
        }
        if file_type.is_symlink() {
            return Err(Stop::Fail(format!(
                "暂存内容含链接或重解析点，已拒绝：{}",
                entry.path().display()
            )));
        }
        if !file_type.is_file() {
            return Err(Stop::Fail(format!(
                "暂存内容不是普通文件，已拒绝：{}",
                entry.path().display()
            )));
        }
        files.push(rel);
    }
    files.sort();

    let archive_canonical = fs::canonicalize(archive).ok();
    let protected = protected_paths(archive);

    // 目录先于文件创建：空目录也能合并过去。`ensure_dirs` 拒绝链接、重解析点
    // 与同名文件，并把新建目录记入 journal，取消或失败时按逆序删除。
    for rel in dirs {
        if cancel.load(Ordering::SeqCst) {
            return Err(Stop::Cancel);
        }
        let target = dest.join(&rel);
        let existing = match symlink_metadata_opt(&target) {
            Ok(meta) => meta,
            Err(error) => {
                return Err(Stop::Fail(format!(
                    "无法检查 {}：{error}",
                    target.display()
                )));
            }
        };
        if existing.is_some()
            && (is_archive_itself(&target, archive_canonical.as_ref())
                || is_protected(&target, &protected))
        {
            return Err(Stop::Fail(format!(
                "拒绝覆盖原压缩包或其分卷：{}",
                target.display()
            )));
        }
        ensure_dirs(journal, dest, &target).map_err(Stop::Fail)?;
    }

    let file_total = files.len();
    let mut file_done = 0usize;
    progress(file_done, file_total);
    for rel in files {
        if cancel.load(Ordering::SeqCst) {
            return Err(Stop::Cancel);
        }
        // 跳过的条目也计入「已处理」，这样进度条会稳定走到 100%。
        file_done += 1;
        progress(file_done, file_total);
        let source = staging.join(&rel);
        let target = dest.join(&rel);
        let existing = match symlink_metadata_opt(&target) {
            Ok(meta) => meta,
            Err(error) => {
                return Err(Stop::Fail(format!(
                    "无法检查 {}：{error}",
                    target.display()
                )));
            }
        };
        if existing.is_some()
            && (is_archive_itself(&target, archive_canonical.as_ref())
                || is_protected(&target, &protected))
        {
            return Err(Stop::Fail(format!(
                "拒绝覆盖原压缩包或其分卷：{}",
                target.display()
            )));
        }

        let item = items.iter().find(|item| item.rel == rel);
        let (target_rel, replace, expected) = match item {
            None => {
                if existing.is_some() {
                    return Err(Stop::Fail(format!(
                        "{} 在预览后出现了同名文件，已停止；请重新开始合并",
                        target.display()
                    )));
                }
                (rel.clone(), false, None)
            }
            Some(item) => match item.policy {
                Policy::Skip => {
                    report.skipped += 1;
                    continue;
                }
                _ if existing.is_none() => {
                    return Err(Stop::Fail(format!(
                        "{} 在预览后消失，已停止；请重新开始合并",
                        target.display()
                    )));
                }
                Policy::Number => {
                    let free = free_name(dest, staging, &rel).map_err(Stop::Fail)?;
                    (free, false, None)
                }
                Policy::Overwrite => (rel.clone(), true, item.sig.clone()),
                Policy::Newer => match item.verdict {
                    TimeVerdict::ArchiveNewer => (rel.clone(), true, item.sig.clone()),
                    TimeVerdict::NotNewer => {
                        report.skipped += 1;
                        continue;
                    }
                    TimeVerdict::Unknown => {
                        report.unknown_time_skipped += 1;
                        continue;
                    }
                },
            },
        };

        publish_file(
            journal,
            dest,
            &source,
            &target_rel,
            replace,
            expected.as_ref(),
        )
        .map_err(Stop::Fail)?;
        match item.map(|item| item.policy) {
            Some(Policy::Number) if target_rel != rel => report.numbered += 1,
            Some(Policy::Overwrite | Policy::Newer) if replace => report.replaced += 1,
            _ => {}
        }
        report.published += 1;
    }
    Ok(())
}

fn symlink_metadata_opt(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// 单个文件的原子发布：先在目标同目录写临时文件并刷盘，再以「不覆盖」方式
/// 落位到目标。目标在预览后新出现同名文件时发布必然失败，绝不覆盖后来者。
///
/// 需要替换已有文件时，先把原文件移动到备份目录并记录到 journal；任何一步
/// 失败都会交给 [`rollback`] 按相反顺序还原。
fn publish_file(
    journal: &mut Journal,
    dest: &Path,
    source: &Path,
    target_rel: &Path,
    replace: bool,
    expected: Option<&Sig>,
) -> Result<(), String> {
    check_rel(target_rel)?;
    let target = dest.join(target_rel);
    let parent = target
        .parent()
        .ok_or_else(|| format!("目标路径没有父目录：{}", target.display()))?
        .to_path_buf();
    ensure_dirs(journal, dest, &parent)?;
    // 发布期间持有父目录句柄；父目录若被换成链接，这里会先失败。
    let _guard = DirGuard::open(&parent)?;

    let existing = match fs::symlink_metadata(&target) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("无法检查 {}：{error}", target.display())),
    };
    if replace && existing.is_none() {
        return Err(format!(
            "{} 在预览后消失，已停止；请重新开始合并",
            target.display()
        ));
    }
    if let Some(meta) = &existing {
        if is_link(meta) {
            return Err(format!(
                "目标是链接或重解析点，已拒绝覆盖：{}",
                target.display()
            ));
        }
        if meta.is_dir() {
            return Err(format!(
                "文件与目录类型冲突：{} 在目标中已是文件夹",
                target.display()
            ));
        }
        if !replace {
            return Err(format!(
                "{} 在预览后出现了同名文件，已停止；请重新开始合并",
                target.display()
            ));
        }
        if let Some(expected) = expected
            && expected != &Sig::of(meta)
        {
            return Err(format!(
                "{} 在预览后发生变化，已停止；请重新开始合并",
                target.display()
            ));
        }
        let backup = journal.backup_path(dest)?;
        // 同卷重命名且绝不覆盖：备份目录里若已有同名项，宁可失败也不覆盖。
        move_no_replace(&target, &backup)
            .map_err(|error| format!("无法备份 {}：{error}", target.display()))?;
        journal.backups.push((target.clone(), backup));
    }

    // 先在目标同目录写入临时文件并刷盘；persist_noclobber 保证发布不会覆盖
    // 预览之后才出现的同名文件（包括刚刚被别的程序创建的文件）。
    let mut temp = NamedTempFile::new_in(&parent)
        .map_err(|error| format!("无法在 {} 创建临时文件：{error}", parent.display()))?;
    if let Err(error) = copy_source(source, temp.as_file_mut()) {
        return Err(format!("写入 {} 失败：{error}", target.display()));
    }
    match temp.persist_noclobber(&target) {
        Ok(published) => {
            // 关闭已发布的句柄后再复核，避免 Windows 上元数据时间尚未落盘。
            drop(published);
        }
        Err(error) => {
            return Err(format!(
                "无法发布 {}：{}；目标在预览后可能出现同名文件，请重新开始合并",
                target.display(),
                error.error
            ));
        }
    }
    let published_sig =
        Sig::of(&fs::metadata(&target).map_err(|error| format!("无法复核已发布文件：{error}"))?);
    journal.published.push((target, published_sig));
    Ok(())
}

/// 把 `source` 的内容完整写入已打开的 `output`，并同步到磁盘。
fn copy_source(source: &Path, output: &mut File) -> io::Result<()> {
    let mut input = File::open(source)?;
    let expected = input.metadata()?.len();
    let copied = io::copy(&mut input, output)?;
    output.sync_all()?;
    if copied != expected {
        return Err(io::Error::other(format!(
            "写入长度 {copied} 与源文件长度 {expected} 不一致"
        )));
    }
    Ok(())
}

/// 逐级创建目标父目录，把新建目录记入 journal，便于回滚时清理。
fn ensure_dirs(journal: &mut Journal, dest: &Path, parent: &Path) -> Result<(), String> {
    for dir in parents_under(dest, parent) {
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() && !is_link(&meta) => {}
            Ok(meta) if meta.is_dir() => {
                return Err(format!(
                    "目标目录含链接或重解析点，已拒绝：{}",
                    dir.display()
                ));
            }
            Ok(_) => {
                return Err(format!(
                    "文件与目录类型冲突：{} 已存在且不是文件夹",
                    dir.display()
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Err(error) = fs::create_dir(&dir) {
                    return Err(format!("无法创建目录 {}：{error}", dir.display()));
                }
                journal.dirs.push(dir);
            }
            Err(error) => return Err(format!("无法检查 {}：{error}", dir.display())),
        }
    }
    Ok(())
}

/// 为 `rel` 找一个目标里尚不存在的编号名称（`名称 (2).ext`）。
///
/// 目标侧和暂存侧都要避开：暂存里的目录或文件即使还没写入目标，稍后也会落位，
/// 选中的名字若与之同名，发布时必然冲突。
fn free_name(dest: &Path, staging: &Path, rel: &Path) -> Result<PathBuf, String> {
    let parent = rel.parent().unwrap_or(Path::new(""));
    let name = rel
        .file_name()
        .ok_or_else(|| format!("路径没有文件名：{}", rel.display()))?
        .to_string_lossy()
        .to_string();
    let (stem, extension) = match name.rfind('.') {
        Some(position) if position > 0 => (&name[..position], &name[position + 1..]),
        _ => (name.as_str(), ""),
    };
    for number in 2..=MAX_NAME_ATTEMPTS {
        let candidate = if extension.is_empty() {
            format!("{stem} ({number})")
        } else {
            format!("{stem} ({number}).{extension}")
        };
        let candidate_rel = parent.join(candidate);
        if taken(dest, &candidate_rel)? || taken(staging, &candidate_rel)? {
            continue;
        }
        return Ok(candidate_rel);
    }
    Err(format!("无法为 {} 找到可用的自动编号名称", rel.display()))
}

/// 相对路径在 `root` 下是否已被占用（文件、目录、链接都算）。
fn taken(root: &Path, rel: &Path) -> Result<bool, String> {
    let path = root.join(rel);
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("无法检查 {}：{error}", path.display())),
    }
}

impl Journal {
    /// 备份根目录按需创建一次；每个被覆盖的文件各占一个编号子项。
    fn backup_path(&mut self, dest: &Path) -> Result<PathBuf, String> {
        if self.backup_root.is_none() {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            for attempt in 0..MAX_NAME_ATTEMPTS {
                let root = dest.join(format!(
                    "{BACKUP_PREFIX}{}-{stamp}-{attempt}",
                    std::process::id()
                ));
                match fs::create_dir(&root) {
                    Ok(()) => {
                        self.backup_root = Some(root);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => {
                        return Err(format!("无法创建备份目录 {}：{error}", root.display()));
                    }
                }
            }
        }
        let root = self
            .backup_root
            .clone()
            .ok_or_else(|| "无法创建备份目录".to_owned())?;
        let index = self.backups.len();
        Ok(root.join(format!("{index:06}")))
    }
}

/// 逆序回滚：先删除本次发布的文件，再还原备份，最后删除新建的空目录。
///
/// 只移除本次发布后没有被外部改动过的普通文件；被改动、被换成链接或被删除的
/// 文件一律保留原状并给出提示。还原备份同样不覆盖：目标若已被外部重新创建，
/// 备份留在备份目录里并明确告知路径。
fn rollback(journal: &mut Journal) -> Vec<String> {
    let mut issues = Vec::new();
    for (target, sig) in journal.published.drain(..).rev() {
        let meta = match symlink_metadata_opt(&target) {
            Ok(Some(meta)) => meta,
            Ok(None) => continue,
            Err(error) => {
                issues.push(format!(
                    "无法检查本次写入的 {}：{error}；该文件需要手工确认",
                    target.display()
                ));
                continue;
            }
        };
        if is_link(&meta) {
            issues.push(format!(
                "{} 已变成链接或重解析点，已保留未删除，请手工确认",
                target.display()
            ));
            continue;
        }
        if !meta.is_file() || Sig::of(&meta) != sig {
            issues.push(format!(
                "{} 在本次写入后又被改动，已保留未删除，请手工确认",
                target.display()
            ));
            continue;
        }
        if let Err(error) = fs::remove_file(&target)
            && error.kind() != io::ErrorKind::NotFound
        {
            issues.push(format!(
                "无法删除本次写入的 {}：{error}；该文件原本不存在，需要手工删除",
                target.display()
            ));
        }
    }
    for (target, backup) in journal.backups.drain(..).rev() {
        if let Some(dir) = target.parent()
            && let Err(error) = fs::create_dir_all(dir)
        {
            issues.push(format!("无法重建目录 {}：{error}", dir.display()));
            continue;
        }
        if let Err(error) = restore_backup(&backup, &target) {
            issues.push(format!(
                "无法还原 {}：{error}；备份仍在 {}",
                target.display(),
                backup.display()
            ));
        }
    }
    for dir in journal.dirs.drain(..).rev() {
        if let Err(error) = fs::remove_dir(&dir)
            && error.kind() != io::ErrorKind::NotFound
            && error.kind() != io::ErrorKind::DirectoryNotEmpty
        {
            issues.push(format!("无法删除新建目录 {}：{error}", dir.display()));
        }
    }
    if issues.is_empty()
        && let Some(root) = journal.backup_root.take()
    {
        let _ = fs::remove_dir_all(&root);
    }
    issues
}

/// 以不覆盖的方式把 `from` 移动到 `to`，并保留原文件的全部元数据（最后写入
/// 时间、属性等）。目标已存在（例如被外部重新创建）时直接失败，源保持原样，
/// 调用方负责提示用户。绝不退化为复制：只做同卷重命名。
fn restore_backup(backup: &Path, target: &Path) -> Result<(), String> {
    move_no_replace(backup, target).map_err(|error| format!("{error}（目标可能已被重新创建）"))?;
    Ok(())
}

/// 不覆盖的同卷移动：Windows 用不带 `MOVEFILE_REPLACE_EXISTING` 的
/// [`MoveFileExW`]（目标存在即失败，绝不覆盖外部新文件，也不跨盘复制）；
/// 其它平台先建硬链接再移除旧名，任何一步失败都保留备份。
#[cfg(windows)]
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let (from_wide, to_wide) = (wide(from), wide(to));
    // flags = 0：不含 MOVEFILE_REPLACE_EXISTING，目标存在或跨卷都会失败。
    // SAFETY: 两个指针都指向以 NUL 结尾、在调用期间存活的宽字符串缓冲区。
    let moved = unsafe { MoveFileExW(from_wide.as_ptr(), to_wide.as_ptr(), 0) };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    // 硬链接与源是同一个 inode，元数据自然一致；目标已存在时 hard_link 失败。
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

// ---------------------------------------------------------------------------
// 平台细节
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn attributes(meta: &fs::Metadata) -> u32 {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes()
}

#[cfg(not(windows))]
fn attributes(_meta: &fs::Metadata) -> u32 {
    0
}

fn is_link(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || attributes(meta) & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// 源包本身及其分卷的规范化路径：绝不作为合并目标。
fn protected_paths(archive: &Path) -> Vec<PathBuf> {
    let mut protected = Vec::new();
    if let Ok(canonical) = fs::canonicalize(archive) {
        protected.push(canonical);
    }
    let Some(parent) = archive.parent() else {
        return protected;
    };
    let Some(archive_name) = archive.file_name().and_then(|name| name.to_str()) else {
        return protected;
    };
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if looks_like_volume_of(archive_name, name)
                && let Ok(canonical) = fs::canonicalize(entry.path())
                && !protected.contains(&canonical)
            {
                protected.push(canonical);
            }
        }
    }
    protected
}

/// 文件名是否像 `archive_name` 的分卷：`a.zip.001`、`a.7z.002`、`a.z01`、
/// `a.r00`、`a.part1.rar` 这类命名。任意一侧都可能是主文件或中间卷，所以按
/// 「同族」双向判断；宁可多保护，也不猜测。
fn looks_like_volume_of(archive_name: &str, candidate: &str) -> bool {
    let archive_lower = archive_name.to_ascii_lowercase();
    let candidate_lower = candidate.to_ascii_lowercase();
    if candidate_lower == archive_lower {
        return true;
    }
    // 候选是「归档名 + .数字 / .z01」：归档为主文件或分卷前缀时都成立。
    if let Some(suffix) = candidate_lower
        .strip_prefix(&archive_lower)
        .and_then(|rest| rest.strip_prefix('.'))
        && (all_digits(suffix) || zip_split_suffix(suffix))
    {
        return true;
    }
    // 其余情况比较「族键」：族键相同才算同一组分卷。
    let archive_keys = volume_keys(&archive_lower);
    if archive_keys.is_empty() {
        return false;
    }
    let candidate_keys = volume_keys(&candidate_lower);
    candidate_keys.iter().any(|key| archive_keys.contains(key))
}

/// 一组分卷族键。前缀区分命名方式，避免 `a.rar` 与 `a.r00` 之外的错配。
/// - `N:` 纯数字卷：`a.zip`、`a.zip.001`
/// - `Z:` ZIP 分卷：`a.zip`、`a.z01`
/// - `R:` 旧式 RAR：`a.rar`、`a.r00`
/// - `P:` 连续分卷：`a.part1.rar`、`a.part2.rar`
fn volume_keys(name: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let Some((base, last)) = name.rsplit_once('.') else {
        return keys;
    };
    if base.is_empty() || last.is_empty() {
        return keys;
    }
    // `a.zip.001`：基名前必须有归档扩展名，避免把 `报告.2024` 当成分卷。
    if all_digits(last)
        && let Some(extension) = extension_of(base)
        && is_archive_extension(extension)
    {
        keys.push(format!("N:{base}"));
        let stem = base.rsplit_once('.').map_or(base, |(stem, _)| stem);
        if extension == "zip" {
            keys.push(format!("Z:{stem}"));
        }
        if extension == "rar" {
            keys.push(format!("R:{stem}"));
        }
    } else if is_archive_extension(last) {
        // 主文件本身也属于数字卷族与对应分卷族。
        keys.push(format!("N:{name}"));
        if last == "zip" {
            keys.push(format!("Z:{base}"));
        }
        if last == "rar" {
            keys.push(format!("R:{base}"));
        }
    } else if zip_split_suffix(last) {
        keys.push(format!("Z:{base}"));
    } else if rar_old_suffix(last) {
        keys.push(format!("R:{base}"));
    }
    // 连续分卷：`a.part1.rar` 的族键是 `P:a.rar`。
    if !all_digits(last)
        && let Some((prefix, part)) = base.rsplit_once('.')
        && let Some(number) = part.strip_prefix("part")
        && all_digits(number)
        && !prefix.is_empty()
    {
        keys.push(format!("P:{prefix}.{last}"));
    }
    keys
}

fn extension_of(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() || extension.is_empty() {
        None
    } else {
        Some(extension)
    }
}

fn is_archive_extension(extension: &str) -> bool {
    matches!(
        extension,
        "zip"
            | "7z"
            | "rar"
            | "tar"
            | "gz"
            | "tgz"
            | "bz2"
            | "tbz2"
            | "xz"
            | "txz"
            | "zst"
            | "lz4"
            | "cab"
            | "iso"
    )
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|ch| ch.is_ascii_digit())
}

/// ZIP 分卷后缀：`z` 加至少一位数字（`z01`、`z1`）。
fn zip_split_suffix(suffix: &str) -> bool {
    suffix.strip_prefix('z').is_some_and(all_digits)
}

/// 旧式 RAR 分卷后缀：`r` 加两位数字（`r00`…`r99`）。
fn rar_old_suffix(suffix: &str) -> bool {
    suffix
        .strip_prefix('r')
        .is_some_and(|rest| rest.len() == 2 && all_digits(rest))
}

/// 发布期间尽力锁住父目录：用 `FILE_FLAG_BACKUP_SEMANTICS` 打开目录句柄，
/// 不共享删除（目录在此期间不能被重命名或替换），并以
/// `FILE_FLAG_OPEN_REPARSE_POINT` 打开重解析点本身而不是跟随它；打开后再确认
/// 拿到的确实是一个普通目录。
struct DirGuard {
    #[cfg(windows)]
    _file: File,
}

impl DirGuard {
    #[cfg(windows)]
    fn open(dir: &Path) -> Result<Self, String> {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)
            .map_err(|error| format!("无法锁定目标目录 {}：{error}", dir.display()))?;
        let meta = file
            .metadata()
            .map_err(|error| format!("无法读取目标目录 {} 的属性：{error}", dir.display()))?;
        if !meta.is_dir() || attributes(&meta) & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "目标目录含链接或重解析点，已拒绝：{}",
                dir.display()
            ));
        }
        Ok(Self { _file: file })
    }

    #[cfg(not(windows))]
    fn open(dir: &Path) -> Result<Self, String> {
        let meta = fs::symlink_metadata(dir)
            .map_err(|error| format!("无法检查目标目录 {}：{error}", dir.display()))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(format!(
                "目标目录含链接或重解析点，已拒绝：{}",
                dir.display()
            ));
        }
        Ok(Self {})
    }
}

#[cfg(test)]
#[path = "merge/tests.rs"]
mod tests;
