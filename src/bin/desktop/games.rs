//! Windows 免安装单机游戏的“按需启动”交互。
//!
//! 用户双击压缩包内的游戏文件后，本模块在后台读取条目并判断是否为固实包，
//! 然后显示白蓝风格的中文模态框。只有用户明确勾选“来源可信”并点击“按需启动”
//! 时，才会用同目录的 `newzip-game.exe <压缩包绝对路径> <条目下标>` 启动一个
//! 独立、无控制台窗口的进程。进程异常退出时只提示并提供“整包解压”，绝不自动
//! 解压；需要整包解压时通过 [`Games::show`] 的返回值交给上层任务面板处理。
//!
//! 游戏运行期间关闭主窗口会隐藏到托盘；托盘不可用时改为最小化，确保窗口仍然
//! 可以恢复。Windows 下隐藏与恢复都通过 `eframe::Frame` 提供的本窗口 HWND
//! 异步完成，不依赖隐藏期间可能停止的重绘事件。托盘图标完全由代码绘制，
//! 不依赖任何图片资源。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Vec2, ViewportCommand,
};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xE4, 0xEC, 0xF4);
const NAVY: Color32 = Color32::from_rgb(0x11, 0x28, 0x42);
const MUTED: Color32 = Color32::from_rgb(0x52, 0x6A, 0x82);
const BLUE: Color32 = Color32::from_rgb(0x12, 0x64, 0xE8);
const PALE: Color32 = Color32::from_rgb(0xF4, 0xF8, 0xFF);
const PALE_BLUE: Color32 = Color32::from_rgb(0xEA, 0xF3, 0xFE);
const WARN: Color32 = Color32::from_rgb(0xA8, 0x62, 0x00);
const WARN_BG: Color32 = Color32::from_rgb(0xFF, 0xF7, 0xE6);
const ERROR: Color32 = Color32::from_rgb(0xC2, 0x4A, 0x35);
const ERROR_BG: Color32 = Color32::from_rgb(0xFD, 0xF2, 0xF3);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TRAY_SIZE: f32 = 32.0;
const TRAY_RADIUS: f32 = 7.0;
/// 助手 stderr 最多保留的字节数，避免异常输出撑大内存。
const HELPER_STDERR_LIMIT: usize = 2 * 1024;
/// 助手错误行必须以该前缀开头，否则视为未受信输出而不显示。
const HELPER_ERROR_PREFIX: &str = "newzip-game 错误";

/// 只操作本窗口 HWND 的 Win32 异步调用，避免隐藏时依赖 winit 的重绘循环。
#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    const SW_HIDE: i32 = 0;
    const SW_RESTORE: i32 = 9;
    const WM_CLOSE: u32 = 0x0010;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindowAsync(hwnd: *mut c_void, ncmdshow: i32) -> i32;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    pub(super) fn hide(hwnd: isize) {
        unsafe {
            let _ = ShowWindowAsync(hwnd as *mut c_void, SW_HIDE);
        }
    }

    pub(super) fn restore(hwnd: isize) {
        unsafe {
            let _ = ShowWindowAsync(hwnd as *mut c_void, SW_RESTORE);
        }
    }

    pub(super) fn request_close(hwnd: isize) {
        unsafe {
            let _ = PostMessageW(hwnd as *mut c_void, WM_CLOSE, 0, 0);
        }
    }
}

/// 模态框里用户作出的选择。只有 `Extract` 会让 [`Games::show`] 返回路径。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    None,
    Cancel,
    Extract,
    Launch,
    OpenFeatures,
}

#[derive(Default)]
enum ModalState {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed(Failure),
}

struct Failure {
    title: String,
    message: String,
}

struct Loaded {
    archive: PathBuf,
    index: usize,
    name: String,
    size: u64,
    solid: bool,
}

struct GameInfo {
    archive: PathBuf,
    index: usize,
    name: String,
    size: u64,
    solid: bool,
}

struct LoadEvent {
    session: u64,
    result: Result<Loaded, String>,
}

struct RunEvent {
    id: u64,
    result: Result<Option<i32>, String>,
    /// 助手自己报告的失败原因，已按前缀筛选且只保留首条可读中文。
    hint: Option<String>,
}

struct Running {
    name: String,
}

struct Setup {
    projfs_path: PathBuf,
    projfs_ok: bool,
    helper_path: PathBuf,
    helper_ok: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TraySignal {
    Restore,
    Quit,
}

/// 只针对本窗口 HWND 的 Win32 唤醒/显示通道。
///
/// 托盘回调和游戏等待线程都可能在其他线程上运行，因此这里只保存原子状态；
/// 所有 Win32 调用都是异步、非阻塞的，并且只使用 `eframe::Frame` 提供的本进程
/// 窗口句柄，绝不按标题查找其他窗口。非 Windows 平台退化为纯 egui 视口命令。
#[derive(Default)]
struct WindowBridge {
    #[cfg(windows)]
    hwnd: AtomicIsize,
    hidden: AtomicBool,
    busy: AtomicBool,
    close_allowed: AtomicBool,
}

impl WindowBridge {
    #[cfg(windows)]
    fn set_hwnd(&self, hwnd: isize) {
        if hwnd != 0 {
            self.hwnd.store(hwnd, Ordering::Relaxed);
        }
    }

    #[cfg(windows)]
    fn handle(&self) -> Option<isize> {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        (hwnd != 0).then_some(hwnd)
    }

