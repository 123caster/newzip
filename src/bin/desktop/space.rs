//! 「文件 → 省空间解压 ZIP…」实验性向导，支持单卷与分卷 ZIP。
//!
//! 该操作一边把 ZIP 里的条目解压到最终目录，一边永久释放原包（可能是整组
//! 分卷）内部对应的数据；全部条目完成后自动永久删除所有已确认的原卷（不经
//! 过回收站）。所以本模块只负责把风险讲清楚、要求用户逐次输入确认短语，并
//! 把真正的读写交给 `newzip::reclaim` 在后台线程完成。
//!
//! 关键约束：
//! - 与是否已打开压缩包无关，空窗口也能直接使用；
//! - 每次打开都重新选择源与目标，确认短语不记忆、不落盘；
//! - 选源后只枚举一次卷清单并缓存，界面上逐个列出会被永久更改的绝对路径；
//!   `approved` 始终是这里显示过的清单，运行期间绝不重新枚举；
//! - 单卷沿用确认词「释放原包」，多卷必须重新输入「释放全部分卷」；
//!   源、卷清单、目标、方式或分块开关任一改变都会清空已输入的确认词，旧授权
//!   绝不隐式扩大范围；
//! - 「存储方式的大文件分块释放」默认关闭；开启后只对单个至少 64 MiB 的存储
//!   条目按 16 MiB 分块，每块写完并校验才永久回收对应数据，Deflate 与小文件
//!   仍整项完成后回收。取消或中断时保留原卷、全部输出、`.newzip-part-*` 与
//!   `.newzip-recovery`，续解必须重新明确选择同一模式并重新输入确认词；
//! - 运行期间 [`Space::active`] 为真，窗口整体进入阻塞态，禁止其它操作；
//! - 结束后若当前列表是整组卷中的任何一卷就立刻清空，绝不展示过期条目；
//! - 唯一例外：首次运行在创建最终目标之前就失败（非续解、零已完成、零释放且
//!   目标不存在）时原卷尚未被改动，此时保留当前列表，只提示核对错误原因与磁盘
//!   可用空间；其余不确定情形（含后台线程意外断线）一律沿用原有保护与清理策略；
//! - 失败原因里的磁盘空间不足只按 `io::Error` 的结构化错误码（Windows 112/39、
//!   `ErrorKind::StorageFull`）从 anyhow 错误链中识别，绝不解析错误文本；
//! - 绝不自动打开、运行或解压任何内容，也不自动删除、续解或跳过确认。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use super::App;

const WHITE: Color32 = Color32::WHITE;
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const ERROR: Color32 = Color32::from_rgb(0xD9, 0x3A, 0x4E);
const WARN_BG: Color32 = Color32::from_rgb(0xFF, 0xF1, 0xF2);

/// 单卷必须逐次输入的确认短语；绝不记忆、绝不写入设置或磁盘。
const CONFIRM_PHRASE: &str = "释放原包";
/// 多卷必须重新输入的确认短语：范围更大，所以短语也不同。
const CONFIRM_ALL_PHRASE: &str = "释放全部分卷";
/// 续解标记目录名，由 `newzip::reclaim` 在输出目录内创建与维护。
const RECOVERY_MARKER: &str = ".newzip-recovery";
/// 真实实现只在 Windows GUI 构建里存在；其余平台只显示不可用。
const AVAILABLE: bool = cfg!(all(windows, feature = "gui"));
/// 卷清单滚动区的最大高度上限；小窗口下会继续收缩，保证按钮仍可见。
const VOLUME_LIST_MAX: f32 = 168.0;
/// 选源文件对话框里优先展示的扩展名（仍可选择「所有文件」）。
const SOURCE_EXTENSIONS: [&str; 7] = ["zip", "z01", "z02", "z03", "001", "002", "003"];

const WARNING: &str = "\
⚠ 实验功能：仅处理本机 NTFS 上未加密、只使用「存储」或 Deflate 的 ZIP，请先完整备份原包。\n\
支持单卷、按字节切分与传统分卷，含常见 ZIP64 与校验通过的数据描述符（普通与 ZIP64）。\n\
不支持扩展 ZIP64 结束记录（扩展 Zip64 EOCD），也不支持 7Z/RAR 及其分卷；遇到这些情况请改用普通解压（普通解压不会删除原包）。\n\
每个文件（可选的分块模式为每一块）写完并校验后才永久释放对应数据；全部完成后逐卷永久删除原卷（不经回收站），部分失败请按提示核对。\n\
中途取消或出错后原包可能已无法正常使用；请原样保留全部原卷、已解文件、.newzip-part-* 与 .newzip-recovery 再选「继续」。\n\
仍需逐次输入确认词，并核对源、卷清单与最终目标。";

const RECOVERY_HINT: &str = "\
如何恢复：\
\n• 不要删除、移动或改名任何一个分卷、输出目录中的 .newzip-recovery、.newzip-part-* 以及已经解出的文件。\
\n• 中断后整组卷通常已无法正常打开，这是预期结果，普通解压工具无法修复。\
\n• 重新打开「文件 → 省空间解压 ZIP…」，选择「继续」，再选中含 .newzip-recovery 的输出目录。\
\n• 继续时仍然要按同样的入口重新选择源，向导会重新枚举并显示全部原卷、最终目标与总卷数。\
\n• 续解必须选择与中断前相同的分块开关；切换开关同样会清空确认词，需要重新授权。\
\n• 只有重新输入对应确认词（单卷「释放原包」、多卷「释放全部分卷」）后才会继续。";

/// 向导与后台任务的全部状态；生命周期跟随一次菜单操作，从不持久化。
#[derive(Default)]
pub(super) struct Space {
    /// 向导或结果页；`None` 表示未打开。
    ui: Option<Wizard>,
    /// 正在后台执行的释放任务。
    job: Option<Job>,
}

impl Space {
    /// 向导、结果页或后台任务存在时为真，用于阻止其它操作。
    pub(super) fn active(&self) -> bool {
        self.ui.is_some() || self.job.is_some()
    }
}

/// 向导状态。每次打开都新建，确认短语在建时为空。
struct Wizard {
    mode: Mode,
    /// 用户选择的入口文件：首卷、尾卷 `.zip`、任意 `.zNN` 或 `.zip.001` 都可以。
    archive: Option<PathBuf>,
    /// 选源后一次性枚举并缓存的完整卷清单（绝对路径，按库给出的顺序）。
    volumes: Vec<PathBuf>,
    /// 枚举卷清单时的错误；存在时不允许开始。
    volumes_error: Option<String>,
    /// 首次解压时用户选择的父文件夹。
    parent: Option<PathBuf>,
    /// 最终目标目录：首次解压由父文件夹推导，续解由用户选择。
    target: Option<PathBuf>,
    confirm: String,
    /// 「存储方式的大文件分块释放（实验性）」开关；默认关闭。
    streaming: bool,
    /// 授权快照：确认短语被接受时界面上展示的确切范围。
    approval: Option<Approval>,
    error: Option<String>,
    finished: Option<Outcome>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    New,
    Resume,
}

/// 一次授权对应的确切范围。任何一项变化都会让授权失效，旧短语绝不能隐式
/// 扩大范围（例如把只显示过首卷的授权扩大到后来才出现的分卷）。
#[derive(Clone)]
struct Approval {
    volumes: Vec<PathBuf>,
    dest: PathBuf,
    mode: Mode,
    /// 分块释放开关也是授权范围的一部分：切换后必须重新确认。
    streaming: bool,
}

impl Approval {
    /// 逐项核对范围：卷清单、最终目标、方式与分块开关全部一致才算同一次授权。
    fn same_scope(&self, other: &Self) -> bool {
        self.volumes == other.volumes
            && self.dest == other.dest
            && self.mode == other.mode
            && self.streaming == other.streaming
    }
}

/// 通过校验后的开始参数；`approved` 就是之前界面上逐个显示过的那份清单。
#[derive(Debug)]
struct Setup {
    entry: PathBuf,
    approved: Vec<PathBuf>,
    dest: PathBuf,
    resume: bool,
    /// 是否走分块回收入口；只有开启实验开关时才为真。
    streaming: bool,
}

/// 入口文件类型，仅用于界面提示；真正的卷清单以库的枚举结果为准。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SourceKind {
    /// 普通单卷 `.zip`。
    Zip,
    /// 传统跨卷：`.zip` 与 `.z01`/`.z02`…（可从尾卷 `.zip` 或任意 `.zNN` 进入）。
    Split,
    /// 按字节切分：`.zip.001`/`.zip.002`…
    Shards,
}

/// 一次运行结束后的结果页内容。
struct Outcome {
    ok: bool,
    message: String,
}

#[derive(Default)]
struct Progress {
    done: usize,
    total: usize,
    bytes: u64,
}

/// 后台任务失败时的结构化信息：原始文本原样保留，空间不足按错误链里的
/// `io::Error` 判断，绝不解析文本。
struct Failure {
    /// 原始错误的完整文本（`{error:#}`），只展示、不改写。
    message: String,
    /// 错误链里是否有结构化的磁盘空间不足信号。
    disk_full: bool,
    /// 是否由后台任务正常返回；线程意外断线时为假，一律走原保护策略。
    returned: bool,
}

impl Failure {
    /// 后台任务正常返回的错误：原文本原样保留，空间不足按结构化错误链判断。
    fn from_error(error: &anyhow::Error) -> Self {
        Self {
            message: format!("{error:#}"),
            disk_full: disk_full_in_chain(error),
            returned: true,
        }
    }

