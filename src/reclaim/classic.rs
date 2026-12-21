//! 传统 ZIP 分卷（`.z01`、`.z02`、…、`.zip`）的只读虚拟单卷补丁。
//!
//! 上层已经把各卷按顺序拼成一个只读的虚拟流，并且只跳过了首卷开头的
//! `PK\x07\x08` 分卷标记；其余字节原样保留。传统分卷里的中央目录项记录的是
//! “相对某个磁盘的本地头偏移”和磁盘号，EOCD 记录的是“相对中央目录起始磁盘
//! 的偏移”和最后磁盘号，因此标准 ZIP 解析器不能直接读取这条虚拟流。
//!
//! 本模块不合并、不写盘，只从末尾 EOCD 与中央目录推导出一组
//! `(虚拟绝对偏移, 替换字节)`。补丁把：
//!
//! * 每个中央目录项的磁盘号改为 0；
//! * 每个中央目录项的本地头偏移改为虚拟流中的绝对偏移；
//! * EOCD 的两个磁盘号改为 0，本磁盘条目数改为总条目数；
//! * EOCD 的中央目录偏移改为虚拟流中的绝对偏移。
//!
//! 所有补丁都落在 EOCD 与中央目录的定长字段内，彼此有序、不相交。
//!
//! 解析是严格且只读的：拒绝 Zip64、超过 32 位可表示范围的偏移、分卷起点
//! 重复/重叠/越界、错误磁盘号、多余卷、EOCD 歧义或伪造、中央目录长度与
//! EOCD 不衔接、本地头与中央目录不一致、加密及其它不支持的压缩方法。按
//! 不可信长度进行的分配只允许出现在 `u16` 字段上限内；EOCD 扫描窗口也是
//! 固定上限。条目路径、压缩数据区重叠和 CRC 仍由调用方在应用补丁后交给
//! `zip` crate 与 `reclaim_plan` 复核。
//!
//! 通用标志位 bit 3（数据描述符）是允许的，但本地头的 CRC 与两个大小只允许
//! 写成零占位或与中央目录完全相等，且描述符必须在实际压缩数据末尾逐项等于
//! 中央目录（可选签名 `PK\x07\x08`，无签名且 CRC 恰好等于签名值也能区分）。
//! 只有读完整个中央目录、拿到全部本地头起点之后，才按本地头起点排序，要求
//! 每个描述符**精确**衔接到下一条本地头或中央目录起点；多解、截断、越界、
//! 空隙与覆盖一律拒绝。解析共用 [`super::descriptor`]，描述符不计入任何可
//! 回收区间。

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Seek, SeekFrom};

use super::descriptor;

/// 首卷开头、已被上层读取器跳过的分卷标记 `PK\x07\x08`。
const SPLIT_MARKER_LEN: u64 = 4;
/// EOCD 签名。
const EOCD_SIG: [u8; 4] = *b"PK\x05\x06";
/// Zip64 EOCD 定位记录签名。
const ZIP64_LOCATOR_SIG: [u8; 4] = *b"PK\x06\x07";
/// 中央目录项签名。
const CENTRAL_SIG: [u8; 4] = *b"PK\x01\x02";
/// 本地文件头签名。
const LOCAL_SIG: [u8; 4] = *b"PK\x03\x04";
/// EOCD 固定部分长度（不含注释）。
const EOCD_FIXED: usize = 22;
/// 中央目录项固定部分长度（不含名称、extra、注释）。
const CENTRAL_FIXED: usize = 46;
/// 本地文件头固定部分长度（不含名称、extra）。
const LOCAL_FIXED: usize = 30;
/// Zip64 EOCD 定位记录长度。
const ZIP64_LOCATOR_LEN: u64 = 20;
/// Zip64 extra field 的 header id。
const ZIP64_EXTRA_ID: u16 = 0x0001;
/// 允许的通用标志位：压缩选项（1/2）、数据描述符（3）、UTF-8 名称（11）。
const ALLOWED_FLAGS: u16 = 0x080E;
/// 当前 `zip` crate 特性下支持的压缩方法：Stored、Deflated、Bzip2、Lzma。
const SUPPORTED_METHODS: [u16; 4] = [0, 8, 12, 14];

/// 从 `offset` 起读取固定长度数据；调用方保证长度有界。
fn read_at<T: Read + Seek>(reader: &mut T, offset: u64, out: &mut [u8]) -> Result<()> {
    reader
        .seek(SeekFrom::Start(offset))
        .with_context(|| format!("定位虚拟偏移 {offset} 失败"))?;
    let size = out.len();
    reader
        .read_exact(out)
        .with_context(|| format!("读取虚拟偏移 {offset} 处 {size} 字节失败"))?;
    Ok(())
}

/// 读取一个长度已知且受 `u16` 上限约束的字段。
fn read_vec_at<T: Read + Seek>(reader: &mut T, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0_u8; len];
    read_at(reader, offset, &mut out)?;
    Ok(out)
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// 已校验的分卷边界。
struct Layout<'a> {
    starts: &'a [u64],
    len: u64,
}

