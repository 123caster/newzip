//! 偏好设置根模块：[`Options`] 的结构化持久化、校验与导入导出。
//!
//! 本模块是入口模块通过 `#[path = "desktop/options.rs"] mod options;` 声明的独立
//! 根模块，与外观设置（`more`）、最近记录（`history`）平级但互不混用文件：
//!
//! * 落在 `more::settings_path()` 同一目录下的独立文件 `options-v1.txt`，
//!   写入复用 [`more::write_atomic`] 的“同目录临时文件 + rename”原子替换。
//! * 读取时逐项回退：未知键、非法布尔、越界数字、非法代码页一律丢弃，
//!   不影响其它已解析项；文件缺失、超限、非 UTF-8 或版本不符时整体回默认。
//! * **导入导出同时排除路径类设置（`temp_dir`、`editor`、`output_dir`）、
//!   风险开关（`diagnostics`、`experimental`）与本机安全提示开关
//!   （`backup_prompt`）**：导出文件不含这些键，导入时即使出现也一律忽略，
//!   结果恒为本地导入前的值；路径字段导入后恒为空，本地路径由 UI 在导入后
//!   自行补回。绝不涉及密码、风险授权、最近记录与日志——这些内容根本不进入
//!   本文件。危险操作（删除原包、覆盖、写回、运行程序等）仍必须在操作现场
//!   逐次确认；`backup_prompt` 只关闭提示文字，`.bak` 备份始终执行。
//! * 不新增依赖；不使用网络、注册表或任何路径扫描。

use std::path::{Path, PathBuf};

/// 独立文件名；固定，不复用外观设置或历史记录文件。
const FILE_NAME: &str = "options-v1.txt";
/// 文件体积上限：超过即视为损坏，绝不读取。全部键值也远小于此值。
const MAX_BYTES: u64 = 16 * 1024;
/// 路径/程序字符串的字节上限；含控制符或换行的值一律拒绝落盘。
const MAX_TEXT_BYTES: usize = 1024;

// 数值范围：越界值在解析时逐项丢弃，在 validate 时报错。
const MIN_FONT: u32 = 10;
const MAX_FONT: u32 = 32;
const MIN_ROW_HEIGHT: u32 = 16;
const MAX_ROW_HEIGHT: u32 = 64;
const MAX_LEVEL: u32 = 9;
const MAX_THREADS: u32 = 32;
const MAX_SCHEDULE: u32 = 2;
const MAX_FOLDER_CONFLICT: u32 = 2;
const MAX_FILE_CONFLICT: u32 = 2;
const MAX_FORMAT: u32 = 5;
const MAX_TEXT_ENCODING: u32 = 2;
/// 一切以 MiB 计的容量字段（分卷、内存、缓存、低空间、扫描上限）共用 1 TiB 封顶。
const MAX_MIB: u32 = 1_048_576;
/// 扫描上限至少 1 MiB：设为 0 等于完全关闭预扫描，单独限制最小值。
const MIN_SCAN_MIB: u32 = 1;

