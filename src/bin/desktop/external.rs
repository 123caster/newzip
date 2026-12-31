//! 「用外部编辑器编辑…」：把普通 ZIP 中的单个条目解到独立私有临时目录，
//! 交给用户显式选择的本地编辑器程序修改，确认后再写回压缩包。
//!
//! 安全约束：
//! * 只接受普通 `.zip`（默认代码页、未加密、非分卷、非目录条目）；
//! * 只运行用户通过文件对话框显式选择的程序，参数只有临时文件路径，
//!   既不执行条目本身，也不走系统关联或 shell；
//! * 临时目录内固定使用 `document.txt` / `document.bin`，不使用原条目名；
//! * 编辑器的工作目录是编辑器程序所在目录，绝不指向临时目录；
//! * 编辑器必须成功退出、文件确有变化、未超限且原压缩包未被改动才允许写回。
//!
//! 与 cache 的接入：会话目录登记在 `options.temp_dir` 指定的应用根清单中，
//! 结束/移交时销账；用户「保留临时文件」转交 `cache::handoff` 长期保留。
//! `options.editor` 预填编辑器路径，启动仍需面板里的逐次确认。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Child;

use eframe::egui;
use newzip::Entry;

use super::MAX_EDIT_BYTES;
use crate::App;
use crate::cache;
use crate::options::Options;

/// 临时目录内的固定文件名；文本与二进制按 UTF-8 可解码性区分。
const TEXT_NAME: &str = "document.txt";
const BINARY_NAME: &str = "document.bin";

/// 一次外部编辑会话；`TempDir` 随会话存活，失败编辑也不会被提前删除。
pub(super) struct Session {
    pub(super) index: usize,
    pub(super) name: String,
    /// `Drop` 类型不能部分移动字段，故用 Option 包装；移交（into_temp/keep_temp）后置 None。
    temp: Option<tempfile::TempDir>,
    path: PathBuf,
    original: Vec<u8>,
    pub(super) fingerprint: (u64, u64),
    child: Option<Child>,
    pub(super) review: Option<Review>,
    pub(super) error: Option<String>,
    /// 通过 cache 清单登记的名字；登记失败（回退会话目录）时为 `None`。
    pub(super) registered: Option<String>,
    /// 会话已移交（用户点「保留临时文件」）→ 缓存在启动清理时跳过。
    handed_off: bool,
    /// 会话建在哪个缓存根上（Drop 销账与 handoff 需要）。
    options: Options,
    /// 会话实际使用的编辑器路径（设置项预填，再经文件对话框确认）。
    pub(super) editor: Option<PathBuf>,
}

impl Drop for Session {
    /// 会话结束时兜底：未移交、也未显式处理的登记项从缓存清单销账，
    /// 防止面板关闭/异常路径残留幽灵登记（`temp` 字段随后自动删除目录）。
    fn drop(&mut self) {
        if self.handed_off {
            return; // 保留目录与 keep 登记，由用户取回
        }
        if let Some(name) = self.registered.take() {
            let _ = cache::forget(&self.options, &name);
        }
    }
}

/// 设置项 `options.editor` 预填的候选编辑器路径；仅为 `Session::editor` 的初值，
/// 真正的执行始终需要用户在面板里显式确认（见 `show` 的「使用已选编辑器」）。
fn preset_editor(opt: &Options) -> Option<PathBuf> {
    let configured = opt.editor.trim();
    if configured.is_empty() {
        None
    } else {
        Some(PathBuf::from(configured))
    }
}

/// 编辑器退出后的检查结果；只有 `bytes` 非空才允许进入写回确认。
pub(super) struct Review {
    pub(super) changed: bool,
    pub(super) bytes: Option<Vec<u8>>,
    pub(super) message: String,
}

/// 原包的 (长度, CRC-32) 指纹，用于写回前的变动保护。
pub(super) fn fingerprint(archive: &Path) -> Result<(u64, u64), String> {
    let mut file =
        std::fs::File::open(archive).map_err(|error| format!("无法打开压缩包：{error}"))?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut len = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("无法读取压缩包：{error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        len += read as u64;
    }
    Ok((len, u64::from(hasher.finalize())))
}

/// 原包指纹必须与开始编辑时完全一致，否则拒绝写回。
pub(super) fn verify_unchanged(archive: &Path, expected: (u64, u64)) -> Result<(), String> {
    let current = fingerprint(archive)?;
    if current == expected {
        Ok(())
    } else {
        Err("原压缩包在编辑期间已被改动，已拒绝写回（临时文件仍保留）".to_owned())
    }
}

/// 同目录下存在 `.z01` / `.zip.001` 之类的分卷时拒绝。
fn has_split_siblings(archive: &Path) -> bool {
    let Some(parent) = archive.parent() else {
        return false;
    };
    let Some(stem) = archive.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    let mut volume = String::with_capacity(stem.len() + 4);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let lower = name.to_ascii_lowercase();
        volume.clear();
        volume.push_str(&stem.to_ascii_lowercase());
        volume.push_str(".z01");
        if lower == volume {
            return true;
        }
        volume.truncate(stem.len());
        volume.push_str(".zip.001");
        if lower == volume {
            return true;
        }
    }
    false
}