    /// 后台线程意外断线：没有可信原因，只能按未知情形走原有的保护策略。
    fn disconnected() -> Self {
        Self {
            message: "后台任务意外结束，没有返回结果。请保留全部原卷、输出目录与 .newzip-recovery 后重新选择「继续」"
                .to_owned(),
            disk_full: false,
            returned: false,
        }
    }
}

/// 后台任务句柄。进度与取消标记与线程共享，结果通过通道回传。
struct Job {
    /// 用户选择的入口文件，仅用于显示。
    entry: PathBuf,
    /// 本次任务实际批准的全部原卷；结束时也用它判断是否需要清空当前列表。
    volumes: Vec<PathBuf>,
    dest: PathBuf,
    /// 本次是否续解：续解失败一律沿用原有的保护与清理策略。
    resume: bool,
    /// 本次任务是否开启了分块释放，仅用于界面提示。
    streaming: bool,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
    rx: Receiver<Result<u64, Failure>>,
    cancelling: bool,
}

impl Job {
    fn snapshot(&self) -> Progress {
        let slot = self
            .progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Progress {
            done: slot.done,
            total: slot.total,
            bytes: slot.bytes,
        }
    }
}

impl Wizard {
    fn new() -> Self {
        Self {
            mode: Mode::New,
            archive: None,
            volumes: Vec::new(),
            volumes_error: None,
            parent: None,
            target: None,
            confirm: String::new(),
            streaming: false,
            approval: None,
            error: None,
            finished: None,
        }
    }

    fn result(ok: bool, message: String) -> Self {
        Self {
            finished: Some(Outcome { ok, message }),
            ..Self::new()
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.parent = None;
        self.target = None;
        self.error = None;
        self.clear_confirmation();
    }

    /// 切换分块开关：它改变实际执行方式，因此必须清空确认词与旧授权。
    fn set_streaming(&mut self, enabled: bool) {
        if self.streaming == enabled {
            return;
        }
        self.streaming = enabled;
        self.error = None;
        self.clear_confirmation();
    }

    /// 清空已输入的确认短语与授权快照。任何会改变范围的操作都必须调用它。
    fn clear_confirmation(&mut self) {
        self.confirm.clear();
        self.approval = None;
    }

    /// 首次解压模式下，源入口或父文件夹变化后重新推导最终子文件夹。
    fn refresh_target(&mut self) {
        if self.mode != Mode::New {
            return;
        }
        let target = match (&self.archive, &self.parent) {
            (Some(archive), Some(parent)) => Some(new_target(parent, archive)),
            _ => None,
        };
        if self.target != target {
            self.target = target;
            self.clear_confirmation();
        }
    }

    /// 选择入口文件：清空旧授权与旧卷清单，然后只枚举一次卷列表。
    fn select_source(&mut self, path: PathBuf) {
        self.archive = Some(path);
        self.volumes.clear();
        self.volumes_error = None;
        self.error = None;
        self.clear_confirmation();
        self.refresh_target();
        self.enumerate_volumes();
    }

    /// 只枚举一次并缓存卷清单；运行期间绝不重新枚举，授权传送的就是这份清单。
    fn enumerate_volumes(&mut self) {
        let Some(entry) = self.archive.clone() else {
            return;
        };
        match volume_paths(&entry) {
            Ok(list) => {
                self.volumes = normalize_volumes(&entry, list);
                self.volumes_error = None;
            }
            Err(error) => {
                self.volumes.clear();
                self.volumes_error = Some(with_format_hint(&entry, format!("{error:#}")));
            }
        }
        self.clear_confirmation();
    }

    /// 当前界面展示的授权范围；缺少卷清单或最终目标时不存在可授权范围。
    fn scope(&self) -> Option<Approval> {
        let dest = self.target.clone()?;
        if self.volumes.is_empty() {
            return None;
        }
        Some(Approval {
            volumes: self.volumes.clone(),
            dest,
            mode: self.mode,
            streaming: self.streaming,
        })
    }

    /// 按当前短语与当前范围重算授权快照；短语或范围任一变化都会让旧授权失效。
    fn authorize(&mut self) {
        self.approval = match self.scope() {
            Some(scope) => {
                let phrase = required_phrase(scope.volumes.len());
                confirmation_ok(&self.confirm, phrase).then_some(scope)
            }
            None => None,
        };
    }
}

/// 菜单动作入口：只打开向导，不读取当前压缩包，也不预填任何路径。
pub(super) fn open(app: &mut App, ctx: &egui::Context) {
    if app.more.space.active() {
        return;
    }
    app.more.space.ui = Some(Wizard::new());
    app.error = false;
    app.status = "省空间解压：请选择源 ZIP（或分卷）与最终目标".to_owned();
    ctx.request_repaint();
}

/// 每帧调用：先接收后台结果，再绘制向导、结果页或运行进度。
pub(super) fn show(app: &mut App, ctx: &egui::Context) {
    poll(app, ctx);
    if let Some(mut wizard) = app.more.space.ui.take() {
        if wizard_ui(app, ctx, &mut wizard) {
            app.more.space.ui = Some(wizard);
        }
        return;
    }
    if app.more.space.job.is_some() {
        running_ui(app, ctx);
    }
}

fn poll(app: &mut App, ctx: &egui::Context) {
    let Some(job) = app.more.space.job.take() else {
        return;
    };
    let result = match job.rx.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => {
            app.more.space.job = Some(job);
            return;
        }
        Err(TryRecvError::Disconnected) => Err(Failure::disconnected()),
    };

    let progress = job.snapshot();
    let volumes = job.volumes.len();
    // 只有首次运行、零完成、零释放且最终目标从未创建时才认定原卷尚未开始改动；
    // 此时保留当前列表、不提示续解。其余不确定情形一律沿用原来的清理策略。
    let untouched = untouched_first_run(&result, &progress, job.resume, &job.dest);
    let cleared = !untouched && clear_if_current(app, ctx, &job.volumes);
    let (ok, status, detail) = match result {
        Ok(bytes) => (
            true,
            format!("省空间解压完成：实际释放 {}", human_bytes(bytes)),
            format!(
                "省空间解压已完成。\n\n已完成 {}/{} 项，实际释放空间：{}（{bytes} 字节）。\n已确认的 {volumes} 个原卷都已自动永久删除，不经过回收站，无法撤销。\n请先确认解压结果完整，再决定如何处理你自己的备份。",
                progress.done,
                progress.total,
                human_bytes(bytes)
            ),
        ),
        Err(failure) => (
            false,
            if untouched {
                "省空间解压未完成：本次尚未创建输出，请核对磁盘空间与错误原因后重试".to_owned()
            } else {
                "省空间解压未完成，请按提示保留恢复数据".to_owned()
            },
            failure_detail(&failure, &progress, volumes, untouched, &job.dest),
        ),
    };

    let detail = if cleared {
        format!("{detail}\n\n当前列表已清空：列表中的压缩包正是这组被改动的原卷之一。")
    } else {
        detail
    };
    app.status = status;
    app.error = !ok;
    app.more.space.ui = Some(Wizard::result(ok, detail));
    ctx.request_repaint();
}

/// 首次运行在创建最终目标之前就失败：非续解、没有任何条目完成、没有释放任何
/// 空间，且 `symlink_metadata(dest)` 明确返回 `NotFound`。三者缺一就按未知情形
/// 处理，绝不猜测。`Ok` 结果或后台线程断线同样不属于这一情形。
fn untouched_first_run(
    result: &Result<u64, Failure>,
    progress: &Progress,
    resume: bool,
    dest: &Path,
) -> bool {
    let Err(failure) = result else {
        return false;
    };
    if resume || !failure.returned {
        return false;
    }
    if progress.done != 0 || progress.bytes != 0 {
        return false;
    }
    matches!(std::fs::symlink_metadata(dest), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// 失败说明：原始错误文本原样保留。首次运行尚未创建输出时只提示核对磁盘空间
/// 与错误原因、重新走一次「首次解压」，绝不提示续解；其余情形沿用恢复提示。
fn failure_detail(
    failure: &Failure,
    progress: &Progress,
    volumes: usize,
    untouched: bool,
    dest: &Path,
) -> String {
    let mut detail = format!(
        "省空间解压未完成（已完成 {}/{} 项，实际释放 {}；共 {volumes} 个原卷）：\n{}\n",
        progress.done,
        progress.total,
        human_bytes(progress.bytes),
        failure.message
    );
    if untouched {
        detail.push_str("\n本次没有任何条目完成，也没有释放任何空间，最终目标尚未创建。\n");
        if failure.disk_full {
            detail.push_str(
                "磁盘空间不足。请至少为下一个文件或分块腾出空间，并预留文件系统所需的余量。后续条目可能需要更多空间。\n",
            );
        }
        detail.push_str(
            "• 请核对上面的错误原因，并检查最终目标所在磁盘的可用空间。\n\
             • 处理后重新选择「首次解压」，重新确认源、父文件夹与确认词后再试一次。\n\
             • 当前列表保持不变；本次没有创建输出目录，也没有完成任何条目。\n",
        );
        detail.push_str(&format!("• 输出路径：{}", dest.display()));
        return detail;
    }
    if failure.disk_full {
        detail.push_str(&disk_full_hint(dest));
    }
    detail.push('\n');
    detail.push_str(RECOVERY_HINT);
    detail
}

/// 磁盘空间不足的简短提示：给出需要腾出空间与输出路径；只有输出目录里确实已有
/// `.newzip-recovery` 时才提示按同样模式续解，并明确要求保留全部原卷与输出。
fn disk_full_hint(dest: &Path) -> String {
    let mode_hint = if has_recovery_marker(dest) {
        "该输出目录已有 .newzip-recovery：请原样保留所有原卷、已解文件与 .newzip-part-*，腾出空间后选择「继续」，并按与本次相同的分块开关重新输入确认词。"
    } else {
        "请原样保留所有原卷与已解文件，腾出空间后重新确认再试。"
    };
    format!(
        "磁盘空间不足。请至少为下一个文件或分块腾出空间，并预留文件系统所需的余量。后续条目可能需要更多空间。\n输出路径：{}\n{mode_hint}\n",
        dest.display()
    )
}

/// 输出目录里是否已有续解标记；只读检查，绝不创建或修改任何内容。
fn has_recovery_marker(dest: &Path) -> bool {
    dest.join(RECOVERY_MARKER).exists()
}

/// 从 anyhow 错误链里找出结构化的磁盘空间不足信号：只认 `io::Error` 的错误码与
/// 错误类型，绝不从错误文本里猜。
fn disk_full_in_chain(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<io::Error>().is_some_and(is_disk_full))
}

/// `StorageFull` 是跨平台的标准错误类型；Windows 上再认两个原始错误码
/// （39 = 句柄所在磁盘已满，112 = 磁盘空间不足）。
fn is_disk_full(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(windows)]
    {
        const ERROR_HANDLE_DISK_FULL: i32 = 39;
        const ERROR_DISK_FULL: i32 = 112;
        if let Some(code) = error.raw_os_error()
            && (code == ERROR_HANDLE_DISK_FULL || code == ERROR_DISK_FULL)
        {
            return true;
        }
    }
    false
}