impl<'a> Layout<'a> {
    fn new(starts: &'a [u64], len: u64) -> Result<Self> {
        if starts.len() < 2 {
            bail!("传统 ZIP 分卷至少需要两卷（.z01 与 .zip）");
        }
        if len == 0 {
            bail!("虚拟流长度为 0");
        }
        if len > u64::from(u32::MAX) {
            bail!("虚拟流长度 {len} 超过 4 GiB，传统 ZIP 的 32 位偏移无法表示");
        }
        if starts[0] != 0 {
            bail!("首卷在虚拟流中的起点必须为 0，实际为 {}", starts[0]);
        }

        let last_disk = starts.len() - 1;
        u16::try_from(last_disk)
            .ok()
            .filter(|disk| *disk != u16::MAX)
            .ok_or_else(|| anyhow!("分卷数 {} 超过传统 ZIP 可表示的磁盘编号", starts.len()))?;

        for (index, &start) in starts.iter().enumerate() {
            if start >= len {
                bail!("分卷 {index} 的起点 {start} 不小于虚拟流长度 {len}");
            }
            if index > 0 && start <= starts[index - 1] {
                bail!(
                    "分卷起点不连续：分卷 {index} 的起点 {start} 未大于前一分卷起点 {}",
                    starts[index - 1]
                );
            }
        }

        Ok(Self { starts, len })
    }

    /// 分卷 `disk` 在虚拟流中的结束位置（不含）。
    fn end(&self, disk: usize) -> u64 {
        self.starts.get(disk + 1).copied().unwrap_or(self.len)
    }

    /// 把“磁盘号 + 该磁盘内相对偏移”转换成虚拟流绝对偏移。
    ///
    /// 首卷的相对偏移按传统 ZIP 约定从包含 4 字节分卷标记的原始卷首计算，
    /// 而虚拟流已经去掉了这 4 字节，所以首卷要减 4；其余卷直接加上该卷在
    /// 虚拟流中的起点。
    fn relative_to_virtual(&self, disk: u16, relative: u32, what: &str) -> Result<u64> {
        let disk = usize::from(disk);
        let start = *self
            .starts
            .get(disk)
            .ok_or_else(|| anyhow!("{what} 指向不存在的分卷 {disk}"))?;
        let end = self.end(disk);
        let relative = u64::from(relative);

        let position = if disk == 0 {
            if relative < SPLIT_MARKER_LEN {
                bail!("{what} 的相对偏移 {relative} 落在首卷 PK\\x07\\x08 标记内");
            }
            relative - SPLIT_MARKER_LEN
        } else {
            start
                .checked_add(relative)
                .ok_or_else(|| anyhow!("{what} 的偏移溢出"))?
        };

        if position < start || position >= end {
            bail!("{what} 的相对偏移 {relative} 超出分卷 {disk} 的数据范围");
        }
        Ok(position)
    }
}

/// EOCD 的固定字段。
struct Eocd {
    pos: u64,
    disk: u16,
    cd_disk: u16,
    entries_disk: u16,
    entries_total: u16,
    cd_size: u32,
    cd_offset: u32,
}

/// 从虚拟流末尾定位并解析唯一的 EOCD。
///
/// 只有注释长度恰好把记录送到虚拟流末尾的候选才算数。出现一个以上候选
/// （例如真实注释里藏了一个伪造 EOCD）时直接拒绝，避免“取最后一个签名”
/// 的歧义。
fn find_eocd<T: Read + Seek>(reader: &mut T, len: u64) -> Result<Eocd> {
    if len < EOCD_FIXED as u64 {
        bail!("虚拟流长度 {len} 不足以容纳 EOCD");
    }

    let scan_limit = u64::from(u16::MAX) + EOCD_FIXED as u64;
    let scan_start = len - len.min(scan_limit);
    let scan_len =
        usize::try_from(len - scan_start).context("EOCD 扫描窗口长度超出本机地址空间")?;
    let mut window = vec![0_u8; scan_len];
    read_at(reader, scan_start, &mut window)?;

    let mut candidate = None;
    for (index, signature) in window.windows(EOCD_SIG.len()).enumerate() {
        if signature != EOCD_SIG.as_slice() {
            continue;
        }
        if index + EOCD_FIXED > window.len() {
            break;
        }
        let comment_len = usize::from(le16(&window, index + 20));
        if index + EOCD_FIXED + comment_len != window.len() {
            continue;
        }
        if candidate.is_some() {
            bail!("虚拟流中存在多个以合法注释长度收尾的 EOCD，拒绝伪造或歧义记录");
        }
        candidate = Some(index);
    }

    let index = candidate.ok_or_else(|| anyhow!("虚拟流末尾没有注释长度恰好收尾的 EOCD"))?;
    let pos = scan_start + index as u64;
    let eocd = Eocd {
        pos,
        disk: le16(&window, index + 4),
        cd_disk: le16(&window, index + 6),
        entries_disk: le16(&window, index + 8),
        entries_total: le16(&window, index + 10),
        cd_size: le32(&window, index + 12),
        cd_offset: le32(&window, index + 16),
    };

    if eocd.disk == u16::MAX
        || eocd.cd_disk == u16::MAX
        || eocd.entries_disk == u16::MAX
        || eocd.entries_total == u16::MAX
        || eocd.cd_size == u32::MAX
        || eocd.cd_offset == u32::MAX
    {
        bail!("EOCD 含 Zip64/32 位哨兵值，拒绝 Zip64 分卷");
    }

    if pos >= ZIP64_LOCATOR_LEN {
        let mut signature = [0_u8; 4];
        read_at(reader, pos - ZIP64_LOCATOR_LEN, &mut signature)?;
        if signature == ZIP64_LOCATOR_SIG {
            bail!("EOCD 前存在 Zip64 定位记录，拒绝 Zip64 分卷");
        }
    }

    Ok(eocd)
}

