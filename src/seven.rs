//! 7z / RAR / TAR / CAB / ISO / UDF / LZH support backed by the official
//! bundled `7z.exe` + `7z.dll`.
//!
//! The engine is always resolved next to the running executable, never through
//! `PATH`, and is spawned directly with `std::process::Command` (no shell).  On
//! Windows a hidden console is requested.
//!
//! ## Passwords
//!
//! A user password reaches the engine **only** through its standard input: the
//! UTF-8 bytes followed by a single newline, written by a short-lived thread
//! that closes the pipe immediately afterwards.  It is never placed on the
//! command line (`-p…` is never emitted), never put into an environment
//! variable, never stored in a global and never formatted into an error message
//! or a diagnostic.  `7z.exe` 26.06 asks for the password on stdin when it needs
//! one (`l -slt`, `t` and `x -so` alike), so no `-p` switch is required; for an
//! unencrypted archive it simply never reads stdin, and the resulting broken
//! pipe is expected and ignored rather than treated as a failure.  Because the
//! pipe is closed right after the single line, the engine can never block
//! waiting for a second line.  A password containing CR, LF or NUL is refused,
//! and every missing/wrong-password error names “密码” in Chinese.
//!
//! 7-Zip writes its `Enter password (will not be echoed):` prompt to **stdout**
//! (not stderr) and does so *before* the archive header.  With an encrypted file
//! header and no password the prompt is therefore the only thing that reaches
//! the listing stream: no `Blocks` field and no `----------` separator follow,
//! and the process ends with the bare diagnostic `Break signaled`.  The listing
//! parser recognises that prompt before the header and reports a password
//! problem instead of a malformed listing, [`read_listing`] turns a
//! `Break signaled` exit without a supplied password into the same kind of
//! error, and every password error keeps “密码” in its *outermost* message
//! because that is the single line a GUI shows.
//!
//! 7-Zip is only ever asked to *read* data (`l`, `t`, `x -so`); it never writes
//! into the destination.  File data is streamed through a strict, size-bounded
//! reader and every entry is checked against the CRC32 declared by the archive.
//! Paths are validated with [`crate::safe_path`] and the complete entry list is
//! preflighted for case-insensitive collisions and file/directory conflicts
//! before a single byte reaches the filesystem.
//!
//! Parsing follows what 7-Zip 26.06 actually prints: a property that does not
//! apply is printed with an *empty* value (`CRC = `, `Packed Size = `,
//! `Volume Index = `), while flags it does not need to interpret are still
//! accepted with any value.  Only properties that decide whether data may be
//! read (CRC, sizes, encryption, links, reparse points, alternate streams,
//! volumes) are enforced, and each of them fails closed on a value it cannot
//! interpret.  Single-entry extraction passes the listed internal path
//! literally (`-r- -spd`), with `\` separators exactly as `-slt` printed them.
//!
//! ## 多卷 RAR 与 ISO 镜像头
//!
//! RAR 4/5 的连续分卷（`.part1.rar`、`.part01.rar` …）只允许从首卷进入：
//! [`volumes`] 在调用引擎前核对编号连续性、RAR 签名、普通文件（拒绝符号链接
//! 与重解析点）并持有只读句柄；[`finish_listing`] 再核对引擎声明的
//! `Multivolume = +`、`Volume Index = 0`、`Volumes` 与 `Total Physical Size`
//! 是否与实际分卷集合逐项一致。有效整套允许条目的 `Volume Index` 落在
//! `[0, 卷数)` 内；单卷入口仍只接受空值或 0。
//!
//! 旧式 RAR 4 连续分卷（`.rar` + `.r00` … `.r99` + `.s00` …）由
//! [`legacy_rar_first`] 从续卷入口归一化到首卷 `.rar`，再由 [`volumes::prepare`]
//! 从首卷认全整组（`MHD_VOLUME` 置位、`MHD_NEWNUMBERING` 清零的 RAR 4 主头；
//! 每个续卷的第一个文件头必须声明 `split_before`，末卷最后一个文件头不得声明
//! `split_after`，否则就是缺末卷）。这种组没有 `.partN`
//! 的卷号，7z 的包头与条目都不打印 `Volume Index`：只有经过旧式预检的整组
//! 允许这一缺省，单卷、`.partN` 与传统 ZIP 分卷入口绝不放松。
//!
//! ISO/UDF 镜像头里 `Comment = ` 之后的大括号块按严格键值白名单解析（只允许
//! 镜像头、拒绝伪造分隔线/换行注入），镜像内的空目录允许 `Size = ` 为空。

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::{self, JoinHandle};

pub(crate) mod solid;
mod volumes;

/// Maximum number of archive entries (files and directories).
const MAX_ENTRIES: usize = 1_000_000;
/// Maximum combined uncompressed size of all file entries, in bytes (512 GiB).
const MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// Maximum length of a single line of `7z l -slt` output.
const MAX_LIST_LINE: usize = 1024 * 1024;
/// Maximum total size of the `7z l -slt` output that will be retained.
const MAX_LIST_BYTES: usize = 512 * 1024 * 1024;
/// How much of the engine's diagnostic output is retained for error messages.
const MAX_DIAGNOSTIC: usize = 64 * 1024;
/// Buffer size used while streaming entry data.
const READ_BUF: usize = 64 * 1024;
/// `CREATE_NO_WINDOW` from the Windows process creation flags.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A located, verified engine pair.
struct Engine {
    /// Directory that holds `7z.exe` and `7z.dll`, i.e. the directory of the
    /// running executable itself.
    dir: PathBuf,
    exe: PathBuf,
}

impl Engine {
    /// Builds a command with the common hardening switches applied.
    ///
    /// No password switch is ever added: `-p` (with or without a value) would
    /// expose the secret on the command line, so the password is exclusively
    /// fed through stdin by [`spawn_engine`].  stdin is always piped (and then
    /// closed) so the engine can neither inherit a console nor block on a
    /// credential prompt.
    fn command(&self, mode: &str) -> Command {
        let mut command = Command::new(&self.exe);
        // Windows resolves the dependent DLLs of a process from the directory of
        // its image first, so the verified `7z.dll` next to `7z.exe` is the only
        // one that can be loaded.  Pinning the working directory additionally
        // keeps an inherited cwd from influencing relative resolution.
        command
            .current_dir(&self.dir)
            .arg(mode)
            .arg("-sccUTF-8")
            .arg("-bd")
            .arg("-y");
        command.stdin(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
    }
}

/// Locates the official engine next to the executable; never searches `PATH`.
fn engine() -> Result<Engine> {
    let current = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let dir = current
        .parent()
        .ok_or_else(|| anyhow!("当前可执行文件 {} 没有父目录", current.display()))?;
    let exe = dir.join("7z.exe");
    let dll = dir.join("7z.dll");

    for (path, name) in [(&exe, "7z.exe"), (&dll, "7z.dll")] {
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => bail!(
                "随包 7z 引擎路径 {} 不是普通文件（需要 {}）",
                path.display(),
                name
            ),
            Err(error) => bail!(
                "缺少随包官方 7z 引擎 {}（期望与 {} 位于同一目录）: {}；不会从 PATH 搜索",
                name,
                current.display(),
                error
            ),
        }
    }

    Ok(Engine {
        dir: dir.to_path_buf(),
        exe,
    })
}

/// Re-checks the magic number so this module can never be tricked into running
/// the engine on a ZIP or an arbitrary file.
fn ensure_supported(archive: &Path) -> Result<()> {
    let supported = super::is_seven_container(archive)
        .with_context(|| format!("读取压缩包签名失败: {}", archive.display()))?;
    if !supported {
        bail!(
            "压缩包 {} 的签名不是受支持的容器（7z/RAR/TAR/CAB/ISO/UDF/LZH），seven 模块拒绝处理",
            archive.display()
        );
    }
    Ok(())
}

/// Makes the archive path absolute for the engine command line.
fn absolute_archive(archive: &Path) -> Result<PathBuf> {
    std::path::absolute(archive)
        .with_context(|| format!("无法将压缩包路径解析为绝对路径: {}", archive.display()))
}

/// 汇总一套连续分卷（`.partN.rar`、旧式 `.rar` + `.r00`…、或 `.zNN`/`.zip`）
/// 的物理占用：总字节与卷数。
///
/// 复用 [`volumes::prepare`] 与 [`volumes::split_zip_set`] 的预检（首卷入口、
/// 编号连续、同版本 RAR 签名、旧式 RAR 4 主头与卷边界标志、普通文件、只读
/// 句柄），因此缺卷、断号、续卷入口、符号链接与重解析点都会被拒绝。这里只统计
/// 预检句柄的元数据长度：既不合并分卷，也不读取任何卷数据，长度合计由
/// [`volumes::VolumeSet::actual_total_bytes`] 以 `checked_add` 完成，溢出直接
/// 报错。不是分卷形态时返回 `Ok(None)`，由调用方按普通单文件处理。
pub(crate) fn volume_footprint(archive: &Path) -> Result<Option<(u64, usize)>> {
    if let Some(set) = volumes::prepare(archive)? {
        return Ok(Some((set.actual_total_bytes()?, set.count())));
    }
    if let Some(set) = volumes::split_zip_set(archive)? {
        return Ok(Some((set.actual_total_bytes()?, set.count())));
    }
    Ok(None)
}

/// 把旧式 RAR 续卷入口（`.r00` … `.r99`、`.s00` …、`.z99`）归一化成整组首卷
/// `.rar`；由 `lib.rs` 的分派在调用 [`list`] / [`extract`] / [`test`] /
/// [`stream`] / [`extract_selected`] 之前使用。
///
/// 只对**真正的**旧式续卷返回 `Some(首卷)`：文件名必须是 `<stem>.r00`…`.z99`
/// 的旧式编号，内容必须以 RAR 4 签名开头、主头置 `MHD_VOLUME` 并清
/// `MHD_NEWNUMBERING`。因此同名的 `.zip` / `.z01` 传统 ZIP 分卷（扩展名恰好
/// 落在 `.zNN`）不会被误判——`.zNN` 只在内容确实是 RAR 4 旧式卷时才接管。
///
/// 返回 `None` 表示这不是旧式续卷入口（`.rar` 首卷本身、普通单卷文件、ZIP
/// 分卷等），调用方按原路径继续分派。返回 `Some` 之前会枚举同目录里同名的整
/// 组、确认用户给的实际路径就在组内、逐卷以只读共享句柄打开并核对签名、主头、
/// 续卷 `split_before` 与末卷 `split_after`；缺首卷/缺中间卷/缺末卷、混用版本、
/// 重解析点或非普通文件一律报错，绝不返回一个不完整组的首卷。
///
/// 引擎只接收归一化后的首卷；原卷从不改名、不改写，其余单卷与 `.partN`
/// 分卷路径的安全策略保持不变。
#[allow(dead_code)] // 由 `lib.rs` 的分派调用；本模块内部无需调用点。
pub(crate) fn legacy_rar_first(path: &Path) -> Result<Option<PathBuf>> {
    volumes::legacy_rar_first(path)
}

/// Password material for one engine invocation.
///
/// The bytes live only in this process's memory and are written to the child's
/// standard input.  Nothing here is ever placed on a command line, in an
/// environment variable, in a log line or in an error message; [`Debug`] is
/// implemented manually so an accidental `{:?}` cannot print the secret either.
#[derive(Clone, Default)]
struct Secret {
    /// UTF-8 password bytes; `None` means "no password supplied".
    bytes: Option<Vec<u8>>,
}

impl Secret {
    /// Validates and captures the caller's password.
    ///
    /// An empty string is treated as "no password", so a GUI that forwards the
    /// contents of an empty field still works on unencrypted archives.  A
    /// password containing CR, LF or NUL is refused: the engine reads exactly
    /// one line from stdin, so such a value could not be framed safely.
    fn new(password: Option<&str>) -> Result<Self> {
        match password {
            // No password, or a GUI that forwarded an empty input field.
            None | Some("") => Ok(Self::default()),
            Some(password) => {
                if password.contains(['\r', '\n', '\0']) {
                    bail!("密码含换行或 NUL 字符，拒绝通过标准输入传递");
                }
                Ok(Self {
                    bytes: Some(password.as_bytes().to_vec()),
                })
            }
        }
    }

    /// Whether the caller actually supplied a password.
    fn provided(&self) -> bool {
        self.bytes.is_some()
    }

    /// Writes `password\n` to `writer` and then closes it by dropping it.
    ///
    /// The single trailing newline is the complete frame: nothing after it is
    /// sent, so the engine reads exactly one password and then sees EOF.  A
    /// write error means the engine stopped reading before the password was
    /// needed (an unencrypted archive), which is expected and must neither fail
    /// the operation nor block the caller.
    fn write_to<W: Write>(self, mut writer: W) {
        if let Some(mut bytes) = self.bytes {
            bytes.push(b'\n');
            let _ = writer.write_all(&bytes);
        }
        // `writer` is dropped here, which closes the pipe.
    }

    /// Feeds the password to a child's stdin on a background thread.
    ///
    /// The thread never outlives the write: it is detached, writes at most one
    /// short line (which fits into the pipe buffer even before the engine
    /// reads) and then closes the handle.
    fn feed(self, stdin: ChildStdin) -> JoinHandle<()> {
        thread::spawn(move || self.write_to(stdin))
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = self.bytes.as_ref().map(|_| "<已隐藏>");
        f.debug_struct("Secret").field("bytes", &shown).finish()
    }
}

/// Spawns the engine with piped stdio and hands it the password on stdin.
///
/// stdout/stderr are always piped so the caller can bound both; stdin is always
/// piped so the password (if any) can be delivered without a prompt ever
/// reaching a console.
fn spawn_engine(
    mut command: Command,
    secret: &Secret,
    what: &str,
    archive: &Path,
) -> Result<Child> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("启动 7z {what} 失败: {}", archive.display()))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("无法写入 7z {what} 的标准输入"))?;
    secret.clone().feed(stdin);
    Ok(child)
}

/// Whether the engine's diagnostics say that a password is missing or wrong.
///
/// 7-Zip prints English messages (`Wrong password?`, `Cannot open encrypted
/// archive`) even with `-sccUTF-8`; localized builds may print Chinese.
fn mentions_password(text: &str) -> bool {
    text.to_ascii_lowercase().contains("password") || text.contains("密码")
}

/// Whether one line is 7-Zip's interactive password prompt.
///
/// 7-Zip 26.06 prints `Enter password (will not be echoed):` to stdout when an
/// encrypted file header has to be decrypted, and it does that before any
/// archive header.  A prompt is recognised by its shape, not by a single word:
/// the line must end with a colon *and* name a password.  That keeps a
/// preamble such as `Listing archive: C:\tmp\enter password.7z` (which ends with
/// `.7z`) from being mistaken for a prompt.
fn password_prompt(line: &str) -> bool {
    let line = line.trim();
    if !line.ends_with(':') && !line.ends_with('：') {
        return false;
    }
    line.to_ascii_lowercase().contains("password") || line.contains("密码")
}

/// Whether the engine's diagnostics mean it aborted at a password prompt.
///
/// With no password on stdin 7-Zip 26.06 ends `l`/`t` with the single line
/// `ERROR: Break signaled` and exit code 2.  Unlike `Wrong password?` that text
/// mentions no password at all, so it has to be interpreted as one — but only
/// when no password was supplied.
fn password_break(diagnostic: &str) -> bool {
    diagnostic.to_ascii_lowercase().contains("break signaled")
}

/// Whether a failed invocation has to be reported as a password problem.
///
/// A diagnostic that mentions a password always counts.  `Break signaled` only
/// counts when the caller supplied no password: a run that was given one and
/// then succeeded must never be turned into a password error.
fn password_signal(diagnostic: &str, secret: &Secret) -> bool {
    mentions_password(diagnostic) || (!secret.provided() && password_break(diagnostic))
}

/// Builds the error used for every missing or wrong password.
///
/// The message always contains the Chinese word “密码”, never the password
/// itself; `detail` is engine diagnostic text, which never echoes the secret.
/// Callers must keep this text in the *outermost* message: `anyhow`'s `Display`
/// prints only the outermost context, so wrapping it with `.context(...)` would
/// hide the one word the GUI looks for.
fn password_failure(archive: &Path, secret: &Secret, detail: &str) -> anyhow::Error {
    if secret.provided() {
        anyhow!(
            "压缩包 {} 的密码错误或数据损坏，无法解密: {detail}",
            archive.display()
        )
    } else {
        anyhow!(
            "压缩包 {} 需要密码（可能是加密文件头），未提供密码: {detail}",
            archive.display()
        )
    }
}

/// Combines a data/CRC failure with the password failure.
///
/// The data error usually comes first in time, but “密码” has to survive in the
/// outermost message, so both texts are joined into one line (with their full
/// cause chains) instead of layering one context over the other.
fn password_failure_with(
    error: &anyhow::Error,
    archive: &Path,
    secret: &Secret,
    detail: &str,
) -> anyhow::Error {
    let failure = password_failure(archive, secret, detail);
    anyhow!("{error:#}；{failure:#}")
}

/// Adds `context` to `error` without hiding “密码” from the outermost message.
///
/// `anyhow::Error`'s `Display` prints only the outermost message and the GUI
/// shows exactly that line, so a plain `.context(...)` over a password error
/// would drop the one word it looks for.  When any cause already names “密码”,
/// both texts are combined into a single line instead.
fn contextual(error: anyhow::Error, context: String) -> anyhow::Error {
    if error
        .chain()
        .any(|cause| cause.to_string().contains("密码"))
    {
        anyhow!("{context}：{error:#}")
    } else {
        error.context(context)
    }
}

/// Reads a line of engine output, rejecting lines above `cap` bytes.
fn read_line_capped<R: BufRead>(reader: &mut R, cap: usize) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut saw_any = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            break;
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let content_len = newline.unwrap_or(available.len());
        if line.len().saturating_add(content_len) > cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("7z 单行输出超过 {cap} 字节上限"),
            ));
        }
        line.extend_from_slice(&available[..content_len]);
        saw_any = true;
        let consume = newline.map_or(available.len(), |index| index + 1);
        reader.consume(consume);
        if newline.is_some() {
            break;
        }
    }
    if !saw_any {
        return Ok(None);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "7z 输出不是有效 UTF-8"))
}

/// One `Key = Value` block of `-slt` output.
#[derive(Default, Debug)]
struct Fields {
    map: BTreeMap<String, String>,
    order: Vec<String>,
}