/// 全局长期偏好。字段、类型与默认值按共同接口约定，成员全部 `pub`。
///
/// 默认值对应《设置中心规划》第 3 节：`show_sidebar`、`remember_size`、`notify`、
/// `preserve_time`、`solid`、`smart`、`cleanup`、`mark_zone`、`show_home`、
/// `viewer_fit` 为真，其余布尔为假；数字与字符串字段取“自动/默认/未指定”。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    // ---- 布尔开关 ----
    /// 深色主题；默认浅色。
    pub dark: bool,
    /// 显示侧边栏。
    pub show_sidebar: bool,
    /// 记住窗口大小。
    pub remember_size: bool,
    /// 任务完成通知。
    pub notify: bool,
    /// 任务完成后自动关闭进度窗。
    pub auto_close: bool,
    /// 解压完成后打开目标文件夹。
    pub open_folder: bool,
    /// 解压保留文件修改时间。
    pub preserve_time: bool,
    /// 7Z 固实压缩。
    pub solid: bool,
    /// ZIP 使用传统分卷方式。
    pub classic_split: bool,
    /// 压缩后校验。
    pub verify_after: bool,
    /// 智能解压。
    pub smart: bool,
    /// 临时明文清理。
    pub cleanup: bool,
    /// 释放文件时标记来源（MotW）。
    pub mark_zone: bool,
    /// 诊断日志。
    pub diagnostics: bool,
    /// 实验性功能。
    pub experimental: bool,
    /// 启动显示首页。
    pub show_home: bool,
    /// 关闭窗口时最小化到托盘。
    pub minimize_on_close: bool,
    /// 图片查看器适应窗口。
    pub viewer_fit: bool,
    /// 打开前强制 AMSI 扫描（否则仅扫描超阈值样本）。
    pub scan_first: bool,
    /// 包内编辑前显示一次备份位置提示；关闭后不再提示，但备份照旧执行。
    ///
    /// 与 `diagnostics` / `experimental` 一样属于**仅本机**的键：导出不含，
    /// 导入即使出现也忽略，外来配置无法静默关掉这条安全提示。
    pub backup_prompt: bool,

    // ---- 数值 ----
    /// 界面字体大小（像素）。
    pub font_size: u32,
    /// 列表行高（像素）。
    pub row_height: u32,
    /// 默认压缩等级 0–9。
    pub compression_level: u32,
    /// 默认分卷大小（MiB）；0 表示不分卷。
    pub split_mib: u32,
    /// 并发线程数；0 表示自动。
    pub threads: u32,
    /// 普通 ZIP 调度策略：0 自动、1 按数量、2 按大小。
    pub schedule: u32,
    /// 同名目录策略：0 编号、1 跳过、2 停止。
    pub folder_conflict: u32,
    /// 同名文件策略：0 询问、1 跳过、2 编号。
    pub file_conflict: u32,
    /// 文件名代码页；0 为默认，其余必须在 `chrome::CODEPAGES` 清单内。
    pub codepage: u32,
    /// 内存使用上限（MiB）；0 表示不额外限制。
    pub memory_mib: u32,
    /// 缓存上限（MiB）；0 表示不额外限制。
    pub cache_mib: u32,
    /// 低空间提醒阈值（MiB）。
    pub low_space_mib: u32,
    /// AMSI 扫描上限（MiB）。
    pub scan_mib: u32,
    /// 默认压缩格式：0 ZIP、1 7Z、2 TAR、3 GZIP、4 BZIP2、5 XZ。
    pub format: u32,
    /// 文本查看内容编码：0 自动、1 UTF-8、2 GBK。
    pub text_encoding: u32,

    // ---- 字符串（空串 = 默认；只落本地文件，导出导入一律排除）----
    /// 临时目录；空为系统默认。
    pub temp_dir: String,
    /// 外部编辑器程序；空为未指定。
    pub editor: String,
    /// 默认解压目标位置；空为压缩包所在目录。
    pub output_dir: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dark: false,
            show_sidebar: true,
            remember_size: true,
            notify: true,
            auto_close: false,
            open_folder: false,
            preserve_time: true,
            solid: true,
            classic_split: false,
            verify_after: false,
            smart: true,
            cleanup: true,
            mark_zone: true,
            diagnostics: false,
            experimental: false,
            show_home: true,
            minimize_on_close: false,
            viewer_fit: true,
            scan_first: false,
            backup_prompt: true,
            font_size: 14,
            row_height: 26,
            compression_level: 5,
            split_mib: 0,
            threads: 0,
            schedule: 0,
            folder_conflict: 0,
            file_conflict: 0,
            codepage: 0,
            memory_mib: 0,
            cache_mib: 0,
            low_space_mib: 512,
            scan_mib: 100,
            format: 0,
            text_encoding: 0,
            temp_dir: String::new(),
            editor: String::new(),
            output_dir: String::new(),
        }
    }
}

/// 偏好文件路径：与外观设置同目录、独立文件名。
///
/// 设置中心保存失败时需要按这个路径回滚旧文件，因此在本 crate 内可见；
/// 路径本身固定，不接受任何外部输入。
pub(super) fn file_path() -> Option<PathBuf> {
    let settings = super::more::settings_path()?;
    let dir = settings.parent()?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    Some(dir.join(FILE_NAME))
}

impl Options {
    /// 从默认位置读取。文件缺失、超限、非 UTF-8 或版本不符时整体回默认；
    /// 单个坏值只影响该项，其余照常生效。绝不因读取失败而报错。
    pub fn load() -> Self {
        let Some(path) = file_path() else {
            return Self::default();
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            return Self::default();
        };
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return Self::default();
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        decode(&text, true).unwrap_or_default()
    }

    /// 先校验再原子写入本地文件。任一字段非法或写入失败都返回错误，
    /// 旧文件保持不动（rename 要么整体成功要么不替换）。
    pub fn save(&self) -> Result<(), String> {
        self.validate()?;
        let path = file_path().ok_or_else(|| "无法定位偏好文件目录".to_owned())?;
        super::more::write_atomic(&path, &self.encode(true))
            .map_err(|error| format!("无法保存偏好文件：{}", io_text(error)))
    }

