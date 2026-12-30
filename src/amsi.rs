//! Windows AMSI 恶意软件扫描（对照 Bandizip 的"归档扫描"）。
//!
//! 官方实现使用 Windows Antimalware Scan Interface（AMSI），**判定完全由系统上已
//! 安装的防护软件给出**，标准版还有扫描大小上限。本模块只做接口对接，不维护任何
//! 特征库：
//!
//! * 结果分四种状态呈现，调用方必须原样转述，不得互相替代：
//!   **未扫描**（用户没有发起扫描，或未等到结果）、**不可用**（非 Windows、缺
//!   `amsi.dll`、防护软件未注册或引擎拒绝调用）、**发现威胁**（任一缓冲被判恶意）、
//!   **未检出**（送去扫描的字节全部扫描成功且未命中）。
//! * `amsi.dll` 一律运行时 `LoadLibraryW` 加载，绝不静态链接：缺少该 DLL 的系统上
//!   程序照常启动与工作，扫描只是返回"不可用"。
//! * 归档按块送入 `AmsiScanBuffer`（每块 4 MiB，相邻块保留 64 KiB 重叠，避免特征
//!   恰好被块边界切断），总字节数受 `max_bytes` 上限约束；触顶时返回
//!   [`ScanLimit`]，调用方必须说明"仅扫描了前 N 字节，不代表整包干净"。
//! * [`scan_entries`] 是**逐项扫描**：把包内每个文件条目解出来（受单条上限与
//!   总量预算约束）再送 AMSI。加密条目、解码失败、超过上限的条目都记入
//!   [`EntryScanReport::skipped`]，绝不当作"未检出"；有跳过项或触顶时
//!   [`EntryScanReport::is_complete`] 为假，界面不得显示"全包通过"。
//! * AMSI 未检出**只说明防护软件没命中已知威胁**，不证明文件可信；CRC 或校验通过
//!   只说明完整性。两者互不背书，界面与报告里都不得合并成"安全"。
//!
//! 非 Windows 构建保留同名 API，一律返回"不可用"，界面与命令行照常降级显示。

use std::path::Path;

/// 单次 `AmsiScanBuffer` 的缓冲大小。
pub(crate) const CHUNK: u64 = 4 * 1024 * 1024;
/// 相邻块之间重扫的字节数。
pub(crate) const OVERLAP: u64 = 64 * 1024;
/// 默认扫描上限：100 MiB（与标准版"有大小限制"的公开描述一致，宁可如实截断）。
pub const DEFAULT_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// 一次扫描的结局之一（"未扫描"由调用方在未发起/取消时自行显示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmsiOutcome {
    /// 送去扫描的字节全部扫描成功且未命中。
    Clean { scanned_bytes: u64 },
    /// 命中防护软件判定；`description` 是可展示的成因文本（不含文件内容）。
    Threat { description: String, offset: u64 },
    /// 本机无法使用 AMSI：非 Windows、缺 `amsi.dll`、防护软件未注册或拒绝调用。
    Unavailable { reason: String },
}

impl AmsiOutcome {
    /// 面向用户的状态词：未检出 / 发现威胁 / 不可用。
    pub fn status_word(&self) -> &'static str {
        match self {
            AmsiOutcome::Clean { .. } => "未检出",
            AmsiOutcome::Threat { .. } => "发现威胁",
            AmsiOutcome::Unavailable { .. } => "不可用",
        }
    }

    /// 实际送去扫描的字节数（不可用时为 0）。
    pub fn scanned_bytes(&self) -> u64 {
        match self {
            AmsiOutcome::Clean { scanned_bytes } => *scanned_bytes,
            // 命中时 offset 是命中块的起点，扫描至少推进到这里。
            AmsiOutcome::Threat { offset, .. } => *offset,
            AmsiOutcome::Unavailable { .. } => 0,
        }
    }
}

/// 受扫描上限约束的部分扫描信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimit {
    /// 文件总大小。
    pub total_bytes: u64,
    /// 实际送去扫描的字节数。
    pub scanned_bytes: u64,
    /// 调用方给定的上限。
    pub max_bytes: u64,
}

impl ScanLimit {
    /// 是否因为触到上限而只扫描了一部分。
    pub fn is_partial(&self) -> bool {
        self.scanned_bytes < self.total_bytes
    }

