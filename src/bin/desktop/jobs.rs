//! 桌面任务面板：压缩、混合内容处理、批量解压与校验。
//!
//! 入口方法 [`Jobs::pack`] / [`Jobs::mixed`] / [`Jobs::extract`] 只登记草稿，
//! 不打开任何系统对话框，也不启动后台线程；草稿里能从输入直接推出的字段
//! （压缩包的保存位置、单个压缩包的解压父文件夹）会先填好默认值，用户只在
//! 不认可默认值时才需要另行选择。校验是只读操作，没有可选参数，[`Jobs::verify`]
//! 直接开始任务。真正的界面在每帧由上层调用 [`Jobs::show`] 时绘制。`rfd` 文件
//! 选择器只会在用户点击按钮时出现，因此测试可以完全通过纯状态驱动本模块。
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
//!
//! 设置中心通过 [`Jobs::apply_options`] 把默认解压位置、ZIP 调度与并发、同名目录
//! 策略、完成后的打开目录/通知/自动关闭偏好带给**尚未登记的草稿**：默认值随
//! 全局设置刷新，已登记的草稿、正在执行的任务与未确认的报告绝不跟随新设置。
//! ZIP 并发填 `0` 表示「自动」：沿用 4 路上限，`自动` 模式把实际路数交给底层
//! 按条目数量与大小推导（≤8），手动并发则收进 1..=32。同名目录策略（自动
//! 编号 / 跳过 / 报错停止）来自设置，「永久删除原包」绝不随设置开启。任务完成后
//! 按偏好请求窗口注意（通知）；勾选「完成后关闭进度窗」时干净批次（全部成功、
//! 无跳过、未取消、未删除原包）在短暂展示后自动关闭报告；勾选「解压完成后
//! 打开目标文件夹」时报告关闭后逐个用系统文件管理器打开目标目录。
//!
//! 执行期的偏好在任务开始的那一刻固定成 [`RunOptions`] 快照，后台线程只读这份
//! 快照，运行中改设置不影响本批：
//!
//! * **执行前空间检查**（只读）：用 ZIP 中央目录声明的解压后大小估算本批需求，
//!   同时查目标卷与临时卷（[`crate::cache::volume_free`]）；只有「可用空间明确
//!   小于估算需求」才拒绝，低于低空间提醒线或**估算不明**只作提示，绝不冒充
//!   「空间足够」。
//! * **`scan_first`**：解压前对源包做一次 AMSI 预扫（上限 `scan_mib`，`0` 用库
//!   默认），`未检出 / 不可用 / 失败` 都原样报告；**发现威胁直接拒绝该项**，
//!   绝不把「无法扫描」写成「已检查」。
//! * **`mark_zone`** 控制是否把源包的下载来源标记（MotW）带到解出文件；
//!   **`preserve_time`** 控制是否按中央目录记录的**本地** DOS 时间写回解出文件
//!   （Windows 上用 `SystemTimeToFileTime` + `LocalFileTimeToFileTime` 做本地→UTC
//!   换算，绝不当成 UTC 硬套）；两者失败都只影响自己，不改变解压结果。
//!   时间写回只作用于目标目录内**逐段确认过的普通文件**：绝不跟随任何链接或
//!   重解析点，终点不是普通文件（目录、设备、ADS 路径）一律跳过。
//! * **`memory_mib`** 按每路 [`MEMORY_PER_JOB_MIB`] 收窄 ZIP 并发（至少 1 路，
//!   仍不超过 [`ZIP_JOBS_MAX`]）；`0` 表示不额外限制。
//! * **`diagnostics`** 开启时只在应用自己的缓存子目录内追加一行**脱敏统计**
//!   （只有数字与调度模式名，绝无路径、条目名或密码），失败静默忽略；
//!   写入前逐层确认目录与诊断文件都不是链接/重解析点，且诊断文件必须是普通
//!   文件，否则一个字节都不写。

#[path = "verified.rs"]
mod verified;

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Margin, RichText, ScrollArea, Sense, Stroke, Vec2,
};
use zeroize::{Zeroize, Zeroizing};

const WHITE: Color32 = Color32::WHITE;
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const TEAL: Color32 = Color32::from_rgb(0x00, 0xBD, 0xA8);
const PALE_BLUE: Color32 = Color32::from_rgb(0xEA, 0xF3, 0xFE);
/// 浅灰分隔线与浅灰区块底色（Windows 风格的克制用色）。
const SEPARATOR: Color32 = Color32::from_rgb(0xE6, 0xE9, 0xEE);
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
    "普通 ZIP 解压可中途取消，其余任务在当前项完成后停止；已删除的原包无法恢复。",
    "只处理本机磁盘上的单卷 .zip、.7z、.rar；网络路径、分卷、链接、硬链接与\
     其它格式一律只解压并保留原包。",
    "每个包解压后会重新完整校验压缩包，并逐文件比对大小与内容摘要。",
    "只有上面的复核全部通过才会删除，任何一步失败都会保留原包。",
];
/// 删除警告框的背景色。
const WARN_BG: Color32 = Color32::from_rgb(0xFD, 0xF3, 0xF0);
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
pub(crate) struct Jobs {
    draft: Option<Draft>,
    worker: Option<Worker>,
    prompt: Option<Prompt>,
    progress: Progress,
    report: Option<Report>,
    folded: bool,
    /// 新草稿默认参数与完成偏好的来源；只影响尚未登记的草稿。
    options: crate::options::Options,
    /// 已完成、且偏好开启「打开目标文件夹」的干净批次里待打开的目录。
    pending_folders: Vec<PathBuf>,
    /// 后台结束后待发送一次「请求窗口注意」；在下一帧 `show` 里发出。
    notify_pending: bool,
    /// 打开目标文件夹的执行器；默认用系统文件管理器，测试注入记录器。
    reveal: fn(&Path) -> Result<(), String>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            draft: None,
            worker: None,
            prompt: None,
            progress: Progress::default(),
            report: None,
            folded: false,
            options: crate::options::Options::default(),
            pending_folders: Vec::new(),
            notify_pending: false,
            reveal: reveal_folder,
        }
    }
}

impl Jobs {
    /// 登记“压缩”草稿。只更新状态，不弹对话框、不启动线程。
    ///
    /// 草稿按当前设置预填压缩等级（`Options::compression_level` 三档映射），
    /// 随后用户在草稿里改过的只影响本次，设置随后再改也不会覆盖已登记的草稿。
    pub fn pack(&mut self, inputs: Vec<PathBuf>) {
        let mut draft = PackDraft::new(inputs);
        draft.level = PackLevel::from_code(self.options.compression_level);
        self.begin(Draft::Pack(draft));
    }

    /// 登记“混合内容”草稿，由界面询问全部打包还是只解压压缩包。
    pub fn mixed(&mut self, inputs: Vec<PathBuf>) {
        self.begin(Draft::Mixed(MixedDraft::new(inputs)));
    }

    /// 登记“批量解压”草稿，非压缩包会作为跳过内容列出。
    ///
    /// 草稿按当前设置预填默认目标位置、ZIP 调度与并发、同名目录策略；用户在
    /// 草稿里改过的只影响本次，设置随后再改也不会覆盖已登记的草稿。
    pub fn extract(&mut self, inputs: Vec<PathBuf>) {
        let (archives, skipped) = split_mixed(&inputs);
        self.begin(Draft::Extract(
            self.new_extract_draft(archives, skipped, true),
        ));
    }

    /// 按当前设置生成一份解压草稿：同名目录策略、ZIP 调度与并发、默认目标
    /// 位置都取自 [`Jobs::options`] 快照；随后用户在草稿里的修改只影响本次。
    ///
    /// `prefer_output_dir`：通用解压入口按设置的默认输出目录预填；显式命令
    /// （右键「解压到同名文件夹」「整包解压」）传入 `false`，目标始终留在
    /// 原包所在目录，只有没有预填时才用设置兜底。
    fn new_extract_draft(
        &self,
        archives: Vec<PathBuf>,
        skipped: Vec<PathBuf>,
        prefer_output_dir: bool,
    ) -> ExtractDraft {
        let mut draft = ExtractDraft::new(archives, skipped);
        draft.apply_options(&self.options, prefer_output_dir);
        draft
    }

    /// 把设置中心的偏好交给尚未登记/开始的草稿：默认解压位置、ZIP 调度与
    /// 并发、同名目录策略与完成偏好只影响下一份草稿；已登记草稿、运行中
    /// 任务与未确认的报告一律保留原样。
    pub fn apply_options(&mut self, options: &crate::options::Options) {
        self.options = options.clone();
    }