    /// 逐项校验当前值；返回第一个问题项的说明。
    pub fn validate(&self) -> Result<(), String> {
        check_num("字体大小", self.font_size, MIN_FONT, MAX_FONT)?;
        check_num("行高", self.row_height, MIN_ROW_HEIGHT, MAX_ROW_HEIGHT)?;
        check_num("压缩等级", self.compression_level, 0, MAX_LEVEL)?;
        check_num("分卷大小", self.split_mib, 0, MAX_MIB)?;
        check_num("并发线程数", self.threads, 0, MAX_THREADS)?;
        check_num("调度策略", self.schedule, 0, MAX_SCHEDULE)?;
        check_num("同名目录策略", self.folder_conflict, 0, MAX_FOLDER_CONFLICT)?;
        check_num("同名文件策略", self.file_conflict, 0, MAX_FILE_CONFLICT)?;
        check_num("默认格式", self.format, 0, MAX_FORMAT)?;
        check_num("文本编码", self.text_encoding, 0, MAX_TEXT_ENCODING)?;
        check_num("内存上限", self.memory_mib, 0, MAX_MIB)?;
        check_num("缓存上限", self.cache_mib, 0, MAX_MIB)?;
        check_num("低空间阈值", self.low_space_mib, 0, MAX_MIB)?;
        check_num("扫描上限", self.scan_mib, MIN_SCAN_MIB, MAX_MIB)?;
        if !super::chrome::CODEPAGES
            .iter()
            .any(|(_, code)| *code == self.codepage)
        {
            return Err(format!("文件名代码页 {} 不在支持清单内", self.codepage));
        }
        check_path("临时目录", &self.temp_dir, false)?;
        check_path("外部编辑器", &self.editor, true)?;
        check_path("默认解压位置", &self.output_dir, false)?;
        Ok(())
    }

    /// 导出到用户指定文件。**排除全部路径字段、`diagnostics`/`experimental`
    /// 风险开关与 `backup_prompt` 本机提示开关**，只写可安全共享的偏好。
    /// 采用原子替换；目标目录不存在时自动创建。
    pub fn export(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        super::more::write_atomic(path, &self.encode(false))
            .map_err(|error| format!("无法导出配置文件：{}", io_text(error)))
    }

    /// 从用户指定文件导入。超限、非 UTF-8、版本不符直接报错；
    /// 单个坏值逐项回默认；**路径类键、`diagnostics`/`experimental` 与
    /// `backup_prompt` 即使出现也一律忽略**：导入结果里的路径字段恒为默认空串，
    /// 两个风险开关恒为关闭、备份提示恒为开启，由调用方在导入后按本地原值自行补回。
    pub fn import(path: &Path) -> Result<Self, String> {
        let Ok(metadata) = std::fs::metadata(path) else {
            return Err("配置文件不存在或不可读".to_owned());
        };
        if !metadata.is_file() {
            return Err("配置文件不是普通文件".to_owned());
        }
        if metadata.len() > MAX_BYTES {
            return Err("配置文件超过大小上限，视为损坏".to_owned());
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return Err("配置文件不是有效的 UTF-8 文本".to_owned());
        };
        decode(&text, false).ok_or_else(|| "配置文件版本无效或内容已损坏".to_owned())
    }