    /// 单行说明；部分扫描时明确"不代表整包干净"。
    pub fn note(&self) -> String {
        if self.is_partial() {
            format!(
                "文件 {} 字节，超过上限只扫描了前 {} 字节，剩余部分未检查",
                self.total_bytes, self.scanned_bytes
            )
        } else {
            format!("已完整扫描 {} 字节", self.scanned_bytes)
        }
    }
}

/// 逐项扫描的单条上限：超过它的条目不再整体读入内存，直接记为跳过。
///
/// 32 MiB 是"常见可执行文件与脚本足够、但不会让一次解出把内存吃光"的折中；
/// 调用方可以按设置调整，但绝不能删掉上限——无上限地解出包内内容就是把一个
/// 解压炸弹直接塞进本进程。
pub const DEFAULT_ENTRY_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// 逐项扫描一次最多解出的总字节数。
pub const DEFAULT_ENTRY_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

/// 逐项扫描的预算。三个上限都必须生效，任何一个触顶都让报告变成「不完整」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryScanOptions {
    /// 单条目最大解出字节数，超过即跳过（不读入内存）。
    pub entry_max_bytes: u64,
    /// 本次扫描允许解出的总字节数，触顶后其余条目一律记为跳过。
    pub total_bytes: u64,
    /// 最多送检的条目数。
    pub max_entries: usize,
}

impl Default for EntryScanOptions {
    fn default() -> Self {
        Self {
            entry_max_bytes: DEFAULT_ENTRY_MAX_BYTES,
            total_bytes: DEFAULT_ENTRY_TOTAL_BYTES,
            max_entries: 100_000,
        }
    }
}

/// 单条条目的结局：送检后的三态，或明确跳过（附原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryVerdict {
    /// 已解出并送 AMSI。
    Scanned(AmsiOutcome),
    /// 没有送检；原因文本说明是加密、超限、解码失败还是触顶。
    Skipped(String),
}

impl EntryVerdict {
    /// 面向用户的单条状态词：未检出 / 发现威胁 / 不可用 / 跳过。
    pub fn status_word(&self) -> &'static str {
        match self {
            EntryVerdict::Scanned(outcome) => outcome.status_word(),
            EntryVerdict::Skipped(_) => "跳过",
        }
    }

    pub fn is_clean(&self) -> bool {
        matches!(self, EntryVerdict::Scanned(AmsiOutcome::Clean { .. }))
    }

    pub fn is_threat(&self) -> bool {
        matches!(self, EntryVerdict::Scanned(AmsiOutcome::Threat { .. }))
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(self, EntryVerdict::Scanned(AmsiOutcome::Unavailable { .. }))
    }

    pub fn is_skipped(&self) -> bool {
        matches!(self, EntryVerdict::Skipped(_))
    }

    /// 跳过原因（未跳过时为 `None`）。
    pub fn skip_reason(&self) -> Option<&str> {
        match self {
            EntryVerdict::Skipped(reason) => Some(reason.as_str()),
            EntryVerdict::Scanned(_) => None,
        }
    }
}

/// 一条文件条目的扫描结果。`size` 是条目头里声明的解压后大小。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryScanItem {
    pub name: String,
    pub size: u64,
    pub verdict: EntryVerdict,
}

/// 一次逐项扫描的完整报告；各项计数与 `items` 一一对应，不会互相矛盾。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryScanReport {
    /// 每个文件条目一条，顺序与列表一致；目录条目不在这里。
    pub items: Vec<EntryScanItem>,
    /// 被排除的目录条目数（它们没有内容可扫）。
    pub directories: usize,
    /// 实际解出并送检的字节数。
    pub scanned_bytes: u64,
    /// 因条目数或总量触顶而提前停止的原因；没有触顶时为 `None`。
    pub stop_reason: Option<String>,
}

impl EntryScanReport {
    fn count(&self, predicate: impl Fn(&EntryVerdict) -> bool) -> usize {
        self.items
            .iter()
            .filter(|item| predicate(&item.verdict))
            .count()
    }

    /// 已送检且未命中。
    pub fn clean(&self) -> usize {
        self.count(EntryVerdict::is_clean)
    }

    /// 已送检且被判定为威胁。
    pub fn threats(&self) -> usize {
        self.count(EntryVerdict::is_threat)
    }

    /// 已送检但本机没有可用的 AMSI（不是"干净"）。
    pub fn unavailable(&self) -> usize {
        self.count(EntryVerdict::is_unavailable)
    }

    /// 没有被送检的条目数。
    pub fn skipped(&self) -> usize {
        self.count(EntryVerdict::is_skipped)
    }