/// 校验 extra field 的结构，并拒绝任何 Zip64 extra。
fn validate_extra(extra: &[u8], index: usize) -> Result<()> {
    let mut offset = 0_usize;
    while offset < extra.len() {
        if extra.len() - offset < 4 {
            bail!("中央目录项 {index} 的 extra field 在 {offset} 处截断");
        }
        let id = le16(extra, offset);
        let size = usize::from(le16(extra, offset + 2));
        let end = offset
            .checked_add(4)
            .and_then(|value| value.checked_add(size))
            .ok_or_else(|| anyhow!("中央目录项 {index} 的 extra field 长度溢出"))?;
        if end > extra.len() {
            bail!("中央目录项 {index} 的 extra field 越过声明长度");
        }
        if id == ZIP64_EXTRA_ID {
            bail!("中央目录项 {index} 含 Zip64 extra field，拒绝 Zip64 分卷");
        }
        offset = end;
    }
    Ok(())
}

/// 为传统 ZIP 分卷虚拟流生成单卷化补丁。
///
/// `reader` 是已经拼接好多卷、并且只跳过了首卷开头 4 字节标记的读取器；
/// `starts[i]` 是第 `i` 卷在该虚拟流中的起点（`starts[0] == 0`），`len` 是
/// 去标记后的总长度。返回值按虚拟绝对偏移升序排列，且任意两个补丁区间不
/// 重叠。函数只读解析，不会写入磁盘。
pub(super) fn patches<T: Read + Seek>(
    reader: &mut T,
    starts: &[u64],
    len: u64,
) -> anyhow::Result<Vec<(u64, Vec<u8>)>> {
    let layout = Layout::new(starts, len)?;
    let eocd = find_eocd(reader, len)?;
    let last_disk = starts.len() - 1;
    let last_disk_number = u16::try_from(last_disk).context("分卷数超出 u16 范围")?;

    if eocd.disk != last_disk_number {
        bail!(
            "EOCD 所在磁盘号为 {}，与实际最后一卷 {last_disk_number} 不一致：存在多余卷或错误磁盘号",
            eocd.disk
        );
    }
    if eocd.pos < starts[last_disk] {
        bail!(
            "EOCD 起点 {} 早于最后一卷起点 {}，分卷边界穿过 EOCD，拒绝歧义记录",
            eocd.pos,
            starts[last_disk]
        );
    }
    if eocd.cd_disk > eocd.disk {
        bail!(
            "EOCD 的中央目录起始磁盘 {} 大于 EOCD 所在磁盘 {}",
            eocd.cd_disk,
            eocd.disk
        );
    }
    if eocd.entries_disk > eocd.entries_total {
        bail!(
            "EOCD 的本磁盘条目数 {} 大于总条目数 {}",
            eocd.entries_disk,
            eocd.entries_total
        );
    }

    let cd_start = layout.relative_to_virtual(eocd.cd_disk, eocd.cd_offset, "中央目录起点")?;
    let cd_end = cd_start
        .checked_add(u64::from(eocd.cd_size))
        .ok_or_else(|| anyhow!("中央目录长度溢出"))?;
    if cd_end != eocd.pos {
        bail!(
            "中央目录区间 [{cd_start}, {cd_end}) 没有与 EOCD 起点 {} 精确衔接",
            eocd.pos
        );
    }

    let mut patches = Vec::new();
    let reserve = usize::from(eocd.entries_total)
        .saturating_mul(2)
        .saturating_add(2);
    patches
        .try_reserve(reserve)
        .map_err(|error| anyhow!("无法为补丁列表分配内存: {error}"))?;

    let mut cursor = cd_start;
    let mut entries_starting_on_last_disk = 0_u16;
    let mut records: Vec<descriptor::Record> = Vec::with_capacity(usize::from(eocd.entries_total));

    for index in 0..usize::from(eocd.entries_total) {
        let central_fixed_end = cursor
            .checked_add(CENTRAL_FIXED as u64)
            .ok_or_else(|| anyhow!("中央目录项 {index} 的偏移溢出"))?;
        if central_fixed_end > cd_end {
            bail!("中央目录项 {index} 在虚拟偏移 {cursor} 处截断");
        }

        let mut fixed = [0_u8; CENTRAL_FIXED];
        read_at(reader, cursor, &mut fixed)?;
        if !fixed.starts_with(&CENTRAL_SIG) {
            bail!("中央目录项 {index} 在虚拟偏移 {cursor} 处的签名不是 PK\\x01\\x02");
        }

        let flags = le16(&fixed, 8);
        let method = le16(&fixed, 10);
        let central_crc = le32(&fixed, 16);
        let compressed_size = le32(&fixed, 20);
        let uncompressed_size = le32(&fixed, 24);
        let name_len = le16(&fixed, 28);
        let extra_len = le16(&fixed, 30);
        let comment_len = le16(&fixed, 32);
        let disk_start = le16(&fixed, 34);
        let local_offset = le32(&fixed, 42);

        if flags & !ALLOWED_FLAGS != 0 {
            bail!("中央目录项 {index} 含不支持的标志位 0x{flags:04X}");
        }
        if !SUPPORTED_METHODS.contains(&method) {
            bail!("中央目录项 {index} 使用不支持的压缩方法 {method}");
        }
        if compressed_size == u32::MAX
            || uncompressed_size == u32::MAX
            || local_offset == u32::MAX
            || disk_start == u16::MAX
        {
            bail!("中央目录项 {index} 含 Zip64/32 位哨兵值，拒绝 Zip64 分卷");
        }

        let record_len = u64::from(name_len)
            .checked_add(u64::from(extra_len))
            .and_then(|value| value.checked_add(u64::from(comment_len)))
            .and_then(|value| value.checked_add(CENTRAL_FIXED as u64))
            .ok_or_else(|| anyhow!("中央目录项 {index} 的长度溢出"))?;
        let record_end = cursor
            .checked_add(record_len)
            .ok_or_else(|| anyhow!("中央目录项 {index} 的结束偏移溢出"))?;
        if record_end > cd_end {
            bail!("中央目录项 {index} 越过 EOCD 声明的中央目录长度");
        }

        let name_start = cursor + CENTRAL_FIXED as u64;
        let name = read_vec_at(reader, name_start, usize::from(name_len))?;
        let extra_start = name_start + u64::from(name_len);
        let extra = read_vec_at(reader, extra_start, usize::from(extra_len))?;
        validate_extra(&extra, index)?;

        let local_pos = layout.relative_to_virtual(
            disk_start,
            local_offset,
            &format!("中央目录项 {index} 的本地头偏移"),
        )?;
        if local_pos >= cd_start {
            bail!("中央目录项 {index} 的本地头起点 {local_pos} 落在中央目录内");
        }

        let local_fixed_end = local_pos
            .checked_add(LOCAL_FIXED as u64)
            .ok_or_else(|| anyhow!("中央目录项 {index} 的本地头偏移溢出"))?;
        if local_fixed_end > cd_start {
            bail!("中央目录项 {index} 的本地头固定部分越过中央目录起点");
        }

        let mut local = [0_u8; LOCAL_FIXED];
        read_at(reader, local_pos, &mut local)?;
        if !local.starts_with(&LOCAL_SIG) {
            bail!("中央目录项 {index} 的本地头签名不是 PK\\x03\\x04");
        }

        let local_flags = le16(&local, 6);
        let local_method = le16(&local, 8);
        let local_crc = le32(&local, 14);
        let local_compressed = le32(&local, 18);
        let local_uncompressed = le32(&local, 22);
        let local_name_len = le16(&local, 26);
        let local_extra_len = le16(&local, 28);

        if local_flags != flags {
            bail!("中央目录项 {index} 的本地头标志位与中央目录不一致");
        }
        if local_method != method {
            bail!("中央目录项 {index} 的本地头压缩方法与中央目录不一致");
        }
        if local_name_len != name_len {
            bail!("中央目录项 {index} 的本地头名称长度与中央目录不一致");
        }

        // bit 3：本地头的 CRC 与两个大小只允许写成零占位（含 Zip64 写法解析后
        // 为零）或与中央目录完全相等，其它非零矛盾一律拒绝。
        let placeholder = flags & descriptor::FLAG_DESCRIPTOR != 0;
        if placeholder {
            if local_crc != 0 && local_crc != central_crc {
                bail!(
                    "中央目录项 {index} 的本地头 CRC {local_crc:08x} 既不是零占位也不等于中央目录的 {central_crc:08x}，拒绝矛盾的数据描述符条目"
                );
            }
            if local_compressed != 0 && local_compressed != compressed_size {
                bail!(
                    "中央目录项 {index} 的本地头压缩大小 {local_compressed} 既不是零占位也不等于中央目录的 {compressed_size}，拒绝矛盾的数据描述符条目"
                );
            }
            if local_uncompressed != 0 && local_uncompressed != uncompressed_size {
                bail!(
                    "中央目录项 {index} 的本地头原始大小 {local_uncompressed} 既不是零占位也不等于中央目录的 {uncompressed_size}，拒绝矛盾的数据描述符条目"
                );
            }
        }

        let local_header_end = local_pos
            .checked_add(LOCAL_FIXED as u64)
            .and_then(|value| value.checked_add(u64::from(local_name_len)))
            .and_then(|value| value.checked_add(u64::from(local_extra_len)))
            .ok_or_else(|| anyhow!("中央目录项 {index} 的本地头长度溢出"))?;
        if local_header_end > cd_start {
            bail!("中央目录项 {index} 的本地头越过中央目录起点");
        }

        let local_name_start = local_pos + LOCAL_FIXED as u64;
        let local_name = read_vec_at(reader, local_name_start, usize::from(local_name_len))?;
        if local_name != name {
            bail!("中央目录项 {index} 的本地头名称与中央目录不一致");
        }
        let local_extra_start = local_name_start + u64::from(local_name_len);
        let local_extra = read_vec_at(reader, local_extra_start, usize::from(local_extra_len))?;
        validate_extra(&local_extra, index)?;

        let data_end = local_header_end
            .checked_add(u64::from(compressed_size))
            .ok_or_else(|| anyhow!("中央目录项 {index} 的压缩数据区长度溢出"))?;
        if data_end > cd_start {
            bail!("中央目录项 {index} 的压缩数据区越过中央目录起点");
        }

        // bit 3：描述符必须紧跟在实际数据末尾，字段逐项等于中央目录。传统分卷
        // 不接受 Zip64，因此描述符宽度固定为 32 位；候选结束位置在读完整个
        // 中央目录后再按本地头起点排序定案。
        let mut descriptor_ends = Vec::new();
        if placeholder {
            let expected = descriptor::Expected {
                crc: central_crc,
                compressed: u64::from(compressed_size),
                uncompressed: u64::from(uncompressed_size),
                zip64: false,
            };
            descriptor_ends = descriptor::read_descriptor(
                reader,
                data_end,
                &expected,
                cd_start,
                &format!("中央目录项 {index}"),
            )?;
        }
        records.push(descriptor::Record {
            index,
            header_start: local_pos,
            data_end,
            descriptor_ends,
        });

        if cursor >= starts[last_disk] {
            entries_starting_on_last_disk += 1;
        }

        patches.push((cursor + 34, vec![0, 0]));
        let local_pos_patch =
            u32::try_from(local_pos).context("本地头虚拟偏移超出传统 ZIP 32 位范围")?;
        patches.push((cursor + 42, local_pos_patch.to_le_bytes().to_vec()));

        cursor = record_end;
    }

    if cursor != cd_end {
        bail!("中央目录解析在虚拟偏移 {cursor} 处结束，而 EOCD 声明结束于 {cd_end}");
    }
    // 数据描述符必须精确衔接到下一条本地头或中央目录起点；多解、空隙、截断
    // 与覆盖一律拒绝。
    descriptor::verify_records(&mut records, cd_start, "分卷虚拟流")?;
    if eocd.entries_disk != eocd.entries_total && eocd.entries_disk != entries_starting_on_last_disk
    {
        bail!(
            "EOCD 的本磁盘条目数 {} 既不等于总条目数 {}，也不等于最后一卷上实际起始的中央目录项数 {}",
            eocd.entries_disk,
            eocd.entries_total,
            entries_starting_on_last_disk
        );
    }

    let total = eocd.entries_total.to_le_bytes();
    patches.push((eocd.pos + 4, vec![0, 0, 0, 0, total[0], total[1]]));
    let cd_start_patch =
        u32::try_from(cd_start).context("中央目录虚拟偏移超出传统 ZIP 32 位范围")?;
    patches.push((eocd.pos + 16, cd_start_patch.to_le_bytes().to_vec()));

    Ok(patches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use super::descriptor;

    const SPLIT: u64 = 38;

    struct Fixture {
        bytes: Vec<u8>,
        starts: Vec<u64>,
        len: u64,
        cd_start: u64,
        eocd_pos: u64,
        central_positions: Vec<u64>,
        local_positions: Vec<u64>,
    }

    fn local_record(name: &[u8], flags: u16, method: u16, data: &[u8], crc: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(LOCAL_FIXED + name.len() + data.len());
        out.extend_from_slice(&LOCAL_SIG);
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        out
    }

    fn central_record(
        name: &[u8],
        flags: u16,
        method: u16,
        crc: u32,
        size: u32,
        disk: u16,
        local_rel: u32,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(CENTRAL_FIXED + name.len());
        out.extend_from_slice(&CENTRAL_SIG);
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&disk.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&local_rel.to_le_bytes());
        out.extend_from_slice(name);
        out
    }

    fn eocd_record(
        disk: u16,
        cd_disk: u16,
        entries_disk: u16,
        entries_total: u16,
        cd_size: u32,
        cd_offset: u32,
        comment: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(EOCD_FIXED + comment.len());
        out.extend_from_slice(&EOCD_SIG);
        out.extend_from_slice(&disk.to_le_bytes());
        out.extend_from_slice(&cd_disk.to_le_bytes());
        out.extend_from_slice(&entries_disk.to_le_bytes());
        out.extend_from_slice(&entries_total.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    fn fixture_with_split(split: u64, comment: &[u8]) -> Fixture {
        let first_data = b"alpha";
        let second_data = b"bravo";
        let first_name = b"a.txt";
        let second_name = b"b.txt";
        let first_crc = crc32fast::hash(first_data);
        let second_crc = crc32fast::hash(second_data);

        let first_local = local_record(first_name, 0, 0, first_data, first_crc);
        let second_local = local_record(second_name, 0, 0, second_data, second_crc);
        let first_local_pos = 0_u64;
        let second_local_pos = first_local.len() as u64;
        let cd_start = (first_local.len() + second_local.len()) as u64;

        let disk_of = |position: u64| -> u16 { if position < split { 0 } else { 1 } };
        let rel_of = |position: u64| -> u32 {
            let relative = if position < split {
                position + SPLIT_MARKER_LEN
            } else {
                position - split
            };
            u32::try_from(relative).unwrap()
        };

        let first_central = central_record(
            first_name,
            0,
            0,
            first_crc,
            first_data.len() as u32,
            disk_of(first_local_pos),
            rel_of(first_local_pos),
        );
        let second_central = central_record(
            second_name,
            0,
            0,
            second_crc,
            second_data.len() as u32,
            disk_of(second_local_pos),
            rel_of(second_local_pos),
        );
        let central_positions = vec![cd_start, cd_start + first_central.len() as u64];
        let cd_size = (first_central.len() + second_central.len()) as u64;
        let eocd_pos = cd_start + cd_size;
        let entries_on_disk = u16::try_from(
            central_positions
                .iter()
                .filter(|position| **position >= split)
                .count(),
        )
        .unwrap();
        let eocd = eocd_record(
            1,
            disk_of(cd_start),
            entries_on_disk,
            2,
            u32::try_from(cd_size).unwrap(),
            rel_of(cd_start),
            comment,
        );

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&first_local);
        bytes.extend_from_slice(&second_local);
        bytes.extend_from_slice(&first_central);
        bytes.extend_from_slice(&second_central);
        bytes.extend_from_slice(&eocd);
        let len = bytes.len() as u64;

        Fixture {
            bytes,
            starts: vec![0, split],
            len,
            cd_start,
            eocd_pos,
            central_positions,
            local_positions: vec![first_local_pos, second_local_pos],
        }
    }

    fn fixture() -> Fixture {
        fixture_with_split(SPLIT, b"")
    }

    fn apply(stream: &mut [u8], patches: &[(u64, Vec<u8>)]) {
        let mut previous_end = 0_u64;
        for (offset, replacement) in patches {
            assert!(*offset >= previous_end, "补丁重叠或未按偏移排序");
            assert!(!replacement.is_empty(), "补丁不得为空");
            let start = usize::try_from(*offset).unwrap();
            let end = start.checked_add(replacement.len()).unwrap();
            assert!(end <= stream.len(), "补丁越过虚拟流末尾");
            stream[start..end].copy_from_slice(replacement);
            previous_end = *offset + replacement.len() as u64;
        }
    }

    fn patched_stream(fixture: &Fixture) -> Vec<u8> {
        let mut stream = fixture.bytes.clone();
        let list = {
            let mut reader = Cursor::new(stream.as_slice());
            patches(&mut reader, &fixture.starts, fixture.len).unwrap()
        };
        apply(&mut stream, &list);
        stream
    }

    fn error_text(fixture: &Fixture) -> String {
        let mut reader = Cursor::new(fixture.bytes.as_slice());
        let error = patches(&mut reader, &fixture.starts, fixture.len).unwrap_err();
        format!("{error:#}")
    }

    fn verify_two_entries(stream: Vec<u8>) {
        let mut archive = zip::ZipArchive::new(Cursor::new(stream)).unwrap();
        assert_eq!(archive.len(), 2);

        let mut first = Vec::new();
        archive
            .by_index(0)
            .unwrap()
            .read_to_end(&mut first)
            .unwrap();
        assert_eq!(first.as_slice(), &b"alpha"[..]);

        let mut second = Vec::new();
        archive
            .by_index(1)
            .unwrap()
            .read_to_end(&mut second)
            .unwrap();
        assert_eq!(second.as_slice(), &b"bravo"[..]);
    }

    #[test]
    fn patches_make_a_two_volume_archive_readable() {
        let fixture = fixture();
        let mut stream = fixture.bytes.clone();
        let list = {
            let mut reader = Cursor::new(stream.as_slice());
            patches(&mut reader, &fixture.starts, fixture.len).unwrap()
        };
        assert_eq!(list.len(), 6);
        apply(&mut stream, &list);
        verify_two_entries(stream);
    }

    #[test]
    fn patches_handle_central_directory_starting_on_first_volume() {
        let fixture = fixture_with_split(90, b"");
        assert_eq!(fixture.cd_start, 80);
        let stream = patched_stream(&fixture);
        let eocd = usize::try_from(fixture.eocd_pos).unwrap();
        assert_eq!(
            u16::from_le_bytes([stream[eocd + 8], stream[eocd + 9]]),
            2,
            "本磁盘条目数应被改成总数"
        );
        verify_two_entries(stream);
    }

    #[test]
    fn rejects_fake_eocd_inside_the_comment() {
        let fake = eocd_record(0, 0, 0, 0, 0, 0, b"");
        let fixture = fixture_with_split(SPLIT, &fake);
        let text = error_text(&fixture);
        assert!(text.contains("多个") && text.contains("EOCD"), "{text}");
    }

    #[test]
    fn rejects_zip64_sentinel_and_locator() {
        let mut sentinel = fixture();
        let eocd = usize::try_from(sentinel.eocd_pos).unwrap();
        sentinel.bytes[eocd + 10..eocd + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(error_text(&sentinel).contains("Zip64"));

        let mut locator = fixture();
        let locator_pos = usize::try_from(locator.eocd_pos - ZIP64_LOCATOR_LEN).unwrap();
        locator.bytes[locator_pos..locator_pos + 4].copy_from_slice(&ZIP64_LOCATOR_SIG);
        assert!(error_text(&locator).contains("Zip64"));
    }

    #[test]
    fn rejects_wrong_or_extra_disk_numbers() {
        let mut wrong_disk = fixture();
        let eocd = usize::try_from(wrong_disk.eocd_pos).unwrap();
        wrong_disk.bytes[eocd + 4..eocd + 6].copy_from_slice(&0_u16.to_le_bytes());
        assert!(error_text(&wrong_disk).contains("磁盘号"));

        let mut extra_volume = fixture();
        let extra_start = extra_volume.len - 1;
        extra_volume.starts.push(extra_start);
        assert!(error_text(&extra_volume).contains("磁盘号"));

        let mut bad_cd_disk = fixture();
        let eocd = usize::try_from(bad_cd_disk.eocd_pos).unwrap();
        bad_cd_disk.bytes[eocd + 6..eocd + 8].copy_from_slice(&2_u16.to_le_bytes());
        assert!(error_text(&bad_cd_disk).contains("起始磁盘"));
    }

    #[test]
    fn rejects_bad_volume_boundaries() {
        let mut overlapping = fixture();
        overlapping.starts = vec![0, SPLIT, SPLIT];
        assert!(error_text(&overlapping).contains("不连续"));

        let mut first_not_zero = fixture();
        first_not_zero.starts = vec![1, SPLIT];
        assert!(error_text(&first_not_zero).contains("起点必须为 0"));

        let mut empty_last_volume = fixture();
        let empty_len = empty_last_volume.len;
        empty_last_volume.starts = vec![0, empty_len];
        assert!(error_text(&empty_last_volume).contains("不小于虚拟流长度"));

        let mut too_few = fixture();
        too_few.starts = vec![0];
        assert!(error_text(&too_few).contains("至少需要两卷"));
    }

    #[test]
    fn rejects_cd_length_that_does_not_meet_eocd() {
        let mut fixture = fixture();
        let eocd = usize::try_from(fixture.eocd_pos).unwrap();
        let size_byte = fixture.bytes[eocd + 12];
        fixture.bytes[eocd + 12] = size_byte.wrapping_add(1);
        assert!(error_text(&fixture).contains("衔接"));
    }

    #[test]
    fn rejects_central_directory_entry_overrun() {
        let mut fixture = fixture();
        let central = usize::try_from(fixture.central_positions[0]).unwrap();
        fixture.bytes[central + 28..central + 30].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(error_text(&fixture).contains("中央目录项 0"));
    }

    #[test]
    fn rejects_bad_local_signature_and_name() {
        let mut signature = fixture();
        signature.bytes[0..4].copy_from_slice(b"BAD!");
        assert!(error_text(&signature).contains("本地头签名"));

        let mut name = fixture();
        let central = usize::try_from(name.central_positions[0]).unwrap();
        name.bytes[central + CENTRAL_FIXED] = b'b';
        assert!(error_text(&name).contains("名称"));
    }

    #[test]
    fn rejects_local_header_flag_or_method_mismatch() {
        let mut flags = fixture();
        let central = usize::try_from(flags.central_positions[0]).unwrap();
        flags.bytes[central + 8..central + 10].copy_from_slice(&0x0800_u16.to_le_bytes());
        assert!(error_text(&flags).contains("标志位"));

        let mut method = fixture();
        let central = usize::try_from(method.central_positions[0]).unwrap();
        let local = usize::try_from(method.local_positions[0]).unwrap();
        method.bytes[central + 10..central + 12].copy_from_slice(&9_u16.to_le_bytes());
        method.bytes[local + 8..local + 10].copy_from_slice(&9_u16.to_le_bytes());
        assert!(error_text(&method).contains("压缩方法"));
    }

    #[test]
    fn rejects_encryption_and_other_unsupported_flags() {
        let mut fixture = fixture();
        let central = usize::try_from(fixture.central_positions[0]).unwrap();
        let local = usize::try_from(fixture.local_positions[0]).unwrap();
        fixture.bytes[central + 8..central + 10].copy_from_slice(&1_u16.to_le_bytes());
        fixture.bytes[local + 6..local + 8].copy_from_slice(&1_u16.to_le_bytes());
        assert!(error_text(&fixture).contains("不支持的标志位"));
    }

    #[test]
    fn rejects_entries_on_disk_mismatch() {
        let mut fixture = fixture();
        let eocd = usize::try_from(fixture.eocd_pos).unwrap();
        fixture.bytes[eocd + 8..eocd + 10].copy_from_slice(&1_u16.to_le_bytes());
        assert!(error_text(&fixture).contains("本磁盘条目数"));
    }

    #[test]
    fn rejects_local_offset_beyond_its_disk() {
        let mut fixture = fixture();
        let central = usize::try_from(fixture.central_positions[1]).unwrap();
        fixture.bytes[central + 42..central + 46].copy_from_slice(&(u32::MAX - 15).to_le_bytes());
        assert!(error_text(&fixture).contains("超出分卷"));
    }

    #[test]
    fn rejects_truncated_or_unaligned_eocd() {
        let mut truncated = fixture();
        truncated.bytes.pop();
        truncated.len -= 1;
        assert!(error_text(&truncated).contains("EOCD"));

        let mut unaligned = fixture();
        let eocd = usize::try_from(unaligned.eocd_pos).unwrap();
        unaligned.bytes[eocd + 20..eocd + 22].copy_from_slice(&1_u16.to_le_bytes());
        assert!(error_text(&unaligned).contains("EOCD"));
    }

    #[test]
    fn rejects_offsets_above_four_gibibytes() {
        let mut reader = Cursor::new(Vec::<u8>::new());
        let error = patches(&mut reader, &[0, 1], u64::from(u32::MAX) + 1).unwrap_err();
        assert!(error.to_string().contains("4 GiB"), "{error}");
    }

    /// 真实 Bandizip 两卷样本（`NEWZIP_V7_FIXTURES` 下的 `puzzle.z01` +
    /// `puzzle.zip`）：首卷 65536 字节、两卷合计 117433 字节。去掉首卷开头
    /// 4 字节后应用补丁，`ZipArchive` 应解出三张 PNG，并与同目录原图逐字节
    /// 一致。
    #[test]
    #[ignore = "需要 NEWZIP_V7_FIXTURES 中的 Bandizip 两卷样例 puzzle.z01 + puzzle.zip"]
    fn real_bandizip_two_volume_sample_matches_pngs() {
        let Some(directory) = std::env::var_os("NEWZIP_V7_FIXTURES") else {
            eprintln!("跳过：未设置 NEWZIP_V7_FIXTURES");
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        let first_path = directory.join("puzzle.z01");
        let last_path = directory.join("puzzle.zip");
        assert!(first_path.is_file(), "缺少样例 {}", first_path.display());
        assert!(last_path.is_file(), "缺少样例 {}", last_path.display());

        let first_volume = std::fs::read(&first_path).unwrap();
        let last_volume = std::fs::read(&last_path).unwrap();
        assert_eq!(first_volume.len(), 65_536, "样例首卷长度应为 65536");
        assert_eq!(
            first_volume.len() + last_volume.len(),
            117_433,
            "样例两卷总长应为 117433"
        );
        assert!(
            first_volume.starts_with(b"PK\x07\x08"),
            "首卷应以分卷标记开头"
        );

        let mut stream = first_volume[4..].to_vec();
        stream.extend_from_slice(&last_volume);
        let len = stream.len() as u64;
        assert_eq!(len, 117_429, "去掉首 4 字节后总长应为 117429");
        let starts = [0_u64, (first_volume.len() - 4) as u64];

        let list = {
            let mut reader = Cursor::new(stream.as_slice());
            patches(&mut reader, &starts, len).unwrap()
        };
        apply(&mut stream, &list);

        let mut archive = zip::ZipArchive::new(Cursor::new(stream)).unwrap();
        let mut compared = 0_usize;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            let Some(file_name) = std::path::Path::new(&name).file_name() else {
                continue;
            };
            if !file_name
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".png")
            {
                continue;
            }
            let original_path = directory.join(std::path::Path::new(file_name));
            assert!(
                original_path.is_file(),
                "缺少原图 {}",
                original_path.display()
            );
            let original = std::fs::read(original_path).unwrap();
            let mut actual = Vec::new();
            entry.read_to_end(&mut actual).unwrap();
            assert_eq!(actual, original, "条目 {name} 与原图不一致");
            compared += 1;
        }
        assert_eq!(compared, 3, "样例应含三张 PNG");
    }

    /// bit 3 条目的本地头：CRC 与大小写零占位，数据后紧跟描述符，
    /// `omitted` 指定从描述符末尾省略的字节数（模拟截断）。
    fn local_record_descriptor(
        name: &[u8],
        data: &[u8],
        crc: u32,
        signature: bool,
        omitted: usize,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&LOCAL_SIG);
        out.extend_from_slice(&20_u16.to_le_bytes()); // 解压所需版本
        out.extend_from_slice(&descriptor::FLAG_DESCRIPTOR.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // 压缩方法：Stored
        out.extend_from_slice(&0_u16.to_le_bytes()); // 修改时间
        out.extend_from_slice(&0_u16.to_le_bytes()); // 修改日期
        out.extend_from_slice(&0_u32.to_le_bytes()); // CRC 零占位
        out.extend_from_slice(&0_u32.to_le_bytes()); // 压缩大小零占位
        out.extend_from_slice(&0_u32.to_le_bytes()); // 原始大小零占位
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // 局部 extra
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        if signature {
            out.extend_from_slice(&descriptor::DESCRIPTOR_SIG);
        }
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        if omitted > 0 {
            out.truncate(out.len() - omitted);
        }
        out
    }

    /// 单条目 bit 3 夹具：本地头与描述符都在首卷，中央目录与 EOCD 在末卷。
    fn descriptor_fixture(signature: bool, crc: u32, omitted: usize) -> Fixture {
        let data = b"alpha";
        let local = local_record_descriptor(b"a.txt", data, crc, signature, omitted);
        let split = local.len() as u64;
        let central = central_record(
            b"a.txt",
            descriptor::FLAG_DESCRIPTOR,
            0,
            crc,
            data.len() as u32,
            0,
            u32::try_from(SPLIT_MARKER_LEN).unwrap(),
        );
        let cd_start = local.len() as u64;
        let cd_size = central.len() as u64;
        let eocd_pos = cd_start + cd_size;
        let eocd = eocd_record(1, 1, 1, 1, u32::try_from(cd_size).unwrap(), 0, b"");
        let mut bytes = local;
        bytes.extend_from_slice(&central);
        bytes.extend_from_slice(&eocd);
        let len = bytes.len() as u64;
        Fixture {
            bytes,
            starts: vec![0, split],
            len,
            cd_start,
            eocd_pos,
            central_positions: vec![cd_start],
            local_positions: vec![0],
        }
    }

    #[test]
    fn descriptor_entries_are_accepted() {
        for signature in [false, true] {
            let fixture = descriptor_fixture(signature, crc32fast::hash(b"alpha"), 0);
            let mut stream = fixture.bytes.clone();
            let list = {
                let mut reader = Cursor::new(stream.as_slice());
                patches(&mut reader, &fixture.starts, fixture.len)
                    .unwrap_or_else(|error| panic!("signature={signature}：{error:#}"))
            };
            assert!(!list.is_empty(), "必须生成单卷化补丁");
            apply(&mut stream, &list);
        }
    }

    /// 无签名且 CRC 恰好等于签名值时不能被当成假签名。
    #[test]
    fn descriptor_crc_equal_to_the_signature_is_accepted() {
        let crc = u32::from_le_bytes(descriptor::DESCRIPTOR_SIG);
        for signature in [false, true] {
            let fixture = descriptor_fixture(signature, crc, 0);
            let mut reader = Cursor::new(fixture.bytes.as_slice());
            patches(&mut reader, &fixture.starts, fixture.len)
                .unwrap_or_else(|error| panic!("signature={signature}：{error:#}"));
        }
    }

    #[test]
    fn descriptor_entries_reject_contradictions_and_truncation() {
        let good = crc32fast::hash(b"alpha");

        // 中央目录的 CRC 与描述符不一致。
        let mut fixture = descriptor_fixture(false, good, 0);
        let central = usize::try_from(fixture.central_positions[0]).unwrap();
        fixture.bytes[central + 16..central + 20].copy_from_slice(&(good ^ 1).to_le_bytes());
        let text = error_text(&fixture);
        assert!(text.contains("描述符"), "{text}");

        // 本地头 CRC 既不是零占位也不等于中央目录。
        let mut fixture = descriptor_fixture(false, good, 0);
        fixture.bytes[14..18].copy_from_slice(&(good ^ 0xFFFF_FFFF).to_le_bytes());
        let text = error_text(&fixture);
        assert!(text.contains("本地头 CRC"), "{text}");

        // 描述符被截断 4 字节：必须报截断而不是猜测。
        let fixture = descriptor_fixture(false, good, 4);
        let text = error_text(&fixture);
        assert!(text.contains("截断"), "{text}");

        // 描述符缺失（整段被省掉）。
        let fixture = descriptor_fixture(false, good, 12);
        let text = error_text(&fixture);
        assert!(text.contains("缺少数据描述符"), "{text}");
    }
}