/// 只清空「正是这组原卷之一」的列表，其它包保持原样。
fn clear_if_current(app: &mut App, ctx: &egui::Context, volumes: &[PathBuf]) -> bool {
    let Some(current) = app.archive.clone() else {
        return false;
    };
    if !volumes
        .iter()
        .any(|volume| same_file_path(&current, volume))
    {
        return false;
    }
    app.archive = None;
    app.files.clear();
    app.browser.clear_archive();
    app.prefs.codepage = 0;
    app.sync_title(ctx);
    true
}

fn wizard_ui(app: &mut App, ctx: &egui::Context, wizard: &mut Wizard) -> bool {
    if wizard.finished.is_some() {
        result_ui(ctx, wizard)
    } else {
        setup_ui(app, ctx, wizard)
    }
}

#[derive(Default)]
struct Flags {
    pick_source: bool,
    pick_parent: bool,
    pick_target: bool,
    start: bool,
    close: bool,
}

fn setup_ui(app: &mut App, ctx: &egui::Context, wizard: &mut Wizard) -> bool {
    let mut flags = Flags::default();
    // 先按当前状态重算一次，绘制的门槛与真实开始条件始终一致。
    wizard.authorize();
    let multi = wizard.volumes.len() > 1;
    let phrase = required_phrase(wizard.volumes.len());

    let _ = egui::Modal::new(egui::Id::new("newzip_space_wizard")).show(ctx, |ui| {
        ui.set_min_width(560.0);
        ui.set_max_width(720.0);
        header(ui);

        // 上半部分整体可滚动：小窗口下逐项压缩高度，按钮行始终留在底部可见。
        let body_height = (ctx.content_rect().height() * 0.58).clamp(120.0, 560.0);
        let _ = egui::ScrollArea::vertical()
            .id_salt("newzip_space_setup_body")
            .max_height(body_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("方式：").size(13.0).color(NAVY));
                    if ui
                        .radio(
                            wizard.mode == Mode::New,
                            "首次解压（选父文件夹，自动新建最终子文件夹）",
                        )
                        .clicked()
                    {
                        wizard.set_mode(Mode::New);
                    }
                    if ui
                        .radio(
                            wizard.mode == Mode::Resume,
                            "继续（选已有的含 .newzip-recovery 目录）",
                        )
                        .clicked()
                    {
                        wizard.set_mode(Mode::Resume);
                    }
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.add(secondary_button("选择源 ZIP 或分卷…")).clicked() {
                        flags.pick_source = true;
                    }
                    match wizard.mode {
                        Mode::New => {
                            if ui.add(secondary_button("选择父文件夹…")).clicked() {
                                flags.pick_parent = true;
                            }
                        }
                        Mode::Resume => {
                            if ui
                                .add(secondary_button("选择含 .newzip-recovery 的目录…"))
                                .clicked()
                            {
                                flags.pick_target = true;
                            }
                        }
                    }
                });

                ui.add_space(6.0);
                path_row(
                    ui,
                    "源入口（完整路径）：",
                    wizard.archive.as_deref(),
                    "（尚未选择；.zip、.z01/.z02…、.zip.001/.002… 均可作为入口）",
                );

                ui.add_space(4.0);
                volume_section(ui, ctx, wizard);

                ui.add_space(4.0);
                let empty_hint = match wizard.mode {
                    Mode::New => "（选择源与父文件夹后自动生成，不会覆盖已有目录）",
                    Mode::Resume => "（请选择已有的含 .newzip-recovery 目录）",
                };
                path_row(
                    ui,
                    "最终目标（完整路径）：",
                    wizard.target.as_deref(),
                    empty_hint,
                );

                ui.add_space(6.0);
                let mut streaming = wizard.streaming;
                if ui
                    .checkbox(
                        &mut streaming,
                        RichText::new("存储方式的大文件分块释放（实验性）")
                            .size(12.5)
                            .color(NAVY),
                    )
                    .changed()
                {
                    wizard.set_streaming(streaming);
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "默认关闭。仅对单个 ≥64 MiB 的存储条目按 16 MiB 分块，写完一块并校验才永久回收对应数据；Deflate 与小文件仍整项完成后回收。续解须选相同模式；切换会清空确认词。",
                        )
                        .size(12.0)
                        .color(MUTED),
                    )
                    .wrap(),
                );

                ui.add_space(8.0);
                let prompt = if multi {
                    format!(
                        "当前共 {} 个原卷，全部会被按项回收并在完成后一起永久删除。为确认风险，请在下框原样输入「{phrase}」后开始。",
                        wizard.volumes.len()
                    )
                } else {
                    format!(
                        "为确认风险，请在下框原样输入「{phrase}」后开始（每次打开都要重新输入，不会记住）"
                    )
                };
                ui.add(egui::Label::new(RichText::new(prompt).size(12.5).color(NAVY)).wrap());
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "源、卷清单、最终目标、方式或分块开关一旦改变，已输入的确认词会立即清空，必须重新输入。",
                        )
                        .size(12.0)
                        .color(MUTED),
                    )
                    .wrap(),
                );
                ui.add_space(2.0);
                let _ = ui.add(
                    egui::TextEdit::singleline(&mut wizard.confirm)
                        .hint_text(phrase)
                        .desired_width(220.0),
                );

                if let Some(error) = &wizard.error {
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(RichText::new(error.as_str()).size(12.0).color(ERROR))
                            .wrap(),
                    );
                }
            });

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            let gate = ready_setup(wizard);
            if AVAILABLE {
                let label = if multi {
                    "开始（永久释放全部分卷）"
                } else {
                    "开始（永久释放原包）"
                };
                let start = primary_button(label);
                if ui
                    .add_enabled(gate.is_ok(), start)
                    .on_hover_text(
                        "只有源、全部原卷、最终目标、分块开关与确认短语都满足时才能开始",
                    )
                    .clicked()
                {
                    flags.start = true;
                }
            } else {
                ui.label(
                    RichText::new("此功能仅在 Windows 桌面版可用")
                        .size(12.5)
                        .strong()
                        .color(ERROR),
                );
            }
            if let Err(reason) = &gate {
                ui.add(
                    egui::Label::new(RichText::new(reason.as_str()).size(12.0).color(MUTED)).wrap(),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(secondary_button("关闭")).clicked() {
                    flags.close = true;
                }
            });
        });
    });

    if flags.pick_source {
        let picked = crate::file_dialog()
            .set_title("选择要省空间解压的源 ZIP 或分卷（尾卷 .zip、任意 .zNN、.zip.001 均可）")
            .add_filter("ZIP 与分卷", &SOURCE_EXTENSIONS[..])
            .add_filter("所有文件", &["*"][..])
            .pick_file();
        if let Some(path) = picked {
            wizard.select_source(path);
        }
        ctx.request_repaint();
    }

    if flags.pick_parent {
        let picked = crate::file_dialog()
            .set_title("选择存放输出的父文件夹（会自动新建最终子文件夹）")
            .pick_folder();
        if let Some(parent) = picked {
            wizard.parent = Some(parent);
            wizard.error = if wizard.archive.is_none() {
                Some("请先选择源 ZIP 或分卷，再选择父文件夹以生成最终子文件夹".to_owned())
            } else {
                None
            };
            wizard.clear_confirmation();
            wizard.refresh_target();
        }
        ctx.request_repaint();
    }

    if flags.pick_target {
        let picked = crate::file_dialog()
            .set_title("选择含 .newzip-recovery 的输出目录")
            .pick_folder();
        if let Some(dir) = picked {
            wizard.clear_confirmation();
            match ensure_resume_dir(&dir) {
                Ok(()) => {
                    wizard.target = Some(dir);
                    wizard.error = None;
                }
                Err(reason) => {
                    wizard.target = None;
                    wizard.error = Some(reason);
                }
            }
        }
        ctx.request_repaint();
    }

    // 选择可能刚刚改变范围：按新范围重算，旧授权在这里彻底失效。
    wizard.authorize();

    if flags.start {
        match ready_setup(wizard) {
            Ok(setup) => {
                begin(app, ctx, setup);
                return false;
            }
            Err(reason) => wizard.error = Some(reason),
        }
    }

    !flags.close
}