impl Session {
    /// 解出条目并准备好临时文件；加密、分卷、目录与超限条目一律拒绝。
    ///
    /// 临时目录优先落在 cache 管理的应用临时根（`opt.temp_dir` 自定义时同样生效），
    /// 并向清单登记；登记失败时回退到独立系统会话目录（沿用旧行为），保证编辑可用。
    /// `opt.editor` 预填编辑器选择：用户仍需在面板里显式确认后才启动。
    pub(super) fn prepare_with_options(
        archive: &Path,
        files: &[Entry],
        index: usize,
        opt: &Options,
    ) -> Result<Self, String> {
        let entry = files
            .get(index)
            .ok_or_else(|| "所选条目已不存在，请刷新后重试".to_owned())?;
        if entry.is_dir {
            return Err("文件夹不能用外部编辑器编辑".to_owned());
        }
        if entry.size >= MAX_EDIT_BYTES {
            let size = entry.size;
            return Err(format!("文件大小 {size} 字节，不小于 2 MiB 编辑上限"));
        }
        if has_split_siblings(archive) {
            return Err("分卷压缩包不支持外部编辑".to_owned());
        }
        // 混合包里允许编辑未加密条目；只有选中条目本身加密时才拒绝，
        // 因为回写会以明文替换它，从而丢掉加密标志。
        let read_only = newzip::zip_encryption_flags(archive)
            .map_err(|error| format!("无法读取加密状态：{error}"))
            .map(|flags| newzip::edit::read_only_entries(files, &flags))?;
        if read_only.get(index).copied().unwrap_or(true) {
            return Err("所选条目已加密，加密条目只读，不能用外部编辑器编辑".to_owned());
        }

        let original = newzip::read_entry(archive, index, None, MAX_EDIT_BYTES)
            .map_err(|error| format!("读取条目失败：{error}"))?;
        let fingerprint = fingerprint(archive)?;

        // 先建会话目录：登记在清单中的项才被“立即清理”确认归属；登记失败
        // 或安全校验不通过时回退到独立系统临时目录（本次编辑仍可用）。
        let (temp, registered) = match cache::create_temp_dir(opt, "外部编辑") {
            Ok(temp) => {
                let registered = temp
                    .path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned);
                (temp, registered)
            }
            Err(_) => {
                let temp = tempfile::Builder::new()
                    .prefix("newzip-edit-")
                    .tempdir()
                    .map_err(|error| format!("无法创建临时目录：{error}"))?;
                (temp, None)
            }
        };
        let name = if std::str::from_utf8(&original).is_ok() {
            TEXT_NAME
        } else {
            BINARY_NAME
        };
        let path = temp.path().join(name);
        std::fs::write(&path, &original).map_err(|error| format!("无法写入临时文件：{error}"))?;

        // 外部编辑打开的是明文临时副本：把源包的下载来源标记带到这份副本上，
        // 让外部程序打开时仍保留“来自互联网”的系统提示（与另存单个条目一致）。
        // 尽力而为：源包没有标记、文件系统不支持 ADS 或写失败都不影响编辑流程。
        let _ = newzip::zone::propagate_zone_files(archive, std::slice::from_ref(&path));

        let editor = preset_editor(opt);

        Ok(Self {
            index,
            name: entry.name.trim_end_matches(['/', '\\']).to_owned(),
            temp: Some(temp),
            path,
            original,
            fingerprint,
            child: None,
            review: None,
            error: None,
            registered,
            handed_off: false,
            options: opt.clone(),
            editor,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// 会话临时目录路径；移交后为兜底空路径（仅供仍在会话期使用）。
    fn temp_dir_path(&self) -> &Path {
        self.temp
            .as_ref()
            .map(tempfile::TempDir::path)
            .unwrap_or(Path::new(""))
    }

    pub(super) fn running(&self) -> bool {
        self.child.is_some()
    }

    /// 只启动用户显式选定的本地编辑器程序，参数仅为临时文件路径。
    ///
    /// 校验全部通过才会 `spawn`：必须是本地磁盘上的绝对 `.exe` 路径，
    /// 拒绝相对路径、UNC、设备前缀、含 `..` 的路径、脚本以及链接/重解析点；
    /// 程序与其工作目录都不得位于本会话的临时目录之内。
    pub(super) fn launch(&mut self, editor: &Path) -> Result<(), String> {
        if self.child.is_some() {
            return Err("编辑器已在运行".to_owned());
        }
        if !editor.is_absolute() || editor.file_name().is_none() {
            return Err("只接受本地绝对路径的编辑器程序".to_owned());
        }
        #[cfg(windows)]
        {
            let raw = editor.as_os_str().to_string_lossy();
            let bytes = raw.as_bytes();
            // 形如 `X:\...` 的本地磁盘路径；UNC(`\\server\share`)、设备路径(`\\?\`、`\\.\`)
            // 与盘符相对路径(`C:foo`) 都会被拒绝。
            let local_drive = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/');
            if !local_drive {
                return Err("只接受本地磁盘上的绝对路径（拒绝 UNC 与设备路径）".to_owned());
            }
            let is_exe = editor
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("exe"));
            if !is_exe {
                return Err("只接受 .exe 可执行程序，已拒绝脚本或其它文件".to_owned());
            }
        }
        if editor
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err("编辑器路径不能包含上级目录".to_owned());
        }

        let meta = std::fs::symlink_metadata(editor)
            .map_err(|error| format!("无法访问所选编辑器：{error}"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("所选编辑器不是普通文件（链接已拒绝）".to_owned());
        }

        // 不跟随重解析点打开程序本身，链接、交汇点与其它重解析点一律拒绝。
        #[cfg(windows)]
        {
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(editor)
                .map_err(|error| format!("无法访问所选编辑器：{error}"))?;
            let opened = file
                .metadata()
                .map_err(|error| format!("无法访问所选编辑器：{error}"))?;
            if opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || opened.file_type().is_symlink()
                || !opened.is_file()
            {
                return Err("所选编辑器是链接或重解析点，已拒绝".to_owned());
            }
        }

        let session_dir = std::fs::canonicalize(self.temp_dir_path())
            .map_err(|error| format!("无法确认临时目录：{error}"))?;
        let program = std::fs::canonicalize(editor)
            .map_err(|error| format!("无法访问所选编辑器：{error}"))?;
        if program.starts_with(&session_dir) {
            return Err("编辑器程序不能位于临时会话目录内".to_owned());
        }

        let workdir = editor
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let resolved_workdir = std::fs::canonicalize(workdir)
            .map_err(|error| format!("无法确认编辑器工作目录：{error}"))?;
        if resolved_workdir.starts_with(&session_dir) {
            return Err("编辑器工作目录不能位于临时会话目录内".to_owned());
        }

        let child = std::process::Command::new(editor)
            .arg(&self.path)
            .current_dir(workdir)
            .spawn()
            .map_err(|error| format!("无法启动编辑器：{error}"))?;
        self.child = Some(child);
        Ok(())
    }

    /// 轮询编辑器是否退出；退出后立刻做一次检查。
    pub(super) fn poll(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                if status.success() {
                    self.review = Some(self.inspect());
                } else {
                    self.error = Some(format!(
                        "编辑器未成功退出（{status}），未修改压缩包；临时文件仍保留"
                    ));
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                self.child = None;
                self.error = Some(format!("无法等待编辑器：{error}"));
                true
            }
        }
    }

