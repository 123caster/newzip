//! 旧式 RAR（RAR 4：`.rar` + `.r00` … `.r99` + `.s00` …）连续分卷的只读支持。
//!
//! 判定必须同时看名字**和**内容：
//!
//! * 名字：首卷是 `<stem>.rar`，续卷是 `<stem>.r00`…`<stem>.r99`，之后是
//!   `<stem>.s00`…`<stem>.z99`（字母进位、两位数字补齐）。`.zNN` 与传统 ZIP
//!   分卷同名，光看扩展名会把正常的 ZIP 分卷吞进 RAR 组。
//! * 内容：开头必须是 RAR 4 签名（`Rar!\x1a\x07\x00`），紧接着是主头
//!   （`HEAD_TYPE = 0x73`），主头标志必须置 `MHD_VOLUME`、清
//!   `MHD_NEWNUMBERING`（实测样本是 `F1FB 73 0100 0D00 …`）。老格式没有
//!   `MHD_FIRSTVOLUME` 位，不能靠它判断首卷。
//!
//! 只有真正的旧式续卷入口（`.r00`…）才由 [`legacy_rar_first`] 归一化成首卷
//! `.rar`；[`prepare`] 则从 `.rar` 入口认全整组。整组按文件名大小写无关地
//! 枚举，逐卷用 [`open_locked`] 持有只读句柄，并在读入卷首之前先确认它是普通
//! 文件而不是重解析点。随后核对签名、主头、每个块头的 CRC32 低 16 位、块长度
//! 与 `PACK_SIZE`（含 `LHD_LARGE` 的高 32 位），以及卷边界上的
//! `split_before`/`split_after`：旧式卷的 `PACK_SIZE` 就是本卷内该文件片段的
//! 字节数（真实样本 `.r01`-`.r03` 各 10000 字节，头后各有 9936 字节、头里也
//! 声明 9936，`.r04` 为 7735），所以片段数据永不跨卷借用，声明大小超过本卷
//! 剩余字节一律按截断拒绝；首卷不得声明 `split_before`，续卷第一个文件头必须
//! 声明 `split_before` 且与上一卷尾部声明的 `split_after` 对齐，末卷最后一个
//! 文件头仍声明接续说明缺末卷，必须在引擎之前拒绝。合法的老包可以没有归档
//! 结束块。原卷从不改名、不改写。

use anyhow::{Context, Result, anyhow, bail};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::{VolumeSet, open_locked};

/// `HEAD_TYPE`：主头、文件头、归档结束块。
const HEAD_MAIN: u8 = 0x73;
const HEAD_FILE: u8 = 0x74;
const HEAD_END: u8 = 0x7b;

/// 主头标志：`MHD_VOLUME` 必须置位，`MHD_NEWNUMBERING` 必须清零。
const MHD_VOLUME: u16 = 0x0001;
const MHD_NEWNUMBERING: u16 = 0x0010;

/// 块固定头长度（`HEAD_CRC` + `HEAD_TYPE` + `HEAD_FLAGS` + `HEAD_SIZE`）。
const BLOCK_HEAD: usize = 7;
/// 文件头固定长度（`HEAD_CRC` 到 `ATTR`），不含文件名。
const FILE_HEAD: usize = 32;
/// 块固定头之后可选 32 位字段（`ADD_SIZE` / `HIGH_*`）的字节数。
const FIELD_32: usize = 4;
/// `HEAD_FLAGS` 位：块后带 `ADD_SIZE`（文件头里就是打包大小）。
const LONG_BLOCK: u16 = 0x8000;
/// 文件头标志：数据接续上一卷 / 数据延续到下一卷。
const LHD_SPLIT_BEFORE: u16 = 0x0001;
const LHD_SPLIT_AFTER: u16 = 0x0002;
/// 文件头标志：头里带高 32 位的打包 / 解包大小（4 GiB 以上的文件）。
const LHD_LARGE: u16 = 0x0100;
/// 归档结束块标志：后面还有卷（`EARC_NEXT_VOLUME`）。
const EARC_NEXT_VOLUME: u16 = 0x0001;

/// `FILE_ATTRIBUTE_REPARSE_POINT`：重解析点（符号链接、挂载点等）一律拒绝。
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 单个卷最多扫描的块数，防止畸形头把扫描变成无界循环。
const MAX_BLOCKS: usize = 1_000_000;

/// 旧式分卷文件名：`.rar`（首卷）与 `.r00`…`.z99`（续卷）。
///
/// `stem` 统一小写，用于 Windows 上大小写无关的同组判断；`index` 是卷序号，
/// `.rar` 为 0，`.r00` 为 1，`.r99` 为 100，`.s00` 为 101，`.z99` 为 900。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LegacyName {
    stem: String,
    index: u64,
}

impl LegacyName {
    /// 解析一个文件名；不是旧式分卷命名时返回 `None`。
    fn parse(name: &str) -> Option<Self> {
        let dot = name.rfind('.')?;
        let stem = name.get(..dot)?;
        if stem.is_empty() {
            return None;
        }
        let ext = name.get(dot + 1..)?;
        let index = if ext.eq_ignore_ascii_case("rar") {
            0
        } else {
            let bytes = ext.as_bytes();
            if bytes.len() != 3 {
                return None;
            }
            let letter = bytes[0].to_ascii_lowercase();
            if !(b'r'..=b'z').contains(&letter)
                || !bytes[1].is_ascii_digit()
                || !bytes[2].is_ascii_digit()
            {
                return None;
            }
            u64::from(letter - b'r') * 100
                + u64::from(bytes[1] - b'0') * 10
                + u64::from(bytes[2] - b'0')
                + 1
        };
        Some(Self {
            stem: stem.to_ascii_lowercase(),
            index,
        })
    }
}

/// 卷序号对应的扩展名，仅用于错误信息（`.rar`、`.r00`、`.s00` …）。
fn volume_extension(index: u64) -> String {
    if index == 0 {
        return ".rar".to_string();
    }
    let offset = index - 1;
    let letter = b'r' + u8::try_from(offset / 100).unwrap_or(25);
    let number = offset % 100;
    format!(".{}{number:02}", char::from(letter))
}