fn result_ui(ctx: &egui::Context, wizard: &mut Wizard) -> bool {
    let Some(outcome) = wizard.finished.as_ref() else {
        return true;
    };
    let (ok, message) = (outcome.ok, outcome.message.clone());
    let mut close = false;

    let _ = egui::Modal::new(egui::Id::new("newzip_space_result")).show(ctx, |ui| {
        ui.set_min_width(520.0);
        ui.set_max_width(700.0);
        ui.label(
            RichText::new(if ok {
                "省空间解压已完成"
            } else {
                "省空间解压未完成"
            })
            .size(17.0)
            .strong()
            .color(if ok { NAVY } else { ERROR }),
        );
        ui.add_space(6.0);
        let _ = egui::ScrollArea::vertical()
            .id_salt("newzip_space_result_body")
            .max_height((ctx.content_rect().height() * 0.4).clamp(120.0, 320.0))
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(RichText::new(message.as_str()).size(12.5).color(if ok {
                        NAVY
                    } else {
                        ERROR
                    }))
                    .wrap(),
                );
            });
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        if ui.add(secondary_button("关闭")).clicked() {
            close = true;
        }
    });

    // 回车或 Esc 与点「关闭」等价：结果已经显示过，关闭只是继续操作。
    if !close
        && ctx.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Escape)
        })
    {
        close = true;
    }

    !close
}

fn running_ui(app: &mut App, ctx: &egui::Context) {
    let Some(job) = app.more.space.job.as_ref() else {
        return;
    };
    let progress = job.snapshot();
    let cancelling = job.cancelling;
    let entry = job.entry.clone();
    let volumes = job.volumes.clone();
    let dest = job.dest.clone();
    let streaming = job.streaming;

    let mut cancel = false;
    let _ = egui::Modal::new(egui::Id::new("newzip_space_running")).show(ctx, |ui| {
        ui.set_min_width(520.0);
        ui.set_max_width(700.0);
        ui.label(
            RichText::new("正在省空间解压 ZIP（实验性）")
                .size(17.0)
                .strong()
                .color(NAVY),
        );
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(if streaming {
                    "模式：分块释放（仅存储方式下单个 ≥64 MiB 的条目按 16 MiB 分块，逐块校验后再回收）"
                } else {
                    "模式：整项回收（每个文件整项完成并校验后才回收）"
                })
                .size(12.0)
                .color(NAVY),
            )
            .wrap(),
        );
        ui.add_space(2.0);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "正在后台回收整组原卷的数据。请勿关闭程序，也不要移动或改名任何分卷、输出目录、.newzip-recovery 与 .newzip-part-*；各卷的文件名会保留到全部完成，之后一起永久删除。",
                )
                .size(12.0)
                .color(ERROR),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        path_row(ui, "源入口（完整路径）：", Some(entry.as_path()), "");
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "本次已确认的原卷（共 {} 个；运行期间不会重新生成授权清单）：",
                volumes.len()
            ))
            .size(12.0)
            .strong()
            .color(NAVY),
        );
        volume_scroll(ui, ctx, "newzip_space_running_volumes", &volumes);
        ui.add_space(4.0);
        path_row(ui, "最终目标（完整路径）：", Some(dest.as_path()), "");
        ui.add_space(10.0);
        let fraction = progress_fraction(progress.done, progress.total);
        ui.add(
            egui::ProgressBar::new(fraction)
                .desired_width(ui.available_width()),
        );
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(progress_text(&progress))
                    .size(12.0)
                    .strong()
                    .color(NAVY),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        if cancelling {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "已请求取消，正在等待当前项（分块模式为当前块）安全结束；整组卷可能已无法正常使用，请保留全部原卷与输出。",
                    )
                    .size(12.0)
                    .color(ERROR),
                )
                .wrap(),
            );
        } else if ui.add(secondary_button("取消（保留恢复数据）")).clicked() {
            cancel = true;
        }
    });

    if cancel {
        if let Some(job) = app.more.space.job.as_mut() {
            job.cancel.store(true, Ordering::SeqCst);
            job.cancelling = true;
        }
        app.error = false;
        app.status = "已请求取消省空间解压；请保留全部原卷、输出目录与 .newzip-recovery".to_owned();
    }
    // 后台线程也会请求重绘；这里再兜底一次，避免进度条长时间不刷新。
    ctx.request_repaint_after(Duration::from_millis(120));
}

fn begin(app: &mut App, ctx: &egui::Context, setup: Setup) {
    let Setup {
        entry,
        approved,
        dest,
        resume,
        streaming,
    } = setup;
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(Mutex::new(Progress::default()));
    let (tx, rx) = channel();

    let thread_cancel = Arc::clone(&cancel);
    let thread_progress = Arc::clone(&progress);
    let thread_ctx = ctx.clone();
    let thread_entry = entry.clone();
    let thread_approved = approved.clone();
    let thread_dest = dest.clone();

    std::thread::spawn(move || {
        let result = run_reclaim(
            &thread_entry,
            &thread_approved,
            &thread_dest,
            resume,
            streaming,
            thread_cancel.as_ref(),
            |done, total, bytes| {
                let mut slot = thread_progress
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                slot.done = done;
                slot.total = total;
                slot.bytes = bytes;
                drop(slot);
                thread_ctx.request_repaint();
            },
        );
        let _ = tx.send(result.map_err(|error| Failure::from_error(&error)));
        thread_ctx.request_repaint();
    });

    app.more.space.job = Some(Job {
        entry,
        volumes: approved,
        dest,
        resume,
        streaming,
        cancel,
        progress,
        rx,
        cancelling: false,
    });
    app.error = false;
    app.status = "正在省空间解压 ZIP…".to_owned();
    ctx.request_repaint();
}

/// 库接口的唯一调用点。`approved` 是此前实际展示过的原卷清单；空清单一律拒绝。
/// 关闭分块开关时单卷沿用 `run`、多卷走 `run_volumes`；开启时单卷与多卷都只走
/// `run_streaming_volumes`，其签名与 `run_volumes` 相同。
#[cfg(all(windows, feature = "gui"))]
#[allow(clippy::too_many_arguments)]
fn run_reclaim(
    entry: &Path,
    approved: &[PathBuf],
    dest: &Path,
    resume: bool,
    streaming: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(usize, usize, u64),
) -> anyhow::Result<u64> {
    if approved.is_empty() {
        return Err(anyhow::anyhow!("没有可释放的原卷清单，未做任何改动"));
    }
    if streaming {
        return newzip::reclaim::run_streaming_volumes(
            entry, approved, dest, resume, cancel, progress,
        );
    }
    match approved {
        [single] => newzip::reclaim::run(single, dest, resume, cancel, progress),
        many => newzip::reclaim::run_volumes(entry, many, dest, resume, cancel, progress),
    }
}

/// 非 Windows GUI 构建：明确报告不可用，绝不触碰任何文件。
#[cfg(not(all(windows, feature = "gui")))]
#[allow(clippy::too_many_arguments)]
fn run_reclaim(
    entry: &Path,
    approved: &[PathBuf],
    dest: &Path,
    resume: bool,
    streaming: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(usize, usize, u64),
) -> anyhow::Result<u64> {
    let _ = (entry, approved, dest, resume, streaming, cancel, progress);
    Err(anyhow::anyhow!(
        "省空间解压只在 Windows 桌面版可用，本机构建未启用该实验功能"
    ))
}

/// 只在选源时调用一次；结果会缓存到 [`Wizard::volumes`]。
#[cfg(all(windows, feature = "gui"))]
fn volume_paths(entry: &Path) -> anyhow::Result<Vec<PathBuf>> {
    newzip::reclaim::volume_paths(entry)
}

/// 非 Windows GUI 构建没有该接口，明确报告不可用。
#[cfg(not(all(windows, feature = "gui")))]
fn volume_paths(_entry: &Path) -> anyhow::Result<Vec<PathBuf>> {
    Err(anyhow::anyhow!(
        "省空间解压只在 Windows 桌面版可用，本机构建未启用该实验功能"
    ))
}

// ---------------------------------------------------------------------------
// 状态判定（纯函数，便于测试）
// ---------------------------------------------------------------------------

/// 首次解压的最终目录：父文件夹下按源包名新建，重名时自动避让。
fn new_target(parent: &Path, archive: &Path) -> PathBuf {
    super::actions::unique_dir(parent, &folder_base(archive))
}

/// 输出文件夹名按入口主名推导；按字节切分的入口（`包.zip.001`）先去掉尾部
/// 的 `.zip`，避免把分片扩展名带进输出目录名。
fn folder_base(archive: &Path) -> String {
    let stem = archive
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem.trim();
    let stem = if stem.len() > 4 && stem.to_ascii_lowercase().ends_with(".zip") {
        &stem[..stem.len() - 4]
    } else {
        stem
    };
    let stem = stem.trim();
    if stem.is_empty() {
        "省空间解压".to_owned()
    } else {
        format!("{stem} 省空间解压")
    }
}

