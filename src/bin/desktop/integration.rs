//! NewZip 的 Windows 系统集成：当前用户文件关联、默认应用入口、提权启动和文件列表剪贴板。
//!
//! 由 `newzip-gui.rs` 以 `#[path = "desktop/integration.rs"] mod integration;` 挂载；
//! 下面所有函数只应在用户点击 GUI 按钮时调用，启动流程不会自动执行。
//!
//! 除原有的「使用 NewZip 打开」与「打开方式」候选外，注册还包含两个**只登记草稿**的
//! 右键命令：文件与文件夹的「使用 NewZip 压缩…」（`--pack "%1"`），以及已支持压缩包
//! 扩展名的「使用 NewZip 解压…」（`--extract "%1"`）。两者都只会把路径交给 GUI 现有
//! 的 `jobs.pack` / `jobs.extract` 草稿，由用户自己选目录并确认，绝不自动压缩或解压，
//! 也不传递任何删除开关、不执行目标程序。
//!
//! 硬性约束（改动前请确认仍然满足）：
//! * 只在 HKCU 下写入 NewZip 独有的键值；不替换系统默认程序，不写 `UserChoice`，
//!   不覆盖其他安装路径已经注册的版本，也不删改任何第三方键值。
//! * 每个右键命令的键名固定，但删除前必须核对 `command` 值确实指向本 exe；
//!   指向其他路径的同名注册会整体跳过，因此既不会被覆盖，也不会被误删。
//! * 只用 Win32 W 系列 API 的局部 FFI（不新增依赖），不启动 cmd、powershell 或 reg.exe。
//! * 测试只覆盖纯规划逻辑（命令行引号、HDROP 编码、注册表写入与卸载隔离计划），
//!   绝不触碰真实注册表、真实剪贴板，也不会触发 UAC。

use std::path::PathBuf;

/// 「使用 NewZip 压缩…」登记的命令行开关；GUI 启动解析必须与此完全一致。
pub(super) const PACK_SWITCH: &str = "--pack";

/// 「使用 NewZip 解压…」登记的命令行开关；GUI 启动解析必须与此完全一致。
pub(super) const EXTRACT_SWITCH: &str = "--extract";

/// 应用显示名，同时是 `RegisteredApplications` 下的值名。
const APP_NAME: &str = "NewZip";

/// 本应用独有的 ProgID，其他程序不得复用。
const PROGID: &str = "NewZip.NewZip";

/// 注册当前用户的 NewZip 文件关联：独有 ProgID、Capabilities、RegisteredApplications、
/// 各扩展名的 OpenWithProgids 与「使用 NewZip 打开」右键命令，以及只登记草稿的
/// 「使用 NewZip 压缩…」（文件与文件夹）和「使用 NewZip 解压…」（受支持压缩包）。
///
/// 不碰系统默认程序与 `UserChoice`；发现其他路径已经注册过 NewZip 时不做任何修改并报错。
pub(super) fn install() -> Result<(), String> {
    imp::install()
}

/// 只删除本安装自己写入的注册表项：每个键都要核对 `command` 值仍指向当前 exe，
/// 其他路径的同名注册、第三方键值、OpenWithProgids 键本身和系统默认程序都不动。
pub(super) fn uninstall() -> Result<(), String> {
    imp::uninstall()
}

/// 打开 Windows「默认应用」设置页，由用户自己选择默认程序（本函数不代替用户选择）。
pub(super) fn defaults() -> Result<(), String> {
    imp::defaults()
}

/// 以管理员身份重新启动当前 GUI：只启动本程序自身，UAC 由系统向用户确认。
pub(super) fn admin() -> Result<(), String> {
    imp::admin()
}

/// 读取剪贴板里的 CF_HDROP 文件列表；剪贴板没有文件列表时返回错误。
pub(super) fn clipboard_files() -> Result<Vec<PathBuf>, String> {
    imp::clipboard_files()
}

/// 把文件列表写入剪贴板（等同资源管理器里复制文件），写入真实 CF_HDROP。
pub(super) fn set_clipboard_files(paths: &[PathBuf]) -> Result<(), String> {
    imp::set_clipboard_files(paths)
}

/// 非 Windows 平台：GUI 可以正常编译并调用，但系统集成整体不可用。
#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    use super::{APP_NAME, PROGID};

    fn unsupported() -> String {
        format!("{APP_NAME}（{PROGID}）的系统集成仅支持 Windows")
    }

    pub(super) fn install() -> Result<(), String> {
        Err(unsupported())
    }

    pub(super) fn uninstall() -> Result<(), String> {
        Err(unsupported())
    }

    pub(super) fn defaults() -> Result<(), String> {
        Err(unsupported())
    }

    pub(super) fn admin() -> Result<(), String> {
        Err(unsupported())
    }

    pub(super) fn clipboard_files() -> Result<Vec<PathBuf>, String> {
        Err(unsupported())
    }

    pub(super) fn set_clipboard_files(_paths: &[PathBuf]) -> Result<(), String> {
        Err(unsupported())
    }
}

/// 纯规划逻辑：命令行转义、注册表写入计划和 CF_HDROP 编码。
///
/// 这里没有任何 Win32 调用，因此可以放心在测试里直接验证。
#[cfg(windows)]
mod plan {
    use std::path::{Path, PathBuf};

    use super::{APP_NAME, EXTRACT_SWITCH, PACK_SWITCH, PROGID};

    /// 右键菜单文字。
    pub(super) const OPEN_LABEL: &str = "使用 NewZip 打开";

    /// 「使用 NewZip 压缩…」菜单文字：只登记压缩草稿，由用户选保存位置后确认。
    pub(super) const PACK_LABEL: &str = "使用 NewZip 压缩…";

    /// 「使用 NewZip 解压…」菜单文字：只登记解压草稿，由用户选父文件夹后确认。
    pub(super) const EXTRACT_LABEL: &str = "使用 NewZip 解压…";

    /// 文件与文件夹共用的压缩 verb 键名（NewZip 独有，不含安装路径）。
    pub(super) const PACK_VERB: &str = "NewZip.Pack";

    /// 压缩包扩展名上的解压 verb 键名（NewZip 独有，不含安装路径）。
    pub(super) const EXTRACT_VERB: &str = "NewZip.Extract";

    /// ProgID 的显示名。
    pub(super) const PROGID_DESCRIPTION: &str = "NewZip 压缩包";

    /// 「默认应用」里登记的 Capabilities 容器（NewZip 独有）。
    pub(super) const CAPABILITIES_KEY: &str = r"Software\NewZip\Capabilities";

    /// 系统读取「默认应用」候选列表的位置。
    pub(super) const REGISTERED_APPLICATIONS_KEY: &str = r"Software\RegisteredApplications";

    /// 「默认应用」设置页的 URI，由 shell 打开。
    pub(super) const DEFAULT_APPS_URI: &str = "ms-settings:defaultapps";

