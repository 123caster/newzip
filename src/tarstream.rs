//! 复合压缩流内层 TAR 的读取与结构校验。
//!
//! `.tgz` / `.tbz` / `.tbz2` / `.txz`（以及 `.tar.gz` 这类双后缀）的外层是一个
//! gzip/bzip2/xz 流，内层才是 TAR。本模块把**已解码**的字节按 TAR 逐块读出来：
//! 先核对每个 512 字节头块的标准校验和与大小字段，再按类型把条目交给调用方，
//! 数据区以长度精确的受限读取器交给回调。
//!
//! 为什么不能直接交给 7z：整段字节喂给 `7z l -si -ttar` 时，纯垃圾数据会被当成
//! **空 TAR** 静默接受，坏掉的头校验和会让条目整块消失（7z 26.06 实测），用户
//! 看到的是"空包"而不是"内层损坏"。所以结构校验放在这里，一旦不合法就报出
//! 内层损坏，绝不退化成"把整个负载当单个文件"。
//!
//! 名字、链接、设备节点与重名冲突的判定不在本模块：这里只产出原始条目描述，
//! 由调用方套用与普通 `.tar` 完全相同的规则（`safe_path`、大小写冲突、
//! 文件/目录冲突、符号链接与设备节点拒绝）。
//!
//! 支持的扩展块：GNU 长名字（`L`）、GNU 长链接名（`K`）、PAX 扩展头（`x`）与
//! PAX 全局头（`g`）。PAX 只采用 `path` / `size` / `linkpath` 三个键，其余键必须
//! 在严格白名单内，任何未知键都拒绝，避免被伪造的扩展头改变条目身份。GNU 稀疏
//! 文件（`S`）不在支持范围。
//!
//! 外层压缩流自带整段校验和：外层数据损坏在解码阶段就会失败；因此内层数据区
//! 的逐字节损坏不需要（也无法）在 TAR 层面发现，TAR 只负责结构与边界。

use anyhow::{Context, Result, bail};
use std::io::{self, Read};

/// TAR 头块大小。
pub(crate) const BLOCK: usize = 512;
/// 条目数量上限，与 `seven` 模块的条目上限一致。
const MAX_ENTRIES: u64 = 1_000_000;
/// 头块总数上限（含扩展块），防止伪造归档让循环永远转下去。
const MAX_BLOCKS: u64 = 10_000_000;
/// 条目数据总量上限（512 GiB）。
const MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// GNU 长名字 / PAX 扩展头数据的单块上限。
const MAX_EXTENSION: u64 = 1024 * 1024;
/// PAX 记录条数上限，防止单个扩展头里塞进无限多记录。
const MAX_PAX_RECORDS: u64 = 100_000;

/// 一个 TAR 条目的原始类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// 普通文件（`0`、`\0`、`7` 连续文件）。
    File,
    /// 目录（`5`）。
    Dir,
    /// 硬链接（`1`）或符号链接（`2`）。
    Link,
    /// 字符设备（`3`）或块设备（`4`）。
    Device,
    /// FIFO 管道（`6`）。
    Fifo,
    /// 其它未支持的类型（GNU 稀疏文件 `S` 等）。
    Other(u8),
}

/// 一个条目的头块信息；数据区由 [`walk`] 单独交给回调。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    /// 原始存储名（已合并 ustar `prefix`、GNU 长名字与 PAX `path`）。
    pub name: String,
    /// 数据区字节数（已应用 PAX `size`）。
    pub size: u64,
    /// 条目类型。
    pub kind: Kind,
    /// 链接目标（链接类型时为 `Some`）。
    pub link: Option<String>,
}

/// 一段结构校验通过的 TAR 的统计结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    /// 条目总数（不含 `L`/`K`/`x`/`g` 扩展块与根目录标记）。
    pub entries: u64,
    /// 普通文件条目声明的数据总量。
    pub file_bytes: u64,
    /// 读入的字节总数（含头块、数据区与结尾填充）。
    pub bytes: u64,
}