impl Fields {
    fn insert(&mut self, key: String, value: String, context: &str) -> Result<()> {
        if self.map.contains_key(&key) {
            bail!("{context} 含重复字段 {key:?}，拒绝歧义");
        }
        // A property value may hold anything 7-Zip prints, but never a control
        // character: 7-Zip escapes control characters in names (they show up as
        // `\x` escapes) and no other property needs them.  Rejecting them keeps
        // a stored name from smuggling a raw CR into the parsed metadata.
        if value.chars().any(|c| c.is_control() && c != '\t') {
            bail!("{context} 的字段 {key:?} 含控制字符，拒绝歧义");
        }
        self.order.push(key.clone());
        self.map.insert(key, value);
        Ok(())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Parses exactly `Key = Value`.  Keys are restricted to ASCII property names
/// so preamble lines such as `Listing archive: C:\a = b.7z` can never be
/// mistaken for archive metadata.
///
/// 7-Zip prints an empty value as the bare `Key = ` (trailing space) and, in
/// some versions/columns, as `Key =` with no trailing space; both are accepted
/// and yield an empty value, which every caller treats as "not reported".
fn property_line(line: &str) -> Option<(String, String)> {
    let (key, value) = match line.split_once(" = ") {
        Some((key, value)) => (key, value),
        None => (line.strip_suffix(" =")?, ""),
    };
    if key.is_empty() || key.trim() != key {
        return None;
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_')
    {
        return None;
    }
    Some((key.to_ascii_lowercase(), value.to_string()))
}

/// Properties that may legitimately appear in a `-slt` file block.  Unknown
/// fields are refused: they are how a newline embedded in a stored name could
/// otherwise forge extra properties.
const FILE_FIELDS: &[&str] = &[
    "path",
    "name",
    "size",
    "packed size",
    "solid",
    "modified",
    "created",
    "accessed",
    "attributes",
    "mode",
    "encrypted",
    "comment",
    "commented",
    "crc",
    "method",
    "block",
    "folder",
    "host os",
    "file system",
    "user",
    "group",
    "user id",
    "group id",
    "position",
    "prefix",
    "sub dirs",
    "sub files",
    "unpack version",
    "version",
    "volume",
    "volume index",
    "multivolume",
    "is volume",
    "offset",
    "links",
    "blocks",
    "volumes",
    "time type",
    "64-bit",
    "big-endian",
    "cpu",
    "device",
    "device major",
    "device minor",
    "physical size",
    "headers size",
    "checksum",
    "characteristics",
    "va",
    "id",
    "short name",
    "creator application",
    "sector size",
    "posix attributes",
    "symbolic link",
    "hard link",
    "copy link",
    "link",
    "reparse",
    "reparse point",
    "error",
    "total size",
    "total physical size",
    "free space",
    "cluster size",
    "volume name",
    "local name",
    "provider",
    "nt security",
    "alternate stream",
    "is aux",
    "is deleted",
    "is tree",
    "is backup",
    "anti",
    "is anti",
    "split before",
    "split after",
    "recovery record",
    "locked",
    "locator",
    "quick open",
    "protect",
    "header encryption",
    "encrypted headers",
    "service",
    "file version",
];

#[derive(Default, Debug, Clone, Copy)]
struct AttrFlags {
    is_dir: bool,
    symlink: bool,
    reparse: bool,
    file_mode: bool,
    /// A non-regular file type declared by a Unix mode string (device, FIFO,
    /// socket), described for the error message.
    special: Option<&'static str>,
}

/// Decodes both the Windows attribute token (`A`, `D`, `AL`, ...) and a Unix
/// mode string (`-rw-r--r--`, `drwxr-xr-x`, `lrwxrwxrwx`, `crw-rw-rw-`) when
/// present.  The same decoder serves `Attributes` and the TAR/ISO `Mode` field.
///
/// A mode string that does not start with a regular-file, directory or symlink
/// type is reported as `special` (device, FIFO, socket): such entries are never
/// extractable, and refusing them here (not only via `Device Major/Minor`)
/// keeps a device node from ever being turned into an ordinary file.
fn attr_flags(value: Option<&str>) -> AttrFlags {
    let mut flags = AttrFlags::default();
    let Some(value) = value else {
        return flags;
    };
    for token in value.split_whitespace() {
        if token
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            if token.contains('D') {
                flags.is_dir = true;
            }
            if token.contains('L') {
                flags.reparse = true;
            }
            continue;
        }
        let mut chars = token.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        if token.chars().count() >= 10 {
            match first {
                'd' => flags.is_dir = true,
                'l' => flags.symlink = true,
                '-' => flags.file_mode = true,
                'b' => flags.special = Some("Mode 标记为块设备"),
                'c' => flags.special = Some("Mode 标记为字符设备"),
                'p' => flags.special = Some("Mode 标记为 FIFO 管道"),
                's' => flags.special = Some("Mode 标记为套接字"),
                _ => flags.special = Some("Mode 标记为未知的非普通文件类型"),
            }
        } else if token == "d" {
            flags.is_dir = true;
        } else if token == "l" {
            flags.symlink = true;
        } else if token == "b" || token == "c" || token == "p" || token == "s" {
            flags.special = Some("属性标记为非普通文件类型");
        }
    }
    flags
}

/// `Device Major` / `Device Minor`: an empty or `-` value means "not reported".
/// `0` is accepted because 7-Zip prints `0` for entries it does not classify as
/// device nodes, while any other value marks a real device node.
fn device_node(fields: &Fields) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for key in ["device major", "device minor"] {
        if let Some(value) = fields.get(key) {
            let value = value.trim();
            if !matches!(value, "" | "-" | "0") {
                parts.push(format!("{key} = {value}"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

/// Strict `+`/`-` flag.  Only used for the flags that decide whether data may
/// be read at all (`Encrypted`, `Folder`, archive `Solid`), so an empty or
/// unfamiliar value is refused instead of guessed at.
fn parse_bool_flag(value: Option<&str>, name: &str) -> Result<bool> {
    match value {
        None => Ok(false),
        Some(value) => match value.trim() {
            "+" => Ok(true),
            "-" => Ok(false),
            "" => bail!("字段 {name} 为空，拒绝歧义"),
            other => bail!("字段 {name} 取值有歧义: {other:?}"),
        },
    }
}

/// Lenient presence test for the RAR/7z flags that 7-Zip 26.06 prints as an
/// empty value when they do not apply (`Alternate Stream = `, `Split Before = `,
/// `Multivolume = `...).  `-` and an empty value mean "not present"; every other
/// value means "present", so an unrecognised value is always read as the
/// dangerous case and can never be mistaken for "safe".
fn flagged(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(value) => !matches!(value.trim(), "" | "-"),
    }
}

/// Non-empty value of a field, with `-` and an empty value meaning "absent".
/// Used for link/reparse fields whose value is either empty or a target path.
fn target_value(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() || value == "-" {
        return None;
    }
    Some(value.to_string())
}

fn parse_u64_field(fields: &Fields, key: &str) -> Result<Option<u64>> {
    match fields.get(key) {
        None => Ok(None),
        Some(value) => {
            let value = value.trim();
            if value.is_empty() {
                // 7-Zip may print an empty property for entries that do not
                // have it (notably directory sizes); treat it as absent.
                return Ok(None);
            }
            value
                .parse::<u64>()
                .map(Some)
                .with_context(|| format!("字段 {key:?} 不是有效无符号整数: {value:?}"))
        }
    }
}

fn parse_crc_field(fields: &Fields) -> Result<Option<u32>> {
    let Some(value) = fields.get("crc") else {
        return Ok(None);
    };
    let value = value.trim();
    // 7-Zip prints an empty CRC for directory entries and for entries that do
    // not record one; that means "no checksum declared", never "CRC zero".
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() != 8 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("字段 CRC 格式无效: {value:?}");
    }
    u32::from_str_radix(value, 16)
        .map(Some)
        .with_context(|| format!("字段 CRC 不是有效十六进制数: {value:?}"))
}

/// The link target declared by an entry, if any.
///
/// 7-Zip prints `Symbolic Link = `, `Hard Link = ` and `Copy Link = ` as empty
/// values for ordinary RAR entries, so only a *value* marks a link.  Anything
/// non-empty is reported as unsafe by the caller.
fn entry_link(fields: &Fields) -> Option<String> {
    for key in ["symbolic link", "hard link", "copy link", "link"] {
        if let Some(target) = fields.get(key) {
            let target = target.trim();
            // Only an empty value means "not a link"; `-` is a legal target
            // name and must still be refused.
            if !target.is_empty() {
                return Some(format!("{key} = {target}"));
            }
        }
    }
    None
}

#[derive(Debug)]
struct RawEntry {
    listed_path: String,
    size: u64,
    packed_size: u64,
    method: String,
    is_dir: bool,
    crc: Option<u32>,
    encrypted: bool,
    /// `Some(描述)` when the entry is a link (or declares a reparse target).
    link: Option<String>,
    reparse: bool,
    /// `Some(描述)` when the entry is a device node, FIFO or socket.
    device: Option<String>,
    /// `Volume Index` 声明的所属分卷；单卷为空。范围检查在预检阶段完成。
    volume_index: Option<u64>,
    /// 引擎打印的 `CRC` 是否为真正的 CRC32。LZH 头里存的是 16 位 CRC-16，
    /// 7-Zip 仍按 8 位十六进制打印，这类条目改由引擎自己核对校验和。
    crc_is_crc32: bool,
}

fn raw_entry(fields: Fields, archive: &Path) -> Result<RawEntry> {
    for key in &fields.order {
        if !FILE_FIELDS.contains(&key.as_str()) {
            bail!(
                "压缩包 {} 的条目包含未知字段 {key:?}，拒绝歧义",
                archive.display()
            );
        }
    }
    if fields.order.first().map(String::as_str) != Some("path") {
        bail!(
            "压缩包 {} 的条目第一个字段不是 Path，拒绝歧义",
            archive.display()
        );
    }

    let listed_path = fields
        .get("path")
        .ok_or_else(|| anyhow!("压缩包 {} 的条目缺少 Path 字段", archive.display()))?
        .to_string();
    if listed_path.is_empty() {
        bail!("压缩包 {} 含空条目路径", archive.display());
    }
    if listed_path.chars().any(|c| c.is_control()) {
        bail!(
            "压缩包 {} 的条目路径含控制字符/换行: {listed_path:?}",
            archive.display()
        );
    }

    let attr = attr_flags(fields.get("attributes"));
    // TAR/ISO/UDF entries carry a Unix mode string instead of (or in addition
    // to) Windows attributes; both are decoded by the same classifier.
    let mode = attr_flags(fields.get("mode"));
    let folder = parse_bool_flag(fields.get("folder"), "Folder")?;
    if folder && (attr.file_mode || mode.file_mode) && !(attr.is_dir || mode.is_dir) {
        bail!(
            "压缩包 {} 的条目 {listed_path:?} 同时标记为目录和普通文件，拒绝歧义",
            archive.display()
        );
    }
    let is_dir = folder || attr.is_dir || mode.is_dir;

    let size_field = parse_u64_field(&fields, "size")?;
    let size = match size_field {
        Some(size) => size,
        None if is_dir => 0,
        None => bail!(
            "压缩包 {} 的文件条目 {listed_path:?} 缺少 Size 字段",
            archive.display()
        ),
    };
    if is_dir && size != 0 {
        bail!(
            "压缩包 {} 的目录条目 {listed_path:?} 声明了 {size} 字节数据",
            archive.display()
        );
    }
    if !is_dir && (listed_path.ends_with('/') || listed_path.ends_with('\\')) {
        bail!(
            "压缩包 {} 的文件条目 {listed_path:?} 以路径分隔符结尾",
            archive.display()
        );
    }

    // `Packed Size` is empty for every entry that shares a solid block (7z and
    // RAR alike) and `Method`/`Block` are empty for directory entries; an empty
    // value here only means "not reported", it is never data we must act on.
    let packed_size = parse_u64_field(&fields, "packed size")?.unwrap_or(0);
    let method = fields.get("method").unwrap_or("").trim().to_string();
    let encrypted = parse_bool_flag(fields.get("encrypted"), "Encrypted")?;
    let crc = parse_crc_field(&fields)?;

    // Fields below are the RAR/7z flags whose values are not always `+`/`-`:
    // `Alternate Stream`, `Split Before/After`, `Is Volume`, `Volume Index`,
    // `Solid`, `Checksum`, `NT Security` ...  Only the ones that describe
    // something this module cannot represent are interpreted; the rest are
    // accepted with any value.
    if flagged(fields.get("alternate stream")) {
        bail!(
            "压缩包 {} 的条目 {listed_path:?} 含备用数据流（Alternate Stream），拒绝处理",
            archive.display()
        );
    }
    if flagged(fields.get("split before"))
        || flagged(fields.get("split after"))
        || flagged(fields.get("is volume"))
    {
        bail!(
            "压缩包 {} 的条目 {listed_path:?} 是分卷片段（Split Before/After），拒绝处理",
            archive.display()
        );
    }
    // RAR 多卷集合会给每个条目打印 `Volume Index`，单卷则为空。这里只把值解析
    // 成编号；是否落在实际卷数范围内，由 `validate_listing_volumes` 结合分卷
    // 预检结果判断（单卷入口仍只接受空值或 0）。
    let volume_index = match fields.get("volume index") {
        None => None,
        Some(value) if value.trim().is_empty() => None,
        Some(value) => Some(
            value
                .trim()
                .parse::<u64>()
                .with_context(|| format!("字段 Volume Index 不是有效卷号: {value:?}"))?,
        ),
    };

    let link = if attr.symlink || mode.symlink {
        Some("Attributes/Mode 标记为符号链接".to_string())
    } else {
        entry_link(&fields)
    };
    let reparse = attr.reparse
        || target_value(fields.get("reparse")).is_some()
        || target_value(fields.get("reparse point")).is_some();
    let device = match (attr.special.or(mode.special), device_node(&fields)) {
        (Some(kind), Some(node)) => Some(format!("{kind}，{node}")),
        (Some(kind), None) => Some(kind.to_string()),
        (None, Some(node)) => Some(node),
        (None, None) => None,
    };

    Ok(RawEntry {
        listed_path,
        size,
        packed_size,
        method,
        is_dir,
        crc,
        encrypted,
        link,
        reparse,
        device,
        volume_index,
        // 默认按 CRC32 处理；`finish_listing` 对 LZH 改成由引擎自校验。
        crc_is_crc32: true,
    })
}

/// `Errors: 1`、`Warnings: 1`、`Sub items Errors: 1` 这类汇总行。
///
/// 它们由 7-Zip 印在最后一个数据块之后，计数之外没有别的信息；真正的原因在
/// 头部 `ERRORS:`/`WARNINGS:` 块（会转成 `errors`/`warnings` 头字段并在这里
/// 被拒绝）、stderr 与退出码里。只认「名称 + 数字」的固定形状，别的一律交回
/// 严格解析器报错，绝不放宽成「忽略一切非键值行」。
fn is_summary_line(line: &str) -> bool {
    let Some((name, count)) = line.rsplit_once(": ") else {
        return false;
    };
    let name = name.strip_prefix("Sub items ").unwrap_or(name);
    matches!(
        name,
        "Errors" | "Warnings" | "Open Errors" | "Sub items Errors"
    ) && !count.is_empty()
        && count.chars().all(|c| c.is_ascii_digit())
}

#[derive(Debug)]
struct Listing {
    solid: bool,
    header_encrypted: bool,
    /// 引擎是否声明 `Multivolume = +`（已与实际分卷集合核对过）。
    multivolume: bool,
    entries: Vec<RawEntry>,
}

/// Archive `Type` values this module understands.  Compared lowercased, which
/// is how 7-Zip 26.06 prints them apart from `Rar5`/`Cab`/`Iso`/`Udf`.
const SUPPORTED_TYPES: &[&str] = &[
    "7z", "rar", "rar5", "tar", "cab", "iso", "udf", "zip", "lzh",
];

fn finish_listing(
    header: Fields,
    entries: Vec<RawEntry>,
    archive: &Path,
    volume_set: Option<&volumes::VolumeSet>,
) -> Result<Listing> {
    let archive_type = header
        .get("type")
        .ok_or_else(|| anyhow!("7z l -slt 输出缺少 Type 字段"))?
        .trim()
        .to_ascii_lowercase();
    if !SUPPORTED_TYPES.contains(&archive_type.as_str()) {
        bail!("不支持的压缩包类型 {archive_type:?}（seven 模块只处理 7z/RAR/TAR/CAB/ISO/UDF/LZH）");
    }
    let solid = parse_bool_flag(header.get("solid"), "Solid")?;
    let multivolume = flagged(header.get("multivolume"));
    let declared_volumes = parse_u64_field(&header, "volumes")?;
    let declared_index = parse_u64_field(&header, "volume index")?;
    let declared_total = parse_u64_field(&header, "total physical size")?;

    match volume_set {
        // 单卷入口：任何多卷声明都必须拒绝，保持既有安全策略不变。
        None => {
            if multivolume {
                bail!(
                    "压缩包 {} 是多卷压缩包（Multivolume），只能从 RAR 分卷首卷 \
                     .part1.rar / .part01.rar 进入",
                    archive.display()
                );
            }
            if let Some(volumes) = declared_volumes
                && volumes > 1
            {
                bail!(
                    "压缩包 {} 声明了 {volumes} 个分卷，seven 模块只处理单个压缩包文件",
                    archive.display()
                );
            }
            if let Some(index) = declared_index
                && index != 0
            {
                bail!(
                    "压缩包 {} 位于第 {index} 卷，拒绝单独处理分卷压缩包",
                    archive.display()
                );
            }
        }
        // 已经通过分卷预检：引擎的声明必须与真实集合完全一致。
        Some(set) => {
            if multivolume {
                match (set.kind(), archive_type.as_str()) {
                    (volumes::VolumeKind::Rar, "rar" | "rar5") => {}
                    (volumes::VolumeKind::SplitZip, "zip") => {}
                    (volumes::VolumeKind::Rar, _) => bail!(
                        "压缩包 {} 是多卷集合，但 7z 声明的类型 {archive_type:?} 不是 RAR，拒绝处理",
                        archive.display()
                    ),
                    (volumes::VolumeKind::SplitZip, _) => bail!(
                        "压缩包 {} 是传统 ZIP 分卷集合，但 7z 声明的类型 {archive_type:?} 不是 zip，拒绝处理",
                        archive.display()
                    ),
                }
                // 缺卷、多余卷、总字节不符或入口卷号越界都在这里失败。
                set.verify_declared(archive, declared_index, declared_volumes, declared_total)?;
            } else if set.count() > 1 {
                bail!(
                    "压缩包 {} 由 {} 个分卷组成，但 7z 未声明 Multivolume = +，拒绝按分卷处理",
                    archive.display(),
                    set.count()
                );
            } else if let Some(volumes) = declared_volumes
                && volumes > 1
            {
                bail!(
                    "压缩包 {} 声明了 {volumes} 个分卷，但目录中只有一个分卷文件",
                    archive.display()
                );
            } else if let Some(index) = declared_index
                && index != 0
            {
                bail!(
                    "压缩包 {} 的 7z 头声明 Volume Index = {index}，不是首卷，拒绝单独处理",
                    archive.display()
                );
            }
        }
    }

    let header_encrypted = parse_bool_flag(header.get("encrypted"), "Encrypted")?
        || flagged(header.get("header encryption"))
        || flagged(header.get("encrypted headers"))
        || header
            .get("method")
            .is_some_and(|method| method.to_ascii_uppercase().contains("AES"));
    // LZH 的 `CRC` 是 16 位 CRC-16（按方法族不同），不是 CRC32；见
    // [`RawEntry::crc_is_crc32`]。其它容器打印的都是真正的 CRC32。
    let crc_is_crc32 = archive_type != "lzh";
    let mut entries = entries;
    for entry in &mut entries {
        entry.crc_is_crc32 = crc_is_crc32;
    }
    Ok(Listing {
        solid,
        header_encrypted,
        multivolume,
        entries,
    })
}

/// ISO/UDF 镜像头 `Comment = ` 块允许的键。
///
/// 只收录 7-Zip 的 ISO/UDF 处理器会打印的字段；块内其它任何键、以及任何不带
/// `Key: Value` 形态的行都被拒绝，这样镜像里被换行污染的卷标识就无法伪造
/// `----------` 分隔线或 `Path = …` 条目。
const ISO_COMMENT_KEYS: &[&str] = &[
    "System",
    "Volume",
    "Volume Set",
    "VolumeSet",
    "Publisher",
    "Data Preparer",
    "Application",
    "Copyright",
    "Abstract",
    "Bibliographic",
    "VolumeSpaceSize",
    "VolumeSetSize",
    "VolumeSequenceNumber",
    "File Structure Version",
    "Creation Date",
    "Modification Date",
    "Expiration Date",
    "Effective Date",
];

/// ISO 注释块的行数上限，防止异常头部把它当成无界输入。
const MAX_ISO_COMMENT_LINES: usize = 64;

/// 正在读取的 ISO `Comment` 块。
#[derive(Default)]
struct CommentBlock {
    /// 已经接受的白名单键值行数。
    lines: usize,
}

/// 压缩包头当前的 `Type` 是否是镜像（ISO/UDF）。
fn iso_image_type(header: &Fields) -> bool {
    header
        .get("type")
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "iso" | "udf"))
}

/// 校验 ISO 注释块内的一行是否为严格白名单键值。
///
/// 键名必须原样命中白名单（不允许前后空白），值里不允许出现控制字符。
fn iso_comment_line(line: &str) -> bool {
    let Some((key, value)) = line.split_once(':') else {
        return false;
    };
    if key.is_empty() || key.trim() != key || !ISO_COMMENT_KEYS.contains(&key) {
        return false;
    }
    !value.chars().any(char::is_control)
}

/// Parses the complete `l -slt` output for a single archive file.  File blocks
/// are strict: every non-empty line must be `Key = Value`, keys must be unique,
/// known, and start with `Path`.
#[cfg(test)]
fn parse_listing<R: BufRead>(reader: R, archive: &Path) -> Result<Listing> {
    parse_listing_with(reader, archive, None)
}

/// Parses the complete `l -slt` output; `volumes` 为 `Some` 时接受并核对多卷
/// RAR 头。
fn parse_listing_with<R: BufRead>(
    mut reader: R,
    archive: &Path,
    volumes: Option<&volumes::VolumeSet>,
) -> Result<Listing> {
    let mut seen_marker = false;
    let mut saw_password_prompt = false;
    let mut header_current = Fields::default();
    let mut header_last = Fields::default();
    let mut header_fields: Option<Fields> = None;
    let mut in_files = false;
    let mut current = Fields::default();
    let mut entries: Vec<RawEntry> = Vec::new();
    let mut line_no = 0_usize;
    let mut listing_bytes = 0_usize;
    let mut comment_block: Option<CommentBlock> = None;
    let mut expect_comment_brace = false;
    // 头里的 `ERRORS:`/`WARNINGS:` 诊断块：`(标记, 是否错误, 已收集原因)`。
    let mut header_diagnostic: Option<(String, bool, String)> = None;

    loop {
        let line = read_line_capped(&mut reader, MAX_LIST_LINE)
            .with_context(|| format!("读取 7z l -slt 输出失败（压缩包 {}）", archive.display()))?;
        let Some(line) = line else {
            break;
        };
        line_no += 1;
        listing_bytes = listing_bytes.saturating_add(line.len() + 1);
        if listing_bytes > MAX_LIST_BYTES {
            bail!(
                "7z l -slt 输出超过 {} MiB 上限（压缩包 {}）",
                MAX_LIST_BYTES / 1024 / 1024,
                archive.display()
            );
        }
        let trimmed = line.trim();

        if !in_files {
            // ISO/UDF 镜像头的 `Comment = ` 块：块内只接受白名单键值，出现空行、
            // 分隔线、未知键或游离括号都直接失败，绝不让块内文本变成 header
            // 字段或文件条目。
            if let Some(block) = comment_block.as_mut() {
                if trimmed.is_empty() {
                    bail!(
                        "压缩包 {} 的 ISO 注释块第 {line_no} 行是空行，拒绝歧义",
                        archive.display()
                    );
                }
                if trimmed == "----------" || trimmed == "--" {
                    bail!(
                        "压缩包 {} 的 ISO 注释块在闭合前遇到分隔线，拒绝伪造分隔",
                        archive.display()
                    );
                }
                if trimmed != "}" {
                    // 空块（`{\n}`）也接受：7-Zip 对没有描述信息的镜像可能打印
                    // 空块，而空块本身不携带任何可注入内容。
                    if !iso_comment_line(&line) {
                        bail!(
                            "压缩包 {} 的 ISO 注释块第 {line_no} 行不是允许的键值: {line:?}",
                            archive.display()
                        );
                    }
                    block.lines += 1;
                    if block.lines > MAX_ISO_COMMENT_LINES {
                        bail!(
                            "压缩包 {} 的 ISO 注释块超过 {MAX_ISO_COMMENT_LINES} 行上限",
                            archive.display()
                        );
                    }
                }
            }
            if comment_block.is_some() {
                // 闭合标记在这里处理，避免在 `block` 借用仍然存活时改写。
                if trimmed == "}" {
                    comment_block = None;
                }
                continue;
            }
            if expect_comment_brace {
                expect_comment_brace = false;
                if trimmed != "{" {
                    bail!(
                        "压缩包 {} 的 Comment 字段之后应为 {{ 开头的 ISO 注释块，实际为 {line:?}",
                        archive.display()
                    );
                }
                comment_block = Some(CommentBlock::default());
                continue;
            }
            if trimmed == "{" || trimmed == "}" {
                bail!(
                    "压缩包 {} 的压缩包头出现游离的注释块括号 {trimmed:?}，\
                     只有 ISO/UDF 镜像头的 Comment 块允许大括号",
                    archive.display()
                );
            }
            // 7-Zip writes its password prompt to stdout *before* any archive
            // header.  It is a bare, non-property line (`Enter password (will
            // not be echoed):`), so it is neither a header property nor the
            // ambiguous line the strict header parser would reject: it is the
            // one evidence that this archive needs a password.
            if property_line(&line).is_none() && password_prompt(&line) {
                saw_password_prompt = true;
                continue;
            }
            // `ERRORS:` / `WARNINGS:` 头内诊断块：一行标记，随后是若干纯文本
            // 原因行（`Unexpected end of archive`、`There are data after the
            // end of archive`），直到下一个属性行/分隔线/空行为止。它们不是
            // `Key = Value`，旧解析器会报「格式有歧义」，用户只看到解析器抱怨。
            // 这里用状态记录原因，遇到终止行时把该行交回正常处理（不吞掉
            // `Physical Size`/`Blocks` 这类后续属性）。
            if let Some((kind, is_error, reason)) = header_diagnostic.as_mut() {
                let continues = !trimmed.is_empty()
                    && trimmed != "--"
                    && trimmed != "----------"
                    && property_line(&line).is_none();
                if continues {
                    if trimmed.chars().any(char::is_control) {
                        bail!(
                            "压缩包 {} 的 {kind} 诊断块第 {line_no} 行无法解析: {line:?}",
                            archive.display()
                        );
                    }
                    if !reason.is_empty() {
                        reason.push_str("; ");
                    }
                    reason.push_str(trimmed);
                    continue;
                }
                // `ERRORS:` 表示引擎已判定这份归档损坏（截断、头错误），列出
                // 时不能让上半截列表看起来像完整归档；`WARNINGS:` 只是提示
                // （例如归档末尾多了几个字节），7z 仍正常列出，这里不拒绝。
                if *is_error {
                    bail!(
                        "压缩包 {} 的 7z 列表报告 {kind}: {reason}",
                        archive.display()
                    );
                }
                header_diagnostic = None;
            }
            if trimmed == "ERRORS:" {
                header_diagnostic = Some(("ERRORS".to_string(), true, String::new()));
                continue;
            }
            if trimmed == "WARNINGS:" {
                header_diagnostic = Some(("WARNINGS".to_string(), false, String::new()));
                continue;
            }
            if trimmed == "----------" {
                in_files = true;
                header_fields = Some(if !header_current.is_empty() {
                    std::mem::take(&mut header_current)
                } else {
                    std::mem::take(&mut header_last)
                });
                continue;
            }
            if trimmed == "--" {
                seen_marker = true;
                if !header_current.is_empty() {
                    header_last = std::mem::take(&mut header_current);
                }
                continue;
            }
            if trimmed.is_empty() {
                if !seen_marker && !header_current.is_empty() {
                    header_last = std::mem::take(&mut header_current);
                }
                continue;
            }
            if seen_marker {
                let (key, value) = property_line(&line)
                    .ok_or_else(|| anyhow!("压缩包头第 {line_no} 行格式有歧义: {line:?}"))?;
                // 空的 `Comment` 只有在镜像头里才期待大括号块；其它容器的同名
                // 属性保持既有行为（按普通字段接受）。
                let opens_comment =
                    key == "comment" && value.trim().is_empty() && iso_image_type(&header_current);
                header_current.insert(key, value, "压缩包头")?;
                if opens_comment {
                    expect_comment_brace = true;
                }
            } else if let Some((key, value)) = property_line(&line) {
                header_current.insert(key, value, "压缩包头")?;
            }
            continue;
        }

        if trimmed.is_empty() {
            flush_file_block(&mut current, &mut entries, archive)?;
            continue;
        }
        // 汇总行在最后一个数据块之后的空行后面；它不是条目属性，也不是条目
        // 数据。原因已经由头部块拒绝或由 stderr/退出码给出，这里只跳过固定
        // 形状的计数行，其余无法解析的文本仍交给严格解析器报错。
        if is_summary_line(trimmed) {
            continue;
        }
        let (key, value) = property_line(&line)
            .ok_or_else(|| anyhow!("文件列表第 {line_no} 行格式有歧义: {line:?}"))?;
        current.insert(key, value, "文件条目")?;
    }

    if comment_block.is_some() || expect_comment_brace {
        bail!(
            "压缩包 {} 的 ISO 注释块未闭合（缺少 }}）",
            archive.display()
        );
    }

    if in_files {
        flush_file_block(&mut current, &mut entries, archive)?;
        let header = header_fields.ok_or_else(|| anyhow!("7z 列表输出缺少 archive 头"))?;
        // 7-Zip 对**空** TAR 只打印头与分隔线、不打印任何条目。这种输出与被
        // 截断或被垃圾数据填满的 TAR 完全一样，用户看到的是"空包"而不是
        // "内层损坏"。TAR 没有自带条目索引，因此这里按字节再核对一次结构
        // （头块校验和、数据边界、终止块），其余类型保持原有判定。
        if entries.is_empty() && is_tar_header(&header) {
            validate_direct_tar(archive)?;
        }
        return finish_listing(header, entries, archive, volumes);
    }

    // 没有 `----------` 分隔线：截断输出或加密文件头，TAR 也不例外。
    let header = if !header_current.is_empty() {
        header_current
    } else {
        header_last
    };
    let archive_type = header
        .get("type")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let blocks = header.get("blocks").map(|value| value.trim());
    let empty_archive = match blocks {
        Some("0") => true,
        // RAR 4.x headers do not always expose Blocks, and CAB/ISO/UDF/LZH never
        // print it; an archive without files is listed without the
        // `----------` separator.
        None => matches!(archive_type.as_str(), "rar" | "cab" | "iso" | "udf" | "lzh"),
        Some(_) => false,
    };

    if !empty_archive {
        // No separator means no file block was ever printed.  With an encrypted
        // file header 7-Zip stops right after its stdout password prompt, so the
        // missing separator is reported as a password problem: the GUI looks for
        // “密码” and would otherwise show a malformed-listing text.
        if let Some(other) = blocks {
            bail!(
                "压缩包 {} 的 7z 列表输出缺少文件分隔线（Blocks = {other}），可能已被截断",
                archive.display()
            );
        }
        if saw_password_prompt {
            bail!(
                "压缩包 {} 需要密码（文件头已加密）：7z 在输出文件清单前先提示输入密码，\
                 但随后缺少文件分隔线且没有 Blocks 字段",
                archive.display()
            );
        }
        bail!(
            "压缩包 {} 需要密码或列表输出不完整（文件头可能已加密）: \
             7z 列表输出缺少文件分隔线且没有 Blocks 字段",
            archive.display()
        );
    }
    finish_listing(header, Vec::new(), archive, volumes)
}

/// 压缩包头是否声明 `Type = tar`（忽略大小写）。
fn is_tar_header(header: &Fields) -> bool {
    header
        .get("type")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("tar"))
}

/// 7-Zip 对空 TAR 给出的输出与"截断/垃圾数据"完全相同，因此按字节再核对
/// 一次真实 TAR 结构。失败时把错误如实报给用户（"内层已损坏"），绝不放行
/// 一个看起来空、实际损坏的归档。
fn validate_direct_tar(archive: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("打开 TAR {} 失败", archive.display()))?;
    crate::tarstream::validate(std::io::BufReader::with_capacity(READ_BUF, file))
        .with_context(|| format!("TAR {} 的结构校验失败", archive.display()))?;
    Ok(())
}

fn flush_file_block(
    fields: &mut Fields,
    entries: &mut Vec<RawEntry>,
    archive: &Path,
) -> Result<()> {
    if fields.is_empty() {
        return Ok(());
    }
    if entries.len() >= MAX_ENTRIES {
        bail!(
            "压缩包 {} 的条目数超过上限 {MAX_ENTRIES}",
            archive.display()
        );
    }
    let fields = std::mem::take(fields);
    entries.push(raw_entry(fields, archive)?);
    Ok(())
}

/// Starts a thread that drains a pipe to EOF and retains at most `cap` bytes.
fn spawn_capture<R>(mut reader: R, cap: usize) -> JoinHandle<io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let room = cap.saturating_sub(output.len());
                    if room > 0 {
                        output.extend_from_slice(&buffer[..read.min(room)]);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(output)
    })
}