    /// 只登记这些扩展名的「打开方式」候选与「使用 NewZip 解压…」命令，不接管系统默认程序。
    pub(super) const EXTENSIONS: [&str; 8] =
        [".zip", ".7z", ".rar", ".tar", ".gz", ".tgz", ".bz2", ".xz"];

    /// 一次复制最多登记的文件数，避免构造出异常大的剪贴板载荷。
    const MAX_CLIPBOARD_FILES: usize = 4096;

    /// 单个路径的 UTF-16 单元上限（Windows 路径本身就远小于此）。
    const MAX_ENTRY_UNITS: usize = 32767;

    /// 整个 HDROP 载荷（字节）上限，超出直接拒绝而不是尝试分配。
    const MAX_PAYLOAD_BYTES: usize = 1 << 22;

    /// DROPFILES 头部固定长度：u32 pFiles + POINT(2×i32) + BOOL fNC + BOOL fWide。
    const DROPFILES_BYTES: u32 = 20;

    /// 安装计划里的一条注册表值；`value` 为 None 表示空的 REG_NONE 标记值。
    pub(super) struct Entry {
        pub(super) key: String,
        pub(super) name: Option<&'static str>,
        pub(super) value: Option<String>,
    }

    /// 卸载计划里的一步。
    pub(super) enum Action {
        /// 删除单个值；`expect` 非空时只有当前值等于它才删除，避免删掉别的版本或别人的值。
        DeleteValue {
            key: String,
            name: &'static str,
            expect: Option<&'static str>,
        },
        /// 递归删除整个键。
        ///
        /// `expect_command` 非空时，只有该键的 `command` 子值与本安装写入的命令完全一致
        /// 才会删除；值为 `None` 只用于 `Software\NewZip` 这种本应用独有的整棵子树。
        DeleteTree {
            key: String,
            expect_command: Option<String>,
        },
    }

    /// 本应用 ProgID 在 HKCU 下的键路径。
    pub(super) fn progid_key() -> String {
        format!(r"Software\Classes\{PROGID}")
    }

    /// 任意文件的「使用 NewZip 压缩…」verb 键；`*` 类别只作用于文件，不改默认程序。
    pub(super) fn pack_file_verb_key() -> String {
        format!(r"Software\Classes\*\shell\{PACK_VERB}")
    }

    /// 文件夹的「使用 NewZip 压缩…」verb 键。
    pub(super) fn pack_directory_verb_key() -> String {
        format!(r"Software\Classes\Directory\shell\{PACK_VERB}")
    }

    /// 单个受支持压缩包扩展名的「使用 NewZip 解压…」verb 键。
    pub(super) fn extract_verb_key(ext: &str) -> String {
        format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\{EXTRACT_VERB}")
    }

    fn push_backslashes(out: &mut String, count: usize) {
        for _ in 0..count {
            out.push('\\');
        }
    }