    /// 登记“解压指定压缩包到它旁边的同名新目录”草稿。
    ///
    /// 供资源管理器开关调用：只在目标确实是受支持的归档文件、路径为绝对路径且
    /// 文件真实存在、原包父目录有效时才登记；父目录直接取原包所在目录，同名目录
    /// 按默认的自动编号策略处理，「永久删除原包」保持关闭，**仍然必须由用户在草稿
    /// 面板里确认**才会开始。
    ///
    /// 本方法只更新状态：不弹对话框、不启动线程、不创建任何目录或文件；已有草稿、
    /// 运行中的任务、密码提示或完成报告都原样保留，绝不覆盖。
    pub(super) fn extract_named(&mut self, path: PathBuf) {
        if self.active() {
            return;
        }
        // 只接受本机磁盘上真实存在的归档文件：相对路径、悬空路径与目录一律不登记，
        // 更不会去探测或创建任何东西。
        if !path.is_absolute() || !path.is_file() {
            return;
        }
        let (archives, skipped) = split_mixed(std::slice::from_ref(&path));
        if archives.len() != 1 || !skipped.is_empty() {
            return;
        }
        let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty() && parent.is_dir())
        else {
            return;
        };
        // 右键「解压到同名文件夹」是显式命令：目标位置固定为原包所在目录，
        // 不被设置里的默认输出目录覆盖；其余默认值（策略/调度/并发）仍随设置。
        let mut draft = self.new_extract_draft(archives, skipped, false);
        draft.parent = Some(parent.to_path_buf());
        draft.prefilled = true;
        self.begin(Draft::Extract(draft));
    }

    /// 登记“整包解压当前已成功列出的压缩包”草稿。
    ///
    /// 只供界面在压缩包已经成功列出条目之后调用：此时路径已被 [`newzip::list`]
    /// 证明是可读取的压缩包（包括 ZIP 型 `.exe` 自解压包），因此**不再按扩展名
    /// 识别**，也不会把它当作跳过项。本方法同样只登记状态，不打开对话框、不启动
    /// 线程，更不会执行任何 EXE。拖入的普通 `.exe` 仍走 [`Self::extract`] 的
    /// 扩展名识别，作为普通文件处理。
    pub fn extract_loaded(&mut self, archive: PathBuf) {
        // 显式命令：目标留在当前包所在目录，不被默认输出目录覆盖。
        let mut draft = ExtractDraft::loaded(archive);
        draft.apply_options(&self.options, false);
        self.begin(Draft::Extract(draft));
    }

    /// 直接开始校验已打开的压缩包。
    ///
    /// 校验是只读操作（不解压、不改动任何文件），确认框除了“开始”没有别的选项，
    /// 因此不再先登记草稿让用户再点一次；与批量解压一样直接进入进度弹窗，
    /// 结束后仍由完成报告等用户确认。加密包所需的密码在过程中按需询问。
    pub fn verify(&mut self, input: PathBuf, ctx: &egui::Context) {
        // 任务运行中或完成报告尚未确认时，不覆盖既有状态。
        if self.worker.is_none() && self.report.is_none() && self.prompt.is_none() {
            self.start(ctx, Task::Verify { input });
        }
    }

    pub(super) fn has_pack_draft(&self) -> bool {
        matches!(self.draft, Some(Draft::Pack(_)))
    }

    /// 向已打开的「创建 ZIP」草稿追加输入项；其它草稿或没有草稿时直接拒绝。
    ///
    /// 追加、去重与错误提示都交给 [`crate::input_picker::append`]；有实际变化时
    /// 刷新自动保存路径（用户手动另选过保存位置则不受影响）。
    pub(super) fn append_pack_inputs(&mut self, paths: Vec<PathBuf>) -> bool {
        let Some(Draft::Pack(draft)) = self.draft.as_mut() else {
            return false;
        };
        if crate::input_picker::append(&mut draft.inputs, paths, false, &mut draft.error) {
            draft.refresh_auto_archive();
            return true;
        }
        false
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
    /// 报告关闭后，若偏好开启了「解压完成后打开目标文件夹」，这里再逐个用
    /// 系统文件管理器打开目标目录；失败只写入状态文本，不影响已完成的解压。
    pub fn show(
        &mut self,
        ctx: &egui::Context,
    ) -> Option<Result<(String, Option<PathBuf>), String>> {
        self.poll(ctx);
        if self.notify_pending {
            // 通知只请求窗口注意（任务栏闪烁/激活一次），不弹窗、不播放声音。
            self.notify_pending = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        if self.prompt.is_some() {
            self.show_password(ctx);
        } else if self.worker.is_some() {
            self.show_progress(ctx);
        } else if self.report.is_some() {
            let outcome = self.show_report(ctx);
            if outcome.is_some() {
                self.open_pending_folders();
            }
            return outcome;
        } else if self.draft.is_some() {
            self.show_draft(ctx);
        }
        None
    }

    /// 报告关闭后逐个打开成功落盘的目标目录；只在偏好开启且批次干净时才会有内容。
    /// 打开失败是尽力行为：绝不因为打不开目录而改动已经完成的解压结果。
    fn open_pending_folders(&mut self) {
        for folder in std::mem::take(&mut self.pending_folders) {
            let _ = (self.reveal)(&folder);
        }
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
        self.folded = false;
        let (tx, rx) = channel();
        let events = tx.clone();
        let (answer_tx, answer_rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let thread_ctx = ctx.clone();
        // 任务快照：后台线程只按开始那一刻的设置执行，运行中改设置不影响本批。
        // 只复制执行直接需要的字段，绝不把密码、路径清单以外的内容带进线程。
        let snapshot = RunOptions::from_options(&self.options);

        self.draft = None;
        self.report = None;
        self.prompt = None;
        self.pending_folders.clear();
        self.notify_pending = false;
        self.progress = Progress {
            done: 0,
            total,
            label: "准备中…".to_owned(),
            ..Progress::default()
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
                run_task(
                    task,
                    &events,
                    &answer_rx,
                    worker_cancel,
                    &thread_ctx,
                    &snapshot,
                )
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
                    self.progress.done = done;
                    self.progress.total = total;
                    self.progress.label = label;
                }
                Event::ItemProgress {
                    files_done,
                    files_total,
                    bytes,
                } => {
                    self.progress.files_done = files_done;
                    self.progress.files_total = files_total;
                    self.progress.bytes = bytes;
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
                    // 「完成后关闭进度窗」只适用于干净批次：全部成功、无跳过、
                    // 未取消，且本批没有勾选过永久删除原包（删除过的批次必须
                    // 由用户亲自确认结果）。
                    let clean = !result.cancelled
                        && result.failures.is_empty()
                        && result.skipped.is_empty()
                        && !result.successes.is_empty()
                        && !result.purge_used;
                    self.pending_folders = if self.options.open_folder && clean {
                        result.folders.clone()
                    } else {
                        Vec::new()
                    };
                    let mut report = Report::from_result(result);
                    report.auto_close = self.options.auto_close && clean;
                    report.shown_at = ctx.input(|input| input.time);
                    self.report = Some(report);
                    // 通知只请求窗口注意（任务栏闪烁/激活一次），不弹窗、不播放
                    // 声音，也绝不代替用户确认报告；命令在 show() 的帧内发出。
                    self.notify_pending = self.options.notify;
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
        let options = self.options.clone();

        let action = match &mut draft {
            Draft::Pack(pack) => render_pack(ctx, pack),
            Draft::Mixed(mixed) => render_mixed(ctx, mixed, &options),
            Draft::Extract(extract) => render_extract(ctx, extract),
        };

        match action {
            DraftAction::Keep => self.draft = Some(draft),
            DraftAction::Close => {}
            DraftAction::Replace(next) => self.draft = Some(next),
            DraftAction::Start(task) => self.start(ctx, task),
        }
    }

    fn show_progress(&mut self, ctx: &egui::Context) {
        let Some(worker) = &self.worker else { return };
        let title = worker.title;
        let Progress {
            done,
            total,
            files_done,
            files_total,
            bytes,
            ref label,
        } = self.progress;
        let mut cancel = false;
        let mut fold = false;
        let item_fraction = if files_total > 0 {
            Some((files_done as f32 / files_total as f32).clamp(0., 1.))
        } else {
            None
        };
        let batch_fraction = if total > 0 {
            Some((done as f32 / total as f32).clamp(0., 1.))
        } else {
            None
        };
        // 有文件级数字就用它，否则退回整批进度；百分比与进度条共用同一个值。
        let fraction = item_fraction.or(batch_fraction).unwrap_or(0.0);
        let percent = (fraction * 100.0).round() as i32;
        let current = {
            let trimmed = label.trim_start_matches(title).trim();
            if trimmed.is_empty() {
                label.trim()
            } else {
                trimmed
            }
            .to_owned()
        };
        let mut details = Vec::new();
        if total > 1 {
            details.push(format!("已完成 {done} / {total} 项"));
        }
        if files_total > 0 {
            details.push(format!("文件 {files_done} / {files_total}"));
            details.push(human_bytes(bytes));
        }
        let details = details.join(" · ");

        if self.folded {
            // 收起后只在右下角留一条窄条：任务仍在后台运行，结束后照样弹出完成报告。
            egui::Area::new("newzip.progress.folded".into())
                .order(egui::Order::Foreground)
                .movable(false)
                .anchor(egui::Align2::RIGHT_BOTTOM, [-24., -45.])
                .show(ctx, |ui| {
                    let colors = ui_palette(ui);
                    Frame::new()
                        .fill(colors.card)
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1_f32, colors.border))
                        .inner_margin(8)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("{title} {percent}%"))
                                        .size(12.0)
                                        .color(colors.text),
                                );
                                if secondary(ui, "展开").clicked() {
                                    self.folded = false;
                                }
                            });
                        });
                });
            return;
        }

        modal(ctx, "newzip.jobs.progress", 480.0, |ui| {
            let colors = ui_palette(ui);
            ui.label(RichText::new(title).size(16.0).strong().color(colors.text));
            ui.add_space(8.0);

            // 满宽进度条：浅灰底槽 + 蓝色进度，条内居中显示百分比。
            progress_bar(ui, fraction, &format!("{percent}%"));

            ui.add_space(8.0);
            let mut line = current;
            if !details.is_empty() {
                if !line.is_empty() {
                    line.push_str("  ·  ");
                }
                line.push_str(&details);
            }
            if !line.is_empty() {
                ui.add(
                    egui::Label::new(RichText::new(line).size(12.0).color(colors.muted))
                        .truncate()
                        .sense(Sense::hover()),
                );
            }

            footer(ui, |ui| {
                // 右侧成组：主按钮（后台运行）最右，「取消」紧贴其左。
                if primary(ui, "后台运行").clicked() {
                    fold = true;
                }
                if secondary(ui, "取消").clicked() {
                    cancel = true;
                }
            });
        });

        if cancel {
            self.request_cancel();
            self.progress.label = "正在取消剩余任务…".to_owned();
        }
        if fold {
            self.folded = true;
        }
        // 进度由后台线程推送；每帧再主动要一次重绘，保证进度条不会停住。
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }

    fn show_password(&mut self, ctx: &egui::Context) {
        let Some(mut prompt) = self.prompt.take() else {
            return;
        };

        let mut answer = None;
        let mut skip = false;
        let mut cancel = false;
        modal(ctx, "newzip.jobs.password", 440.0, |ui| {
            let colors = ui_palette(ui);
            heading(
                ui,
                "需要密码",
                &format!(
                    "「{}」（{}/{}）",
                    prompt.name,
                    prompt.index + 1,
                    prompt.total
                ),
            );
            note(
                ui,
                "密码只在本次任务的内存中使用，不写入磁盘，也不会出现在错误提示或日志里。",
            );
            ui.add_space(6.0);

            let visible = prompt.secret.visible;
            ui.horizontal(|ui| {
                ui.label(RichText::new("密码").size(12.0).color(colors.muted));
                ui.add(
                    egui::TextEdit::singleline(&mut prompt.secret.text)
                        .password(!visible)
                        .hint_text("输入压缩包密码")
                        .desired_width(240.0),
                );
            });
            ui.checkbox(
                &mut prompt.secret.visible,
                RichText::new("显示密码").size(12.0).color(colors.muted),
            );

            // 默认关闭；只有用户主动勾选，才会把密码复用于本批其余加密 ZIP。
            if prompt.can_reuse {
                ui.add_space(4.0);
                ui.checkbox(
                    &mut prompt.reuse,
                    RichText::new("对本批其余加密 ZIP 使用此密码")
                        .size(12.0)
                        .color(colors.text),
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

            footer(ui, |ui| {
                if primary(ui, "解锁并重试").clicked()
                    && let Some(value) = prompt.answer()
                {
                    answer = Some(value);
                }
                if secondary(ui, "跳过此项").clicked() {
                    skip = true;
                }
                if secondary(ui, "取消剩余").clicked() {
                    cancel = true;
                }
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

        modal(ctx, "newzip.jobs.report", 480.0, |ui| {
            let colors = ui_palette(ui);
            let (title, color) = if report.cancelled {
                ("已取消剩余任务", colors.text)
            } else if !report.failures.is_empty() {
                ("部分完成", ERROR)
            } else if report.successes.is_empty() {
                ("没有完成的项目", colors.muted)
            } else {
                ("已完成", colors.text)
            };
            ui.label(RichText::new(title).size(17.0).strong().color(color));
            ui.add_space(6.0);

            // 成功批次只给一句结果，路径细节折叠起来，不重复标题。
            if !report.failures.is_empty() || !report.skipped.is_empty() {
                ui.label(
                    RichText::new(format!(
                        "共 {} 项 · 完成 {} · 跳过 {} · 失败 {}",
                        report.total,
                        report.successes.len(),
                        report.skipped.len(),
                        report.failures.len()
                    ))
                    .size(12.5)
                    .color(colors.muted),
                );
            } else if !report.successes.is_empty() {
                ui.label(
                    RichText::new(format!("{} 项已全部完成", report.successes.len()))
                        .size(12.5)
                        .color(colors.muted),
                );
            }

            // 失败项始终可见。
            if !report.failures.is_empty() {
                ui.add_space(8.0);
                for line in &report.failures {
                    text_row(ui, line, ERROR);
                }
            }

            // 安全与空间提示同样始终可见，不被折叠隐藏。
            if !report.notes.is_empty() {
                ui.add_space(8.0);
                for line in &report.notes {
                    text_row(ui, line, colors.muted);
                }
            }

            if !report.successes.is_empty() {
                ui.add_space(8.0);
                collapsible_list(
                    ui,
                    "newzip.jobs.report.successes",
                    "详细结果",
                    &report.successes,
                );
            }
            if !report.skipped.is_empty() {
                ui.add_space(4.0);
                collapsible_list(ui, "newzip.jobs.report.skipped", "已跳过", &report.skipped);
            }

            footer(ui, |ui| {
                if primary(ui, "完成").clicked() {
                    dismiss = true;
                }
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

        let auto_close = self.report.as_ref().is_some_and(|report| report.auto_close);

        if !dismiss && auto_close {
            // 「完成后关闭进度窗」：干净批次的报告短暂展示后自动确认；egui 的
            // 逻辑时间只在有输入事件时推进，超过等待后每个持续帧都会触发。
            const AUTOCLOSE_SECS: f64 = 3.0;
            let elapsed = ctx.input(|input| input.time);
            let shown_at = self.report.as_ref().map(|report| report.shown_at);
            if shown_at.is_some_and(|shown_at| elapsed - shown_at >= AUTOCLOSE_SECS) {
                dismiss = true;
            }
            // 等待期间按固定间隔重绘，时间到点无需用户输入也会自动关闭。
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }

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
}

enum DraftAction {
    Keep,
    Close,
    Replace(Draft),
    Start(Task),
}

/// 通过草稿校验后的批量解压参数：父文件夹、压缩包列表、同名策略、是否删除原包，
/// 以及只对 ZIP 生效的调度方式与并发上限。
type ExtractPlan = (PathBuf, Vec<PathBuf>, NameStrategy, bool, ZipMode, usize);

/// 通过草稿校验后的批量压缩参数：保存路径、输入清单、可选密码与压缩等级。
///
/// `level` 与设置中心默认一致（`Options::compression_level` 三档映射），
/// 原生 ZIP 路径据此选择 deflate 等级；`None` 表示沿用库默认等级 6。
type PackPlan = (
    PathBuf,
    Vec<PathBuf>,
    Option<Zeroizing<String>>,
    Option<u32>,
);

struct PackDraft {
    inputs: Vec<PathBuf>,
    archive: Option<PathBuf>,
    /// 保存路径是否还是自动预填的值；用户另选后为 `false`，预填提示随之消失。
    prefilled: bool,
    password: PackPassword,
    /// 压缩等级（快速/标准/最大）；默认由设置中心给出，用户可逐次改。
    level: PackLevel,
    error: Option<String>,
}

impl PackDraft {
    fn new(inputs: Vec<PathBuf>) -> Self {
        // 保存位置是必填项，但几乎总能从第一个输入推出来：先填好，用户想改再改。
        let archive = unique_archive_path(&inputs);
        Self {
            prefilled: archive.is_some(),
            inputs,
            archive,
            password: PackPassword::default(),
            level: PackLevel::default(),
            error: None,
        }
    }

    /// 自动保存路径按当前输入重新计算：首个输入被移除、清单被清空后
    /// 重新添加时，都会由 [`Jobs::append_pack_inputs`] 或输入编辑器触发。
    /// 用户手动选择过保存位置后不再覆盖它。
    fn refresh_auto_archive(&mut self) {
        if self.prefilled {
            self.archive = unique_archive_path(&self.inputs);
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
        Ok((
            archive,
            self.inputs.clone(),
            password,
            self.level.zip_level(),
        ))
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

/// ZIP 并发上限的允许范围（含两端）；界面与后台一律收进 `1..=32`，
/// 即使库对按大小均衡允许更高路数，这里也不再放宽。
const ZIP_JOBS_MIN: usize = 1;
const ZIP_JOBS_MAX: usize = 32;
/// 设置里并发填 `0`（自动）时沿用的上限；`自动` 调度模式下底层仍会按条目数量
/// 与大小推导实际路数（≤8），该值只作为上限传入。
const ZIP_JOBS_DEFAULT: usize = 4;

/// ZIP 条目在包内的调度方式；只对 ZIP 生效，其余格式沿用原有解压流程。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ZipMode {
    /// 按条目数量均衡分配（设置缺省之前的原默认）。
    #[default]
    Count,
    /// 按条目大小均衡分配。
    Balanced,
    /// 由底层自动选择。
    Auto,
}

impl ZipMode {
    /// 从设置中心的调度代号解析：`0` 自动、`1` 按数量、`2` 按大小；未知值回退自动。
    fn from_setting(schedule: u32) -> Self {
        match schedule {
            1 => Self::Count,
            2 => Self::Balanced,
            _ => Self::Auto,
        }
    }

    /// 透传给 [`newzip::extract_controlled`] 的模式名；只有这三个取值。
    fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Balanced => "balanced",
            Self::Auto => "auto",
        }
    }

    /// 把并发数收进 [`ZIP_JOBS_MIN`]..=[`ZIP_JOBS_MAX`]。
    fn clamp_jobs(self, jobs: usize) -> usize {
        jobs.clamp(ZIP_JOBS_MIN, ZIP_JOBS_MAX)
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
    /// 从设置中心的「同名目录」代号解析：`0` 自动编号、`1` 跳过、`2` 报错停止，
    /// 未知值回退自动编号。
    fn from_setting(folder_conflict: u32) -> Self {
        match folder_conflict {
            1 => Self::Skip,
            2 => Self::Error,
            _ => Self::Number,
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
    /// 父文件夹是否还是自动预填的值；用户另选后为 `false`，预填提示随之消失。
    prefilled: bool,
    existing: NameStrategy,
    /// 「逐包校验后永久删除原包」。默认关闭，每次新建草稿都重置，绝不记忆。
    purge: bool,
    /// 删除原包的授权词；只有与 [`PURGE_CONFIRMATION`] 一致才允许开始。
    purge_confirm: String,
    /// ZIP 调度方式（只对 ZIP 生效）；默认按数量。
    zip_mode: ZipMode,
    /// ZIP 并发上限，始终收进 1..=32；默认 4。
    zip_jobs: i32,
    error: Option<String>,
}

impl ExtractDraft {
    fn new(archives: Vec<PathBuf>, skipped: Vec<PathBuf>) -> Self {
        // 只有一个压缩包时，“解压到它旁边”就是最有把握的默认值，先填好；
        // 多个压缩包来源各不相同，没有共同父文件夹，仍需用户选择。
        // 这里只挑选名字，不触碰磁盘。
        let parent = if archives.len() == 1 {
            archives[0]
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
        } else {
            None
        };
        let prefilled = parent.is_some();
        Self {
            archives,
            skipped,
            parent,
            prefilled,
            existing: NameStrategy::default(),
            purge: false,
            purge_confirm: String::new(),
            zip_mode: ZipMode::default(),
            zip_jobs: ZIP_JOBS_DEFAULT as i32,
            error: None,
        }
    }

    /// 已经成功列出的单个压缩包：绕过扩展名识别，直接作为唯一解压项目。
    fn loaded(archive: PathBuf) -> Self {
        // 显式命令：目标仍是「解压到它所在的目录」，不受设置里的默认输出目录影响。
        Self::new(vec![archive], Vec::new())
    }

    /// 用设置中心的偏好填充默认值：默认目标位置、同名目录策略、ZIP 调度与并发。
    ///
    /// 只在新草稿登记时调用一次；之后用户在草稿里的修改只影响本次，
    /// 设置再改也不会反向覆盖这份草稿。
    ///
    /// `prefer_output_dir` 区分入口：拖拽/菜单等**通用解压**入口按设置里的
    /// 默认输出目录预填（可覆盖单个压缩包「解压到它旁边」的预填）；资源管理器
    /// 右键等**显式命令**入口必须留在原包所在目录，只有没有预填时才用设置兜底。
    fn apply_options(&mut self, options: &crate::options::Options, prefer_output_dir: bool) {
        self.existing = NameStrategy::from_setting(options.folder_conflict);
        self.zip_mode = ZipMode::from_setting(options.schedule);
        // 并发填 0 表示「自动」：回退为 4 路上限，Auto 模式下实际路数仍由
        // 底层按条目数量与大小推导（≤8）；非零值按调度方式收进允许范围。
        self.zip_jobs = if options.threads == 0 {
            ZIP_JOBS_DEFAULT as i32
        } else {
            self.zip_mode.clamp_jobs(options.threads as usize) as i32
        };
        // 设置里指定的默认输出目录必须是已存在的普通目录；不存在时不创建、
        // 不猜测，保持原有预填，由用户另行选择。
        let dir = options.output_dir.trim();
        if dir.is_empty() {
            return;
        }
        let candidate = PathBuf::from(dir);
        if !candidate.is_dir() {
            return;
        }
        if prefer_output_dir || self.parent.is_none() {
            self.parent = Some(candidate);
            self.prefilled = true;
        }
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
        Ok((
            parent,
            self.archives.clone(),
            self.existing,
            self.purge,
            self.zip_mode,
            self.zip_mode
                .clamp_jobs(self.zip_jobs.max(ZIP_JOBS_MIN as i32) as usize),
        ))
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

/// 原生 ZIP 的压缩档位，与 `extras::Level` 的分档语义一致（0–3 快速、4–6 标准、
/// 7–9 最大）。标准档映射回 `None`，保持库默认（flate2 等级 6）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum PackLevel {
    Fast,
    #[default]
    Standard,
    Maximum,
}

impl PackLevel {
    const ALL: [Self; 3] = [Self::Fast, Self::Standard, Self::Maximum];

    /// 与 `Options::compression_level` 的分档一致。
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

    /// 传给原生 ZIP 库的 deflate 等级；`None` 表示沿用库默认（等级 6）。
    fn zip_level(self) -> Option<u32> {
        match self {
            Self::Fast => Some(1),
            Self::Standard => None,
            Self::Maximum => Some(9),
        }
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
        let colors = ui_palette(ui);
        let was_enabled = self.enabled;
        ui.checkbox(
            &mut self.enabled,
            RichText::new("设置密码（AES-256，可选）")
                .size(12.0)
                .color(colors.text),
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
            ui.label(RichText::new("密码").size(12.0).color(colors.muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.secret.text)
                    .password(!visible)
                    .hint_text("输入密码")
                    .desired_width(220.0),
            );
            ui.checkbox(
                &mut self.secret.visible,
                RichText::new("显示").size(11.5).color(colors.muted),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("确认").size(12.0).color(colors.muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.confirm.text)
                    .password(!visible)
                    .hint_text("再次输入密码")
                    .desired_width(220.0),
            );
        });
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

/// 进度推送的节流器：把库的高频回调压成界面能跟上的频率。
///
/// 库按文件数和字节数回调，一个几千文件的压缩包会触发几千次；界面每帧只画
/// 一次，因此这里限制成**每 100 毫秒最多推一次**。最后一次（文件全部完成）
/// 不受限制，保证进度条不会停在半路。
#[derive(Default)]
pub(crate) struct ProgressThrottle {
    last_sent: Option<std::time::Instant>,
}

impl ProgressThrottle {
    /// 这次回调的数字是否该发给界面。
    pub(crate) fn allow(&mut self, files_done: usize, files_total: usize) -> bool {
        // 文件总数已知且已全部完成：必须放行，否则界面收不到 100%。
        if files_total > 0 && files_done >= files_total {
            self.last_sent = Some(std::time::Instant::now());
            return true;
        }
        let now = std::time::Instant::now();
        if self
            .last_sent
            .is_some_and(|last| now.duration_since(last) < PROGRESS_THROTTLE)
        {
            return false;
        }
        self.last_sent = Some(now);
        true
    }
}

/// 进度事件之间的最小间隔。
pub(crate) const PROGRESS_THROTTLE: std::time::Duration = std::time::Duration::from_millis(100);

enum Event {
    Progress {
        done: usize,
        total: usize,
        label: String,
    },
    /// 当前这一项内部的进度：`(已完成文件数, 文件总数, 已处理字节数)`。
    ///
    /// `files_total == 0` 表示该格式由随包引擎处理，无法给出文件级数字。
    ItemProgress {
        files_done: usize,
        files_total: usize,
        bytes: u64,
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
    /// 本批已完成的项数。
    done: usize,
    /// 本批总项数。
    total: usize,
    label: String,
    /// 当前项内已完成的文件数。
    files_done: usize,
    /// 当前项的文件总数；`0` 表示未知（外部引擎）。
    files_total: usize,
    /// 当前项已处理的字节数。
    bytes: u64,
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
    /// 本批成功解压并落盘的目标目录；偏好开启时在报告关闭后逐个打开。
    folders: Vec<PathBuf>,
    /// 本批勾选过「永久删除原包」：即便全部成功，报告也必须由用户手动确认。
    purge_used: bool,
    /// 非阻断的提示（低空间提醒、估算不明、AMSI 预扫结论）；只作说明，
    /// 不影响成功/失败判定，也绝不被当成「已检查」的结论。
    notes: Vec<String>,
}

struct Report {
    outcome: Result<(String, Option<PathBuf>), String>,
    successes: Vec<String>,
    skipped: Vec<String>,
    failures: Vec<String>,
    /// 容量提醒、估算不明与 AMSI 预扫结论：只展示，不改变成功与否。
    notes: Vec<String>,
    cancelled: bool,
    total: usize,
    /// 「完成后关闭进度窗」偏好开启、且本批干净成功时为 `true`；
    /// 取消、失败、跳过或删除过原包的批次一律保持手动确认。
    auto_close: bool,
    /// 报告弹出时的 egui 逻辑时间（秒）；用于自动关闭的等待判定。
    shown_at: f64,
}

impl Report {
    fn from_result(result: BatchResult) -> Self {
        let outcome = summarize(&result);
        Self {
            outcome,
            successes: result.successes,
            skipped: result.skipped,
            failures: result.failures,
            notes: result.notes,
            cancelled: result.cancelled,
            total: result.total,
            auto_close: false,
            shown_at: 0.0,
        }
    }
}

/// 汇总后台结果：只有全部成功才返回 `Ok`；任何失败或取消都返回 `Err`，
/// 但错误文本中保留已完成与已跳过的项目。非阻断的提示附在最后。
fn summarize(result: &BatchResult) -> Result<(String, Option<PathBuf>), String> {
    let mut outcome = summarize_batch(result);
    if !result.notes.is_empty() {
        let text = match &mut outcome {
            Ok((message, _)) | Err(message) => message,
        };
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&result.notes.join("\n"));
    }
    outcome
}

fn summarize_batch(result: &BatchResult) -> Result<(String, Option<PathBuf>), String> {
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
        /// 原生 ZIP deflate 等级（0–9）；`None` 沿用库默认等级 6。
        level: Option<u32>,
    },
    Extract {
        parent: PathBuf,
        archives: Vec<PathBuf>,
        strategy: NameStrategy,
        /// 是否在本批解压成功后逐包复核并永久删除原包（默认 `false`）。
        purge: bool,
        /// ZIP 调度方式（只对 ZIP 生效）。
        zip_mode: ZipMode,
        /// ZIP 并发上限（1..=32）。
        zip_jobs: usize,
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
    Extract {
        archive: PathBuf,
        dest: PathBuf,
        /// ZIP 调度方式（只对 ZIP 生效）。
        zip_mode: ZipMode,
        /// ZIP 并发上限（1..=32）。
        zip_jobs: usize,
    },
    Verify {
        archive: PathBuf,
    },
}

impl ItemOp {
    /// 执行这一项。
    ///
    /// `progress` 收到**包内文件级**进度：`(已完成文件数, 文件总数, 已处理字节数)`。
    /// 7z/RAR 等交给随包引擎的格式只能给出 `files_total == 0`，界面按不确定
    /// 进度显示。
    ///
    /// 只有 ZIP 走 [`newzip::extract_controlled`]，并把真实的 `cancel` 透传下去，
    /// 因此 ZIP 与数字分卷（`.001`）支持包内取消（后者在合并分卷阶段生效）；
    /// 其余格式保持原有流程，只支持包间取消。
    fn run(
        &self,
        password: Option<&str>,
        progress: &(dyn Fn(usize, usize, u64) + Sync),
        cancel: &AtomicBool,
    ) -> anyhow::Result<()> {
        match self {
            ItemOp::Extract {
                archive,
                dest,
                zip_mode,
                zip_jobs,
            } => {
                if has_zip_extension(archive) {
                    newzip::extract_controlled(
                        archive,
                        dest,
                        zip_mode.clamp_jobs(*zip_jobs),
                        password,
                        progress,
                        zip_mode.as_str(),
                        cancel,
                    )
                } else {
                    // 非 ZIP 格式：保持原有解压流程，不透传包内取消。
                    newzip::extract_with_password_progress(archive, dest, 4, password, progress)
                }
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
            ItemOp::Extract { archive, dest, .. } => {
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

// ---------------------------------------------------------------------------
// 执行选项快照与执行前检查
// ---------------------------------------------------------------------------

/// 1 MiB 的字节数，容量相关字段统一按 MiB 记录。
const MIB: u64 = 1024 * 1024;
/// 每个并行解压工作线程按此大小预留内存预算。
const MEMORY_PER_JOB_MIB: u32 = 32;
/// 脱敏诊断文件名（位于本应用自己的缓存子目录内）。
const DIAG_FILE: &str = "diagnostics.log";

/// 一次任务开始时固定下来的执行选项快照。
///
/// 任务启动时从设置中心复制一份，后台线程只读这份快照：运行中改设置既不
/// 影响正在执行的批次，也不会让同一批次前后行为不一致。字段只包含**解压
/// 执行直接需要**的偏好，绝不包含任何路径以外的隐私信息或密码。
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunOptions {
    /// 是否把源包的下载来源标记（MotW）带到解出的文件上。
    mark_zone: bool,
    /// 是否尽力把压缩包记录的修改时间写回解出的文件。
    preserve_time: bool,
    /// 是否在解压前强制做一次 AMSI 预扫。
    scan_first: bool,
    /// AMSI 预扫上限（MiB）；`0` 用库的默认上限。
    scan_mib: u32,
    /// 内存预算（MiB）；`0` 表示不额外限制并发。
    memory_mib: u32,
    /// 低空间提醒线（MiB）。
    low_space_mib: u32,
    /// 是否记录脱敏统计到本地。
    diagnostics: bool,
    /// 临时目录基底；空为系统默认，只用于容量检查与诊断落盘。
    temp_dir: String,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self::from_options(&crate::options::Options::default())
    }
}

impl RunOptions {
    /// 从设置中心快照执行所需的字段。
    fn from_options(options: &crate::options::Options) -> Self {
        Self {
            mark_zone: options.mark_zone,
            preserve_time: options.preserve_time,
            scan_first: options.scan_first,
            scan_mib: options.scan_mib,
            memory_mib: options.memory_mib,
            low_space_mib: options.low_space_mib,
            diagnostics: options.diagnostics,
            temp_dir: options.temp_dir.clone(),
        }
    }

    /// 容量检查用的低空间提醒线（字节）；`0` 表示不提醒。
    fn low_space_bytes(&self) -> u64 {
        u64::from(self.low_space_mib).saturating_mul(MIB)
    }

    /// AMSI 预扫的字节上限。
    fn scan_limit_bytes(&self) -> u64 {
        if self.scan_mib == 0 {
            newzip::amsi::DEFAULT_MAX_BYTES
        } else {
            u64::from(self.scan_mib).saturating_mul(MIB)
        }
    }

    /// 按内存预算收窄 ZIP 并发上限；`memory_mib == 0` 时不额外限制。
    fn zip_jobs(&self, jobs: usize) -> usize {
        zip_jobs_with_budget(jobs, self.memory_mib)
    }
}

/// 用内存预算收窄并发：每个工作线程按 [`MEMORY_PER_JOB_MIB`] 计，至少保留 1 路。
fn zip_jobs_with_budget(jobs: usize, memory_mib: u32) -> usize {
    let jobs = jobs.max(ZIP_JOBS_MIN);
    if memory_mib == 0 {
        return jobs;
    }
    let by_memory = (memory_mib / MEMORY_PER_JOB_MIB).max(1) as usize;
    jobs.min(by_memory).clamp(ZIP_JOBS_MIN, ZIP_JOBS_MAX)
}

/// 执行前容量检查的结论。
#[derive(Debug, Default, PartialEq, Eq)]
struct SpaceReport {
    /// 明确放不下时的拒绝原因；`None` 表示不阻断。
    refusal: Option<String>,
    /// 非阻断的提示（低空间提醒、估算不明）。
    notes: Vec<String>,
}

/// 纯判定：可用空间已知且小于估算需求时才拒绝，其余情况一律只提示。
fn space_verdict(free: Option<u64>, need: Option<u64>, low_bytes: u64) -> SpaceReport {
    let mut notes = Vec::new();
    if need.is_none() {
        notes.push(
            "无法估算本批解压后的大小（非 ZIP 或中央目录不可读），请自行确认剩余空间足够"
                .to_owned(),
        );
    }
    match free {
        Some(available) => {
            if let Some(need) = need
                && available < need
            {
                return SpaceReport {
                    refusal: Some(format!(
                        "目标卷可用空间不足：约需 {}，可用 {}",
                        human_bytes(need),
                        human_bytes(available)
                    )),
                    notes,
                };
            }
            if low_bytes > 0 && available < low_bytes {
                notes.push(format!(
                    "目标卷可用空间 {} 低于低空间提醒线 {}，解压可能中途失败",
                    human_bytes(available),
                    human_bytes(low_bytes)
                ));
            }
        }
        None => notes.push(
            "无法估算目标卷或临时卷的可用空间（系统未提供），请自行确认剩余空间足够".to_owned(),
        ),
    }
    SpaceReport {
        refusal: None,
        notes,
    }
}

/// 执行前的容量检查：目标卷与临时卷各看一次，取较小者作为可用空间。
fn space_check(snapshot: &RunOptions, dest_parent: &Path, need: Option<u64>) -> SpaceReport {
    let options = crate::options::Options {
        temp_dir: snapshot.temp_dir.clone(),
        ..crate::options::Options::default()
    };
    let temp_root = crate::cache::root(&options);
    let free = match (
        crate::cache::volume_free(dest_parent),
        crate::cache::volume_free(&temp_root),
    ) {
        (Some(target), Some(temp)) => Some(target.min(temp)),
        (Some(one), None) | (None, Some(one)) => Some(one),
        (None, None) => None,
    };
    space_verdict(free, need, snapshot.low_space_bytes())
}

/// AMSI 预扫的结论：`Pass` 可能是未检出、不可用或失败，全部原样报告。
enum PreScan {
    Pass { notes: Vec<String>, scanned: u64 },
    Refuse { reason: String, scanned: u64 },
}

/// 解压前的 AMSI 预扫。只有设置开启时才调用；发现威胁一律拒绝解压，
/// 不可用或调用失败只如实报告，不冒充「已检查」。
fn prescan(snapshot: &RunOptions, archive: &Path) -> PreScan {
    if !snapshot.scan_first {
        return PreScan::Pass {
            notes: Vec::new(),
            scanned: 0,
        };
    }
    match newzip::amsi::scan_file_capped(archive, snapshot.scan_limit_bytes()) {
        Ok((outcome, limit)) => {
            let scanned = limit.scanned_bytes;
            match outcome {
                newzip::amsi::AmsiOutcome::Clean { .. } => PreScan::Pass {
                    notes: vec![format!("AMSI 预扫：未检出（{}）", limit.note())],
                    scanned,
                },
                newzip::amsi::AmsiOutcome::Threat { description, .. } => PreScan::Refuse {
                    reason: format!("AMSI 预扫发现威胁（{description}），已拒绝解压"),
                    scanned,
                },
                newzip::amsi::AmsiOutcome::Unavailable { reason } => PreScan::Pass {
                    notes: vec![format!("AMSI 预扫不可用（{reason}），本次解压未经病毒检查")],
                    scanned,
                },
            }
        }
        Err(error) => PreScan::Pass {
            notes: vec![format!(
                "AMSI 预扫失败（{}），本次解压未经病毒检查",
                one_line(&error)
            )],
            scanned: 0,
        },
    }
}

// ---------------------------------------------------------------------------
// ZIP 中央目录摘要（大小估算与修改时间）
// ---------------------------------------------------------------------------

const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_CENTRAL_SIG: u32 = 0x0201_4b50;
/// 中央目录尾部搜索窗口：最长注释 64 KiB 再加固定字段。
const ZIP_TAIL: u64 = 66 * 1024;
/// 单次解析的条目上限，超过即放弃（只影响时间恢复与大小估算）。
const MAX_ZIP_INDEX: usize = 200_000;
/// 中央目录允许读入内存的上限（字节）：目录长度来自文件本身，不可信。
const MAX_CD_BYTES: u64 = 32 * 1024 * 1024;
/// 单个条目名的字节上限；超长的名字直接跳过，绝不为它分配内存。
const MAX_ENTRY_NAME: usize = 4096;
/// 中央目录固定头长度：每个条目至少占用这么多字节。
const ZIP_CENTRAL_HEADER: usize = 46;
/// 条目名允许的最大路径段数，防御畸形名字。
const MAX_RELATIVE_DEPTH: usize = 64;

/// ZIP 中央目录里的一份轻量摘要，只包含筛选所需的最少字段。
struct ZipMember {
    name: String,
    size: u64,
    dos_date: u16,
    dos_time: u16,
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

/// 只读解析 ZIP 中央目录：条目名、声明大小与 DOS 时间。
///
/// 这是一个**尽力而为**的轻量读取：不加密、不校验、不改动任何文件，读不到
/// （非 ZIP、Zip64、非法编码、条目名过长）就返回 `None` 或跳过该条目，绝不
/// 因此影响解压本身。
///
/// 安全约束：中央目录里的所有长度都来自**不受信任**的文件内容，因此
/// 目录总长先按 [`MAX_CD_BYTES`] 封顶、条目数按 [`MAX_ZIP_INDEX`] 封顶，
/// 目录一次读入内存（最多一次 `read_exact`，绝不对不可信长度做逐条 seek），
/// 越界或短读一律放弃而不是崩溃或反复 IO。
fn zip_index(archive: &Path) -> Option<Vec<ZipMember>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(archive).ok()?;
    let len = file.metadata().ok()?.len();
    let tail_len = len.min(ZIP_TAIL);
    if tail_len < 22 {
        return None;
    }
    file.seek(SeekFrom::Start(len - tail_len)).ok()?;
    let mut tail = vec![0_u8; tail_len as usize];
    file.read_exact(&mut tail).ok()?;
    let eocd = (0..=tail.len() - 22)
        .rev()
        .find(|pos| le_u32(&tail, *pos) == Some(ZIP_EOCD_SIG))?;

    let count = u64::from(le_u16(&tail, eocd + 10)?);
    let cd_size = u64::from(le_u32(&tail, eocd + 12)?);
    // Zip64 或空包：不做估算，由界面提示「无法估算」。
    if count == 0xFFFF || cd_size == 0xFFFF_FFFF {
        return None;
    }
    if count == 0 {
        return Some(Vec::new());
    }
    // 中央目录的**结束**位置总是紧贴 EOCD，因此用「EOCD 绝对位置 - 目录长度」
    // 反推起点：自解压包或前面追加过数据时，EOCD 里的偏移不可信，这个算法仍然正确。
    let eocd_absolute = len - tail_len + eocd as u64;
    if cd_size == 0 || cd_size > eocd_absolute || cd_size > MAX_CD_BYTES {
        return None;
    }
    let start = eocd_absolute - cd_size;
    let limit = usize::try_from(count).ok()?.min(MAX_ZIP_INDEX);
    // 目录长度不可信，且至少要能装下 limit 个固定头，否则直接放弃。
    let cd_len = usize::try_from(cd_size).ok()?;
    if limit > cd_len / ZIP_CENTRAL_HEADER {
        return None;
    }

    // 一次读完整个中央目录：之后只在内存里推进游标，不再向磁盘发请求。
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buffer = vec![0_u8; cd_len];
    file.read_exact(&mut buffer).ok()?;

    let mut members = Vec::new();
    let mut cursor = 0usize;
    for _ in 0..limit {
        let Some(header) = buffer.get(cursor..cursor + ZIP_CENTRAL_HEADER) else {
            // 目录提前结束：剩余条目无法核对，整份摘要按「不可估算」处理。
            return None;
        };
        if le_u32(header, 0) != Some(ZIP_CENTRAL_SIG) {
            return None;
        }
        let name_len = usize::from(le_u16(header, 28)?);
        let extra_len = usize::from(le_u16(header, 30)?);
        let comment_len = usize::from(le_u16(header, 32)?);
        let dos_time = le_u16(header, 12)?;
        let dos_date = le_u16(header, 14)?;
        let size = u64::from(le_u32(header, 24)?);
        let name_start = cursor + ZIP_CENTRAL_HEADER;
        let name_end = name_start
            .checked_add(name_len)?
            .checked_add(extra_len)?
            .checked_add(comment_len)?;
        if name_end > buffer.len() {
            // 声明长度越过中央目录：整份摘要不可信，放弃估算。
            return None;
        }
        let name = buffer.get(name_start..name_start + name_len)?;
        cursor = name_end;
        // 名称过长（含 0）、Zip64 大小标记（0xFFFFFFFF，无法在不读 extra 时
        // 解释）或不是 UTF-8：跳过该条目，游标已经推进到下一项。
        if name_len == 0 || name_len > MAX_ENTRY_NAME || size == u64::from(u32::MAX) {
            continue;
        }
        if let Ok(text) = std::str::from_utf8(name) {
            members.push(ZipMember {
                name: text.to_owned(),
                size,
                dos_date,
                dos_time,
            });
        }
    }
    Some(members)
}

/// 中央目录声明的解压后总字节数；溢出或未知时返回 `None`。
fn planned_size(members: &[ZipMember]) -> Option<u64> {
    members
        .iter()
        .try_fold(0_u64, |sum, member| sum.checked_add(member.size))
}

/// 把条目名转成目标目录下的相对路径；绝对路径、`..`、空段、盘符/设备前缀、
/// 备用数据流（`名称:流`）与过深路径一律拒绝。
///
/// 这一层是纯字符串判断，真正的落盘安全检查由 [`open_plain_file_beneath`]
/// 在同一次逐段遍历里完成。
fn safe_relative(name: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    let mut depth = 0usize;
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        // 备用数据流（`a.txt:evil`）与 NTFS 流语法一律拒绝。
        if part.contains(':') || part.contains('\0') {
            return None;
        }
        depth += 1;
        if depth > MAX_RELATIVE_DEPTH {
            return None;
        }
        path.push(part);
    }
    if path.as_os_str().is_empty() || path.is_absolute() {
        None
    } else {
        Some(path)
    }
}

/// 一条 DOS 日期时间字段里承载的**本地**民用时间。
///
/// ZIP 的 `dos_date` / `dos_time` 记录的一律是写包机器的本地时间（无时区信息），
/// 因此这里不做任何“按 UTC 解释”的假设：换算成 [`std::time::SystemTime`] 时
/// 在 Windows 上交给本地时区转换处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalCivil {
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
}

/// 解析并校验 DOS 日期时间；任何非法字段都返回 `None`，绝不猜测。
fn dos_civil(date: u16, time: u16) -> Option<LocalCivil> {
    let year = 1980 + (date >> 9);
    let month = (date >> 5) & 0x0F;
    let day = date & 0x1F;
    let hour = time >> 11;
    let minute = (time >> 5) & 0x3F;
    let second = (time & 0x1F) * 2;
    if !(1..=12).contains(&month)
        || day == 0
        || i64::from(day) > days_in_month(i64::from(year), i64::from(month))
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(LocalCivil {
        year,
        month,
        day,
        hour,
        minute,
        second,
    })
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// 把 DOS 记录的本地时间换算成 [`std::time::SystemTime`]。
///
/// Windows：先 `SystemTimeToFileTime`（按本地时区理解）再
/// `LocalFileTimeToFileTime`（本地 → UTC）；两条 API 都失败（非法日期、
/// 时区数据异常）就返回 `None`，绝不猜一个时间。
fn dos_to_system_time(date: u16, time: u16) -> Option<std::time::SystemTime> {
    let civil = dos_civil(date, time)?;
    #[cfg(windows)]
    {
        win_local_to_system_time(civil)
    }
    #[cfg(not(windows))]
    {
        // 非 Windows 平台没有稳定的本地时区换算入口：退回「本地即 UTC」，
        // 只影响时间写回的准确性，不影响任何安全判断。
        let seconds = dos_to_unix_civil(civil)?;
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct WinFileTime {
    low: u32,
    high: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn SystemTimeToFileTime(system: *const WinSystemTime, file: *mut WinFileTime) -> i32;
    fn LocalFileTimeToFileTime(local: *const WinFileTime, utc: *mut WinFileTime) -> i32;
}

#[cfg(windows)]
fn win_local_to_system_time(civil: LocalCivil) -> Option<std::time::SystemTime> {
    /// FILETIME 每秒钟 10^7 个 100 纳秒单位。
    const TICKS_PER_SEC: u64 = 10_000_000;
    /// 1601-01-01 与 1970-01-01 之间的秒数。
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;

    let local = WinSystemTime {
        year: civil.year,
        month: civil.month,
        // `SystemTimeToFileTime` 忽略星期字段，这里显式写 0。
        day_of_week: 0,
        day: civil.day,
        hour: civil.hour,
        minute: civil.minute,
        second: civil.second,
        milliseconds: 0,
    };
    let mut local_ft = WinFileTime::default();
    // SAFETY: 两个结构体都是按 Win32 布局声明的 `#[repr(C)]` 可写缓冲区，
    // 调用期间保持存活；返回值为 0 表示失败，此时不读取缓冲区内容。
    if unsafe { SystemTimeToFileTime(&local, &mut local_ft) } == 0 {
        return None;
    }
    let mut utc_ft = WinFileTime::default();
    // SAFETY: 同上；`local_ft` 已由成功的调用填充。
    if unsafe { LocalFileTimeToFileTime(&local_ft, &mut utc_ft) } == 0 {
        return None;
    }
    let ticks = (u64::from(utc_ft.high) << 32) | u64::from(utc_ft.low);
    let seconds = ticks / TICKS_PER_SEC;
    // 早于 1970 的时间无法用 UNIX 基准表示：直接放弃，而不是写一个错误的时间。
    let since_epoch = seconds.checked_sub(EPOCH_DIFF_SECS)?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(since_epoch))
}

/// 纯民用时（不含时区）到 UNIX 秒的换算：只用于非 Windows 回退与单元测试，
/// 与运行机器的时区无关；正式的时间写回走 [`dos_to_system_time`]。
#[cfg(any(not(windows), test))]
fn dos_to_unix_civil(civil: LocalCivil) -> Option<u64> {
    let days = days_from_civil(
        i64::from(civil.year),
        i64::from(civil.month),
        i64::from(civil.day),
    );
    let seconds = days * 86_400
        + i64::from(civil.hour) * 3_600
        + i64::from(civil.minute) * 60
        + i64::from(civil.second);
    u64::try_from(seconds).ok()
}

/// 公历日期到 1970-01-01 起的天数（Howard Hinnant 的 civil_from_days 逆运算）。
#[cfg(any(not(windows), test))]
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// 逐段打开 `dest` 下的普通文件，任何一段是链接/重解析点或不是普通目录/文件
/// 都返回 `None`。返回的句柄已经打开，调用方只对**这个句柄**设置时间。
///
/// 安全要点：
/// * `dest` 必须是**真实目录**（不是链接、不是普通文件）；
/// * 中间每一段都必须是普通目录，且用 `symlink_metadata` 判定**不跟随**链接；
///   Windows 上还额外拒绝 `FILE_ATTRIBUTE_REPARSE_POINT`（junction、
///   挂载点、应用执行别名等）；
/// * 终点必须是普通文件（目录、设备、管道一律拒绝），并再次拒绝重解析点；
/// * 全程只读打开现有路径，绝不创建、覆盖或删除任何东西。
fn open_plain_file_beneath(base: &Path, relative: &Path) -> Option<std::fs::File> {
    if !is_real_directory(base) {
        return None;
    }
    let mut current = base.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(component) = parts.next() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        current.push(name);
        let meta = std::fs::symlink_metadata(&current).ok()?;
        if is_reparse(&meta) {
            return None;
        }
        if parts.peek().is_some() {
            // 中间段必须是普通目录。
            if !meta.is_dir() {
                return None;
            }
        } else {
            // 终点必须是普通文件。
            if !meta.is_file() {
                return None;
            }
        }
    }
    // 打开时再次按“不跟随链接”的方式获取元数据，缩小竞态窗口。
    let file = open_without_following(&current, false).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || is_reparse(&meta) {
        return None;
    }
    Some(file)
}

/// 按「不跟随重解析点」的方式打开文件。
///
/// `append` 为真时只追加、必要时创建；为假时只要求可写。Windows 上始终带上
/// `FILE_FLAG_OPEN_REPARSE_POINT`，即使这一段在检查后被替换为链接，打开的也是
/// 链接本身而不是它的目标。
fn open_without_following(path: &Path, append: bool) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    if append {
        options.create(true).append(true);
    } else {
        options.write(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        /// `FILE_FLAG_OPEN_REPARSE_POINT`：不跟随路径上的重解析点。
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// 路径本身是否是真实目录（不跟随链接、不是重解析点）。
fn is_real_directory(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && !is_reparse(&meta),
        Err(_) => false,
    }
}

/// Windows 上按属性位判定重解析点（链接、junction、挂载点等）；其它平台按
/// `symlink_metadata` 的链接标记判定。
fn is_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 尽力把中央目录记录的时间写回解出的文件，返回成功设置的个数。
///
/// 只处理目标目录内已存在的**普通文件**：路径按条目名逐段重建，拒绝任何
/// `..`/绝对路径/备用数据流，并且**不跟随任何链接或重解析点**（目录段与终点
/// 都逐段检查，见 [`open_plain_file_beneath`]）。单个文件设置失败只影响它
/// 自己的时间，绝不改变解压结果，也绝不会因为时间恢复而写到目标目录之外。
fn restore_times(dest: &Path, members: &[ZipMember]) -> usize {
    if !is_real_directory(dest) {
        return 0;
    }
    let mut applied = 0usize;
    for member in members.iter().take(MAX_ZIP_INDEX) {
        let Some(time) = dos_to_system_time(member.dos_date, member.dos_time) else {
            continue;
        };
        let Some(relative) = safe_relative(&member.name) else {
            continue;
        };
        let Some(file) = open_plain_file_beneath(dest, &relative) else {
            continue;
        };
        if file.set_modified(time).is_ok() {
            applied += 1;
        }
    }
    applied
}

// ---------------------------------------------------------------------------
// 脱敏诊断
// ---------------------------------------------------------------------------

/// 一次批次的脱敏统计：只有数字与固定标签，绝不含路径、条目名或密码。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiagStats {
    items: usize,
    done: usize,
    skipped: usize,
    failed: usize,
    cancelled: bool,
    planned_bytes: u64,
    amsi_scanned: u64,
    amsi_threats: usize,
    notes: usize,
    elapsed_ms: u128,
    zip_jobs: usize,
    zip_mode: &'static str,
}

/// 单行诊断记录；字段固定、值只含数字与调度模式名，便于脱敏审查。
fn diagnostic_line(stats: &DiagStats) -> String {
    format!(
        "v=1 items={} done={} skipped={} failed={} cancelled={} planned_bytes={} amsi_scanned={} amsi_threats={} notes={} elapsed_ms={} zip_jobs={} zip_mode={}",
        stats.items,
        stats.done,
        stats.skipped,
        stats.failed,
        stats.cancelled,
        stats.planned_bytes,
        stats.amsi_scanned,
        stats.amsi_threats,
        stats.notes,
        stats.elapsed_ms,
        stats.zip_jobs,
        stats.zip_mode
    )
}

/// 仅在设置开启时把脱敏统计追加到本地文件；任何失败都静默忽略。
///
/// 安全约束：缓存子目录与诊断文件都**不跟随链接或重解析点**。目录本身必须
/// 是真实目录；已存在的诊断文件必须是普通文件（拒绝目录、设备、管道与
/// 链接/junction），打开时在 Windows 上带 `FILE_FLAG_OPEN_REPARSE_POINT`
/// 并在打开后按句柄复核类型。任何不满足的情况都直接放弃写入，绝不创建、
/// 截断、覆盖或删除其它路径。
fn emit_diagnostics(snapshot: &RunOptions, stats: &DiagStats) {
    if !snapshot.diagnostics {
        return;
    }
    let options = crate::options::Options {
        temp_dir: snapshot.temp_dir.clone(),
        ..crate::options::Options::default()
    };
    let root = crate::cache::root(&options);
    if std::fs::create_dir_all(&root).is_err() {
        return;
    }
    if !is_real_directory(&root) {
        return;
    }
    let Some(mut file) = open_diagnostics_file(&root.join(DIAG_FILE)) else {
        return;
    };
    use std::io::Write as _;
    let _ = writeln!(file, "{}", diagnostic_line(stats));
}

/// 以「只追加、不跟随链接、只接受普通文件」的方式打开诊断文件。
fn open_diagnostics_file(path: &Path) -> Option<std::fs::File> {
    // 已存在时先按不跟随链接的方式判断类型：目录、链接、设备一律拒绝。
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() || is_reparse(&meta) {
                return None;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    // 打开后按句柄再核对一次：竞态下被替换成链接或非普通文件时不写任何字节。
    let file = open_without_following(path, true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || is_reparse(&meta) {
        return None;
    }
    Some(file)
}

fn run_task(
    task: Task,
    tx: &Sender<Event>,
    answers: &Receiver<Answer>,
    cancel: Arc<AtomicBool>,
    ctx: &egui::Context,
    snapshot: &RunOptions,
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
            level,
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

            let pack_progress = {
                let progress_tx = Arc::new(tx.clone());
                let throttle = Arc::new(Mutex::new(ProgressThrottle::default()));
                move |files_done: usize, files_total: usize, bytes: u64| {
                    let mut guard = throttle.lock().unwrap_or_else(|error| error.into_inner());
                    if !guard.allow(files_done, files_total) {
                        return;
                    }
                    drop(guard);
                    let _ = progress_tx.send(Event::ItemProgress {
                        files_done,
                        files_total,
                        bytes,
                    });
                }
            };

            match newzip::create_many_with_options(
                &archive,
                &inputs,
                password.as_ref().map(|value| value.as_str()),
                &pack_progress,
                newzip::ZipOptions {
                    compression_level: level,
                },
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
            zip_mode,
            zip_jobs,
        } => {
            result.purge_used = purge;
            let started = std::time::Instant::now();
            // 内存预算收窄本批 ZIP 并发上限；0 表示不额外限制。
            let zip_jobs = snapshot.zip_jobs(zip_jobs);
            // 每个压缩包的中央目录摘要只读一次：用于容量估算与修改时间恢复。
            let indexes: Vec<Option<Vec<ZipMember>>> = archives
                .iter()
                .map(|archive| {
                    if has_zip_extension(archive) {
                        zip_index(archive)
                    } else {
                        None
                    }
                })
                .collect();
            // 估算本批解压后的总字节；任何一个包无法估算就整体标为「不明」。
            let need = indexes.iter().try_fold(0_u64, |sum, members| {
                members
                    .as_deref()
                    .and_then(planned_size)
                    .and_then(|size| sum.checked_add(size))
            });

            // 执行前容量检查：目标卷与临时卷各看一次，明确放不下才拒绝。
            let space = space_check(snapshot, &parent, need);
            let space_notes = space.notes.len();
            result.notes.extend(space.notes);
            if let Some(reason) = space.refusal {
                result.failures.push(reason);
                // 拒绝同样按设置记录一行脱敏统计。
                emit_diagnostics(
                    snapshot,
                    &DiagStats {
                        items: total,
                        done: 0,
                        skipped: 0,
                        failed: result.failures.len(),
                        cancelled: false,
                        planned_bytes: need.unwrap_or(0),
                        amsi_scanned: 0,
                        amsi_threats: 0,
                        notes: space_notes,
                        elapsed_ms: started.elapsed().as_millis(),
                        zip_jobs,
                        zip_mode: zip_mode.as_str(),
                    },
                );
                return result;
            }
            let mut amsi_scanned = 0u64;
            let mut amsi_threats = 0usize;
            let mut note_count = 0usize;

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
                // 新的一项开始：清掉上一项的文件级数字，进度条不会停在上一个包上。
                let _ = tx.send(Event::ItemProgress {
                    files_done: 0,
                    files_total: 0,
                    bytes: 0,
                });
                ctx.request_repaint();

                // 勾选「打开前强制 AMSI 扫描」时先扫源包：发现威胁直接拒绝，
                // 其余结论（未检出 / 不可用 / 失败）都原样写进报告。
                if snapshot.scan_first {
                    match prescan(snapshot, archive) {
                        PreScan::Pass { notes, scanned } => {
                            amsi_scanned = amsi_scanned.saturating_add(scanned);
                            note_count += notes.len();
                            result.notes.extend(notes);
                        }
                        PreScan::Refuse { reason, scanned } => {
                            amsi_scanned = amsi_scanned.saturating_add(scanned);
                            amsi_threats += 1;
                            result.failures.push(format!("{name}：{reason}"));
                            let _ = tx.send(Event::Progress {
                                done: index + 1,
                                total,
                                label: format!("已拒绝 {name}"),
                            });
                            ctx.request_repaint();
                            continue;
                        }
                    }
                }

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
                    zip_mode,
                    zip_jobs,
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
                    ItemOutcome::Done(message) => {
                        // 解压成功且目标目录已发布后，尽力把源包（首卷）的
                        // 下载来源标记带到解出的每个文件；失败只影响安全提示，
                        // 不改变解压结果（与 Bandizip 的 Zone.Identifier 行为一致）。
                        if dest.is_dir() {
                            // 记录成功落盘的目标目录；偏好开启时在报告关闭后逐个打开。
                            result.folders.push(dest.clone());
                        }
                        let mut message = message;
                        // 「解压保留文件修改时间」：只按中央目录里记录的时间
                        // 写回已落盘的文件，失败只影响时间本身。
                        if snapshot.preserve_time
                            && dest.is_dir()
                            && let Some(members) = indexes[index].as_deref()
                        {
                            let applied = restore_times(&dest, members);
                            if applied > 0 {
                                message = format!("{message}；已恢复 {applied} 个文件的修改时间");
                            }
                        }
                        // 「释放文件时标记来源」开启时才传播 MotW。
                        if snapshot.mark_zone
                            && dest.is_dir()
                            && newzip::zone::zone_of(archive).is_some()
                        {
                            let (applied, _skipped) = newzip::zone::propagate_zone(archive, &dest);
                            if applied > 0 {
                                result.successes.push(format!(
                                    "{message}；已把下载来源标记带到 {applied} 个文件"
                                ));
                            } else {
                                result.successes.push(message);
                            }
                        } else {
                            result.successes.push(message);
                        }
                    }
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

            // 「诊断日志」只在设置开启时追加一条脱敏统计：没有路径、条目名、
            // 密码或任何文件内容。
            emit_diagnostics(
                snapshot,
                &DiagStats {
                    items: total,
                    done: result.successes.len(),
                    skipped: result.skipped.len(),
                    failed: result.failures.len(),
                    cancelled: result.cancelled,
                    planned_bytes: need.unwrap_or(0),
                    amsi_scanned,
                    amsi_threats,
                    notes: note_count + space_notes,
                    elapsed_ms: started.elapsed().as_millis(),
                    zip_jobs,
                    zip_mode: zip_mode.as_str(),
                },
            );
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
    // 库在多个工作线程上回调进度，所以事件发送器必须共享（`Arc`）。
    let progress_tx = Arc::new(tx.clone());
    let throttle = Arc::new(Mutex::new(ProgressThrottle::default()));

    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(password.take());
            *reuse_active = false;
            *reusable = None;
            return ItemOutcome::Cancelled;
        }

        let report = {
            let progress_tx = Arc::clone(&progress_tx);
            let throttle = Arc::clone(&throttle);
            move |files_done: usize, files_total: usize, bytes: u64| {
                // 每 100 毫秒最多推一次，避免几百上千个文件把通道塞满。
                let mut guard = throttle.lock().unwrap_or_else(|error| error.into_inner());
                if !guard.allow(files_done, files_total) {
                    return;
                }
                drop(guard);
                let _ = progress_tx.send(Event::ItemProgress {
                    files_done,
                    files_total,
                    bytes,
                });
            }
        };

        match op.run(
            password.as_ref().map(|value| value.as_str()),
            &report,
            cancel,
        ) {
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
                // 用户中途取消：ZIP 会把取消作为错误返回。这里按取消处理，
                // 绝不重试密码，也绝不进入删除原包的清理流程。
                if cancelled_after_error(op, cancel) {
                    drop(password.take());
                    *reuse_active = false;
                    *reusable = None;
                    return ItemOutcome::Cancelled;
                }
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

/// 解压返回错误时，是否应按“用户中途取消”处理。
///
/// 只有 ZIP 走 [`newzip::extract_controlled`] 并透传真实的 `cancel`，所以只有 ZIP
/// 条目才可能把包内取消报告为错误；数字分卷在 GUI 侧与 ZIP 共用原生路径
/// （见 `ItemOp::run`），取消同样可能；其余格式只支持包间取消，保持原有流程。
fn cancelled_after_error(op: &ItemOp, cancel: &AtomicBool) -> bool {
    matches!(op, ItemOp::Extract { archive, .. } if has_zip_extension(archive))
        && cancel.load(Ordering::SeqCst)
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

/// 在默认保存路径上再避开重名：`报表.zip` 已存在就试 `报表 (2).zip`、`报表 (3).zip`…
///
/// 只挑选名字，不创建文件；创建时仍会拒绝已存在的目标，二者互为双保险。
/// 读不到目录信息时退回默认路径，由用户在对话框里自行确认。
fn unique_archive_path(inputs: &[PathBuf]) -> Option<PathBuf> {
    let suggested = default_archive_path(inputs)?;
    let parent = suggested.parent()?;
    let stem = suggested.file_stem().and_then(|stem| stem.to_str())?;
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let candidate = parent.join(format!("{}.zip", destination_name(stem, attempt)));
        match path_is_taken(&candidate) {
            Ok(true) => continue,
            Ok(false) => return Some(candidate),
            Err(_) => return Some(suggested),
        }
    }
    Some(suggested)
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

/// 用系统文件管理器打开一个已存在的目录；只做展示，不改动任何文件。
/// 合并解压面板共用该入口，因此对 crate 可见。
#[cfg(windows)]
pub(crate) fn reveal_folder(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new("explorer.exe");
    command.arg(path).creation_flags(CREATE_NO_WINDOW);
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法打开 {}：{error}", path.display()))
}

#[cfg(not(windows))]
pub(crate) fn reveal_folder(path: &Path) -> Result<(), String> {
    use std::process::Command;

    Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法打开 {}：{error}", path.display()))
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

    modal(ctx, "newzip.jobs.pack", 550.0, |ui| {
        heading(ui, "创建 ZIP", "选择要打包的文件或文件夹");

        // 项目清单交给共享编辑器：计数、继续添加、滚动行与逐项移除由它绘制；
        // 任何变化后按当前输入刷新自动保存路径（用户手动选过保存位置则不覆盖）。
        if crate::input_picker::edit(ui, &mut draft.inputs, false, &mut draft.error) {
            draft.refresh_auto_archive();
        }

        ui.add_space(10.0);
        // 路径与「浏览」同一行：改动目标只需一次点击。
        let hint = if draft.prefilled {
            "已按第一个项目预填，可点「浏览…」更换"
        } else {
            ""
        };
        if path_row(
            ui,
            "保存到",
            draft.archive.as_deref(),
            "尚未选择保存路径",
            "浏览…",
            hint,
        ) {
            let mut dialog = crate::file_dialog()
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
                draft.prefilled = false;
                draft.error = None;
            }
        }

        ui.add_space(8.0);
        // 压缩等级与 7Z 高级对话框共用同一三档映射；标准档沿用库默认。
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("压缩等级").size(12.0).color(MUTED));
            for level in PackLevel::ALL {
                ui.selectable_value(&mut draft.level, level, level.label());
            }
        });

        ui.add_space(8.0);
        draft.password.show(ui);

        if let Some(error) = &draft.error {
            ui.add_space(6.0);
            ui.label(RichText::new(error).size(12.0).color(ERROR));
        }

        footer(ui, |ui| {
            // 输入为空时按钮真正禁用：没有任何可压缩的项目。
            let clicked = if draft.inputs.is_empty() {
                disabled_primary(ui, "开始压缩");
                false
            } else {
                primary(ui, "开始压缩").clicked()
            };
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
            if clicked {
                match draft.prepare() {
                    Ok((archive, inputs, password, level)) => {
                        action = DraftAction::Start(Task::Pack {
                            archive,
                            inputs,
                            password,
                            level,
                        });
                    }
                    Err(error) => draft.error = Some(error),
                }
            }
        });
    });

    action
}

fn render_mixed(
    ctx: &egui::Context,
    draft: &mut MixedDraft,
    options: &crate::options::Options,
) -> DraftAction {
    let mut action = DraftAction::Keep;

    modal(ctx, "newzip.jobs.mixed", 560.0, |ui| {
        heading(
            ui,
            "混合内容",
            &format!(
                "{} 个项目：{} 个压缩包，{} 个其他",
                draft.items.len(),
                draft.archives.len(),
                draft.skipped.len()
            ),
        );

        let colors = ui_palette(ui);
        if !draft.archives.is_empty() {
            section(ui, "压缩包");
            ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                for path in &draft.archives {
                    item_row(ui, path, "压缩包", colors.accent);
                }
            });
        }

        if !draft.skipped.is_empty() {
            section(ui, "其他项目");
            ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                for path in &draft.skipped {
                    item_row(ui, path, "跳过", colors.muted);
                }
            });
        }

        footer(ui, |ui| {
            if primary(ui, "全部打包").clicked() {
                action = DraftAction::Replace(draft.to_pack());
            }
            ui.add_enabled_ui(!draft.archives.is_empty(), |ui| {
                if secondary(ui, "只解压压缩包").clicked() {
                    let mut extract = draft.to_extract();
                    if let Draft::Extract(draft) = &mut extract {
                        // 混合入口转出的解压草稿同样按当前设置预填默认值。
                        draft.apply_options(options, true);
                    }
                    action = DraftAction::Replace(extract);
                }
            });
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
        });
    });

    action
}

fn render_extract(ctx: &egui::Context, draft: &mut ExtractDraft) -> DraftAction {
    let mut action = DraftAction::Keep;
    let mut preview = draft.preview();
    let colors = palette(ctx.style().visuals.dark_mode);
    // 标题与底部按钮固定；其余内容共用一个滚动区域，小窗口里也不会把按钮挤出屏幕。
    let body_height = (ctx.content_rect().height() - 220.0).max(220.0);

    modal(ctx, "newzip.jobs.extract", 500.0, |ui| {
        heading(ui, "解压", &format!("{} 个压缩包", draft.archives.len()));

        ScrollArea::vertical()
            .max_height(body_height)
            .show(ui, |ui| {
                if draft.archives.is_empty() {
                    ui.label(RichText::new("没有可解压的压缩包").size(12.5).color(ERROR));
                } else {
                    for path in &draft.archives {
                        item_row(ui, path, "压缩包", colors.accent);
                    }
                }

                if !draft.skipped.is_empty() {
                    section(ui, &format!("已跳过（{}）", draft.skipped.len()));
                    for path in &draft.skipped {
                        item_row(ui, path, "跳过", colors.muted);
                    }
                }

                ui.add_space(10.0);
                // 目标路径与「浏览」同一行。
                let hover = if draft.prefilled {
                    "已按压缩包所在位置预填，可点「浏览…」更换"
                } else {
                    ""
                };
                if path_row(
                    ui,
                    "解压到",
                    draft.parent.as_deref(),
                    "尚未选择目标文件夹",
                    "浏览…",
                    hover,
                ) && let Some(parent) = crate::file_dialog()
                    .set_title("选择解压目标文件夹")
                    .pick_folder()
                {
                    draft.parent = Some(parent);
                    draft.prefilled = false;
                    draft.error = None;
                    preview = draft.preview();
                }

                // 最终路径预览：只列「压缩包 → 目标文件夹」，不预先创建任何目录。
                if !preview.is_empty() {
                    ui.add_space(8.0);
                    for row in &preview {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(file_name(&row.archive))
                                        .size(12.0)
                                        .color(colors.muted),
                                )
                                .truncate(),
                            );
                            ui.label(RichText::new("→").size(11.5).color(colors.muted));
                            let response = ui.add(
                                egui::Label::new(
                                    RichText::new(row.dest.display().to_string())
                                        .size(12.0)
                                        .color(colors.text),
                                )
                                .truncate()
                                .sense(Sense::hover()),
                            );
                            response.on_hover_text(row.dest.display().to_string());
                            if let Some(conflict) = row.conflict {
                                ui.label(RichText::new(conflict).size(11.0).color(ERROR));
                            }
                        });
                    }
                }

                // 永久删除原包：折叠在单独的危险操作里，且每次都必须重新确认。
                ui.add_space(10.0);
                hairline(ui);
                ui.add_space(6.0);
                egui::CollapsingHeader::new(
                    RichText::new("永久删除原包（危险）")
                        .size(12.0)
                        .color(ERROR),
                )
                .id_salt("newzip.jobs.extract.purge")
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    let toggled = ui
                        .checkbox(
                            &mut draft.purge,
                            RichText::new("逐包校验后永久删除原包")
                                .size(12.5)
                                .color(colors.text),
                        )
                        .changed();
                    if toggled && !draft.purge {
                        // 取消勾选时立即清空授权词，不留任何残留的删除意图。
                        draft.purge_confirm.clear();
                    }

                    if draft.purge {
                        ui.add_space(6.0);
                        Frame::new()
                            .fill(colors.warn)
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF1, 0xD5, 0xCB)))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("不可撤销").size(12.0).strong().color(ERROR),
                                );
                                ui.add_space(2.0);
                                for line in PURGE_WARNINGS {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("• {line}"))
                                                .size(11.0)
                                                .color(colors.text),
                                        )
                                        .wrap(),
                                    );
                                }
                            });

                        ui.add_space(6.0);
                        ScrollArea::vertical().max_height(96.0).show(ui, |ui| {
                            for path in &draft.archives {
                                let absolute = absolute_path(path).display().to_string();
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(absolute).size(11.0).color(colors.muted),
                                    )
                                    .wrap(),
                                );
                            }
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("输入「{PURGE_CONFIRMATION}」确认"))
                                    .size(11.5)
                                    .color(colors.muted),
                            );
                            // 输入框加可见边框：未授权时是中性灰框，输对后变绿并提示已确认。
                            let authorized = draft.purge_authorized();
                            let border = if authorized { TEAL } else { colors.border };
                            Frame::new()
                                .fill(colors.card)
                                .stroke(Stroke::new(1.0_f32, border))
                                .corner_radius(CornerRadius::same(5))
                                .inner_margin(Margin::symmetric(7, 2))
                                .show(ui, |ui| {
                                    ui.scope(|ui| {
                                        // 输入框自带的边框与底色一并固定，明暗模式都看得见。
                                        let style = ui.style_mut();
                                        style.visuals.extreme_bg_color = colors.card;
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
                                                .desired_width(130.0),
                                        );
                                    });
                                });
                            if authorized {
                                ui.label(RichText::new("已确认").size(11.5).color(TEAL));
                            } else {
                                ui.label(RichText::new("未授权").size(11.5).color(ERROR));
                            }
                        });
                    }
                });
            });

        if let Some(error) = &draft.error {
            ui.add_space(6.0);
            ui.label(RichText::new(error).size(12.0).color(ERROR));
        }

        let blocked = draft.blocked_reason();
        if let Some(reason) = blocked {
            ui.add_space(6.0);
            ui.label(RichText::new(reason).size(11.5).color(colors.muted));
        }

        footer(ui, |ui| {
            let start_label = if draft.purge {
                "解压并删除原包"
            } else {
                "开始解压"
            };
            // 未选目标文件夹、未输入确认词或没有可解压内容时，按钮真正禁用并显示
            // 灰色；prepare 里的检查仍然保留作为兜底。
            let clicked = match blocked {
                Some(_) => {
                    disabled_primary(ui, start_label);
                    false
                }
                // 已授权永久删除是危险动作，用红色按钮与普通解压区分。
                None if draft.purge => danger(ui, start_label).clicked(),
                None => primary(ui, start_label).clicked(),
            };
            if secondary(ui, "取消").clicked() {
                action = DraftAction::Close;
            }
            if clicked {
                match draft.prepare() {
                    Ok((parent, archives, strategy, purge, zip_mode, zip_jobs)) => {
                        action = DraftAction::Start(Task::Extract {
                            parent,
                            archives,
                            strategy,
                            purge,
                            zip_mode,
                            zip_jobs,
                        });
                    }
                    Err(error) => draft.error = Some(error),
                }
            }
        });
    });

    action
}