    /// 序列化为纯文本。`include_paths` 为假时（导出）绝不写出路径类键、
    /// `diagnostics`/`experimental` 风险开关与 `backup_prompt` 提示开关；
    /// 三者只在本地文件往返时出现。
    fn encode(&self, include_paths: bool) -> String {
        let mut body = String::from("version=1\n");
        for (key, value) in [
            ("dark", self.dark),
            ("show_sidebar", self.show_sidebar),
            ("remember_size", self.remember_size),
            ("notify", self.notify),
            ("auto_close", self.auto_close),
            ("open_folder", self.open_folder),
            ("preserve_time", self.preserve_time),
            ("solid", self.solid),
            ("classic_split", self.classic_split),
            ("verify_after", self.verify_after),
            ("smart", self.smart),
            ("cleanup", self.cleanup),
            ("mark_zone", self.mark_zone),
            ("show_home", self.show_home),
            ("minimize_on_close", self.minimize_on_close),
            ("viewer_fit", self.viewer_fit),
            ("scan_first", self.scan_first),
        ] {
            body.push_str(&format!("{key}={}\n", if value { "true" } else { "false" }));
        }
        for (key, value) in [
            ("font_size", self.font_size),
            ("row_height", self.row_height),
            ("compression_level", self.compression_level),
            ("split_mib", self.split_mib),
            ("threads", self.threads),
            ("schedule", self.schedule),
            ("folder_conflict", self.folder_conflict),
            ("file_conflict", self.file_conflict),
            ("codepage", self.codepage),
            ("memory_mib", self.memory_mib),
            ("cache_mib", self.cache_mib),
            ("low_space_mib", self.low_space_mib),
            ("scan_mib", self.scan_mib),
            ("format", self.format),
            ("text_encoding", self.text_encoding),
        ] {
            body.push_str(&format!("{key}={value}\n"));
        }
        // 仅本地文件写出的键：风险开关 + 路径类键。导出（encode(false)）
        // 一律跳过，导入（decode 的 allow_paths=false）同样忽略。
        // `backup_prompt` 属于本机安全提示，也只在本地文件往返时出现。
        if include_paths {
            for (key, value) in [
                ("diagnostics", self.diagnostics),
                ("experimental", self.experimental),
                ("backup_prompt", self.backup_prompt),
            ] {
                body.push_str(&format!("{key}={}\n", if value { "true" } else { "false" }));
            }
            for (key, value) in [
                ("temp_dir", &self.temp_dir),
                ("editor", &self.editor),
                ("output_dir", &self.output_dir),
            ] {
                if !value.is_empty() {
                    body.push_str(&format!("{key}={value}\n"));
                }
            }
        }
        body
    }
}

/// 严格解析。返回 `None` 表示整体作废（缺版本行或版本不符）。
/// `allow_paths` 为假时（导入）路径类键与 `diagnostics`/`experimental`
/// 直接忽略，字段保持默认值；解析全程只做纯文本与路径语法检查，
/// 绝不访问文件系统。
fn decode(input: &str, allow_paths: bool) -> Option<Options> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut out = Options::default();
    let mut version_ok = false;
    for raw in input.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key {
            "version" => version_ok = value == "1",
            "dark" => set_bool(&mut out.dark, value),
            "show_sidebar" => set_bool(&mut out.show_sidebar, value),
            "remember_size" => set_bool(&mut out.remember_size, value),
            "notify" => set_bool(&mut out.notify, value),
            "auto_close" => set_bool(&mut out.auto_close, value),
            "open_folder" => set_bool(&mut out.open_folder, value),
            "preserve_time" => set_bool(&mut out.preserve_time, value),
            "solid" => set_bool(&mut out.solid, value),
            "classic_split" => set_bool(&mut out.classic_split, value),
            "verify_after" => set_bool(&mut out.verify_after, value),
            "smart" => set_bool(&mut out.smart, value),
            "cleanup" => set_bool(&mut out.cleanup, value),
            "mark_zone" => set_bool(&mut out.mark_zone, value),
            "diagnostics" if allow_paths => set_bool(&mut out.diagnostics, value),
            "experimental" if allow_paths => set_bool(&mut out.experimental, value),
            // 本机安全提示：外来配置不能把它静默关掉。
            "backup_prompt" if allow_paths => set_bool(&mut out.backup_prompt, value),
            "show_home" => set_bool(&mut out.show_home, value),
            "minimize_on_close" => set_bool(&mut out.minimize_on_close, value),
            "viewer_fit" => set_bool(&mut out.viewer_fit, value),
            "scan_first" => set_bool(&mut out.scan_first, value),
            "font_size" => set_num(&mut out.font_size, value, MIN_FONT, MAX_FONT),
            "row_height" => set_num(&mut out.row_height, value, MIN_ROW_HEIGHT, MAX_ROW_HEIGHT),
            "compression_level" => set_num(&mut out.compression_level, value, 0, MAX_LEVEL),
            "split_mib" => set_num(&mut out.split_mib, value, 0, MAX_MIB),
            "threads" => set_num(&mut out.threads, value, 0, MAX_THREADS),
            "schedule" => set_num(&mut out.schedule, value, 0, MAX_SCHEDULE),
            "folder_conflict" => set_num(&mut out.folder_conflict, value, 0, MAX_FOLDER_CONFLICT),
            "file_conflict" => set_num(&mut out.file_conflict, value, 0, MAX_FILE_CONFLICT),
            "codepage" => set_codepage(&mut out.codepage, value),
            "memory_mib" => set_num(&mut out.memory_mib, value, 0, MAX_MIB),
            "cache_mib" => set_num(&mut out.cache_mib, value, 0, MAX_MIB),
            "low_space_mib" => set_num(&mut out.low_space_mib, value, 0, MAX_MIB),
            "scan_mib" => set_num(&mut out.scan_mib, value, MIN_SCAN_MIB, MAX_MIB),
            "format" => set_num(&mut out.format, value, 0, MAX_FORMAT),
            "text_encoding" => set_num(&mut out.text_encoding, value, 0, MAX_TEXT_ENCODING),
            // 路径类键与风险开关只在读本地文件时接受；导入（allow_paths=false）
            // 时整行忽略，外来配置既改不了路径也开不了危险项。
            "temp_dir" if allow_paths => set_path_text(&mut out.temp_dir, value, false),
            "editor" if allow_paths => set_path_text(&mut out.editor, value, true),
            "output_dir" if allow_paths => set_path_text(&mut out.output_dir, value, false),
            // 未知键（含 password、path、recent 等外来键）一律丢弃。
            _ => {}
        }
    }
    version_ok.then_some(out)
}