    /// 检查临时文件：必须是普通文件、未超限且确有变化。
    ///
    /// 以不跟随重解析点的方式打开（Windows 用 `FILE_FLAG_OPEN_REPARSE_POINT`），
    /// 链接、交汇点等重解析点一律拒绝；读取时按 `MAX_EDIT_BYTES` 限量，
    /// 读后再次核对长度，避免对任意大小文件做整体读取。
    pub(super) fn inspect(&self) -> Review {
        let checked = (|| -> Result<Vec<u8>, String> {
            let meta = std::fs::symlink_metadata(&self.path)
                .map_err(|error| format!("无法读取临时文件：{error}"))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("临时文件已不是普通文件，已拒绝写回".to_owned());
            }
            let len = meta.len();
            if len >= MAX_EDIT_BYTES {
                return Err(format!("修改后大小 {len} 字节，不小于 2 MiB 编辑上限"));
            }

            #[cfg(windows)]
            let file = {
                use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

                const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&self.path)
                    .map_err(|error| format!("无法读取临时文件：{error}"))?;
                let opened = file
                    .metadata()
                    .map_err(|error| format!("无法读取临时文件：{error}"))?;
                if opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    || opened.file_type().is_symlink()
                    || !opened.is_file()
                {
                    return Err("临时文件已是链接或重解析点，已拒绝写回".to_owned());
                }
                file
            };
            #[cfg(not(windows))]
            let file = {
                let file = std::fs::File::open(&self.path)
                    .map_err(|error| format!("无法读取临时文件：{error}"))?;
                let opened = file
                    .metadata()
                    .map_err(|error| format!("无法读取临时文件：{error}"))?;
                if opened.file_type().is_symlink() || !opened.is_file() {
                    return Err("临时文件已是链接或重解析点，已拒绝写回".to_owned());
                }
                file
            };

            let mut bytes = Vec::new();
            // 借用的句柄限量读取，原句柄保留用于读后复核长度。
            Read::take(&file, MAX_EDIT_BYTES)
                .read_to_end(&mut bytes)
                .map_err(|error| format!("无法读取临时文件：{error}"))?;

            let after = file
                .metadata()
                .map_err(|error| format!("无法读取临时文件：{error}"))?
                .len();
            if after >= MAX_EDIT_BYTES {
                return Err(format!("修改后大小 {after} 字节，不小于 2 MiB 编辑上限"));
            }
            Ok(bytes)
        })();

        match checked {
            Ok(bytes) if bytes == self.original => Review {
                changed: false,
                bytes: None,
                message: "文件没有变化，未修改压缩包".to_owned(),
            },
            Ok(bytes) => Review {
                changed: true,
                message: "检测到变化，确认后才会写回压缩包".to_owned(),
                bytes: Some(bytes),
            },
            Err(message) => Review {
                changed: false,
                bytes: None,
                message,
            },
        }
    }

    /// 取出待写回的新内容；只有确有变化时才返回。
    pub(super) fn take_bytes(&mut self) -> Option<Vec<u8>> {
        self.review.as_mut().and_then(|review| review.bytes.take())
    }

    /// 编辑器仍在运行时主动检查临时文件是否已保存变化。
    ///
    /// 只做预览，绝不在本函数里写回；返回 `true` 表示检测到变化且面板会
    /// 给出「确认写回压缩包」按钮。检查失败（文件被替换为链接、超限等）
    /// 时把错误记到 `review.message`，不覆盖编辑器进程。
    pub(super) fn inspect_running(&mut self) -> bool {
        if !self.running() {
            return false;
        }
        let review = self.inspect();
        let has_bytes = review.changed && review.bytes.is_some();
        self.review = Some(review);
        has_bytes
    }

    /// 把当前已检查出的新内容另存为副本；绝不改动原压缩包。
    ///
    /// 原包在编辑期间被另一程序替换时，写回路径会拒绝；这条出口让用户把
    /// 临时文件保存到原包旁边的独立文件里（例如 `.edited.zip` 或带序号的
    /// 名称），目标已存在时拒绝覆盖。返回保存后的路径。
    pub(super) fn save_copy_beside(&mut self, archive: &Path) -> Result<PathBuf, String> {
        let bytes = self
            .review
            .as_ref()
            .and_then(|review| review.bytes.as_deref())
            .ok_or_else(|| "没有可另存的已检查修改；请先点击「检查变化」".to_owned())?;
        let parent = archive
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let stem = archive
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("edited");
        let suffix = archive
            .extension()
            .and_then(|value| value.to_str())
            .map(|ext| format!(".{ext}"))
            .unwrap_or_default();
        let mut index = 0_usize;
        loop {
            let name = if index == 0 {
                format!("{stem}.edited{suffix}")
            } else {
                format!("{stem}.edited.{index}{suffix}")
            };
            let candidate = parent.join(name);
            if !candidate.exists() {
                std::fs::write(&candidate, bytes)
                    .map_err(|error| format!("另存副本失败：{error}"))?;
                return Ok(candidate);
            }
            index += 1;
        }
    }

    /// 交出临时目录的所有权：写回任务把它带进后台，成功才释放，失败调用 `keep()`。
    /// 登记项转为 keep（移交保留）而不是销账：后台任务进行期间目录绝不会被
    /// “立即清理”触碰；任务结束目录删除后，keep 项会在下次清理中作为“已不存在”销账。
    pub(super) fn into_temp(mut self) -> tempfile::TempDir {
        if let Some(name) = self.registered.take() {
            let _ = cache::handoff(&self.options, &name);
        }
        self.temp.take().expect("会话已移交")
    }

    /// 放弃会话但保留临时目录，返回保留下来的路径供界面告知用户。
    pub(super) fn keep_temp(&mut self) -> PathBuf {
        self.handed_off = true;
        self.temp.take().map(|temp| temp.keep()).unwrap_or_else(|| {
            self.path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        })
    }

    /// 确认写回前再检查一次临时文件。
    ///
    /// 与预览内容一致才返回 `true`；预览之后文件又被改动（或已不可用）时更新预览，
    /// 返回 `false`，必须由用户重新确认，绝不拿未经确认的字节写回。
    pub(super) fn recheck(&mut self) -> bool {
        let preview = self
            .review
            .as_ref()
            .and_then(|review| review.bytes.as_deref());
        let Some(preview) = preview else {
            return false;
        };
        let fresh = self.inspect();
        let same = matches!(&fresh.bytes, Some(bytes) if bytes.as_slice() == preview);
        if same {
            return true;
        }
        self.review = Some(match fresh.bytes {
            Some(bytes) => Review {
                changed: true,
                bytes: Some(bytes),
                message: "临时文件在预览之后又被修改；请重新确认是否写回".to_owned(),
            },
            None => fresh,
        });
        false
    }
}