fn join_capture(handle: JoinHandle<io::Result<Vec<u8>>>) -> Result<Vec<u8>> {
    handle
        .join()
        .map_err(|_| anyhow!("读取 7z 输出的线程异常退出"))?
        .context("读取 7z 输出失败")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn diagnostics(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = lossy(stderr);
    let out = lossy(stdout);
    if !out.is_empty() {
        if !text.is_empty() {
            text.push_str(" | ");
        }
        text.push_str(&out);
    }
    if text.is_empty() {
        text.push_str("(7z 未输出诊断信息)");
    }
    text
}

fn read_listing(
    engine: &Engine,
    archive: &Path,
    secret: &Secret,
    volumes: Option<&volumes::VolumeSet>,
) -> Result<Listing> {
    let archive_abs = absolute_archive(archive)?;
    let mut command = engine.command("l");
    command.arg("-slt").arg("--").arg(&archive_abs);

    let mut child = spawn_engine(command, secret, "l", archive)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z l 标准输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z l 标准错误"))?;
    let stderr_task = spawn_capture(stderr, MAX_DIAGNOSTIC);

    let parse_result =
        parse_listing_with(BufReader::with_capacity(READ_BUF, stdout), archive, volumes);
    if parse_result.is_err() {
        let _ = child.kill();
    }

    let status = child
        .wait()
        .with_context(|| format!("等待 7z l 退出失败: {}", archive.display()))?;
    let stderr = join_capture(stderr_task)?;
    let diagnostic = lossy(&stderr);

    match parse_result {
        Ok(listing) => {
            if !status.success() {
                if password_signal(&diagnostic, secret) {
                    return Err(password_failure(archive, secret, &diagnostic));
                }
                bail!(
                    "7z l 失败（退出码 {:?}）: {}",
                    status.code(),
                    if diagnostic.is_empty() {
                        "(无诊断输出)".to_string()
                    } else {
                        diagnostic
                    }
                );
            }
            Ok(listing)
        }
        Err(error) => {
            // No password + `Break signaled` is what an encrypted-header archive
            // produces: the diagnostic names no password, so it is mapped to the
            // password error here rather than being reported as a broken listing.
            if password_signal(&diagnostic, secret) {
                return Err(password_failure(archive, secret, &diagnostic));
            }
            if diagnostic.is_empty() {
                return Err(error);
            }
            // `parse_listing` may already have decided that a password is
            // required (it saw the engine's prompt); `contextual` keeps that
            // text outermost and appends the diagnostic.
            Err(contextual(error, format!("7z l 诊断输出: {diagnostic}")))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

#[derive(Debug)]
struct CheckedEntry {
    entry: crate::Entry,
    listed_path: String,
    path: PathBuf,
    crc: Option<u32>,
    /// Whether the engine needs the password to decode this entry's data.
    encrypted: bool,
    /// 引擎报告的 CRC 是否真的是 CRC32。
    ///
    /// LZH 头里的 `CRC` 是 CRC-16（方法相关的 16 位校验），7-Zip 在 `-slt`
    /// 里把它补成 8 位十六进制打印，看起来和 CRC32 一模一样。拿它当 CRC32
    /// 比对必然失败，所以这种条目改为「校验和由引擎自己核对」：`7z t` 与
    /// `x -so` 仍会在数据错误时返回非零退出码，本模块只在有真实 CRC32 时
    /// 再自己算一遍。
    crc_is_crc32: bool,
}

impl CheckedEntry {
    /// 可用于本地校验的 CRC32；LZH 的 16 位校验或不存在的校验都返回 `None`。
    fn expected_crc32(&self) -> Option<u32> {
        if self.crc_is_crc32 {
            self.crc.or_else(|| (self.entry.size == 0).then_some(0))
        } else {
            None
        }
    }
}

#[derive(Debug)]
struct CheckedArchive {
    entries: Vec<CheckedEntry>,
    dirs: Vec<PathBuf>,
    /// 整套分卷的预检结果，单卷为 `None`。它随校验结果一直存活到本次操作
    /// 结束，使只读句柄在整个引擎运行期间保持有效。
    volume_set: Option<volumes::VolumeSet>,
}

impl CheckedArchive {
    /// 实际分卷数（单卷为 1），仅用于诊断信息。
    fn volume_count(&self) -> usize {
        self.volume_set
            .as_ref()
            .map_or(1, volumes::VolumeSet::count)
    }
}

fn display_name(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

/// Full preflight: path sanitising, links/reparse/device/encryption refusal,
/// entry and total-size limits, and complete case-insensitive collision checks
/// including "file must also be a parent directory" conflicts.
///
/// Encryption is only accepted when `secret` actually carries a password; a
/// missing one always fails with an error that names “密码”.
#[cfg(test)]
fn validate_listing(listing: Listing, archive: &Path, secret: &Secret) -> Result<CheckedArchive> {
    validate_listing_volumes(listing, archive, secret, None)
}

/// 带分卷信息的全量预检：`volume_set` 为整套 RAR 分卷的预检结果。有效整套
/// 允许条目的 `Volume Index` 落在 `[0, 卷数)` 内；否则（包括单卷入口）只接受
/// 空值或 0，并且分卷片段（Split Before/After）照旧拒绝。
fn validate_listing_volumes(
    listing: Listing,
    archive: &Path,
    secret: &Secret,
    volume_set: Option<volumes::VolumeSet>,
) -> Result<CheckedArchive> {
    if listing.header_encrypted && !secret.provided() {
        bail!(
            "压缩包 {} 的文件头已加密，需要密码才能处理",
            archive.display()
        );
    }
    validate_entries(archive, listing.entries, secret, volume_set)
}

/// 逐条预检：加密、链接、设备节点、重解析点、分卷归属、`@` 前缀、路径安全化
/// 与大小写/重名/文件目录冲突。`validate_listing_volumes` 与复合流内层 TAR
/// （[`check_solid`]）共用这一份规则。
fn validate_entries(
    archive: &Path,
    raws: Vec<RawEntry>,
    secret: &Secret,
    volume_set: Option<volumes::VolumeSet>,
) -> Result<CheckedArchive> {
    if raws.len() > MAX_ENTRIES {
        bail!(
            "压缩包 {} 有 {} 个条目，超过上限 {MAX_ENTRIES}",
            archive.display(),
            raws.len()
        );
    }

    let mut kinds: HashMap<String, Kind> = HashMap::new();
    let mut explicit: HashSet<String> = HashSet::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut entries: Vec<CheckedEntry> = Vec::with_capacity(raws.len());
    let mut total: u64 = 0;

    for raw in raws {
        // An AES method marks data encryption even when the `Encrypted` flag
        // itself is not printed for the entry.
        let encrypted = raw.encrypted || raw.method.to_ascii_uppercase().contains("AES");
        if encrypted && !secret.provided() {
            bail!(
                "压缩包 {} 的条目 {:?} 已加密，需要密码",
                archive.display(),
                raw.listed_path
            );
        }
        if let Some(detail) = &raw.link {
            bail!(
                "压缩包 {} 的条目 {:?} 是符号链接或硬链接（{detail}），拒绝处理",
                archive.display(),
                raw.listed_path
            );
        }
        if let Some(detail) = &raw.device {
            bail!(
                "压缩包 {} 的条目 {:?} 是设备节点/管道/套接字（{detail}），拒绝处理",
                archive.display(),
                raw.listed_path
            );
        }
        if raw.reparse {
            bail!(
                "压缩包 {} 的条目 {:?} 是重解析点，拒绝处理",
                archive.display(),
                raw.listed_path
            );
        }
        // 分卷范围检查：只有整套预检通过的分卷集合才允许非零卷号，且必须落在
        // 实际卷数内；单卷入口保持只接受空值或 0。
        match (volume_set.as_ref(), raw.volume_index) {
            (None, None | Some(0)) => {}
            (None, Some(index)) => bail!(
                "压缩包 {} 的条目 {:?} 位于第 {index} 卷，拒绝在单卷入口处理分卷压缩包",
                archive.display(),
                raw.listed_path
            ),
            (Some(set), Some(index)) if set.contains_index(index) => {}
            (Some(set), Some(index)) => bail!(
                "压缩包 {} 的条目 {:?} 声明 Volume Index = {index}，超出实际 {} 卷的范围",
                archive.display(),
                raw.listed_path,
                set.count()
            ),
            // 旧式 RAR（`.rar` + `.r00`…）组的 7z 头与条目都不打印卷号：这是
            // 旧格式的既定缺省，只有经过旧式严格预检的整组允许；目录条目本身
            // 不带数据，其余入口缺失卷号一律拒绝。
            (Some(set), None) if raw.is_dir || set.legacy() => {}
            (Some(_), None) => bail!(
                "压缩包 {} 的条目 {:?} 未声明 Volume Index，无法确认所属分卷",
                archive.display(),
                raw.listed_path
            ),
        }
        if raw.listed_path.starts_with('@') {
            bail!(
                "压缩包 {} 的条目 {:?} 以 @ 开头，7z 可能将其当作列表文件，拒绝歧义",
                archive.display(),
                raw.listed_path
            );
        }

        let rel = crate::safe_path(&raw.listed_path).with_context(|| {
            format!(
                "拒绝不安全的条目路径 {:?}（压缩包 {}）",
                raw.listed_path,
                archive.display()
            )
        })?;
        let name = display_name(&rel);
        let component_count = rel.components().count();

        let mut prefix = PathBuf::new();
        for (index, component) in rel.components().enumerate() {
            prefix.push(component.as_os_str());
            let prefix_key = path_key(&prefix);
            let last = index + 1 == component_count;

            if last {
                if explicit.contains(&prefix_key) {
                    bail!(
                        "压缩包 {} 含重复或大小写冲突的条目 {:?}",
                        archive.display(),
                        raw.listed_path
                    );
                }
                if raw.is_dir {
                    match kinds.get(&prefix_key) {
                        Some(Kind::File) => bail!(
                            "压缩包 {} 的条目 {:?} 与文件 {:?} 冲突（文件不能同时是目录）",
                            archive.display(),
                            raw.listed_path,
                            prefix.display()
                        ),
                        Some(Kind::Dir) => {}
                        None => {
                            kinds.insert(prefix_key.clone(), Kind::Dir);
                            dirs.push(prefix.clone());
                        }
                    }
                } else {
                    match kinds.get(&prefix_key) {
                        Some(_) => bail!(
                            "压缩包 {} 含重复、大小写冲突或文件/目录冲突的条目 {:?}",
                            archive.display(),
                            raw.listed_path
                        ),
                        None => {
                            kinds.insert(prefix_key.clone(), Kind::File);
                        }
                    }
                    total = total.checked_add(raw.size).ok_or_else(|| {
                        anyhow!("压缩包 {} 的总解压大小溢出 u64", archive.display())
                    })?;
                    if total > MAX_TOTAL_SIZE {
                        bail!(
                            "压缩包 {} 的总解压大小超过 {} GiB 上限",
                            archive.display(),
                            MAX_TOTAL_SIZE / 1024 / 1024 / 1024
                        );
                    }
                }
                explicit.insert(prefix_key);
            } else {
                match kinds.get(&prefix_key) {
                    Some(Kind::File) => bail!(
                        "压缩包 {} 的条目 {:?} 需要文件 {:?} 同时作为父目录，拒绝",
                        archive.display(),
                        raw.listed_path,
                        prefix.display()
                    ),
                    Some(Kind::Dir) => {}
                    None => {
                        kinds.insert(prefix_key.clone(), Kind::Dir);
                        dirs.push(prefix.clone());
                    }
                }
            }
        }

        entries.push(CheckedEntry {
            entry: crate::Entry {
                name,
                size: raw.size,
                compressed_size: if raw.is_dir { 0 } else { raw.packed_size },
                method: raw.method,
                is_dir: raw.is_dir,
            },
            listed_path: raw.listed_path,
            path: rel,
            crc: raw.crc,
            encrypted,
            crc_is_crc32: raw.crc_is_crc32,
        });
    }

    dirs.sort_unstable();
    dirs.dedup();
    Ok(CheckedArchive {
        entries,
        dirs,
        volume_set,
    })
}

fn load_checked(engine: &Engine, archive: &Path, secret: &Secret) -> Result<CheckedArchive> {
    // 引擎之前的预检：先识别 `.partN.rar`，文件名不是 `.partN` 形态时由
    // `prepare` 继续识别旧式 RAR 组（`.rar` + `.r00`…），最后识别传统 ZIP 分卷
    // `.zNN`/`.zip`；编号连续、同版本 RAR 签名、旧式主头与卷边界标志、普通文件、
    // 只读句柄等校验都在这些预检中完成，因此续卷、缺卷和非目标内容在这里就被
    // 中文拒绝，不会让 7z 去猜。
    let volume_set = match volumes::prepare(archive)? {
        Some(set) => Some(set),
        None => volumes::split_zip_set(archive)?,
    };
    let listing = read_listing(engine, archive, secret, volume_set.as_ref())?;
    // 只有引擎确认整套是多卷时，条目卷号才按 `[0, 卷数)` 校验；文件名像
    // 分卷、内容却是普通单卷的归档仍按原来的单卷规则（空值或 0）。
    let multivolume = listing.multivolume;
    let entry_volumes = if multivolume { volume_set } else { None };
    validate_listing_volumes(listing, archive, secret, entry_volumes)
}

/// 本地可核对的 CRC32；LZH 的 16 位校验没有对应的 CRC32。
fn expected_crc(item: &CheckedEntry) -> Option<u32> {
    item.expected_crc32()
}

/// Reads exactly `size` bytes, hashes them and writes them out.  EOF before the
/// declared size is an error; never an unbounded read.
fn copy_exact<R, W>(
    reader: &mut R,
    writer: &mut W,
    size: u64,
    hasher: &mut crc32fast::Hasher,
) -> Result<()>
where
    R: Read + ?Sized,
    W: Write + ?Sized,
{
    let mut remaining = size;
    let mut buffer = [0_u8; READ_BUF];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = reader
            .read(&mut buffer[..want])
            .context("读取 7z 输出失败")?;
        if read == 0 {
            bail!("7z 输出提前结束，仍缺 {remaining} 字节");
        }
        hasher.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .context("写入解压数据失败")?;
        remaining -= read as u64;
    }
    Ok(())
}

fn prepare_stage(stage: &Path, dirs: &[PathBuf]) -> Result<()> {
    match fs::symlink_metadata(stage) {
        Ok(_) => fs::remove_dir_all(stage)
            .with_context(|| format!("清理临时解压目录失败: {}", stage.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("检查临时解压目录失败: {}", stage.display()));
        }
    }
    fs::create_dir(stage).with_context(|| format!("创建临时解压目录失败: {}", stage.display()))?;
    for dir in dirs {
        fs::create_dir_all(stage.join(dir))
            .with_context(|| format!("创建临时子目录失败: {}", stage.join(dir).display()))?;
    }
    Ok(())
}

/// Builds an `x -so` command that only streams data to stdout.
///
/// * `-so`  — write file data to stdout instead of into a directory,
/// * `-bb0` — silence per-file progress output,
/// * `-r-`  — never recurse into subdirectories,
/// * `-spd` — compare names literally (wildcards disabled), so a stored name
///   containing `*` or `?` can only ever match itself,
/// * `--`   — end switch parsing, so a name starting with `-` or `@` is never
///   read as a switch or as a list file.
///
/// A selected name is passed exactly as `-slt` printed it, which means `\`
/// separators on Windows.  7-Zip compares `\` and `/` as the same path
/// separator when matching, so the backslash form addresses exactly that one
/// stored entry — and `-spd` keeps it from matching anything else.
fn extract_command(engine: &Engine, archive_abs: &Path, name: Option<&str>) -> Command {
    let mut command = engine.command("x");
    command
        .arg("-so")
        .arg("-bb0")
        .arg("-r-")
        .arg("-spd")
        .arg("--")
        .arg(archive_abs);
    if let Some(name) = name {
        command.arg(name);
    }
    command
}

/// Single-pass whole-archive extraction.  `7z x -so` concatenates files in
/// archive order; each file's boundaries come from the validated listing and
/// every file is CRC32-verified.  Any mismatch returns an error so the caller
/// can discard the stage and retry entry by entry.
fn extract_whole(
    engine: &Engine,
    archive_abs: &Path,
    archive: &Path,
    items: &[&CheckedEntry],
    stage: &Path,
    secret: &Secret,
) -> Result<()> {
    let command = extract_command(engine, archive_abs, None);

    let mut child = spawn_engine(command, secret, "x -so", archive)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z x 标准输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z x 标准错误"))?;
    let stderr_task = spawn_capture(stderr, MAX_DIAGNOSTIC);
    // A wrong password usually shows up as `Wrong password?`, but 7-Zip can
    // also report only a data/CRC error for a wrongly decrypted block.  Any
    // failure involving an encrypted entry is therefore reported as a password
    // error, which always names “密码”.
    let password_suspect = items.iter().any(|item| item.encrypted);

    let result = (|| -> Result<()> {
        let mut reader = BufReader::with_capacity(READ_BUF, stdout);
        for item in items {
            let dest = stage.join(&item.path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("创建临时文件父目录失败: {}", parent.display()))?;
            }
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .with_context(|| format!("创建临时文件失败: {}", dest.display()))?;
            let mut writer = BufWriter::new(file);
            let mut hasher = crc32fast::Hasher::new();
            copy_exact(&mut reader, &mut writer, item.entry.size, &mut hasher)
                .with_context(|| format!("读取条目 {:?} 的数据失败", item.entry.name))?;
            writer
                .flush()
                .with_context(|| format!("写入条目 {:?} 失败", item.entry.name))?;
            let expected = expected_crc(item).ok_or_else(|| {
                anyhow!("条目 {:?} 没有可用的 CRC32，不能整包校验", item.entry.name)
            })?;
            let actual = hasher.finalize();
            if actual != expected {
                if item.encrypted {
                    bail!(
                        "条目 {:?} 的 CRC32 不匹配（期望 {expected:08X}，实际 {actual:08X}），密码错误或数据损坏",
                        item.entry.name
                    );
                }
                bail!(
                    "条目 {:?} 的 CRC32 不匹配（期望 {expected:08X}，实际 {actual:08X}），整包顺序可能不一致",
                    item.entry.name
                );
            }
        }

        let mut probe = [0_u8; 1];
        if reader
            .read(&mut probe)
            .context("检查 7z 整包输出尾部失败")?
            != 0
        {
            bail!("7z -so 整包输出在 {} 个文件之后仍有多余数据", items.len());
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .with_context(|| format!("等待 7z x 退出失败: {}", archive.display()))?;
    let stderr = join_capture(stderr_task)?;
    let diagnostic = lossy(&stderr);

    match result {
        Ok(()) => {
            if !status.success() {
                if mentions_password(&diagnostic) || password_suspect {
                    return Err(password_failure(archive, secret, &diagnostic));
                }
                bail!(
                    "7z 整包流式解压失败（退出码 {:?}）: {}",
                    status.code(),
                    if diagnostic.is_empty() {
                        "(无诊断输出)".to_string()
                    } else {
                        diagnostic
                    }
                );
            }
            Ok(())
        }
        Err(error) => {
            if mentions_password(&diagnostic) || password_suspect {
                return Err(password_failure_with(&error, archive, secret, &diagnostic));
            }
            if let Some(failure) =
                unsupported_lzh_method(&diagnostic, &items[0].entry.name, &items[0].entry.method)
            {
                return Err(failure);
            }
            if diagnostic.is_empty() {
                Err(error)
            } else {
                Err(error.context(format!("7z 整包流式解压诊断: {diagnostic}")))
            }
        }
    }
}

/// 引擎明确报「Unsupported Method」时，把条目已记录的方法补进错误。
///
/// 7-Zip 的 LZH 解码器只实现部分方法，遇到其余方法（如 `-lh1-`、`-lz5-`）会在
/// 解码前退出，stdout 为空，后续只看到「输出提前结束」。这里只在诊断明确写着
/// `Unsupported Method` 时改写，错误里给出条目名与方法，绝不把 CRC/密码类失败
/// 也解释成方法问题。
fn unsupported_lzh_method(diagnostic: &str, name: &str, method: &str) -> Option<anyhow::Error> {
    if !diagnostic
        .to_ascii_lowercase()
        .contains("unsupported method")
    {
        return None;
    }
    let method = if method.trim().is_empty() {
        "未声明".to_string()
    } else {
        method.trim().to_string()
    };
    Some(anyhow!(
        "随包 7z 引擎不支持条目 {name:?} 的压缩方法 {method}，已跳过且未写出任何数据"
    ))
}

/// `7z t` 的整包诊断只写 `Unsupported Method : <条目名>`，没有方法串。
///
/// 这里在诊断明确报告方法不受支持时，按诊断里出现的条目名找回已记录的
/// 方法；找不到对应条目就退回 `unsupported_lzh_method` 的原文案（方法记为
/// 未声明），绝不把 CRC/密码类失败说成方法问题。
fn unsupported_engine_method(diagnostic: &str, entries: &[CheckedEntry]) -> Option<anyhow::Error> {
    if !diagnostic
        .to_ascii_lowercase()
        .contains("unsupported method")
    {
        return None;
    }
    // 诊断形如 `ERROR: Unsupported Method : hello.txt`；`diagnostics` 会把
    // stderr 与 stdout 用 ` | ` 连起来，因此先按 ` | ` 与换行切开，再只取
    // 「Unsupported Method」之后、第一个 ` : ` 之后的条目名。
    let reported = diagnostic
        .split(" | ")
        .flat_map(str::lines)
        .find_map(|line| {
            let index = line.to_ascii_lowercase().find("unsupported method")?;
            let rest = &line[index + "unsupported method".len()..];
            let (_, name) = rest.split_once(" : ")?;
            Some(name.trim().trim_end_matches('\r').to_string())
        });
    if let Some(name) = reported
        && let Some(item) = entries
            .iter()
            .find(|item| item.listed_path == name || item.entry.name == name)
    {
        return unsupported_lzh_method(diagnostic, &item.entry.name, &item.entry.method);
    }
    Some(anyhow!(
        "随包 7z 引擎不支持压缩包中某个条目的压缩方法（诊断: {diagnostic}），未写出任何数据"
    ))
}

/// Streams one exact internal path with `x -so -r- -spd`.  Recursion and
/// wildcard matching are off, so the name can only match that single stored
/// entry; the declared length is a hard cap, a trailing byte is an error, and
/// the declared CRC32 is verified when present.
fn stream_one(
    engine: &Engine,
    archive_abs: &Path,
    archive: &Path,
    item: &CheckedEntry,
    secret: &Secret,
    out: &mut dyn Write,
) -> Result<()> {
    let command = extract_command(engine, archive_abs, Some(item.listed_path.as_str()));

    let mut child = spawn_engine(command, secret, "x -so", archive)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z x 标准输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z x 标准错误"))?;
    let stderr_task = spawn_capture(stderr, MAX_DIAGNOSTIC);
    // See `extract_whole`: a wrong password may only surface as a data error.
    let password_suspect = item.encrypted;

    let result = (|| -> Result<()> {
        let mut reader = BufReader::with_capacity(READ_BUF, stdout);
        let mut hasher = crc32fast::Hasher::new();
        copy_exact(&mut reader, out, item.entry.size, &mut hasher)
            .with_context(|| format!("读取条目 {:?} 的数据失败", item.entry.name))?;

        let mut probe = [0_u8; 1];
        if reader.read(&mut probe).context("检查条目输出尾部失败")? != 0 {
            bail!(
                "条目 {:?} 的实际数据超过声明大小 {} 字节",
                item.entry.name,
                item.entry.size
            );
        }

        if let Some(expected) = expected_crc(item) {
            let actual = hasher.finalize();
            if actual != expected {
                if item.encrypted {
                    bail!(
                        "条目 {:?} 的 CRC32 不匹配（期望 {expected:08X}，实际 {actual:08X}），密码错误或数据损坏",
                        item.entry.name
                    );
                }
                bail!(
                    "条目 {:?} 的 CRC32 不匹配（期望 {expected:08X}，实际 {actual:08X}）",
                    item.entry.name
                );
            }
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("等待 7z x -so 退出失败")?;
    let stderr = join_capture(stderr_task)?;
    let diagnostic = lossy(&stderr);

    match result {
        Ok(()) => {
            if !status.success() {
                if mentions_password(&diagnostic) || password_suspect {
                    return Err(password_failure(archive, secret, &diagnostic));
                }
                if let Some(failure) =
                    unsupported_lzh_method(&diagnostic, &item.entry.name, &item.entry.method)
                {
                    return Err(failure);
                }
                bail!(
                    "7z 单文件流式提取失败（退出码 {:?}）: {}",
                    status.code(),
                    if diagnostic.is_empty() {
                        "(无诊断输出)".to_string()
                    } else {
                        diagnostic
                    }
                );
            }
            Ok(())
        }
        Err(error) => {
            if mentions_password(&diagnostic) || password_suspect {
                return Err(password_failure_with(&error, archive, secret, &diagnostic));
            }
            // 引擎不支持条目的压缩方法时会在解码前就退出，stdout 为空，
            // `copy_exact` 报的「提前结束」只是表象；这里换成说明具体方法的错误。
            if let Some(failure) =
                unsupported_lzh_method(&diagnostic, &item.entry.name, &item.entry.method)
            {
                return Err(failure);
            }
            if diagnostic.is_empty() {
                Err(error)
            } else {
                Err(error.context(format!("7z 单文件诊断: {diagnostic}")))
            }
        }
    }
}

fn extract_each(
    engine: &Engine,
    archive_abs: &Path,
    archive: &Path,
    items: &[&CheckedEntry],
    stage: &Path,
    secret: &Secret,
) -> Result<()> {
    for item in items {
        let dest = stage.join(&item.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建临时文件父目录失败: {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .with_context(|| format!("创建临时文件失败: {}", dest.display()))?;
        let mut writer = BufWriter::new(file);
        stream_one(engine, archive_abs, archive, item, secret, &mut writer).map_err(|error| {
            contextual(
                error,
                format!(
                    "从 {} 逐项提取条目 {:?}（内部路径 {:?}）失败",
                    archive.display(),
                    item.entry.name,
                    item.listed_path
                ),
            )
        })?;
        writer
            .flush()
            .with_context(|| format!("写入条目 {:?} 失败", item.entry.name))?;
    }
    Ok(())
}

fn extract_into(
    engine: &Engine,
    archive_abs: &Path,
    archive: &Path,
    checked: &CheckedArchive,
    stage: &Path,
    secret: &Secret,
) -> Result<()> {
    prepare_stage(stage, &checked.dirs)?;
    let files: Vec<&CheckedEntry> = checked
        .entries
        .iter()
        .filter(|item| !item.entry.is_dir)
        .collect();
    if files.is_empty() {
        return Ok(());
    }

    if files.iter().all(|item| expected_crc(item).is_some()) {
        match extract_whole(engine, archive_abs, archive, &files, stage, secret) {
            Ok(()) => return Ok(()),
            // 「整包顺序」优化只适用于全部条目都能解码的包；缺少解码器是可
            // 确定的单条失败，逐项重试只会得到同一个错误，因此直接如实报告。
            Err(whole_error)
                if files.iter().any(|item| {
                    unsupported_lzh_method(
                        &format!("{whole_error:#}"),
                        &item.entry.name,
                        &item.entry.method,
                    )
                    .is_some()
                }) =>
            {
                return Err(whole_error);
            }
            Err(whole_error) => {
                // The one-pass stream is only an optimisation: reset and use
                // the exact-path path, which is correct even for solid RAR/7z.
                prepare_stage(stage, &checked.dirs)?;
                return extract_each(engine, archive_abs, archive, &files, stage, secret).map_err(
                    |each_error| {
                        contextual(
                            each_error,
                            format!(
                                "整包流式提取/CRC 校验失败后逐项提取仍失败\
                                 （{} 卷，整包错误: {whole_error:#}）",
                                checked.volume_count()
                            ),
                        )
                    },
                );
            }
        }
    }

    extract_each(engine, archive_abs, archive, &files, stage, secret)
}

fn destination_parent(dest: &Path) -> Result<&Path> {
    if dest.file_name().is_none() {
        bail!("目标路径 {} 不是有效的目录名", dest.display());
    }
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        bail!("目标父目录不存在: {}", parent.display());
    }
    Ok(parent)
}

fn ensure_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => bail!("目标已存在，拒绝覆盖: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("检查目标路径失败: {}", path.display())),
    }
}

/// Public view of a validated archive.
///
/// Directory names are reported with a single trailing `/`, exactly like the
/// ZIP listing does.  7-Zip prints directory paths *without* that separator
/// (`Path = dir`, `Attributes = D`), so it is added here only: the internal
/// `listed_path` that selects the entry for `x -so -spd` and the validated
/// relative `path` used for extraction are never touched.  Files are never
/// renamed — the separator is appended only when the entry was already
/// classified as a directory by `Folder = +` / `Attributes = D`.
fn public_entries(checked: &CheckedArchive) -> Vec<crate::Entry> {
    checked
        .entries
        .iter()
        .map(|item| {
            let mut entry = item.entry.clone();
            // `safe_path` already stripped any trailing separator 7-Zip may
            // have printed, so this appends exactly one `/` and never doubles
            // it; the guard keeps the mapping idempotent.
            if entry.is_dir && !entry.name.ends_with('/') {
                entry.name.push('/');
            }
            entry
        })
        .collect()
}

/// Lists every entry, after full safety validation.
///
/// Names follow [`public_entries`], i.e. directories carry a trailing `/` like
/// the ZIP listing.  This is the no-password entry point; it delegates to
/// [`list_pw`] so every caller runs exactly one hardened code path.
pub(crate) fn list(archive: &Path) -> Result<Vec<crate::Entry>> {
    list_pw(archive, None)
}

/// Lists every entry, using `password` for encrypted archives (encrypted file
/// headers included).
///
/// The password never reaches the command line: it is written to the engine's
/// stdin by [`Secret`].  An encrypted archive without a password fails with an
/// error that names “密码”.
pub(crate) fn list_pw(archive: &Path, password: Option<&str>) -> Result<Vec<crate::Entry>> {
    ensure_supported(archive)?;
    let secret = Secret::new(password)?;
    let engine = engine()?;
    Ok(public_entries(&load_checked(&engine, archive, &secret)?))
}

/// Returns whether the archive is solid, using the archive-header `Solid`
/// field (`7z` and `Rar5` both report it there).
pub(crate) fn is_solid(archive: &Path) -> Result<bool> {
    ensure_supported(archive)?;
    let secret = Secret::default();
    let engine = engine()?;
    let volume_set = volumes::prepare(archive)?;
    Ok(read_listing(&engine, archive, &secret, volume_set.as_ref())?.solid)
}

/// Verifies the archive with `7z t` after the same preflight used by
/// extraction.  This is the no-password entry point for [`test_pw`].
pub(crate) fn test(archive: &Path) -> Result<()> {
    test_pw(archive, None)
}

/// Verifies the archive with `7z t`, decrypting it with `password` if needed.
///
/// The password is only passed through stdin; a missing or wrong one produces
/// an error naming “密码”.
pub(crate) fn test_pw(archive: &Path, password: Option<&str>) -> Result<()> {
    ensure_supported(archive)?;
    let secret = Secret::new(password)?;
    let engine = engine()?;
    let checked = load_checked(&engine, archive, &secret)?;
    // A wrong password may only surface as a data/CRC error, so any failure of
    // an archive that holds encrypted entries is reported as a password error.
    let password_suspect = checked.entries.iter().any(|item| item.encrypted);
    // 分卷集合的只读句柄必须活到 `7z t` 结束，因此这里不丢弃 `checked`。
    let volume_count = checked.volume_count();

    let archive_abs = absolute_archive(archive)?;
    let mut command = engine.command("t");
    command.arg("-bb0").arg("--").arg(&archive_abs);

    let mut child = spawn_engine(command, &secret, "t", archive)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z t 标准输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("无法捕获 7z t 标准错误"))?;
    let stdout_task = spawn_capture(stdout, MAX_DIAGNOSTIC);
    let stderr_task = spawn_capture(stderr, MAX_DIAGNOSTIC);

    let status = child
        .wait()
        .with_context(|| format!("等待 7z t 退出失败: {}", archive.display()))?;
    let stdout = join_capture(stdout_task)?;
    let stderr = join_capture(stderr_task)?;

    if !status.success() {
        let detail = diagnostics(&stdout, &stderr);
        if password_signal(&detail, &secret) || password_suspect {
            return Err(password_failure(archive, &secret, &detail));
        }
        // 引擎不支持某个条目的压缩方法时，诊断里只有方法名和条目名；补上
        // 已记录的方法串，避免用户只看到一句 `Unsupported Method`。
        if let Some(failure) = unsupported_engine_method(&detail, &checked.entries) {
            return Err(failure);
        }
        bail!(
            "7z t 校验 {} 失败（{} 卷，退出码 {:?}）: {}",
            archive.display(),
            volume_count,
            status.code(),
            detail
        );
    }
    Ok(())
}

/// Atomically extracts to a *new* destination directory.
///
/// Data is staged inside a temporary directory next to `dest`; only after every
/// file has passed its size/CRC checks is the stage moved into place with a
/// single rename.  An existing destination is never overwritten.  This is the
/// no-password entry point for [`extract_pw`].
pub(crate) fn extract(archive: &Path, dest: &Path) -> Result<()> {
    extract_pw(archive, dest, None)
}

/// Atomically extracts to a *new* destination directory, decrypting the archive
/// with `password` when it needs one.
///
/// The password is written to the engine's stdin only, never to the command
/// line, and a missing/wrong one fails with an error naming “密码” — leaving no
/// destination and no partial tree behind, because everything is staged.
pub(crate) fn extract_pw(archive: &Path, dest: &Path, password: Option<&str>) -> Result<()> {
    ensure_supported(archive)?;
    let secret = Secret::new(password)?;
    let engine = engine()?;
    let archive_abs = absolute_archive(archive)?;
    let checked = load_checked(&engine, archive, &secret)?;

    let parent = destination_parent(dest)?;
    ensure_absent(dest)?;

    let temporary = tempfile::Builder::new()
        .prefix(".newzip-7z-")
        .tempdir_in(parent)
        .with_context(|| format!("在目标父目录 {} 中创建临时解压目录失败", parent.display()))?;
    let stage = temporary.path().join("data");

    if let Err(error) = extract_into(&engine, &archive_abs, archive, &checked, &stage, &secret) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }

    // Re-check immediately before the rename; on Windows the rename itself is
    // also atomic and fails rather than replacing an existing destination.
    if let Err(error) = ensure_absent(dest) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    if let Err(error) = fs::rename(&stage, dest) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error)
            .with_context(|| format!("将临时解压目录原子重命名为 {} 失败", dest.display()));
    }
    drop(temporary);
    Ok(())
}

/// Extracts exactly the entries at `indices` into a fresh directory at `dest`.
///
/// The archive is listed and preflighted **once**; that single result serves
/// both the snapshot check against `expected` and the selection lookup, so no
/// entry is resolved by listing the archive again.  Only the selected entries
/// are then streamed through the hardened `x -so -r- -spd` path into a staging
/// directory next to `dest`: selected directories are created empty, selected
/// files are bounded by their declared size and verified against the declared
/// CRC32.  The stage is renamed into place atomically only after everything
/// succeeded, so a failure leaves no destination and no partial tree behind and
/// unselected entries are never written — not even into the stage.
///
/// Encrypted 7z/RAR archives are decrypted with `password`, which is fed to the
/// engine through stdin only (never the command line); without it the preflight
/// fails with an error naming “密码”, exactly like [`extract_pw`].
pub(crate) fn extract_selected(
    archive: &Path,
    expected: &[crate::Entry],
    indices: &[usize],
    dest: &Path,
    password: Option<&str>,
) -> Result<()> {
    ensure_supported(archive)?;
    let secret = Secret::new(password)?;
    let engine = engine()?;
    let archive_abs = absolute_archive(archive)?;

    let checked = load_checked(&engine, archive, &secret)?;
    crate::extract::verify_snapshot(&public_entries(&checked), expected, archive)?;
    let selected = crate::extract::selected_indices(indices, checked.entries.len(), archive)?;

    let parent = destination_parent(dest)?;
    ensure_absent(dest)?;

    let temporary = tempfile::Builder::new()
        .prefix(".newzip-7z-")
        .tempdir_in(parent)
        .with_context(|| format!("在目标父目录 {} 中创建临时解压目录失败", parent.display()))?;
    let stage = temporary.path().join("data");

    let mut selected_dirs: Vec<PathBuf> = Vec::new();
    let mut selected_files: Vec<&CheckedEntry> = Vec::new();
    for &index in &selected {
        let item = checked.entries.get(index).ok_or_else(|| {
            anyhow!(
                "条目索引 {index} 超出范围，压缩包 {} 共有 {} 个条目",
                archive.display(),
                checked.entries.len()
            )
        })?;
        if item.entry.is_dir {
            selected_dirs.push(item.path.clone());
        } else {
            selected_files.push(item);
        }
    }

    if let Err(error) = extract_selected_into(
        &engine,
        &archive_abs,
        archive,
        &selected_files,
        &selected_dirs,
        &stage,
        &secret,
    ) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }

    // Re-check immediately before the rename; on Windows the rename itself is
    // also atomic and fails rather than replacing an existing destination.
    if let Err(error) = ensure_absent(dest) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    if let Err(error) = fs::rename(&stage, dest) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error)
            .with_context(|| format!("将临时解压目录原子重命名为 {} 失败", dest.display()));
    }
    drop(temporary);
    Ok(())
}

/// Writes only the selected entries into `stage`.
///
/// The selected directories are created empty; every selected file goes
/// through [`extract_each`], which creates exactly the parent directories it
/// needs and verifies the declared size and CRC32 of each stream.
fn extract_selected_into(
    engine: &Engine,
    archive_abs: &Path,
    archive: &Path,
    files: &[&CheckedEntry],
    dirs: &[PathBuf],
    stage: &Path,
    secret: &Secret,
) -> Result<()> {
    prepare_stage(stage, &[])?;
    for dir in dirs {
        fs::create_dir_all(stage.join(dir))
            .with_context(|| format!("创建所选目录失败: {}", stage.join(dir).display()))?;
    }
    extract_each(engine, archive_abs, archive, files, stage, secret)
}

/// Streams the raw data of the entry at `index` (the same order returned by
/// [`list`]).  The declared size is a hard cap and the CRC32 is verified when
/// the archive declares one.  This is the no-password entry point for
/// [`stream_pw`].
pub(crate) fn stream(archive: &Path, index: usize, out: &mut dyn Write) -> Result<()> {
    stream_pw(archive, index, None, out)
}

/// Streams the raw data of the entry at `index`, decrypting it with `password`
/// when needed.
///
/// The password is delivered on the engine's stdin only.  A missing or wrong
/// one fails with an error naming “密码”; the declared size stays a hard cap and
/// the declared CRC32 is still verified.
pub(crate) fn stream_pw(
    archive: &Path,
    index: usize,
    password: Option<&str>,
    out: &mut dyn Write,
) -> Result<()> {
    ensure_supported(archive)?;
    let secret = Secret::new(password)?;
    let engine = engine()?;
    let checked = load_checked(&engine, archive, &secret)?;
    let item = checked.entries.get(index).ok_or_else(|| {
        anyhow!(
            "条目索引 {index} 超出范围，压缩包 {} 共有 {} 个条目",
            archive.display(),
            checked.entries.len()
        )
    })?;
    if item.entry.is_dir {
        bail!(
            "条目索引 {index}（{:?}）是目录，不能读取数据",
            item.entry.name
        );
    }
    let archive_abs = absolute_archive(archive)?;
    stream_one(&engine, &archive_abs, archive, item, &secret, out).map_err(|error| {
        contextual(
            error,
            format!("读取条目 {:?}（索引 {index}）失败", item.entry.name),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const HEADER: &str = r#"7-Zip 24.09 (x64) : Copyright (c) 1999-2024 Igor Pavlov : 2024-05-15

Scanning the drive for archives:
1 file, 1234 bytes (2 KiB)

Listing archive: C:\test\a = b.7z

--
Path = C:\test\a = b.7z
Type = 7z
Physical Size = 1234
Headers Size = 100
Method = LZMA2:24
Solid = +
Blocks = 1

----------
"#;

    fn with_entries(body: &str) -> String {
        let mut text = String::from(HEADER);
        text.push_str(body);
        text
    }

    fn listing(text: &str) -> Result<Listing> {
        parse_listing(Cursor::new(text.as_bytes()), Path::new("test.7z"))
    }

    /// No-password secret for the preflight helpers.
    fn no_password() -> Secret {
        Secret::new(None).unwrap()
    }

    fn checked(text: &str) -> Result<CheckedArchive> {
        validate_listing(listing(text)?, Path::new("test.7z"), &no_password())
    }

    const SAMPLE: &str = r#"7-Zip 24.09 (x64) : Copyright (c) 1999-2024 Igor Pavlov : 2024-05-15

Scanning the drive for archives:
1 file, 1234 bytes (2 KiB)

Listing archive: C:\dir\a = b.7z

--
Path = C:\dir\a = b.7z
Type = 7z
Physical Size = 1234
Headers Size = 100
Method = LZMA2:24
Solid = +
Blocks = 1

----------
Path = dir\hello world.txt
Size = 11
Packed Size = 10
Modified = 2024-01-01 00:00:00
Attributes = A_ -rw-r--r--
CRC = 12345678
Method = LZMA2:24
Block = 0

Path = 中文 文件.txt
Size = 0
Packed Size = 0
Attributes = A_ -rw-r--r--
CRC = 00000000
Method = LZMA2:24
Block = 0

"#;

    #[test]
    fn parses_solid_header_and_entries() {
        let parsed = listing(SAMPLE).unwrap();
        assert!(parsed.solid);
        assert!(!parsed.header_encrypted);
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].listed_path, r"dir\hello world.txt");
        assert_eq!(parsed.entries[0].size, 11);
        assert_eq!(parsed.entries[0].crc, Some(0x1234_5678));
        assert!(!parsed.entries[0].is_dir);
        assert_eq!(parsed.entries[1].listed_path, "中文 文件.txt");
        assert_eq!(parsed.entries[1].size, 0);

        let checked = validate_listing(parsed, Path::new("test.7z"), &no_password()).unwrap();
        assert_eq!(checked.entries[0].entry.name, "dir/hello world.txt");
        assert_eq!(checked.entries[0].entry.compressed_size, 10);
        assert_eq!(checked.entries[0].entry.method, "LZMA2:24");
        assert_eq!(checked.entries[1].entry.name, "中文 文件.txt");
        assert_eq!(checked.dirs, vec![PathBuf::from("dir")]);
    }

    #[test]
    fn treats_folder_and_unix_dir_attributes_as_directories() {
        let text = with_entries(
            "Path = empty dir\nSize = 0\nFolder = +\nAttributes = D\nCRC = 00000000\n\n\
             Path = rar dir\nSize = 0\nAttributes = D\n",
        );
        let checked = checked(&text).unwrap();
        assert!(checked.entries[0].entry.is_dir);
        assert!(checked.entries[1].entry.is_dir);
        assert_eq!(checked.entries[1].entry.name, "rar dir");
    }

    #[test]
    fn public_entries_matches_the_listing_representation() {
        // The GUI snapshot is compared against `crate::list`, so the public
        // view must keep the single trailing '/' on directories and leave file
        // names alone.
        let text = with_entries(
            "Path = dir\nSize = 0\nFolder = +\n\n\
             Path = dir\\file.txt\nSize = 1\nCRC = 00000000\n",
        );
        let checked = checked(&text).unwrap();
        let names: Vec<String> = public_entries(&checked)
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, vec!["dir/".to_string(), "dir/file.txt".to_string()]);
        // The extraction paths themselves are never rewritten.
        assert_eq!(checked.entries[0].path, PathBuf::from("dir"));
        assert_eq!(
            checked.entries[1].path,
            PathBuf::from("dir").join("file.txt")
        );
    }

    #[test]
    fn explicit_directory_after_implicit_parent_is_allowed_once() {
        let text = with_entries(
            "Path = dir\\file.txt\nSize = 1\nCRC = 00000000\n\n\
             Path = dir\nSize = 0\nFolder = +\n\n",
        );
        let checked = checked(&text).unwrap();
        assert_eq!(checked.entries.len(), 2);
        assert_eq!(checked.dirs, vec![PathBuf::from("dir")]);
    }

    #[test]
    fn keeps_equals_and_spaces_in_paths() {
        let text = with_entries("Path = a = b.txt\nSize = 1\nCRC = 00000000\n");
        let checked = checked(&text).unwrap();
        assert_eq!(checked.entries[0].entry.name, "a = b.txt");
    }

    #[test]
    fn rejects_duplicate_fields() {
        let text = with_entries("Path = a\nSize = 1\nSize = 2\n");
        assert!(listing(&text).is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_newline_injection() {
        let text = with_entries("Path = a\nb = c\nSize = 1\n");
        assert!(listing(&text).is_err());
    }

    #[test]
    fn rejects_non_property_line_in_file_block() {
        let text = with_entries("Path = a\nSize = 1\nnot a property\n");
        assert!(listing(&text).is_err());
    }

    #[test]
    fn rejects_ambiguous_folder_file_mix() {
        let text = with_entries("Path = x\nSize = 0\nFolder = +\nAttributes = A_ -rw-r--r--\n");
        assert!(listing(&text).is_err());
    }

    #[test]
    fn rejects_symlink_hardlink_and_reparse_entries() {
        let symlink = with_entries("Path = link\nSize = 0\nAttributes = lrwxrwxrwx\n");
        assert!(checked(&symlink).is_err());

        let hardlink = with_entries("Path = hl\nSize = 1\nHard Link = target\n");
        assert!(checked(&hardlink).is_err());

        let reparse = with_entries("Path = rp\nSize = 0\nAttributes = AL\n");
        assert!(checked(&reparse).is_err());
    }

    #[test]
    fn rejects_encrypted_entries_and_header_without_password_but_accepts_them_with_one() {
        let entry = with_entries("Path = enc\nSize = 1\nEncrypted = +\n");
        let error = checked(&entry).unwrap_err().to_string();
        assert!(error.contains("密码"), "错误缺少“密码”: {error}");

        let header = HEADER.replace("Blocks = 1", "Blocks = 1\nEncrypted = +");
        let error = checked(&header).unwrap_err().to_string();
        assert!(error.contains("密码"), "错误缺少“密码”: {error}");

        // 提供密码后预检放行：能否真正解密由 7z 决定。
        let secret = Secret::new(Some("secret")).unwrap();
        let parsed = listing(&entry).unwrap();
        let checked = validate_listing(parsed, Path::new("test.7z"), &secret).unwrap();
        assert!(checked.entries[0].encrypted);

        let parsed = listing(&header).unwrap();
        assert!(
            validate_listing(parsed, Path::new("test.7z"), &secret).is_ok(),
            "带密码时加密文件头应被放行"
        );
    }

    #[test]
    fn rejects_case_collisions_duplicates_and_parent_file_conflicts() {
        let case = with_entries(
            "Path = A.txt\nSize = 1\nCRC = 00000000\n\n\
             Path = a.txt\nSize = 1\nCRC = 00000000\n",
        );
        assert!(checked(&case).is_err());

        let duplicate = with_entries(
            "Path = same\nSize = 1\nCRC = 00000000\n\n\
             Path = same\nSize = 1\nCRC = 00000000\n",
        );
        assert!(checked(&duplicate).is_err());

        let parent = with_entries(
            "Path = a\nSize = 1\nCRC = 00000000\n\n\
             Path = a/b\nSize = 1\nCRC = 00000000\n",
        );
        assert!(checked(&parent).is_err());

        let dir_then_file = with_entries(
            "Path = a\nSize = 0\nFolder = +\n\n\
             Path = a\nSize = 1\nCRC = 00000000\n",
        );
        assert!(checked(&dir_then_file).is_err());
    }

    #[test]
    fn rejects_unsafe_paths_at_and_trailing_separator() {
        let traversal = with_entries("Path = ../evil\nSize = 1\n");
        assert!(checked(&traversal).is_err());

        let at = with_entries("Path = @evil\nSize = 1\n");
        assert!(checked(&at).is_err());

        let trailing = with_entries("Path = file/\nSize = 1\n");
        assert!(listing(&trailing).is_err());
    }

    #[test]
    fn rejects_directory_with_data_and_bad_crc() {
        let dir_data = with_entries("Path = d\nSize = 1\nFolder = +\n");
        assert!(listing(&dir_data).is_err());

        let bad_crc = with_entries("Path = a\nSize = 1\nCRC = XYZ\n");
        assert!(listing(&bad_crc).is_err());
    }

    #[test]
    fn rejects_total_size_above_512_gib() {
        let text = with_entries("Path = huge\nSize = 549755813889\nCRC = 00000000\n");
        assert!(checked(&text).is_err());
    }

    #[test]
    fn accepts_empty_archive_without_separator_only_when_blocks_is_zero() {
        let empty = r#"--
Path = C:\e.7z
Type = 7z
Physical Size = 32
Headers Size = 32
Method = Copy
Solid = -
Blocks = 0
"#;
        let parsed = listing(empty).unwrap();
        assert!(parsed.entries.is_empty());
        assert!(!parsed.solid);

        let truncated = empty.replace("Blocks = 0", "Blocks = 1");
        assert!(listing(&truncated).is_err());
    }

    #[test]
    fn rejects_ambiguous_header_flags_and_unknown_types() {
        let bad_solid = HEADER.replace("Solid = +", "Solid = yes");
        assert!(listing(&bad_solid).is_err());

        let bad_type = HEADER.replace("Type = 7z", "Type = bzip2");
        assert!(listing(&bad_type).is_err());
    }

    // ---- 真实 7-Zip 26.06 `l -slt` 输出片段（照抄实测结果，内联而非引用外部文件） ----

    /// `7z l -slt demo.7z` 的真实片段：目录条目的 `CRC` / `Method` / `Block`
    /// 值为空（`Key = ` 之后无内容），同一固实块中后续文件的 `Packed Size`
    /// 也为空。
    const SEVEN_2606_DEMO: &str = r#"
 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Scanning the drive for archives:
1 file, 169475 bytes (166 KiB)

Listing archive: .work\v3\demo.7z

--
Path = .work\v3\demo.7z
Type = 7z
Physical Size = 169475
Headers Size = 539
Method = LZMA2:384k
Solid = +
Blocks = 1

----------
Path = .work\项目资料\design
Size = 0
Packed Size = 0
Modified = 2026-12-19 17:14:23.8316900
Attributes = D
CRC = 
Encrypted = -
Method = 
Block = 

Path = .work\项目资料\Cargo.lock
Size = 96633
Packed Size = 168936
Modified = 2026-12-19 17:01:24.9310952
Attributes = A
CRC = 16A0EE16
Encrypted = -
Method = LZMA2:384k
Block = 0

Path = .work\项目资料\Cargo.toml
Size = 656
Packed Size = 
Modified = 2026-12-19 16:59:43.8109157
Attributes = A
CRC = 534BE988
Encrypted = -
Method = LZMA2:384k
Block = 0

"#;

    #[test]
    fn parses_real_7z_2606_output_with_empty_crc_and_packed_size() {
        let parsed = listing(SEVEN_2606_DEMO).unwrap();
        assert!(parsed.solid);
        assert_eq!(parsed.entries.len(), 3);

        // 目录：CRC / Method 为空值，属于"未记录"，不是格式错误
        assert!(parsed.entries[0].is_dir);
        assert_eq!(parsed.entries[0].crc, None);
        assert_eq!(parsed.entries[0].packed_size, 0);
        assert_eq!(parsed.entries[0].method, "");
        assert!(parsed.entries[0].link.is_none());

        assert_eq!(parsed.entries[1].crc, Some(0x16A0_EE16));
        assert_eq!(parsed.entries[1].packed_size, 168_936);
        // 固实块内第二个文件没有 Packed Size
        assert_eq!(parsed.entries[2].crc, Some(0x534B_E988));
        assert_eq!(parsed.entries[2].packed_size, 0);

        let checked = validate_listing(parsed, Path::new("demo.7z"), &no_password()).unwrap();
        assert_eq!(checked.entries.len(), 3);
        assert_eq!(checked.entries[0].entry.name, ".work/项目资料/design");
        assert_eq!(checked.entries[1].entry.size, 96633);
        assert_eq!(checked.entries[2].entry.compressed_size, 0);
        assert_eq!(
            expected_crc(&checked.entries[2]).map(|crc| format!("{crc:08X}")),
            Some("534BE988".to_string())
        );
        assert!(
            checked
                .dirs
                .contains(&PathBuf::from(".work").join("项目资料"))
        );
    }

    /// `7z l -slt rar5_multiple_files_solid.rar` 的真实片段：文件块里出现
    /// `Solid`、`Volume Index`（空值）、`Alternate Stream = -`，以及值为空的
    /// `Symbolic Link` / `Hard Link` / `Copy Link`（空值表示不是链接）。
    const RAR5_2606_SOLID: &str = r#"
 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Scanning the drive for archives:
1 file, 677 bytes (1 KiB)

Listing archive: .work\v3\rar5_multiple_files_solid.rar

--
Path = .work\v3\rar5_multiple_files_solid.rar
Type = Rar5
Physical Size = 677
Characteristics = Solid Locator QuickOpen:0
Encrypted = -
Solid = +
Blocks = 1
Method = v6:1M:m5
Multivolume = -
Volumes = 1

----------
Path = test1.bin
Folder = -
Size = 4096
Packed Size = 377
Modified = 2018-09-27 12:41:11.278813210
Created = 
Accessed = 
Attributes =  -rw-r--r--
Alternate Stream = -
Encrypted = -
Solid = -
Split Before = -
Split After = -
CRC = 7E13B2C6
Host OS = Unix
Method = v6:m5:1M
Characteristics = CRC Time:uMn
Symbolic Link = 
Hard Link = 
Copy Link = 
Volume Index = 
Checksum = 
NT Security = 

Path = test2.bin
Folder = -
Size = 4096
Packed Size = 25
Modified = 2018-09-27 12:41:30.393434157
Created = 
Accessed = 
Attributes =  -rw-r--r--
Alternate Stream = -
Encrypted = -
Solid = +
Split Before = -
Split After = -
CRC = F166AFCB
Host OS = Unix
Method = v6:m5:1M
Characteristics = CRC Time:uMn
Symbolic Link = 
Hard Link = 
Copy Link = 
Volume Index = 
Checksum = 
NT Security = 

"#;

    #[test]
    fn parses_real_rar5_output_with_solid_and_empty_link_fields() {
        let parsed = listing(RAR5_2606_SOLID).unwrap();
        assert!(parsed.solid);
        assert!(!parsed.header_encrypted);
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].listed_path, "test1.bin");
        assert!(!parsed.entries[0].is_dir);
        assert_eq!(parsed.entries[0].size, 4096);
        assert_eq!(parsed.entries[0].packed_size, 377);
        assert_eq!(parsed.entries[0].crc, Some(0x7E13_B2C6));
        assert!(!parsed.entries[0].encrypted);
        assert!(parsed.entries[0].link.is_none());
        assert!(!parsed.entries[0].reparse);
        assert_eq!(parsed.entries[1].crc, Some(0xF166_AFCB));
        assert_eq!(parsed.entries[1].packed_size, 25);

        let checked = validate_listing(parsed, Path::new("solid.rar"), &no_password()).unwrap();
        assert_eq!(checked.entries[0].entry.name, "test1.bin");
        assert_eq!(checked.entries[0].entry.method, "v6:m5:1M");
        assert!(checked.dirs.is_empty());
    }

    /// `7z l -slt rar_binary_data.rar`（RAR 4 容器）的真实片段，含
    /// `Version`、`Commented`、空的 `Volume Index` 与 `Blocks = 2` 头。
    const RAR4_2606: &str = r#"
 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Listing archive: .work\v3\rar_binary_data.rar

--
Path = .work\v3\rar_binary_data.rar
Type = Rar
Physical Size = 1081705
Solid = -
Blocks = 2
Multivolume = -
Volumes = 1

----------
Path = random_data.bin
Folder = -
Size = 1048576
Packed Size = 1051284
Modified = 2011-08-07 18:48:27.0000000
Created = 2011-08-07 18:48:27.0000000
Accessed = 2011-08-07 18:48:36.0000000
Attributes =  -rw-r--r--
Encrypted = -
Solid = -
Commented = -
Split Before = -
Split After = -
CRC = B5C45CBE
Host OS = Unix
Method = m5:21
Version = 29
Volume Index = 

"#;

    #[test]
    fn parses_real_rar4_output() {
        let parsed = listing(RAR4_2606).unwrap();
        assert!(!parsed.solid);
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].size, 1_048_576);
        assert_eq!(parsed.entries[0].crc, Some(0xB5C4_5CBE));
        let checked = validate_listing(parsed, Path::new("old.rar"), &no_password()).unwrap();
        assert_eq!(checked.entries[0].entry.name, "random_data.bin");
        assert_eq!(checked.entries[0].entry.method, "m5:21");
    }

    #[test]
    fn empty_values_mean_absent_and_keep_crc_strict_when_present() {
        // 空 CRC / 空 Packed Size / 空 Method 都是"未记录"
        let text = with_entries("Path = a\nSize = 7\nPacked Size = \nCRC = \nMethod = \n");
        let parsed_checked = checked(&text).unwrap();
        assert_eq!(parsed_checked.entries[0].crc, None);
        assert_eq!(expected_crc(&parsed_checked.entries[0]), None);
        assert_eq!(parsed_checked.entries[0].entry.size, 7);
        assert_eq!(parsed_checked.entries[0].entry.compressed_size, 0);

        // 空值也可能没有尾随空格：`CRC =`
        let bare = with_entries("Path = b\nSize = 0\nCRC =\nPacked Size =\n");
        let bare_checked = checked(&bare).unwrap();
        assert_eq!(bare_checked.entries[0].crc, None);

        // 零字节条目即使没有 CRC 也按 CRC32(空) = 0 校验
        let zero = with_entries("Path = c\nSize = 0\nCRC = \n");
        let zero_checked = checked(&zero).unwrap();
        assert_eq!(expected_crc(&zero_checked.entries[0]), Some(0));

        // 一旦有值，CRC 仍然必须恰好 8 位十六进制
        for bad in ["0000000", "000000000", "GGGGGGGG"] {
            let text = with_entries(&format!("Path = d\nSize = 1\nCRC = {bad}\n"));
            assert!(listing(&text).is_err(), "应拒绝 CRC = {bad}");
        }
    }

    #[test]
    fn rejects_links_streams_splits_and_volumes_but_allows_empty_flags() {
        let symlink = with_entries(
            "Path = l\nSize = 0\nSymbolic Link = ../target\nHard Link = \nCopy Link = \n",
        );
        assert!(checked(&symlink).is_err());

        let hardlink = with_entries("Path = h\nSize = 0\nHard Link = real/file\n");
        assert!(checked(&hardlink).is_err());

        let stream = with_entries("Path = s\nSize = 1\nAlternate Stream = +\n");
        assert!(checked(&stream).is_err());

        let split = with_entries("Path = sp\nSize = 1\nSplit Before = +\n");
        assert!(checked(&split).is_err());

        let volume = with_entries("Path = v\nSize = 1\nVolume Index = 2\n");
        assert!(checked(&volume).is_err());

        // `-`、0 和空值都不是危险标记
        let benign = with_entries(
            "Path = ok\nSize = 1\nCRC = 00000000\nSolid = -\nAlternate Stream = -\n\
             Split Before = -\nSplit After = -\nVolume Index = 0\nChecksum = \nNT Security = \n",
        );
        let checked = checked(&benign).unwrap();
        assert_eq!(checked.entries.len(), 1);
    }

    #[test]
    fn rejects_multivolume_headers() {
        let multivolume = HEADER.replace("Blocks = 1", "Multivolume = +\nVolumes = 3\nBlocks = 1");
        assert!(listing(&multivolume).is_err());

        let volumes = HEADER.replace("Blocks = 1", "Volumes = 2\nBlocks = 1");
        assert!(listing(&volumes).is_err());

        // 单卷头（Multivolume = -、Volumes = 1）必须正常通过
        let single = HEADER
            .replace("Type = 7z", "Type = Rar\nMultivolume = -\nVolumes = 1")
            .replace("Solid = +", "Solid = -");
        assert!(!listing(&single).unwrap().solid);
    }

    #[test]
    fn extract_command_selects_one_literal_backslash_path() {
        let engine = Engine {
            dir: PathBuf::from("C:\\app"),
            exe: PathBuf::from("C:\\app\\7z.exe"),
        };
        // 原始路径按 -slt 打印的形态（反斜杠）原样传给 -r- -spd
        let raw = r".work\项目资料\src\main.rs";
        let command = extract_command(&engine, Path::new("D:\\data\\demo.7z"), Some(raw));
        assert_eq!(
            command.get_program(),
            std::ffi::OsStr::new("C:\\app\\7z.exe")
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert!(args.contains(&"-so".to_string()));
        assert!(args.contains(&"-bb0".to_string()));
        // 密码永远不上命令行：既没有 `-p`，也没有任何其他 `-p…` 开关
        assert!(
            !args.iter().any(|arg| arg == "-p" || arg.starts_with("-p")),
            "命令行不得出现密码开关: {args:?}"
        );
        // 不递归 + 关闭通配符，且参数解析在 `--` 处结束
        assert_eq!(args.iter().filter(|arg| arg.as_str() == "-r-").count(), 1);
        assert_eq!(args.iter().filter(|arg| arg.as_str() == "-spd").count(), 1);

        let end = args
            .iter()
            .position(|arg| arg.as_str() == "--")
            .expect("缺少 -- 分隔符");
        assert_eq!(end, args.len() - 3, "`--` 之后只能有压缩包和一个条目名");
        assert_eq!(args[end + 1], "D:\\data\\demo.7z");
        assert_eq!(args[end + 2], raw);

        // 整包流式提取不带任何条目名
        let whole = extract_command(&engine, Path::new("D:\\data\\demo.7z"), None);
        let args: Vec<String> = whole
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let end = args.iter().position(|arg| arg.as_str() == "--").unwrap();
        assert_eq!(end, args.len() - 2);

        // `l` / `t` 等所有模式的公共开关里同样没有密码
        for mode in ["l", "t"] {
            let command = engine.command(mode);
            let args: Vec<String> = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert!(
                !args.iter().any(|arg| arg == "-p" || arg.starts_with("-p")),
                "7z {mode} 命令行不得出现密码开关: {args:?}"
            );
        }
    }

    // ---- 密码：只走 stdin，且缺密码/错密错误必须含“密码” ----

    #[test]
    fn secret_frames_password_as_one_utf8_line_and_never_leaks_it() {
        // 无密码：什么都不写（管道随后被关闭，7z 看到 EOF 而不是等待）
        let mut empty = Vec::new();
        no_password().write_to(&mut empty);
        assert!(empty.is_empty());

        // 空字符串等同于“没给密码”，避免 GUI 空输入框让未加密压缩包失败
        let blank = Secret::new(Some("")).unwrap();
        assert!(!blank.provided());
        let mut out = Vec::new();
        blank.write_to(&mut out);
        assert!(out.is_empty());

        // 密码 + 单个换行，UTF-8 原样写入
        let mut out = Vec::new();
        Secret::new(Some("pä ss 密码")).unwrap().write_to(&mut out);
        assert_eq!(out.as_slice(), "pä ss 密码\n".as_bytes());

        // 换行 / NUL 会破坏“一行”约定，必须直接拒绝
        for bad in ["a\nb", "a\rb", "a\0b", "line\n"] {
            let error = Secret::new(Some(bad)).unwrap_err().to_string();
            assert!(error.contains("密码"), "错误缺少“密码”: {error}");
        }

        // Debug 输出也必须隐藏密码
        let shown = format!("{:?}", Secret::new(Some("topsecret")).unwrap());
        assert!(!shown.contains("topsecret"), "Debug 泄露密码: {shown}");
        assert!(shown.contains("已隐藏"));
    }

    #[test]
    fn password_errors_always_mention_password() {
        let archive = Path::new("x.7z");
        let missing = password_failure(archive, &no_password(), "Wrong password?").to_string();
        assert!(missing.contains("密码"), "缺少“密码”: {missing}");

        let secret = Secret::new(Some("bad-pass")).unwrap();
        let wrong = password_failure(archive, &secret, "Wrong password?").to_string();
        assert!(wrong.contains("密码"), "缺少“密码”: {wrong}");
        assert!(!wrong.contains("bad-pass"), "错误泄露密码: {wrong}");

        assert!(mentions_password(
            "Cannot open encrypted archive. Wrong password?"
        ));
        assert!(mentions_password("请输入密码"));
        assert!(!mentions_password("CRC Failed : a.txt"));
    }

    // ---- 加密文件头：7z 把密码提示写进 stdout，且只以 Break signaled 退出 ----

    /// 实测 `.work/v5/samples/secure.7z`（加密文件头、未提供密码）时
    /// `7z l -slt` 的 stdout：只有横幅和密码提示，没有任何 header、`Blocks`
    /// 字段或 `----------` 分隔线，提示行末尾没有换行。
    const SEVEN_2606_PROMPT_NO_PASSWORD: &str = r#" 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Scanning the drive for archives:
1 file, 202 bytes (1 KiB)

Enter password (will not be echoed):"#;

    #[test]
    fn recognises_the_engine_password_prompt_by_its_shape_only() {
        assert!(password_prompt("Enter password (will not be echoed):"));
        assert!(password_prompt("  Enter Password (will not be echoed):  "));
        assert!(password_prompt("请输入密码："));

        // 提示行必须以冒号结尾，否则可能只是一个普通横幅/路径
        assert!(!password_prompt("Enter password (will not be echoed)"));
        assert!(!password_prompt("Scanning the drive for archives:"));
        assert!(!password_prompt(
            "Listing archive: C:\\tmp\\enter password.7z"
        ));
    }

    #[test]
    fn a_prompt_with_no_header_and_no_blocks_is_a_password_error() {
        // 回归：整条输出只有提示行时，旧代码报“缺少文件分隔线且没有 Blocks
        // 字段”，GUI 因此不知道缺的是密码。
        let error = listing(SEVEN_2606_PROMPT_NO_PASSWORD)
            .unwrap_err()
            .to_string();
        assert!(error.contains("密码"), "错误缺少“密码”: {error}");
        assert!(
            error.contains("缺少文件分隔线"),
            "应说明列表不完整: {error}"
        );
    }

    #[test]
    fn a_prompt_after_a_partial_header_is_a_password_error_not_an_ambiguous_line() {
        let text = "--\nPath = C:\\x.7z\nType = 7z\nEnter password (will not be echoed):\n";
        let error = listing(text).unwrap_err().to_string();
        assert!(error.contains("密码"), "错误缺少“密码”: {error}");
        assert!(
            !error.contains("格式有歧义"),
            "密码提示不应被当成畸形字段: {error}"
        );
    }

    #[test]
    fn a_listing_without_separator_or_blocks_always_names_a_password() {
        // 没有提示行但既缺分隔线又缺 Blocks：这是加密文件头被截断后的状态，
        // 错误同样必须含“密码”，否则 GUI 无法提示。
        let text = "--\nPath = C:\\x.7z\nType = 7z\nPhysical Size = 32\n";
        let error = listing(text).unwrap_err().to_string();
        assert!(error.contains("密码"), "错误缺少“密码”: {error}");

        // 有 Blocks 说明 header 已读到，这是真正的截断，不能伪装成密码问题。
        let truncated = "--\nPath = C:\\x.7z\nType = 7z\nBlocks = 1\n";
        let error = listing(truncated).unwrap_err().to_string();
        assert!(error.contains("缺少文件分隔线"), "{error}");
        assert!(!error.contains("密码"), "截断不应误报密码: {error}");
    }

    #[test]
    fn a_header_property_ending_with_a_colon_is_not_taken_for_a_prompt() {
        // 归档名本身形如密码提示时，header 字段仍必须被解析，而不是被当成提示行。
        let text = "--\nPath = C:\\x\\password:\nType = 7z\nBlocks = 0\n";
        let parsed = listing(text).unwrap();
        assert!(parsed.entries.is_empty());
        assert!(!parsed.solid);
    }

    #[test]
    fn a_break_signaled_run_without_password_is_a_password_error() {
        // 实测：无密码时 7z 只以 `Break signaled`（退出码 2）结束，诊断里没有
        // 任何 password 字样。
        let diagnostic = "ERROR: Break signaled";
        assert!(!mentions_password(diagnostic));
        assert!(password_break(diagnostic));
        assert!(password_signal(diagnostic, &no_password()));

        let failure =
            password_failure(Path::new("secure.7z"), &no_password(), diagnostic).to_string();
        assert!(failure.contains("密码"), "错误缺少“密码”: {failure}");

        // 已经提供密码时该信号不再算密码问题：真正成功的那次不能被误报。
        let secret = Secret::new(Some("secret")).unwrap();
        assert!(!password_signal(diagnostic, &secret));
        // 与密码无关的诊断也不会被改写成密码错误。
        assert!(!password_signal(
            "ERROR: CRC Failed : a.txt",
            &no_password()
        ));
    }

    #[test]
    fn password_errors_keep_the_word_password_in_the_outermost_message() {
        // anyhow 的 Display 只打印最外层 context，GUI 看到的正是这一行。
        let data_error = anyhow::anyhow!("读取条目 \"a\" 的数据失败");
        let outer = password_failure_with(
            &data_error,
            Path::new("x.7z"),
            &no_password(),
            "Wrong password?",
        );
        let shown = outer.to_string();
        assert!(shown.contains("密码"), "最外层缺少“密码”: {shown}");
        assert!(shown.contains("读取条目"), "应保留原始失败原因: {shown}");

        let secret = Secret::new(Some("bad-pass")).unwrap();
        let wrong =
            password_failure_with(&data_error, Path::new("x.7z"), &secret, "Wrong password?")
                .to_string();
        assert!(wrong.contains("密码"), "最外层缺少“密码”: {wrong}");
        assert!(!wrong.contains("bad-pass"), "错误泄露密码: {wrong}");
    }

    #[test]
    fn contextual_keeps_a_password_error_in_the_outermost_message() {
        // 逐项提取/流式读取失败时会补一层上下文；密码错误不能被这层盖掉。
        let password = password_failure(Path::new("x.7z"), &no_password(), "Break signaled");
        let wrapped = contextual(password, "逐项提取条目失败".to_string()).to_string();
        assert!(wrapped.contains("密码"), "最外层缺少“密码”: {wrapped}");
        assert!(wrapped.contains("逐项提取条目失败"), "{wrapped}");

        // 与密码无关的错误仍保持原来的“上下文 + 原因链”形态。
        let plain = anyhow::anyhow!("CRC32 不匹配");
        let wrapped = contextual(plain, "整包解压失败".to_string());
        assert_eq!(wrapped.to_string(), "整包解压失败");
        assert!(
            format!("{wrapped:#}").contains("CRC32 不匹配"),
            "原因链丢失: {wrapped:#}"
        );
    }

    // ---- TAR / CAB / ISO / UDF ----

    /// `.work/v4/formats/tar.txt`：`7z l -slt hello.tar` 的真实片段。TAR 条目
    /// 用 `Mode` 而不是 `Attributes`，并带 `User ID` / `Group ID` /
    /// `Device Major` / `Device Minor` / `Characteristics` 等字段。
    const TAR_2606: &str = r#"--
Path = hello.tar
Type = tar
Physical Size = 2048
Headers Size = 1536
Code Page = UTF-8
Characteristics = GNU ASCII

----------
Path = hello.txt
Folder = -
Size = 15
Packed Size = 512
Modified = 2026-12-20 02:04:57
Created = 
Accessed = 
Mode = -rwxrwxrwx
User = 
Group = 
User ID = 0
Group ID = 0
Symbolic Link = 
Hard Link = 
Characteristics = 0 GNU ASCII
Comment = 
Device Major = 
Device Minor = 

"#;

    /// TAR 头前缀，便于按条目拼装测试数据。
    const TAR_HEADER: &str = "--\nPath = a.tar\nType = tar\nPhysical Size = 2048\nHeaders Size = 512\nCode Page = UTF-8\nCharacteristics = GNU ASCII\n\n----------\n";

    #[test]
    fn parses_real_tar_2606_output() {
        let parsed = listing(TAR_2606).unwrap();
        assert!(!parsed.solid);
        assert!(!parsed.header_encrypted);
        assert_eq!(parsed.entries.len(), 1);

        let entry = &parsed.entries[0];
        assert_eq!(entry.listed_path, "hello.txt");
        assert_eq!(entry.size, 15);
        assert_eq!(entry.packed_size, 512);
        assert!(!entry.is_dir);
        assert!(!entry.encrypted);
        assert!(entry.link.is_none());
        assert!(!entry.reparse);
        assert!(entry.device.is_none());

        let checked = validate_listing(parsed, Path::new("hello.tar"), &no_password()).unwrap();
        assert_eq!(checked.entries[0].entry.name, "hello.txt");
        assert_eq!(checked.entries[0].entry.size, 15);
        assert_eq!(checked.entries[0].entry.compressed_size, 512);
        assert!(checked.dirs.is_empty());
    }

    #[test]
    fn tar_directory_mode_is_a_directory_and_devices_are_refused() {
        // drwxr-xr-x：Mode 已足以判定目录，`Folder = +` 也一致
        let dir = format!(
            "{TAR_HEADER}Path = sub\nFolder = +\nSize = 0\nMode = drwxr-xr-x\nUser ID = 0\nGroup ID = 0\nDevice Major = \nDevice Minor = \n\n"
        );
        let checked =
            validate_listing(listing(&dir).unwrap(), Path::new("a.tar"), &no_password()).unwrap();
        assert!(checked.entries[0].entry.is_dir);
        assert_eq!(checked.dirs, vec![PathBuf::from("sub")]);

        // 只有 Mode 说明是目录（没有 Folder 字段）
        let mode_only = format!("{TAR_HEADER}Path = d2\nSize = 0\nMode = drwxr-xr-x\n\n");
        let checked = validate_listing(
            listing(&mode_only).unwrap(),
            Path::new("a.tar"),
            &no_password(),
        )
        .unwrap();
        assert!(checked.entries[0].entry.is_dir);

        // 各类设备/管道/套接字：Mode 与 Device Major/Minor 都必须拒绝
        for (mode, major, minor) in [
            ("crw-rw-rw-", "1", "3"),
            ("brw-rw----", "8", "0"),
            ("prw-r--r--", "", ""),
            ("srwxrwxrwx", "", ""),
        ] {
            let text = format!(
                "{TAR_HEADER}Path = dev\nFolder = -\nSize = 0\nMode = {mode}\nDevice Major = {major}\nDevice Minor = {minor}\n\n"
            );
            let error =
                validate_listing(listing(&text).unwrap(), Path::new("a.tar"), &no_password())
                    .unwrap_err()
                    .to_string();
            assert!(error.contains("设备"), "应拒绝设备节点 {mode}: {error}");
        }

        // 普通 Mode 却声明了设备号：同样拒绝（防止只靠 Mode 判定）
        let sneaky = format!(
            "{TAR_HEADER}Path = sneaky\nFolder = -\nSize = 0\nMode = -rw-r--r--\nDevice Major = 1\n\n"
        );
        let error = validate_listing(
            listing(&sneaky).unwrap(),
            Path::new("a.tar"),
            &no_password(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("设备"), "应拒绝设备号: {error}");

        // `Device Major = 0` / 空值只是“未记录”，普通文件照常通过
        let benign = format!(
            "{TAR_HEADER}Path = ok\nFolder = -\nSize = 1\nCRC = 00000000\nMode = -rw-r--r--\nDevice Major = 0\nDevice Minor = \n\n"
        );
        let checked = validate_listing(
            listing(&benign).unwrap(),
            Path::new("a.tar"),
            &no_password(),
        )
        .unwrap();
        assert_eq!(checked.entries[0].entry.name, "ok");
    }

    #[test]
    fn tar_links_and_traversal_are_refused() {
        let symlink = format!(
            "{TAR_HEADER}Path = link\nFolder = -\nSize = 0\nMode = lrwxrwxrwx\nSymbolic Link = ../../outside\n\n"
        );
        assert!(
            validate_listing(
                listing(&symlink).unwrap(),
                Path::new("a.tar"),
                &no_password()
            )
            .is_err()
        );

        let hardlink = format!(
            "{TAR_HEADER}Path = hard\nFolder = -\nSize = 0\nMode = -rw-r--r--\nHard Link = etc/passwd\n\n"
        );
        assert!(
            validate_listing(
                listing(&hardlink).unwrap(),
                Path::new("a.tar"),
                &no_password()
            )
            .is_err()
        );

        for bad in ["../evil", "a/../../evil", "dir/../x"] {
            let text =
                format!("{TAR_HEADER}Path = {bad}\nFolder = -\nSize = 1\nMode = -rw-r--r--\n\n");
            assert!(
                validate_listing(listing(&text).unwrap(), Path::new("a.tar"), &no_password())
                    .is_err(),
                "应拒绝路径穿越 {bad}"
            );
        }
    }

    #[test]
    fn accepts_tar_cab_iso_udf_and_split_zip_types() {
        for (name, archive_type) in [
            ("a.tar", "tar"),
            ("a.cab", "Cab"),
            ("a.iso", "Iso"),
            ("a.udf", "Udf"),
            ("a.zip", "Zip"),
            ("a.lzh", "Lzh"),
        ] {
            let text = format!(
                "--\nPath = {name}\nType = {archive_type}\nPhysical Size = 2048\n\n----------\nPath = dir\\a.txt\nFolder = -\nSize = 1\nCRC = 00000000\n\n"
            );
            let checked =
                validate_listing(listing(&text).unwrap(), Path::new(name), &no_password()).unwrap();
            assert_eq!(checked.entries[0].entry.name, "dir/a.txt");
            assert_eq!(checked.dirs, vec![PathBuf::from("dir")]);
        }
    }

    /// 照着 7-Zip 26.06 对 `-lh0-` 归档的 `l -slt` 实际输出写成：LZH 条目带
    /// `Host OS = MS-DOS` 和 `Method = -lh0-`，目录没有 `Method`。
    #[test]
    fn lzh_listing_keeps_the_method_and_host_os_fields() {
        let text = "--\nPath = C:\\a.lzh\nType = Lzh\nPhysical Size = 61\nMethod = -lh0-\n\
                    \n----------\nPath = a.txt\nSize = 5\nPacked Size = 5\nHost OS = MS-DOS\n\
                    Method = -lh0-\nCRC = 000034D2\n\n";
        let parsed = listing(text).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].method, "-lh0-");

        let checked =
            validate_listing(parsed, Path::new("a.lzh"), &no_password()).expect("LZH 列表应被接受");
        assert_eq!(checked.entries[0].entry.name, "a.txt");
        assert_eq!(checked.entries[0].entry.size, 5);
        assert_eq!(checked.entries[0].entry.method, "-lh0-");
        // LZH 的 CRC 是 16 位 CRC-16，7-Zip 补零成 8 位打印；不能拿它当 CRC32
        // 比对，否则每个 LZH 条目都会被误报为「校验失败」。
        assert_eq!(checked.entries[0].crc, Some(0x34D2));
        assert_eq!(expected_crc(&checked.entries[0]), None);

        // 同一份列表把类型换成 7z 后，CRC 就是真正的 CRC32，必须参与本地校验。
        let seven = text.replace("Type = Lzh", "Type = 7z");
        let checked_seven =
            validate_listing(listing(&seven).unwrap(), Path::new("a.7z"), &no_password()).unwrap();
        assert_eq!(expected_crc(&checked_seven.entries[0]), Some(0x34D2));
    }

    /// 头部 `ERRORS:` 块：带原因拒绝，绝不把上半截列表当成完整归档。
    #[test]
    fn header_error_block_is_rejected_with_its_reason() {
        let text = "--\nPath = C:\\t.lzh\nType = Lzh\nERRORS:\nUnexpected end of archive\n\
                    Physical Size = 51\n\n----------\nPath = a.txt\nSize = 5\nCRC = 000034D2\n\n";
        let error = listing(text).unwrap_err().to_string();
        assert!(error.contains("ERRORS"), "错误缺少标记: {error}");
        assert!(
            error.contains("Unexpected end of archive"),
            "错误缺少原因: {error}"
        );
        assert!(!error.contains("格式有歧义"), "不应报解析歧义: {error}");
    }

    /// 头部 `WARNINGS:` 块（例如归档末尾多出字节）只是提示：7z 仍正常列出，
    /// 这里也必须照常返回条目，不能拒绝。
    #[test]
    fn header_warning_block_keeps_the_listing() {
        let text = "--\nPath = C:\\t.7z\nType = 7z\nWARNINGS:\nThere are data after the end of archive\n\
                    Physical Size = 173\nTail Size = 8\nSolid = -\nBlocks = 1\n\n----------\n\
                    Path = a.txt\nSize = 5\nCRC = 000034D2\nMethod = LZMA2:6k\n\n\
                    \nWarnings: 1\n";
        let parsed = listing(text).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].size, 5);
    }

    #[test]
    fn engine_unsupported_engine_method_recovers_the_method_from_the_listing() {
        let text = "--\nPath = C:\\a.lzh\nType = Lzh\nPhysical Size = 58\n\n----------\n\
                    Path = hello.txt\nSize = 5\nMethod = -lz5-\nCRC = 000034D2\n\n";
        let checked = checked(text).expect("列表应被接受");
        assert_eq!(checked.entries[0].entry.method, "-lz5-");

        let detail = "ERROR: Unsupported Method : hello.txt";
        let error = unsupported_engine_method(detail, &checked.entries).expect("必须命中");
        let message = format!("{error:#}");
        assert!(message.contains("hello.txt"), "缺少条目名: {message}");
        assert!(message.contains("-lz5-"), "缺少方法串: {message}");

        // 诊断里没有条目名时仍然明确说明是方法问题，并用回退文案。
        let unnamed = unsupported_engine_method("ERROR: Unsupported Method", &checked.entries)
            .expect("仍应命中");
        assert!(format!("{unnamed:#}").contains("不支持"));

        // 非方法类诊断不命中。
        assert!(
            unsupported_engine_method("ERROR: CRC Failed : hello.txt", &checked.entries).is_none()
        );
    }

    #[test]
    fn engine_unsupported_lzh_method_names_the_entry_and_method() {
        let error = unsupported_lzh_method("ERROR: Unsupported Method : -lh1-", "a.txt", "-lh1-")
            .expect("Unsupported Method 必须命中");
        let text = format!("{error:#}");
        assert!(text.contains("a.txt"), "错误缺少条目名: {text}");
        assert!(text.contains("-lh1-"), "错误缺少方法: {text}");
        assert!(text.contains("未写出任何数据"), "错误缺少落盘说明: {text}");

        // 方法未声明时也给出明确文字，而不是空字符串。
        let empty = unsupported_lzh_method("unsupported method", "b.txt", "  ").unwrap();
        assert!(format!("{empty:#}").contains("未声明"));

        // CRC、密码、数据错误绝不能被解释成方法问题。
        for other in [
            "ERROR: CRC Failed in a.txt",
            "ERROR: Data Error in encrypted file. Wrong password",
            "ERROR: Data Error : a.txt",
        ] {
            assert!(
                unsupported_lzh_method(other, "a.txt", "-lh5-").is_none(),
                "{other:?} 不应被当作方法问题"
            );
        }
    }

    #[test]
    fn empty_formats_without_blocks_are_listed_without_a_separator() {
        // cab/iso/udf 的头里没有 Blocks，空压缩包不会打印 ----------
        // tar 不在此列：7z 对空 TAR 与"垃圾数据"的输出一模一样，必须按字节
        // 校验结构后再决定，见下面的 `empty_tar_without_blocks_needs_bytes`。
        for archive_type in ["Cab", "Iso", "Udf", "Lzh"] {
            let text = format!("--\nPath = e\nType = {archive_type}\nPhysical Size = 10240\n");
            let parsed = listing(&text).unwrap();
            assert!(parsed.entries.is_empty(), "空 {archive_type} 应无条目");
        }

        // 7z 头声明了 Blocks = 1 却没有分隔线，仍然视为输出被截断
        let truncated = "--\nPath = e.7z\nType = 7z\nBlocks = 1\n";
        assert!(listing(truncated).is_err());

        // 没有 Blocks 的未知类型也不会被当成空压缩包
        let unknown = "--\nPath = e.zip\nType = Zip\n";
        assert!(listing(unknown).is_err());
    }

    #[test]
    fn empty_tar_without_blocks_is_verified_against_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let text_for = |name: &str| {
            format!("--\nPath = {name}\nType = tar\nPhysical Size = 10240\n\n----------\n")
        };

        // 真正的空 TAR：一个全零终止块。7z 打印的和垃圾数据一模一样，
        // 但按字节核对后应当接受。
        let empty = dir.path().join("empty.tar");
        std::fs::write(&empty, vec![0_u8; 1024]).unwrap();
        let text = text_for("empty.tar");
        let parsed = parse_listing(Cursor::new(text.as_bytes()), &empty).unwrap();
        assert!(parsed.entries.is_empty());

        // 全是垃圾字节：同为"空包"输出，必须按结构拒绝，而不是放行。
        let garbage = dir.path().join("garbage.tar");
        std::fs::write(&garbage, vec![b'A'; 4096]).unwrap();
        let text = text_for("garbage.tar");
        let error = parse_listing(Cursor::new(text.as_bytes()), &garbage).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("结构校验失败"), "{message}");
        assert!(message.contains("校验和"), "{message}");
    }

    // ---- RAR 4/5 连续分卷 ----

    /// 写一个只带 RAR 签名的假分卷，仅用于预检（从不交给引擎）。
    fn write_volume(path: &Path, len: usize, signature: &[u8]) {
        let mut bytes = signature.to_vec();
        bytes.resize(len.max(signature.len()), 0);
        fs::write(path, bytes).unwrap();
    }

    /// 拼一份与 `7z l -slt` 形态一致的多卷 RAR5 列表。
    fn rar5_multivolume_listing(
        first: &Path,
        volumes: u64,
        total: u64,
        entries: &[(&str, u64, u64)],
    ) -> String {
        let mut text = format!(
            "--\nPath = {}\nType = Rar5\nPhysical Size = 100\nTotal Physical Size = {total}\n\
             Characteristics = Volume Locator QuickOpen:99\nEncrypted = -\nSolid = -\nBlocks = 2\n\
             Method = v6:512K:m5\nMultivolume = +\nVolume Index = 0\nVolumes = {volumes}\n\n\
             ----------\n",
            first.display()
        );
        for (name, size, volume_index) in entries {
            text.push_str(&format!(
                "Path = {name}\nFolder = -\nSize = {size}\nPacked Size = {size}\n\
                 Attributes =  -rw-r--r--\nAlternate Stream = -\nEncrypted = -\nSolid = -\n\
                 Split Before = -\nSplit After = -\nCRC = 00000000\nHost OS = Unix\n\
                 Method = v6:m5:512K\nCharacteristics = CRC Time:uMn\nSymbolic Link = \n\
                 Volume Index = {volume_index}\nChecksum = \n\n"
            ));
        }
        text
    }

    #[test]
    fn parses_rar_part_file_names() {
        let part = volumes::PartName::parse("Demo.PART01.RAR").unwrap();
        assert_eq!(part.prefix, "demo");
        assert_eq!(part.number, 1);
        assert!(part.suffix.eq_ignore_ascii_case(".rar"));

        assert_eq!(volumes::PartName::parse("x.part12.rar").unwrap().number, 12);
        assert_eq!(volumes::PartName::parse("x.part1").unwrap().number, 1);

        for name in [
            "x.rar",
            "x.part.rar",
            "x.part1.7z",
            "x.part1.rar.bak",
            "x.partx.rar",
        ] {
            assert!(
                volumes::PartName::parse(name).is_none(),
                "{name} 不应被当作分卷"
            );
        }
    }

    #[test]
    fn part_volume_preflight_checks_numbering_signature_and_continuity() {
        let dir = tempfile::tempdir().unwrap();
        let part1 = dir.path().join("demo.part1.rar");
        let part2 = dir.path().join("demo.part2.rar");
        write_volume(&part1, 100, &crate::RAR5_SIGNATURE);
        write_volume(&part2, 50, &crate::RAR5_SIGNATURE);

        let set = volumes::prepare(&part1).unwrap().expect("应有分卷集合");
        assert_eq!(set.count(), 2);
        assert!(set.contains_index(1));
        assert!(!set.contains_index(2));
        assert_eq!(set.actual_total_bytes().unwrap(), 150);
        // 预检句柄在 Windows 上拒绝写/删除共享，改文件前必须显式释放。
        drop(set);

        // 普通单卷文件名不进入分卷路径
        let single = dir.path().join("single.rar");
        write_volume(&single, 10, &crate::RAR4_SIGNATURE);
        assert!(volumes::prepare(&single).unwrap().is_none());

        // 续卷不能单独进入
        let error = volumes::prepare(&part2).unwrap_err().to_string();
        assert!(error.contains("续卷") && error.contains("首卷"), "{error}");

        // 缺卷：1、3 之间缺 2
        let part3 = dir.path().join("demo.part3.rar");
        write_volume(&part3, 10, &crate::RAR5_SIGNATURE);
        fs::remove_file(&part2).unwrap();
        let error = volumes::prepare(&part1).unwrap_err().to_string();
        assert!(error.contains("缺卷"), "{error}");

        // RAR 版本混用
        write_volume(&part2, 10, &crate::RAR4_SIGNATURE);
        let error = volumes::prepare(&part1).unwrap_err().to_string();
        assert!(error.contains("RAR 版本"), "{error}");

        // 非 RAR 内容：即使文件名像分卷也拒绝
        let foreign = tempfile::tempdir().unwrap();
        let bad = foreign.path().join("bad.part01.rar");
        write_volume(&bad, 20, &crate::SEVENZ_SIGNATURE);
        let error = volumes::prepare(&bad).unwrap_err().to_string();
        assert!(error.contains("RAR"), "{error}");
    }

    #[test]
    fn split_zip_preflight_checks_numbering_and_zip_tail() {
        let dir = tempfile::tempdir().unwrap();
        let z01 = dir.path().join("demo.z01");
        let z02 = dir.path().join("demo.z02");
        let zip = dir.path().join("demo.zip");
        fs::write(&z01, vec![1_u8; 100]).unwrap();
        fs::write(&z02, vec![2_u8; 50]).unwrap();
        fs::write(&zip, vec![3_u8; 30]).unwrap();

        // 从 .z01 进入
        let set = volumes::split_zip_set(&z01)
            .unwrap()
            .expect("应识别为分卷集合");
        assert_eq!(set.count(), 3);
        assert_eq!(set.kind(), volumes::VolumeKind::SplitZip);
        assert_eq!(set.actual_total_bytes().unwrap(), 180);
        assert!(set.contains_index(0));
        assert!(set.contains_index(2));
        assert!(!set.contains_index(3));
        drop(set);

        // 从 .zip 进入
        let set = volumes::split_zip_set(&zip)
            .unwrap()
            .expect("应识别为分卷集合");
        assert_eq!(set.count(), 3);
        drop(set);

        // 普通单文件 .zip 不识别
        let single = dir.path().join("single.zip");
        fs::write(&single, vec![0_u8; 10]).unwrap();
        assert!(volumes::split_zip_set(&single).unwrap().is_none());

        // 缺少 .zip 尾卷
        fs::remove_file(&zip).unwrap();
        let error = volumes::split_zip_set(&z01).unwrap_err().to_string();
        assert!(error.contains("zip") && error.contains("尾卷"), "{error}");

        // 编号不连续：缺 .z02
        fs::write(&zip, vec![3_u8; 30]).unwrap();
        fs::remove_file(&z02).unwrap();
        let set = volumes::split_zip_set(&z01)
            .unwrap()
            .expect("应识别为 2 卷集合");
        assert_eq!(set.count(), 2);
        drop(set);

        // 真正缺卷：.z01 + .z03 + .zip
        let z03 = dir.path().join("demo.z03");
        fs::write(&z03, vec![4_u8; 10]).unwrap();
        let error = volumes::split_zip_set(&z01).unwrap_err().to_string();
        assert!(error.contains("不连续"), "{error}");
    }

    #[test]
    fn multivolume_listing_must_match_the_preflighted_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let part1 = dir.path().join("demo.part01.rar");
        let part2 = dir.path().join("demo.part02.rar");
        write_volume(&part1, 100, &crate::RAR5_SIGNATURE);
        write_volume(&part2, 50, &crate::RAR5_SIGNATURE);

        // 合法整套：条目卷号可以落在 [0, 2)
        let set = volumes::prepare(&part1).unwrap().unwrap();
        let text = rar5_multivolume_listing(&part1, 2, 150, &[("a.bin", 4, 0), ("b.bin", 8, 1)]);
        let parsed = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&set)).unwrap();
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[1].volume_index, Some(1));
        let checked = validate_listing_volumes(parsed, &part1, &no_password(), Some(set)).unwrap();
        assert_eq!(checked.entries[1].entry.size, 8);
        assert_eq!(checked.volume_count(), 2);

        // 7z 声明的卷数多于实际 → 缺卷
        let set = volumes::prepare(&part1).unwrap().unwrap();
        let text = rar5_multivolume_listing(&part1, 3, 150, &[("a.bin", 4, 0)]);
        let error = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("缺卷"), "{error}");

        // 声明的总字节与实际不符
        let set = volumes::prepare(&part1).unwrap().unwrap();
        let text = rar5_multivolume_listing(&part1, 2, 151, &[("a.bin", 4, 0)]);
        let error = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Total Physical Size"), "{error}");

        // 条目卷号越界
        let set = volumes::prepare(&part1).unwrap().unwrap();
        let text = rar5_multivolume_listing(&part1, 2, 150, &[("a.bin", 4, 2)]);
        let parsed = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&set)).unwrap();
        let error = validate_listing_volumes(parsed, &part1, &no_password(), Some(set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Volume Index"), "{error}");

        // 条目缺少 Volume Index
        let set = volumes::prepare(&part1).unwrap().unwrap();
        let text = rar5_multivolume_listing(&part1, 2, 150, &[("a.bin", 4, 0)])
            .replace("Volume Index = 0\nChecksum", "Checksum");
        let parsed = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&set)).unwrap();
        let error = validate_listing_volumes(parsed, &part1, &no_password(), Some(set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Volume Index"), "{error}");

        // 目录里有多卷但引擎未声明 Multivolume：拒绝
        let set = volumes::prepare(&part1).unwrap().unwrap();
        let text = rar5_multivolume_listing(&part1, 2, 150, &[("a.bin", 4, 0)])
            .replace("Multivolume = +\n", "");
        let error = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Multivolume"), "{error}");

        // 单卷入口仍然拒绝任何非零卷号（原有安全策略）
        let single = rar5_multivolume_listing(&part1, 2, 150, &[("a.bin", 4, 1)]);
        let parsed = parse_listing_with(Cursor::new(single.as_bytes()), &part1, None).unwrap_err();
        assert!(parsed.to_string().contains("多卷"), "{parsed}");
    }

    // ---- ISO 镜像头的 Comment 块与空目录 ----

    /// `7z l -slt test_read_format_iso_joliet.iso` 的真实片段：`Comment = `
    /// 之后是 `{` 键值块，目录条目的 `Size` / `Packed Size` / `Mode` 均为空。
    const ISO_JOLIET_2606: &str = r#"
 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Scanning the drive for archives:
1 file, 376832 bytes (368 KiB)

Listing archive: test_read_format_iso_joliet.iso

--
Path = test_read_format_iso_joliet.iso
Type = Iso
Physical Size = 376832
Comment = 
{
VolumeSpaceSize: 376832
VolumeSetSize: 1
VolumeSequenceNumber: 1
}
Created = 2009-02-05 04:52:34.00
Modified = 2009-02-05 04:52:34.00

----------
Path = dir
Folder = +
Size = 
Packed Size = 
Modified = 1970-01-02 08:00:01
Mode = 
Symbolic Link = 

Path = hardlink
Folder = -
Size = 6
Packed Size = 6
Modified = 1970-01-03 08:00:02
Mode = 
Symbolic Link = 

Path = long-joliet-file-name.textfile
Folder = -
Size = 6
Packed Size = 6
Modified = 1970-01-03 08:00:02
Mode = 
Symbolic Link = 

Path = symlink
Folder = -
Size = 0
Packed Size = 0
Modified = 1970-01-03 08:00:02
Mode = 
Symbolic Link = 

"#;

    #[test]
    fn parses_the_iso_comment_block_and_empty_directory_size() {
        let parsed = listing(ISO_JOLIET_2606).unwrap();
        assert_eq!(parsed.entries.len(), 4);
        // 空目录的 Size 值为空：按“未记录”处理为 0，而不是格式错误
        assert!(parsed.entries[0].is_dir);
        assert_eq!(parsed.entries[0].size, 0);
        assert_eq!(parsed.entries[0].crc, None);
        assert_eq!(
            parsed.entries[2].listed_path,
            "long-joliet-file-name.textfile"
        );
        assert_eq!(parsed.entries[2].size, 6);
        // `Symbolic Link = ` 为空值：ISO 没有给出目标，按普通空文件处理
        assert!(parsed.entries[3].link.is_none());
        assert_eq!(parsed.entries[3].size, 0);

        let checked = validate_listing(parsed, Path::new("x.iso"), &no_password()).unwrap();
        assert_eq!(checked.entries.len(), 4);
        assert_eq!(checked.entries[0].entry.name, "dir");
        assert!(checked.entries[0].entry.is_dir);
        assert_eq!(checked.dirs, vec![PathBuf::from("dir")]);
        // 目录在公开视图里带一个尾随 `/`，与 ZIP 列表一致
        let names: Vec<String> = public_entries(&checked)
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names[0], "dir/");
    }

    /// `7z l -slt test_read_format_iso.iso` 的真实片段：注释块含
    /// `System` / `Volume` / `Application`，并且镜像里没有条目。
    const ISO_2606: &str = r#"
 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06