/// 续解目录必须已经存在，且含有 `.newzip-recovery` 标记。
fn ensure_resume_dir(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("输出目录不存在或不是文件夹：{}", dir.display()));
    }
    if !dir.join(RECOVERY_MARKER).exists() {
        return Err(format!(
            "该目录没有 {RECOVERY_MARKER}，不是可继续的省空间解压输出目录：{}",
            dir.display()
        ));
    }
    Ok(())
}

/// 单卷用「释放原包」，多卷用「释放全部分卷」：短语必须与当前范围一致。
fn required_phrase(volumes: usize) -> &'static str {
    if volumes > 1 {
        CONFIRM_ALL_PHRASE
    } else {
        CONFIRM_PHRASE
    }
}

fn confirmation_ok(text: &str, phrase: &str) -> bool {
    text.trim() == phrase
}

/// 入口扩展名分类：只接管 ZIP 家族，`.7z.001` 等其它格式的分卷一律不接管。
fn classify_source(path: &Path) -> Option<SourceKind> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if extension == "zip" {
        return Some(SourceKind::Zip);
    }
    if let Some(digits) = extension.strip_prefix('z')
        && digits.len() == 2
        && digits.chars().all(|digit| digit.is_ascii_digit())
    {
        return Some(SourceKind::Split);
    }
    let shard =
        (3..=4).contains(&extension.len()) && extension.chars().all(|digit| digit.is_ascii_digit());
    if shard
        && path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.to_ascii_lowercase().ends_with(".zip"))
    {
        return Some(SourceKind::Shards);
    }
    None
}

/// 误选 7Z/RAR（含其按字节切分的分卷）时，在原始错误末尾追加具体解释与普通
/// 解压建议；其它格式保持错误原文不变。只按文件名判断格式，不解析错误文本。
fn with_format_hint(path: &Path, message: String) -> String {
    match foreign_format(path) {
        Some(kind) => format!(
            "{message}\n本向导只处理 ZIP 与其分卷；{kind} 是完全不同的格式，省空间解压不支持 {kind} 及其分卷。请改用普通解压（不会删除原包）：先完整解压到目标目录，确认结果无误后再自行处理原包。"
        ),
        None => message,
    }
}

/// 入口文件是否属于本向导明确不支持的 7Z/RAR 家族（含 `.7z.001` 这类分卷）。
fn foreign_format(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let shard =
        (3..=4).contains(&extension.len()) && extension.chars().all(|digit| digit.is_ascii_digit());
    let name = if shard {
        path.file_stem()?.to_str()?.to_ascii_lowercase()
    } else {
        path.file_name()?.to_str()?.to_ascii_lowercase()
    };
    if name.ends_with(".7z") {
        Some("7Z")
    } else if name.ends_with(".rar") {
        Some("RAR")
    } else {
        None
    }
}

/// 界面上的开始条件：源、全部原卷、最终目标、分块开关、确认短语与授权快照都
/// 满足才返回可执行参数；`approved` 直接取缓存的清单，绝不在运行时重新枚举。
fn ready_setup(wizard: &Wizard) -> Result<Setup, String> {
    let entry = wizard
        .archive
        .clone()
        .ok_or_else(|| "请先选择源 ZIP 或分卷".to_owned())?;
    if !entry.is_file() {
        return Err(format!("源入口不存在或不是文件：{}", entry.display()));
    }
    if classify_source(&entry).is_none() {
        return Err(with_format_hint(
            &entry,
            "只支持 .zip、传统分卷（.zip 与 .z01/.z02…）以及按字节切分的 .zip.001/.002…；\
             .7z.001 等其它格式的分卷不接管"
                .to_owned(),
        ));
    }
    if let Some(error) = &wizard.volumes_error {
        return Err(format!("无法枚举原卷，未做任何改动：{error}"));
    }
    if wizard.volumes.is_empty() {
        return Err("尚未枚举到原卷，请重新选择源文件".to_owned());
    }
    if let Some(missing) = wizard.volumes.iter().find(|volume| !volume.is_file()) {
        return Err(format!(
            "原卷不存在或不是文件，请重新选择源：{}",
            missing.display()
        ));
    }
    let target = wizard.target.clone().ok_or_else(|| match wizard.mode {
        Mode::New => "请选择父文件夹以生成最终子文件夹".to_owned(),
        Mode::Resume => "请选择含 .newzip-recovery 的输出目录".to_owned(),
    })?;
    match wizard.mode {
        Mode::New => {
            if target.exists() {
                return Err(format!(
                    "最终目标已存在，请重新选择父文件夹：{}",
                    target.display()
                ));
            }
        }
        Mode::Resume => ensure_resume_dir(&target)?,
    }
    let phrase = required_phrase(wizard.volumes.len());
    if !confirmation_ok(&wizard.confirm, phrase) {
        return Err(format!("请输入「{phrase}」后才能开始"));
    }
    let scope = wizard
        .scope()
        .ok_or_else(|| "请先完成源与最终目标的选择".to_owned())?;
    if !wizard
        .approval
        .as_ref()
        .is_some_and(|approval| approval.same_scope(&scope))
    {
        return Err(format!(
            "授权已失效：源、卷清单、最终目标、方式或分块开关已变化，请重新输入「{phrase}」"
        ));
    }
    Ok(Setup {
        entry,
        approved: wizard.volumes.clone(),
        dest: target,
        resume: wizard.mode == Mode::Resume,
        streaming: wizard.streaming,
    })
}

/// 让卷清单里的每一条都以绝对路径展示：审阅与授权用的必须是同一份路径。
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
}

/// 规范化一次枚举的结果：转成绝对路径、去掉重复项，保持库给出的顺序；
/// 库返回空列表时回退为入口文件自身。
fn normalize_volumes(entry: &Path, list: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut volumes: Vec<PathBuf> = Vec::with_capacity(list.len());
    for path in list {
        let path = absolute(&path);
        if !volumes.contains(&path) {
            volumes.push(path);
        }
    }
    if volumes.is_empty() {
        volumes.push(absolute(entry));
    }
    volumes
}

#[cfg(windows)]
fn same_file_path(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
}

#[cfg(not(windows))]
fn same_file_path(left: &Path, right: &Path) -> bool {
    left == right
}

fn progress_fraction(done: usize, total: usize) -> f32 {
    if total == 0 {
        return 0.0;
    }
    (done as f32 / total as f32).clamp(0.0, 1.0)
}

fn progress_text(progress: &Progress) -> String {
    format!(
        "已完成 {}/{} 个文件 · 累计释放 {}",
        progress.done,
        progress.total,
        human_bytes(progress.bytes)
    )
}

fn human_bytes(bytes: u64) -> String {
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

// ---------------------------------------------------------------------------
// 界面小工具
// ---------------------------------------------------------------------------

fn header(ui: &mut egui::Ui) {
    ui.label(
        RichText::new("文件 → 省空间解压 ZIP（实验性）")
            .size(17.0)
            .strong()
            .color(NAVY),
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(
            "解压的同时逐项永久释放原包内部数据；支持单卷与分卷，完成后会逐个永久删除所有原卷（逐卷删除可能部分失败）。",
        )
        .size(12.5)
        .color(MUTED),
    );
    ui.add_space(6.0);
    egui::Frame::new()
        .fill(WARN_BG)
        .stroke(egui::Stroke::new(1.0_f32, ERROR))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            let max_height = (ui.ctx().content_rect().height() * 0.22).clamp(72.0, 150.0);
            let _ = egui::ScrollArea::vertical()
                .id_salt("newzip_space_warning")
                .max_height(max_height)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(WARNING).size(12.0).strong().color(ERROR))
                            .wrap(),
                    );
                });
        });
}

/// 卷清单标题、错误与整个列表；列表本身在滚动区里，逐条显示绝对路径。
fn volume_section(ui: &mut egui::Ui, ctx: &egui::Context, wizard: &Wizard) {
    let count = wizard.volumes.len();
    let title = if count == 0 {
        "待永久更改的原卷（尚未枚举）：".to_owned()
    } else {
        format!("待永久更改的原卷（共 {count} 个）：")
    };
    ui.label(RichText::new(title).size(12.0).strong().color(NAVY));
    if let Some(error) = &wizard.volumes_error {
        ui.add(
            egui::Label::new(
                RichText::new(format!("无法枚举原卷：{error}"))
                    .size(12.0)
                    .color(ERROR),
            )
            .wrap(),
        );
        return;
    }
    if count == 0 {
        ui.label(
            RichText::new("（选源后只枚举一次并缓存；运行期间不会重新生成授权清单）")
                .size(12.0)
                .color(MUTED),
        );
        return;
    }
    volume_scroll(ui, ctx, "newzip_space_volume_list", &wizard.volumes);
    let mode_note = if wizard.streaming {
        "分块模式：仅存储方式的单个 ≥64 MiB 条目按 16 MiB 分块回收"
    } else {
        "整项模式：每个文件整项完成并校验后才回收"
    };
    let note = if count > 1 {
        format!(
            "多卷（{mode_note}）；各卷文件名保留到全部完成，最后逐个永久删除（逐卷删除可能部分失败），必须重新输入「释放全部分卷」。"
        )
    } else {
        format!("单卷（{mode_note}）；沿用确认词「释放原包」。")
    };
    ui.add(
        egui::Label::new(RichText::new(note).size(12.0).color(if count > 1 {
            ERROR
        } else {
            MUTED
        }))
        .wrap(),
    );
}