/// 一个文件的卷首分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeProbe {
    /// 真正的 RAR 4 旧式多卷（`MHD_VOLUME` 置位、`MHD_NEWNUMBERING` 清零）。
    Legacy,
    /// RAR 4/5 文件，但不是旧式多卷（普通单卷、`.partN` 新编号等）。
    OtherRar,
    /// 不是 RAR：同名普通文件、`.zip`/`.z01` 邻居等。
    Foreign,
}

/// 主头标志是否声明“旧式多卷”。
fn legacy_volume(flags: u16) -> bool {
    flags & MHD_VOLUME != 0 && flags & MHD_NEWNUMBERING == 0
}

/// 从卷首字节判定一个文件属于哪一类。
///
/// 分类之前先看文件本身：符号链接、重解析点、目录等非普通文件直接拒绝，绝不会
/// 因为文件名像旧式分卷就跟随链接去读别处的字节。真正的句柄一律由
/// [`open_locked`] 打开并保持到本次操作结束。
fn probe(path: &Path) -> Result<VolumeProbe> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VolumeProbe::Foreign),
        Err(error) => {
            return Err(error).with_context(|| format!("读取 {} 的元数据失败", path.display()));
        }
    };
    if meta.file_type().is_symlink() {
        bail!("压缩包 {} 是符号链接，拒绝当作旧式分卷处理", path.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!("压缩包 {} 是重解析点，拒绝当作旧式分卷处理", path.display());
        }
    }
    if !meta.is_file() {
        bail!(
            "压缩包 {} 不是普通文件，拒绝当作旧式分卷处理",
            path.display()
        );
    }
    let mut file =
        File::open(path).with_context(|| format!("以只读方式打开 {} 失败", path.display()))?;
    let opened = file
        .metadata()
        .with_context(|| format!("读取已打开文件的元数据失败: {}", path.display()))?;
    if !opened.is_file() {
        bail!(
            "压缩包 {} 在打开后已不是普通文件，拒绝当作旧式分卷处理",
            path.display()
        );
    }
    let mut head = [0_u8; 8];
    let len = read_at(&mut file, 0, &mut head)
        .with_context(|| format!("读取文件签名失败: {}", path.display()))?;
    let head = &head[..len];
    if head.starts_with(&crate::RAR5_SIGNATURE) {
        return Ok(VolumeProbe::OtherRar);
    }
    if !head.starts_with(&crate::RAR4_SIGNATURE) {
        return Ok(VolumeProbe::Foreign);
    }
    match main_header_flags(&mut file, path)? {
        Some(flags) if legacy_volume(flags) => Ok(VolumeProbe::Legacy),
        _ => Ok(VolumeProbe::OtherRar),
    }
}

/// 读取 RAR 4 主头标志；不是 RAR 4 主头（签名/类型/长度不符）时返回 `None`。
fn main_header_flags(file: &mut File, path: &Path) -> Result<Option<u16>> {
    let mut head = [0_u8; 14];
    let len = read_at(file, 0, &mut head)
        .with_context(|| format!("读取分卷主头失败: {}", path.display()))?;
    let head = &head[..len];
    // 0..7 签名，7..9 HEAD_CRC，9 HEAD_TYPE，10..12 HEAD_FLAGS，12..14 HEAD_SIZE。
    if !head.starts_with(&crate::RAR4_SIGNATURE) || head.len() < 14 || head[9] != HEAD_MAIN {
        return Ok(None);
    }
    let head_size = u16::from_le_bytes([head[12], head[13]]);
    if head_size < 13 {
        return Ok(None);
    }
    Ok(Some(u16::from_le_bytes([head[10], head[11]])))
}

/// 从 `offset` 读取至多 `buf.len()` 字节，返回实际读到的长度。
fn read_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    file.seek(SeekFrom::Start(offset))?;
    let mut len = 0;
    while len < buf.len() {
        match file.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(len)
}

/// 一个卷里第一/最后一个文件头的 `HEAD_FLAGS`，以及卷尾的接续状态。
#[derive(Debug, Default, Clone, Copy)]
struct SplitFlags {
    /// 第一个文件头的 `HEAD_FLAGS`。
    first: Option<u16>,
    /// 最后一个文件头的 `HEAD_FLAGS`。
    last: Option<u16>,
    /// 卷尾的归档结束块是否声明“后面还有卷”（`EARC_NEXT_VOLUME`）。
    end_next_volume: bool,
}