Scanning the drive for archives:
1 file, 98304 bytes (96 KiB)

Listing archive: test_read_format_iso.iso

--
Path = test_read_format_iso.iso
Type = Iso
Physical Size = 98304
Comment = 
{
System: FreeBSD
Volume: CDROM
Application: MKISOFS ISO 9660/HFS FILESYSTEM BUILDER & CDRECORD CD-R/DVD CREATOR (C) 1993 E.YOUNGDALE (C) 1997 J.PEARSON/J.SCHILLING
VolumeSpaceSize: 98304
VolumeSetSize: 1
VolumeSequenceNumber: 1
}
Created = 2005-11-08 15:24:57.00
Modified = 2005-11-08 15:24:57.00

----------
"#;

    #[test]
    fn accepts_a_real_iso_comment_block_without_entries() {
        let parsed = listing(ISO_2606).unwrap();
        assert!(parsed.entries.is_empty());
    }

    #[test]
    fn iso_comment_block_rejects_injection_and_unknown_keys() {
        let header = "--\nPath = x.iso\nType = Iso\nPhysical Size = 1024\nComment = \n";
        let valid =
            format!("{header}{{\nVolumeSpaceSize: 1024\n}}\nCreated = 2020-01-01 00:00:00\n");
        assert!(listing(&valid).is_ok());

        // 伪造文件分隔线
        let separator = format!("{header}{{\nVolumeSpaceSize: 1024\n----------\n");
        assert!(listing(&separator).is_err());
        // 换行注入伪造文件条目
        let injected = format!("{header}{{\nVolumeSpaceSize: 1024\nPath = evil\n}}\n----------\n");
        assert!(listing(&injected).is_err());
        // 未知键
        let unknown = format!("{header}{{\nEvil: 1024\n}}\n----------\n");
        assert!(listing(&unknown).is_err());
        // 未闭合
        let unclosed = format!("{header}{{\nVolumeSpaceSize: 1024\n");
        assert!(listing(&unclosed).is_err());
        // 空块本身不含可注入内容，允许；块内空行则拒绝
        let empty = format!("{header}{{\n}}\n----------\n");
        assert!(listing(&empty).is_ok());
        // 块内空行
        let blank = format!("{header}{{\nVolumeSpaceSize: 1024\n\n}}\n----------\n");
        assert!(listing(&blank).is_err());
        // 只有镜像头允许大括号块
        let not_iso =
            "--\nPath = x.7z\nType = 7z\nBlocks = 1\nComment = \n{\nSystem: x\n}\n----------\n";
        assert!(listing(not_iso).is_err());
        // 块闭合后伪造 header 字段（重复 Path）也会被拒绝
        let forged = format!("{header}{{\nSystem: x\n}}\nPath = other.iso\n----------\n");
        assert!(listing(&forged).is_err());
    }

    // ---- NEWZIP_V6_FIXTURES 真实样例（#[ignore]，需显式运行） ----

    fn fixtures() -> Option<PathBuf> {
        std::env::var_os("NEWZIP_V6_FIXTURES").map(PathBuf::from)
    }

    /// 把一组连续分卷复制到临时目录（可跳过一卷），返回临时目录里的首卷。
    fn copy_part_set(
        source: &Path,
        stem: &str,
        width: usize,
        count: u64,
        skip: u64,
        target: &Path,
    ) -> PathBuf {
        fs::create_dir_all(target).unwrap();
        for number in 1..=count {
            if number == skip {
                continue;
            }
            let name = format!("{stem}.part{number:0width$}.rar");
            let from = source.join(&name);
            assert!(from.is_file(), "缺少样例分卷 {}", from.display());
            fs::copy(&from, target.join(&name)).unwrap();
        }
        target.join(format!("{stem}.part{:0width$}.rar", 1))
    }

    #[test]
    #[ignore = "需要 NEWZIP_V6_FIXTURES 指向 .work/v6/fx 真实样例目录"]
    fn real_rar4_part_set_lists_tests_extracts_streams_and_selects() {
        let Some(dir) = fixtures() else {
            eprintln!("跳过：未设置 NEWZIP_V6_FIXTURES");
            return;
        };
        let archive = dir.join("test_rar_multivolume_single_file.part1.rar");
        assert!(archive.is_file(), "缺少样例 {}", archive.display());
        let original_len = fs::metadata(&archive).unwrap().len();

        let entries = crate::list(&archive).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "LibarchiveAddingTest.html");
        assert_eq!(entries[0].size, 20111);
        assert!(!entries[0].is_dir);

        crate::test(&archive).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("all");
        crate::extract(&archive, &dest, 1).unwrap();
        let extracted = fs::read(dest.join("LibarchiveAddingTest.html")).unwrap();
        assert_eq!(extracted.len(), 20111);

        let streamed = crate::read_entry(&archive, 0, None, 1 << 20).unwrap();
        assert_eq!(streamed, extracted);

        let selected_dest = temp.path().join("selected");
        crate::extract_selected(&archive, &entries, &[0], &selected_dest, None).unwrap();
        assert_eq!(
            fs::read(selected_dest.join("LibarchiveAddingTest.html")).unwrap(),
            extracted
        );

        // 续卷单独打开：中文提示，不能进入引擎
        let part2 = dir.join("test_rar_multivolume_single_file.part2.rar");
        assert!(part2.is_file(), "缺少样例 {}", part2.display());
        let error = crate::list(&part2).unwrap_err().to_string();
        assert!(error.contains("续卷"), "{error}");

        // 缺卷：临时副本去掉中间一卷，预检必须直接拒绝
        let broken = temp.path().join("broken");
        let broken_first =
            copy_part_set(&dir, "test_rar_multivolume_single_file", 1, 3, 2, &broken);
        let error = crate::list(&broken_first).unwrap_err().to_string();
        assert!(error.contains("缺卷"), "{error}");

        assert_eq!(fs::metadata(&archive).unwrap().len(), original_len);
    }

    #[test]
    #[ignore = "需要 NEWZIP_V6_FIXTURES 指向 .work/v6/fx 真实样例目录"]
    fn real_rar5_part_set_lists_tests_extracts_streams_and_selects() {
        let Some(dir) = fixtures() else {
            eprintln!("跳过：未设置 NEWZIP_V6_FIXTURES");
            return;
        };
        let archive = dir.join("test_read_format_rar5_multiarchive.part01.rar");
        assert!(archive.is_file(), "缺少样例 {}", archive.display());
        let original_len = fs::metadata(&archive).unwrap().len();

        let entries = crate::list(&archive).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].name,
            "home/antek/temp/build/unrar5/libarchive/bin/bsdcat_test"
        );
        assert_eq!(entries[0].size, 144608);
        assert_eq!(
            entries[1].name,
            "home/antek/temp/build/unrar5/libarchive/bin/bsdtar_test"
        );
        assert_eq!(entries[1].size, 365672);

        crate::test(&archive).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("all");
        crate::extract(&archive, &dest, 1).unwrap();
        let root = dest.join("home/antek/temp/build/unrar5/libarchive/bin");
        let extracted = fs::read(root.join("bsdtar_test")).unwrap();
        assert_eq!(extracted.len(), 365672);

        let streamed = crate::read_entry(&archive, 1, None, 1 << 20).unwrap();
        assert_eq!(streamed, extracted);

        let selected_dest = temp.path().join("selected");
        crate::extract_selected(&archive, &entries, &[1], &selected_dest, None).unwrap();
        assert_eq!(
            fs::read(selected_dest.join("home/antek/temp/build/unrar5/libarchive/bin/bsdtar_test"))
                .unwrap(),
            extracted
        );

        // 续卷单独打开
        let part2 = dir.join("test_read_format_rar5_multiarchive.part02.rar");
        assert!(part2.is_file(), "缺少样例 {}", part2.display());
        let error = crate::list(&part2).unwrap_err().to_string();
        assert!(error.contains("续卷"), "{error}");

        // 缺卷（共 8 卷，临时副本去掉第 3 卷）
        let broken = temp.path().join("broken");
        let broken_first =
            copy_part_set(&dir, "test_read_format_rar5_multiarchive", 2, 8, 3, &broken);
        let error = crate::list(&broken_first).unwrap_err().to_string();
        assert!(error.contains("缺卷"), "{error}");

        assert_eq!(fs::metadata(&archive).unwrap().len(), original_len);
    }

    #[test]
    #[ignore = "需要 NEWZIP_V6_FIXTURES 指向 .work/v6/fx 真实样例目录"]
    fn real_iso_comment_block_lists_tests_extracts_and_streams() {
        let Some(dir) = fixtures() else {
            eprintln!("跳过：未设置 NEWZIP_V6_FIXTURES");
            return;
        };
        let archive = dir.join("test_read_format_iso_joliet.iso");
        assert!(archive.is_file(), "缺少样例 {}", archive.display());
        let entries = crate::list(&archive).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "dir/",
                "hardlink",
                "long-joliet-file-name.textfile",
                "symlink"
            ]
        );
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].size, 0);
        assert_eq!(entries[2].size, 6);

        crate::test(&archive).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("all");
        crate::extract(&archive, &dest, 1).unwrap();
        assert!(dest.join("dir").is_dir());
        let streamed = crate::read_entry(&archive, 2, None, 1 << 20).unwrap();
        assert_eq!(streamed.len(), 6);
        assert_eq!(
            fs::read(dest.join("long-joliet-file-name.textfile")).unwrap(),
            streamed
        );

        let selected_dest = temp.path().join("selected");
        crate::extract_selected(&archive, &entries, &[0, 2], &selected_dest, None).unwrap();
        assert!(selected_dest.join("dir").is_dir());
        assert_eq!(
            fs::read(selected_dest.join("long-joliet-file-name.textfile")).unwrap(),
            streamed
        );

        // 不带注释字段的普通 ISO 也必须可列出/校验
        let plain = dir.join("test_read_format_iso.iso");
        assert!(plain.is_file(), "缺少样例 {}", plain.display());
        crate::list(&plain).unwrap();
        crate::test(&plain).unwrap();
    }

    #[test]
    #[ignore = "需要 NEWZIP_V6_FIXTURES 指向 .work/v6/fx 真实样例目录"]
    fn real_cab_lists_tests_extracts_and_streams() {
        let Some(dir) = fixtures() else {
            eprintln!("跳过：未设置 NEWZIP_V6_FIXTURES");
            return;
        };
        let archive = dir.join("test_read_format_cab_1.cab");
        assert!(archive.is_file(), "缺少样例 {}", archive.display());
        let entries = crate::list(&archive).unwrap();
        crate::test(&archive).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("all");
        crate::extract(&archive, &dest, 1).unwrap();

        if let Some(index) = entries
            .iter()
            .position(|entry| !entry.is_dir && entry.size > 0)
        {
            let limit = entries[index].size.saturating_add(1);
            let streamed = crate::read_entry(&archive, index, None, limit).unwrap();
            assert_eq!(streamed.len() as u64, entries[index].size);
            assert_eq!(fs::read(dest.join(&entries[index].name)).unwrap(), streamed);
        }
    }
}