    fn hidden(&self) -> bool {
        self.hidden.load(Ordering::SeqCst)
    }

    fn set_hidden(&self, hidden: bool) {
        self.hidden.store(hidden, Ordering::SeqCst);
    }

    fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::SeqCst);
    }

    fn close_allowed(&self) -> bool {
        self.close_allowed.load(Ordering::SeqCst)
    }

    /// 直接隐藏本窗口。隐藏后 winit 仍认为窗口可见，后台 repaint 才会继续。
    fn hide(&self) -> bool {
        #[cfg(windows)]
        {
            if let Some(hwnd) = self.handle() {
                win32::hide(hwnd);
                return true;
            }
        }
        false
    }

    /// 恢复显示；`SW_RESTORE` 同时处理隐藏与最小化。
    fn restore(&self) {
        self.hidden.store(false, Ordering::SeqCst);
        #[cfg(windows)]
        {
            if let Some(hwnd) = self.handle() {
                win32::restore(hwnd);
            }
        }
    }

    /// 请求正常关闭：只向本窗口投递 `WM_CLOSE`，绝不结束进程。
    fn request_close(&self) {
        self.close_allowed.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        {
            if let Some(hwnd) = self.handle() {
                // 隐藏时 winit 收不到重绘，`close_requested` 不会进入下一帧，
                // 于是只剩一个隐藏的残留进程。这里先用 Win32 异步恢复显示，
                // 让窗口能完成一次重绘再投递 `WM_CLOSE`；`close_allowed` 已为
                // true，即使短暂可见也不会吞掉用户的手动关闭。此处不改 hidden
                // 状态，避免影响本模块自己的收尾判断。
                if self.hidden() {
                    win32::restore(hwnd);
                }
                win32::request_close(hwnd);
            }
        }
    }

    /// 游戏等待线程在进程结束后调用：窗口隐藏时主动唤醒，避免永久残留。
    fn game_finished(&self, success: bool) {
        let hidden = self.hidden();
        let busy = self.busy.load(Ordering::SeqCst);
        #[cfg(windows)]
        {
            if hidden && success && !busy {
                self.request_close();
            } else if hidden {
                self.restore();
            }
        }
        #[cfg(not(windows))]
        let _ = (success, hidden, busy);
    }
}

struct Tray {
    _icon: TrayIcon,
    signals: Arc<Mutex<Vec<TraySignal>>>,
    restore_id: MenuId,
    quit_id: MenuId,
}

/// 游戏按需启动的状态机。默认空闲，可直接放在 GUI 的 `Default` 容器里。
#[derive(Default)]
pub(crate) struct Games {
    state: ModalState,
    session: u64,
    archive: Option<PathBuf>,
    game: Option<GameInfo>,
    confirmed: bool,
    notice: Option<String>,
    load_rx: Option<Receiver<LoadEvent>>,
    run_rx: Option<Receiver<RunEvent>>,
    run_id: u64,
    running: Option<Running>,
    win: Arc<WindowBridge>,
    minimized: bool,
    exit_requested: bool,
    tray: Option<Tray>,
}

impl Games {
    /// 双击游戏条目时调用：只登记并异步检查，不弹任何系统对话框、不启动进程。
    pub fn open(&mut self, ctx: &egui::Context, archive: PathBuf, index: usize) {
        // 单次只运行一个游戏；已有弹窗时也不叠加。
        if self.running.is_some() || !matches!(self.state, ModalState::Idle) {
            return;
        }

        self.session = self.session.wrapping_add(1);
        let session = self.session;
        self.archive = Some(archive.clone());
        self.game = None;
        self.confirmed = false;
        self.notice = None;
        self.load_rx = None;
        self.state = ModalState::Loading;

        let (tx, rx) = mpsc::channel();
        self.load_rx = Some(rx);
        let wake = ctx.clone();
        std::thread::spawn(move || {
            let result = inspect(&archive, index);
            let _ = tx.send(LoadEvent { session, result });
            wake.request_repaint();
        });
        ctx.request_repaint();
    }

    /// 每帧由 `eframe::App::update` 调用：只记录本窗口 HWND，供隐藏期间的
    /// Win32 异步唤醒/恢复使用，不查找也不操作任何其他窗口。
    pub fn attach(&mut self, frame: &eframe::Frame) {
        #[cfg(windows)]
        {
            if let Some(hwnd) = frame_hwnd(frame) {
                self.win.set_hwnd(hwnd);
            }
        }
        #[cfg(not(windows))]
        let _ = frame;
    }

    /// 每帧调用。只有用户在失败/确认弹窗中明确点击“整包解压”时才返回 `Some`，
    /// 上层据此调用 `Jobs::extract`；本模块绝不自行解压。
    pub fn show(&mut self, ctx: &egui::Context, busy: bool) -> Option<PathBuf> {
        // 先记录忙碌状态：隐藏瞬间的忙碌快照决定游戏结束后退出还是恢复。
        self.win.set_busy(busy);
        self.poll_load(ctx);
        self.poll_run(ctx, busy);
        self.handle_close(ctx);
        self.poll_tray(ctx);

        let extracted = self.render(ctx, busy);

        // 游戏已结束、窗口仍隐藏，且没有别的任务在跑：直接退出。
        if self.win.hidden()
            && self.running.is_none()
            && !busy
            && !self.modal()
            && !self.exit_requested
        {
            self.request_exit(ctx);
        }

        // 隐藏时窗口通常没有重绘事件，持续轮询托盘与后台进程状态。
        if self.modal() || self.running.is_some() || self.win.hidden() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        extracted
    }