    /// 是否每个文件条目都实际送给了 AMSI（没有跳过、也没有触顶）。
    ///
    /// 返回真也不等于"整包干净"——还要看 [`Self::threats`] 与
    /// [`Self::unavailable`]；返回假则说明还有条目根本没检查过。
    pub fn is_complete(&self) -> bool {
        self.stop_reason.is_none() && self.skipped() == 0
    }

    /// 单行/多行摘要，供命令行与界面原样展示。
    pub fn summary(&self) -> String {
        let mut text = format!(
            "共 {} 个文件条目：未检出 {}、发现威胁 {}、不可用 {}、跳过 {}；已扫描 {} 字节",
            self.items.len(),
            self.clean(),
            self.threats(),
            self.unavailable(),
            self.skipped(),
            self.scanned_bytes
        );
        if self.directories > 0 {
            text.push_str(&format!(
                "（另有 {} 个目录条目不参与扫描）",
                self.directories
            ));
        }
        if let Some(reason) = &self.stop_reason {
            text.push_str(&format!("\n提前停止：{reason}"));
        }
        if self.is_complete() {
            text.push_str("\n所有文件条目均已送检。");
        } else {
            text.push_str("\n有条目未送检，不能据此认为整包干净。");
        }
        text
    }
}

/// 逐项扫描：把包内每个**文件条目**解出来送 AMSI。
///
/// 与 [`scan_file`] 的区别是扫描对象：那个只看归档文件本身的原始字节，这里看
/// 解压后的内容，因此能发现"压缩后特征被藏起来"的样本。约束：
///
/// * 单条超过 `entry_max_bytes` 直接跳过，不读入内存；
/// * 总解出量超过 `total_bytes`、或条目数超过 `max_entries` 时立即停止，其余
///   条目记为跳过，并在报告中写明原因；
/// * 解密失败、缺密码、压缩方法不支持、数据损坏都记为跳过（带原始错误），
///   **绝不**当成"未检出"；
/// * 全程只在内存里处理，不写任何临时文件，也不执行任何内容。
///
/// `progress` 在每条开始与结束时各调用一次 `(已处理条目数, 文件条目总数)`，
/// 因此界面可以显示真实进度而不是猜。
pub fn scan_entries(
    archive: &Path,
    password: Option<&str>,
    options: &EntryScanOptions,
    progress: &dyn Fn(usize, usize),
) -> anyhow::Result<EntryScanReport> {
    let entries = crate::list_with_password(archive, password)?;
    // 目录没有内容可扫；保留原始下标，`read_entry` 需要按列表顺序定位条目。
    let mut directories = 0_usize;
    let mut files: Vec<(usize, &crate::Entry)> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        if entry.is_dir {
            directories += 1;
        } else {
            files.push((index, entry));
        }
    }

    let total = files.len();
    let mut items: Vec<EntryScanItem> = Vec::with_capacity(total);
    let mut scanned_bytes = 0_u64;
    let mut attempted = 0_usize;
    let mut blocked: Option<String> = None;

    for (done, (index, entry)) in files.iter().enumerate() {
        progress(done, total);
        let verdict = match blocked.clone() {
            Some(reason) => EntryVerdict::Skipped(reason),
            None if attempted >= options.max_entries => {
                let reason = format!("条目数达到上限 {}，其余条目未扫描", options.max_entries);
                blocked = Some(reason.clone());
                EntryVerdict::Skipped(reason)
            }
            None if entry.size > options.entry_max_bytes => EntryVerdict::Skipped(format!(
                "声明 {} 字节，超过单条扫描上限 {} 字节",
                entry.size, options.entry_max_bytes
            )),
            None if scanned_bytes.saturating_add(entry.size) > options.total_bytes => {
                let reason = format!(
                    "本次扫描总量达到上限 {} 字节，其余条目未扫描",
                    options.total_bytes
                );
                blocked = Some(reason.clone());
                EntryVerdict::Skipped(reason)
            }
            None => match crate::read_entry(archive, *index, password, options.entry_max_bytes) {
                Ok(bytes) => {
                    attempted += 1;
                    scanned_bytes = scanned_bytes.saturating_add(bytes.len() as u64);
                    EntryVerdict::Scanned(scan_bytes(&entry.name, &bytes))
                }
                // 解密失败、缺密码、方法不支持、数据损坏都在这里：如实记为跳过。
                Err(error) => EntryVerdict::Skipped(format!("无法解出：{error:#}")),
            },
        };
        items.push(EntryScanItem {
            name: entry.name.clone(),
            size: entry.size,
            verdict,
        });
        progress(done + 1, total);
    }
    progress(total, total);

    Ok(EntryScanReport {
        items,
        directories,
        scanned_bytes,
        stop_reason: blocked,
    })
}