fn set_bool(slot: &mut bool, value: &str) {
    if let Some(parsed) = parse_bool(value) {
        *slot = parsed;
    }
}

fn set_num(slot: &mut u32, value: &str, min: u32, max: u32) {
    if let Some(parsed) = parse_u32(value)
        && (min..=max).contains(&parsed)
    {
        *slot = parsed;
    }
}

fn set_codepage(slot: &mut u32, value: &str) {
    if let Some(parsed) = parse_u32(value)
        && super::chrome::CODEPAGES
            .iter()
            .any(|(_, code)| *code == parsed)
    {
        *slot = parsed;
    }
}

fn set_path_text(slot: &mut String, value: &str, program: bool) {
    if is_valid_path(value, program) {
        slot.clear();
        slot.push_str(value);
    }
}

/// 与 `more` 的宽容读法一致：常见真/假写法均可；其余一律 `None`（保持默认）。
fn parse_bool(value: &str) -> Option<bool> {
    if ["true", "1", "yes", "on"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        return Some(true);
    }
    if ["false", "0", "no", "off"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        return Some(false);
    }
    None
}

/// 只接受纯 ASCII 数字；带符号、小数点或杂字符一律 `None`。
fn parse_u32(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u32>().ok()
}

/// 路径/程序字符串：非空时要求不过长、不含任何控制符（含换行、制表符），
/// 且必须是**绝对路径**（Windows 盘符 / UNC / 长路径前缀，或 Unix 根）。
/// `program` 为真（外部编辑器）时另要求路径包含可执行扩展名，以排除
/// 把目录误当成程序的情况。纯语法检查，不访问文件系统。
fn is_valid_path(value: &str, program: bool) -> bool {
    if value.is_empty() || value.len() > MAX_TEXT_BYTES {
        return false;
    }
    if value.chars().any(char::is_control) {
        return false;
    }
    if !is_absolute_syntax(value) {
        return false;
    }
    if program && !has_executable_extension(value) {
        return false;
    }
    true
}

/// 纯文本形式判断绝对路径：`C:\...`、`\\server\share`、`\\?\C:\...` 或 `/...`，
/// 允许整体用双引号括起。拒绝 `relative`、`..\up`、`C:rel`（相对盘符路径）。
fn is_absolute_syntax(value: &str) -> bool {
    let inner = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    if inner.starts_with('/') {
        return true;
    }
    let bytes = inner.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let slash = bytes[2];
        return slash == b'\\' || slash == b'/';
    }
    inner.starts_with("\\\\")
}

/// 末尾（最后一个 `\`、`/` 或 `.` 之后）是否为常见可执行扩展名；
/// 允许带双引号括起的程序路径。
fn has_executable_extension(value: &str) -> bool {
    let trimmed = value.trim_end_matches('"').trim_start_matches('"');
    let tail = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let Some((_, ext)) = tail.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe" | "com" | "bat" | "cmd"
    )
}

/// 把 IO 错误转成不带内部细节的单行说明，供弹窗直接展示。
fn io_text(error: std::io::Error) -> String {
    let reason = match error.kind() {
        std::io::ErrorKind::PermissionDenied => "没有写入权限",
        _ if error.raw_os_error() == Some(32) => "文件被占用",
        _ => "写入文件失败",
    };
    reason.to_owned()
}

fn check_num(name: &str, value: u32, min: u32, max: u32) -> Result<(), String> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(format!("{name}超出允许范围（{min}–{max}）"))
    }
}