/// 顺序扫描一个卷的块头，逐个核对并记录文件头的接续状态。
///
/// 与只读出标志的宽松扫描不同，这里任何结构性异常都直接失败，绝不静默停止
/// 放行：
///
/// * 块固定头必须完整；`HEAD_SIZE` 不得小于固定头、不得越过本卷末尾；
/// * 每个块头的 CRC32 低 16 位必须与 `HEAD_CRC` 一致（RAR 4 头部 CRC），
///   否则头已损坏；
/// * 文件头的 `PACK_SIZE` 就是**本卷内该文件片段**的字节数，超过本卷剩余字节
///   即数据被截断——即使声明了 `split_after` 也严禁跨卷借用；
/// * 卷边界只能由上一卷尾部的 `split_after`（`continued`）与下一卷第一个文件
///   头的 `split_before` 对齐确认；首卷的文件头不得声明 `split_before`；
/// * 一个文件头声明 `split_after` 之后，同一卷里不得再出现文件块，只允许归档
///   结束块（`HEAD_END`）这类非文件块；
/// * 归档结束块之后的保留空间（卷恢复记录）不再解析；合法的老包可以没有结束
///   块，数据恰好在本卷末尾读完即视为正常结束。
fn split_flags(
    file: &mut File,
    len: u64,
    path: &Path,
    index: u64,
    continued: bool,
) -> Result<SplitFlags> {
    let mut flags = SplitFlags::default();
    // 7 字节 RAR 4 签名之后才是第一个块（主头）。
    let mut offset = crate::RAR4_SIGNATURE.len() as u64;
    let mut blocks = 0_usize;
    let mut first_block = true;
    // 本卷是否已有文件头声明 `split_after`：之后只允许非文件块。
    let mut split_closed = false;
    while offset < len {
        blocks += 1;
        if blocks > MAX_BLOCKS {
            bail!(
                "分卷 {} 的块头数量超过上限 {MAX_BLOCKS}，拒绝处理",
                path.display()
            );
        }
        let remaining = len - offset;
        if remaining < BLOCK_HEAD as u64 {
            bail!(
                "分卷 {} 在偏移 {offset} 处只剩 {remaining} 字节，放不下块固定头，头不完整，拒绝处理",
                path.display()
            );
        }
        let mut head = [0_u8; BLOCK_HEAD];
        if read_at(file, offset, &mut head)? != BLOCK_HEAD {
            bail!(
                "分卷 {} 在偏移 {offset} 处的块头读取不完整，拒绝处理",
                path.display()
            );
        }
        let block_type = head[2];
        let block_flags = u16::from_le_bytes([head[3], head[4]]);
        let head_size = u16::from_le_bytes([head[5], head[6]]);
        if usize::from(head_size) < BLOCK_HEAD || u64::from(head_size) > remaining {
            bail!(
                "分卷 {} 在偏移 {offset} 处的块头长度 {head_size} 越界（本卷剩余 {remaining} 字节），头不完整，拒绝处理",
                path.display()
            );
        }
        if first_block {
            if block_type != HEAD_MAIN {
                bail!(
                    "分卷 {} 的第一个块不是 RAR 4 主头（HEAD_TYPE = {block_type:#04X}），拒绝处理",
                    path.display()
                );
            }
            first_block = false;
        }
        let mut header = vec![0_u8; usize::from(head_size)];
        if read_at(file, offset, &mut header)? != header.len() {
            bail!(
                "分卷 {} 在偏移 {offset} 处的块头读取不完整，拒绝处理",
                path.display()
            );
        }
        let stored_crc = u16::from_le_bytes([header[0], header[1]]);
        let computed_crc = (crc32fast::hash(&header[2..]) & 0xFFFF) as u16;
        if stored_crc != computed_crc {
            bail!(
                "分卷 {} 在偏移 {offset} 处的块头 CRC 校验失败（头中 {stored_crc:04X}，实算 {computed_crc:04X}），头已损坏，拒绝处理",
                path.display()
            );
        }
        let data_offset = offset + u64::from(head_size);
        let available = len - data_offset;
        let long_block = block_flags & LONG_BLOCK != 0;
        if long_block && header.len() < BLOCK_HEAD + FIELD_32 {
            bail!(
                "分卷 {} 在偏移 {offset} 处的块头缺少 ADD_SIZE 字段，头不完整，拒绝处理",
                path.display()
            );
        }
        let mut data_size = if long_block {
            u64::from(u32::from_le_bytes([
                header[BLOCK_HEAD],
                header[BLOCK_HEAD + 1],
                header[BLOCK_HEAD + 2],
                header[BLOCK_HEAD + 3],
            ]))
        } else {
            0_u64
        };
        if block_type == HEAD_END {
            flags.end_next_volume = block_flags & EARC_NEXT_VOLUME != 0;
            break;
        }
        if block_type == HEAD_FILE {
            if header.len() < FILE_HEAD {
                bail!(
                    "分卷 {} 在偏移 {offset} 处的文件块头只有 {} 字节，不足固定文件头 {FILE_HEAD} 字节，头不完整，拒绝处理",
                    path.display(),
                    header.len()
                );
            }
            // `LHD_LARGE`：高 32 位打包大小紧跟固定文件头之后。
            if block_flags & LHD_LARGE != 0 {
                if header.len() < FILE_HEAD + FIELD_32 * 2 {
                    bail!(
                        "分卷 {} 在偏移 {offset} 处的文件头声明 LHD_LARGE 但放不下高 32 位大小字段，头不完整，拒绝处理",
                        path.display()
                    );
                }
                let high = u64::from(u32::from_le_bytes([
                    header[FILE_HEAD],
                    header[FILE_HEAD + 1],
                    header[FILE_HEAD + 2],
                    header[FILE_HEAD + 3],
                ]));
                data_size |= high << 32;
            }
            if split_closed {
                bail!(
                    "分卷 {} 在偏移 {offset} 处的文件块跟在声明 split_after 的文件块之后：本卷数据已经延续到下一卷，同一卷里不能再有文件块，拒绝处理",
                    path.display()
                );
            }
            let split_before = block_flags & LHD_SPLIT_BEFORE != 0;
            let split_after = block_flags & LHD_SPLIT_AFTER != 0;
            if flags.first.is_none() {
                // 本卷第一个文件头：接续与否只由上一卷尾部的 `split_after` 决定。
                if split_before {
                    if index == 0 {
                        bail!(
                            "旧式分卷首卷 {} 在偏移 {offset} 处的文件头声明 split_before（数据接续上一卷），首卷不可能有前卷，拒绝处理",
                            path.display()
                        );
                    }
                    if !continued {
                        bail!(
                            "分卷 {} 在偏移 {offset} 处的文件头声明 split_before，但上一卷尾部的文件头没有声明 split_after，卷序无法确认，拒绝处理",
                            path.display()
                        );
                    }
                } else if continued {
                    bail!(
                        "旧式续卷 {} 在偏移 {offset} 处的第一个文件头没有 split_before 标志，无法确认它接在上一卷之后，拒绝处理",
                        path.display()
                    );
                }
            } else if split_before {
                bail!(
                    "分卷 {} 在偏移 {offset} 处的文件头声明 split_before，但它不是本卷的第一个文件头，同一卷内不可能接续上一卷，拒绝处理",
                    path.display()
                );
            }
            // 旧式卷的 `PACK_SIZE` 就是本卷内该文件片段的字节数，永不跨卷借用：
            // 声明大小超过本卷剩余字节一律是数据被截断，`split_after` 也不豁免。
            if data_size > available {
                bail!(
                    "分卷 {} 在偏移 {offset} 处的文件数据被截断：头里的 PACK_SIZE 声明本卷片段 {data_size} 字节，本卷只剩 {available} 字节，旧式卷的片段大小不得跨卷借用（即使声明 split_after 也一样），拒绝处理",
                    path.display()
                );
            }
            if split_after && data_size == 0 {
                bail!(
                    "分卷 {} 在偏移 {offset} 处的文件头声明数据延续到下一卷，但本卷没有该文件的任何数据，拒绝处理",
                    path.display()
                );
            }
            offset = data_offset + data_size;
            if split_after {
                split_closed = true;
            }
            if flags.first.is_none() {
                flags.first = Some(block_flags);
            }
            flags.last = Some(block_flags);
            continue;
        }
        // 非文件块（主头、注释、恢复记录、认证块等）：数据必须完整落在本卷内。
        if data_offset.saturating_add(data_size) > len {
            bail!(
                "分卷 {} 在偏移 {offset} 处的块数据（{data_size} 字节）越过本卷末尾，块不完整，拒绝处理",
                path.display()
            );
        }
        offset = data_offset + data_size;
    }
    Ok(flags)
}