/// 入口：校验压缩包与选择后准备会话（临时目录走 cache 应用根，编辑器预填设置值）。
pub(super) fn start(app: &mut App) {
    let Some(archive) = app.archive.clone() else {
        super::fail(app, "请先打开压缩包");
        return;
    };
    if app.options.codepage != 0 {
        super::fail(app, "当前不是默认代码页；请先切回默认代码页再外部编辑");
        return;
    }
    if !super::is_plain_zip(&archive) {
        super::fail(app, "仅普通 .zip 压缩包支持外部编辑");
        return;
    }
    let indices = app.browser.selection();
    let index = match super::pick_text_index(&app.files, &indices) {
        Ok(index) => index,
        Err(message) => {
            super::fail(app, message);
            return;
        }
    };
    match Session::prepare_with_options(&archive, &app.files, index, &app.options) {
        Ok(session) => {
            app.more.external = Some(session);
            super::note(app, "已准备临时文件；请确认或改选你信任的本地编辑器程序");
        }
        Err(message) => super::fail(app, message),
    }
}

/// 面板：选择编辑器 → 等待保存并关闭 → 二次确认写回。
pub(super) fn show(app: &mut App, ctx: &egui::Context) {
    let Some(mut session) = app.more.external.take() else {
        return;
    };

    // 关闭主窗口前必须先结束会话：临时目录随会话清理，绝不悄悄丢掉用户的编辑内容。
    if ctx.input(|input| input.viewport().close_requested()) {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        super::note(
            app,
            "请先在「用外部编辑器编辑」面板中结束编辑会话，再关闭主窗口",
        );
    }

    // 轮询放在绘制之前：下面的界面只读已定稿的状态，闭包里不再同时借用会话。
    if session.running() {
        session.poll();
    }
    let waiting = session.running();
    let temp_path = session.path().display().to_string();
    let name = session.name.clone();
    let error = session.error.clone();
    let message = session.review.as_ref().map(|review| review.message.clone());
    let has_bytes = session
        .review
        .as_ref()
        .is_some_and(|review| review.changed && review.bytes.is_some());
    let mut close = false;
    let mut keep = false;
    let mut write = false;
    let mut inspect = false;
    let mut save_copy = false;

    egui::Window::new("用外部编辑器编辑")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(format!("条目：{name}"));
            ui.label(format!("临时文件：{temp_path}"));
            ui.colored_label(
                super::ERROR,
                "只会运行你在下一步显式选择的本地程序；请只选择你信任的编辑器。",
            );
            ui.label("本程序不会执行该条目，也不会使用系统关联或 shell 打开它。");

            if waiting {
                ui.separator();
                if let Some(program) = session.editor.as_deref() {
                    ui.label(format!("编辑器：{}", program.display()));
                }
                ui.label("请在编辑器中保存文件。");
                ui.label("保存后点「检查变化」，确认无误再写回压缩包；编辑器关闭后也会自动检查。");
                if ui.button("检查变化").clicked() {
                    inspect = true;
                }
                if let Some(message) = &message {
                    ui.label(message.clone());
                    if has_bytes {
                        if ui.button("确认写回压缩包").clicked() {
                            // 预览之后文件又被改动时只更新预览，必须由用户重新确认。
                            write = session.recheck();
                        }
                        if ui.button("放弃修改").clicked() {
                            close = true;
                        }
                    }
                }
            } else if let Some(message) = &error {
                ui.separator();
                ui.colored_label(super::ERROR, message);
                ui.label("编辑内容仍在临时文件中；可保留它以便手工取回，或关闭并清理。");
                if ui.button("保留临时文件并关闭").clicked() {
                    keep = true;
                }
                if ui.button("关闭并清理临时文件").clicked() {
                    close = true;
                }
            } else if let Some(message) = &message {
                ui.separator();
                ui.label(message.clone());
                if has_bytes {
                    // 原包在编辑期间被替换时，写回会失败；先给出一条不覆盖原包的出口。
                    let unchanged = app
                        .archive
                        .as_deref()
                        .map(|archive| verify_unchanged(archive, session.fingerprint).is_ok());
                    match unchanged {
                        Some(true) => {
                            if ui.button("确认写回压缩包").clicked() {
                                // 预览之后文件又被改动时只更新预览，必须由用户重新确认。
                                write = session.recheck();
                            }
                            if ui.button("放弃修改").clicked() {
                                close = true;
                            }
                        }
                        Some(false) => {
                            ui.colored_label(
                                super::ERROR,
                                "原压缩包已被改动：不能写回，只能另存为副本。",
                            );
                            if ui.button("另存为副本…").clicked() {
                                save_copy = true;
                            }
                            if ui.button("放弃修改").clicked() {
                                close = true;
                            }
                        }
                        None => {
                            ui.colored_label(super::ERROR, "当前压缩包已不可用，只能另存为副本。");
                            if ui.button("另存为副本…").clicked() {
                                save_copy = true;
                            }
                            if ui.button("放弃修改").clicked() {
                                close = true;
                            }
                        }
                    }
                } else if ui.button("关闭并清理临时文件").clicked() {
                    close = true;
                }
            } else {
                ui.separator();
                // 设置中心可预填编辑器路径（options.editor），但启动仍必须逐次点击确认；
                // 预填程序失效时 launch 会报错并回到手动选择。
                let preset = session.editor.clone();
                if let Some(program) = preset.as_deref() {
                    let label = format!("使用已设置编辑器启动：{}", program.display());
                    if ui.button(label).clicked()
                        && let Err(message) = session.launch(program)
                    {
                        session.editor = None; // 手动确认后重新选择，不沿用失效路径
                        session.error = Some(message);
                    }
                }
                if ui.button("选择编辑器…").clicked()
                    && let Some(editor) = crate::file_dialog()
                        .set_title("选择可信的本地编辑器程序")
                        .add_filter("程序", &["exe"])
                        .pick_file()
                    && let Err(message) = session.launch(&editor)
                {
                    session.error = Some(message);
                }
                if ui.button("取消（清理临时文件）").clicked() {
                    close = true;
                }
            }

            ui.separator();
            ui.label("关闭或取消本面板会清理临时文件；写回失败时临时文件会保留并报出路径。");
        });

    if inspect {
        session.inspect_running();
    }

    if write && let Some(bytes) = session.take_bytes() {
        // 原包校验、备份、改包与重读全部在后台完成；UI 线程不再做整包 CRC 扫描。
        // 临时目录的所有权交给后台任务：成功才释放，失败保留并报出路径。
        // into_temp 移交后 Session 析构自动从缓存清单销账，后台目录不会被清理触碰。
        let (index, fingerprint) = (session.index, session.fingerprint);
        let temp = session.into_temp();
        super::super::actions::replace_external(
            app,
            ctx,
            index,
            bytes,
            temp,
            move |archive: &Path| verify_unchanged(archive, fingerprint),
        );
        ctx.request_repaint();
        return;
    }

    if save_copy {
        // 原包可能已被另一程序替换，因此另存路径只依赖原包所在目录，不写回原包。
        let Some(archive) = app.archive.clone() else {
            session.error = Some("原压缩包已关闭，无法另存为副本".to_owned());
            app.more.external = Some(session);
            ctx.request_repaint();
            return;
        };
        match session.save_copy_beside(&archive) {
            Ok(path) => {
                super::note(app, format!("已另存副本：{}", path.display()));
            }
            Err(error) => {
                session.error = Some(error);
            }
        }
        ctx.request_repaint();
        return;
    }

    if keep {
        let path = session.keep_temp();
        let registered = session.registered.clone();
        drop(session); // handed_off=true，Drop 不会销账
        match registered {
            Some(name) => {
                if let Err(error) = cache::handoff(&app.options, &name) {
                    // 移交标记失败（多为清单写入错误）：如实警告，
                    // 后续「立即清理」仍可能删除该目录，提示用户尽快移走。
                    super::note(
                        app,
                        format!(
                            "临时文件已保留：{}，但标记永久保留失败（{error}）；请尽快移走，之后不要立即清理缓存",
                            path.display()
                        ),
                    );
                } else {
                    super::note(
                        app,
                        format!(
                            "已保留临时文件（不会随缓存清理删除，直到手动清理）：{}",
                            path.display()
                        ),
                    );
                }
            }
            None => super::note(app, format!("已保留临时文件：{}", path.display())),
        }
        ctx.request_repaint();
        return;
    }
    if close {
        // Session 的 Drop 负责从缓存清单销账并释放目录。
        drop(session);
        super::note(app, "已结束外部编辑，未修改压缩包；临时文件已清理");
        ctx.request_repaint();
        return;
    }

    app.more.external = Some(session);
    if waiting {
        // 等待编辑器期间只按固定间隔重绘，避免每帧忙循环。
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }
}