    /// 按 CommandLineToArgvW 的规则为一个参数加引号（必要时）。
    pub(super) fn quote_arg(arg: &str) -> String {
        let needs_quotes = arg.is_empty() || arg.contains([' ', '\t', '"']);
        if !needs_quotes {
            return arg.to_owned();
        }
        let mut quoted = String::with_capacity(arg.len() + 2);
        quoted.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    // 引号前的反斜杠必须翻倍，再补一个转义反斜杠。
                    push_backslashes(&mut quoted, backslashes * 2 + 1);
                    quoted.push('"');
                    backslashes = 0;
                }
                _ => {
                    push_backslashes(&mut quoted, backslashes);
                    quoted.push(ch);
                    backslashes = 0;
                }
            }
        }
        // 结尾的反斜杠会被当成转义符，同样翻倍。
        push_backslashes(&mut quoted, backslashes * 2);
        quoted.push('"');
        quoted
    }

    /// 当前程序的绝对路径，严格加引号。
    pub(super) fn quoted_exe(exe: &Path) -> Result<String, String> {
        if !exe.is_absolute() {
            return Err(format!(
                "程序路径必须是绝对路径，无法写入注册表：{}",
                exe.display()
            ));
        }
        let text = exe
            .to_str()
            .ok_or_else(|| format!("程序路径不是有效文本，无法写入注册表：{}", exe.display()))?;
        Ok(quote_arg(text))
    }

    /// `shell\open\command` 的值：`"<exe>" "%1"`。
    pub(super) fn command_line(exe: &Path) -> Result<String, String> {
        let quoted = quoted_exe(exe)?;
        Ok(format!("{quoted} \"%1\""))
    }

    /// 单个开关加单个路径参数的命令行；exe 与 `%1` 都严格加引号。
    fn switch_command_line(exe: &Path, switch: &str) -> Result<String, String> {
        let quoted = quoted_exe(exe)?;
        Ok(format!("{quoted} {switch} \"%1\""))
    }

    /// 「使用 NewZip 压缩…」的命令：`"<exe>" --pack "%1"`。
    ///
    /// 只有开关与路径，没有删除、覆盖或静默开关；GUI 收到后只登记草稿。
    pub(super) fn pack_command_line(exe: &Path) -> Result<String, String> {
        switch_command_line(exe, PACK_SWITCH)
    }

    /// 「使用 NewZip 解压…」的命令：`"<exe>" --extract "%1"`。
    ///
    /// 不传「删除原包」等任何开关，解压目标与确认始终由 GUI 里的用户自己选择。
    pub(super) fn extract_command_line(exe: &Path) -> Result<String, String> {
        switch_command_line(exe, EXTRACT_SWITCH)
    }

    /// 图标值：`"<exe>",0`。
    pub(super) fn icon_value(exe: &Path) -> Result<String, String> {
        let quoted = quoted_exe(exe)?;
        Ok(format!("{quoted},0"))
    }

    /// 安装计划：只写入 HKCU 下 NewZip 独有的键值。
    ///
    /// 计划里不出现扩展名的默认值、`shell` 默认动作或任何 `UserChoice`，
    /// 因此执行后系统默认程序保持不变，只是多了「打开方式」候选和几项右键命令。
    /// 新增的「使用 NewZip 压缩…」（文件与文件夹）与「使用 NewZip 解压…」（受支持
    /// 压缩包扩展名）同样只登记命令，不包含删除、覆盖或静默开关。
    pub(super) fn install_plan(exe: &Path) -> Result<Vec<Entry>, String> {
        let command = command_line(exe)?;
        let pack = pack_command_line(exe)?;
        let extract = extract_command_line(exe)?;
        let icon = icon_value(exe)?;
        let progid = progid_key();
        let mut entries = Vec::new();

        // 1. 独有 ProgID：显示名、图标、右键动作和打开命令。
        entries.push(Entry {
            key: progid.clone(),
            name: None,
            value: Some(PROGID_DESCRIPTION.to_owned()),
        });
        entries.push(Entry {
            key: format!(r"{progid}\DefaultIcon"),
            name: None,
            value: Some(icon.clone()),
        });
        entries.push(Entry {
            key: format!(r"{progid}\shell\open"),
            name: None,
            value: Some(OPEN_LABEL.to_owned()),
        });
        entries.push(Entry {
            key: format!(r"{progid}\shell\open\command"),
            name: None,
            value: Some(command.clone()),
        });

        // 2. 每个扩展名：登记「打开方式」候选，并在 SystemFileAssociations 下加右键命令。
        for ext in EXTENSIONS {
            entries.push(Entry {
                key: format!(r"Software\Classes\{ext}\OpenWithProgids"),
                name: Some(PROGID),
                value: None,
            });
            let menu = format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\{APP_NAME}");
            entries.push(Entry {
                key: menu.clone(),
                name: None,
                value: Some(OPEN_LABEL.to_owned()),
            });
            entries.push(Entry {
                key: format!(r"{menu}\Icon"),
                name: None,
                value: Some(icon.clone()),
            });
            entries.push(Entry {
                key: format!(r"{menu}\command"),
                name: None,
                value: Some(command.clone()),
            });
        }

        // 3. 文件与文件夹的「使用 NewZip 压缩…」：只登记压缩草稿的入口。
        for key in [pack_file_verb_key(), pack_directory_verb_key()] {
            entries.push(Entry {
                key: key.clone(),
                name: None,
                value: Some(PACK_LABEL.to_owned()),
            });
            entries.push(Entry {
                key: format!(r"{key}\Icon"),
                name: None,
                value: Some(icon.clone()),
            });
            entries.push(Entry {
                key: format!(r"{key}\command"),
                name: None,
                value: Some(pack.clone()),
            });
        }

        // 4. 受支持压缩包扩展名的「使用 NewZip 解压…」：同样只登记解压草稿。
        for ext in EXTENSIONS {
            let key = extract_verb_key(ext);
            entries.push(Entry {
                key: key.clone(),
                name: None,
                value: Some(EXTRACT_LABEL.to_owned()),
            });
            entries.push(Entry {
                key: format!(r"{key}\Icon"),
                name: None,
                value: Some(icon.clone()),
            });
            entries.push(Entry {
                key: format!(r"{key}\command"),
                name: None,
                value: Some(extract.clone()),
            });
        }

        // 5. Capabilities：告诉 Windows 本应用能打开哪些类型。
        entries.push(Entry {
            key: CAPABILITIES_KEY.to_owned(),
            name: Some("ApplicationName"),
            value: Some(APP_NAME.to_owned()),
        });
        entries.push(Entry {
            key: CAPABILITIES_KEY.to_owned(),
            name: Some("ApplicationDescription"),
            value: Some("NewZip 压缩包管理器".to_owned()),
        });
        entries.push(Entry {
            key: CAPABILITIES_KEY.to_owned(),
            name: Some("ApplicationIcon"),
            value: Some(icon),
        });
        for ext in EXTENSIONS {
            entries.push(Entry {
                key: format!(r"{CAPABILITIES_KEY}\FileAssociations"),
                name: Some(ext),
                value: Some(PROGID.to_owned()),
            });
        }

        // 6. 在「默认应用」里登记本应用；这里只是候选，绝不设置默认程序。
        entries.push(Entry {
            key: REGISTERED_APPLICATIONS_KEY.to_owned(),
            name: Some(APP_NAME),
            value: Some(CAPABILITIES_KEY.to_owned()),
        });

        Ok(entries)
    }

    /// 卸载计划：严格逆向删除安装计划里属于本安装的键值。
    ///
    /// 每个带命令的键都附带本 exe 的命令作为期望值；执行时只有当前 `command`
    /// 与期望值一致才会删除，因此其他路径或其他程序的同名注册不会被误删。
    pub(super) fn uninstall_plan(exe: &Path) -> Result<Vec<Action>, String> {
        let command = command_line(exe)?;
        let pack = pack_command_line(exe)?;
        let extract = extract_command_line(exe)?;
        let mut actions = vec![
            Action::DeleteValue {
                key: REGISTERED_APPLICATIONS_KEY.to_owned(),
                name: APP_NAME,
                expect: Some(CAPABILITIES_KEY),
            },
            // 本应用独有的整棵子树（Capabilities），不需要再核对命令。
            Action::DeleteTree {
                key: r"Software\NewZip".to_owned(),
                expect_command: None,
            },
            Action::DeleteTree {
                key: progid_key(),
                expect_command: Some(command.clone()),
            },
        ];
        for ext in EXTENSIONS {
            actions.push(Action::DeleteValue {
                key: format!(r"Software\Classes\{ext}\OpenWithProgids"),
                name: PROGID,
                expect: None,
            });
            actions.push(Action::DeleteTree {
                key: format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\{APP_NAME}"),
                expect_command: Some(command.clone()),
            });
            actions.push(Action::DeleteTree {
                key: extract_verb_key(ext),
                expect_command: Some(extract.clone()),
            });
        }
        for key in [pack_file_verb_key(), pack_directory_verb_key()] {
            actions.push(Action::DeleteTree {
                key,
                expect_command: Some(pack.clone()),
            });
        }
        Ok(actions)
    }

    /// 路径按原始 UTF-16 编码（保留代理对），不做有损 UTF-8 转换。
    pub(super) fn path_utf16(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;

        path.as_os_str().encode_wide().collect()
    }

    /// 把路径列表编码成剪贴板 CF_HDROP 数据：
    /// DROPFILES 头 + 「每个路径 NUL 结尾」+ 整体再补一个 NUL（双 NUL 收尾）。
    pub(super) fn encode_hdrop(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
        if paths.is_empty() {
            return Err("没有要复制的文件".to_owned());
        }
        if paths.len() > MAX_CLIPBOARD_FILES {
            return Err(format!("一次最多复制 {MAX_CLIPBOARD_FILES} 个文件"));
        }

        let mut units: Vec<u16> = Vec::new();
        for path in paths {
            let encoded = path_utf16(path);
            if encoded.is_empty() {
                return Err("存在空路径，未写入剪贴板".to_owned());
            }
            if encoded.len() > MAX_ENTRY_UNITS {
                return Err(format!("路径过长，未写入剪贴板：{}", path.display()));
            }
            if encoded.contains(&0) {
                return Err(format!(
                    "路径包含 NUL 字符，未写入剪贴板：{}",
                    path.display()
                ));
            }
            units.extend_from_slice(&encoded);
            units.push(0);
        }
        units.push(0);

        let payload_bytes = std::mem::size_of_val(&units[..]);
        if payload_bytes > MAX_PAYLOAD_BYTES {
            return Err(format!(
                "文件列表共 {payload_bytes} 字节，超过剪贴板允许的上限"
            ));
        }

        let mut buffer = Vec::with_capacity(DROPFILES_BYTES as usize + payload_bytes);
        // DROPFILES.pFiles 是字符串区相对结构体起始的偏移。
        buffer.extend_from_slice(&DROPFILES_BYTES.to_le_bytes());
        buffer.extend_from_slice(&0i32.to_le_bytes()); // pt.x
        buffer.extend_from_slice(&0i32.to_le_bytes()); // pt.y
        buffer.extend_from_slice(&0i32.to_le_bytes()); // fNC = FALSE
        buffer.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE
        for unit in units {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        Ok(buffer)
    }
}