/// 已核对并锁定的旧式分卷组。
struct LegacyGroup {
    /// 按卷序号升序；第一个是 `.rar` 首卷。
    files: Vec<PathBuf>,
    /// 与 `files` 一一对应的只读句柄，随组存活到调用方丢弃为止。
    locks: Vec<File>,
    /// 各卷物理字节数之和。
    total_bytes: u64,
}

/// 枚举并逐卷核对 `<stem>` 的旧式分卷组。
///
/// 只有内容确实是 RAR 4 旧式卷的文件才计入组；同名前缀的普通文件与
/// `.zip`/`.z01` 邻居直接跳过，绝不会因为“文件名像分卷”被吞进来。序号必须
/// 从 `.rar` 起连续：真正的旧式卷跳号立即失败；缺末卷则由最后一卷遗留的
/// `split_after` 与结束块的 `EARC_NEXT_VOLUME` 判定。
fn build_group(directory: &Path, stem: &str) -> Result<LegacyGroup> {
    let listing = fs::read_dir(directory)
        .with_context(|| format!("无法列出旧式分卷所在目录 {}", directory.display()))?;
    let mut candidates: Vec<(u64, PathBuf)> = Vec::new();
    for entry in listing {
        let entry =
            entry.with_context(|| format!("读取分卷目录项失败: {}", directory.display()))?;
        let file_name = entry.file_name();
        let Some(other_name) = file_name.to_str() else {
            continue;
        };
        let Some(other) = LegacyName::parse(other_name) else {
            continue;
        };
        if !other.stem.eq_ignore_ascii_case(stem) {
            continue;
        }
        candidates.push((other.index, entry.path()));
    }
    candidates.sort_by_key(|(index, _)| *index);
    for window in candidates.windows(2) {
        if window[0].0 == window[1].0 {
            bail!(
                "目录 {} 下存在编号相同的多个旧式分卷文件，拒绝歧义",
                directory.display()
            );
        }
    }

    let mut files: Vec<PathBuf> = Vec::with_capacity(candidates.len());
    let mut locks: Vec<File> = Vec::with_capacity(candidates.len());
    let mut tail: Option<u16> = None;
    let mut tail_end_next_volume = false;
    let mut total_bytes = 0_u64;
    let mut expected = 0_u64;
    for (index, path) in candidates {
        let (mut file, len) = open_locked(&path)?;
        // 没有 RAR 4 主头、或主头不声明旧式多卷：同名普通文件、`.zip`/`.z01`
        // 邻居、普通单卷与 `.partN` 新编号都不是本组成员。
        let Some(header) = main_header_flags(&mut file, &path)? else {
            continue;
        };
        if !legacy_volume(header) {
            continue;
        }
        if index != expected {
            if expected == 0 {
                bail!(
                    "旧式分卷组 {} 缺首卷 {}（只找到 {}）",
                    directory.display(),
                    volume_extension(0),
                    path.display()
                );
            }
            bail!(
                "旧式分卷组 {} 缺卷：缺少 {}（{} 与 {} 之间不连续，也可能混用了 RAR 版本）",
                directory.display(),
                volume_extension(expected),
                volume_extension(expected.saturating_sub(1)),
                volume_extension(index)
            );
        }
        // 尾后多一卷：续卷的存在要求上一卷的最后一个文件头声明“数据延续到下一卷”
        // （`tail` 的 `split_after` 非零）。上一卷没有该标志说明它在逻辑上已经
        // 结束，这一卷只是结构错误多出来的尾巴，必须立刻拒绝。
        if index > 0 {
            let Some(previous) = tail else {
                bail!(
                    "旧式分卷 {} 之前没有任何已确认的旧式分卷，结构错误，拒绝处理",
                    path.display()
                );
            };
            if previous & LHD_SPLIT_AFTER == 0 {
                bail!(
                    "旧式分卷组 {} 尾后多一卷（结构错误）：上一卷的最后一个文件头没有 split_after 标志，{} 之后不应再有分卷，拒绝处理",
                    directory.display(),
                    volume_extension(expected.saturating_sub(1))
                );
            }
        }
        // 卷边界只由上一卷尾部的 `split_after` 布尔值与本卷第一个文件头的
        // `split_before` 对齐确认，不累加任何跨卷大小状态。
        let continued = tail.is_some_and(|previous| previous & LHD_SPLIT_AFTER != 0);
        let split = split_flags(&mut file, len, &path, index, continued)?;
        let (Some(first), Some(last)) = (split.first, split.last) else {
            bail!("旧式分卷 {} 里没有任何文件头，拒绝处理", path.display());
        };
        // 续卷的第一个文件头必须声明“数据接续上一卷”（`split_before`）：这是
        // 旧式分卷唯一的卷序标记，缺了它就无法确认这一卷接在哪一卷后面。首卷
        // 不得声明 `split_before`，由 `split_flags` 直接拒绝。
        if index > 0 && first & LHD_SPLIT_BEFORE == 0 {
            bail!(
                "旧式续卷 {} 的第一个文件头没有 split_before 标志，无法确认它接在上一卷之后，拒绝处理",
                path.display()
            );
        }
        total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| anyhow!("分卷总字节数溢出 u64"))?;
        files.push(path);
        locks.push(file);
        tail = Some(last);
        tail_end_next_volume = split.end_next_volume;
        expected += 1;
    }

    if files.is_empty() {
        bail!("目录 {} 里没有找到任何旧式 RAR 分卷", directory.display());
    }
    if files.len() < 2 {
        bail!(
            "旧式分卷组 {} 只有首卷 {}，缺少续卷 {}",
            directory.display(),
            files[0].display(),
            volume_extension(1)
        );
    }
    // 末卷：最后一卷最后一个文件头必须没有 split_after，否则数据还在更靠后的
    // 分卷里，而目录里已经没有续卷——这是“缺末卷”，必须在引擎之前拒绝。
    if let Some(last) = tail
        && last & LHD_SPLIT_AFTER != 0
    {
        bail!(
            "旧式分卷组 {} 缺末卷：最后一卷 {} 的文件头声明数据仍在下一卷，但目录中没有更靠后的旧式分卷",
            directory.display(),
            files
                .last()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        );
    }
    // 末卷的归档结束块声明后面还有卷，同样说明缺末卷。
    if tail_end_next_volume {
        bail!(
            "旧式分卷组 {} 缺末卷：最后一卷 {} 的归档结束块声明后面还有卷，但目录中没有更靠后的旧式分卷",
            directory.display(),
            files
                .last()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        );
    }

    Ok(LegacyGroup {
        files,
        locks,
        total_bytes,
    })
}

