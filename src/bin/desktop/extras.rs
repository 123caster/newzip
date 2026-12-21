//! 独立的其他格式压缩对话框。
//!
//! 本模块只负责 ZIP / 7Z / TAR / GZIP / BZIP2 / XZ 的界面与后台调用，不修改
//! 主入口的快捷键或其它模块。真正压缩时使用 NewZip 同目录的 `7z.exe` 和
//! `7z.dll`：后台线程直接 `Command::new`，不经过 shell，Windows 下不创建控制台
//! 窗口，stdin 为空，并关闭 7z 的通配符解析。
//!
//! 安全约束：
//! * 输入全部规范化为绝对路径，并拒绝链接、重解析点以及目录树中的同类对象。
//! * 只把文件/文件夹的顶层名称交给 7z，避免把用户的绝对目录结构写进压缩包。
//! * 拒绝同名顶层输入，也拒绝输出位于任何输入目录树内。
//! * 输出先写进目标父目录中的临时子目录，自测通过后才以不覆盖方式落位。
//! * 不设置、不传递密码；需要加密 ZIP 时使用主界面的新建 ZIP 功能。

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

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
/// 7z 进度轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(40);
/// 错误日志最多展示的字符数，避免界面被超长输出撑开。
const MAX_ERROR_CHARS: usize = 720;

type Outcome = Result<(String, Option<PathBuf>), String>;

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
    /// 是否有本模块的草稿、进度、结果，或主入口的提示框正在显示。
    pub(super) fn active(&self) -> bool {
        self.prompt.active() || self.open || self.worker.is_some() || self.report.is_some()
    }

    /// 从菜单“其他格式压缩…”打开一个新的空白草稿。
    pub(super) fn advanced(&mut self) {
        if self.prompt.active() || self.worker.is_some() || self.report.is_some() {
            return;
        }
        self.open = true;
        self.draft = Draft::default();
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
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, "完成", true).clicked() {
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
    const ALL: [Self; 6] = [
        Self::Zip,
        Self::SevenZ,
        Self::Tar,
        Self::Gzip,
        Self::Bzip2,
        Self::Xz,
    ];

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
        matches!(self, Self::SevenZ)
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
}

