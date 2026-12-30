// 压缩输入 / 打开压缩包用的系统原生文件选择器：资源管理器样式 IFileOpenDialog。
// 压缩模式支持普通文件多选，同对话框内“添加当前文件夹”按钮可将当前浏览目录加入结果；
// 打开模式为单选，沿用「打开压缩包」的标题与压缩包 / 自解压过滤器，不加该按钮。
// 顶层接口：start() 在独立 STA 线程打开对话框（GUI 线程不阻塞），take() 取回结果，
// pending() 查询是否正在选择，cancel() 取消当前会话。用户取消返回 Ok(空)。
// start() 沿用原来的压缩入口；start_mode() 可指定用途，pending_mode() 查询在途用途，
// take_with_mode() 把用途与结果一起交回调用方，迟到的结果既不会串到别的用途，
// 也不会混进之后建立的草稿。

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Foundation::{HWND, S_OK};
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FDE_OVERWRITE_RESPONSE, FDE_SHAREVIOLATION_RESPONSE, FOS_ALLOWMULTISELECT,
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileDialog,
        IFileDialogControlEvents, IFileDialogControlEvents_Impl, IFileDialogCustomize,
        IFileDialogEvents, IFileDialogEvents_Impl, IFileOpenDialog, IShellItem, IShellItemArray,
        SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer, TIMERPROC};
    use windows::core::{BOOL, HRESULT, Interface, PCWSTR, implement, w};

    use super::PickMode;

    const IDC_ADD_FOLDER: u32 = 101;

    // 事件处理器：同时实现 IFileDialogEvents 与 IFileDialogControlEvents。
    // “添加当前文件夹”点击时置标志、读取当前文件夹路径并 Close(S_OK) 结束对话框。
    #[implement(IFileDialogEvents, IFileDialogControlEvents)]
    struct Handler {
        add_folder: Arc<AtomicBool>,
        folder_path: Arc<std::sync::Mutex<Option<PathBuf>>>,
        // 添加当前文件夹失败时的原因，供 pick() 返回明确错误而不是空列表。
        error: Arc<std::sync::Mutex<Option<String>>>,
    }

    impl IFileDialogEvents_Impl for Handler_Impl {
        fn OnFileOk(&self, _pfd: windows::core::Ref<'_, IFileDialog>) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnFolderChanging(
            &self,
            _pfd: windows::core::Ref<'_, IFileDialog>,
            _psifolder: windows::core::Ref<'_, IShellItem>,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnFolderChange(
            &self,
            _pfd: windows::core::Ref<'_, IFileDialog>,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnSelectionChange(
            &self,
            _pfd: windows::core::Ref<'_, IFileDialog>,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnShareViolation(
            &self,
            _pfd: windows::core::Ref<'_, IFileDialog>,
            _psi: windows::core::Ref<'_, IShellItem>,
        ) -> windows::core::Result<FDE_SHAREVIOLATION_RESPONSE> {
            Ok(FDE_SHAREVIOLATION_RESPONSE(0))
        }
        fn OnTypeChange(
            &self,
            _pfd: windows::core::Ref<'_, IFileDialog>,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnOverwrite(
            &self,
            _pfd: windows::core::Ref<'_, IFileDialog>,
            _psi: windows::core::Ref<'_, IShellItem>,
        ) -> windows::core::Result<FDE_OVERWRITE_RESPONSE> {
            Ok(FDE_OVERWRITE_RESPONSE(0))
        }
    }

    impl IFileDialogControlEvents_Impl for Handler_Impl {
        fn OnItemSelected(
            &self,
            _pfdc: windows::core::Ref<'_, IFileDialogCustomize>,
            _dwidctl: u32,
            _dwiditem: u32,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnButtonClicked(
            &self,
            pfdc: windows::core::Ref<'_, IFileDialogCustomize>,
            dwidctl: u32,
        ) -> windows::core::Result<()> {
            if dwidctl != IDC_ADD_FOLDER {
                return Ok(());
            }
            // 由 customize 接口取回对话框本体。
            let dialog: IFileDialog = match pfdc.as_ref() {
                Some(c) => match c.cast() {
                    Ok(d) => d,
                    Err(_) => return Ok(()),
                },
                None => return Ok(()),
            };
            self.add_folder.store(true, Ordering::SeqCst);
            // 读取当前文件夹路径；任一步失败都记录原因，最终由 pick() 返回明确错误。
            let outcome = current_folder_path(&dialog).and_then(|path| {
                let mut slot = self
                    .folder_path
                    .lock()
                    .map_err(|_| "保存当前文件夹路径失败：互斥锁已中毒".to_string())?;
                *slot = Some(path);
                Ok(())
            });
            if let Err(msg) = outcome
                && let Ok(mut slot) = self.error.lock()
            {
                *slot = Some(msg);
            }
            unsafe { dialog.Close(S_OK) }
        }
        fn OnCheckButtonToggled(
            &self,
            _pfdc: windows::core::Ref<'_, IFileDialogCustomize>,
            _dwidctl: u32,
            _bchecked: BOOL,
        ) -> windows::core::Result<()> {
            Ok(())
        }
        fn OnControlActivating(
            &self,
            _pfdc: windows::core::Ref<'_, IFileDialogCustomize>,
            _dwidctl: u32,
        ) -> windows::core::Result<()> {
            Ok(())
        }
    }

    // 从 IShellItem 取文件系统路径（要求 FOS_FORCEFILESYSTEM，故必有 SIGDN_FILESYSPATH）。
    fn shell_item_path(item: &IShellItem) -> windows::core::Result<PathBuf> {
        let p = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
        // 用宽字符保留 Windows 文件名（含非法 UTF-8），再释放 COM 任务内存。
        // as_wide 返回的切片可能带结尾 NUL，先去掉再转 OsString。
        let wide = unsafe { p.as_wide() };
        let wide = wide.strip_suffix(&[0u16]).unwrap_or(wide);
        let path = OsString::from_wide(wide);
        unsafe { CoTaskMemFree(Some(p.as_ptr() as *const _)) };
        Ok(PathBuf::from(path))
    }

    // 读取对话框当前所在目录的文件系统路径；失败时返回明确原因。
    fn current_folder_path(dialog: &IFileDialog) -> Result<PathBuf, String> {
        let folder =
            unsafe { dialog.GetFolder() }.map_err(|e| format!("获取当前文件夹失败: {e}"))?;
        shell_item_path(&folder).map_err(|e| format!("读取当前文件夹路径失败: {e}"))
    }

    // RAII：保证 CoInitializeEx / CoUninitialize 正确配对。
    struct ComGuard;
    impl ComGuard {
        fn new() -> Result<Self, String> {
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
                    .ok()
                    .map_err(|e| format!("CoInitializeEx 失败: {e}"))?;
            }
            Ok(ComGuard)
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    // 取消用定时器状态：回调与 Show 的模态循环同属 STA 线程，可直接操作对话框。
    std::thread_local! {
        static TIMER_STATE: RefCell<Option<(IFileOpenDialog, Arc<AtomicBool>)>> =
            const { RefCell::new(None) };
    }

    // 以“用户取消”关闭对话框：0x800704C7 == HRESULT_FROM_WIN32(ERROR_CANCELLED)。
    fn close_with_cancel(dialog: &IFileOpenDialog) {
        unsafe {
            let _ = dialog.Close(HRESULT(0x8007_04C7u32 as i32));
        }
    }

    // 定时器回调：每隔 80ms 检查取消标志，置位则关闭对话框（按用户取消处理）。
    unsafe extern "system" fn on_cancel_timer(
        _hwnd: HWND,
        _msg: u32,
        _timer_id: usize,
        _param: u32,
    ) {
        // 先从 TLS 克隆出需要的值，随即释放借用，再进行 COM 调用。
        let to_close = TIMER_STATE.with(|slot| {
            let borrowed = match slot.try_borrow() {
                Ok(b) => b,
                Err(_) => return None,
            };
            match borrowed.as_ref() {
                Some((dialog, cancel)) if cancel.load(Ordering::SeqCst) => Some((*dialog).clone()),
                _ => None,
            }
        });
        if let Some(dialog) = to_close {
            close_with_cancel(&dialog);
        }
    }

    pub fn pick(cancel: Arc<AtomicBool>, mode: PickMode) -> Result<Vec<PathBuf>, String> {
        let _com = ComGuard::new()?;

        let dialog: IFileOpenDialog = unsafe {
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)
                .map_err(|e| format!("创建文件对话框失败: {e}"))?
        };

        unsafe {
            let mut opts = dialog
                .GetOptions()
                .map_err(|e| format!("GetOptions 失败: {e}"))?;
            opts |= FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST;
            if mode == PickMode::Compress {
                opts |= FOS_ALLOWMULTISELECT;
            } else {
                // 打开压缩包只允许单选：显式清掉可能继承来的多选位。
                opts.0 &= !FOS_ALLOWMULTISELECT.0;
            }
            dialog
                .SetOptions(opts)
                .map_err(|e| format!("SetOptions 失败: {e}"))?;
        }

        // 标题、过滤器规格与标签的宽字符都必须活到 Show 返回之后。
        let title: Vec<u16> = match mode {
            PickMode::Compress => "选择要压缩的文件或文件夹",
            PickMode::OpenArchive => "打开压缩包",
        }
        .encode_utf16()
        .chain([0])
        .collect();
        let all_files: Vec<u16> = "*.*".encode_utf16().chain([0]).collect();
        let all_label: Vec<u16> = "所有文件".encode_utf16().chain([0]).collect();
        // 打开模式沿用主界面「打开压缩包」的过滤器，扩展名来自 newzip-gui 的同一份常量。
        let archive_spec = super::open_archive_wildcard();
        let archive_label: Vec<u16> = super::open_archive_filter_label()
            .encode_utf16()
            .chain([0])
            .collect();
        let sfx_label: Vec<u16> = crate::SFX_FILTER_LABEL.encode_utf16().chain([0]).collect();
        let mut sfx_spec: Vec<u16> = "*.".encode_utf16().collect();
        for (index, extension) in crate::SFX_EXTENSIONS.iter().enumerate() {
            if index > 0 {
                sfx_spec.push(u16::from(b';'));
            }
            sfx_spec.extend(extension.encode_utf16());
        }
        sfx_spec.push(0);
        // 两种模式过滤器条数不同，用 Vec 统一；宽字符由上面的局部变量持有。
        let filters: Vec<COMDLG_FILTERSPEC> = match mode {
            PickMode::Compress => vec![COMDLG_FILTERSPEC {
                pszName: PCWSTR(all_label.as_ptr()),
                pszSpec: PCWSTR(all_files.as_ptr()),
            }],
            PickMode::OpenArchive => vec![
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(archive_label.as_ptr()),
                    pszSpec: PCWSTR(archive_spec.as_ptr()),
                },
                COMDLG_FILTERSPEC {
                    pszName: PCWSTR(sfx_label.as_ptr()),
                    pszSpec: PCWSTR(sfx_spec.as_ptr()),
                },
            ],
        };
        unsafe {
            let _ = dialog.SetFileTypes(&filters);
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
        }

        let add_folder = Arc::new(AtomicBool::new(false));
        let folder_path: Arc<std::sync::Mutex<Option<PathBuf>>> =
            Arc::new(std::sync::Mutex::new(None));
        let error: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));

        let handler: IFileDialogEvents = Handler {
            add_folder: add_folder.clone(),
            folder_path: folder_path.clone(),
            error: error.clone(),
        }
        .into();

        // 压缩模式才有「添加当前文件夹」按钮（须在事件到达前注册）。
        // 打开模式不加按钮：单选一个压缩包，当前目录本身不是可打开的压缩包。
        if mode == PickMode::Compress {
            let customize: IFileDialogCustomize = dialog
                .cast()
                .map_err(|e| format!("IFileDialogCustomize 获取失败: {e}"))?;
            unsafe {
                customize
                    .AddPushButton(IDC_ADD_FOLDER, w!("添加当前文件夹"))
                    .map_err(|e| format!("AddPushButton 失败: {e}"))?;
            }
        }

        // Advise 事件处理器，cookie 用于 Unadvise。
        let cookie = unsafe {
            dialog
                .Advise(&handler)
                .map_err(|e| format!("Advise 失败: {e}"))?
        };
        // 无论结果如何，函数返回前必须 Unadvise。
        let unadvise = |d: &IFileOpenDialog, c: u32| unsafe {
            let _ = d.Unadvise(c);
        };

        // 取消支持：Show 前注册线程定时器，模态循环中轮询取消标志并关闭对话框。
        TIMER_STATE.with(|slot| {
            *slot.borrow_mut() = Some((dialog.clone(), cancel.clone()));
        });
        let timer_proc: TIMERPROC = Some(on_cancel_timer);
        let timer_id = unsafe { SetTimer(None, 0, 80, timer_proc) };

        // 无父窗口：对话框与主窗口无父子关系，NewZip 可继续接收拖放。
        let show_result = unsafe { dialog.Show(None) };

        if timer_id != 0 {
            unsafe {
                let _ = KillTimer(None, timer_id);
            }
        }
        TIMER_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });

        let mut out: Vec<PathBuf> = Vec::new();

        if add_folder.load(Ordering::SeqCst) {
            // 用户点了“添加当前文件夹”：取记录的路径并结束。
            // 失败时必须给出明确错误，不能静默返回空列表。
            unadvise(&dialog, cookie);
            let failure = error.lock().ok().and_then(|mut slot| slot.take());
            if let Some(msg) = failure {
                return Err(msg);
            }
            let path = folder_path.lock().ok().and_then(|slot| slot.clone());
            return match path {
                Some(p) => Ok(vec![p]),
                None => Err("添加当前文件夹失败：未取得当前目录路径".to_string()),
            };
        }

        match show_result {
            Ok(()) => {
                let results: IShellItemArray = match unsafe { dialog.GetResults() } {
                    Ok(r) => r,
                    Err(e) => {
                        unadvise(&dialog, cookie);
                        return Err(format!("GetResults 失败: {e}"));
                    }
                };
                let count = match unsafe { results.GetCount() } {
                    Ok(c) => c,
                    Err(e) => {
                        unadvise(&dialog, cookie);
                        return Err(format!("GetCount 失败: {e}"));
                    }
                };
                for i in 0..count {
                    let item = match unsafe { results.GetItemAt(i) } {
                        Ok(it) => it,
                        Err(e) => {
                            unadvise(&dialog, cookie);
                            return Err(format!("GetItemAt({i}) 失败: {e}"));
                        }
                    };
                    match shell_item_path(&item) {
                        Ok(p) => out.push(p),
                        Err(e) => {
                            unadvise(&dialog, cookie);
                            return Err(format!("shell_item_path({i}) 失败: {e}"));
                        }
                    }
                }
            }
            Err(e) => {
                unadvise(&dialog, cookie);
                // 0x800704C7 == HRESULT_FROM_WIN32(ERROR_CANCELLED)：用户取消。
                if e.code() == HRESULT(0x8007_04C7u32 as i32) {
                    // 用户取消：正常返回空列表，不当作错误。
                    return Ok(Vec::new());
                }
                return Err(format!("Show 失败: {e}"));
            }
        }

        unadvise(&dialog, cookie);
        Ok(out)
    }
}

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// 选择结果：Ok 为选中的路径（用户取消为空列表），Err 为失败原因。
pub(super) type PickResult = Result<Vec<PathBuf>, String>;