#[cfg(test)]
// 测试基座先取 `Options::default()` 再逐字段改写（临时根、低空间阈值、
// 预填编辑器等），使每个用例只体现自己关心的差异，默认值调整时也不必重写
// 整份结构体字面量。抑制仅限测试模块，生产代码无 lint 抑制。
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::cache;

    /// 每个测试用独立临时根，避免与真实系统 temp 缓存清单相互干扰。
    fn isolated_options(dir: &Path) -> Options {
        let mut opt = Options::default();
        opt.temp_dir = dir.to_string_lossy().to_string();
        opt.low_space_mib = 0; // 测试不受宿主磁盘余量影响。
        opt
    }

    fn make_zip(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
        let path = dir.join("sample.zip");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file(name, options).unwrap();
        writer.write_all(body).unwrap();
        writer.finish().unwrap();
        path
    }

    fn entries(path: &Path) -> Vec<Entry> {
        newzip::list(path).unwrap()
    }

    /// 每个用例一份独立选项（临时根隔离），准备会话 + 初始 zip。
    fn setup(archive_dir: &Path, name: &str, body: &[u8], cache_root: &Path) -> (PathBuf, Session) {
        let archive = make_zip(archive_dir, name, body);
        let files = entries(&archive);
        let session =
            Session::prepare_with_options(&archive, &files, 0, &isolated_options(cache_root))
                .unwrap();
        (archive, session)
    }

    #[test]
    fn saved_edit_is_detected_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (archive, mut session) = setup(dir.path(), "a.txt", b"hello", root.path());
        let opt = isolated_options(root.path());
        assert_eq!(session.path().file_name().unwrap(), TEXT_NAME);
        assert!(!session.path().to_string_lossy().contains("a.txt"));
        assert!(session.registered.is_some(), "会话目录应登记到缓存清单");
        assert!(session.path().starts_with(cache::root(&opt)));
        assert_eq!(cache::load_registry(&opt).0.len(), 1);

        std::fs::write(session.path(), b"hello world").unwrap();
        let review = session.inspect();
        assert!(review.changed);
        assert_eq!(review.bytes.as_deref(), Some(&b"hello world"[..]));
        session.review = Some(review);
        let bytes = session.take_bytes().expect("review keeps the edited bytes");
        assert_eq!(bytes, b"hello world".to_vec());

        let files = newzip::list(&archive).unwrap();
        newzip::edit::apply(
            &archive,
            &files,
            newzip::edit::Change::Replace { index: 0, bytes },
        )
        .unwrap();

        let saved = newzip::read_entry(&archive, 0, None, MAX_EDIT_BYTES).unwrap();
        assert_eq!(saved, b"hello world".to_vec());
        let after = newzip::list(&archive).unwrap();
        assert_eq!(after[0].name, "a.txt");
        // 会话正常 drop 时从清单销账；后台写回路径测试用 into_temp 单独覆盖。
        let name = session.registered.clone().unwrap();
        let dir_path = session.temp_dir_path().to_path_buf();
        drop(session);
        assert!(
            !cache::load_registry(&opt).0.iter().any(|e| e.name == name),
            "会话结束后清单应销账"
        );
        assert!(!dir_path.exists(), "会话目录应随 TempDir 释放");
    }

    #[test]
    fn binary_entry_uses_fixed_binary_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (_archive, session) = setup(dir.path(), "raw.dat", &[0xFF, 0x00, 0xFE], root.path());
        assert_eq!(session.path().file_name().unwrap(), BINARY_NAME);
    }

    #[test]
    fn unchanged_file_is_not_written_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (_archive, mut session) = setup(dir.path(), "a.txt", b"same", root.path());
        let review = session.inspect();
        assert!(!review.changed);
        assert!(session.take_bytes().is_none());
    }

    #[test]
    fn changed_archive_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (archive, mut session) = setup(dir.path(), "a.txt", b"hello", root.path());
        std::fs::write(session.path(), b"hello world").unwrap();
        session.review = Some(session.inspect());
        std::fs::write(&archive, b"tampered").unwrap();
        assert!(verify_unchanged(&archive, session.fingerprint).is_err());

        // 原包被替换后，写回路径拒绝，但编辑内容必须能从独立副本找回。
        let copy = session.save_copy_beside(&archive).unwrap();
        assert!(copy.exists());
        assert_eq!(std::fs::read(&copy).unwrap(), b"hello world");
        assert_eq!(std::fs::read(&archive).unwrap(), b"tampered");
        assert_ne!(copy, archive);
    }

    #[test]
    fn save_copy_beside_never_overwrites_existing_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (archive, mut session) = setup(dir.path(), "a.txt", b"hello", root.path());
        std::fs::write(session.path(), b"first").unwrap();
        session.review = Some(session.inspect());

        let first = session.save_copy_beside(&archive).unwrap();
        let second = session.save_copy_beside(&archive).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"first");
    }

    #[cfg(windows)]
    #[cfg(windows)]
    #[test]
    fn inspect_running_only_previews_while_editor_runs() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (_archive, mut session) = setup(dir.path(), "a.txt", b"hello", root.path());
        std::fs::write(session.path(), b"hello world").unwrap();

        // 未启动编辑器（child 为 None）时不报告变化，也不留下待写回字节。
        assert!(!session.inspect_running());
        assert!(session.review.as_ref().is_none_or(|r| !r.changed));

        // 项目自行编译的受控样本：一个极小 helper 程序，启动后向临时文件
        // 追加固定内容再退出。只验证显式检查不会误写回。
        let sample = build_test_editor(dir.path());
        session.launch(&sample).unwrap();
        assert!(session.running());
        assert!(session.inspect_running());
        assert!(session.review.as_ref().is_some_and(|r| r.changed));
        // 等待受控编辑器退出后再让临时目录离开作用域，避免子进程
        // 在 TempDir 清理后才打开文件，向测试输出无关的路径错误。
        for _ in 0..50 {
            if !session.running() {
                break;
            }
            session.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!session.running(), "受控编辑器应在测试结束前退出");
    }

    /// 编译一个项目自有的受控「编辑器」样本：把临时文件路径作为唯一参数，
    /// 向文件追加 `X` 后退出。仅用于外部编辑的端到端测试。
    #[cfg(windows)]
    fn build_test_editor(dir: &Path) -> PathBuf {
        let exe = dir.join("newzip-test-editor.exe");
        let source = dir.join("newzip-test-editor.rs");
        std::fs::write(
            &source,
            b"fn main() {\n    let path = std::env::args_os().nth(1).expect(\"path\");\n    use std::io::Write;\n    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();\n    f.write_all(b\"X\").unwrap();\n}\n",
        )
        .unwrap();
        let status = std::process::Command::new("rustc")
            .args(["-O", "-o"])
            .arg(&exe)
            .arg(&source)
            .status()
            .expect("rustc 必须能启动");
        assert!(status.success(), "rustc 必须成功编译测试样本");
        exe
    }

    #[test]
    fn oversized_entry_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let body = vec![b'a'; MAX_EDIT_BYTES as usize];
        let archive = make_zip(dir.path(), "big.txt", &body);
        let files = entries(&archive);
        assert!(
            Session::prepare_with_options(&archive, &files, 0, &isolated_options(root.path()))
                .is_err()
        );
    }

    #[test]
    fn oversized_saved_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (_archive, session) = setup(dir.path(), "a.txt", b"small", root.path());
        let body = vec![b'b'; MAX_EDIT_BYTES as usize];
        std::fs::write(session.path(), &body).unwrap();
        let review = session.inspect();
        assert!(!review.changed);
        assert!(review.bytes.is_none());
    }

    #[test]
    fn mixed_archive_opens_plain_entries_but_not_encrypted_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.zip");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let secret = zip::write::SimpleFileOptions::default()
            .with_aes_encryption(zip::AesMode::Aes256, "pw");
        writer.start_file("secret.txt", secret).unwrap();
        writer.write_all(b"hidden").unwrap();
        writer
            .start_file("plain.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"visible").unwrap();
        writer.finish().unwrap();

        let files = entries(&path);
        let secret = files.iter().position(|e| e.name == "secret.txt").unwrap();
        let plain = files.iter().position(|e| e.name == "plain.txt").unwrap();
        let opt = isolated_options(root.path());
        let err = match Session::prepare_with_options(&path, &files, secret, &opt) {
            Ok(_) => panic!("加密条目不应打开外部编辑"),
            Err(error) => error,
        };
        assert!(err.contains("加密条目只读"), "unexpected error: {err}");
        let session = Session::prepare_with_options(&path, &files, plain, &opt).unwrap();
        assert_eq!(session.original, b"visible");
    }

    #[test]
    fn directory_entry_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.zip");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .add_directory("folder/", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.finish().unwrap();
        let files = entries(&path);
        assert!(files[0].is_dir);
        assert!(
            Session::prepare_with_options(&path, &files, 0, &isolated_options(root.path()))
                .is_err()
        );
    }

    #[test]
    fn editor_preset_comes_from_options_and_needs_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut opt = isolated_options(root.path());
        opt.editor = r"C:\Tools\editor.exe".to_owned();
        let archive = make_zip(dir.path(), "a.txt", b"hello");
        let files = entries(&archive);
        let session = Session::prepare_with_options(&archive, &files, 0, &opt).unwrap();
        // 设置项只作为预填，不会自动启动；空设置无预填。
        assert_eq!(
            session.editor.as_deref(),
            Some(Path::new(r"C:\Tools\editor.exe"))
        );
        let blank =
            Session::prepare_with_options(&archive, &files, 0, &isolated_options(root.path()))
                .unwrap();
        assert!(blank.editor.is_none());
    }

    #[test]
    fn into_temp_unregisters_and_hands_off_to_writer() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let opt = isolated_options(root.path());
        let (_archive, session) = setup(dir.path(), "a.txt", b"hello", root.path());
        let kept = session.temp_dir_path().to_path_buf();
        let temp = session.into_temp();
        // 移交为 keep：写回任务进行期间 clean 绝不触碰目录。
        assert!(cache::load_registry(&opt).0.iter().any(|e| e.keep));
        assert!(temp.path() == kept);
        let report = cache::clean(&opt);
        assert!(kept.exists(), "写回期间目录必须保留：{report}");
        assert!(report.contains("移交保留 1 项"));
        // 任务完成：目录被 TempDir drop 删除，keep 项作为“已不存在”销账。
        drop(temp);
        assert!(!kept.exists());
        let report2 = cache::clean(&opt);
        assert!(
            cache::load_registry(&opt).0.is_empty(),
            "目录消失后 keep 项应销账：{report2}"
        );
    }

    #[test]
    fn keep_temp_marks_handoff_so_clean_skips_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let opt = isolated_options(root.path());
        let (_archive, mut session) = setup(dir.path(), "a.txt", b"hello", root.path());
        let name = session.registered.clone().unwrap();
        let kept = session.keep_temp();
        assert!(session.handed_off);
        cache::handoff(&opt, &name).unwrap();
        let report = cache::clean(&opt);
        assert!(kept.exists(), "移交保留的编辑内容必须保留：{report}");
        assert!(report.contains("移交保留 1 项"));
        std::fs::remove_dir_all(&kept).unwrap();
    }

    #[test]
    fn session_directory_bytes_show_up_as_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let opt = isolated_options(root.path());
        let (_archive, session) = setup(dir.path(), "a.txt", b"hello-world", root.path());
        // 会话目录已登记且非空：缓存概览必须把它算作“在用”，而不是 0。
        let text = cache::clean(&opt); // 只读前置：确认不会删除在用会话
        assert!(session.temp_dir_path().is_dir(), "{text}");
        let report = cache::inspect(&opt);
        assert!(report.contains("在用总量"), "{report}");
        assert!(
            !report.contains("在用总量 0 B"),
            "会话内容应计入在用字节：{report}"
        );
    }

    /// 以下用例只校验拒绝策略：所有路径都在 `spawn` 之前被拒绝，
    /// 不会启动任何程序；目录均为随测试结束自动清理的临时目录。
    /// 返回值带上缓存根目录：它必须活到会话结束（会话 Drop 要销账），
    /// 否则 `root` 提前析构会让后续访问变成 NotFound。
    #[cfg(windows)]
    fn session_for_policy_test() -> (tempfile::TempDir, tempfile::TempDir, Session) {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let archive = make_zip(dir.path(), "a.txt", b"hello");
        let files = entries(&archive);
        let session =
            Session::prepare_with_options(&archive, &files, 0, &isolated_options(root.path()))
                .unwrap();
        (dir, root, session)
    }

    #[cfg(windows)]
    #[test]
    fn launch_rejects_relative_unc_and_device_paths() {
        let (_dir, _root, mut session) = session_for_policy_test();
        for rejected in [
            PathBuf::from("notepad.exe"),
            PathBuf::from(r".\notepad.exe"),
            PathBuf::from(r"..\notepad.exe"),
            PathBuf::from(r"\\server\share\notepad.exe"),
            PathBuf::from(r"\\?\C:\Windows\notepad.exe"),
            PathBuf::from(r"\\.\C:\Windows\notepad.exe"),
            PathBuf::from(r"C:notepad.exe"),
            PathBuf::from(r"C:\Windows\..\Windows\notepad.exe"),
        ] {
            assert!(
                session.launch(&rejected).is_err(),
                "应拒绝：{}",
                rejected.display()
            );
        }
        assert!(!session.running());
    }

    #[cfg(windows)]
    #[test]
    fn launch_rejects_scripts_and_missing_programs() {
        let (dir, _root, mut session) = session_for_policy_test();
        for name in [
            "editor.bat",
            "editor.cmd",
            "editor.ps1",
            "editor.vbs",
            "editor.txt",
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"echo").unwrap();
            assert!(session.launch(&path).is_err(), "应拒绝脚本：{name}");
        }
        assert!(session.launch(&dir.path().join("missing.exe")).is_err());
        assert!(!session.running());
    }

    #[cfg(windows)]
    #[test]
    fn launch_rejects_symlinked_program() {
        let (dir, _root, mut session) = session_for_policy_test();
        let target = dir.path().join("real.exe");
        std::fs::write(&target, b"MZ").unwrap();
        let link = dir.path().join("link.exe");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            return; // 当前环境不允许创建符号链接时跳过。
        }
        assert!(session.launch(&link).is_err());
        assert!(!session.running());
    }

    #[cfg(windows)]
    #[test]
    fn launch_rejects_program_inside_session_directory() {
        let (_dir, _root, mut session) = session_for_policy_test();
        let inside = session.temp_dir_path().join("editor.exe");
        std::fs::write(&inside, b"MZ").unwrap();
        assert!(session.launch(&inside).is_err());
        assert!(!session.running());
    }

    #[cfg(windows)]
    #[test]
    fn inspect_rejects_symlinked_temp_file() {
        let (dir, _root, session) = session_for_policy_test();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"other").unwrap();
        std::fs::remove_file(session.path()).unwrap();
        if std::os::windows::fs::symlink_file(&outside, session.path()).is_err() {
            return; // 当前环境不允许创建符号链接时跳过。
        }
        let review = session.inspect();
        assert!(!review.changed);
        assert!(review.bytes.is_none());
    }
}