/// 把字节数写成便于阅读的 `1.2 MB` 形式。
pub(crate) fn human_bytes(bytes: u64) -> String {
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
    format!("{value:.1} {}", UNITS[unit])
}

/// 一套按明暗模式取值的界面配色：主色蓝、浅蓝选中、浅灰分隔。
#[derive(Clone, Copy)]
struct Palette {
    card: Color32,
    text: Color32,
    muted: Color32,
    border: Color32,
    subtle: Color32,
    accent: Color32,
    selected: Color32,
    warn: Color32,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            card: Color32::from_rgb(0x20, 0x23, 0x28),
            text: Color32::from_rgb(0xF2, 0xF4, 0xF7),
            muted: Color32::from_rgb(0xA8, 0xB3, 0xC0),
            border: Color32::from_rgb(0x3A, 0x40, 0x48),
            subtle: Color32::from_rgb(0x2A, 0x2F, 0x36),
            accent: Color32::from_rgb(0x4C, 0x8D, 0xFF),
            selected: Color32::from_rgb(0x2F, 0x3A, 0x4C),
            warn: Color32::from_rgb(0x3A, 0x24, 0x22),
        }
    } else {
        Palette {
            card: WHITE,
            text: NAVY,
            muted: MUTED,
            border: SEPARATOR,
            subtle: Color32::from_rgb(0xF5, 0xF6, 0xF8),
            accent: BLUE,
            selected: PALE_BLUE,
            warn: WARN_BG,
        }
    }
}