/// 一次选择会话的用途：决定对话框标题、过滤器、是否多选与「添加当前文件夹」按钮，
/// 也决定结果回到界面后走打开还是压缩。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PickMode {
    /// 压缩输入：可多选，标题「选择要压缩的文件或文件夹」，加「添加当前文件夹」。
    Compress,
    /// 打开压缩包：单选，沿用「打开压缩包」标题与压缩包 / 自解压过滤器。
    OpenArchive,
}

/// 当前会话：结果接收端、取消标志与用途成对保存。
struct Session {
    rx: Receiver<PickResult>,
    cancel: Arc<AtomicBool>,
    mode: PickMode,
}

// 会话只属于 GUI 线程：旧会话被丢弃后其结果无法进入新会话；
// 取结果时同时核对用途，迟到的结果不会串到别的用途。
std::thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

/// 打开模式「压缩包」过滤器标签：与主界面「打开压缩包」对话框一致。
const OPEN_ARCHIVE_FILTER_LABEL: &str = "压缩包";

/// 打开模式「压缩包」过滤规格：`*.zip;*.7z;…`。
///
/// 扩展名直接取自 newzip-gui 的 [`crate::open_filter_extensions`]（含 RAR 续卷），
/// 不在这里另抄一份。
#[cfg(windows)]
pub(super) fn open_archive_wildcard() -> Vec<u16> {
    let extensions = crate::open_filter_extensions();
    let mut spec: Vec<u16> = Vec::new();
    for (index, extension) in extensions.iter().enumerate() {
        if index > 0 {
            spec.push(u16::from(b';'));
        }
        spec.extend("*.".encode_utf16());
        spec.extend(extension.encode_utf16());
    }
    spec.push(0);
    spec
}