/// Win32 调用：注册表、剪贴板与 ShellExecuteW。所有函数只在用户点击时被调用。
#[cfg(windows)]
mod imp {
    #![allow(non_snake_case, non_upper_case_globals)]

    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    use super::APP_NAME;
    use super::plan::{
        self, Action, CAPABILITIES_KEY, DEFAULT_APPS_URI, REGISTERED_APPLICATIONS_KEY,
        command_line, encode_hdrop, extract_command_line, install_plan, pack_command_line,
        uninstall_plan,
    };

    /// 注册表键句柄（winreg.h 里的 HKEY）。
    type Hkey = *mut core::ffi::c_void;

    /// 内核/壳对象句柄，按指针宽度传递。
    type Handle = isize;

    /// HKEY_CURRENT_USER 的固定值。
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001usize as Hkey;

    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WRITE: u32 = 0x0002_0006;
    const REG_NONE: u32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_OPTION_NON_VOLATILE: u32 = 0;

    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_CANCELLED: i32 = 1223;

    const CF_HDROP: u32 = 15;
    const GMEM_MOVEABLE: u32 = 0x0042;
    const SW_SHOWNORMAL: i32 = 1;

    /// DragQueryFileW 用它查询文件个数。
    const DRAG_QUERY_FILE_COUNT: u32 = 0xFFFF_FFFF;

    /// 读取时的一次性上限：文件数与单个路径长度。
    const MAX_READ_FILES: u32 = 4096;
    const MAX_PATH_UNITS: u32 = 32767;

    /// 读取注册表字符串时接受的字节上限。
    const MAX_VALUE_BYTES: u32 = 64 * 1024;