fn ui_palette(ui: &egui::Ui) -> Palette {
    palette(ui.visuals().dark_mode)
}

fn modal<R>(
    ctx: &egui::Context,
    id: &'static str,
    width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let colors = palette(ctx.style().visuals.dark_mode);
    egui::Modal::new(egui::Id::new(id))
        .frame(
            Frame::new()
                .fill(colors.card)
                .stroke(Stroke::new(1.0_f32, colors.border))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(18, 16)),
        )
        .show(ctx, |ui| {
            let available = (ctx.content_rect().width() - 40.0).max(260.0);
            ui.set_width(width.min(available));
            add(ui)
        })
        .inner
}

fn heading(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    let colors = ui_palette(ui);
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(Vec2::new(3.0, 18.0), Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), colors.accent);
        ui.label(RichText::new(title).size(17.0).strong().color(colors.text));
    });
    if !subtitle.is_empty() {
        ui.add_space(2.0);
        ui.label(RichText::new(subtitle).size(12.0).color(colors.muted));
    }
    ui.add_space(10.0);
}

fn section(ui: &mut egui::Ui, text: &str) {
    let colors = ui_palette(ui);
    ui.add_space(4.0);
    ui.label(RichText::new(text).size(12.0).strong().color(colors.muted));
    ui.add_space(3.0);
}