/// 打开模式「压缩包」过滤器标签（纯文本，宽字符化由调用方完成）。
pub(super) fn open_archive_filter_label() -> &'static str {
    OPEN_ARCHIVE_FILTER_LABEL
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use super::PickMode;

    // 非 Windows 平台回退到 rfd 文件对话框；打开模式只用压缩包扩展名过滤，
    // 与 Windows 的标题 / 过滤器保持一致。
    pub fn pick(_cancel: Arc<AtomicBool>, mode: PickMode) -> Result<Vec<PathBuf>, String> {
        let dialog = crate::file_dialog();
        match mode {
            PickMode::Compress => Ok(dialog.pick_files().unwrap_or_default()),
            PickMode::OpenArchive => Ok(dialog
                .add_filter(
                    super::open_archive_filter_label(),
                    crate::open_filter_extensions().as_slice(),
                )
                .add_filter(crate::SFX_FILTER_LABEL, crate::SFX_EXTENSIONS)
                .set_title("打开压缩包")
                .pick_file()
                .into_iter()
                .collect()),
        }
    }
}

/// 打开系统原生文件选择器（压缩输入）：对话框在独立 STA 线程运行，GUI 线程不阻塞。
pub(super) fn start(ctx: &eframe::egui::Context) -> Result<(), String> {
    start_mode(ctx, PickMode::Compress)
}