/// 逐块读取 TAR；每个条目调用一次 `on_entry`，数据区是长度精确的受限读取器。
///
/// 回调不读的数据由本函数读掉并核对长度，因此调用方只挑选需要的条目即可。
/// 任何结构问题（头块校验和不符、大小字段非法、数据区截断、终止块之后出现
/// 非零数据）都返回中文错误，调用方应原样展示并放弃发布任何结果。
pub(crate) fn walk<R: Read>(
    mut reader: R,
    mut on_entry: impl FnMut(&Header, &mut dyn Read) -> Result<()>,
) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut header = [0_u8; BLOCK];
    let mut blocks: u64 = 0;
    let mut pending_name: Option<String> = None;
    let mut pending_link: Option<String> = None;
    let mut pending_size: Option<u64> = None;

    loop {
        match read_block(&mut reader, &mut header)? {
            BlockRead::Eof => break,
            BlockRead::Partial(read) => {
                if blocks == 0 {
                    bail!(
                        "内层不是有效的 TAR：负载只有 {read} 字节，不足以容纳 {BLOCK} 字节的头块"
                    );
                }
                bail!(
                    "内层 TAR 在偏移 {} 处被截断：头块只有 {read} 字节（应为 {BLOCK} 字节）",
                    summary.bytes
                );
            }
            BlockRead::Full => {}
        }
        summary.bytes += BLOCK as u64;
        blocks += 1;
        if blocks > MAX_BLOCKS {
            bail!("内层 TAR 的头块数超过上限 {MAX_BLOCKS}");
        }

        if header.iter().all(|byte| *byte == 0) {
            drain_zeros(&mut reader, &mut summary.bytes)?;
            break;
        }

        let raw_size = header_size(&header).map_err(|error| {
            if blocks == 1 {
                error.context("内层不是有效的 TAR（首个头块校验失败）")
            } else {
                error
            }
        })?;
        let typeflag = header[156];
        let magic = header[257..265].to_vec();

        match typeflag {
            // GNU 长名字块：数据是下一个条目的完整名字。
            b'L' => {
                pending_name = Some(read_extension(
                    &mut reader,
                    raw_size,
                    &mut summary.bytes,
                    "长名字",
                )?);
                continue;
            }
            // GNU 长链接名块：数据是下一个条目的链接目标。
            b'K' => {
                pending_link = Some(read_extension(
                    &mut reader,
                    raw_size,
                    &mut summary.bytes,
                    "长链接名",
                )?);
                continue;
            }
            // PAX 扩展头：数据是一组记录，只采用 path / size / linkpath。
            b'x' => {
                let data =
                    read_extension_bytes(&mut reader, raw_size, &mut summary.bytes, "PAX 头")?;
                let attrs = parse_pax(&data)?;
                if let Some(path) = attrs.path {
                    pending_name = Some(path);
                }
                if let Some(link) = attrs.linkpath {
                    pending_link = Some(link);
                }
                if let Some(size) = attrs.size {
                    pending_size = Some(size);
                }
                continue;
            }
            // PAX 全局头：只校验格式，不改变任何条目。
            b'g' => {
                let data =
                    read_extension_bytes(&mut reader, raw_size, &mut summary.bytes, "PAX 全局头")?;
                let attrs = parse_pax(&data)?;
                if attrs.path.is_some() || attrs.linkpath.is_some() || attrs.size.is_some() {
                    bail!("内层 TAR 的 PAX 全局头声明了逐条目字段（path/size/linkpath），拒绝歧义");
                }
                continue;
            }
            _ => {}
        }

        let name = match pending_name.take() {
            Some(name) => name,
            None => stored_name(&header, &magic)?,
        };
        let link = pending_link.take();
        let size = pending_size.take().unwrap_or(raw_size);
        let kind = classify(typeflag);
        let link_field = if kind == Kind::Link {
            Some(match link {
                Some(target) => target,
                None => field_str(&header[157..257], "链接目标")?,
            })
        } else {
            link
        };
        if kind == Kind::Link && link_field.as_deref().is_some_and(str::is_empty) {
            bail!("内层 TAR 的链接条目没有链接目标，拒绝处理");
        }

        // 根目录标记（`.` 或 `./`）：TAR 里常见，不构成条目。
        if kind == Kind::Dir && is_root_marker(&name) {
            if size != 0 {
                bail!("内层 TAR 的根目录标记声明了 {size} 字节数据，拒绝歧义");
            }
            skip_padding(&mut reader, size, &mut summary.bytes)?;
            continue;
        }
        if name.is_empty() {
            bail!("内层 TAR 含空条目名");
        }

        summary.entries = summary
            .entries
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("内层 TAR 条目数溢出 u64"))?;
        if summary.entries > MAX_ENTRIES {
            bail!("内层 TAR 的条目数超过上限 {MAX_ENTRIES}");
        }
        if kind == Kind::File {
            summary.file_bytes = summary
                .file_bytes
                .checked_add(size)
                .ok_or_else(|| anyhow::anyhow!("内层 TAR 文件总量溢出 u64"))?;
            if summary.file_bytes > MAX_TOTAL_SIZE {
                bail!(
                    "内层 TAR 声明数据量超过 {} GiB 上限，拒绝继续",
                    MAX_TOTAL_SIZE / 1024 / 1024 / 1024
                );
            }
        }

        let header_info = Header {
            name,
            size,
            kind,
            link: link_field,
        };
        {
            let mut bounded = Bounded::new(&mut reader, size);
            on_entry(&header_info, &mut bounded)?;
            let leftover = bounded.leftover();
            if leftover != 0 {
                skip_data(&mut reader, leftover, &mut summary.bytes)?;
            }
        }
        skip_padding(&mut reader, size, &mut summary.bytes)?;
    }

    if summary.bytes == 0 {
        bail!("内层不是有效的 TAR：负载为 0 字节");
    }
    Ok(summary)
}