    /// 剪贴板被占用时的有限重试，绝不无限等待。
    const CLIPBOARD_RETRIES: usize = 10;
    const CLIPBOARD_RETRY_MS: u64 = 20;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam: u32,
            security: *const core::ffi::c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value: *const u16,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            value: *const u16,
            reserved: u32,
            kind: u32,
            data: *const u8,
            len: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: Hkey, value: *const u16) -> i32;
        fn RegDeleteTreeW(hkey: Hkey, sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
        fn GlobalFree(memory: Handle) -> Handle;
        fn GlobalLock(memory: Handle) -> *mut core::ffi::c_void;
        fn GlobalUnlock(memory: Handle) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: *mut core::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(format: u32) -> Handle;
        fn SetClipboardData(format: u32, memory: Handle) -> Handle;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragQueryFileW(hdrop: Handle, index: u32, file: *mut u16, count: u32) -> u32;
        fn ShellExecuteW(
            window: *mut core::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }

    /// 转成以 NUL 结尾的 UTF-16。
    fn wide(value: &str) -> Vec<u16> {
        let mut units: Vec<u16> = value.encode_utf16().collect();
        units.push(0);
        units
    }

    fn wide_ptr(units: &Option<Vec<u16>>) -> *const u16 {
        units.as_ref().map_or(ptr::null(), Vec::as_ptr)
    }

    /// 持有 HKEY 并在离开作用域时关闭；空句柄不关闭。
    struct Key(Hkey);

    impl Drop for Key {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 句柄来自 RegCreateKeyExW/RegOpenKeyExW，并且只在这里关闭一次。
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    /// 逐级创建（或打开）HKCU 下的键。根键 HKEY_CURRENT_USER 永远不关闭。
    fn create_key(path: &str) -> Result<Key, String> {
        let mut current: Option<Key> = None;
        for part in path.split('\\').filter(|part| !part.is_empty()) {
            let parent = match &current {
                Some(key) => key.0,
                None => HKEY_CURRENT_USER,
            };
            let name = wide(part);
            let mut next: Hkey = ptr::null_mut();
            let mut disposition = 0u32;
            // SAFETY: parent 是根键或已打开的键；name 以 NUL 结尾；两个输出指针都指向本帧的栈变量。
            let status = unsafe {
                RegCreateKeyExW(
                    parent,
                    name.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_READ | KEY_WRITE,
                    ptr::null(),
                    &mut next,
                    &mut disposition,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(format!(r"无法创建注册表键 HKCU\{path}（错误 {status}）"));
            }
            current = Some(Key(next));
        }
        current.ok_or_else(|| "注册表路径为空".to_owned())
    }

    fn open_key(path: &str) -> Result<Option<Key>, String> {
        let name = wide(path);
        let mut handle: Hkey = ptr::null_mut();
        // SAFETY: name 以 NUL 结尾；handle 是本次调用有效的输出指针。
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, name.as_ptr(), 0, KEY_READ, &mut handle) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!(r"无法读取注册表键 HKCU\{path}（错误 {status}）"));
        }
        Ok(Some(Key(handle)))
    }

    fn set_value(path: &str, name: Option<&str>, kind: u32, data: &[u8]) -> Result<(), String> {
        let key = create_key(path)?;
        let name_wide = name.map(wide);
        let name_ptr = wide_ptr(&name_wide);
        let data_ptr = if data.is_empty() {
            ptr::null()
        } else {
            data.as_ptr()
        };
        let len = u32::try_from(data.len()).map_err(|_| format!(r"值过长：HKCU\{path}"))?;
        // SAFETY: key 有效；名称与数据在本调用期间保持有效，长度与实际字节数一致。
        let status = unsafe { RegSetValueExW(key.0, name_ptr, 0, kind, data_ptr, len) };
        if status != ERROR_SUCCESS {
            return Err(format!(r"无法写入注册表值 HKCU\{path}（错误 {status}）"));
        }
        Ok(())
    }

    fn set_string(path: &str, name: Option<&str>, value: &str) -> Result<(), String> {
        let units = wide(value);
        let mut bytes = Vec::with_capacity(units.len() * 2);
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        set_value(path, name, REG_SZ, &bytes)
    }

    /// 读取 REG_SZ 值；键或值不存在都返回 Ok(None)，类型不是字符串时也返回 None。
    fn read_string(path: &str, name: Option<&str>) -> Result<Option<String>, String> {
        let Some(key) = open_key(path)? else {
            return Ok(None);
        };
        let name_wide = name.map(wide);
        let name_ptr = wide_ptr(&name_wide);
        let mut kind = REG_NONE;
        let mut len = 0u32;
        // SAFETY: 先探测长度，data 传空指针；key 有效。
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_ptr,
                ptr::null_mut(),
                &mut kind,
                ptr::null_mut(),
                &mut len,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!(r"无法读取注册表值 HKCU\{path}（错误 {status}）"));
        }
        if len > MAX_VALUE_BYTES {
            return Err(format!(r"注册表值异常长：HKCU\{path}（{len} 字节）"));
        }
        let mut buffer = vec![0u8; len as usize];
        // SAFETY: buffer 至少 len 字节，函数最多写入 len 字节。
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name_ptr,
                ptr::null_mut(),
                &mut kind,
                buffer.as_mut_ptr(),
                &mut len,
            )
        };
        if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
            return Err(format!(r"无法读取注册表值 HKCU\{path}（错误 {status}）"));
        }
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            return Ok(None);
        }
        buffer.truncate(len as usize);
        let units: Vec<u16> = buffer
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(units.len());
        Ok(Some(String::from_utf16_lossy(&units[..end])))
    }

    fn delete_value(key_path: &str, name: &str) -> Result<(), String> {
        let Some(key) = open_key(key_path)? else {
            return Ok(());
        };
        let value = wide(name);
        // SAFETY: key 有效；value 以 NUL 结尾。
        let status = unsafe { RegDeleteValueW(key.0, value.as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        Err(format!(
            r"无法删除注册表值 HKCU\{key_path}\{name}（错误 {status}）"
        ))
    }

    fn delete_tree(path: &str) -> Result<(), String> {
        let value = wide(path);
        // SAFETY: value 以 NUL 结尾，根键为 HKCU；函数只删除指定子键。
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, value.as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        Err(format!(r"无法删除注册表键 HKCU\{path}（错误 {status}）"))
    }

    pub(super) fn install() -> Result<(), String> {
        let exe =
            std::env::current_exe().map_err(|error| format!("无法获取当前程序路径：{error}"))?;
        // 先做只读检查：发现其他路径的注册就整体放弃，绝不覆盖别人的条目。
        ensure_no_other_install(&exe)?;
        for entry in install_plan(&exe)? {
            match entry.value {
                Some(value) => set_string(&entry.key, entry.name, &value)?,
                None => set_value(&entry.key, entry.name, REG_NONE, &[])?,
            }
        }
        Ok(())
    }

    /// 只读检查：某个键里已有的命令如果指向其他 exe 就报错，调用方因此不做任何修改。
    fn require_same_command(path: &str, expected: &str, label: &str) -> Result<(), String> {
        if let Some(existing) = read_string(path, None)?
            && !existing.eq_ignore_ascii_case(expected)
        {
            return Err(format!(
                "已存在指向其他位置的 NewZip 注册（{label}：{existing}），未做任何修改；请先卸载旧版本"
            ));
        }
        Ok(())
    }

    /// 只读检查：已存在指向其他 exe 的 NewZip 注册时返回错误，调用方因此不做任何修改。
    fn ensure_no_other_install(exe: &Path) -> Result<(), String> {
        let open = command_line(exe)?;
        let pack = pack_command_line(exe)?;
        let extract = extract_command_line(exe)?;

        require_same_command(
            &format!(r"{}\shell\open\command", plan::progid_key()),
            &open,
            "打开命令",
        )?;
        if let Some(existing) = read_string(REGISTERED_APPLICATIONS_KEY, Some(APP_NAME))?
            && !existing.eq_ignore_ascii_case(CAPABILITIES_KEY)
        {
            return Err(format!(
                "RegisteredApplications 中已有其他路径的 NewZip（{existing}），未做任何修改"
            ));
        }
        for key in [plan::pack_file_verb_key(), plan::pack_directory_verb_key()] {
            require_same_command(&format!(r"{key}\command"), &pack, "压缩命令")?;
        }
        for ext in plan::EXTENSIONS {
            require_same_command(
                &format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\{APP_NAME}\command"),
                &open,
                "打开命令",
            )?;
            require_same_command(
                &format!(r"{}\command", plan::extract_verb_key(ext)),
                &extract,
                "解压命令",
            )?;
        }
        Ok(())
    }

    pub(super) fn uninstall() -> Result<(), String> {
        let exe =
            std::env::current_exe().map_err(|error| format!("无法获取当前程序路径：{error}"))?;
        // 只读检查：ProgID 已由其他路径注册时整体放弃，绝不删除别人的键值。
        require_same_command(
            &format!(r"{}\shell\open\command", plan::progid_key()),
            &command_line(&exe)?,
            "打开命令",
        )?;
        for action in uninstall_plan(&exe)? {
            match action {
                Action::DeleteValue { key, name, expect } => {
                    if let Some(expected) = expect {
                        // 值属于其他路径的版本时保持不动。
                        match read_string(&key, Some(name))? {
                            Some(current) if current.eq_ignore_ascii_case(expected) => {}
                            _ => continue,
                        }
                    }
                    delete_value(&key, name)?;
                }
                Action::DeleteTree {
                    key,
                    expect_command,
                } => {
                    if let Some(expected) = expect_command {
                        // 只有该键的 command 仍指向本安装时才删除；无法确认就保持原样。
                        match read_string(&format!(r"{key}\command"), None)? {
                            Some(current) if current.eq_ignore_ascii_case(&expected) => {}
                            _ => continue,
                        }
                    }
                    delete_tree(&key)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn defaults() -> Result<(), String> {
        shell_execute(DEFAULT_APPS_URI, None)
    }

    pub(super) fn admin() -> Result<(), String> {
        let exe =
            std::env::current_exe().map_err(|error| format!("无法获取当前程序路径：{error}"))?;
        let text = exe
            .to_str()
            .ok_or_else(|| format!("程序路径不是有效文本：{}", exe.display()))?;
        // 只以管理员身份启动当前 GUI 自身，参数为空，UAC 由系统提示用户。
        shell_execute(text, Some("runas"))
    }

    fn shell_execute(target: &str, operation: Option<&str>) -> Result<(), String> {
        let file = wide(target);
        let operation_wide = operation.map(wide);
        let operation_ptr = wide_ptr(&operation_wide);
        // SAFETY: 字符串在调用期间有效；无父窗口、无参数、无工作目录。
        let result = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                operation_ptr,
                file.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW 的返回值大于 32 才算成功。
        if result > 32 {
            return Ok(());
        }
        let code = i32::try_from(result).unwrap_or(0);
        if code == ERROR_CANCELLED {
            Err("操作已取消".to_owned())
        } else {
            Err(format!("无法启动 {target}（ShellExecute 错误 {code}）"))
        }
    }

    /// 打开剪贴板并在离开作用域时关闭。被占用时只做有限次重试。
    struct Clipboard;

    impl Clipboard {
        fn open() -> Result<Self, String> {
            for _ in 0..CLIPBOARD_RETRIES {
                // SAFETY: owner 传空表示以当前任务为所有者，且必须在同一线程关闭。
                if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                    return Ok(Self);
                }
                thread::sleep(Duration::from_millis(CLIPBOARD_RETRY_MS));
            }
            Err("剪贴板正被其他程序占用，请稍后重试".to_owned())
        }
    }

    impl Drop for Clipboard {
        fn drop(&mut self) {
            // SAFETY: 与 OpenClipboard 成对调用；关闭失败不影响调用方结果。
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub(super) fn clipboard_files() -> Result<Vec<PathBuf>, String> {
        let _clipboard = Clipboard::open()?;
        // SAFETY: 剪贴板已打开；CF_HDROP 句柄归系统所有，接收方不能释放它。
        let handle = unsafe { GetClipboardData(CF_HDROP) };
        if handle == 0 {
            return Err("剪贴板中没有文件".to_owned());
        }
        // SAFETY: handle 是有效的 HDROP；查询个数不写缓冲区。
        let count = unsafe { DragQueryFileW(handle, DRAG_QUERY_FILE_COUNT, ptr::null_mut(), 0) };
        if count > MAX_READ_FILES {
            return Err(format!("剪贴板文件个数异常（{count}）"));
        }
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            // SAFETY: handle 有效；先查询单个路径长度，传空缓冲区。
            let len = unsafe { DragQueryFileW(handle, index, ptr::null_mut(), 0) };
            if len == 0 {
                continue;
            }
            if len > MAX_PATH_UNITS {
                return Err(format!("剪贴板路径异常长（{len} 个字符）"));
            }
            let capacity = len as usize + 1;
            let mut buffer = vec![0u16; capacity];
            // SAFETY: buffer 容量为 len+1，函数最多写入 len 个字符加结尾 NUL。
            let written =
                unsafe { DragQueryFileW(handle, index, buffer.as_mut_ptr(), capacity as u32) };
            if written == 0 {
                continue;
            }
            let units = &buffer[..written.min(len) as usize];
            paths.push(PathBuf::from(OsString::from_wide(units)));
        }
        Ok(paths)
    }

    /// 持有 GlobalAlloc 句柄并在未移交时释放。
    struct GlobalMemory(Handle);

    impl GlobalMemory {
        /// 所有权已经交给剪贴板，Drop 不再释放。
        fn release(&mut self) {
            self.0 = 0;
        }
    }

    impl Drop for GlobalMemory {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: 句柄来自 GlobalAlloc 且尚未移交给系统。
                let _ = unsafe { GlobalFree(self.0) };
            }
        }
    }

    pub(super) fn set_clipboard_files(paths: &[PathBuf]) -> Result<(), String> {
        let payload = encode_hdrop(paths)?;
        let size = payload.len();
        let _clipboard = Clipboard::open()?;
        // SAFETY: 申请可移动全局内存，失败返回空句柄。
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, size) };
        if memory == 0 {
            return Err("无法为剪贴板分配内存".to_owned());
        }
        let mut owned = GlobalMemory(memory);
        // SAFETY: memory 刚刚分配且未锁定。
        let target = unsafe { GlobalLock(memory) };
        if target.is_null() {
            return Err("无法锁定剪贴板内存".to_owned());
        }
        // SAFETY: 目标内存至少 size 字节，源与目标不重叠。
        unsafe { ptr::copy_nonoverlapping(payload.as_ptr(), target.cast::<u8>(), size) };
        // SAFETY: 与 GlobalLock 成对调用。
        unsafe {
            let _ = GlobalUnlock(memory);
        }
        // SAFETY: 剪贴板已打开；先清空再设置，避免留下混合内容。
        if unsafe { EmptyClipboard() } == 0 {
            return Err("无法清空剪贴板".to_owned());
        }
        // SAFETY: 成功后内存所有权移交系统，不能再由本进程释放。
        let stored = unsafe { SetClipboardData(CF_HDROP, memory) };
        if stored == 0 {
            return Err("无法把文件写入剪贴板".to_owned());
        }
        owned.release();
        Ok(())
    }
}

/// 只验证纯规划逻辑；这里没有任何 Win32 调用，不会改动注册表、剪贴板或权限。
#[cfg(all(test, windows))]
mod tests {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    use super::PROGID;
    use super::plan::{
        self, Action, CAPABILITIES_KEY, REGISTERED_APPLICATIONS_KEY, command_line, encode_hdrop,
        extract_command_line, icon_value, install_plan, pack_command_line, quote_arg,
        uninstall_plan,
    };

    /// 命令行必须严格加引号，并保留 "%1" 占位符；图标值共用同一个加引号的 exe。
    #[test]
    fn command_line_quotes_exe_and_keeps_placeholder() {
        let exe = Path::new(r"C:\Program Files\NewZip 中文「全文」\newzip-gui.exe");
        let shown = exe.display().to_string();
        let command = command_line(exe).unwrap();
        assert_eq!(command, format!("\"{shown}\" \"%1\""));
        assert!(command.ends_with("\" \"%1\""));
        assert_eq!(icon_value(exe).unwrap(), format!("\"{shown}\",0"));

        // 路径里出现 ASCII 引号时按 CommandLineToArgvW 规则转义。
        let tricky = Path::new(r#"C:\Program Files\New "Zip"\app.exe"#);
        let expected = r#""C:\Program Files\New \"Zip\"\app.exe" "%1""#;
        assert_eq!(command_line(tricky).unwrap(), expected);
    }

    /// 需要时才加引号；结尾反斜杠要翻倍，空参数也要占位。
    #[test]
    fn quote_arg_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_arg("simple"), "simple");
        assert_eq!(
            quote_arg(r"C:\NewZip\newzip-gui.exe"),
            r"C:\NewZip\newzip-gui.exe"
        );
        assert_eq!(
            quote_arg(r"C:\Program Files\NewZip"),
            r#""C:\Program Files\NewZip""#
        );
        assert_eq!(quote_arg(r"C:\Program Files\"), r#""C:\Program Files\\""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(""), "\"\"");
        // 中文引号「」“”不是命令行分隔符，含空格时仍需整体加引号。
        assert_eq!(quote_arg("新压缩「测试」 目录"), "\"新压缩「测试」 目录\"");
        assert_eq!(quote_arg("新压缩“测试”目录"), "新压缩“测试”目录");
    }

    #[test]
    fn requires_absolute_utf8_exe_path() {
        assert!(command_line(Path::new(r"NewZip\newzip-gui.exe")).is_err());
        assert!(install_plan(Path::new(r"newzip-gui.exe")).is_err());
        assert!(pack_command_line(Path::new(r"NewZip\newzip-gui.exe")).is_err());
        assert!(extract_command_line(Path::new(r"newzip-gui.exe")).is_err());
        assert!(uninstall_plan(Path::new(r"newzip-gui.exe")).is_err());
        // 未配对的代理项无法表示为 UTF-8，不能写进注册表命令行。
        let broken = PathBuf::from(OsString::from_wide(&[0xD800, 0x20]));
        assert!(command_line(&broken).is_err());
        assert!(pack_command_line(&broken).is_err());
        assert!(extract_command_line(&broken).is_err());
    }

    /// 压缩 / 解压命令：exe 与 `%1` 都严格加引号，保留空格与中文，
    /// 并且只带一个开关，没有任何删除、覆盖或静默开关。
    #[test]
    fn pack_and_extract_commands_quote_spaces_chinese_and_single_switch() {
        let exe = Path::new(r"C:\Program Files\NewZip 中文「全文」\newzip-gui.exe");
        let shown = exe.display().to_string();

        let pack = pack_command_line(exe).unwrap();
        assert_eq!(pack, format!("\"{shown}\" --pack \"%1\""));
        assert!(pack.ends_with(" --pack \"%1\""));

        let extract = extract_command_line(exe).unwrap();
        assert_eq!(extract, format!("\"{shown}\" --extract \"%1\""));
        assert!(extract.ends_with(" --extract \"%1\""));

        for command in [&pack, &extract] {
            assert_eq!(command.matches("%1").count(), 1, "{command}");
            assert_eq!(command.matches("--").count(), 1, "{command}");
            for forbidden in [
                "delete",
                "purge",
                "remove",
                "quiet",
                "silent",
                "overwrite",
                "yes",
                "cmd",
                "powershell",
                "reg.exe",
            ] {
                assert!(
                    !command.to_ascii_lowercase().contains(forbidden),
                    "{command} 不能包含 {forbidden}"
                );
            }
        }

        // 无空格路径不加多余引号，但 exe 与 "%1" 的边界仍然清晰。
        let plain = Path::new(r"C:\NewZip\newzip-gui.exe");
        assert_eq!(
            pack_command_line(plain).unwrap(),
            r#"C:\NewZip\newzip-gui.exe --pack "%1""#
        );
        // 路径里出现 ASCII 引号时按 CommandLineToArgvW 规则转义。
        let tricky = Path::new(r#"C:\Program Files\New "Zip"\app.exe"#);
        assert_eq!(
            extract_command_line(tricky).unwrap(),
            r#""C:\Program Files\New \"Zip\"\app.exe" --extract "%1""#
        );
    }

    /// CF_HDROP：DROPFILES 头 + UTF-16LE 路径 + 双 NUL 收尾。
    #[test]
    fn clipboard_payload_is_wide_double_nul_terminated() {
        let paths = vec![
            PathBuf::from(r"C:\Users\Public\New Zip\中文 文件.zip"),
            PathBuf::from(r"D:\数据\a b.7z"),
        ];
        let payload = encode_hdrop(&paths).unwrap();
        assert!(payload.len() > 20);

        let offset = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        assert_eq!(offset, 20, "pFiles 必须指向字符串区");
        let wide_flag = u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
        assert_eq!(wide_flag, 1, "必须标记为 UTF-16");

        let body: &[u8] = &payload[20..];
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        assert!(!units.is_empty());
        assert_eq!(&units[units.len() - 2..], &[0, 0]);

        // 精确比较整个字符串区：每个路径后一个 NUL，整体再补一个 NUL 收尾。
        let mut expected: Vec<u16> = Vec::new();
        for path in &paths {
            expected.extend(path.to_str().unwrap().encode_utf16());
            expected.push(0);
        }
        expected.push(0);
        assert_eq!(units.len() * 2, body.len(), "字符串区不能有落单字节");
        assert_eq!(units, expected, "UTF-16 负载必须与预期精确一致");
    }

    #[test]
    fn clipboard_payload_rejects_empty_and_unsafe_paths() {
        assert!(encode_hdrop(&[]).is_err());
        assert!(encode_hdrop(&[PathBuf::new()]).is_err());
        // 路径中的 NUL 会截断多字符串，必须拒绝。
        assert!(encode_hdrop(&[PathBuf::from("bad\0name.zip")]).is_err());
    }

    /// 安装计划只写 HKCU 下 NewZip 独有的键值：不设默认程序、不写 UserChoice、不动扩展名默认值。
    #[test]
    fn install_plan_only_touches_own_current_user_keys() {
        let exe = PathBuf::from(r"C:\Program Files\NewZip 中文目录\newzip-gui.exe");
        let entries = install_plan(&exe).unwrap();
        let commands = [
            command_line(&exe).unwrap(),
            pack_command_line(&exe).unwrap(),
            extract_command_line(&exe).unwrap(),
        ];
        let mut registered = false;

        for entry in &entries {
            let entry_key = entry.key.as_str();
            assert!(entry_key.starts_with(r"Software\"), "{entry_key}");
            assert!(!entry_key.contains("UserChoice"), "{entry_key}");
            for ext in plan::EXTENSIONS {
                assert_ne!(
                    entry_key,
                    format!(r"Software\Classes\{ext}"),
                    "不能改写默认程序"
                );
                assert_ne!(
                    entry_key,
                    format!(r"Software\Classes\{ext}\shell"),
                    "不能改写系统默认动作"
                );
            }
            // 新增的 verb 只登记自己的子键，绝不改写 `*` / `Directory` 的默认动作。
            for shared in [
                r"Software\Classes\*",
                r"Software\Classes\*\shell",
                r"Software\Classes\Directory",
                r"Software\Classes\Directory\shell",
            ] {
                assert_ne!(entry_key, shared, "不能改写共享默认动作");
            }
            if entry_key.ends_with(r"\command") {
                // 所有命令都指向当前 exe 的某个入口，并保留 "%1"。
                let value = entry.value.as_deref().unwrap_or_default();
                assert!(
                    commands.iter().any(|known| known == value),
                    "{entry_key}: {value}"
                );
                assert!(value.ends_with("\"%1\""), "{entry_key}: {value}");
            }
            if entry_key.contains("OpenWithProgids") {
                // 「打开方式」候选只能是空标记值，绝不写默认值。
                assert_eq!(entry.name, Some(PROGID));
                assert!(entry.value.is_none(), "{entry_key}");
            }
            if entry_key == REGISTERED_APPLICATIONS_KEY {
                registered = true;
                assert_eq!(entry.name, Some("NewZip"));
                assert_eq!(entry.value.as_deref(), Some(CAPABILITIES_KEY));
            }
        }
        assert!(registered, "必须在 RegisteredApplications 登记本应用");

        for ext in plan::EXTENSIONS {
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.key == format!(r"Software\Classes\{ext}\OpenWithProgids")),
                "{ext} 缺少 OpenWithProgids"
            );
            assert!(
                entries.iter().any(|entry| entry.key
                    == format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\NewZip")),
                "{ext} 缺少右键命令"
            );
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.name == Some(ext)
                        && entry.key.ends_with(r"\FileAssociations")),
                "{ext} 缺少 Capabilities 登记"
            );
        }
    }

    /// 新增的两类右键命令：文件与文件夹的「使用 NewZip 压缩…」、已支持压缩包扩展名的
    /// 「使用 NewZip 解压…」。文案带省略号，命令里只有本 exe 与一个开关参数。
    #[test]
    fn install_plan_registers_pack_and_extract_drafts() {
        let exe = PathBuf::from(r"C:\Program Files\NewZip 中文目录\newzip-gui.exe");
        let entries = install_plan(&exe).unwrap();
        let pack = pack_command_line(&exe).unwrap();
        let extract = extract_command_line(&exe).unwrap();
        let icon = icon_value(&exe).unwrap();

        assert_ne!(plan::PACK_LABEL, plan::OPEN_LABEL);
        assert_ne!(plan::EXTRACT_LABEL, plan::OPEN_LABEL);
        assert!(plan::PACK_LABEL.ends_with('…'), "{}", plan::PACK_LABEL);
        assert!(
            plan::EXTRACT_LABEL.ends_with('…'),
            "{}",
            plan::EXTRACT_LABEL
        );
        assert!(plan::PACK_LABEL.contains("压缩"), "{}", plan::PACK_LABEL);
        assert!(
            plan::EXTRACT_LABEL.contains("解压"),
            "{}",
            plan::EXTRACT_LABEL
        );

        for key in [plan::pack_file_verb_key(), plan::pack_directory_verb_key()] {
            assert!(key.starts_with(r"Software\Classes\"), "{key}");
            let label = entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap_or_else(|| panic!("{key} 缺少菜单文字"));
            assert_eq!(label.name, None);
            assert_eq!(label.value.as_deref(), Some(plan::PACK_LABEL));
            let command = entries
                .iter()
                .find(|entry| entry.key == format!(r"{key}\command"))
                .unwrap_or_else(|| panic!("{key} 缺少命令"));
            assert_eq!(command.value.as_deref(), Some(pack.as_str()));
            let icon_entry = entries
                .iter()
                .find(|entry| entry.key == format!(r"{key}\Icon"))
                .unwrap_or_else(|| panic!("{key} 缺少图标"));
            assert_eq!(icon_entry.value.as_deref(), Some(icon.as_str()));
        }
        assert!(plan::pack_file_verb_key().contains(r"Classes\*\shell\"));
        assert!(plan::pack_directory_verb_key().contains(r"Classes\Directory\shell\"));

        for ext in plan::EXTENSIONS {
            let key = plan::extract_verb_key(ext);
            assert_eq!(
                key,
                format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\NewZip.Extract"),
                "{ext}"
            );
            let label = entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap_or_else(|| panic!("{ext} 缺少解压菜单文字"));
            assert_eq!(label.value.as_deref(), Some(plan::EXTRACT_LABEL));
            let command = entries
                .iter()
                .find(|entry| entry.key == format!(r"{key}\command"))
                .unwrap_or_else(|| panic!("{ext} 缺少解压命令"));
            assert_eq!(command.value.as_deref(), Some(extract.as_str()));
        }
    }

    /// 卸载计划只删除本安装写下的键值，并保留其他版本与第三方键。
    #[test]
    fn uninstall_plan_only_removes_own_entries() {
        let exe = PathBuf::from(r"C:\Program Files\NewZip 中文目录\newzip-gui.exe");
        let actions = uninstall_plan(&exe).unwrap();
        let command = command_line(&exe).unwrap();
        let pack = pack_command_line(&exe).unwrap();
        let extract = extract_command_line(&exe).unwrap();

        for action in &actions {
            match action {
                Action::DeleteTree {
                    key,
                    expect_command,
                } => {
                    let key = key.as_str();
                    let own_tree = key == r"Software\NewZip"
                        || key == r"Software\Classes\NewZip.NewZip"
                        || key.starts_with(r"Software\Classes\SystemFileAssociations\")
                        || key == r"Software\Classes\*\shell\NewZip.Pack"
                        || key == r"Software\Classes\Directory\shell\NewZip.Pack";
                    assert!(own_tree, "{key}");
                    assert!(!key.ends_with(r"\OpenWithProgids"), "不删除共享键：{key}");
                    if key == r"Software\NewZip" {
                        // 本应用独有的整棵子树，不存在其他路径共用的情况。
                        assert!(expect_command.is_none(), "{key}");
                        continue;
                    }
                    // 其余键都必须附带本安装的命令，执行时逐个核对后才删除。
                    let expected = expect_command.as_deref().unwrap_or_default();
                    assert!(!expected.is_empty(), "{key} 必须核对命令");
                    if key.contains(plan::PACK_VERB) {
                        assert_eq!(expected, pack.as_str(), "{key}");
                    } else if key.contains(plan::EXTRACT_VERB) {
                        assert_eq!(expected, extract.as_str(), "{key}");
                    } else {
                        assert_eq!(expected, command.as_str(), "{key}");
                    }
                }
                Action::DeleteValue { key, name, expect } => {
                    let key = key.as_str();
                    assert!(
                        key == REGISTERED_APPLICATIONS_KEY || key.ends_with(r"\OpenWithProgids"),
                        "{key}"
                    );
                    assert!(*name == "NewZip" || *name == PROGID, "{name}");
                    if key == REGISTERED_APPLICATIONS_KEY {
                        // 只有指向本应用 Capabilities 时才删除该登记。
                        assert_eq!(*expect, Some(CAPABILITIES_KEY));
                    } else {
                        assert!(expect.is_none(), "{key}");
                    }
                }
            }
        }

        for ext in plan::EXTENSIONS {
            assert!(
                actions.iter().any(|action| matches!(
                    action,
                    Action::DeleteValue { key, .. } if key == &format!(r"Software\Classes\{ext}\OpenWithProgids")
                )),
                "{ext} 未清理 OpenWithProgids 值"
            );
            assert!(
                actions.iter().any(|action| matches!(
                    action,
                    Action::DeleteTree { key, .. }
                        if key == &format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\NewZip")
                )),
                "{ext} 未清理右键命令"
            );
            assert!(
                actions.iter().any(|action| matches!(
                    action,
                    Action::DeleteTree { key, .. }
                        if key == &format!(r"Software\Classes\SystemFileAssociations\{ext}\shell\NewZip.Extract")
                )),
                "{ext} 未清理解压命令"
            );
        }

        for key in [plan::pack_file_verb_key(), plan::pack_directory_verb_key()] {
            assert!(
                actions.iter().any(|action| matches!(
                    action,
                    Action::DeleteTree { key: planned, .. } if *planned == key
                )),
                "{key} 未清理压缩命令"
            );
        }
    }
}