/// 打开系统原生文件选择器并指定用途；已有在途会话时拒绝，绝不静默替换。
pub(super) fn start_mode(ctx: &eframe::egui::Context, mode: PickMode) -> Result<(), String> {
    if pending(ctx) {
        return Err("文件选择器已在运行".to_string());
    }
    let (tx, rx) = channel::<PickResult>();
    let cancel = Arc::new(AtomicBool::new(false));
    install(rx, cancel.clone(), mode);

    #[cfg(windows)]
    {
        let gui = (*ctx).clone();
        if let Err(e) = std::thread::Builder::new()
            .name("native-pick".to_string())
            .spawn(move || {
                let result = imp::pick(cancel, mode);
                // 会话可能已被取消丢弃，发送失败属正常情况。
                let _ = tx.send(result);
                gui.request_repaint();
            })
        {
            SESSION.with(|slot| {
                *slot.borrow_mut() = None;
            });
            return Err(format!("启动文件选择线程失败: {e}"));
        }
    }

    #[cfg(not(windows))]
    {
        let result = imp::pick(cancel, mode);
        let _ = tx.send(result);
    }

    Ok(())
}

/// 取回选择结果：结果就绪时返回并结束会话，未就绪时保持会话等待。
pub(super) fn take(_ctx: &eframe::egui::Context) -> Option<PickResult> {
    take_with_mode(_ctx).map(|(_, result)| result)
}