/// 只校验结构、不保留条目内容的便捷入口（用于 `test`）。
pub(crate) fn validate<R: Read>(reader: R) -> Result<Summary> {
    walk(reader, |_, _| Ok(()))
}

/// 首个头块是否是 TAR 头（或全零终止块）。
///
/// 只用于决定"这个流该怎么打开"（复合后缀的内层是不是 TAR）；真正放行任何
/// 解压数据之前，调用方仍必须走 [`validate`] 或 [`walk`]。
pub(crate) fn looks_like_tar<R: Read>(reader: &mut R) -> Result<bool> {
    let mut block = [0_u8; BLOCK];
    let mut filled = 0;
    while filled < BLOCK {
        match reader.read(&mut block[filled..]) {
            Ok(0) => return Ok(false),
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("读取内层 TAR 头块失败"),
        }
    }
    if block.iter().all(|byte| *byte == 0) {
        return Ok(true);
    }
    Ok(header_size(&block).is_ok())
}

enum BlockRead {
    Eof,
    Partial(usize),
    Full,
}

fn read_block<R: Read>(reader: &mut R, block: &mut [u8; BLOCK]) -> Result<BlockRead> {
    let mut filled = 0;
    while filled < BLOCK {
        match reader.read(&mut block[filled..]) {
            Ok(0) => {
                return Ok(if filled == 0 {
                    BlockRead::Eof
                } else {
                    BlockRead::Partial(filled)
                });
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(BlockRead::Full)
}

/// 读完终止块之后的字节，要求全部为零；非零字节说明归档结构不合法。
fn drain_zeros<R: Read>(reader: &mut R, bytes: &mut u64) -> Result<()> {
    let mut buffer = [0_u8; BLOCK * 4];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => {
                *bytes = bytes
                    .checked_add(read as u64)
                    .ok_or_else(|| anyhow::anyhow!("内层 TAR 输入长度溢出 u64"))?;
                if buffer[..read].iter().any(|byte| *byte != 0) {
                    bail!("内层 TAR 的终止块之后出现非零数据，拒绝继续");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn skip_data<R: Read>(reader: &mut R, size: u64, bytes: &mut u64) -> Result<()> {
    let mut remaining = size;
    let mut buffer = [0_u8; BLOCK * 4];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64))
            .map_err(|_| anyhow::anyhow!("内层 TAR 分块长度溢出"))?;
        match reader.read(&mut buffer[..want]) {
            Ok(0) => bail!("内层 TAR 的条目数据被截断：还缺 {remaining} 字节"),
            Ok(read) => {
                remaining -= read as u64;
                *bytes = bytes
                    .checked_add(read as u64)
                    .ok_or_else(|| anyhow::anyhow!("内层 TAR 输入长度溢出 u64"))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// 数据区之后的 512 对齐填充。
fn skip_padding<R: Read>(reader: &mut R, size: u64, bytes: &mut u64) -> Result<()> {
    let padded = padded_size(size)?;
    skip_data(reader, padded - size, bytes)
}

fn padded_size(size: u64) -> Result<u64> {
    let block = BLOCK as u64;
    size.checked_add(block - 1)
        .map(|value| value / block * block)
        .ok_or_else(|| anyhow::anyhow!("内层 TAR 数据大小溢出 u64"))
}

fn read_extension<R: Read>(
    reader: &mut R,
    size: u64,
    bytes: &mut u64,
    what: &str,
) -> Result<String> {
    let data = read_extension_bytes(reader, size, bytes, what)?;
    let text = data.strip_suffix(b"\0").unwrap_or(&data);
    let text =
        std::str::from_utf8(text).with_context(|| format!("内层 TAR 的{what}不是 UTF-8 编码"))?;
    let text = text.trim_end_matches('\0');
    if text.is_empty() {
        bail!("内层 TAR 的{what}为空");
    }
    if text.chars().any(char::is_control) {
        bail!("内层 TAR 的{what}含控制字符，拒绝歧义");
    }
    Ok(text.to_owned())
}

fn read_extension_bytes<R: Read>(
    reader: &mut R,
    size: u64,
    bytes: &mut u64,
    what: &str,
) -> Result<Vec<u8>> {
    if size > MAX_EXTENSION {
        bail!("内层 TAR 的{what}声明 {size} 字节，超过上限 {MAX_EXTENSION}");
    }
    let length = usize::try_from(size).map_err(|_| anyhow::anyhow!("内层 TAR 的{what}过大"))?;
    let mut data = vec![0_u8; length];
    let mut filled = 0;
    while filled < data.len() {
        match reader.read(&mut data[filled..]) {
            Ok(0) => bail!("内层 TAR 的{what}被截断：还缺 {} 字节", data.len() - filled),
            Ok(read) => {
                filled += read;
                *bytes = bytes
                    .checked_add(read as u64)
                    .ok_or_else(|| anyhow::anyhow!("内层 TAR 输入长度溢出 u64"))?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    skip_padding(reader, size, bytes)?;
    Ok(data)
}

/// 只允许读 `size` 字节的受限视图；回调提前返回后由 [`walk`] 收尾。
struct Bounded<'a, R: Read> {
    reader: &'a mut R,
    remaining: u64,
}

impl<'a, R: Read> Bounded<'a, R> {
    fn new(reader: &'a mut R, size: u64) -> Self {
        Self {
            reader,
            remaining: size,
        }
    }

    fn leftover(&self) -> u64 {
        self.remaining
    }
}

impl<R: Read> Read for Bounded<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.remaining.min(buf.len() as u64))
            .map_err(|_| io::Error::other("TAR 分块长度溢出"))?;
        match self.reader.read(&mut buf[..want]) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "内层 TAR 的条目数据被截断",
            )),
            Ok(read) => {
                self.remaining -= read as u64;
                Ok(read)
            }
            Err(error) => Err(error),
        }
    }
}

/// 头块的存储名：ustar `prefix` + `name`，非 POSIX 变体只用 `name`。
fn stored_name(header: &[u8; BLOCK], magic: &[u8]) -> Result<String> {
    let name = field_str(&header[0..100], "条目名")?;
    if name.is_empty() {
        bail!("内层 TAR 含空条目名");
    }
    let posix = magic == b"ustar\x0000";
    if posix {
        let prefix = field_str(&header[345..500], "前缀")?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

fn field_str(bytes: &[u8], what: &str) -> Result<String> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end])
        .map(str::to_owned)
        .with_context(|| format!("内层 TAR 的{what}不是 UTF-8 编码"))
}

fn is_root_marker(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['/', '\\']);
    trimmed.is_empty() || trimmed == "."
}

fn classify(typeflag: u8) -> Kind {
    match typeflag {
        b'0' | b'\0' | b'7' => Kind::File,
        b'5' => Kind::Dir,
        b'1' | b'2' => Kind::Link,
        b'3' | b'4' => Kind::Device,
        b'6' => Kind::Fifo,
        other => Kind::Other(other),
    }
}

/// 已接受的 PAX 字段；只采用能改变条目身份的 `path` / `size` / `linkpath`。
#[derive(Default)]
struct PaxAttrs {
    path: Option<String>,
    size: Option<u64>,
    linkpath: Option<String>,
}

/// PAX 允许出现的键。其余键一律拒绝，避免扩展头携带本模块未理解的语义。
const PAX_KEYS: &[&str] = &[
    "path",
    "size",
    "linkpath",
    "mtime",
    "atime",
    "ctime",
    "uid",
    "gid",
    "uname",
    "gname",
    "comment",
    "hdrcharset",
    "charset",
    "SCHILY.devmajor",
    "SCHILY.devminor",
    "SCHILY.fflags",
    "SCHILY.xattr",
    "LIBARCHIVE.xattr",
    "GNU.sparse.name",
];

fn parse_pax(data: &[u8]) -> Result<PaxAttrs> {
    let mut attrs = PaxAttrs::default();
    let mut rest = data;
    let mut records: u64 = 0;
    while !rest.is_empty() {
        // 末尾可能只有 NUL 填充。
        if rest.iter().all(|byte| *byte == 0) {
            break;
        }
        records += 1;
        if records > MAX_PAX_RECORDS {
            bail!("内层 TAR 的 PAX 头记录数超过上限 {MAX_PAX_RECORDS}");
        }
        let Some(space) = rest.iter().position(|byte| *byte == b' ') else {
            bail!("内层 TAR 的 PAX 头记录缺少长度分隔符");
        };
        let length: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|text| text.parse().ok())
            .filter(|length: &usize| *length > space + 2 && *length <= rest.len())
            .ok_or_else(|| anyhow::anyhow!("内层 TAR 的 PAX 头记录长度非法"))?;
        let record = &rest[space + 1..length];
        let record = record
            .strip_suffix(b"\n")
            .ok_or_else(|| anyhow::anyhow!("内层 TAR 的 PAX 头记录没有以换行结束"))?;
        let Some(equals) = record.iter().position(|byte| *byte == b'=') else {
            bail!("内层 TAR 的 PAX 头记录缺少 '='");
        };
        let key =
            std::str::from_utf8(&record[..equals]).context("内层 TAR 的 PAX 头键不是 UTF-8")?;
        if !PAX_KEYS.contains(&key) {
            bail!("内层 TAR 的 PAX 头含未支持的键 {key:?}，拒绝歧义");
        }
        let value = &record[equals + 1..];
        match key {
            "path" => {
                let text = std::str::from_utf8(value).context("内层 TAR 的 PAX path 不是 UTF-8")?;
                if text.is_empty() || text.chars().any(char::is_control) {
                    bail!("内层 TAR 的 PAX path 为空或含控制字符");
                }
                attrs.path = Some(text.to_owned());
            }
            "linkpath" => {
                let text =
                    std::str::from_utf8(value).context("内层 TAR 的 PAX linkpath 不是 UTF-8")?;
                if text.is_empty() || text.chars().any(char::is_control) {
                    bail!("内层 TAR 的 PAX linkpath 为空或含控制字符");
                }
                attrs.linkpath = Some(text.to_owned());
            }
            "size" => {
                let text = std::str::from_utf8(value).context("内层 TAR 的 PAX size 不是 UTF-8")?;
                let size: u64 = text
                    .parse()
                    .with_context(|| format!("内层 TAR 的 PAX size 不是有效整数: {text:?}"))?;
                attrs.size = Some(size);
            }
            _ => {}
        }
        rest = &rest[length..];
    }
    Ok(attrs)
}