fn check_path(name: &str, value: &str, program: bool) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    if value.len() > MAX_TEXT_BYTES {
        return Err(format!("{name}过长（上限 {MAX_TEXT_BYTES} 字节）"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{name}包含控制字符或换行"));
    }
    if !is_absolute_syntax(value) {
        return Err(format!("{name}必须是绝对路径"));
    }
    if program && !has_executable_extension(value) {
        return Err(format!("{name}必须指向可执行程序（.exe/.com/.bat/.cmd）"));
    }
    Ok(())
}

#[cfg(test)]
// 测试以 `Options::default()` 为基座逐个字段改写，单条断言即对应单条规则；
// 这比写满 38 个字段的结构体字面量更易读，默认值变化时也只需改真正相关处。
// 抑制仅限测试模块，生产代码保持无 lint 抑制。
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    #[test]
    fn defaults_follow_plan_section_three() {
        let d = Options::default();
        // 默认为真的开关。
        assert!(d.show_sidebar && d.remember_size && d.notify && d.preserve_time);
        assert!(d.solid && d.smart && d.cleanup && d.mark_zone && d.show_home);
        assert!(d.viewer_fit);
        // 备份位置提示默认开启：首次提示是安全默认，只剩用户自己能在设置里关掉。
        assert!(d.backup_prompt);
        // 默认为假的开关。
        assert!(!d.dark && !d.auto_close && !d.open_folder);
        assert!(!d.classic_split && !d.verify_after);
        assert!(!d.diagnostics && !d.experimental && !d.minimize_on_close);
        assert!(!d.scan_first);
        // 数字默认值。
        assert_eq!(d.font_size, 14);
        assert_eq!(d.row_height, 26);
        assert_eq!(d.compression_level, 5);
        assert_eq!(d.split_mib, 0);
        assert_eq!(d.threads, 0);
        assert_eq!(d.schedule, 0);
        assert_eq!(d.folder_conflict, 0);
        assert_eq!(d.file_conflict, 0);
        assert_eq!(d.codepage, 0);
        assert_eq!(d.memory_mib, 0);
        assert_eq!(d.cache_mib, 0);
        assert_eq!(d.low_space_mib, 512);
        assert_eq!(d.scan_mib, 100);
        assert_eq!(d.format, 0);
        assert_eq!(d.text_encoding, 0);
        // 字符串默认空。
        assert!(d.temp_dir.is_empty() && d.editor.is_empty() && d.output_dir.is_empty());
        assert_eq!(d.validate(), Ok(()));
    }

    #[test]
    fn roundtrip_keeps_every_field() {
        let mut d = Options::default();
        d.dark = true;
        d.show_sidebar = false;
        d.verify_after = true;
        d.classic_split = true;
        d.scan_first = true;
        d.font_size = 20;
        d.row_height = 40;
        d.compression_level = 9;
        d.split_mib = 700;
        d.threads = 8;
        d.schedule = 2;
        d.folder_conflict = 1;
        d.file_conflict = 2;
        d.codepage = 936;
        d.memory_mib = 2048;
        d.cache_mib = 512;
        d.low_space_mib = 1024;
        d.scan_mib = 50;
        d.format = 1;
        d.text_encoding = 2;
        d.temp_dir = "D:\\tmp\\newzip".to_owned();
        d.editor = "C:\\Program Files\\Editor\\editor.exe".to_owned();
        d.output_dir = "D:\\out".to_owned();
        d.diagnostics = true;
        d.experimental = true;
        d.backup_prompt = false;
        let text = d.encode(true);
        assert_eq!(decode(&text, true), Some(d.clone()));
        // 导入语义：路径字段、两个风险开关与备份提示均被剥离，其余保持。
        let mut expect = d.clone();
        expect.diagnostics = false;
        expect.experimental = false;
        expect.backup_prompt = true;
        expect.temp_dir.clear();
        expect.editor.clear();
        expect.output_dir.clear();
        assert_eq!(decode(&text, false), Some(expect));
    }

    #[test]
    fn export_body_never_contains_paths() {
        let mut d = Options::default();
        d.temp_dir = "D:\\tmp".to_owned();
        d.editor = "C:\\bin\\editor.exe".to_owned();
        d.output_dir = "D:\\out".to_owned();
        let exported = d.encode(false);
        assert!(!exported.contains("temp_dir"));
        assert!(!exported.contains("editor"));
        assert!(!exported.contains("output_dir"));
        assert!(!exported.contains("D:\\"));
        assert!(!exported.contains("C:\\"));
        assert!(exported.contains("format=0"));
    }

    #[test]
    fn export_body_never_contains_risk_flags() {
        let mut d = Options::default();
        d.diagnostics = true;
        d.experimental = true;
        d.backup_prompt = false;
        let exported = d.encode(false);
        assert!(!exported.contains("diagnostics"));
        assert!(!exported.contains("experimental"));
        assert!(!exported.contains("backup_prompt"));
        // 本地文件仍然往返保留这三个开关。
        let local = d.encode(true);
        assert!(local.contains("diagnostics=true"));
        assert!(local.contains("experimental=true"));
        assert!(local.contains("backup_prompt=false"));
        assert_eq!(decode(&local, true), Some(d));
    }

    #[test]
    fn malicious_import_cannot_enable_diagnostics_or_experimental() {
        // 攻击者构造的导入文件：试图开启风险开关、注入路径、关掉备份提示。
        let hostile = "version=1\n\
                       diagnostics=true\n\
                       experimental=yes\n\
                       backup_prompt=false\n\
                       temp_dir=C:\\evil\\tmp\n\
                       editor=C:\\evil\\run.exe\n\
                       output_dir=C:\\evil\\out\n\
                       format=1\n\
                       smart=false\n";
        let imported = decode(hostile, false).expect("version ok");
        assert!(!imported.diagnostics);
        assert!(!imported.experimental);
        assert!(imported.backup_prompt, "外来配置不能关掉本机备份提示");
        assert!(imported.temp_dir.is_empty());
        assert!(imported.editor.is_empty());
        assert!(imported.output_dir.is_empty());
        // 非风险项仍正常生效。
        assert_eq!(imported.format, 1);
        assert!(!imported.smart);
        assert_eq!(imported.validate(), Ok(()));
    }

    #[test]
    fn local_file_still_roundtrips_diagnostics_and_experimental() {
        let mut d = Options::default();
        d.diagnostics = true;
        d.experimental = true;
        d.backup_prompt = false;
        let text = d.encode(true);
        let parsed = decode(&text, true).expect("local file");
        assert!(parsed.diagnostics);
        assert!(parsed.experimental);
        assert!(!parsed.backup_prompt);
    }

    #[test]
    fn bad_values_fall_back_per_item_without_resetting_others() {
        let text = "version=1\n\
                    font_size=abc\n\
                    row_height=999\n\
                    threads=-1\n\
                    format=9\n\
                    codepage=1234\n\
                    dark=maybe\n\
                    show_sidebar=off\n\
                    low_space_mib=512\n\
                    unknown_key=1\n\
                    password=hunter2\n\
                    path=C:\\secret.zip\n";
        let out = decode(text, true).expect("version ok");
        assert_eq!(out.font_size, 14);
        assert_eq!(out.row_height, 26);
        assert_eq!(out.threads, 0);
        assert_eq!(out.format, 0);
        assert_eq!(out.codepage, 0);
        assert!(!out.dark);
        assert!(!out.show_sidebar);
        assert_eq!(out.low_space_mib, 512);
        // 密码/历史路径等外来键不会进入任何字段。
        assert!(out.temp_dir.is_empty() && out.editor.is_empty() && out.output_dir.is_empty());
        assert_eq!(out.validate(), Ok(()));
    }

    #[test]
    fn invalid_version_or_garbage_voids_everything() {
        assert_eq!(decode("version=2\nformat=1\n", true), None);
        assert_eq!(decode("format=1\n", true), None);
        assert_eq!(decode("nonsense\n", true), None);
        assert_eq!(decode("", true), None);
    }

    #[test]
    fn tolerant_bool_and_crlf_and_bom() {
        let text = "\u{feff}version=1\r\nsmart=NO\r\ndark=YES\r\nnotify=1\r\n";
        let out = decode(text, true).expect("version ok");
        assert!(!out.smart);
        assert!(out.dark);
        assert!(out.notify);
    }

    #[test]
    fn import_ignores_path_keys_even_when_present() {
        let text =
            "version=1\ntemp_dir=D:\\evil\neditor=C:\\bad.exe\noutput_dir=D:\\worse\nformat=2\n";
        let out = decode(text, false).expect("version ok");
        assert_eq!(out.format, 2);
        assert!(out.temp_dir.is_empty() && out.editor.is_empty() && out.output_dir.is_empty());
    }

    #[test]
    fn path_validation_rejects_relative_and_newline() {
        // 相对路径在 validate 与 decode 两侧都被拒。
        let mut d = Options::default();
        d.temp_dir = "relative\\dir".to_owned();
        assert!(d.validate().is_err());
        d = Options::default();
        d.temp_dir = "D:relative".to_owned();
        assert!(d.validate().is_err());
        d = Options::default();
        d.temp_dir = "..\\up".to_owned();
        assert!(d.validate().is_err());
        d = Options::default();
        d.temp_dir = "D:\\good\nB:\\bad".to_owned();
        assert!(d.validate().is_err());
        d = Options::default();
        d.temp_dir = "D:\\good\tB:\\bad".to_owned();
        assert!(d.validate().is_err());

        // 解码时同样逐项丢弃，保持默认空串。
        let text = "version=1\n\
                    temp_dir=relative\\dir\n\
                    editor=notepad.exe\n\
                    output_dir=..\\up\n";
        let parsed = decode(text, true).expect("version ok");
        assert!(parsed.temp_dir.is_empty());
        assert!(parsed.editor.is_empty());
        assert!(parsed.output_dir.is_empty());

        // 合法绝对路径正常接受；编辑器要求可执行扩展名。
        let good = "version=1\n\
                    temp_dir=C:\\tmp\\newzip\n\
                    editor=\"C:\\Program Files\\Edit\\edit.exe\"\n\
                    output_dir=\\\\server\\share\\out\n";
        let parsed = decode(good, true).expect("version ok");
        assert_eq!(parsed.temp_dir, "C:\\tmp\\newzip");
        assert_eq!(parsed.editor, "\"C:\\Program Files\\Edit\\edit.exe\"");
        assert_eq!(parsed.output_dir, "\\\\server\\share\\out");
        assert_eq!(parsed.validate(), Ok(()));

        // 编辑器指向目录或扩展名不是程序都被拒。
        let mut d = Options::default();
        d.editor = "C:\\Tools".to_owned();
        assert!(d.validate().is_err());
        d = Options::default();
        d.editor = "C:\\Tools\\readme.txt".to_owned();
        assert!(d.validate().is_err());
        d = Options::default();
        d.editor = "C:\\Tools\\tool.CMD".to_owned();
        assert!(d.validate().is_ok());
    }

    #[test]
    fn threads_cap_is_32_and_scan_mib_min_is_one() {
        let mut d = Options::default();
        d.threads = 33;
        assert!(d.validate().is_err());
        d = Options::default();
        d.threads = 32;
        assert!(d.validate().is_ok());
        d = Options::default();
        d.scan_mib = 0;
        assert!(d.validate().is_err());
        d = Options::default();
        d.scan_mib = 1;
        assert!(d.validate().is_ok());

        let text = "version=1\nthreads=64\nscan_mib=0\n";
        let parsed = decode(text, true).expect("version ok");
        assert_eq!(parsed.threads, 0);
        assert_eq!(parsed.scan_mib, 100);
    }

    #[test]
    fn validate_rejects_out_of_range_and_bad_codepage() {
        let mut d = Options::default();
        d.font_size = 9;
        assert!(d.validate().is_err());
        d = Options::default();
        d.codepage = 999;
        assert!(d.validate().is_err());
        d = Options::default();
        d.schedule = 3;
        assert!(d.validate().is_err());
        d = Options::default();
        d.text_encoding = 3;
        assert!(d.validate().is_err());
        d = Options::default();
        d.scan_mib = MAX_MIB + 1;
        assert!(d.validate().is_err());
        d = Options::default();
        d.editor = "a\nb".to_owned();
        assert!(d.validate().is_err());
    }

    #[test]
    fn empty_path_strings_are_valid_and_skipped_on_encode() {
        let d = Options::default();
        assert_eq!(d.validate(), Ok(()));
        let body = d.encode(true);
        assert!(!body.contains("temp_dir"));
        assert!(!body.contains("editor"));
        assert!(!body.contains("output_dir"));
    }

    #[test]
    fn export_import_roundtrip_and_import_rejects_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config").join("newzip-options.txt");
        let mut original = Options::default();
        original.smart = false;
        original.format = 5;
        original.low_space_mib = 256;
        original.temp_dir = "D:\\tmp".to_owned();
        original.export(&file).unwrap();
        // 目录里只应有导出文件本身，无残留临时文件。
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );

        let mut expected = original.clone();
        expected.temp_dir.clear();
        assert_eq!(Options::import(&file).unwrap(), expected);

        // 缺失文件、超限文件、非 UTF-8 一律明确报错。
        assert!(Options::import(&dir.path().join("missing.txt")).is_err());
        let huge = dir.path().join("huge.txt");
        std::fs::write(&huge, vec![b'x'; (MAX_BYTES + 1) as usize]).unwrap();
        assert!(Options::import(&huge).is_err());
        let binary = dir.path().join("binary.txt");
        std::fs::write(&binary, [0xFFu8, 0xFE, 0x00, 0x01]).unwrap();
        assert!(Options::import(&binary).is_err());
        let bad = dir.path().join("bad.txt");
        std::fs::write(&bad, "version=9\nformat=1\n").unwrap();
        assert!(Options::import(&bad).is_err());
    }
}