    /// 是否有确认/失败/加载弹窗。游戏运行期间不阻塞主界面。
    pub fn modal(&self) -> bool {
        !matches!(self.state, ModalState::Idle)
    }

    fn can_launch(&self) -> bool {
        self.running.is_none()
            && self.confirmed
            && self.game.is_some()
            && matches!(self.state, ModalState::Ready)
    }

    fn cancel(&mut self) {
        self.session = self.session.wrapping_add(1);
        self.state = ModalState::Idle;
        self.archive = None;
        self.game = None;
        self.confirmed = false;
        self.notice = None;
        self.load_rx = None;
    }

    /// 用户同意整包解压。仅在弹窗中点击对应按钮后调用。
    fn agree_extract(&mut self) -> Option<PathBuf> {
        if self.running.is_some() || matches!(self.state, ModalState::Idle | ModalState::Loading) {
            return None;
        }
        let archive = self
            .game
            .as_ref()
            .map(|game| game.archive.clone())
            .or_else(|| self.archive.clone())?;

        self.session = self.session.wrapping_add(1);
        self.state = ModalState::Idle;
        self.archive = None;
        self.game = None;
        self.confirmed = false;
        self.notice = None;
        self.load_rx = None;
        Some(archive)
    }

    fn poll_load(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.load_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(event) => {
                if event.session != self.session {
                    return;
                }
                match event.result {
                    Ok(loaded) => {
                        self.game = Some(GameInfo {
                            archive: loaded.archive.clone(),
                            index: loaded.index,
                            name: loaded.name,
                            size: loaded.size,
                            solid: loaded.solid,
                        });
                        self.archive = Some(loaded.archive);
                        self.state = ModalState::Ready;
                        self.confirmed = false;
                        self.notice = None;
                    }
                    Err(error) => {
                        self.game = None;
                        self.state = ModalState::Failed(Failure {
                            title: "无法准备游戏".to_owned(),
                            message: error,
                        });
                    }
                }
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                self.load_rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                if matches!(self.state, ModalState::Loading) {
                    self.state = ModalState::Failed(Failure {
                        title: "无法准备游戏".to_owned(),
                        message: "后台读取任务意外结束，请重新双击游戏文件。".to_owned(),
                    });
                    ctx.request_repaint();
                }
            }
        }
    }

    fn poll_run(&mut self, ctx: &egui::Context, busy: bool) {
        let Some(rx) = self.run_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(event) => {
                if event.id != self.run_id {
                    return;
                }
                let name = self
                    .running
                    .take()
                    .map(|running| running.name)
                    .or_else(|| self.game.as_ref().map(|game| game.name.clone()))
                    .unwrap_or_else(|| "游戏".to_owned());

                match event.result {
                    Ok(Some(0)) => {
                        self.game = None;
                        self.archive = None;
                        self.state = ModalState::Idle;
                        self.confirmed = false;
                        self.notice = None;
                        // 隐藏且无任务时直接退出；忙碌或失败由等待线程负责恢复。
                        if self.win.hidden() && !busy {
                            self.request_exit(ctx);
                        }
                    }
                    Ok(code) => {
                        let detail = match code {
                            Some(code) => format!(
                                "“{name}”的进程已退出，退出码 {code}。可能是包内文件不完整、缺少运行库或程序自身报错。"
                            ),
                            None => format!("“{name}”的进程已被终止，未能获得退出码。"),
                        };
                        // 只把助手自己标了前缀的中文错误补充给用户，其余输出一概不显示。
                        let failed = matches!(code, Some(code) if code != 0);
                        let detail = match event.hint.filter(|_| failed) {
                            Some(hint) => format!("{detail}\n\n助手程序报告：{hint}"),
                            None => detail,
                        };
                        self.game_failed(ctx, detail);
                    }
                    Err(error) => self.game_failed(ctx, error),
                }
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                self.run_rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                if self.running.take().is_some() {
                    self.game_failed(ctx, "等待游戏进程失败：进程句柄意外断开。".to_owned());
                    ctx.request_repaint();
                }
            }
        }
    }

    fn game_failed(&mut self, ctx: &egui::Context, detail: String) {
        if self.win.hidden() || self.minimized {
            self.restore(ctx);
        }
        self.running = None;
        self.confirmed = false;
        self.state = ModalState::Failed(Failure {
            title: "游戏未能正常运行".to_owned(),
            message: format!(
                "{detail}\n\n你可以选择整包解压后从解压目录重试；NewZip 不会自动解压。"
            ),
        });
        ctx.request_repaint();
    }

    fn launch(&mut self, ctx: &egui::Context) {
        if !self.can_launch() {
            return;
        }
        let Some(game) = self.game.as_ref() else {
            return;
        };

        let setup = windows_setup();
        if !setup.projfs_ok || !setup.helper_ok {
            self.notice = Some(
                "缺少按需启动组件；请按提示启用 Windows 投影文件系统，并确保 newzip-game.exe 与 NewZip 同目录。"
                    .to_owned(),
            );
            ctx.request_repaint();
            return;
        }

        let archive = absolute(&game.archive);
        if !archive.is_absolute() {
            self.state = ModalState::Failed(Failure {
                title: "无法启动游戏".to_owned(),
                message: "压缩包路径不是绝对路径，已取消启动。".to_owned(),
            });
            self.confirmed = false;
            ctx.request_repaint();
            return;
        }
        let index = game.index;
        let name = game.name.clone();

        let mut command = Command::new(&setup.helper_path);
        command
            .arg(&archive)
            .arg(index.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        match command.spawn() {
            Ok(mut child) => {
                let (tx, rx) = mpsc::channel();
                self.run_id = self.run_id.wrapping_add(1);
                let id = self.run_id;
                self.run_rx = Some(rx);
                let wake = ctx.clone();
                let win = Arc::clone(&self.win);
                std::thread::spawn(move || {
                    // 在等待的同时持续排空助手 stderr，避免写满管道把它卡住；
                    // 只在内存里保留前 2 KiB，且仅用于筛选助手自己的错误行。
                    let tail = child.stderr.take().map(|mut stderr| {
                        let (bytes_tx, bytes_rx) = mpsc::channel();
                        std::thread::spawn(move || {
                            use std::io::Read as _;
                            let mut kept = Vec::with_capacity(HELPER_STDERR_LIMIT);
                            let mut buf = [0_u8; 1024];
                            loop {
                                match stderr.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(read) => {
                                        let room = HELPER_STDERR_LIMIT.saturating_sub(kept.len());
                                        if room > 0 {
                                            kept.extend_from_slice(&buf[..read.min(room)]);
                                        }
                                    }
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::Interrupted => {}
                                    Err(_) => break,
                                }
                            }
                            let _ = bytes_tx.send(kept);
                        });
                        bytes_rx
                    });
                    let result = child
                        .wait()
                        .map(|status| status.code())
                        .map_err(|error| format!("等待游戏进程失败：{error}"));
                    let success = matches!(result, Ok(Some(0)));
                    // 成功退出不需要额外提示；失败时最多等 250 毫秒收齐已缓存的 stderr。
                    let hint = if success {
                        None
                    } else {
                        tail.and_then(|rx| rx.recv_timeout(Duration::from_millis(250)).ok())
                            .and_then(|bytes| helper_error_hint(&String::from_utf8_lossy(&bytes)))
                    };
                    let _ = tx.send(RunEvent { id, result, hint });
                    // 隐藏时这里直接异步唤醒窗口，不能依赖 winit 的重绘。
                    win.game_finished(success);
                    wake.request_repaint();
                });

                self.running = Some(Running { name });
                self.state = ModalState::Idle;
                self.confirmed = false;
                self.notice = None;
                ctx.request_repaint();
            }
            Err(error) => {
                self.state = ModalState::Failed(Failure {
                    title: "无法启动游戏".to_owned(),
                    message: format!(
                        "无法启动 {}：{error}\n请确认 newzip-game.exe 与 NewZip 位于同一目录，且系统已启用投影文件系统。",
                        setup.helper_path.display()
                    ),
                });
                self.confirmed = false;
                ctx.request_repaint();
            }
        }
    }

    fn handle_close(&mut self, ctx: &egui::Context) {
        if self.exit_requested || !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        // 托盘“退出”或后台进程结束时已允许关闭，按默认行为真正退出。
        if self.win.close_allowed() {
            self.exit_requested = true;
            // 已允许关闭：再显式发一次关闭命令，确保恢复显示后的这一帧真正退出，
            // 不依赖此前 `WM_CLOSE` 是否已被 winit 采信。
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        // 隐藏期间不响应任何关闭，直到游戏结束且没有其他任务后由本模块主动退出。
        if self.win.hidden() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            return;
        }
        // 没有游戏在运行时保持默认关闭行为。
        if self.running.is_none() {
            return;
        }

        ctx.send_viewport_cmd(ViewportCommand::CancelClose);

        // 托盘只创建一次并保留到退出，避免重复 set_event_handler 丢回调。
        if self.tray.is_none() {
            self.tray = create_tray(ctx, Arc::clone(&self.win)).ok();
        }

        if self.tray.is_some() {
            // Windows 上用本窗口 HWND 真正隐藏，winit 仍认为可见，后台帧不会停。
            self.hide_window(ctx);
            self.minimized = false;
        } else {
            // 托盘不可用时也不能让窗口消失：取消关闭并最小化以便从任务栏恢复。
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
            self.minimized = true;
        }
        ctx.request_repaint();
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        if !self.win.hide() {
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        self.win.set_hidden(true);
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        let Some((signals, restore_id, quit_id)) = self.tray.as_ref().map(|tray| {
            (
                Arc::clone(&tray.signals),
                tray.restore_id.clone(),
                tray.quit_id.clone(),
            )
        }) else {
            return;
        };

        let mut pending = Vec::new();
        // 同时轮询 crate 的接收器，作为事件处理器之外的兜底。
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == restore_id {
                pending.push(TraySignal::Restore);
            } else if event.id == quit_id {
                pending.push(TraySignal::Quit);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                pending.push(TraySignal::Restore);
            }
        }
        if let Ok(mut queue) = signals.lock() {
            pending.append(&mut queue);
        }
        for signal in pending {
            if self.exit_requested {
                break;
            }
            match signal {
                TraySignal::Restore => self.restore(ctx),
                TraySignal::Quit => self.request_exit(ctx),
            }
        }
    }

    fn restore(&mut self, ctx: &egui::Context) {
        // 先走 Win32 异步显示，隐藏期间即使没有帧也能恢复；随后再同步视口状态。
        self.win.restore();
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.minimized = false;
        ctx.request_repaint();
    }

    fn request_exit(&mut self, ctx: &egui::Context) {
        if self.exit_requested {
            return;
        }
        self.exit_requested = true;
        // 隐藏时直接向本窗口投递 WM_CLOSE，保证不依赖下一帧也能正常关闭。
        self.win.request_close();
        ctx.send_viewport_cmd(ViewportCommand::Close);
        ctx.request_repaint();
    }

    fn open_optional_features(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            let launched = Command::new("cmd")
                .args(["/C", "start", "", "ms-settings:optionalfeatures"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            self.notice = Some(match launched {
                Ok(_) => "已打开 Windows“可选功能”设置。启用“Windows 投影文件系统”后请重启系统。"
                    .to_owned(),
                Err(error) => format!("无法打开系统可选功能：{error}"),
            });
        }
        #[cfg(not(windows))]
        {
            let _ = ctx;
            self.notice = Some("系统可选功能仅适用于 Windows。".to_owned());
        }
        ctx.request_repaint();
    }

    fn render(&mut self, ctx: &egui::Context, busy: bool) -> Option<PathBuf> {
        let mut state = std::mem::take(&mut self.state);
        let action = match &mut state {
            ModalState::Idle => Action::None,
            ModalState::Loading => render_loading(ctx, self.archive.as_deref()),
            ModalState::Ready => {
                if let Some(game) = self.game.as_ref() {
                    let setup = windows_setup();
                    let mut confirmed = self.confirmed;
                    let action = render_ready(
                        ctx,
                        game,
                        &setup,
                        &mut confirmed,
                        busy,
                        self.notice.as_deref(),
                    );
                    self.confirmed = confirmed;
                    action
                } else {
                    Action::Cancel
                }
            }
            ModalState::Failed(failure) => {
                let extractable = self.game.is_some() || self.archive.is_some();
                render_failure(ctx, failure, extractable, busy)
            }
        };
        self.state = state;

        match action {
            Action::None => None,
            Action::Cancel => {
                self.cancel();
                None
            }
            Action::Extract => self.agree_extract(),
            Action::Launch => {
                self.launch(ctx);
                None
            }
            Action::OpenFeatures => {
                self.open_optional_features(ctx);
                None
            }
        }
    }
}