/// 读取并校验头块的大小字段。
///
/// 先核对标准校验和：校验和字段（148..156）在求和时按空格计，其余字节按原值。
/// 校验和不合法的块一律拒绝，这正是 7z 会静默丢条目的地方。
fn header_size(header: &[u8; BLOCK]) -> Result<u64> {
    let stored = parse_octal(&header[148..156], "校验和")?;
    if stored == 0 {
        bail!("内层 TAR 头块的校验和为 0，拒绝");
    }
    let mut sum: u64 = 0;
    for (index, byte) in header.iter().enumerate() {
        let value = if (148..156).contains(&index) {
            u64::from(b' ')
        } else {
            u64::from(*byte)
        };
        sum = sum
            .checked_add(value)
            .ok_or_else(|| anyhow::anyhow!("内层 TAR 校验和溢出"))?;
    }
    if sum != stored {
        bail!("内层 TAR 头块校验和不匹配（声明 {stored}，实际 {sum}），内层已损坏");
    }
    parse_size(&header[124..136])
}

/// 解析空格/NUL 结尾的八进制数字字段；空字段表示 0。
fn parse_octal(field: &[u8], what: &str) -> Result<u64> {
    let trimmed: Vec<u8> = field
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .filter(|byte| *byte != b' ')
        .collect();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let mut value: u64 = 0;
    for byte in trimmed {
        if !(b'0'..=b'7').contains(&byte) {
            bail!("内层 TAR 的{what}字段不是八进制数字");
        }
        value = value
            .checked_mul(8)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or_else(|| anyhow::anyhow!("内层 TAR 的{what}字段溢出 u64"))?;
    }
    Ok(value)
}