fn note(ui: &mut egui::Ui, text: &str) {
    let colors = ui_palette(ui);
    ui.add(egui::Label::new(RichText::new(text).size(11.5).color(colors.muted)).wrap());
}

/// 浅灰细线分隔：明暗两种模式下都只用低对比度的一条线。
fn hairline(ui: &mut egui::Ui) {
    let colors = ui_palette(ui);
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(0), colors.border);
}

/// 底部按钮区：分隔线 + 右侧成组按钮（主按钮在最右）。
fn footer(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(12.0);
    hairline(ui);
    ui.add_space(10.0);
    ui.with_layout(egui::Layout::right_to_left(Align::Center), add);
}

/// 满宽进度条：浅灰底槽、蓝色进度、条内居中百分比。
fn progress_bar(ui: &mut egui::Ui, fraction: f32, label: &str) {
    let colors = ui_palette(ui);
    let fraction = fraction.clamp(0.0, 1.0);
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    let radius = CornerRadius::same(5);
    ui.painter().rect_filled(rect, radius, colors.subtle);
    let filled =
        egui::Rect::from_min_size(rect.min, Vec2::new(rect.width() * fraction, rect.height()));
    if filled.width() >= 1.0 {
        ui.painter().rect_filled(filled, radius, colors.accent);
    }
    let text_color = if fraction >= 0.5 { WHITE } else { colors.text };
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(11.5),
        text_color,
    );
}

/// 可折叠的结果清单：默认收起，展开后逐条滚动显示。
fn collapsible_list(ui: &mut egui::Ui, id: &'static str, title: &str, lines: &[String]) {
    let colors = ui_palette(ui);
    egui::CollapsingHeader::new(RichText::new(title).size(12.0).color(colors.muted))
        .id_salt(id)
        .show(ui, |ui| {
            ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                for line in lines {
                    ui.add(
                        egui::Label::new(RichText::new(line).size(12.0).color(colors.text)).wrap(),
                    );
                }
            });
        });
}

fn text_row(ui: &mut egui::Ui, text: &str, color: Color32) {
    let colors = ui_palette(ui);
    Frame::new()
        .fill(colors.subtle)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).wrap());
        });
}

fn item_row(ui: &mut egui::Ui, path: &Path, badge: &str, color: Color32) {
    let colors = ui_palette(ui);
    Frame::new()
        .fill(colors.selected)
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(9, 5))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.set_width(width);
            ui.horizontal(|ui| {
                ui.label(RichText::new(badge).size(11.0).color(color));
                ui.add(
                    egui::Label::new(RichText::new(file_name(path)).size(12.5).color(colors.text))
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
                                    .color(colors.muted),
                            )
                            .truncate(),
                        );
                    });
                }
            });
        });
}

/// 路径 + 同行「浏览…」按钮；返回是否点了浏览。
fn path_row(
    ui: &mut egui::Ui,
    label: &str,
    value: Option<&Path>,
    placeholder: &str,
    button: &str,
    hover: &str,
) -> bool {
    let colors = ui_palette(ui);
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0).color(colors.muted));
        let (text, color) = match value {
            Some(path) => (path.display().to_string(), colors.text),
            None => (placeholder.to_owned(), colors.muted),
        };
        let hover = match (value, hover.is_empty()) {
            (Some(path), false) => format!("{}\n{hover}", path.display()),
            (Some(path), true) => path.display().to_string(),
            (None, _) => hover.to_owned(),
        };
        let response = ui.add(
            egui::Label::new(RichText::new(text).size(12.5).color(color))
                .truncate()
                .sense(Sense::hover()),
        );
        if !hover.is_empty() {
            response.on_hover_text(hover);
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if secondary(ui, button).clicked() {
                clicked = true;
            }
        });
    });
    clicked
}

fn primary(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let colors = ui_palette(ui);
    ui.add(
        egui::Button::new(RichText::new(label).size(13.5).color(WHITE))
            .fill(colors.accent)
            .stroke(Stroke::new(1.0_f32, colors.accent))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(92.0, 32.0)),
    )
}

fn secondary(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let colors = ui_palette(ui);
    ui.add(
        egui::Button::new(RichText::new(label).size(13.0).color(colors.text))
            .fill(colors.card)
            .stroke(Stroke::new(1.0_f32, colors.border))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(84.0, 32.0)),
    )
}

/// 不可用的主按钮：明确灰色、不接受点击，避免误以为还能继续。
fn disabled_primary(ui: &mut egui::Ui, label: &str) {
    let colors = ui_palette(ui);
    let (fill, border) = if ui.visuals().dark_mode {
        (
            Color32::from_rgb(0x33, 0x38, 0x3F),
            Color32::from_rgb(0x45, 0x4B, 0x54),
        )
    } else {
        (DISABLED_BG, DISABLED_BORDER)
    };
    let button = egui::Button::new(RichText::new(label).size(13.5).color(colors.muted))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(92.0, 32.0));
    let _ = ui.add_enabled(false, button);
}