fn inspect(archive: &Path, index: usize) -> Result<Loaded, String> {
    let entries = newzip::list(archive).map_err(|error| format!("无法读取压缩包：{error:#}"))?;
    let entry = entries
        .get(index)
        .ok_or_else(|| format!("压缩包中没有第 {} 个条目。", index + 1))?;
    if entry.is_dir {
        return Err("所选条目是文件夹，不能作为游戏启动。".to_owned());
    }
    let solid =
        newzip::is_solid(archive).map_err(|error| format!("无法判断是否为固实包：{error:#}"))?;

    Ok(Loaded {
        archive: absolute(archive),
        index,
        name: entry.name.clone(),
        size: entry.size,
        solid,
    })
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 从助手 stderr 中挑出首条带 `newzip-game 错误` 前缀的可读中文提示。
///
/// 只接受助手自己加了前缀的行，因此游戏进程写进同一管道的普通输出、可能出现的
/// 路径或口令都不会进入界面；没有符合条件的行时返回 `None`，沿用原有失败提示。
fn helper_error_hint(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        let line = line.trim();
        if line.chars().count() > 300 {
            continue;
        }
        let Some(rest) = line.strip_prefix(HELPER_ERROR_PREFIX) else {
            continue;
        };
        let text = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '：' | '=' | '-' | '—')
        });
        if text.chars().filter(|c| is_cjk(*c)).count() >= 3 {
            return Some(text.chars().take(200).collect());
        }
    }
    None
}