/// 解析大小字段：八进制文本，或 GNU/star 的 base-256（最高位置一）。
fn parse_size(field: &[u8]) -> Result<u64> {
    if field[0] & 0x80 != 0 {
        // base-256：符号位之外全是二进制补码；负值对大小没有意义，拒绝。
        if field[0] & 0x40 != 0 {
            bail!("内层 TAR 的大小字段是负数，拒绝");
        }
        let mut value: u64 = u64::from(field[0] & 0x3f);
        for byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|value| value.checked_add(u64::from(*byte)))
                .ok_or_else(|| anyhow::anyhow!("内层 TAR 的大小字段溢出 u64"))?;
        }
        return Ok(value);
    }
    parse_octal(field, "大小")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个标准头块；`kind` 是类型标志，`size` 是声明数据大小。
    fn header(name: &str, kind: u8, size: u64) -> [u8; BLOCK] {
        let mut block = [0_u8; BLOCK];
        block[..name.len()].copy_from_slice(name.as_bytes());
        block[100..107].copy_from_slice(b"000644 ");
        block[108..115].copy_from_slice(b"000000 ");
        block[116..123].copy_from_slice(b"000000 ");
        let octal = format!("{size:011o}");
        block[124..135].copy_from_slice(octal.as_bytes());
        block[135] = b' ';
        block[136..147].copy_from_slice(b"00000000000");
        block[147] = b' ';
        block[156] = kind;
        block[257..263].copy_from_slice(b"ustar\0");
        block[263..265].copy_from_slice(b"00");
        reseal(&mut block);
        block
    }

    /// 重新计算标准校验和（校验和字段本身按空格计）。
    fn reseal(block: &mut [u8; BLOCK]) {
        block[148..156].fill(b' ');
        let total: u64 = block.iter().map(|byte| u64::from(*byte)).sum();
        let octal = format!("{total:06o}");
        block[148..154].copy_from_slice(octal.as_bytes());
        block[154] = b' ';
        block[155] = 0;
    }

    fn file_block(name: &str, data: &[u8]) -> Vec<u8> {
        let mut out = header(name, b'0', data.len() as u64).to_vec();
        out.extend_from_slice(data);
        let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
        out.extend(std::iter::repeat_n(0_u8, pad));
        out
    }

    fn zeros() -> Vec<u8> {
        vec![0_u8; BLOCK * 2]
    }

    /// 造一条合法的 PAX 记录：`长度 键=值\n`，长度是整条记录的字节数。
    fn pax_record(key: &str, value: &str) -> Vec<u8> {
        let body = format!(" {key}={value}\n");
        let mut length = body.len() + 1;
        loop {
            let candidate = length.to_string().len() + body.len();
            if candidate == length {
                break;
            }
            length = candidate;
        }
        format!("{length}{body}").into_bytes()
    }

    fn extension_block(record: &[u8]) -> Vec<u8> {
        let mut data = header("PaxHeader", b'x', record.len() as u64).to_vec();
        let pad = (BLOCK - record.len() % BLOCK) % BLOCK;
        data.extend_from_slice(record);
        data.extend(std::iter::repeat_n(0_u8, pad));
        data
    }

    fn collect(data: &[u8]) -> Result<(Summary, Vec<Header>)> {
        let mut headers = Vec::new();
        let summary = walk(data, |header, _data| {
            headers.push(header.clone());
            Ok(())
        })?;
        Ok((summary, headers))
    }

    #[test]
    fn accepts_a_well_formed_archive() {
        let mut data = file_block("a.txt", b"hello");
        data.extend(file_block("dir/b.txt", &[7_u8; 600]));
        data.extend(header("dir", b'5', 0));
        data.extend(zeros());
        let (summary, headers) = collect(&data).unwrap();
        assert_eq!(summary.entries, 3);
        assert_eq!(summary.file_bytes, 5 + 600);
        assert_eq!(summary.bytes, data.len() as u64);
        assert_eq!(headers[0].name, "a.txt");
        assert_eq!(headers[1].name, "dir/b.txt");
        assert_eq!(headers[2].kind, Kind::Dir);
    }

    #[test]
    fn skips_the_root_directory_marker() {
        let mut data = header("./", b'5', 0).to_vec();
        data.extend(file_block("./a.txt", b"x"));
        data.extend(zeros());
        let (summary, headers) = collect(&data).unwrap();
        assert_eq!(summary.entries, 1);
        assert_eq!(headers[0].name, "./a.txt");
    }

    #[test]
    fn accepts_an_empty_archive_of_zero_blocks() {
        let (summary, headers) = collect(&zeros()).unwrap();
        assert_eq!(summary.entries, 0);
        assert!(headers.is_empty());
    }

    #[test]
    fn accepts_an_archive_without_a_terminator() {
        let data = file_block("a.txt", b"x");
        let expected = data.len() as u64;
        let (summary, headers) = collect(&data).unwrap();
        assert_eq!(summary.entries, 1);
        assert_eq!(headers.len(), 1);
        assert_eq!(summary.bytes, expected);
    }

    #[test]
    fn rejects_an_empty_stream() {
        let error = validate(&[][..]).unwrap_err().to_string();
        assert!(error.contains("0 字节"), "{error}");
    }

    #[test]
    fn rejects_garbage_that_seven_would_treat_as_an_empty_tar() {
        let data: Vec<u8> = (0..BLOCK * 4).map(|index| (index % 251) as u8).collect();
        let error = format!("{:#}", validate(&data[..]).unwrap_err());
        assert!(error.contains("校验和"), "{error}");
    }

    #[test]
    fn rejects_a_bad_header_checksum() {
        let mut data = file_block("a.txt", b"hello");
        data[0] = b'b';
        data.extend(zeros());
        let error = format!("{:#}", validate(&data[..]).unwrap_err());
        assert!(error.contains("校验和"), "{error}");
    }

    #[test]
    fn rejects_truncated_data() {
        let mut data = file_block("a.txt", &[1_u8; 1024]);
        data.truncate(BLOCK + 600);
        let error = validate(&data[..]).unwrap_err().to_string();
        assert!(error.contains("截断"), "{error}");
    }

    #[test]
    fn rejects_a_truncated_header() {
        let mut data = file_block("a.txt", b"x");
        data.truncate(BLOCK + 100);
        let error = validate(&data[..]).unwrap_err().to_string();
        assert!(error.contains("截断"), "{error}");
    }

    #[test]
    fn rejects_non_zero_bytes_after_the_terminator() {
        let mut data = zeros();
        data.extend(file_block("late.txt", b"x"));
        let error = validate(&data[..]).unwrap_err().to_string();
        assert!(error.contains("终止块之后"), "{error}");
    }

    #[test]
    fn applies_gnu_long_names() {
        let mut data = header("./long-name", b'L', 4).to_vec();
        data.extend_from_slice(b"name");
        data.extend_from_slice(&[0_u8; BLOCK - 4]);
        data.extend(file_block("short", b"x"));
        data.extend(zeros());
        let (summary, headers) = collect(&data).unwrap();
        assert_eq!(summary.entries, 1);
        assert_eq!(headers[0].name, "name");
    }

    #[test]
    fn applies_pax_path_override() {
        let mut data = extension_block(&pax_record("path", "深层/中文.txt"));
        data.extend(file_block("short", b"x"));
        data.extend(zeros());
        let (summary, headers) = collect(&data).unwrap();
        assert_eq!(summary.entries, 1);
        assert_eq!(headers[0].name, "深层/中文.txt");
    }

    #[test]
    fn rejects_an_unknown_pax_key() {
        let mut data = extension_block(&pax_record("x.secret", "abc"));
        data.extend(file_block("a.txt", b"x"));
        let error = validate(&data[..]).unwrap_err().to_string();
        assert!(error.contains("未支持的键"), "{error}");
    }

    #[test]
    fn rejects_a_pax_global_header_with_entry_fields() {
        let record = pax_record("path", "evil.txt");
        let mut data = header("PaxGlobal", b'g', record.len() as u64).to_vec();
        let pad = (BLOCK - record.len() % BLOCK) % BLOCK;
        data.extend_from_slice(&record);
        data.extend(std::iter::repeat_n(0_u8, pad));
        data.extend(file_block("a.txt", b"x"));
        let error = validate(&data[..]).unwrap_err().to_string();
        assert!(error.contains("PAX 全局头"), "{error}");
    }

    #[test]
    fn classifies_links_and_devices() {
        let mut link_block = header("hard", b'1', 0);
        link_block[157..161].copy_from_slice(b"orig");
        reseal(&mut link_block);
        let mut data = link_block.to_vec();
        data.extend(header("dev", b'3', 0));
        data.extend(header("fifo", b'6', 0));
        data.extend(header("sparse", b'S', 0));
        data.extend(zeros());
        let (_, headers) = collect(&data).unwrap();
        assert_eq!(headers[0].kind, Kind::Link);
        assert_eq!(headers[0].link.as_deref(), Some("orig"));
        assert_eq!(headers[1].kind, Kind::Device);
        assert_eq!(headers[2].kind, Kind::Fifo);
        assert_eq!(headers[3].kind, Kind::Other(b'S'));
    }

    #[test]
    fn accepts_a_base_256_size() {
        let mut block = header("big.bin", b'0', 0);
        block[124..136].fill(0);
        block[124] = 0x80;
        block[135] = 0x05;
        reseal(&mut block);
        let mut data = block.to_vec();
        data.extend(std::iter::repeat_n(0_u8, 5));
        data.extend(std::iter::repeat_n(0_u8, BLOCK - 5));
        data.extend(zeros());
        let (summary, _) = collect(&data).unwrap();
        assert_eq!(summary.file_bytes, 5);
    }

    #[test]
    fn looks_like_tar_recognises_headers_and_zero_blocks() {
        let data = file_block("a.txt", b"x");
        assert!(looks_like_tar(&mut &data[..]).unwrap());
        let zero = zeros();
        assert!(looks_like_tar(&mut &zero[..]).unwrap());
        assert!(!looks_like_tar(&mut &b"PK\x03\x04"[..]).unwrap());
    }
}