struct Draft {
    inputs: Vec<PathBuf>,
    format: Format,
    level: Level,
    solid: bool,
    split: String,
    destination: Option<PathBuf>,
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
            destination: None,
            error: None,
        }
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

        let volume_dir = if split_mib.is_some() {
            let dir = volume_directory(&destination)?;
            if dir.exists() {
                return Err(format!("分卷专用文件夹 {} 已存在，未覆盖", dir.display()));
            }
            Some(dir)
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

        Ok(Plan {
            inputs,
            format: self.format,
            level: self.level,
            solid: self.solid && self.format.supports_solid(),
            split_mib,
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
        if !(1..=MAX_SPLIT_MIB).contains(&value) {
            return Err(format!("分卷大小应在 1 到 {MAX_SPLIT_MIB} MiB 之间"));
        }
        Ok(Some(value))
    }
}

#[derive(Debug)]
struct Plan {
    inputs: Vec<PathBuf>,
    format: Format,
    level: Level,
    solid: bool,
    split_mib: Option<u64>,
    destination: PathBuf,
    volume_dir: Option<PathBuf>,
}

impl Plan {
    fn summary(&self) -> String {
        let split = match self.split_mib {
            Some(mib) => format!(" · 分卷 {mib} MiB"),
            None => String::new(),
        };
        format!(
            "{} 个项目 · {}{split} → {}",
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
    let tool = tool_paths().map_err(JobError::Failed)?;

    send_stage(tx, ctx, "正在检查输入…")?;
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
        let args = add_args(plan, &base, names);
        let stage = format!("正在压缩（{}/{}）…", index + 1, total);
        let log = workspace.path().join(format!("7z-add-{index}.log"));
        run_tool(
            &CommandSpec {
                exe: tool.exe.as_path(),
                args: args.as_slice(),
                cwd: cwd.as_path(),
                log: log.as_path(),
                stage: stage.as_str(),
            },
            cancel,
            tx,
            ctx,
        )?;
    }

    let (test_target, volumes) = locate_output(plan, &base)?;
    send_stage(tx, ctx, "正在自测压缩包…")?;
    let test_args = test_args(&test_target);
    let test_log = workspace.path().join("7z-test.log");
    run_tool(
        &CommandSpec {
            exe: tool.exe.as_path(),
            args: test_args.as_slice(),
            cwd: workspace.path(),
            log: test_log.as_path(),
            stage: "正在自测压缩包…",
        },
        cancel,
        tx,
        ctx,
    )?;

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
            "已创建分卷 7Z：{}（共 {} 卷，位于 {}）",
            visible.display(),
            volumes.len(),
            user_path(dir).display()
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
        "已创建 {} {noun}：{}",
        plan.format.label(),
        visible.display()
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

fn add_args(plan: &Plan, output: &Path, names: &[OsString]) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("a"),
        OsString::from(format!("-t{}", plan.format.switch())),
        // 固定 UTF-8 诊断输出，并关闭进度输出，避免管道/日志被刷屏。
        OsString::from("-sccUTF-8"),
        OsString::from("-bd"),
        // stdin 为空，明确回答所有临时目录内的确认，绝不触碰最终目标。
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
    // 关闭通配符；-- 之后的项目一律按文件名处理，避免以 - 开头的名称被当成开关。
    args.push(OsString::from("-spd"));
    args.push(OsString::from("--"));
    args.push(output.as_os_str().to_owned());
    args.extend(names.iter().cloned());
    args
}

fn test_args(archive: &Path) -> Vec<OsString> {
    vec![
        OsString::from("t"),
        OsString::from("-sccUTF-8"),
        OsString::from("-bd"),
        OsString::from("-y"),
        OsString::from("-spd"),
        OsString::from("--"),
        archive.as_os_str().to_owned(),
    ]
}

struct CommandSpec<'a> {
    exe: &'a Path,
    args: &'a [OsString],
    cwd: &'a Path,
    log: &'a Path,
    stage: &'a str,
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
    command
        .args(spec.args)
        .current_dir(spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    configure_no_window(&mut command);

    let mut child = command
        .spawn()
        .map_err(|error| JobError::Failed(format!("无法启动 7z.exe：{error}")))?;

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

        let body_height = (ctx.content_rect().height() - 300.0).clamp(220.0, 560.0);
        ScrollArea::vertical()
            .max_height(body_height)
            .show(ui, |ui| {
                section(ui, &format!("输入（{}）", draft.inputs.len()));
                if draft.inputs.is_empty() {
                    note(ui, "尚未添加文件或文件夹。");
                } else {
                    ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                        let mut remove = None;
                        for (index, path) in draft.inputs.iter().enumerate() {
                            if input_row(ui, index, path) {
                                remove = Some(index);
                            }
                        }
                        if let Some(index) = remove {
                            draft.inputs.remove(index);
                        }
                    });
                }

                let single = draft.format.single_only();
                ui.horizontal_wrapped(|ui| {
                    if secondary(ui, "添加文件…", true).clicked() {
                        let picked = if single {
                            rfd::FileDialog::new()
                                .set_title("选择要压缩的文件")
                                .pick_file()
                                .into_iter()
                                .collect::<Vec<_>>()
                        } else {
                            rfd::FileDialog::new()
                                .set_title("选择要压缩的文件（可多选）")
                                .pick_files()
                                .unwrap_or_default()
                        };
                        add_inputs(draft, picked);
                    }
                    ui.add_enabled_ui(!single, |ui| {
                        if secondary(ui, "添加文件夹…", true).clicked() {
                            let picked = rfd::FileDialog::new()
                                .set_title("选择要压缩的文件夹（可多选）")
                                .pick_folders()
                                .unwrap_or_default();
                            add_inputs(draft, picked);
                        }
                    });
                    if secondary(ui, "清空", !draft.inputs.is_empty()).clicked() {
                        draft.inputs.clear();
                        draft.error = None;
                    }
                });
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
                    if let Some(path) = draft.destination.take() {
                        draft.destination = Some(with_format_extension(path, draft.format));
                    }
                    if !draft.format.supports_split() {
                        draft.split.clear();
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

                if draft.format.supports_solid() {
                    ui.add_space(8.0);
                    section(ui, "7Z 选项");
                    ui.checkbox(
                        &mut draft.solid,
                        RichText::new("固实压缩（通常更小，但随机读取较慢）")
                            .size(12.5)
                            .color(NAVY),
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("分卷大小").size(12.0).color(MUTED));
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.split)
                                .hint_text("留空不分卷")
                                .desired_width(110.0),
                        );
                        ui.label(RichText::new("MiB").size(12.0).color(MUTED));
                    });
                    note(
                        ui,
                        "分卷会放入目标父目录中新建的同名专用文件夹，绝不覆盖已有目录。",
                    );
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
                    draft.error = None;
                }

                if let Some(path) = &draft.destination
                    && let Ok(dir) = volume_directory(path)
                    && draft.format.supports_split()
                {
                    note(
                        ui,
                        &format!("分卷将放入新文件夹：{}", dir.display()),
                    );
                }

                if let Err(reason) = &tools {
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
                    "此对话框不设置密码；需要加密 ZIP 时请使用主界面的「新建 ZIP」功能。",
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
                if primary(ui, "开始压缩", tools.is_ok()).clicked() {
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
    draft.error = None;
}

fn choose_destination(draft: &Draft) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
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

fn input_row(ui: &mut egui::Ui, index: usize, path: &Path) -> bool {
    let mut remove = false;
    Frame::new()
        .fill(PALE)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.set_width(width);
            ui.horizontal(|ui| {
                let (badge, color) = if path.is_dir() {
                    ("文件夹", TEAL)
                } else {
                    ("文件", BLUE)
                };
                ui.label(
                    RichText::new(format!("{}.", index + 1))
                        .size(11.0)
                        .color(MUTED),
                );
                ui.label(RichText::new(badge).size(11.0).color(color));
                if let Some(name) = path.file_name() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(name.to_string_lossy().into_owned())
                                .size(12.5)
                                .color(NAVY),
                        )
                        .truncate(),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("移除").clicked() {
                        remove = true;
                    }
                    if let Some(parent) = path
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                    {
                        ui.add(
                            egui::Label::new(
                                RichText::new(parent.display().to_string())
                                    .size(11.0)
                                    .color(MUTED),
                            )
                            .truncate(),
                        );
                    }
                });
            });
        });
    remove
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

    #[test]
    fn idle_extra_is_inactive_until_advanced() {
        let mut extra = Extra::default();
        assert!(!extra.active());
        assert!(!extra.open);
        assert!(!extra.prompt.active());

        extra.advanced();
        assert!(extra.active(), "打开草稿后必须阻塞主界面");
        assert!(extra.open);
        assert!(extra.draft.solid, "7Z 固实选项默认开启");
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
        assert!(!Format::Zip.supports_split());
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
    fn split_size_is_validated_and_only_used_for_7z() {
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

        draft.format = Format::Zip;
        draft.split = "10".to_owned();
        assert_eq!(draft.split_mib().unwrap(), None);
    }

    #[test]
    fn command_arguments_harden_wildcards_and_separator() {
        let plan = Plan {
            inputs: vec![PathBuf::from("C:/输入/a.txt")],
            format: Format::SevenZ,
            level: Level::Maximum,
            solid: true,
            split_mib: Some(10),
            destination: PathBuf::from("C:/输出/结果.7z"),
            volume_dir: Some(PathBuf::from("C:/输出/结果")),
        };
        let args = add_args(
            &plan,
            Path::new("C:/输出/临时/结果.7z"),
            &[OsString::from("a.txt")],
        );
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

        let test = test_args(Path::new("C:/输出/临时/结果.7z"));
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
}