fn is_cjk(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn windows_setup() -> Setup {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let projfs_path = root.join("System32").join("ProjectedFSLib.dll");
    let projfs_ok = if cfg!(windows) {
        projfs_path.is_file()
    } else {
        true
    };

    let helper_path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default()
        .join("newzip-game.exe");

    Setup {
        projfs_ok,
        projfs_path,
        helper_ok: helper_path.is_file(),
        helper_path,
    }
}

fn create_tray(ctx: &egui::Context, win: Arc<WindowBridge>) -> Result<Tray, String> {
    let menu = Menu::new();
    let restore = MenuItem::new("恢复主界面", true, None);
    let quit = MenuItem::new("退出 NewZip", true, None);
    menu.append(&restore)
        .map_err(|error| format!("无法创建托盘菜单：{error:?}"))?;
    menu.append(&quit)
        .map_err(|error| format!("无法创建托盘菜单：{error:?}"))?;
    let restore_id = restore.id().clone();
    let quit_id = quit.id().clone();
    let restore_for_tray = restore_id.clone();
    let quit_for_tray = quit_id.clone();

    let icon = build_tray_icon()?;
    let tray = TrayIconBuilder::new()
        .with_tooltip("NewZip · 使用菜单恢复或退出")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
        .map_err(|error| format!("无法创建托盘图标：{error:?}"))?;

    let signals = Arc::new(Mutex::new(Vec::new()));

    // 事件处理器只入队并唤醒 egui；同时用本窗口 HWND 异步恢复/关闭，
    // 这样即使隐藏时没有任何帧也能响应托盘点击。
    let queue = Arc::clone(&signals);
    let wake = ctx.clone();
    let win_for_menu = Arc::clone(&win);
    MenuEvent::set_event_handler(Some(Box::new(move |event: MenuEvent| {
        let signal = if event.id == restore_id {
            Some(TraySignal::Restore)
        } else if event.id == quit_id {
            Some(TraySignal::Quit)
        } else {
            None
        };
        if let Some(signal) = signal {
            match signal {
                TraySignal::Restore => win_for_menu.restore(),
                TraySignal::Quit => win_for_menu.request_close(),
            }
            if let Ok(mut queue) = queue.lock() {
                queue.push(signal);
            }
            wake.request_repaint();
        }
    })));

    let queue = Arc::clone(&signals);
    let wake = ctx.clone();
    let win_for_icon = Arc::clone(&win);
    TrayIconEvent::set_event_handler(Some(Box::new(move |event: TrayIconEvent| {
        let restore = matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        );
        if restore {
            win_for_icon.restore();
            if let Ok(mut queue) = queue.lock() {
                queue.push(TraySignal::Restore);
            }
            wake.request_repaint();
        }
    })));

    Ok(Tray {
        _icon: tray,
        signals,
        restore_id: restore_for_tray,
        quit_id: quit_for_tray,
    })
}