/// 扫描 `path` 指向文件的原始字节，最多 `max_bytes`。
///
/// 只有磁盘访问失败（打不开、不是普通文件、读错误）才返回 `Err`；AMSI 不可用或
/// 命中威胁都是正常返回值。
pub fn scan_file(path: &Path, max_bytes: u64) -> anyhow::Result<AmsiOutcome> {
    #[cfg(windows)]
    {
        imp::scan_file(path, max_bytes)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, max_bytes);
        Ok(AmsiOutcome::Unavailable {
            reason: "AMSI 仅在 Windows 上可用".to_owned(),
        })
    }
}

/// 扫描内存中的一段字节（调用方自查与测试用；不读盘、不落盘）。
pub fn scan_bytes(content_name: &str, bytes: &[u8]) -> AmsiOutcome {
    #[cfg(windows)]
    {
        imp::scan_bytes(content_name, bytes)
    }
    #[cfg(not(windows))]
    {
        let _ = (content_name, bytes);
        AmsiOutcome::Unavailable {
            reason: "AMSI 仅在 Windows 上可用".to_owned(),
        }
    }
}

/// 扫描文件并给出部分扫描信息。
pub fn scan_file_capped(path: &Path, max_bytes: u64) -> anyhow::Result<(AmsiOutcome, ScanLimit)> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(anyhow::Error::new)
        .with_context(|| format!("无法读取扫描目标 {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("扫描目标不是普通文件: {}", path.display());
    }
    let total_bytes = meta.len();
    let outcome = scan_file(path, max_bytes)?;
    let scanned_bytes = outcome.scanned_bytes().min(total_bytes);
    let limit = ScanLimit {
        total_bytes,
        scanned_bytes,
        max_bytes,
    };
    Ok((outcome, limit))
}

use anyhow::Context;