/// 取回选择结果并带上该会话的用途：由调用方核对，防止迟到的结果串到别的入口。
pub(super) fn take_with_mode(_ctx: &eframe::egui::Context) -> Option<(PickMode, PickResult)> {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let session = match slot.take() {
            Some(s) => s,
            None => return None,
        };
        match session.rx.try_recv() {
            Ok(result) => Some((session.mode, result)),
            Err(TryRecvError::Empty) => {
                *slot = Some(session);
                None
            }
            // 线程异常退出：报告错误并结束会话。
            Err(TryRecvError::Disconnected) => {
                Some((session.mode, Err("文件选择线程已意外结束".to_string())))
            }
        }
    })
}

/// 是否正在选择文件。
pub(super) fn pending(_ctx: &eframe::egui::Context) -> bool {
    SESSION.with(|slot| slot.borrow().is_some())
}

/// 在途会话的用途；没有会话时为 `None`。拖入分流据此区分打开与压缩。
pub(super) fn pending_mode(_ctx: &eframe::egui::Context) -> Option<PickMode> {
    SESSION.with(|slot| slot.borrow().as_ref().map(|session| session.mode))
}

/// 取消当前选择：丢弃会话并通知后台线程关闭对话框。
pub(super) fn cancel(_ctx: &eframe::egui::Context) {
    SESSION.with(|slot| {
        if let Some(session) = slot.borrow_mut().take() {
            session.cancel.store(true, Ordering::SeqCst);
        }
    });
}