/// 只取 `eframe::Frame` 提供的当前窗口 HWND（raw-window-handle 0.6）。
#[cfg(windows)]
fn frame_hwnd(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

fn build_tray_icon() -> Result<tray_icon::Icon, String> {
    let rgba = tray_rgba();
    tray_icon::Icon::from_rgba(rgba, TRAY_SIZE as u32, TRAY_SIZE as u32)
        .map_err(|error| format!("托盘图标无效：{error:?}"))
}

/// 32×32 手绘托盘图标：蓝白圆角方块 + 白色播放三角。
fn tray_rgba() -> Vec<u8> {
    let size = TRAY_SIZE as usize;
    let mut pixels = vec![0_u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            if !inside_round_rect(px, py, 1.0, 1.0, 31.0, 31.0, TRAY_RADIUS) {
                continue;
            }

            let t = ((py - 1.0) / 30.0).clamp(0.0, 1.0);
            let mut color = mix_rgb((0x12, 0x64, 0xE8), (0x0B, 0x3F, 0xA8), t);
            if point_in_triangle((px, py), (11.5, 9.0), (24.5, 16.0), (11.5, 23.0)) {
                color = (0xFF, 0xFF, 0xFF);
            }
            let offset = (y * size + x) * 4;
            pixels[offset] = color.0;
            pixels[offset + 1] = color.1;
            pixels[offset + 2] = color.2;
            pixels[offset + 3] = 0xFF;
        }
    }
    pixels
}

fn inside_round_rect(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32) -> bool {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let half_w = (x1 - x0) * 0.5;
    let half_h = (y1 - y0) * 0.5;
    let dx = ((px - cx).abs() - (half_w - radius)).max(0.0);
    let dy = ((py - cy).abs() - (half_h - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

fn point_in_triangle(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let d1 = edge(p, a, b);
    let d2 = edge(p, b, c);
    let d3 = edge(p, c, a);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

fn edge(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    (p.0 - b.0) * (a.1 - b.1) - (a.0 - b.0) * (p.1 - b.1)
}

fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let channel = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

fn render_loading(ctx: &egui::Context, archive: Option<&Path>) -> Action {
    let mut action = Action::None;
    modal(ctx, "newzip.games.loading", 500.0, |ui| {
        heading(ui, "正在准备游戏", "读取压缩包条目并检查是否为固实包");
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new());
            ui.label(RichText::new("正在检查，请稍候…").size(13.0).color(NAVY));
        });
        if let Some(archive) = archive {
            ui.add_space(8.0);
            text_row(ui, "压缩包", &archive.display().to_string(), BLUE);
        }
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(10.0);
        if secondary(ui, "取消", true).clicked() {
            action = Action::Cancel;
        }
    });
    action
}

fn render_ready(
    ctx: &egui::Context,
    game: &GameInfo,
    setup: &Setup,
    confirmed: &mut bool,
    busy: bool,
    notice: Option<&str>,
) -> Action {
    let mut action = Action::None;
    let blocked = !setup.projfs_ok || !setup.helper_ok;

    modal(ctx, "newzip.games.ready", 620.0, |ui| {
        heading(ui, "按需启动游戏", "免安装游戏 · 实验性功能");
        // 小窗口下让说明区域滚动，底部操作按钮始终可见。
        let body_height = (ctx.content_rect().height() - 220.0).clamp(160.0, 520.0);
        egui::ScrollArea::vertical()
            .max_height(body_height)
            .show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            badge(ui, "实验性", WARN, WARN_BG);
            badge(
                ui,
                if game.solid { "固实包" } else { "非固实包" },
                if game.solid { WARN } else { BLUE },
                if game.solid { WARN_BG } else { PALE_BLUE },
            );
            badge(ui, "仅按需读取", BLUE, PALE_BLUE);
        });
        ui.add_space(8.0);

        Frame::new()
            .fill(WARN_BG)
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF3, 0xDE, 0xB2)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("实验性功能：此交互仍在完善中。只有在你确认该程序来源可信时才运行；NewZip 不会绕过 Windows 的安全提示。")
                        .size(12.5)
                        .color(WARN),
                );
            });

        ui.add_space(8.0);
        info_row(ui, "程序", &game.name);
        ui.add_space(4.0);
        info_row(ui, "原包", &game.archive.display().to_string());
        ui.add_space(4.0);
        info_row(ui, "大小", &human_size(game.size));
        ui.add_space(8.0);

        if game.solid {
            Frame::new()
                .fill(WARN_BG)
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF3, 0xDE, 0xB2)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("固实包解码等待风险")
                            .size(12.5)
                            .strong()
                            .color(WARN),
                    );
                    note(
                        ui,
                        "固实压缩包必须从包首开始解码才能定位此文件。按需启动的首次等待可能较久，游戏运行中频繁读盘也会增加 CPU 与磁盘占用。建议在磁盘空闲时启动，或选择整包解压。",
                    );
                });
        } else {
            note(
                ui,
                "非固实包：按需读取通常只需解码目标数据，启动更快，对磁盘的额外压力也更小。",
            );
        }

        if blocked {
            ui.add_space(8.0);
            if setup_card(ui, setup) {
                action = Action::OpenFeatures;
            }
        }

        if let Some(notice) = notice {
            ui.add_space(8.0);
            ui.label(RichText::new(notice).size(12.0).color(WARN));
        }

        ui.add_space(10.0);
        let trust_label = if game
            .name
            .trim_end_matches(['/', '\\'])
            .to_ascii_lowercase()
            .ends_with(".exe")
        {
            "我已确认此 EXE 来源可信，并了解实验性功能的风险"
        } else {
            "我已确认此游戏文件来源可信，并了解实验性功能的风险"
        };
        ui.add_enabled(
            !busy && !blocked,
            egui::Checkbox::new(confirmed, RichText::new(trust_label).size(12.5)),
        );
            });

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消", true).clicked() {
                action = Action::Cancel;
            }
            if secondary(ui, "整包解压", !busy).clicked() {
                action = Action::Extract;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let enabled = !busy && !blocked && *confirmed;
                if primary(ui, "按需启动", enabled).clicked() {
                    action = Action::Launch;
                }
            });
        });
    });

    action
}