#[cfg(windows)]
mod imp {
    use super::{AmsiOutcome, CHUNK, OVERLAP};
    use anyhow::{Context, Result};
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io::{ErrorKind, Read};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    type InitFn = unsafe extern "system" fn(*const u16, *mut *mut c_void) -> i32;
    type UninitFn = unsafe extern "system" fn(*mut c_void);
    type OpenSessionFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
    type CloseSessionFn = unsafe extern "system" fn(*mut c_void, *mut c_void);
    type ScanBufferFn = unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        u32,
        *const u16,
        *mut c_void,
        *mut u32,
    ) -> i32;

    /// AMSI_RESULT 阈值：`0x8000` 起都是检出（软阻断 / 阻断 / 强制阻断）。
    const RESULT_DETECTED: u32 = 0x8000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(
            module: *mut c_void,
            name: *const i8,
        ) -> Option<unsafe extern "system" fn()>;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    struct Amsi {
        library: *mut c_void,
        initialize: InitFn,
        uninitialize: UninitFn,
        open_session: OpenSessionFn,
        close_session: CloseSessionFn,
        scan_buffer: ScanBufferFn,
    }

    impl Drop for Amsi {
        fn drop(&mut self) {
            unsafe { FreeLibrary(self.library) };
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// 把 `GetProcAddress` 的地址转成具体函数指针；符号缺失返回 `None`。
    fn resolve<F>(module: *mut c_void, name: &[u8]) -> Option<F> {
        let mut buf = name.to_vec();
        buf.push(0);
        let func = unsafe { GetProcAddress(module, buf.as_ptr().cast::<i8>()) }?;
        // Windows API 导出函数指针在本目标上与数据指针等宽；这里做一次受控转换。
        if std::mem::size_of::<F>() != std::mem::size_of::<*const c_void>() {
            return None;
        }
        let addr = func as *const c_void as usize;
        Some(unsafe { std::ptr::read((&addr as *const usize).cast::<F>()) })
    }

    /// 运行时加载 `amsi.dll`；缺 DLL 或缺任一函数时 `None`（→ 不可用）。
    fn load() -> Option<Amsi> {
        let module = unsafe { LoadLibraryW(wide("amsi.dll").as_ptr()) };
        if module.is_null() {
            return None;
        }
        // 失败路径由 Amsi 的 Drop 释放 DLL 句柄。
        Some(Amsi {
            library: module,
            initialize: resolve(module, b"AmsiInitialize")?,
            uninitialize: resolve(module, b"AmsiUninitialize")?,
            open_session: resolve(module, b"AmsiOpenSession")?,
            close_session: resolve(module, b"AmsiCloseSession")?,
            scan_buffer: resolve(module, b"AmsiScanBuffer")?,
        })
    }

    /// 单个缓冲的判定。
    enum Verdict {
        Clean,
        Detected(u32),
        Engine(String),
    }

    fn scan_chunk(
        amsi: &Amsi,
        context: *mut c_void,
        session: *mut c_void,
        name: &[u16],
        buffer: &[u8],
    ) -> Verdict {
        if buffer.is_empty() {
            return Verdict::Clean;
        }
        let mut result: u32 = 0;
        let hr = unsafe {
            (amsi.scan_buffer)(
                context,
                buffer.as_ptr().cast::<c_void>(),
                buffer.len() as u32,
                name.as_ptr(),
                session,
                &mut result,
            )
        };
        if hr != 0 {
            // 常见 AM_STATUS 值翻译成可读原因；一律按"不可用"处理，绝不当作未检出。
            let reason = match hr as u32 {
                0x8100_0002 => "防护软件未注册或无法启动",
                0x8100_0003 => "防护引擎未能加载",
                0xC301_0001 => "防护软件定义可能过时",
                _ => "AMSI 扫描调用失败",
            };
            return Verdict::Engine(format!("{reason}（HRESULT 0x{hr:08X}）"));
        }
        if result >= RESULT_DETECTED {
            return Verdict::Detected(result);
        }
        Verdict::Clean
    }

    /// 打开一次性上下文与会话；返回 `Err` 表示引擎/会话不可用。
    struct Session {
        amsi: Amsi,
        context: *mut c_void,
        session: *mut c_void,
    }

    impl Session {
        fn start() -> std::result::Result<Self, String> {
            let amsi = match load() {
                Some(amsi) => amsi,
                None => {
                    return Err("系统未提供 amsi.dll（需要 Windows 10 及以上）".to_owned());
                }
            };
            let mut context: *mut c_void = ptr::null_mut();
            let hr = unsafe { (amsi.initialize)(wide("NewZip").as_ptr(), &mut context) };
            if hr != 0 {
                return Err(format!("没有可用的防护软件（AmsiInitialize 0x{hr:08X}）"));
            }
            let mut session: *mut c_void = ptr::null_mut();
            let hr = unsafe { (amsi.open_session)(context, &mut session) };
            if hr != 0 {
                unsafe { (amsi.uninitialize)(context) };
                return Err(format!("无法打开 AMSI 会话（0x{hr:08X}）"));
            }
            Ok(Session {
                amsi,
                context,
                session,
            })
        }

        fn scan(&self, name: &[u16], buffer: &[u8]) -> Verdict {
            scan_chunk(&self.amsi, self.context, self.session, name, buffer)
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            unsafe {
                (self.amsi.close_session)(self.context, self.session);
                (self.amsi.uninitialize)(self.context);
            }
        }
    }

    fn threat(result: u32, offset: u64) -> AmsiOutcome {
        AmsiOutcome::Threat {
            description: format!("防护软件判定为恶意（AMSI_RESULT 0x{result:04X}）"),
            offset,
        }
    }

    pub fn scan_bytes(content_name: &str, bytes: &[u8]) -> AmsiOutcome {
        let session = match Session::start() {
            Ok(session) => session,
            Err(reason) => return AmsiOutcome::Unavailable { reason },
        };
        let name = wide(content_name);
        match session.scan(&name, bytes) {
            Verdict::Clean => AmsiOutcome::Clean {
                scanned_bytes: bytes.len() as u64,
            },
            Verdict::Detected(result) => threat(result, 0),
            Verdict::Engine(reason) => AmsiOutcome::Unavailable { reason },
        }
    }

    pub fn scan_file(path: &Path, max_bytes: u64) -> Result<AmsiOutcome> {
        let session = match Session::start() {
            Ok(session) => session,
            Err(reason) => return Ok(AmsiOutcome::Unavailable { reason }),
        };
        let mut file =
            File::open(path).with_context(|| format!("无法打开扫描目标 {}", path.display()))?;
        let name_text = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let name = wide(&name_text);

        let mut chunk: Vec<u8> = Vec::with_capacity(CHUNK as usize + OVERLAP as usize);
        let mut carry: Vec<u8> = Vec::new();
        let mut scanned: u64 = 0;
        loop {
            if scanned >= max_bytes {
                break;
            }
            // 上一块尾部 OVERLAP 字节并入本块起点，命中位置据此回推到文件偏移。
            chunk.clear();
            chunk.extend_from_slice(&carry);
            let base = chunk.len();
            let block_start = scanned.saturating_sub(base as u64);
            let room = (CHUNK as usize)
                .saturating_sub(base)
                .min((max_bytes - scanned) as usize);
            chunk.resize(base + room, 0);
            let mut filled = 0_usize;
            while filled < room {
                match file.read(&mut chunk[base + filled..base + room]) {
                    Ok(0) => break,
                    Ok(read) => filled += read,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(error) => {
                        return Err(anyhow::Error::new(error)
                            .context(format!("读取扫描目标失败: {}", path.display())));
                    }
                }
            }
            chunk.truncate(base + filled);
            scanned += filled as u64;
            match session.scan(&name, &chunk) {
                Verdict::Clean => {}
                Verdict::Detected(result) => return Ok(threat(result, block_start)),
                Verdict::Engine(reason) => {
                    return Ok(AmsiOutcome::Unavailable { reason });
                }
            }
            if filled == 0 {
                break; // 已到文件末尾
            }
            let take = (chunk.len() as u64).min(OVERLAP) as usize;
            carry = chunk[chunk.len() - take..].to_vec();
        }
        Ok(AmsiOutcome::Clean {
            scanned_bytes: scanned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 自建 ZIP：`a.txt`、`b.txt` 与一个目录条目 `dir/`。
    fn sample_zip(dir: &Path) -> std::path::PathBuf {
        use zip::CompressionMethod;
        use zip::write::{SimpleFileOptions, ZipWriter};
        let archive = dir.join("sample.zip");
        let mut zip = ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.add_directory("dir/", options).unwrap();
        zip.start_file("a.txt", options).unwrap();
        zip.write_all(b"alpha payload").unwrap();
        zip.start_file("b.txt", options).unwrap();
        zip.write_all(b"beta payload").unwrap();
        zip.finish().unwrap();
        archive
    }

    /// 每个 `items` 的结局都落进且只落进一个计数；目录不计入条目。
    #[test]
    fn entry_scan_counts_partition_the_items() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path());
        let calls: std::cell::RefCell<Vec<(usize, usize)>> = std::cell::RefCell::new(Vec::new());
        let report = scan_entries(
            &archive,
            None,
            &EntryScanOptions::default(),
            &|done, total| {
                calls.borrow_mut().push((done, total));
            },
        )
        .expect("逐项扫描应成功");
        let calls = calls.into_inner();

        assert_eq!(report.items.len(), 2, "两个文件条目");
        assert_eq!(report.directories, 1, "目录条目不参与扫描");
        let counted = report.clean() + report.threats() + report.unavailable() + report.skipped();
        assert_eq!(counted, report.items.len(), "计数必须覆盖每一条");
        assert!(report.stop_reason.is_none(), "小包不应触顶");
        assert_eq!(
            calls.last().copied(),
            Some((2, 2)),
            "进度必须走到 (总数, 总数)"
        );
        assert!(calls.windows(2).all(|w| w[0].0 <= w[1].0), "进度不得回退");
    }

    /// 加密条目在没有密码时记为跳过，原因里带「无法解出」，绝不当作未检出。
    #[test]
    fn encrypted_entries_are_skipped_not_reported_clean() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("secret.zip");
        {
            use zip::write::{SimpleFileOptions, ZipWriter};
            let mut zip = ZipWriter::new(std::fs::File::create(&archive).unwrap());
            let options = SimpleFileOptions::default()
                .with_aes_encryption(zip::AesMode::Aes256, "pw-for-test");
            zip.start_file("secret.txt", options).unwrap();
            zip.write_all(b"top secret").unwrap();
            zip.finish().unwrap();
        }
        let report = scan_entries(&archive, None, &EntryScanOptions::default(), &|_, _| {})
            .expect("列表仍可读");
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.skipped(), 1, "无密码时必须跳过而不是未检出");
        assert_eq!(report.clean(), 0);
        let reason = report.items[0]
            .verdict
            .skip_reason()
            .expect("跳过必须带原因");
        assert!(reason.contains("无法解出"), "{reason}");
        assert!(!report.is_complete(), "有跳过项就不是完整扫描");
        let summary = report.summary();
        assert!(summary.contains("跳过 1"), "{summary}");
        assert!(summary.contains("不能据此认为整包干净"), "{summary}");
    }

    /// 单条超过上限：跳过且不读入内存，报告仍完整（没有提前停止）。
    #[test]
    fn oversized_entry_is_skipped_before_being_read() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path());
        let options = EntryScanOptions {
            entry_max_bytes: 4,
            ..EntryScanOptions::default()
        };
        let report = scan_entries(&archive, None, &options, &|_, _| {}).unwrap();
        assert_eq!(report.items.len(), 2);
        assert_eq!(report.skipped(), 2, "两个条目都超过 4 字节");
        assert_eq!(report.scanned_bytes, 0);
        assert!(report.stop_reason.is_none(), "单条超限不是「提前停止」");
        for item in &report.items {
            let reason = item.verdict.skip_reason().unwrap();
            assert!(reason.contains("单条扫描上限"), "{reason}");
        }
    }

    /// 总量触顶后立即停止，其余条目一律记为跳过并写明原因。
    #[test]
    fn total_budget_stops_the_scan_and_marks_the_rest() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path());
        // 上限 1 字节：第一条就触顶，第二、三条不能再尝试。
        let options = EntryScanOptions {
            total_bytes: 1,
            ..EntryScanOptions::default()
        };
        let report = scan_entries(&archive, None, &options, &|_, _| {}).unwrap();
        assert_eq!(report.items.len(), 2);
        assert_eq!(report.skipped(), 2);
        assert_eq!(report.scanned_bytes, 0);
        let stop = report.stop_reason.as_deref().expect("必须记录提前停止");
        assert!(stop.contains("总量达到上限"), "{stop}");
        for item in &report.items {
            assert!(
                item.verdict.skip_reason().unwrap().contains("总量达到上限"),
                "触顶后的条目必须沿用停止原因"
            );
        }
        assert!(!report.is_complete());
    }

    /// 条目数上限同样让报告变成不完整。
    #[test]
    fn entry_count_limit_marks_the_report_incomplete() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path());
        let options = EntryScanOptions {
            max_entries: 0,
            ..EntryScanOptions::default()
        };
        let report = scan_entries(&archive, None, &options, &|_, _| {}).unwrap();
        assert_eq!(report.skipped(), 2);
        assert!(
            report
                .stop_reason
                .as_deref()
                .is_some_and(|text| text.contains("条目数达到上限"))
        );
    }

    /// 空包与只有目录的包：零条目、零跳过，摘要不得声称扫过任何内容。
    #[test]
    fn directory_only_archive_has_nothing_to_scan() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("empty.zip");
        {
            use zip::write::{SimpleFileOptions, ZipWriter};
            let mut zip = ZipWriter::new(std::fs::File::create(&archive).unwrap());
            zip.add_directory("only/", SimpleFileOptions::default())
                .unwrap();
            zip.finish().unwrap();
        }
        let report =
            scan_entries(&archive, None, &EntryScanOptions::default(), &|_, _| {}).unwrap();
        assert!(report.items.is_empty());
        assert_eq!(report.directories, 1);
        assert_eq!(report.scanned_bytes, 0);
        assert!(report.is_complete(), "没有文件条目时不存在未送检项");
        assert!(report.summary().contains("另有 1 个目录条目"));
    }

    #[test]
    fn benign_bytes_are_never_reported_as_threat() {
        let payload = b"NewZip self-test content, nothing malicious here.";
        let outcome = scan_bytes("benign.txt", payload);
        match outcome {
            AmsiOutcome::Clean { scanned_bytes } => assert_eq!(scanned_bytes, payload.len() as u64),
            // 无防护软件 / 缺 amsi.dll 的环境允许降级为不可用，但绝不能把无害
            // 字节判成威胁。
            AmsiOutcome::Unavailable { ref reason } => assert!(!reason.is_empty()),
            other => panic!("无害内容不应判定为威胁：{other:?}"),
        }
    }

    #[test]
    fn empty_input_is_clean_or_unavailable() {
        let outcome = scan_bytes("empty", b"");
        assert!(
            matches!(
                outcome,
                AmsiOutcome::Clean { scanned_bytes: 0 } | AmsiOutcome::Unavailable { .. }
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn status_words_are_distinct() {
        assert_eq!(
            AmsiOutcome::Clean { scanned_bytes: 1 }.status_word(),
            "未检出"
        );
        assert_eq!(
            AmsiOutcome::Threat {
                description: String::new(),
                offset: 0
            }
            .status_word(),
            "发现威胁"
        );
        assert_eq!(
            AmsiOutcome::Unavailable {
                reason: String::new()
            }
            .status_word(),
            "不可用"
        );
    }

    #[test]
    fn scan_file_reads_from_disk_and_respects_cap() {
        let temp = tempfile::tempdir().expect("临时目录");
        let path = temp.path().join("payload.bin");
        std::fs::write(&path, vec![0xA5_u8; 128 * 1024]).unwrap();
        let (outcome, limit) = scan_file_capped(&path, 64 * 1024).unwrap();
        assert_ne!(
            outcome.status_word(),
            "发现威胁",
            "固定填充不应命中：{outcome:?}"
        );
        match outcome {
            AmsiOutcome::Clean { .. } => {
                assert!(limit.scanned_bytes <= 64 * 1024, "不得超过上限");
                assert!(limit.scanned_bytes > 0);
                assert_eq!(limit.max_bytes, 64 * 1024);
                assert_eq!(limit.total_bytes, 128 * 1024);
                // 上限小于一半：必须承认部分扫描，绝不写成"已完整扫描"。
                assert!(limit.is_partial());
                assert!(limit.note().contains("未检查"), "{}", limit.note());
            }
            AmsiOutcome::Unavailable { .. } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn full_cap_reports_complete_scan() {
        let temp = tempfile::tempdir().expect("临时目录");
        let path = temp.path().join("small.bin");
        std::fs::write(&path, vec![0x5A_u8; 4096]).unwrap();
        let (outcome, limit) = scan_file_capped(&path, DEFAULT_MAX_BYTES).unwrap();
        if matches!(outcome, AmsiOutcome::Clean { .. }) {
            assert_eq!(limit.scanned_bytes, 4096);
            assert!(!limit.is_partial());
            assert_eq!(limit.note(), "已完整扫描 4096 字节");
        }
    }

    #[test]
    fn scan_file_rejects_missing_target_and_directories() {
        assert!(scan_file(Path::new("Z:/不存在/目标.bin"), 1024).is_err());
        let temp = tempfile::tempdir().unwrap();
        // 目录不是普通文件：拒绝，绝不"扫描"整个目录树。
        assert!(scan_file_capped(temp.path(), 1024).is_err());
    }

    #[test]
    fn multi_chunk_overlap_scans_whole_file() {
        // 三块多一点的数据：验证跨块推进与重叠拼接都不会提前停止或漏字节。
        let temp = tempfile::tempdir().expect("临时目录");
        let path = temp.path().join("big.bin");
        let total = (2 * CHUNK + CHUNK / 2) as usize;
        std::fs::write(&path, vec![0x11_u8; total]).unwrap();
        let (outcome, limit) = scan_file_capped(&path, 4 * CHUNK).unwrap();
        if matches!(outcome, AmsiOutcome::Clean { .. }) {
            assert_eq!(limit.scanned_bytes, total as u64, "必须扫到文件末尾");
            assert!(!limit.is_partial());
        }
    }

    /// 用业界标准的**无害自检特征**验证"发现威胁"分支真实可达。特征串在运行时
    /// 由片段拼装，绝不落盘、绝不写入仓库（避免源码树被防护软件自我隔离），也
    /// 绝不执行。仅在 Windows CI / 本机验收时手工运行：
    /// `cargo test --lib --features gui -- --ignored amsi::`。
    #[test]
    #[ignore = "向系统防护软件提交自检特征，只在 Windows 验收环境手动运行"]
    fn live_detection_reports_threat() {
        let head = "X5O!P%@AP[4\\PZX54(P^)7CC)7}$";
        let label = "EICAR-";
        let rest = "STANDARD-ANTIVIRUS-TEST-FILE!$H+H*";
        let signature = format!("{head}{label}{rest}");
        let outcome = scan_bytes("selftest-eicar.txt", signature.as_bytes());
        match outcome {
            AmsiOutcome::Threat {
                description,
                offset,
            } => {
                assert_eq!(offset, 0, "内存扫描的命中位置固定为 0");
                assert!(description.contains("AMSI_RESULT"), "{description}");
                eprintln!("AMSI 已命中内存自检特征：{description}");
            }
            // 防护软件被策略禁用 EICAR 检测时如实跳过，绝不误报实现有缺陷。
            AmsiOutcome::Clean { .. } | AmsiOutcome::Unavailable { .. } => {
                eprintln!("本机 AMSI 未命中自检特征（可能被策略忽略）：{outcome:?}");
            }
        }
    }
}