/// 分卷所在目录（空父目录按当前目录处理）。
fn parent_directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// 两个路径的文件名是否相同（大小写不敏感）。
fn same_name(left: &Path, right: &Path) -> bool {
    left.file_name()
        .and_then(|name| name.to_str())
        .zip(right.file_name().and_then(|name| name.to_str()))
        .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

/// 从 `.rar` 首卷（或真正的旧式续卷）入口识别整组旧式分卷。
///
/// * 不是旧式命名、或内容不是 RAR 4 旧式卷（普通单卷、`.zip`/`.z01` 分卷）：
///   返回 `None`，由原来的单卷 / `.partN` / 传统 ZIP 分卷路径处理。
/// * 真正的旧式续卷（`.r00`…）：拒绝并指明只能从首卷 `.rar` 进入。
/// * `.rar` 首卷：认全整组、逐卷锁定核对后返回 [`VolumeSet`]。
pub(super) fn prepare(archive: &Path) -> Result<Option<VolumeSet>> {
    let Some(name) = archive.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let Some(parsed) = LegacyName::parse(name) else {
        return Ok(None);
    };
    if probe(archive)? != VolumeProbe::Legacy {
        return Ok(None);
    }
    if parsed.index > 0 {
        bail!(
            "压缩包 {} 是旧式 RAR 分卷的续卷（{}），只能从首卷 .rar 进入",
            archive.display(),
            volume_extension(parsed.index)
        );
    }
    let directory = parent_directory(archive);
    let group = build_group(directory, &parsed.stem)?;
    let Some(first) = group.files.first() else {
        bail!("旧式分卷组 {} 缺少首卷", directory.display());
    };
    if !same_name(archive, first) {
        bail!(
            "压缩包 {} 不是该旧式分卷组的首卷（首卷为 {}），只能从首卷进入",
            archive.display(),
            first.display()
        );
    }
    Ok(Some(VolumeSet::from_legacy(
        group.files,
        group.locks,
        group.total_bytes,
    )))
}

/// 旧式续卷入口（`.r00` … `.z99`）→ 整组首卷 `.rar`。
///
/// 只对**真正的**旧式续卷返回 `Some(首卷)`；首卷本身、普通单卷、同名
/// `.zip`/`.z01`（含 `.zNN` 传统 ZIP 分卷）一律返回 `None`。返回 `Some` 之前
/// 会枚举同目录里同名的整组，确认用户给的实际路径就在组内，并逐卷以只读共享
/// 句柄锁定核对，缺首卷/缺中间卷/缺末卷、混用版本、重解析点与非普通文件都会
/// 报错，绝不返回一个不完整组的“首卷”。
pub(super) fn legacy_rar_first(path: &Path) -> Result<Option<PathBuf>> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let Some(parsed) = LegacyName::parse(name) else {
        return Ok(None);
    };
    if parsed.index == 0 {
        // 首卷本身：由 `prepare` 认全整组。
        return Ok(None);
    }
    if probe(path)? != VolumeProbe::Legacy {
        return Ok(None);
    }
    let directory = parent_directory(path);
    let group = build_group(directory, &parsed.stem)?;
    if !group.files.iter().any(|file| same_name(path, file)) {
        bail!(
            "压缩包 {} 不在同名的旧式分卷组（{}）内，拒绝处理",
            path.display(),
            directory.display()
        );
    }
    let Some(first) = group.files.first().cloned() else {
        bail!("旧式分卷组 {} 缺少首卷 .rar", directory.display());
    };
    Ok(Some(first))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seven::Secret;
    use crate::seven::parse_listing_with;
    use crate::seven::validate_listing_volumes;
    use std::io::Cursor;

    /// RAR 4 块头 CRC：`HEAD_TYPE` 起到块头结尾的 CRC32 低 16 位。
    fn header_crc(block: &[u8]) -> [u8; 2] {
        let crc = crc32fast::hash(&block[2..]) & 0xFFFF;
        u16::try_from(crc).unwrap_or_default().to_le_bytes()
    }

    /// 回填块头 CRC（前两个字节留空占位）。
    fn seal(mut block: Vec<u8>) -> Vec<u8> {
        let crc = header_crc(&block);
        block[..2].copy_from_slice(&crc);
        block
    }

    /// 旧式分卷主头：RAR 4 签名 + `HEAD_TYPE = 0x73` + 标志 + `HEAD_SIZE = 13`。
    fn main_header(flags: u16) -> Vec<u8> {
        let mut block = vec![0_u8; 2]; // HEAD_CRC，稍后回填
        block.push(HEAD_MAIN);
        block.extend_from_slice(&flags.to_le_bytes());
        block.extend_from_slice(&13_u16.to_le_bytes());
        block.extend_from_slice(&[0_u8; 6]); // HighPosAV + PosAV
        let mut bytes = crate::RAR4_SIGNATURE.to_vec();
        bytes.extend_from_slice(&seal(block));
        bytes
    }

    /// 一个文件块（固定 4 字节文件名 `data`），后接 `payload` 数据。
    fn file_block(flags: u16, payload: &[u8]) -> Vec<u8> {
        let pack = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        file_block_with(flags, pack, None, payload)
    }

    /// 带可控 `PACK_SIZE` 的文件块；`pack_high` 为 `Some` 时声明 `LHD_LARGE`。
    fn file_block_with(
        flags: u16,
        pack_low: u32,
        pack_high: Option<u32>,
        payload: &[u8],
    ) -> Vec<u8> {
        assert_eq!(
            flags & LHD_LARGE != 0,
            pack_high.is_some(),
            "LHD_LARGE 必须与高 32 位字段同时出现"
        );
        let unpack = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let large_bytes: u16 = if pack_high.is_some() { 8 } else { 0 };
        let head_size: u16 = 32 + large_bytes + 4;
        let mut block = vec![0_u8; 2]; // HEAD_CRC，稍后回填
        block.push(HEAD_FILE);
        block.extend_from_slice(&flags.to_le_bytes());
        block.extend_from_slice(&head_size.to_le_bytes());
        block.extend_from_slice(&pack_low.to_le_bytes()); // PACK_SIZE
        block.extend_from_slice(&unpack.to_le_bytes()); // UNP_SIZE
        block.push(0); // HOST_OS
        block.extend_from_slice(&[0_u8; 4]); // FILE_CRC
        block.extend_from_slice(&[0_u8; 4]); // FTIME
        block.push(29); // UNP_VER
        block.push(0x30); // METHOD
        block.extend_from_slice(&4_u16.to_le_bytes()); // NAME_SIZE
        block.extend_from_slice(&[0x20, 0, 0, 0]); // ATTR
        if let Some(high) = pack_high {
            block.extend_from_slice(&high.to_le_bytes()); // HIGH_PACK_SIZE
            block.extend_from_slice(&0_u32.to_le_bytes()); // HIGH_UNP_SIZE
        }
        block.extend_from_slice(b"data");
        let mut bytes = seal(block);
        bytes.extend_from_slice(payload);
        bytes
    }

    /// 一个归档结束块（`HEAD_END`）。
    fn end_block(flags: u16) -> Vec<u8> {
        let mut block = vec![0_u8; BLOCK_HEAD];
        block[2] = HEAD_END;
        block[3..5].copy_from_slice(&flags.to_le_bytes());
        block[5..7].copy_from_slice(&u16::try_from(BLOCK_HEAD).unwrap_or_default().to_le_bytes());
        seal(block)
    }

    /// 一个完整的旧式卷：旧式主头 + 一个文件块。
    fn volume(flags: u16, payload: &[u8]) -> Vec<u8> {
        let pack = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        volume_with(flags, pack, None, payload)
    }

    /// 带可控 `PACK_SIZE` 的旧式卷。
    fn volume_with(flags: u16, pack_low: u32, pack_high: Option<u32>, payload: &[u8]) -> Vec<u8> {
        let mut bytes = main_header(MHD_VOLUME);
        bytes.extend_from_slice(&file_block_with(flags, pack_low, pack_high, payload));
        bytes
    }

    /// 拼一份与 `7z l -slt` 形态一致的多卷 RAR 4 列表；`header_index` 为 `None`
    /// 时不打印包头 `Volume Index`（旧式组的实测缺省）。
    fn rar_listing(first: &Path, volumes: u64, total: u64, header_index: Option<u64>) -> String {
        let index = header_index.map_or(String::new(), |index| format!("Volume Index = {index}\n"));
        format!(
            "--\nPath = {}\nType = Rar\nPhysical Size = 100\nTotal Physical Size = {total}\n\
             Characteristics = Volume\nEncrypted = -\nSolid = -\nBlocks = 2\n\
             Multivolume = +\n{index}Volumes = {volumes}\n\n\
             ----------\nPath = a.bin\nFolder = -\nSize = 10\nPacked Size = 10\n\
             Attributes = A\nEncrypted = -\nSolid = -\nSplit Before = \nSplit After = \n\
             CRC = 12345678\nHost OS = Unix\nMethod = m5:21\nVersion = 29\nVolume Index = \n\n",
            first.display()
        )
    }

    #[test]
    fn parses_legacy_volume_names() {
        for (name, index) in [
            ("demo.rar", 0_u64),
            ("DEMO.RAR", 0),
            ("demo.r00", 1),
            ("demo.R99", 100),
            ("demo.s00", 101),
            ("demo.z99", 900),
            ("合集.r05", 6),
        ] {
            let parsed = LegacyName::parse(name).unwrap_or_else(|| panic!("应识别 {name}"));
            assert_eq!(parsed.index, index, "{name}");
        }
        assert_eq!(LegacyName::parse("demo.r05").unwrap().stem, "demo");
        for name in [
            "demo.zip",
            "demo.z1",
            "demo.r001",
            "demo.7z",
            "demo.rAA",
            "demo.rar.bak",
            ".r00",
            "demo.",
        ] {
            assert!(
                LegacyName::parse(name).is_none(),
                "{name} 不应被当作旧式分卷"
            );
        }
    }

    #[test]
    fn legacy_group_is_normalised_and_ignores_zip_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");
        let r01 = dir.path().join("demo.r01");
        fs::write(&first, volume(LONG_BLOCK | LHD_SPLIT_AFTER, b"first")).unwrap();
        fs::write(
            &r00,
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE | LHD_SPLIT_AFTER, b"second"),
        )
        .unwrap();
        fs::write(&r01, volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"third")).unwrap();
        // 同名前缀的 `.zip`/`.z01` 与普通文件都不是旧式卷成员。
        fs::write(dir.path().join("demo.zip"), b"PK\x03\x04 not a volume").unwrap();
        fs::write(dir.path().join("demo.z01"), b"PK\x03\x04 not a volume").unwrap();
        fs::write(dir.path().join("demo.r05"), b"unrelated text").unwrap();
        let first_len = fs::metadata(&first).unwrap().len();

        let set = super::super::prepare(&first)
            .unwrap()
            .expect("应识别旧式分卷组");
        assert_eq!(set.count(), 3);
        assert!(set.legacy());
        assert_eq!(set.kind(), super::super::VolumeKind::Rar);
        let total: u64 = [&first, &r00, &r01]
            .iter()
            .map(|path| fs::metadata(path).unwrap().len())
            .sum();
        assert_eq!(set.actual_total_bytes().unwrap(), total);
        drop(set);

        // 续卷入口归一化到首卷；首卷自己与 ZIP 分卷都返回 None。
        assert_eq!(
            crate::seven::legacy_rar_first(&r01).unwrap(),
            Some(first.clone())
        );
        assert!(crate::seven::legacy_rar_first(&first).unwrap().is_none());
        assert!(
            crate::seven::legacy_rar_first(&dir.path().join("demo.z01"))
                .unwrap()
                .is_none()
        );
        assert!(
            super::super::prepare(&dir.path().join("demo.z01"))
                .unwrap()
                .is_none()
        );
        // 原卷不重命名不改写。
        assert_eq!(fs::metadata(&first).unwrap().len(), first_len);
    }

    #[test]
    fn legacy_group_refuses_gaps_mixed_versions_and_a_missing_tail() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");
        let r01 = dir.path().join("demo.r01");
        fs::write(&first, volume(LONG_BLOCK | LHD_SPLIT_AFTER, b"first")).unwrap();
        fs::write(
            &r00,
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE | LHD_SPLIT_AFTER, b"second"),
        )
        .unwrap();
        fs::write(&r01, volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"third")).unwrap();

        // 真正的旧式续卷不能单独进入。
        let error = super::super::prepare(&r00).unwrap_err().to_string();
        assert!(error.contains("续卷") && error.contains("首卷"), "{error}");

        // 缺中间卷：删掉 .r00 后仍有更靠后的真正旧式卷。
        fs::remove_file(&r00).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("缺卷"), "{error}");
        fs::write(
            &r00,
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE | LHD_SPLIT_AFTER, b"second"),
        )
        .unwrap();

        // 缺末卷：最后一卷的文件头仍声明 split_after。
        fs::write(
            &r01,
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE | LHD_SPLIT_AFTER, b"third"),
        )
        .unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("末卷"), "{error}");
        fs::write(&r01, volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"third")).unwrap();

        // 续卷第一个文件头没有 split_before：卷序无法确认，必须拒绝。
        fs::write(&r00, volume(LONG_BLOCK, b"second")).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("split_before"), "{error}");
        fs::write(
            &r00,
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE | LHD_SPLIT_AFTER, b"second"),
        )
        .unwrap();

        // 混用版本：把 .r01 换成 RAR 5 内容后整组不再连续。
        let mut rar5 = crate::RAR5_SIGNATURE.to_vec();
        rar5.resize(64, 0);
        fs::write(&r01, rar5).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(
            error.contains("缺卷") || error.contains("末卷"),
            "混用版本必须拒绝: {error}"
        );
    }

    #[test]
    fn a_plain_single_rar_keeps_its_safety_policy_next_to_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("demo.rar");
        let mut bytes = main_header(0); // 单卷：MHD_VOLUME 清零
        bytes.extend_from_slice(&file_block(LONG_BLOCK, b"payload"));
        fs::write(&single, bytes).unwrap();
        fs::write(
            dir.path().join("demo.r00"),
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"other"),
        )
        .unwrap();
        fs::write(dir.path().join("demo.r05"), b"not a rar").unwrap();
        fs::write(dir.path().join("plain.r00"), b"not a rar").unwrap();

        // 普通单卷不因为邻居像分卷就变成旧式组。
        assert!(super::super::prepare(&single).unwrap().is_none());
        assert!(crate::seven::legacy_rar_first(&single).unwrap().is_none());
        // 普通文件即使扩展名像续卷也不是旧式续卷入口。
        assert!(
            crate::seven::legacy_rar_first(&dir.path().join("plain.r00"))
                .unwrap()
                .is_none()
        );
        // 孤立的旧式续卷找不到配套首卷：拒绝而不是给出半个组。
        let error = crate::seven::legacy_rar_first(&dir.path().join("demo.r00"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("首卷"), "{error}");
    }

    #[test]
    fn legacy_listing_may_omit_volume_index_only_for_a_verified_group() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");
        fs::write(&first, volume(LONG_BLOCK | LHD_SPLIT_AFTER, b"first")).unwrap();
        fs::write(&r00, volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second")).unwrap();

        let set = super::super::prepare(&first).unwrap().unwrap();
        let total = set.actual_total_bytes().unwrap();
        let secret = Secret::new(None).unwrap();
        let text = rar_listing(&first, 2, total, None);
        let parsed = parse_listing_with(Cursor::new(text.as_bytes()), &first, Some(&set)).unwrap();
        assert!(parsed.multivolume);
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].volume_index, None);
        let checked = validate_listing_volumes(parsed, &first, &secret, Some(set)).unwrap();
        assert_eq!(checked.entries[0].entry.size, 10);

        // 同样的“没有 Volume Index”放到 `.partN` 组上仍必须拒绝。
        let part1 = dir.path().join("other.part1.rar");
        let part2 = dir.path().join("other.part2.rar");
        let mut bytes = crate::RAR4_SIGNATURE.to_vec();
        bytes.resize(40, 0);
        fs::write(&part1, &bytes).unwrap();
        bytes.resize(60, 0);
        fs::write(&part2, &bytes).unwrap();

        let part_set = super::super::prepare(&part1).unwrap().unwrap();
        assert!(!part_set.legacy());
        let total = part_set.actual_total_bytes().unwrap();
        let text = rar_listing(&part1, 2, total, None);
        let error = parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&part_set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Volume Index"), "{error}");
        drop(part_set);

        // 有包头 Volume Index 的 `.partN` 组，条目缺卷号同样拒绝。
        let part_set = super::super::prepare(&part1).unwrap().unwrap();
        let text = rar_listing(&part1, 2, total, Some(0));
        let parsed =
            parse_listing_with(Cursor::new(text.as_bytes()), &part1, Some(&part_set)).unwrap();
        let error = validate_listing_volumes(parsed, &part1, &secret, Some(part_set))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Volume Index"), "{error}");
    }

    #[test]
    fn legacy_first_volume_split_before_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");
        fs::write(
            &first,
            volume(LONG_BLOCK | LHD_SPLIT_BEFORE | LHD_SPLIT_AFTER, b"first"),
        )
        .unwrap();
        fs::write(&r00, volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second")).unwrap();

        // 首卷不可能有前卷：声明 split_before 必须拒绝，绝不放行。
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("split_before"), "{error}");
        assert!(error.contains("首卷"), "{error}");
        // 从续卷进入同样失败，而不是给出一个首卷声明了 split_before 的组。
        let error = crate::seven::legacy_rar_first(&r00)
            .unwrap_err()
            .to_string();
        assert!(error.contains("split_before"), "{error}");

        // 首卷已正常收尾（没有 split_after）时，续卷仍然是旧式内容：上一卷
        // 没有声明延续，这一卷就是结构错误多出来的尾巴，必须拒绝。
        fs::write(&first, volume(LONG_BLOCK, b"first")).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("尾后多一卷"), "{error}");
    }

    #[test]
    fn legacy_group_rejects_truncated_and_incomplete_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");
        fs::write(&first, volume(LONG_BLOCK | LHD_SPLIT_AFTER, b"first")).unwrap();

        // 末卷数据被截断：头声明 6 字节，文件里只剩 3 字节。
        let full = volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second");
        let keep = full.len() - 3;
        fs::write(&r00, &full[..keep]).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("截断"), "{error}");

        // 末卷块头不完整：主头之后只留 4 字节，凑不出块固定头。
        let cut = crate::RAR4_SIGNATURE.len() + 13 + 4;
        fs::write(&r00, &full[..cut]).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(
            error.contains("不完整") || error.contains("块头"),
            "{error}"
        );

        // 末卷块头长度越界：把 HEAD_SIZE 改成超大值，越过本卷剩余字节。
        let head = crate::RAR4_SIGNATURE.len() + 13;
        let mut oversized = volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second");
        oversized[head + 5..head + 7].copy_from_slice(&u16::MAX.to_le_bytes());
        fs::write(&r00, &oversized).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("越界"), "{error}");

        // 头 CRC 错误：篡改被 CRC 覆盖的文件头字节（FTIME）。
        let mut corrupt = volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second");
        corrupt[head + 20] ^= 0xFF;
        fs::write(&r00, &corrupt).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("CRC"), "{error}");

        // 主头 CRC 错误同样拒绝：改的是不参与分类的保留字节。
        let mut corrupt_main = volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second");
        corrupt_main[7 + 9] ^= 0xFF;
        fs::write(&r00, &corrupt_main).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("CRC"), "{error}");

        // 头修好后整组恢复可用：合法的老包不需要归档结束块。
        fs::write(&r00, volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second")).unwrap();
        let set = super::super::prepare(&first)
            .unwrap()
            .expect("修复后应识别旧式分卷组");
        assert_eq!(set.count(), 2);
    }

    #[test]
    fn legacy_large_flag_high_bits_are_accounted() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");

        // 合法：声明 LHD_LARGE 但高 32 位为 0，数据完整落在本卷。
        fs::write(
            &first,
            volume_with(
                LONG_BLOCK | LHD_LARGE | LHD_SPLIT_AFTER,
                5,
                Some(0),
                b"first",
            ),
        )
        .unwrap();
        fs::write(
            &r00,
            volume_with(
                LONG_BLOCK | LHD_LARGE | LHD_SPLIT_BEFORE,
                6,
                Some(0),
                b"second",
            ),
        )
        .unwrap();
        let set = super::super::prepare(&first)
            .unwrap()
            .expect("LHD_LARGE 小文件应识别");
        assert_eq!(set.count(), 2);
        drop(set);

        // 高位把声明大小抬到 4 GiB 以上，末卷没有 split_after：数据被截断，
        // 必须拒绝而不是把高位当成 0 静默放行。
        fs::write(
            &r00,
            volume_with(
                LONG_BLOCK | LHD_LARGE | LHD_SPLIT_BEFORE,
                6,
                Some(1),
                b"second",
            ),
        )
        .unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("截断"), "{error}");
    }

    #[test]
    fn legacy_end_block_is_optional_but_may_not_promise_more_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("demo.rar");
        let r00 = dir.path().join("demo.r00");
        fs::write(&first, volume(LONG_BLOCK | LHD_SPLIT_AFTER, b"first")).unwrap();

        // 末卷带一个普通的归档结束块：合法。
        let mut last = volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second");
        last.extend_from_slice(&end_block(0));
        fs::write(&r00, &last).unwrap();
        let set = super::super::prepare(&first)
            .unwrap()
            .expect("带结束块的旧式组应识别");
        assert_eq!(set.count(), 2);
        drop(set);

        // 结束块声明后面还有卷，但组内已经没有续卷：缺末卷，必须拒绝。
        let mut missing = volume(LONG_BLOCK | LHD_SPLIT_BEFORE, b"second");
        missing.extend_from_slice(&end_block(EARC_NEXT_VOLUME));
        fs::write(&r00, &missing).unwrap();
        let error = super::super::prepare(&first).unwrap_err().to_string();
        assert!(error.contains("末卷"), "{error}");
    }
}