/// 建立会话：GUI 线程独占。
fn install(rx: Receiver<PickResult>, cancel: Arc<AtomicBool>, mode: PickMode) {
    SESSION.with(|slot| {
        *slot.borrow_mut() = Some(Session { rx, cancel, mode });
    });
}

/// 仅供测试：不打开系统窗口，直接建立「压缩选择器在途」会话。
///
/// 返回的发送端由调用方持有，避免接收端立刻变为断开；测试结束时丢弃即可。
#[cfg(test)]
pub(super) fn install_pending_for_test() -> std::sync::mpsc::Sender<PickResult> {
    install_pending_mode_for_test(PickMode::Compress)
}

/// 仅供测试：按指定用途建立「选择器在途」会话。
#[cfg(test)]
pub(super) fn install_pending_mode_for_test(mode: PickMode) -> std::sync::mpsc::Sender<PickResult> {
    let (tx, rx) = channel();
    install(rx, Arc::new(AtomicBool::new(false)), mode);
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn ctx() -> eframe::egui::Context {
        eframe::egui::Context::default()
    }

    #[test]
    fn pending_reflects_session_state() {
        let c = ctx();
        assert!(!pending(&c));
        assert_eq!(pending_mode(&c), None);
        let (_tx, rx) = channel();
        install(rx, Arc::new(AtomicBool::new(false)), PickMode::Compress);
        assert!(pending(&c));
        assert_eq!(pending_mode(&c), Some(PickMode::Compress));
    }

    /// 会话用途随结果一起返回：打开模式与压缩模式互不混淆。
    #[test]
    fn take_with_mode_reports_the_session_mode() {
        let c = ctx();
        let (tx, rx) = channel();
        install(rx, Arc::new(AtomicBool::new(false)), PickMode::OpenArchive);
        assert_eq!(pending_mode(&c), Some(PickMode::OpenArchive));
        tx.send(Ok(vec![PathBuf::from("包.zip")])).unwrap();
        let (mode, result) = take_with_mode(&c).expect("结果已就绪");
        assert_eq!(mode, PickMode::OpenArchive);
        assert_eq!(result.unwrap(), vec![PathBuf::from("包.zip")]);
        assert!(!pending(&c));
    }

    #[test]
    fn take_returns_ready_result_and_ends_session() {
        let c = ctx();
        let (tx, rx) = channel();
        install(rx, Arc::new(AtomicBool::new(false)), PickMode::Compress);
        tx.send(Ok(vec![PathBuf::from("a.txt")])).unwrap();
        let out = take(&c).expect("结果已就绪");
        assert_eq!(out.unwrap(), vec![PathBuf::from("a.txt")]);
        assert!(!pending(&c));
    }

    #[test]
    fn take_keeps_session_while_result_pending() {
        let c = ctx();
        let (tx, rx) = channel();
        install(rx, Arc::new(AtomicBool::new(false)), PickMode::Compress);
        assert!(take(&c).is_none());
        assert!(pending(&c));
        tx.send(Ok(Vec::new())).unwrap();
    }

    #[test]
    fn cancel_drops_session_and_sets_flag() {
        let c = ctx();
        let (tx, rx) = channel();
        let flag = Arc::new(AtomicBool::new(false));
        install(rx, flag.clone(), PickMode::OpenArchive);
        cancel(&c);
        assert!(flag.load(Ordering::SeqCst));
        assert!(!pending(&c));
        // 会话已丢弃，旧线程的结果无处可送。
        assert!(tx.send(Ok(vec![PathBuf::from("old")])).is_err());
    }

    #[test]
    fn restart_after_cancel_ignores_old_result() {
        let c = ctx();
        let (tx_old, rx_old) = channel();
        install(
            rx_old,
            Arc::new(AtomicBool::new(false)),
            PickMode::OpenArchive,
        );
        cancel(&c);

        let (tx_new, rx_new) = channel();
        install(rx_new, Arc::new(AtomicBool::new(false)), PickMode::Compress);
        // 旧会话的结果不能污染新会话。
        assert!(tx_old.send(Ok(vec![PathBuf::from("old")])).is_err());
        tx_new.send(Ok(vec![PathBuf::from("new")])).unwrap();

        let (mode, out) = take_with_mode(&c).expect("新会话结果已就绪");
        assert_eq!(mode, PickMode::Compress);
        assert_eq!(out.unwrap(), vec![PathBuf::from("new")]);
        assert!(!pending(&c));
    }
}