fn render_failure(ctx: &egui::Context, failure: &Failure, extractable: bool, busy: bool) -> Action {
    let mut action = Action::None;
    modal(ctx, "newzip.games.failed", 560.0, |ui| {
        heading(ui, &failure.title, "游戏不会自动解压，请选择下一步");
        Frame::new()
            .fill(ERROR_BG)
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF2, 0xC9, 0xCE)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(failure.message.as_str())
                            .size(12.5)
                            .color(ERROR),
                    )
                    .wrap(),
                );
            });
        ui.add_space(8.0);
        note(
            ui,
            "建议把整个压缩包解压后再从解压目录运行；这不会绕过 Windows 的安全提示。",
        );
        if !extractable {
            note(ui, "原压缩包路径不可用，无法整包解压。");
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if secondary(ui, "取消", true).clicked() {
                action = Action::Cancel;
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "整包解压", extractable && !busy).clicked() {
                    action = Action::Extract;
                }
            });
        });
    });
    action
}

fn setup_card(ui: &mut egui::Ui, setup: &Setup) -> bool {
    let mut open_features = false;
    Frame::new()
        .fill(WARN_BG)
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0xF3, 0xDE, 0xB2)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.label(
                RichText::new("缺少按需启动组件")
                    .size(13.0)
                    .strong()
                    .color(WARN),
            );

            if !setup.projfs_ok {
                ui.add_space(5.0);
                ui.label(
                    RichText::new("未找到 System32\\ProjectedFSLib.dll。启用步骤：")
                        .size(12.0)
                        .color(NAVY),
                );
                setup_step(
                    ui,
                    "1",
                    "打开“设置 → 应用 → 可选功能 → 更多 Windows 功能”，或“控制面板 → 程序 → 启用或关闭 Windows 功能”。",
                );
                setup_step(
                    ui,
                    "2",
                    "勾选“Windows 投影文件系统”（Client-ProjFS），或在管理员 PowerShell 运行：",
                );
                Frame::new()
                    .fill(WHITE)
                    .corner_radius(CornerRadius::same(5))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS -All",
                                )
                                .monospace()
                                .size(10.5)
                                .color(BLUE),
                            )
                            .wrap(),
                        );
                    });
                setup_step(ui, "3", "完成后重启 Windows，再重新双击游戏文件。");
                note(ui, &format!("缺少：{}", setup.projfs_path.display()));
            }

            if !setup.helper_ok {
                ui.add_space(5.0);
                ui.label(
                    RichText::new("未找到同目录 newzip-game.exe")
                        .size(12.0)
                        .strong()
                        .color(NAVY),
                );
                note(
                    ui,
                    &format!(
                        "请把 newzip-game.exe 放到 {}，与 NewZip 可执行文件放在一起后重试。",
                        setup
                            .helper_path
                            .parent()
                            .map(|parent| parent.display().to_string())
                            .unwrap_or_else(|| "当前目录".to_owned())
                    ),
                );
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if !setup.projfs_ok
                    && secondary(ui, "打开系统可选功能", true).clicked()
                {
                    open_features = true;
                }
            });
            note(
                ui,
                "本程序不会自动提权，也不会修改系统设置。启用可选功能后必须重启 Windows 才会生效。",
            );
        });
    open_features
}

fn setup_step(ui: &mut egui::Ui, step: &str, text: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("{step}."))
                .size(11.5)
                .strong()
                .color(WARN),
        );
        ui.add(egui::Label::new(RichText::new(text).size(11.5).color(NAVY)).wrap());
    });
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
        ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
    }
    ui.add_space(12.0);
}

fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(7, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(fg));
        });
}

fn note(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(11.5).color(MUTED)).wrap());
}

fn info_row(ui: &mut egui::Ui, label: &str, value: &str) {
    Frame::new()
        .fill(PALE)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(label).size(11.0).color(MUTED));
                ui.add(egui::Label::new(RichText::new(value).size(12.5).color(NAVY)).wrap());
            });
        });
}

fn text_row(ui: &mut egui::Ui, badge_text: &str, text: &str, color: Color32) {
    Frame::new()
        .fill(PALE)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(badge_text).size(11.0).color(color));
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

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}（{bytes} 字节）", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_game(solid: bool) -> GameInfo {
        GameInfo {
            archive: PathBuf::from(r"C:\游戏\示例.zip"),
            index: 3,
            name: "示例游戏.exe".to_owned(),
            size: 2048,
            solid,
        }
    }

    fn ready(solid: bool) -> Games {
        Games {
            archive: Some(sample_game(solid).archive.clone()),
            game: Some(sample_game(solid)),
            state: ModalState::Ready,
            ..Default::default()
        }
    }

    #[test]
    fn idle_state_has_no_modal() {
        let games = Games::default();
        assert!(!games.modal());
        assert!(!games.can_launch());
    }

    #[test]
    fn only_popups_block_the_main_ui() {
        let mut games = Games {
            state: ModalState::Loading,
            ..Default::default()
        };
        assert!(games.modal());

        games.state = ModalState::Ready;
        assert!(games.modal());

        games.state = ModalState::Failed(Failure {
            title: "失败".to_owned(),
            message: "测试".to_owned(),
        });
        assert!(games.modal());

        games.state = ModalState::Idle;
        games.running = Some(Running {
            name: "示例.exe".to_owned(),
        });
        assert!(!games.modal(), "游戏运行时不应阻塞主界面");
    }

    #[test]
    fn launch_requires_explicit_trust_and_only_one_instance() {
        let mut games = ready(true);
        assert!(!games.can_launch(), "默认未确认可信时不得启动");

        games.confirmed = true;
        assert!(games.can_launch());

        games.running = Some(Running {
            name: "示例.exe".to_owned(),
        });
        assert!(!games.can_launch(), "已有游戏运行时不得再启动第二个");
    }

    #[test]
    fn open_is_ignored_while_a_game_is_running() {
        let mut games = Games {
            running: Some(Running {
                name: "示例.exe".to_owned(),
            }),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        games.open(&ctx, PathBuf::from("另一个.zip"), 0);
        assert!(games.load_rx.is_none());
        assert!(matches!(games.state, ModalState::Idle));
    }

    #[test]
    fn extraction_requires_an_explicit_consent_call() {
        let mut games = ready(false);
        let archive = sample_game(false).archive;
        assert_eq!(games.agree_extract(), Some(archive));
        assert!(!games.modal());
        assert!(games.game.is_none());

        let mut idle = Games::default();
        assert_eq!(idle.agree_extract(), None, "空闲时不得返回解压路径");
    }

    #[test]
    fn failure_keeps_the_entry_for_manual_extraction() {
        let mut games = ready(true);
        games.state = ModalState::Failed(Failure {
            title: "游戏未能正常运行".to_owned(),
            message: "退出码 1".to_owned(),
        });
        assert!(games.modal());
        assert_eq!(
            games.agree_extract(),
            Some(PathBuf::from(r"C:\游戏\示例.zip"))
        );
    }

    #[test]
    fn zip_inspection_reads_entry_and_non_solid_state() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("游戏.exe");
        std::fs::write(&input, b"not a real executable").unwrap();
        let archive = dir.path().join("测试.zip");
        newzip::create(&archive, &input).unwrap();

        let loaded = inspect(&archive, 0).expect("应能读取真实 ZIP");
        assert_eq!(loaded.name, "游戏.exe");
        assert_eq!(loaded.size, b"not a real executable".len() as u64);
        assert!(!loaded.solid, "ZIP 恒为非固实包");
        assert!(loaded.archive.is_absolute());
    }

    #[test]
    fn helper_error_hint_only_accepts_prefixed_chinese_lines() {
        let stderr = "[游戏自身输出] 密码是 secret\nnewzip-game 错误：无法读取压缩包条目\nnewzip-game 错误：第二条";
        assert_eq!(
            helper_error_hint(stderr).as_deref(),
            Some("无法读取压缩包条目"),
            "只取首条带前缀的中文错误，且不混入游戏输出"
        );
        assert_eq!(helper_error_hint("game says: failed\n"), None);
        assert_eq!(helper_error_hint("newzip-game 错误：ok"), None);
    }

    #[test]
    fn size_labels_are_human_readable() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1024), "1.0 KB（1024 字节）");
        assert_eq!(human_size(2 * 1024 * 1024), "2.0 MB（2097152 字节）");
    }

    #[test]
    fn tray_icon_is_hand_drawn_rgba() {
        let pixels = tray_rgba();
        assert_eq!(pixels.len(), 32 * 32 * 4);
        assert!(
            pixels[0..4].iter().all(|channel| *channel == 0),
            "角上应透明"
        );
        let center = (16 * 32 + 16) * 4;
        assert_eq!(pixels[center + 3], 0xFF, "中心应不透明");
        assert!(build_tray_icon().is_ok());
    }
}