/// 卷清单滚动区：小窗口下自动收缩高度，保证下方确认框与按钮仍可见。
fn volume_scroll(ui: &mut egui::Ui, ctx: &egui::Context, salt: &str, volumes: &[PathBuf]) {
    let max_height = (ctx.content_rect().height() * 0.24).clamp(72.0, VOLUME_LIST_MAX);
    let _ = egui::ScrollArea::vertical()
        .id_salt(salt)
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (index, volume) in volumes.iter().enumerate() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{}. {}", index + 1, volume.display()))
                            .size(12.0)
                            .monospace(),
                    )
                    .wrap(),
                );
            }
        });
}

fn path_row(ui: &mut egui::Ui, title: &str, path: Option<&Path>, empty: &str) {
    ui.label(RichText::new(title).size(12.0).strong().color(NAVY));
    match path {
        Some(path) => {
            ui.add(
                egui::Label::new(
                    RichText::new(path.display().to_string())
                        .size(12.0)
                        .monospace(),
                )
                .wrap(),
            );
        }
        None => {
            ui.label(RichText::new(empty).size(12.0).color(MUTED));
        }
    }
}

fn primary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label).size(13.0).color(WHITE))
        .fill(BLUE)
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::Vec2::new(160.0, 30.0))
}

fn secondary_button(label: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(label).size(12.5).color(NAVY))
        .fill(WHITE)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::Vec2::new(82.0, 30.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"PK\x05\x06").unwrap();
        path
    }

    fn wizard(mode: Mode) -> Wizard {
        let mut wizard = Wizard::new();
        wizard.mode = mode;
        wizard
    }

    /// 造一个已选源、已缓存卷清单、已推导目标的向导（不触碰库接口）。
    fn staged(dir: &Path, entry: &Path, volumes: Vec<PathBuf>) -> Wizard {
        let mut wizard = Wizard::new();
        wizard.archive = Some(entry.to_path_buf());
        wizard.volumes = volumes;
        wizard.parent = Some(dir.to_path_buf());
        wizard.refresh_target();
        wizard
    }

    #[test]
    fn confirmation_words_depend_on_the_volume_count_and_are_never_remembered() {
        assert_eq!(required_phrase(1), CONFIRM_PHRASE);
        assert_eq!(required_phrase(3), CONFIRM_ALL_PHRASE);
        assert!(confirmation_ok(CONFIRM_PHRASE, CONFIRM_PHRASE));
        assert!(confirmation_ok("  释放原包 ", CONFIRM_PHRASE));
        assert!(confirmation_ok("释放全部分卷", CONFIRM_ALL_PHRASE));
        // 单卷不接受多卷短语，多卷也不接受单卷短语。
        assert!(!confirmation_ok(CONFIRM_ALL_PHRASE, CONFIRM_PHRASE));
        assert!(!confirmation_ok(CONFIRM_PHRASE, CONFIRM_ALL_PHRASE));
        for bad in [
            "",
            "释放",
            "释放原包!",
            "释放原包。",
            "q",
            "释放 原包",
            "释放全部分卷 吗",
        ] {
            assert!(!confirmation_ok(bad, CONFIRM_PHRASE), "应拒绝: {bad:?}");
        }
        // 每次打开都是空输入，绝不回填上一次的内容。
        assert!(Wizard::new().confirm.is_empty());
    }

    #[test]
    fn single_volume_starts_only_with_the_original_phrase() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "示例.zip");
        let mut wizard = staged(dir.path(), &archive, vec![archive.clone()]);

        wizard.confirm = CONFIRM_ALL_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_err(), "单卷不接受多卷确认词");

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        let setup = ready_setup(&wizard).unwrap();
        assert_eq!(setup.approved, vec![archive]);
        assert!(!setup.resume);
    }

    #[test]
    fn multi_volume_needs_the_all_volumes_phrase_and_lists_every_path() {
        let dir = tempfile::tempdir().unwrap();
        let first = file(dir.path(), "包.zip");
        let second = file(dir.path(), "包.z01");
        let third = file(dir.path(), "包.z02");
        let volumes = vec![first.clone(), second.clone(), third.clone()];
        let mut wizard = staged(dir.path(), &first, volumes.clone());

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_err(), "多卷不接受单卷确认词");

        wizard.confirm = CONFIRM_ALL_PHRASE.to_owned();
        wizard.authorize();
        let setup = ready_setup(&wizard).unwrap();
        assert_eq!(setup.approved, volumes, "授权必须逐条包含显示过的每个原卷");
        assert_eq!(setup.approved.len(), 3);
    }

    #[test]
    fn stale_authorization_cannot_expand_to_new_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let first = file(dir.path(), "包.zip");
        let second = file(dir.path(), "包.z01");
        let mut wizard = staged(dir.path(), &first, vec![first.clone()]);

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_ok());

        // 卷清单扩大了，但短语没有重新输入：旧授权必须失效。
        wizard.volumes = vec![first.clone(), second.clone()];
        assert!(ready_setup(&wizard).is_err(), "旧授权不能隐式覆盖新增卷");
        wizard.authorize();
        assert!(wizard.approval.is_none());

        // 重新输入正确短语后才允许，并且批准清单与盘上的清单一致。
        wizard.confirm = CONFIRM_ALL_PHRASE.to_owned();
        wizard.authorize();
        let setup = ready_setup(&wizard).unwrap();
        assert_eq!(setup.approved, vec![first, second]);
    }

    #[test]
    fn changing_mode_source_or_target_clears_the_typed_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let mut wizard = staged(dir.path(), &archive, vec![archive.clone()]);
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_ok());

        wizard.set_mode(Mode::Resume);
        assert!(wizard.confirm.is_empty(), "方式改变必须清空确认词");
        assert!(wizard.approval.is_none());

        // 目标改变同样清空。
        let mut wizard = staged(dir.path(), &archive, vec![archive.clone()]);
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        let other = dir.path().join("另一个父文件夹");
        wizard.parent = Some(other);
        wizard.refresh_target();
        assert!(wizard.confirm.is_empty(), "目标改变必须清空确认词");
        assert!(wizard.approval.is_none());
    }

    #[test]
    fn selecting_a_source_resets_paths_and_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let mut wizard = staged(dir.path(), &archive, vec![archive.clone()]);
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(wizard.approval.is_some());

        // 只验证状态复位：条目会尝试枚举一次卷清单，失败的构建（非 Windows）也不会崩溃。
        wizard.select_source(dir.path().join("b.zip"));
        assert!(wizard.confirm.is_empty());
        assert!(wizard.approval.is_none());
        assert_eq!(wizard.archive, Some(dir.path().join("b.zip")));
    }

    #[test]
    fn every_volume_entry_name_is_recognised_but_7z_shards_are_not() {
        for good in ["a.zip", "a.ZIP", "包.zip"] {
            assert_eq!(
                classify_source(Path::new(good)),
                Some(SourceKind::Zip),
                "应接受：{good}"
            );
        }
        for good in ["a.z01", "a.z99", "a.zip.z02", "包.Z01"] {
            assert_eq!(
                classify_source(Path::new(good)),
                Some(SourceKind::Split),
                "应接受：{good}"
            );
        }
        for good in ["a.zip.001", "a.zip.002", "包.zip.0102"] {
            assert_eq!(
                classify_source(Path::new(good)),
                Some(SourceKind::Shards),
                "应接受：{good}"
            );
        }
        for bad in [
            "a.7z.001",
            "a.7z",
            "a.rar",
            "a.zip.7z",
            "a.001",
            "a.z1",
            "a.zip.00001",
        ] {
            assert_eq!(classify_source(Path::new(bad)), None, "不应接管：{bad}");
        }
    }

    #[test]
    fn multi_volume_samples_can_be_entered_from_any_volume() {
        let dir = tempfile::tempdir().unwrap();
        let first = file(dir.path(), "包.zip");
        let second = file(dir.path(), "包.z01");
        let third = file(dir.path(), "包.z02");
        let volumes = vec![first.clone(), second.clone(), third.clone()];

        for entry in [first.clone(), third.clone()] {
            let mut wizard = staged(dir.path(), &entry, volumes.clone());
            wizard.confirm = CONFIRM_ALL_PHRASE.to_owned();
            wizard.authorize();
            let setup = ready_setup(&wizard).unwrap();
            assert_eq!(setup.entry, entry, "允许从任意卷进入");
            assert_eq!(setup.approved, volumes, "批准清单始终是完整卷组");
        }
    }

    #[test]
    fn byte_split_samples_are_accepted_and_missing_volumes_block_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let first = file(dir.path(), "包.zip.001");
        let second = file(dir.path(), "包.zip.002");
        let missing = dir.path().join("包.zip.003");
        let mut wizard = staged(dir.path(), &first, vec![first.clone(), second.clone()]);
        wizard.confirm = CONFIRM_ALL_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_ok());

        wizard.volumes.push(missing.clone());
        wizard.confirm = CONFIRM_ALL_PHRASE.to_owned();
        wizard.authorize();
        let reason = ready_setup(&wizard).unwrap_err();
        assert!(reason.contains("不存在"), "{reason}");
        assert!(reason.contains(&missing.display().to_string()), "{reason}");
    }

    #[test]
    fn empty_or_failed_enumeration_blocks_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let mut wizard = staged(dir.path(), &archive, Vec::new());
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_err(), "没有卷清单不能开始");

        wizard.volumes = vec![archive];
        wizard.volumes_error = Some("测试用的枚举失败".to_owned());
        wizard.authorize();
        let reason = ready_setup(&wizard).unwrap_err();
        assert!(reason.contains("枚举"), "{reason}");
    }

    #[test]
    fn enumerated_volumes_are_absolute_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let first = absolute(&file(dir.path(), "a.zip"));
        let second = absolute(&file(dir.path(), "a.z01"));

        let list = normalize_volumes(&first, vec![first.clone(), second.clone(), first.clone()]);
        assert_eq!(list, vec![first.clone(), second.clone()]);
        assert!(list.iter().all(|path| path.is_absolute()));
        assert_eq!(
            normalize_volumes(&first, Vec::new()),
            vec![first.clone()],
            "空结果回退到入口自身"
        );
    }

    #[test]
    fn current_list_is_reset_when_it_is_any_volume_of_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let first = file(dir.path(), "a.zip");
        let second = file(dir.path(), "a.z01");
        assert!(same_file_path(&first, &first));
        assert!(!same_file_path(&first, &second));
        #[cfg(windows)]
        assert!(
            same_file_path(Path::new("C:/X/A.ZIP"), Path::new("c:/x/a.zip")),
            "Windows 路径大小写不敏感"
        );
    }

    #[test]
    fn first_run_derives_a_new_child_folder_under_the_chosen_parent() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "示例.zip");
        let parent = dir.path().join("out");
        std::fs::create_dir_all(&parent).unwrap();

        let first = new_target(&parent, &archive);
        assert_eq!(first, parent.join("示例 省空间解压"));
        assert!(!first.exists());

        std::fs::create_dir_all(&first).unwrap();
        let second = new_target(&parent, &archive);
        assert_eq!(second, parent.join("示例 省空间解压 (2)"));
        assert!(!second.exists());
    }

    #[test]
    fn resume_requires_an_existing_directory_with_the_recovery_marker() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_resume_dir(dir.path()).is_err(), "没有标记必须拒绝");
        assert!(ensure_resume_dir(&dir.path().join("missing")).is_err());

        std::fs::create_dir_all(dir.path().join(RECOVERY_MARKER)).unwrap();
        assert!(ensure_resume_dir(dir.path()).is_ok());
    }

    #[test]
    fn warning_names_unsupported_extended_zip64_eocd_and_points_to_plain_extraction() {
        assert!(
            WARNING.contains("扩展 ZIP64 结束记录"),
            "WARNING 必须提前说明不支持扩展 Zip64 EOCD：{WARNING}"
        );
        assert!(WARNING.contains("7Z/RAR"), "{WARNING}");
        assert!(WARNING.contains("普通解压"), "{WARNING}");
        // 短句应排在实际回收说明之前，避免用户读到后面才发现不支持。
        let notice = WARNING.find("扩展 ZIP64 结束记录").unwrap();
        let reclaim = WARNING.find("写完并校验后才永久释放").unwrap();
        assert!(notice < reclaim, "说明必须提前出现：{WARNING}");
    }

    #[test]
    fn foreign_formats_get_an_explanation_and_a_plain_extraction_suggestion() {
        for (name, kind) in [
            ("a.7z", "7Z"),
            ("a.7z.001", "7Z"),
            ("a.7z.002", "7Z"),
            ("包.RAR", "RAR"),
            ("包.rar.001", "RAR"),
        ] {
            let path = Path::new(name);
            let text = with_format_hint(path, "无法枚举原卷".to_owned());
            assert!(text.starts_with("无法枚举原卷"), "原始错误必须保留：{text}");
            assert!(text.contains(kind), "必须指明是 {kind}：{text}");
            assert!(text.contains("普通解压"), "必须建议普通解压：{text}");
            assert!(text.contains("不会删除原包"), "{text}");
        }
        // 普通 ZIP 不追加任何多余说明，错误原文原样返回。
        for ok in ["a.zip", "a.z01", "a.zip.001"] {
            assert_eq!(
                with_format_hint(Path::new(ok), "原始错误".to_owned()),
                "原始错误",
                "ZIP 家族不应被加上格式说明：{ok}"
            );
        }
    }

    #[test]
    fn picking_7z_or_rar_as_the_source_reports_the_reason_and_suggests_plain_extraction() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.7z.001", "a.rar"] {
            let entry = dir.path().join(name);
            std::fs::write(&entry, b"not zip").unwrap();
            let mut wizard = Wizard::new();
            wizard.archive = Some(entry);
            wizard.volumes = vec![dir.path().join(name)];
            wizard.parent = Some(dir.path().to_path_buf());
            wizard.confirm = CONFIRM_PHRASE.to_owned();
            wizard.authorize();
            let reason = ready_setup(&wizard).unwrap_err();
            assert!(reason.contains("普通解压"), "{name}：{reason}");
            assert!(reason.contains("不会删除原包"), "{name}：{reason}");
            assert!(
                reason.contains("不接管"),
                "保留原拒绝理由：{name}：{reason}"
            );
        }
    }

    #[test]
    fn non_zip_and_existing_target_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("a.7z");
        std::fs::write(&other, b"7z").unwrap();
        let mut wizard = wizard(Mode::New);
        wizard.archive = Some(other);
        wizard.volumes = vec![dir.path().join("a.7z")];
        wizard.parent = Some(dir.path().to_path_buf());
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_err(), "非 ZIP 必须拒绝");

        let archive = file(dir.path(), "b.zip");
        wizard.archive = Some(archive.clone());
        wizard.volumes = vec![archive.clone()];
        let target = dir.path().join("已存在");
        std::fs::create_dir_all(&target).unwrap();
        wizard.target = Some(target);
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(
            ready_setup(&wizard).is_err(),
            "首次解压的目标已存在必须拒绝"
        );
    }

    #[test]
    fn resume_gate_needs_marker_and_reports_resume_mode() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();

        let mut wizard = wizard(Mode::Resume);
        wizard.archive = Some(archive.clone());
        wizard.volumes = vec![archive];
        wizard.target = Some(out.clone());
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_err(), "没有标记不能续解");

        std::fs::create_dir_all(out.join(RECOVERY_MARKER)).unwrap();
        let setup = ready_setup(&wizard).unwrap();
        assert_eq!(setup.dest, out);
        assert!(setup.resume);
    }

    #[test]
    fn switching_mode_clears_paths_so_nothing_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let mut wizard = Wizard::new();
        wizard.archive = Some(file(dir.path(), "a.zip"));
        wizard.volumes = vec![dir.path().join("a.zip")];
        wizard.parent = Some(dir.path().to_path_buf());
        wizard.refresh_target();
        assert!(wizard.target.is_some());

        wizard.set_mode(Mode::Resume);
        assert!(wizard.parent.is_none());
        assert!(wizard.target.is_none());
        assert!(ready_setup(&wizard).is_err());

        // 续解模式下不会按父文件夹重新推导目标。
        wizard.refresh_target();
        assert!(wizard.target.is_none());
    }

    #[test]
    fn any_wizard_or_job_blocks_other_operations() {
        // 只改状态，不碰任何文件系统或后台线程。
        fn simulate_open(space: &mut Space) {
            space.ui = Some(Wizard::new());
        }

        let mut space = Space::default();
        assert!(!space.active());

        simulate_open(&mut space);
        assert!(space.active());

        let mut more = crate::more::More::default();
        assert!(!more.active());
        simulate_open(&mut more.space);
        assert!(more.active(), "向导打开时必须阻止其它操作");
    }

    #[test]
    fn result_page_reports_recovery_hint_on_failure() {
        let wizard = Wizard::result(false, format!("失败\n\n{RECOVERY_HINT}"));
        let outcome = wizard.finished.as_ref().unwrap();
        assert!(!outcome.ok);
        assert!(outcome.message.contains(RECOVERY_MARKER));
        assert!(outcome.message.contains("继续"));
        assert!(Wizard::result(true, "完成".to_owned()).finished.unwrap().ok);
    }

    #[test]
    fn progress_values_are_bounded_and_readable() {
        assert!(progress_fraction(0, 0).abs() < f32::EPSILON);
        assert!((progress_fraction(1, 2) - 0.5).abs() < f32::EPSILON);
        assert!((progress_fraction(3, 2) - 1.0).abs() < f32::EPSILON);

        let progress = Progress {
            done: 2,
            total: 5,
            bytes: 2048,
        };
        let text = progress_text(&progress);
        assert!(text.contains("2/5"), "{text}");
        assert!(text.contains("2.0 KB"), "{text}");
        assert!(
            text.contains("累计释放") && text.contains("个文件"),
            "进度必须同时显示累计释放与已完成文件数：{text}"
        );
        assert_eq!(human_bytes(512), "512 B");
    }

    #[test]
    fn streaming_switch_is_off_by_default_and_clears_the_confirmation_when_toggled() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let mut wizard = staged(dir.path(), &archive, vec![archive.clone()]);
        assert!(!wizard.streaming, "分块开关必须默认关闭");

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_ok());

        wizard.set_streaming(true);
        assert!(wizard.streaming);
        assert!(wizard.confirm.is_empty(), "切换分块开关必须清空确认词");
        assert!(wizard.approval.is_none());
        assert!(ready_setup(&wizard).is_err(), "切换后必须重新确认");

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        let setup = ready_setup(&wizard).unwrap();
        assert!(setup.streaming, "开启后必须把开关传给执行任务");
        assert!(!setup.resume);

        // 切回整项模式同样要重新确认，开关不会被静默沿用。
        wizard.set_streaming(false);
        assert!(!wizard.streaming);
        assert!(wizard.confirm.is_empty());
        assert!(wizard.approval.is_none());
        assert!(ready_setup(&wizard).is_err());
    }

    #[test]
    fn stale_authorization_cannot_survive_a_streaming_switch() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let mut wizard = staged(dir.path(), &archive, vec![archive.clone()]);
        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(ready_setup(&wizard).is_ok());

        // 即使绕过清空直接改开关，旧授权快照也必须拦住本次开始。
        wizard.streaming = true;
        assert!(wizard.approval.is_some());
        let reason = ready_setup(&wizard).unwrap_err();
        assert!(reason.contains("授权已失效"), "{reason}");
        assert!(reason.contains("分块开关"), "错误提示应说明原因：{reason}");

        // 重新授权后批准的是新开关，而不是旧范围。
        wizard.authorize();
        assert!(ready_setup(&wizard).unwrap().streaming);
    }

    #[test]
    fn resume_still_needs_an_explicit_same_mode_choice_and_phrase() {
        let dir = tempfile::tempdir().unwrap();
        let archive = file(dir.path(), "a.zip");
        let out = dir.path().join("out");
        std::fs::create_dir_all(out.join(RECOVERY_MARKER)).unwrap();

        let mut wizard = wizard(Mode::Resume);
        wizard.archive = Some(archive.clone());
        wizard.volumes = vec![archive];
        wizard.target = Some(out);
        assert!(!wizard.streaming);
        assert!(ready_setup(&wizard).is_err(), "续解没有确认词不能开始");

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        assert!(!ready_setup(&wizard).unwrap().streaming);

        // 续解时开启分块必须重新明确选择并确认，开关不会从中断前继承。
        wizard.set_streaming(true);
        assert!(wizard.confirm.is_empty());
        assert!(ready_setup(&wizard).is_err());

        wizard.confirm = CONFIRM_PHRASE.to_owned();
        wizard.authorize();
        let setup = ready_setup(&wizard).unwrap();
        assert!(setup.resume && setup.streaming);
    }

    /// 后台任务正常返回的失败，错误链里带原始错误。
    fn failure(error: anyhow::Error) -> Failure {
        Failure::from_error(&error)
    }

    fn no_progress() -> Progress {
        Progress::default()
    }

    #[test]
    fn first_run_failed_before_the_target_existed_keeps_the_list_and_never_mentions_resuming() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("尚未创建的输出");
        let failed = failure(anyhow::anyhow!("预检失败：可用空间不足"));

        assert!(
            untouched_first_run(&Err(failed), &no_progress(), false, &dest),
            "首次运行在创建目标前失败，原卷尚未改动"
        );

        let failed = failure(anyhow::anyhow!("预检失败：可用空间不足"));
        let detail = failure_detail(&failed, &no_progress(), 1, true, &dest);
        // 不能机械追加续解提示，也不能声称列表中的原卷被改动。
        assert!(!detail.contains(RECOVERY_HINT), "{detail}");
        assert!(
            !detail.contains("继续") && !detail.contains("续解"),
            "{detail}"
        );
        assert!(!detail.contains("被改动"), "{detail}");
        assert!(!detail.contains("当前列表已清空"), "{detail}");
        // 必须提示核对磁盘可用空间与错误原因，并重新走首次解压。
        assert!(detail.contains("磁盘"), "{detail}");
        assert!(detail.contains("可用空间"), "{detail}");
        assert!(detail.contains("首次解压"), "{detail}");
        assert!(
            detail.contains("预检失败：可用空间不足"),
            "原始错误必须原样保留"
        );
        assert!(
            detail.contains(&dest.display().to_string()),
            "必须给出输出路径"
        );
        assert!(detail.contains("当前列表保持不变"), "{detail}");
    }

    #[test]
    fn uncertain_failures_keep_the_original_protection_and_cleanup_policy() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("不存在的目录");
        let dest = dir.path().join("已完成一部分的输出");
        std::fs::create_dir_all(&dest).unwrap();

        let cases = [
            (
                "续解失败",
                Err(failure(anyhow::anyhow!("续解失败"))),
                true,
                Progress::default(),
                missing.as_path(),
            ),
            (
                "已有完成的条目",
                Err(failure(anyhow::anyhow!("第 2 项失败"))),
                false,
                Progress {
                    done: 1,
                    total: 3,
                    bytes: 0,
                },
                missing.as_path(),
            ),
            (
                "已释放过空间",
                Err(failure(anyhow::anyhow!("第 2 项失败"))),
                false,
                Progress {
                    done: 1,
                    total: 3,
                    bytes: 4096,
                },
                missing.as_path(),
            ),
            (
                "目标已存在",
                Err(failure(anyhow::anyhow!("写入失败"))),
                false,
                Progress::default(),
                dest.as_path(),
            ),
            (
                "后台线程断线",
                Err(Failure::disconnected()),
                false,
                Progress::default(),
                missing.as_path(),
            ),
            (
                "成功结果",
                Ok(1024),
                false,
                Progress::default(),
                missing.as_path(),
            ),
        ];

        for (name, result, resume, progress, path) in cases {
            assert!(
                !untouched_first_run(&result, &progress, resume, path),
                "不确定情形必须沿用原保护策略：{name}"
            );
            if let Err(failed) = &result {
                let detail = failure_detail(failed, &progress, 2, false, path);
                assert!(detail.contains(RECOVERY_HINT), "{name}：{detail}");
                assert!(detail.contains(&failed.message), "{name}：原始错误必须保留");
                assert!(!detail.contains("当前列表保持不变"), "{name}：{detail}");
            }
        }
    }

    #[test]
    fn disk_full_is_detected_from_structured_io_errors_only() {
        // 跨平台的标准错误类型。
        let full = io::Error::from(io::ErrorKind::StorageFull);
        let error = anyhow::Error::new(full).context("写入输出失败");
        assert!(disk_full_in_chain(&error), "应识别 StorageFull");

        // 仅仅文本里出现 112/39 或“磁盘空间不足”绝不算数。
        let text_only = anyhow::anyhow!("错误 112: 磁盘空间不足 39");
        assert!(!disk_full_in_chain(&text_only), "不能靠字符串猜测错误码");

        let other = anyhow::Error::new(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(!disk_full_in_chain(&other));

        // 深层包装的错误同样能被找到，且原始文本保持不变。
        let deep = anyhow::Error::new(io::Error::from(io::ErrorKind::StorageFull))
            .context("分块写入")
            .context("省空间解压");
        assert!(disk_full_in_chain(&deep));
        assert!(failure(deep).message.contains("分块写入"));

        #[cfg(windows)]
        {
            for code in [112, 39] {
                let error = anyhow::Error::new(io::Error::from_raw_os_error(code));
                assert!(disk_full_in_chain(&error), "应识别 Windows 错误码 {code}");
            }
            let other = anyhow::Error::new(io::Error::from_raw_os_error(5));
            assert!(!disk_full_in_chain(&other));
        }
    }

    #[test]
    fn disk_full_hint_names_the_path_and_only_offers_resume_when_a_marker_exists() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("输出");
        std::fs::create_dir_all(&dest).unwrap();
        let full = || {
            failure(anyhow::Error::new(io::Error::from(io::ErrorKind::StorageFull)).context("写入"))
        };

        // 还没有标记：给出空间与输出路径，但不提示已有清单可续解。
        let detail = failure_detail(&full(), &Progress::default(), 2, false, &dest);
        assert!(detail.contains("磁盘空间不足"), "{detail}");
        assert!(detail.contains("腾出"), "{detail}");
        assert!(detail.contains(&dest.display().to_string()), "{detail}");
        assert!(!detail.contains("已有 .newzip-recovery"), "{detail}");
        assert!(detail.contains(RECOVERY_HINT), "保留原有的保护提示");

        // 已有标记：同模式续解，并要求原样保留所有原卷、输出与 .newzip-part-*。
        std::fs::create_dir_all(dest.join(RECOVERY_MARKER)).unwrap();
        let detail = failure_detail(&full(), &Progress::default(), 2, false, &dest);
        assert!(detail.contains("已有 .newzip-recovery"), "{detail}");
        assert!(detail.contains("继续"), "{detail}");
        assert!(detail.contains("相同"), "{detail}");
        for keep in ["原卷", "已解文件", ".newzip-part-*"] {
            assert!(detail.contains(keep), "必须要求保留 {keep}：{detail}");
        }
        // 绝不承诺尾部删除部分失败也是安全的。
        for promise in ["不会丢失", "绝对安全", "一定安全", "无需核对"] {
            assert!(!detail.contains(promise), "{detail}");
        }

        // 首次运行尚未创建目标时同样给出输出路径，但仍不提示续解。
        let missing = dir.path().join("尚未创建");
        let detail = failure_detail(&full(), &Progress::default(), 1, true, &missing);
        assert!(detail.contains(&missing.display().to_string()), "{detail}");
        assert!(
            !detail.contains("继续") && !detail.contains("续解"),
            "{detail}"
        );
    }
}