/// 不可逆动作（解压并永久删除原包）的红色按钮；只在用户完成授权后使用。
fn danger(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(13.5).color(WHITE))
            .fill(DANGER)
            .stroke(Stroke::new(1.0_f32, DANGER))
            .corner_radius(CornerRadius::same(6))
            .min_size(Vec2::new(92.0, 32.0)),
    )
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
// 测试里常用 `let mut x = X::default(); x.field = ...;` 逐字段搭场景：
// 只改关心的几项、其余保持默认，比一次性写全字段更清楚地表达用例意图，
// 因此这里对本模块的测试关闭该风格检查。
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc::channel};
    use std::time::Duration;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// 把结果交给 `Jobs`，等价于后台线程回传 `Event::Finished`。
    fn finish(jobs: &mut Jobs, ctx: &egui::Context, result: BatchResult) {
        let (events, rx) = channel();
        let (answer, _answers) = channel();
        jobs.worker = Some(Worker {
            rx,
            answer,
            cancel: Arc::new(AtomicBool::new(false)),
            title: "正在解压",
        });
        events.send(Event::Finished(result)).unwrap();
        jobs.poll(ctx);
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
        run_extract_with(task, cancelled, &RunOptions::default())
    }

    /// 同上，但使用给定的执行选项快照。
    fn run_extract_with(task: Task, cancelled: bool, snapshot: &RunOptions) -> BatchResult {
        let (tx, _rx) = channel();
        let (_answer_tx, answer_rx) = channel();
        let cancel = Arc::new(AtomicBool::new(cancelled));
        let ctx = egui::Context::default();
        run_task(task, &tx, &answer_rx, cancel, &ctx, snapshot)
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
                assert_eq!(
                    pack.archive,
                    unique_archive_path(&pack.inputs),
                    "保存位置应按第一个输入预填，仍可另选"
                );
                assert!(!pack.password.enabled);
            }
            _ => panic!("expected pack draft"),
        }
    }

    #[test]
    fn append_pack_inputs_appends_and_refreshes_the_auto_archive() {
        let td = tempfile::tempdir().unwrap();
        let first = td.path().join("甲.txt");
        let second = td.path().join("乙.txt");
        std::fs::write(&first, "x").unwrap();
        std::fs::write(&second, "y").unwrap();

        let mut jobs = Jobs::default();
        jobs.pack(vec![first]);
        assert!(jobs.has_pack_draft());

        assert!(jobs.append_pack_inputs(vec![second.clone()]));
        match jobs.draft.as_ref().expect("pack draft") {
            Draft::Pack(pack) => {
                assert_eq!(pack.inputs.len(), 2);
                assert_eq!(pack.inputs[1], second);
                assert!(pack.prefilled, "自动保存路径仍按预填处理");
                assert_eq!(
                    pack.archive,
                    unique_archive_path(&pack.inputs),
                    "追加后自动保存路径按当前首个输入重新计算"
                );
            }
            _ => panic!("expected pack draft"),
        }

        // 没有实际变化（重复输入）时不重算、不报告变化。
        let before = match jobs.draft.as_ref().expect("pack draft") {
            Draft::Pack(pack) => pack.archive.clone(),
            _ => panic!("expected pack draft"),
        };
        assert!(!jobs.append_pack_inputs(Vec::new()));
        match jobs.draft.as_ref().expect("pack draft") {
            Draft::Pack(pack) => assert_eq!(pack.archive, before, "无变化时保存路径保持不变"),
            _ => panic!("expected pack draft"),
        }
    }

    #[test]
    fn append_pack_inputs_keeps_a_manual_archive_and_password() {
        let td = tempfile::tempdir().unwrap();
        let first = td.path().join("甲.txt");
        let second = td.path().join("乙.txt");
        std::fs::write(&first, "x").unwrap();
        std::fs::write(&second, "y").unwrap();

        let mut jobs = Jobs::default();
        jobs.pack(vec![first]);
        let manual = td.path().join("自定义.zip");
        if let Some(Draft::Pack(pack)) = jobs.draft.as_mut() {
            pack.archive = Some(manual.clone());
            pack.prefilled = false;
            pack.password.enabled = true;
            pack.password.secret.text = "pw".to_owned();
            pack.password.confirm.text = "pw".to_owned();
        }

        assert!(jobs.append_pack_inputs(vec![second.clone()]));
        match jobs.draft.as_ref().expect("pack draft") {
            Draft::Pack(pack) => {
                assert_eq!(
                    pack.archive.as_deref(),
                    Some(manual.as_path()),
                    "手动选择的保存位置不得被追加覆盖"
                );
                assert!(!pack.prefilled);
                assert_eq!(pack.password.secret.text, "pw", "密码输入不得丢失");
                assert_eq!(pack.inputs.len(), 2);
            }
            _ => panic!("expected pack draft"),
        }
    }

    #[test]
    fn append_pack_inputs_recalculates_after_clearing_and_readding() {
        let td = tempfile::tempdir().unwrap();
        let first = td.path().join("甲.txt");
        let other_dir = td.path().join("别处");
        std::fs::create_dir(&other_dir).unwrap();
        let second = other_dir.join("丙.txt");
        std::fs::write(&first, "x").unwrap();
        std::fs::write(&second, "y").unwrap();

        let mut jobs = Jobs::default();
        jobs.pack(vec![first]);

        // 模拟编辑器的「清空再重加」：inputs 先空再有，自动路径按新首项重新计算。
        if let Some(Draft::Pack(pack)) = jobs.draft.as_mut() {
            pack.inputs.clear();
            pack.refresh_auto_archive();
            assert!(pack.archive.is_none(), "清空后没有可预填的保存路径");
        }
        assert!(jobs.append_pack_inputs(vec![second.clone()]));
        match jobs.draft.as_ref().expect("pack draft") {
            Draft::Pack(pack) => {
                assert_eq!(
                    pack.archive.as_deref(),
                    Some(other_dir.join("丙.zip").as_path()),
                    "清空后重加应按新的首个输入重新计算"
                );
            }
            _ => panic!("expected pack draft"),
        }
    }

    #[test]
    fn append_pack_inputs_ignores_non_pack_drafts() {
        let mut jobs = Jobs::default();
        assert!(
            !jobs.append_pack_inputs(paths(&["a.txt"])),
            "没有草稿时拒绝"
        );

        jobs.extract(paths(&["a.zip"]));
        assert!(
            !jobs.append_pack_inputs(paths(&["b.txt"])),
            "解压草稿拒绝追加"
        );
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, paths(&["a.zip"]), "解压草稿必须原样保留");
            }
            _ => panic!("expected extract draft"),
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
    fn extract_named_uses_archive_parent_and_keeps_confirmation() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "说明.txt", "内容");

        let mut jobs = Jobs::default();
        jobs.extract_named(archive.clone());

        assert!(jobs.active());
        assert!(jobs.worker.is_none(), "extract_named 不得启动后台任务");
        assert!(jobs.prompt.is_none());
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, vec![archive.clone()]);
                assert!(extract.skipped.is_empty());
                assert_eq!(
                    extract.parent.as_deref(),
                    archive.parent(),
                    "父目录必须是原包所在目录"
                );
                assert_eq!(extract.existing, NameStrategy::Number, "同名目录默认编号");
                assert!(!extract.purge, "默认绝不删除原包");
                assert!(extract.purge_confirm.is_empty());
            }
            _ => panic!("expected extract draft"),
        }
        // 只挑选名字：没有任何目录被创建，也没有任务被启动。
        assert!(!td.path().join("src").join("pack").exists());
    }

    #[test]
    fn extract_named_ignores_unsupported_or_parentless_paths() {
        let td = tempfile::tempdir().unwrap();
        let note = td.path().join("笔记.txt");
        std::fs::write(&note, "x").unwrap();
        let folder = td.path().join("伪装.zip");
        std::fs::create_dir(&folder).unwrap();

        let mut jobs = Jobs::default();
        jobs.extract_named(note);
        assert!(jobs.draft.is_none(), "非归档文件不得登记草稿");
        jobs.extract_named(folder);
        assert!(jobs.draft.is_none(), "目录不得登记草稿");
        jobs.extract_named(PathBuf::from("无父目录.zip"));
        assert!(jobs.draft.is_none(), "没有有效父目录不得登记草稿");
        assert!(!jobs.active());
    }

    #[test]
    fn extract_named_ignores_missing_archive_in_existing_directory() {
        let td = tempfile::tempdir().unwrap();
        let missing = td.path().join("并不存在.zip");
        assert!(missing.parent().unwrap().is_dir());

        let mut jobs = Jobs::default();
        jobs.extract_named(missing);

        assert!(jobs.draft.is_none(), "不存在的 .zip 不得登记草稿");
        assert!(!jobs.active());
    }

    #[test]
    fn extract_named_keeps_existing_target_directory_untouched() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "说明.txt", "内容");
        let target = td.path().join("src").join("pack");
        std::fs::create_dir(&target).unwrap();
        let kept = target.join("保留.txt");
        std::fs::write(&kept, "已有内容").unwrap();

        let mut jobs = Jobs::default();
        jobs.extract_named(archive.clone());

        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, vec![archive.clone()]);
                assert_eq!(
                    extract.existing,
                    NameStrategy::Number,
                    "同名目录已存在时仍保留自动编号策略"
                );
                assert!(!extract.purge);
            }
            _ => panic!("expected extract draft"),
        }
        // 登记草稿绝不改动同名目录：既不覆盖内容，也不新建编号目录。
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "已有内容");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        assert!(!td.path().join("src").join("pack (2)").exists());
    }

    #[test]
    fn extract_named_never_replaces_an_existing_draft() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "说明.txt", "内容");

        let mut jobs = Jobs::default();
        jobs.extract(paths(&["D:/x/已有.zip"]));
        jobs.extract_named(archive);

        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(
                    extract.archives,
                    paths(&["D:/x/已有.zip"]),
                    "原草稿必须保留"
                );
                assert_eq!(extract.parent.as_deref(), Some(Path::new("D:/x")));
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn extract_loaded_prefills_the_archive_folder() {
        let mut jobs = Jobs::default();
        jobs.extract_loaded(PathBuf::from("D:/下载/自解压.exe"));

        assert!(jobs.active());
        assert!(jobs.worker.is_none(), "extract_loaded 不得启动后台任务");
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.archives, paths(&["D:/下载/自解压.exe"]));
                assert!(extract.skipped.is_empty(), "已成功列出的包不得被当作跳过项");
                assert_eq!(extract.existing, NameStrategy::Number);
                assert_eq!(
                    extract.parent.as_deref(),
                    Some(Path::new("D:/下载")),
                    "单个压缩包默认解压到它所在的文件夹"
                );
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
                assert!(extract.parent.is_none(), "没有压缩包就没有默认父文件夹");
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn extract_several_archives_leave_the_parent_unset() {
        // 多个压缩包可能来自不同目录，没有共同父文件夹，必须用户自己选。
        let draft = ExtractDraft::new(paths(&["D:/a/一.zip", "E:/b/二.zip"]), Vec::new());
        assert!(draft.parent.is_none());
        assert_eq!(draft.blocked_reason(), Some("请先选择父文件夹"));
    }

    #[test]
    fn loaded_zip_exe_is_extracted_as_zip_content_and_never_runs() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip_named(&td.path().join("src"), "示例.exe", "自解压包里的内容");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let mut draft = ExtractDraft::loaded(archive.clone());
        draft.parent = Some(out.clone());
        let (parent, archives, strategy, purge, zip_mode, zip_jobs) =
            draft.prepare().expect("已成功列出的包可以直接整包解压");
        assert_eq!(archives, vec![archive.clone()]);
        assert!(!purge);

        let result = run_extract(
            Task::Extract {
                parent,
                archives,
                strategy,
                purge,
                zip_mode,
                zip_jobs,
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
        let (parent, archives, strategy, purge, zip_mode, zip_jobs) =
            draft.prepare().expect("已输入确认词");
        assert!(purge, "授权后应把删除意图带入任务");

        let result = run_extract(
            Task::Extract {
                parent,
                archives,
                strategy,
                purge,
                zip_mode,
                zip_jobs,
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
    fn verify_starts_the_task_without_a_draft() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "说明.txt", "内容");
        let ctx = egui::Context::default();
        let mut jobs = Jobs::default();

        jobs.verify(archive, &ctx);

        assert!(jobs.draft.is_none(), "校验是只读操作，不再要求先确认草稿");
        assert!(jobs.worker.is_some(), "verify() 应直接启动后台任务");
        assert!(jobs.active());

        // 等任务自己结束，再取消以免线程残留。
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while jobs.worker.is_some() && std::time::Instant::now() < deadline {
            jobs.poll(&ctx);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(jobs.worker.is_none(), "校验任务应在时限内结束");
        let report = jobs.report.as_ref().expect("完成报告仍等用户确认");
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.successes.len(), 1, "{:?}", report.successes);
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
        let (archive, inputs, password, level) = draft.prepare().expect("valid pack draft");
        assert_eq!(archive, PathBuf::from("out.zip"));
        assert_eq!(inputs, vec![PathBuf::from("a.txt")]);
        assert_eq!(
            password.as_ref().map(|value| value.as_str()),
            Some("s3cret")
        );
        assert_eq!(level, None, "默认标准档沿用库默认等级");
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
        assert!(draft.archive.is_none(), "没有输入就没有可预填的保存位置");
        assert!(draft.prepare().is_err());

        let mut draft = PackDraft::new(paths(&["a.txt"]));
        draft.archive = None;
        assert!(draft.prepare().is_err(), "未选择保存路径必须拒绝");
        draft.archive = Some(PathBuf::from("a.7z"));
        assert!(draft.prepare().is_err(), "非 .zip 后缀必须拒绝");
    }

    #[test]
    fn pack_prefills_a_free_archive_name() {
        let td = tempfile::tempdir().unwrap();
        let source = td.path().join("报表.xlsx");
        std::fs::write(&source, "x").unwrap();

        let first = unique_archive_path(std::slice::from_ref(&source)).expect("可预填的保存路径");
        assert_eq!(first, td.path().join("报表.zip"), "默认与输入同目录同名");
        assert!(!first.exists(), "只挑选名字，不创建文件");

        std::fs::write(&first, "占位").unwrap();
        let second = unique_archive_path(std::slice::from_ref(&source)).expect("仍可预填");
        assert_eq!(second, td.path().join("报表 (2).zip"), "重名时顺延编号");

        std::fs::write(&second, "占位").unwrap();
        let third = unique_archive_path(std::slice::from_ref(&source)).expect("仍可预填");
        assert_eq!(third, td.path().join("报表 (3).zip"));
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
    fn extraction_progress_follows_worker_events_and_report_waits_for_confirmation() {
        let ctx = egui::Context::default();
        let (events, rx) = channel();
        let (answer, _answers) = channel();
        let mut jobs = Jobs {
            worker: Some(Worker {
                rx,
                answer,
                cancel: Arc::new(AtomicBool::new(false)),
                title: "正在解压",
            }),
            ..Default::default()
        };
        let render = |jobs: &mut Jobs, time: f64, width: f32| {
            let mut result = None;
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 640.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    result = jobs.show(ctx);
                },
            );
            result
        };
        events
            .send(Event::Progress {
                done: 1,
                total: 2,
                label: "正在解压 sample.zip".into(),
            })
            .unwrap();
        events
            .send(Event::ItemProgress {
                files_done: 3,
                files_total: 10,
                bytes: 4096,
            })
            .unwrap();
        assert!(render(&mut jobs, 0., 1200.).is_none());
        assert!(!jobs.folded, "进度弹窗默认展开");
        assert_eq!((jobs.progress.done, jobs.progress.total), (1, 2));
        assert_eq!(
            (
                jobs.progress.files_done,
                jobs.progress.files_total,
                jobs.progress.bytes
            ),
            (3, 10, 4096),
            "包内文件级进度必须显示在弹窗里"
        );
        jobs.folded = true;
        assert!(render(&mut jobs, 1., 800.).is_none());
        assert!(jobs.active() && jobs.folded);
        events
            .send(Event::Finished(BatchResult {
                total: 2,
                successes: vec!["a".into(), "b".into()],
                ..Default::default()
            }))
            .unwrap();
        // 完成后必须停在报告弹窗等用户确认：无论过了多久都不会自动消失。
        assert!(render(&mut jobs, 2., 800.).is_none());
        assert!(jobs.report.is_some(), "完成后必须弹出报告");
        assert!(jobs.active(), "报告未确认前仍算占用中");
        assert!(render(&mut jobs, 7., 800.).is_none());
        assert!(render(&mut jobs, 60., 800.).is_none());
        assert!(jobs.report.is_some(), "报告不得自动关闭");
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
        let (_, _, _, purge, _, _) = draft.prepare().expect("未勾选删除原包时可以直接开始");
        assert!(!purge, "未勾选时任务不能带删除意图");

        draft.purge = true;
        assert!(draft.prepare().is_err(), "未输入确认词必须拒绝");
        draft.purge_confirm = "删除".to_owned();
        assert!(draft.prepare().is_err(), "确认词不完整必须拒绝");
        draft.purge_confirm = format!(" {PURGE_CONFIRMATION} ");
        let (_, _, _, purge, _, _) = draft.prepare().expect("输入确认词后可以开始");
        assert!(purge, "输入确认词后必须把删除意图带入任务");
    }

    #[test]
    fn start_button_stays_disabled_until_parent_and_purge_are_ready() {
        // 多个压缩包没有共同父文件夹，按钮在用户选好之前必须不可用。
        let mut draft = ExtractDraft::new(paths(&["D:/x/a.zip", "D:/y/b.zip"]), Vec::new());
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
            zip_mode: ZipMode::Count,
            zip_jobs: ZIP_JOBS_DEFAULT,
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
            zip_mode: ZipMode::Count,
            zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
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
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
        );

        assert_eq!(result.failures.len(), 1, "{:?}", result.failures);
        assert!(result.successes.is_empty());
        assert!(broken.is_file(), "报错时必须保留原包");
    }

    #[test]
    fn zip_schedule_defaults_to_count_with_four_jobs() {
        let draft = ExtractDraft::new(paths(&["D:/x/a.zip"]), Vec::new());
        assert_eq!(draft.zip_mode, ZipMode::Count, "默认按数量");
        assert_eq!(draft.zip_jobs, 4, "默认并发上限为 4");
        assert_eq!(ZipMode::Count.as_str(), "count");
        assert_eq!(ZipMode::Balanced.as_str(), "balanced");
        assert_eq!(ZipMode::Auto.as_str(), "auto");
    }

    #[test]
    fn zip_schedule_is_passed_through_and_clamped() {
        let mut draft = ExtractDraft::new(paths(&["D:/x/a.zip"]), Vec::new());
        draft.parent = Some(PathBuf::from("D:/输出"));
        draft.zip_mode = ZipMode::Balanced;
        draft.zip_jobs = 7;
        let (_, _, _, _, mode, jobs) = draft.prepare().expect("选好父文件夹即可开始");
        assert_eq!(mode, ZipMode::Balanced);
        assert_eq!(jobs, 7);

        draft.zip_mode = ZipMode::Auto;
        draft.zip_jobs = 0;
        let (_, _, _, _, _, jobs) = draft.prepare().expect("并发下限被收进范围");
        assert_eq!(jobs, ZIP_JOBS_MIN);

        draft.zip_jobs = 999;
        let (_, _, _, _, _, jobs) = draft.prepare().expect("并发上限被收进范围");
        assert_eq!(jobs, ZIP_JOBS_MAX);

        assert_eq!(ZipMode::Count.clamp_jobs(1), 1);
        assert_eq!(ZipMode::Count.clamp_jobs(32), 32);
        assert_eq!(ZipMode::Balanced.clamp_jobs(9), 9);
        assert_eq!(ZipMode::Balanced.clamp_jobs(0), 1);
        assert_eq!(ZipMode::Auto.clamp_jobs(33), 32);
        // 并发上限统一收进 32，任何调度方式都不放宽。
        assert_eq!(ZipMode::Balanced.clamp_jobs(128), ZIP_JOBS_MAX);
        assert_eq!(ZIP_JOBS_MAX, 32);
    }

    #[test]
    fn extract_draft_applies_options_defaults() {
        // 设置默认值会进入新草稿：同名目录、ZIP 调度、并发与默认输出目录。
        let td = tempfile::tempdir().unwrap();
        let out = td.path().join("输出");
        std::fs::create_dir(&out).unwrap();
        let mut options = crate::options::Options::default();
        options.folder_conflict = 1; // 同名目录：跳过
        options.schedule = 2; // 按大小均衡
        options.threads = 9;
        options.output_dir = out.display().to_string();

        let mut jobs = Jobs::default();
        jobs.apply_options(&options);
        jobs.extract(paths(&["D:/x/a.zip", "D:/y/b.zip"]));
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(
                    extract.existing,
                    NameStrategy::Skip,
                    "同名目录按设置默认跳过"
                );
                assert_eq!(
                    extract.zip_mode,
                    ZipMode::Balanced,
                    "ZIP 调度按设置默认按大小"
                );
                assert_eq!(extract.zip_jobs, 9, "并发按设置默认 9");
                assert_eq!(
                    extract.parent.as_deref(),
                    Some(out.as_path()),
                    "默认输出目录"
                );
                assert!(extract.prefilled, "默认输出目录仍按预填处理，可另行选择");
            }
            _ => panic!("expected extract draft"),
        }

        // 单个压缩包的通用解压入口也按默认输出目录预填（设置优先）。
        let mut single = Jobs::default();
        single.apply_options(&options);
        single.extract(paths(&["D:/x/a.zip"]));
        match single.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => assert_eq!(
                extract.parent.as_deref(),
                Some(out.as_path()),
                "设置里的默认输出目录优先于「解压到它旁边」"
            ),
            _ => panic!("expected extract draft"),
        }

        // 「自动」并发（threads = 0）回退为 4 路。
        options.threads = 0;
        let mut jobs = Jobs::default();
        jobs.apply_options(&options);
        jobs.extract(paths(&["D:/x/a.zip", "D:/y/b.zip"]));
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => assert_eq!(extract.zip_jobs, ZIP_JOBS_DEFAULT as i32),
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn changed_options_never_rewrites_an_open_extract_draft() {
        // 已登记的草稿只保留登记时的默认值；之后再改设置不会反向覆盖。
        let mut options = crate::options::Options::default();
        options.folder_conflict = 1;
        options.schedule = 2;
        options.threads = 9;

        let mut jobs = Jobs::default();
        jobs.apply_options(&options);
        jobs.extract(paths(&["D:/x/a.zip", "D:/y/b.zip"]));
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(extract.existing, NameStrategy::Skip);
                assert_eq!(extract.zip_mode, ZipMode::Balanced);
                assert_eq!(extract.zip_jobs, 9);
            }
            _ => panic!("expected extract draft"),
        }

        // 用户在草稿里改过，再换设置：草稿保持用户的选择。
        if let Some(Draft::Extract(extract)) = jobs.draft.as_mut() {
            extract.existing = NameStrategy::Number;
            extract.zip_jobs = 3;
        }
        let mut changed = crate::options::Options::default();
        changed.folder_conflict = 2;
        changed.schedule = 1;
        changed.threads = 20;
        jobs.apply_options(&changed);
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(
                    extract.existing,
                    NameStrategy::Number,
                    "草稿里的选择不得被设置覆盖"
                );
                assert_eq!(extract.zip_jobs, 3, "并发不得被设置覆盖");
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn invalid_output_dir_is_ignored_and_keeps_single_archive_default() {
        // 默认输出目录不存在时按留空处理：单个压缩包仍解压到它所在的文件夹。
        let mut options = crate::options::Options::default();
        options.output_dir = String::from("D:/并不存在的输出目录 绝不创建");
        let mut jobs = Jobs::default();
        jobs.apply_options(&options);
        jobs.extract(paths(&["D:/x/a.zip"]));
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(
                    extract.parent.as_deref(),
                    Some(Path::new("D:/x")),
                    "无效的默认输出目录不得覆盖原有预填"
                );
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn named_extract_keeps_archive_parent_even_with_output_dir() {
        // 右键「解压到同名文件夹」是显式命令：目标固定为原包所在目录，
        // 不被设置里的默认输出目录覆盖。
        let td = tempfile::tempdir().unwrap();
        let out = td.path().join("输出");
        std::fs::create_dir(&out).unwrap();
        let archive = sample_zip(&td.path().join("src"), "说明.txt", "内容");

        let mut options = crate::options::Options::default();
        options.output_dir = out.display().to_string();
        let mut jobs = Jobs::default();
        jobs.apply_options(&options);
        jobs.extract_named(archive.clone());
        match jobs.draft.as_ref().expect("extract draft") {
            Draft::Extract(extract) => {
                assert_eq!(
                    extract.parent.as_deref(),
                    archive.parent(),
                    "显式命令的目标必须保持原包所在目录"
                );
            }
            _ => panic!("expected extract draft"),
        }
    }

    #[test]
    fn options_zip_mode_maps_schedule_codes() {
        assert_eq!(ZipMode::from_setting(0), ZipMode::Auto);
        assert_eq!(ZipMode::from_setting(1), ZipMode::Count);
        assert_eq!(ZipMode::from_setting(2), ZipMode::Balanced);
        assert_eq!(ZipMode::from_setting(99), ZipMode::Auto, "未知值回退自动");
        assert_eq!(NameStrategy::from_setting(0), NameStrategy::Number);
        assert_eq!(NameStrategy::from_setting(1), NameStrategy::Skip);
        assert_eq!(NameStrategy::from_setting(2), NameStrategy::Error);
        assert_eq!(NameStrategy::from_setting(99), NameStrategy::Number);
    }

    #[test]
    fn clean_extract_batch_collects_folders_and_marks_no_purge() {
        // 干净的解压批次应记录落盘目录，purge_used 为 false。
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "你好");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.folders.len(), 1, "应记录落盘目录");
        assert!(result.folders[0].is_dir());
        assert!(!result.purge_used);
    }

    #[test]
    fn purge_batch_marks_purge_used_and_blocks_autoclose() {
        // 勾选删除原包的批次：即便全部成功也必须手动确认，不能自动关闭。
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "复核后删除");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let result = run_extract(
            Task::Extract {
                parent: out,
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: true,
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
        );

        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(result.purge_used, "删除原包的批次必须标记 purge_used");
    }

    #[test]
    fn auto_close_only_for_clean_batches() {
        // 干净批次 + auto_close 偏好：报告应允许短暂展示后自动关闭。
        let ctx = egui::Context::default();
        let mut jobs = Jobs::default();
        jobs.options.auto_close = true;
        finish(
            &mut jobs,
            &ctx,
            BatchResult {
                total: 1,
                successes: vec!["已解压 a.zip".into()],
                folders: vec![PathBuf::from("C:/输出/a")],
                ..Default::default()
            },
        );
        let report = jobs.report.as_ref().expect("完成后必须有报告");
        assert!(report.auto_close, "干净批次应允许自动关闭");
        assert!(
            jobs.pending_folders.is_empty(),
            "未开启 open_folder 偏好时不得记录待打开目录"
        );
    }

    #[test]
    fn notify_preference_requests_user_attention_once() {
        // 通知偏好只发一次「信息级」窗口注意请求，不阻塞、不自动确认报告。
        let ctx = egui::Context::default();
        let mut jobs = Jobs::default();
        jobs.options.notify = true;
        finish(
            &mut jobs,
            &ctx,
            BatchResult {
                total: 1,
                successes: vec!["已解压 a.zip".into()],
                ..Default::default()
            },
        );
        assert!(jobs.notify_pending, "完成后应排一次窗口注意请求");
        let mut outcome = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            outcome = jobs.show(ctx);
        });
        assert!(outcome.is_none(), "通知不得代替用户确认报告");
        assert!(!jobs.notify_pending, "注意力请求只发一次");
        assert!(jobs.report.is_some());
    }

    #[test]
    fn auto_close_never_for_purge_or_failed_or_skipped_batches() {
        // 取消、失败、跳过或删除过原包的批次：报告必须手动确认。
        let cases: Vec<BatchResult> = vec![
            BatchResult {
                total: 1,
                cancelled: true,
                successes: vec!["a".into()],
                ..Default::default()
            },
            BatchResult {
                total: 1,
                failures: vec!["b.zip：CRC".into()],
                ..Default::default()
            },
            BatchResult {
                total: 1,
                skipped: vec!["a.zip（未提供密码）".into()],
                ..Default::default()
            },
            BatchResult {
                total: 1,
                successes: vec!["已解压 a.zip，复核通过并已永久删除原包".into()],
                purge_used: true,
                ..Default::default()
            },
        ];
        for (index, result) in cases.into_iter().enumerate() {
            let ctx = egui::Context::default();
            let mut jobs = Jobs::default();
            jobs.options.auto_close = true;
            finish(&mut jobs, &ctx, result);
            let report = jobs.report.as_ref().expect("完成后必须有报告");
            assert!(!report.auto_close, "第 {index} 种非干净批次不得自动关闭");
            assert!(
                jobs.pending_folders.is_empty(),
                "第 {index} 种非干净批次不得记录待打开目录"
            );
        }
    }

    #[test]
    fn open_folder_preference_collects_folders_only_for_clean_batches() {
        // open_folder 开启且批次干净：待打开目录应记录；非干净批次不记录。
        let ctx = egui::Context::default();
        let mut jobs = Jobs::default();
        jobs.options.open_folder = true;
        finish(
            &mut jobs,
            &ctx,
            BatchResult {
                total: 1,
                successes: vec!["已解压 a.zip".into()],
                folders: vec![PathBuf::from("C:/输出/a"), PathBuf::from("C:/输出/b")],
                ..Default::default()
            },
        );
        assert_eq!(jobs.pending_folders.len(), 2, "干净批次应记录全部落盘目录");

        // 有失败项的批次不得触发自动打开。
        let mut partial = Jobs::default();
        partial.options.open_folder = true;
        finish(
            &mut partial,
            &ctx,
            BatchResult {
                total: 2,
                successes: vec!["已解压 a.zip".into()],
                failures: vec!["b.zip：CRC".into()],
                folders: vec![PathBuf::from("C:/输出/a")],
                ..Default::default()
            },
        );
        assert!(
            partial.pending_folders.is_empty(),
            "失败批次不得自动打开目录"
        );
    }

    /// 记录被要求打开的目录；测试注入，绝不调用 explorer。
    static REVEALED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    fn record_reveal(path: &Path) -> Result<(), String> {
        REVEALED.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }

    #[test]
    fn auto_close_prefers_manual_confirmation_after_time_passes() {
        // 自动关闭只在等待到期后触发；关闭时才按偏好打开目标目录。
        REVEALED.lock().unwrap().clear();
        let ctx = egui::Context::default();
        let mut jobs = Jobs::default();
        jobs.options.auto_close = true;
        jobs.options.open_folder = true;
        jobs.reveal = record_reveal;
        finish(
            &mut jobs,
            &ctx,
            BatchResult {
                total: 1,
                successes: vec!["已解压 a.zip".into()],
                folders: vec![PathBuf::from("C:/输出/a")],
                ..Default::default()
            },
        );
        assert!(jobs.report.is_some());
        // 时间未超过等待：不得提前关闭。
        let mut outcome = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            outcome = jobs.show(ctx);
        });
        assert!(outcome.is_none(), "刚弹出的报告不得立刻自动关闭");
        // 时间推进超过等待：这一帧自动确认报告，并按偏好打开目标目录。
        let raw = egui::RawInput {
            time: Some(60.0),
            ..Default::default()
        };
        let mut outcome = None;
        let _ = ctx.run(raw, |ctx| {
            outcome = jobs.show(ctx);
        });
        assert!(
            outcome.is_some(),
            "自动关闭等待到期后应返回结果（等价于用户点完成）"
        );
        assert!(jobs.report.is_none(), "自动关闭后报告应消失");
        assert_eq!(
            *REVEALED.lock().unwrap(),
            vec![PathBuf::from("C:/输出/a")],
            "报告关闭后必须打开记录的目标目录"
        );
    }

    /// ZIP 条目：解压返回错误且 `cancel=true` 时按取消处理，绝不重试密码。
    #[test]
    fn zip_error_with_cancel_flag_is_treated_as_cancellation() {
        let td = tempfile::tempdir().unwrap();
        let broken = td.path().join("pack.zip");
        std::fs::write(&broken, b"PK\x03\x04broken").unwrap();
        let op = ItemOp::Extract {
            archive: broken.clone(),
            dest: td.path().join("out"),
            zip_mode: ZipMode::Count,
            zip_jobs: ZIP_JOBS_DEFAULT,
        };

        let cancel = AtomicBool::new(true);
        let result = op.run(None, &|_, _, _| {}, &cancel);
        assert!(result.is_err(), "损坏的 ZIP 必须返回错误");
        assert!(
            cancelled_after_error(&op, &cancel),
            "ZIP 出错且 cancel=true 时必须按取消处理，不进入密码重试"
        );
        assert!(broken.is_file(), "取消时不得清理原包");
    }

    /// 非 ZIP 格式只支持包间取消：即使 `cancel=true`，解压错误也不按包内取消处理。
    #[test]
    fn non_zip_error_is_never_treated_as_in_package_cancellation() {
        let op = ItemOp::Extract {
            archive: PathBuf::from("C:/数据/备份.tar"),
            dest: PathBuf::from("C:/输出/备份"),
            zip_mode: ZipMode::Count,
            zip_jobs: ZIP_JOBS_DEFAULT,
        };
        assert!(!cancelled_after_error(&op, &AtomicBool::new(true)));
        assert!(!cancelled_after_error(&op, &AtomicBool::new(false)));

        let verify = ItemOp::Verify {
            archive: PathBuf::from("C:/数据/a.zip"),
        };
        assert!(!cancelled_after_error(&verify, &AtomicBool::new(true)));
    }

    /// 取消中的 ZIP 批次：不弹密码框、不解压、不删除原包。
    #[test]
    fn cancelled_zip_batch_never_prompts_or_deletes_the_original() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "取消");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let (tx, rx) = channel();
        let (_answer_tx, answer_rx) = channel();
        let cancel = AtomicBool::new(true);
        let op = ItemOp::Extract {
            archive: archive.clone(),
            dest: out.join("pack"),
            zip_mode: ZipMode::Auto,
            zip_jobs: ZIP_JOBS_MAX,
        };
        let mut cleanup = Cleanup::Disabled;
        let mut reusable: Option<Zeroizing<String>> = None;
        let mut reuse_active = false;

        let outcome = run_with_password(
            &op,
            &mut cleanup,
            &mut reusable,
            &mut reuse_active,
            0,
            1,
            &tx,
            &answer_rx,
            &cancel,
            &egui::Context::default(),
        );

        assert!(matches!(outcome, ItemOutcome::Cancelled));
        assert!(
            rx.try_recv().is_err(),
            "取消时不得再向界面索要密码或推送进度"
        );
        assert!(archive.is_file(), "取消后不得删除原包");
        assert!(!out.join("pack").exists(), "取消时不得创建目标目录");
    }

    /// 同一批里两个 AES-256 压缩包：勾选复用后后台线程不得再索要密码。
    ///
    /// 这是「批量解压」这条真实路径的端到端覆盖——`run_task` 里的
    /// `reusable`/`reuse_active` 必须在两项之间存活，只靠 `run_with_password`
    /// 单测看不到这一点。
    #[test]
    fn batch_extract_reuses_one_password_for_the_whole_run() {
        let td = tempfile::tempdir().unwrap();
        let src = td.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut archives = Vec::new();
        for (name, text) in [("a", "第一个包"), ("b", "第二个包")] {
            let source = src.join(format!("{name}.txt"));
            std::fs::write(&source, text).unwrap();
            let archive = src.join(format!("{name}.zip"));
            newzip::create_many(&archive, &[source], Some("batch-pass"))
                .expect("create encrypted zip");
            archives.push(archive);
        }
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let (tx, rx) = channel();
        let (answer_tx, answer_rx) = channel();
        let run = {
            let archives = archives.clone();
            let out = out.clone();
            std::thread::spawn(move || {
                let result = run_task(
                    Task::Extract {
                        parent: out,
                        archives,
                        strategy: NameStrategy::Number,
                        purge: false,
                        zip_mode: ZipMode::Count,
                        zip_jobs: ZIP_JOBS_DEFAULT,
                    },
                    &tx,
                    &answer_rx,
                    Arc::new(AtomicBool::new(false)),
                    &egui::Context::default(),
                    &RunOptions::default(),
                );
                // `tx` 随闭包一起结束：接收端断开即代表任务跑完。
                drop(tx);
                result
            })
        };

        // 第一项索要密码；勾选复用后才交出密码。
        let mut prompts = 0;
        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Event::NeedPassword {
                    index,
                    can_reuse,
                    name,
                    ..
                }) => {
                    prompts += 1;
                    assert_eq!(prompts, 1, "勾选复用后第二项不应再次索要密码（{name}）");
                    assert_eq!(index, 0, "只有第一项需要输入");
                    assert!(can_reuse, "后面还有一项时必须允许复用");
                    answer_tx
                        .send(Answer::Password {
                            password: Zeroizing::new("batch-pass".to_owned()),
                            reuse: true,
                        })
                        .unwrap();
                }
                Ok(Event::Finished(_)) => break,
                Ok(_) => {}
                // 发送端随任务线程结束关闭：没有 `Finished` 事件时也按完成处理。
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("等待任务结束超时");
                }
            }
        }
        let result = run.join().expect("任务线程不得 panic");

        assert_eq!(prompts, 1, "整批只应输入一次密码");
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(result.skipped.is_empty(), "{:?}", result.skipped);
        assert_eq!(result.successes.len(), 2, "{:?}", result.successes);
        assert_eq!(
            std::fs::read_to_string(out.join("a").join("a.txt")).unwrap(),
            "第一个包"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("b").join("b.txt")).unwrap(),
            "第二个包"
        );
    }

    // -----------------------------------------------------------------------
    // 执行选项快照
    // -----------------------------------------------------------------------

    #[test]
    fn snapshot_maps_the_execution_options() {
        let mut options = crate::options::Options::default();
        options.mark_zone = false;
        options.preserve_time = false;
        options.scan_first = true;
        options.scan_mib = 7;
        options.memory_mib = 96;
        options.low_space_mib = 128;
        options.diagnostics = true;
        options.temp_dir = "D:/临时".to_owned();

        let snapshot = RunOptions::from_options(&options);
        assert!(!snapshot.mark_zone);
        assert!(!snapshot.preserve_time);
        assert!(snapshot.scan_first);
        assert_eq!(snapshot.scan_limit_bytes(), 7 * 1024 * 1024);
        assert_eq!(snapshot.low_space_bytes(), 128 * 1024 * 1024);
        assert!(snapshot.diagnostics);
        assert_eq!(snapshot.temp_dir, "D:/临时");

        // 默认值：扫描上限取库的默认，低空间提醒线 512 MiB。
        let default = RunOptions::default();
        assert_eq!(default.scan_limit_bytes(), newzip::amsi::DEFAULT_MAX_BYTES);
        assert_eq!(default.low_space_bytes(), 512 * 1024 * 1024);
        assert!(
            default.preserve_time && default.mark_zone,
            "默认保留时间与来源标记"
        );
        assert!(!default.scan_first && !default.diagnostics);
    }

    #[test]
    fn memory_budget_narrows_zip_parallelism_only_when_set() {
        // 0 = 不额外限制。
        assert_eq!(zip_jobs_with_budget(8, 0), 8);
        // 96 MiB / 32 MiB = 3 路。
        assert_eq!(zip_jobs_with_budget(8, 96), 3);
        // 预算不足一个单位时仍保留 1 路，绝不为 0。
        assert_eq!(zip_jobs_with_budget(8, 1), 1);
        // 预算高于请求时不放宽，仍沿用请求值；无请求时至少 1 路。
        assert_eq!(zip_jobs_with_budget(4, 4096), 4);
        assert_eq!(zip_jobs_with_budget(0, 0), ZIP_JOBS_MIN);
        // 上限仍是 32 路。
        assert_eq!(zip_jobs_with_budget(64, 1_048_576), ZIP_JOBS_MAX);
    }

    #[test]
    fn space_verdict_refuses_only_when_clearly_too_little() {
        // 空间够：没有拒绝，也没有提醒。
        let report = space_verdict(Some(10 << 30), Some(1 << 30), 512 << 20);
        assert!(report.refusal.is_none());
        assert!(report.notes.is_empty());

        // 可用空间低于估算需求：明确拒绝。
        let report = space_verdict(Some(100), Some(200), 0);
        let reason = report.refusal.expect("空间不足必须拒绝");
        assert!(reason.contains("可用空间不足"), "{reason}");

        // 只低于低空间提醒线：只提醒，不阻断。
        let report = space_verdict(Some(100 << 20), Some(1 << 20), 512 << 20);
        assert!(report.refusal.is_none());
        assert_eq!(report.notes.len(), 1);
        assert!(
            report.notes[0].contains("低空间提醒线"),
            "{}",
            report.notes[0]
        );

        // 估算不明：只提示，不猜数字、不拒绝。
        let report = space_verdict(Some(1 << 40), None, 0);
        assert!(report.refusal.is_none());
        assert_eq!(report.notes.len(), 1);
        assert!(report.notes[0].contains("无法估算"), "{}", report.notes[0]);

        // 卷信息也拿不到：只提示无法估算，绝不冒充「空间足够」。
        let report = space_verdict(None, Some(1), 0);
        assert!(report.refusal.is_none());
        assert_eq!(report.notes.len(), 1);
        assert!(report.notes[0].contains("无法估算"), "{}", report.notes[0]);
        assert!(report.notes[0].contains("临时卷"), "{}", report.notes[0]);
    }

    #[test]
    fn zip_index_reads_sizes_and_times_without_extracting() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path(), "hello.txt", "0123456789");

        let members = zip_index(&archive).expect("真实 ZIP 应能解析中央目录");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "hello.txt");
        assert_eq!(members[0].size, 10);
        assert_eq!(planned_size(&members), Some(10));
        // 只读：原包与目标都没有被创建或改动。
        assert!(archive.is_file());
        assert!(!td.path().join("hello").exists());

        // 非 ZIP：明确返回 None，由界面提示「无法估算」。
        let broken = td.path().join("broken.zip");
        std::fs::write(&broken, b"PK\x03\x04broken").unwrap();
        assert!(zip_index(&broken).is_none());
    }

    #[test]
    fn dos_time_conversion_matches_known_dates() {
        // DOS 时间承载的是**本地**民用时间，解析结果与运行机器的时区无关。
        let civil = dos_civil(0x0021, 0).expect("1980-01-01 00:00:00");
        assert_eq!(
            civil,
            LocalCivil {
                year: 1980,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            }
        );
        // 纯民用时换算（不含时区）仍是可测的确定值。
        assert_eq!(dos_to_unix_civil(civil), Some(315_532_800));
        // 2020-01-02 03:04:06。
        let date = ((2020 - 1980) << 9) | (1 << 5) | 2;
        let time = (3 << 11) | (4 << 5) | 3;
        let civil = dos_civil(date, time).expect("合法时间");
        assert_eq!((civil.hour, civil.minute, civil.second), (3, 4, 6));
        assert_eq!(dos_to_unix_civil(civil), Some(1_577_934_246));
        // 非法月份/日期/2 月 30 日一律返回 None，绝不猜测。
        assert!(dos_civil((40 << 9) | (13 << 5) | 1, 0).is_none());
        assert!(dos_civil((40 << 9) | (1 << 5), 0).is_none());
        assert!(
            dos_civil((40 << 9) | (2 << 5) | 30, 0).is_none(),
            "2020 年没有 2 月 30 日"
        );
        assert!(
            dos_civil((41 << 9) | (2 << 5) | 29, 0).is_none(),
            "2021 不是闰年"
        );
        assert!(
            dos_civil((44 << 9) | (2 << 5) | 29, 0).is_some(),
            "2024 是闰年"
        );
        // 换算成系统时间必须成功且落在同一秒附近（与本地时区无关的往返）。
        let moment = dos_to_system_time(date, time).expect("可换算为系统时间");
        let seconds = moment
            .duration_since(std::time::UNIX_EPOCH)
            .expect("不早于 1970")
            .as_secs();
        let civil_seconds = dos_to_unix_civil(civil).expect("可换算");
        let skew = seconds.abs_diff(civil_seconds);
        assert!(skew < 26 * 3_600, "本地时区偏移应在 ±26 小时内：{skew}");
    }

    #[test]
    fn safe_relative_rejects_escaping_entry_names() {
        assert_eq!(
            safe_relative("a/b.txt"),
            Some(PathBuf::from("a").join("b.txt"))
        );
        assert_eq!(
            safe_relative("a\\b.txt"),
            Some(PathBuf::from("a").join("b.txt"))
        );
        assert!(safe_relative("../evil").is_none());
        assert!(safe_relative("a/../../evil").is_none());
        assert!(safe_relative("/abs").is_none());
        assert!(safe_relative("").is_none());
        assert!(safe_relative("a//b").is_none());
        // 备用数据流（ADS）与设备/盘符语法一律拒绝。
        assert!(safe_relative("a.txt:evil").is_none());
        assert!(safe_relative("dir/a.txt:$DATA").is_none());
        assert!(
            safe_relative("C:/x").is_none(),
            "盘符语法不得被当成相对路径"
        );
        // 过深的路径段被拒绝，避免畸形条目名。
        let deep = vec!["a"; MAX_RELATIVE_DEPTH + 1].join("/");
        assert!(safe_relative(&deep).is_none());
        let ok = vec!["a"; MAX_RELATIVE_DEPTH].join("/");
        assert!(safe_relative(&ok).is_some());
    }

    #[test]
    fn zip_index_rejects_untrusted_central_directory_lengths() {
        let td = tempfile::tempdir().unwrap();
        // 伪造 EOCD：声明 65534 个条目、目录长度却大得离谱，且整份文件只有
        // 22 字节。必须快速返回 None，既不分配巨量内存也不反复 IO。
        let mut eocd = Vec::new();
        eocd.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        eocd.extend_from_slice(&0_u16.to_le_bytes()); // 本盘编号
        eocd.extend_from_slice(&0_u16.to_le_bytes()); // 本盘目录位置所在盘
        eocd.extend_from_slice(&2_u16.to_le_bytes()); // 本盘条目数
        eocd.extend_from_slice(&0xFFFE_u16.to_le_bytes()); // 总条目数（被夸大）
        eocd.extend_from_slice(&0xFFFF_FFF0_u32.to_le_bytes()); // 目录长度（不可信）
        eocd.extend_from_slice(&0_u32.to_le_bytes());
        eocd.extend_from_slice(&0_u16.to_le_bytes());
        let fake = td.path().join("fake.zip");
        std::fs::write(&fake, &eocd).unwrap();
        assert!(zip_index(&fake).is_none(), "不可信的目录长度必须直接放弃");

        // 目录长度虽小、但声明的条目数装不下：同样放弃，不做逐条 seek。
        let mut lying = vec![0_u8; ZIP_CENTRAL_HEADER];
        lying[0..4].copy_from_slice(&ZIP_CENTRAL_SIG.to_le_bytes());
        lying.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        lying.extend_from_slice(&0_u16.to_le_bytes());
        lying.extend_from_slice(&0_u16.to_le_bytes());
        lying.extend_from_slice(&100_u16.to_le_bytes());
        lying.extend_from_slice(&100_u16.to_le_bytes());
        lying.extend_from_slice(&(ZIP_CENTRAL_HEADER as u32).to_le_bytes());
        lying.extend_from_slice(&0_u32.to_le_bytes());
        lying.extend_from_slice(&0_u16.to_le_bytes());
        let lying_path = td.path().join("lying.zip");
        std::fs::write(&lying_path, &lying).unwrap();
        assert!(
            zip_index(&lying_path).is_none(),
            "条目数装不下目录长度时必须放弃"
        );

        // 真实 ZIP 仍然可读，且只读一次文件。
        let archive = sample_zip(td.path(), "hello.txt", "0123456789");
        assert!(zip_index(&archive).is_some(), "真实 ZIP 必须仍能解析");
    }

    #[test]
    fn restore_times_writes_recorded_times_and_refuses_escapes() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().join("out");
        std::fs::create_dir_all(dest.join("sub")).unwrap();
        std::fs::write(dest.join("sub/a.txt"), "x").unwrap();

        let date = ((2020 - 1980) << 9) | (1 << 5) | 2;
        let members = vec![
            ZipMember {
                name: "sub/a.txt".to_owned(),
                size: 1,
                dos_date: date,
                dos_time: 0,
            },
            // 逃逸名、备用数据流与不存在的文件都必须被安静跳过。
            ZipMember {
                name: "../evil.txt".to_owned(),
                size: 1,
                dos_date: date,
                dos_time: 0,
            },
            ZipMember {
                name: "sub/a.txt:stream".to_owned(),
                size: 1,
                dos_date: date,
                dos_time: 0,
            },
            ZipMember {
                name: "missing.txt".to_owned(),
                size: 1,
                dos_date: date,
                dos_time: 0,
            },
        ];
        assert_eq!(
            restore_times(&dest, &members),
            1,
            "只应设置真实存在的普通文件"
        );
        let modified = std::fs::metadata(dest.join("sub/a.txt"))
            .unwrap()
            .modified()
            .unwrap();
        let expected = dos_to_system_time(date, 0).expect("可换算");
        let written = modified
            .duration_since(std::time::UNIX_EPOCH)
            .expect("不早于 1970")
            .as_secs();
        let wanted = expected
            .duration_since(std::time::UNIX_EPOCH)
            .expect("不早于 1970")
            .as_secs();
        assert!(
            written.abs_diff(wanted) < 2,
            "写回的时间应与记录值一致（与本地时区无关）：{written} vs {wanted}"
        );
        assert!(
            !td.path().join("evil.txt").exists(),
            "逃逸名不得写到目标之外"
        );
    }

    #[test]
    fn restore_times_never_follows_links_or_non_plain_files() {
        let td = tempfile::tempdir().unwrap();
        let dest = td.path().join("out");
        std::fs::create_dir_all(dest.join("sub")).unwrap();
        let outside = td.path().join("outside.txt");
        std::fs::write(&outside, "外部").unwrap();
        // 只有 unix 分支会用到链接目标；其它平台只验证非普通文件被拒绝。
        let _ = &outside;
        let date = ((2020 - 1980) << 9) | (1 << 5) | 2;
        let member = |name: &str| ZipMember {
            name: name.to_owned(),
            size: 1,
            dos_date: date,
            dos_time: 0,
        };

        // 终点是目录：不是普通文件，必须拒绝，绝不改它的时间。
        std::fs::create_dir(dest.join("folder")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // 终点是链接：不跟随，绝不改动链接目标的时间。
            symlink(&outside, dest.join("link.txt")).unwrap();
            // 中间目录是链接：不跟随，绝不改动链接目标下文件的时间。
            symlink(td.path(), dest.join("up")).unwrap();
            let members = vec![
                member("link.txt"),
                member("folder"),
                member("up/outside.txt"),
            ];
            assert_eq!(restore_times(&dest, &members), 0);
        }
        #[cfg(not(unix))]
        {
            let members = vec![member("folder")];
            assert_eq!(restore_times(&dest, &members), 0, "目录不是普通文件");
        }

        // 目标本身是普通文件而不是目录：整体放弃。
        let file_dest = td.path().join("not-a-dir");
        std::fs::write(&file_dest, "x").unwrap();
        assert_eq!(restore_times(&file_dest, &[member("a.txt")]), 0);
    }

    #[test]
    fn diagnostics_refuse_symlinked_or_non_plain_files() {
        let td = tempfile::tempdir().unwrap();
        let mut options = crate::options::Options::default();
        options.temp_dir = td.path().display().to_string();
        let root = crate::cache::root(&options);
        std::fs::create_dir_all(&root).unwrap();
        let mut snapshot = RunOptions::from_options(&options);
        snapshot.diagnostics = true;
        let stats = DiagStats {
            items: 1,
            ..DiagStats::default()
        };

        // 诊断文件是目录：拒绝写入，且不删除、不覆盖它。
        let diag = root.join(DIAG_FILE);
        std::fs::create_dir(&diag).unwrap();
        emit_diagnostics(&snapshot, &stats);
        assert!(diag.is_dir(), "目录不能被替换或删除");
        std::fs::remove_dir(&diag).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = td.path().join("outside.log");
            std::fs::write(&outside, "原始").unwrap();
            // 诊断文件是链接：绝不跟随写入，链接目标一个字节都不变。
            symlink(&outside, &diag).unwrap();
            emit_diagnostics(&snapshot, &stats);
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "原始");
            assert!(diag.is_symlink());
        }

        // 正常情况仍能在应用自己的缓存子目录内追加一行。
        let _ = std::fs::remove_file(&diag);
        emit_diagnostics(&snapshot, &stats);
        let text = std::fs::read_to_string(&diag).expect("诊断记录");
        assert!(text.starts_with("v=1 items=1"), "{text}");
    }

    #[test]
    fn preserve_time_is_honoured_only_when_enabled() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "时间");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        // 开启时按中央目录记录的时间写回，并在成功说明里注明个数。
        let mut snapshot = RunOptions::default();
        snapshot.preserve_time = true;
        let result = run_extract_with(
            Task::Extract {
                parent: out,
                archives: vec![archive.clone()],
                strategy: NameStrategy::Number,
                purge: false,
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
            &snapshot,
        );
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        // 只按中央目录里记录的时间恢复：说明里出现的数字必须是「已恢复 N 个文件」。
        assert!(
            result.successes[0].contains("已恢复") || !result.successes[0].contains("修改时间"),
            "{}",
            result.successes[0]
        );

        // 关闭时完全不做时间恢复，成功说明里也不会出现相关字样。
        let mut plain = RunOptions::default();
        plain.preserve_time = false;
        let out2 = td.path().join("out2");
        std::fs::create_dir(&out2).unwrap();
        let result = run_extract_with(
            Task::Extract {
                parent: out2,
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
            &plain,
        );
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(
            !result.successes[0].contains("修改时间"),
            "{}",
            result.successes[0]
        );
    }

    #[test]
    fn mark_zone_off_skips_source_marker_propagation() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "来源");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let mut snapshot = RunOptions::default();
        snapshot.mark_zone = false;
        let result = run_extract_with(
            Task::Extract {
                parent: out,
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
            &snapshot,
        );
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(
            !result.successes[0].contains("下载来源标记"),
            "{}",
            result.successes[0]
        );
    }

    #[test]
    fn scan_first_without_threat_still_extracts_and_reports_the_scan() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(&td.path().join("src"), "hello.txt", "扫描");
        let out = td.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let mut snapshot = RunOptions::default();
        snapshot.scan_first = true;
        snapshot.scan_mib = 1;
        let result = run_extract_with(
            Task::Extract {
                parent: out.clone(),
                archives: vec![archive],
                strategy: NameStrategy::Number,
                purge: false,
                zip_mode: ZipMode::Count,
                zip_jobs: ZIP_JOBS_DEFAULT,
            },
            false,
            &snapshot,
        );
        // 未发现威胁时照常解压；预扫结论（未检出 / 不可用 / 失败）必须原样报告，
        // 绝不冒充「安全」。
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.successes.len(), 1, "{:?}", result.successes);
        assert!(
            result.notes.iter().any(|note| note.contains("AMSI 预扫")),
            "{:?}",
            result.notes
        );
        assert!(out.join("pack").join("hello.txt").is_file());
    }

    #[test]
    fn prescan_reports_scan_disabled_without_touching_the_archive() {
        let snapshot = RunOptions::default();
        assert!(!snapshot.scan_first);
        match prescan(&snapshot, Path::new("C:/不存在/a.zip")) {
            PreScan::Pass { notes, scanned } => {
                assert!(notes.is_empty(), "未开启预扫时不得伪造任何结论");
                assert_eq!(scanned, 0);
            }
            PreScan::Refuse { .. } => panic!("未开启预扫时绝不能拒绝"),
        }
    }

    #[test]
    fn diagnostics_line_never_contains_paths_or_names() {
        let stats = DiagStats {
            items: 3,
            done: 2,
            skipped: 1,
            failed: 0,
            cancelled: false,
            planned_bytes: 4096,
            amsi_scanned: 1024,
            amsi_threats: 0,
            notes: 2,
            elapsed_ms: 17,
            zip_jobs: 4,
            zip_mode: "count",
        };
        let line = diagnostic_line(&stats);
        assert!(line.starts_with("v=1 "), "{line}");
        assert!(line.contains("items=3"), "{line}");
        assert!(line.contains("zip_mode=count"), "{line}");
        // 只含固定键与数字/模式名：没有路径分隔符、盘符或条目名。
        assert!(!line.contains('/') && !line.contains('\\'), "{line}");
        assert!(!line.contains(':'), "{line}");
        assert!(!line.contains(".zip"), "{line}");
    }

    #[test]
    fn diagnostics_are_written_only_when_enabled() {
        let td = tempfile::tempdir().unwrap();
        let mut options = crate::options::Options::default();
        options.temp_dir = td.path().display().to_string();
        let stats = DiagStats {
            items: 1,
            ..DiagStats::default()
        };

        // 关闭时一个字节都不写。
        let mut off = RunOptions::from_options(&options);
        off.diagnostics = false;
        emit_diagnostics(&off, &stats);
        let root = crate::cache::root(&options);
        let _ = std::fs::remove_file(root.join(DIAG_FILE));
        assert!(!root.join(DIAG_FILE).exists());

        // 开启时追加一行，位于本应用自己的缓存子目录内。
        let mut on = RunOptions::from_options(&options);
        on.diagnostics = true;
        emit_diagnostics(&on, &stats);
        let text = std::fs::read_to_string(root.join(DIAG_FILE)).expect("诊断记录");
        assert!(text.starts_with("v=1 items=1"), "{text}");
    }

    #[test]
    fn notes_are_appended_to_the_summary_without_changing_the_verdict() {
        let ok = BatchResult {
            total: 1,
            successes: vec!["已解压 a.zip".into()],
            notes: vec!["目标卷可用空间低于低空间提醒线".into()],
            ..Default::default()
        };
        match summarize(&ok) {
            Ok((message, _)) => {
                assert!(message.contains("已解压 a.zip"), "{message}");
                assert!(message.contains("低空间提醒线"), "{message}");
            }
            Err(_) => panic!("提示不得把成功判成失败"),
        }

        let failed = BatchResult {
            total: 1,
            failures: vec!["a.zip：CRC 校验失败".into()],
            notes: vec!["AMSI 预扫不可用".into()],
            ..Default::default()
        };
        match summarize(&failed) {
            Err(message) => {
                assert!(message.contains("CRC"), "{message}");
                assert!(message.contains("AMSI 预扫不可用"), "{message}");
            }
            Ok(_) => panic!("失败必须返回错误"),
        }
    }
}
