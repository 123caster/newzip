//! 达到 Zip64 尺寸的传统 ZIP 分卷（`.z01`、`.z02`、…、`.zip`）的只读尾部合成。
//!
//! 上层已经把各卷按顺序拼成一个只读的虚拟流，并且只跳过了首卷开头的
//! `PK\x07\x08` 分卷标记；其余字节原样保留。`starts[i]` 是第 `i` 卷在该虚拟流
//! 中的起点（`starts[0] == 0`），`len` 是去标记后的虚拟总长度。
//!
//! 传统分卷里中央目录项记录的是“磁盘号 + 该磁盘内的相对本地头偏移”，EOCD
//! 记录的是“相对中央目录起始磁盘的偏移”。当整组超过 4 GiB 时，这些相对
//! 偏移既不能直接当作虚拟流绝对偏移，32 位 EOCD 也放不下真实值，因此本模块
//! 只读地解析尾部，并交给调用方一段可以替换 `[原始中央目录起点, 虚拟流末尾)`
//! 的字节：
//!
//! * 单卷中央目录：每项的磁盘号改为 0，本地头偏移改为虚拟流中的绝对偏移，
//!   `0x0001` extra 按哨兵字段重新组装，其余名称字节、其它 extra、注释、
//!   版本、时间、属性逐字节保留；
//! * 新的 Zip64 EOCD、Zip64 定位记录与 32 位 EOCD：条数、中央目录大小与偏移
//!   都写成单卷真值，定位记录指向真正的 Zip64 EOCD，32 位 EOCD 只保留哨兵值。
//!
//! 本地头与压缩数据的位置一概不动，所以合成流的第一个本地头仍在偏移 0，
//! `zip` 读取器的 `offset()` 为 0，`reclaim_plan` 的“无前置数据”约束继续成立，
//! 返回的中央目录起点也仍是原来的虚拟起点。
//!
//! 解析是严格且只读的：EOCD 必须在虚拟流末尾唯一且注释长度精确收尾，磁盘号、
//! 条数、中央目录长度必须与实际分卷边界和实际解析结果一致；有定位记录时逐项
//! 交叉核对 32 位 EOCD 的非哨兵字段、Zip64 EOCD 的签名/长度/卷号/相对偏移，
//! 定位记录声明的卷数必须精确等于实际卷数（0xFFFFFFFF 与 0xFFFF 都不是卷数
//! 哨兵），Zip64 EOCD 只接受明确的 44 字节记录体；EOCD 的磁盘号哨兵 0xFFFF
//! 只允许在定位记录与 Zip64 记录严格核对出实际末卷时出现，没有定位记录时一律
//! 拒绝；没有定位记录时要求 32 位 EOCD 全是真值，本磁盘条目数必须严格等于
//! 最后一卷上真正起始的目录项数，不接受“写总数”的宽松写法。每个中央
//! 目录项按哨兵读取 Zip64 extra，拒绝重复、截断、长度不符或残留字节；本地头
//! 的标志、方法、名称、长度、CRC、局部 extra 与压缩数据范围必须自洽，加密、
//! Store/Deflate 以外的方法、重复本地头偏移、区间重叠以及第一个本地头不在
//! 偏移 0 的布局全部拒绝。条目数上限 100 万，中央目录与合成尾部各上限
//! 128 MiB，所有长度都先检查再分配，不会因不可信字段做巨额分配。
//!
//! 通用标志位 bit 3（数据描述符）是允许的，但必须严格自洽：本地头的 CRC 与两个
//! 大小只允许写成零占位（Zip64 本地头写 `0xFFFFFFFF` 时对应 `0x0001` extra 的
//! 两项也必须是 0）或与中央目录完全相等，任何其它非零矛盾都拒绝；未置 bit 3 时
//! 仍按原来的严格相等校验。带描述符的条目由共享的 [`super::descriptor`] 在实际
//! 压缩数据末尾精确解析（可选签名 `PK\x07\x08`，长度宽度只由该条目自己的大小
//! 字段决定，不会因为整包用了 Zip64 目录就当作 64 位），并逐项核对中央目录的
//! CRC 与两个长度。只有读完整个中央目录、拿到全部本地头起点之后，才按本地头
//! 起点排序，要求每个描述符**精确**衔接到下一条本地头或中央目录起点：多解、
//! 截断、越界、空隙与覆盖一律拒绝。描述符不计入可回收区间，压缩数据范围仍然
//! 只包含 payload。

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Seek, SeekFrom};

use super::descriptor;

/// 首卷开头、已被上层读取器跳过的分卷标记 `PK\x07\x08`。
const SPLIT_MARKER_LEN: u64 = 4;
/// EOCD 签名。
const EOCD_SIG: [u8; 4] = *b"PK\x05\x06";
/// Zip64 EOCD 定位记录签名。
const ZIP64_LOCATOR_SIG: [u8; 4] = *b"PK\x06\x07";
/// Zip64 EOCD 签名。
const ZIP64_EOCD_SIG: [u8; 4] = *b"PK\x06\x06";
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
/// Zip64 EOCD 记录体固定长度（不含签名与记录长度字段）。
const ZIP64_EOCD_BODY: u64 = 44;
/// Zip64 EOCD 整条固定长度：签名 4 + 记录长度 8 + 记录体 44。
const ZIP64_EOCD_FIXED: u64 = 12 + ZIP64_EOCD_BODY;
/// Zip64 extra field 的 header id。
const ZIP64_EXTRA_ID: u16 = 0x0001;
/// 16 位字段的 Zip64 哨兵值。
const U16_SENTINEL: u16 = u16::MAX;
/// 32 位字段的 Zip64 哨兵值。
const U32_SENTINEL: u32 = u32::MAX;
/// 允许的通用标志位：压缩选项（1/2）、数据描述符（3）与 UTF-8 名称（11）。
///
/// 加密（0）、强加密与掩码头等一律拒绝。bit 3 打开后描述符会被严格核对，
/// 见模块文档。
const ALLOWED_FLAGS: u16 = 0x080E;
/// 支持的压缩方法：Stored。
const METHOD_STORED: u16 = 0;
/// 支持的压缩方法：Deflated。
const METHOD_DEFLATED: u16 = 8;
/// 中央目录项数上限，与解压侧一致。
const MAX_ENTRIES: usize = 1_000_000;
/// 原始中央目录长度上限（128 MiB）。
const MAX_CD: u64 = 128 * 1024 * 1024;
/// 合成尾部长度上限（128 MiB）。
const MAX_TAIL: usize = 128 * 1024 * 1024;
/// 合成 Zip64 记录时声明的“需要的版本”。
const VERSION_ZIP64: u16 = 45;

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

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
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
        if starts[0] != 0 {
            bail!("首卷在虚拟流中的起点必须为 0，实际为 {}", starts[0]);
        }
        u16::try_from(starts.len() - 1)
            .ok()
            .filter(|disk| *disk != U16_SENTINEL)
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

    /// 分卷 `disk` 在虚拟流中的 `[起点, 结束)`。
    fn volume_range(&self, disk: u16, what: &str) -> Result<(u64, u64)> {
        let index = usize::from(disk);
        let start = *self
            .starts
            .get(index)
            .ok_or_else(|| anyhow!("{what} 指向不存在的分卷 {disk}"))?;
        Ok((start, self.end(index)))
    }

    /// 把“磁盘号 + 该磁盘内相对偏移”转换成虚拟流绝对偏移。
    ///
    /// 首卷的相对偏移按传统 ZIP 约定从包含 4 字节分卷标记的原始卷首计算，
    /// 而虚拟流已经去掉了这 4 字节，所以首卷要减 4；其余卷直接加上该卷在
    /// 虚拟流中的起点。两种结果都必须落在该卷的数据范围内。
    fn relative_to_virtual(&self, disk: u16, relative: u64, what: &str) -> Result<u64> {
        let (start, end) = self.volume_range(disk, what)?;
        let position = if disk == 0 {
            relative.checked_sub(SPLIT_MARKER_LEN).ok_or_else(|| {
                anyhow!("{what} 的相对偏移 {relative} 落在首卷 PK\\x07\\x08 标记内")
            })?
        } else {
            start
                .checked_add(relative)
                .ok_or_else(|| anyhow!("{what} 的偏移溢出"))?
        };
        // `relative_to_virtual` 只处理磁盘内相对偏移，绝不把其它卷的相对值
        // 直接当全局偏移使用。
        if position < start || position >= end {
            bail!("{what} 的磁盘 {disk} 相对偏移 {relative} 超出该卷的数据范围 [{start}, {end})");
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
    comment: Vec<u8>,
}

/// 从虚拟流末尾定位并解析唯一的 EOCD。
///
/// 只有注释长度恰好把记录送到虚拟流末尾的候选才算数。出现一个以上候选
/// （例如真实注释里藏了一个伪造 EOCD）时直接拒绝，避免“取最后一个签名”
/// 的歧义。哨兵值本身在这里被接受：真实长度超过 4 GiB 的分卷组里，常规
/// EOCD 既可能写哨兵，也可能（如 Bandizip）照实写 32 位真值。
fn find_eocd<T: Read + Seek>(reader: &mut T, len: u64) -> Result<Eocd> {
    if len < EOCD_FIXED as u64 {
        bail!("虚拟流长度 {len} 不足以容纳 EOCD");
    }

    let scan_limit = u64::from(U16_SENTINEL) + EOCD_FIXED as u64;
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
    let comment_start = index + EOCD_FIXED;
    let comment_end = comment_start + usize::from(le16(&window, index + 20));
    Ok(Eocd {
        pos: scan_start + u64::try_from(index).context("EOCD 偏移超出 64 位范围")?,
        disk: le16(&window, index + 4),
        cd_disk: le16(&window, index + 6),
        entries_disk: le16(&window, index + 8),
        entries_total: le16(&window, index + 10),
        cd_size: le32(&window, index + 12),
        cd_offset: le32(&window, index + 16),
        comment: window[comment_start..comment_end].to_vec(),
    })
}

/// 单卷化后的中央目录定位信息（64 位真值）。
struct Directory {
    cd_disk: u64,
    cd_offset: u64,
    cd_size: u64,
    entries_disk: u64,
    entries_total: u64,
    /// 中央目录之后那条记录的起点：有定位记录时是 Zip64 EOCD，否则是 EOCD。
    end: u64,
}

/// 32 位 EOCD 字段与 64 位真值的一致性：非哨兵值必须完全相等。
fn check16(field: u16, truth: u64, what: &str) -> Result<()> {
    if field != U16_SENTINEL && u64::from(field) != truth {
        bail!("{what} 为 {field}，与 Zip64 EOCD 的 64 位真值 {truth} 不一致");
    }
    Ok(())
}

/// 32 位 EOCD 字段与 64 位真值的一致性：非哨兵值必须完全相等。
fn check32(field: u32, truth: u64, what: &str) -> Result<()> {
    if field != U32_SENTINEL && u64::from(field) != truth {
        bail!("{what} 为 {field}，与 Zip64 EOCD 的 64 位真值 {truth} 不一致");
    }
    Ok(())
}

/// 解析 EOCD 前的 Zip64 定位记录与它指向的 Zip64 EOCD，并与 32 位 EOCD 交叉核对。
fn parse_zip64<T: Read + Seek>(
    reader: &mut T,
    layout: &Layout,
    locator_pos: u64,
    last_disk: u16,
    eocd: &Eocd,
) -> Result<Directory> {
    let mut locator = [0_u8; ZIP64_LOCATOR_LEN as usize];
    read_at(reader, locator_pos, &mut locator)?;
    if !locator.starts_with(&ZIP64_LOCATOR_SIG) {
        bail!("EOCD 前的 20 字节不是 Zip64 定位记录签名");
    }
    let locator_disk = le32(&locator, 4);
    let record_offset = le64(&locator, 8);
    let total_disks = le32(&locator, 16);

    if locator_disk != u32::from(last_disk) {
        bail!("Zip64 定位记录指向磁盘 {locator_disk}，与实际最后一卷 {last_disk} 不一致");
    }
    // 卷数必须精确等于实际卷组大小：0xFFFFFFFF 与 0xFFFF 是“未知/无意义”的
    // 32 位写法而不是卷数哨兵，拿它们豁免会让缺卷或多卷的组蒙混过关。
    let volumes = u32::try_from(layout.starts.len()).context("分卷数超出 32 位范围")?;
    if total_disks != volumes {
        bail!(
            "Zip64 定位记录声明共 {total_disks} 卷，与实际 {volumes} 卷不一致：存在多余或缺失的卷"
        );
    }

    // 定位记录里的偏移同样是“最后磁盘内相对偏移”。
    let record_pos = layout.relative_to_virtual(last_disk, record_offset, "Zip64 EOCD 偏移")?;
    let mut fixed = [0_u8; 12];
    read_at(reader, record_pos, &mut fixed)?;
    if !fixed.starts_with(&ZIP64_EOCD_SIG) {
        bail!("Zip64 定位记录指向的偏移 {record_pos} 处不是 Zip64 EOCD 签名");
    }
    let record_size = le64(&fixed, 4);
    // 只支持明确的 44 字节记录体：更长的“扩展记录”无法在本模块里完整解释，
    // 静默丢掉多出来的字节等于放弃校验，因此必须整体拒绝。
    if record_size != ZIP64_EOCD_BODY {
        bail!(
            "Zip64 EOCD 记录体长度为 {record_size}，只支持明确的 {ZIP64_EOCD_BODY} 字节记录体，拒绝更长的扩展记录；扩展 Zip64 结束记录不支持省空间解压，请改用普通解压（普通解压不会删除原包）"
        );
    }
    let record_end = record_pos
        .checked_add(ZIP64_EOCD_FIXED)
        .ok_or_else(|| anyhow!("Zip64 EOCD 长度溢出"))?;
    if record_end != locator_pos {
        bail!("Zip64 EOCD 结束于 {record_end}，没有与定位记录起点 {locator_pos} 精确衔接");
    }

    let mut body = [0_u8; ZIP64_EOCD_BODY as usize];
    read_at(reader, record_pos + 12, &mut body)?;
    let disk = le32(&body, 4);
    let cd_disk = le32(&body, 8);
    let entries_disk = le64(&body, 12);
    let entries_total = le64(&body, 20);
    let cd_size = le64(&body, 28);
    let cd_offset = le64(&body, 36);

    if disk != u32::from(last_disk) {
        bail!("Zip64 EOCD 的磁盘号为 {disk}，与实际最后一卷 {last_disk} 不一致");
    }
    if cd_disk > disk {
        bail!("Zip64 EOCD 的中央目录起始磁盘 {cd_disk} 大于记录所在磁盘 {disk}");
    }
    if entries_disk > entries_total {
        bail!("Zip64 EOCD 的本磁盘条目数 {entries_disk} 大于总条目数 {entries_total}");
    }

    // 常规 EOCD 与 64 位记录必须描述同一份中央目录。
    check16(eocd.disk, u64::from(disk), "EOCD 磁盘号")?;
    check16(eocd.cd_disk, u64::from(cd_disk), "EOCD 中央目录起始磁盘")?;
    check16(eocd.entries_disk, entries_disk, "EOCD 本磁盘条目数")?;
    check16(eocd.entries_total, entries_total, "EOCD 总条目数")?;
    check32(eocd.cd_size, cd_size, "EOCD 中央目录大小")?;
    check32(eocd.cd_offset, cd_offset, "EOCD 中央目录相对偏移")?;

    Ok(Directory {
        cd_disk: u64::from(cd_disk),
        cd_offset,
        cd_size,
        entries_disk,
        entries_total,
        end: record_pos,
    })
}

/// 拆分 extra field：返回唯一的 Zip64 负载与其他 extra 的原样字节。
fn split_extra<'a>(
    extra: &'a [u8],
    index: usize,
    what: &str,
) -> Result<(Option<&'a [u8]>, Vec<u8>)> {
    let mut zip64 = None;
    let mut others = Vec::new();
    let mut at = 0_usize;
    while at < extra.len() {
        if extra.len() - at < 4 {
            bail!("{what} {index} 的 extra field 在 {at} 处截断");
        }
        let id = le16(extra, at);
        let size = usize::from(le16(extra, at + 2));
        let end = at
            .checked_add(4)
            .and_then(|value| value.checked_add(size))
            .ok_or_else(|| anyhow!("{what} {index} 的 extra field 长度溢出"))?;
        if end > extra.len() {
            bail!("{what} {index} 的 extra field 越过声明长度");
        }
        if id == ZIP64_EXTRA_ID {
            if zip64.is_some() {
                bail!("{what} {index} 含重复的 Zip64 extra field，拒绝歧义记录");
            }
            zip64 = Some(&extra[at + 4..end]);
        } else {
            others.extend_from_slice(&extra[at..end]);
        }
        at = end;
    }
    Ok((zip64, others))
}

fn next_u64(payload: &[u8], at: &mut usize, index: usize) -> Result<u64> {
    let end = at
        .checked_add(8)
        .ok_or_else(|| anyhow!("Zip64 extra 偏移溢出"))?;
    let bytes = payload
        .get(*at..end)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的 Zip64 extra 被截断"))?;
    let mut value = [0_u8; 8];
    value.copy_from_slice(bytes);
    *at = end;
    Ok(u64::from_le_bytes(value))
}

fn next_u32(payload: &[u8], at: &mut usize, index: usize) -> Result<u32> {
    let end = at
        .checked_add(4)
        .ok_or_else(|| anyhow!("Zip64 extra 偏移溢出"))?;
    let bytes = payload
        .get(*at..end)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的 Zip64 extra 被截断"))?;
    let mut value = [0_u8; 4];
    value.copy_from_slice(bytes);
    *at = end;
    Ok(u32::from_le_bytes(value))
}

/// 中央目录项的 64 位真值。
struct Truths {
    uncompressed: u64,
    compressed: u64,
    local_offset: u64,
    disk: u16,
    /// 该条目是否用 64 位大小字段（文件级 Zip64，即大小字段是哨兵并由
    /// `0x0001` extra 承载，或真实值超过 32 位）。数据描述符的长度宽度只由
    /// 它决定，整包用了 Zip64 目录不等于每个文件都是 64 位。
    zip64_sizes: bool,
}

/// 按 32 位哨兵字段解析中央目录项的 Zip64 extra，返回 64 位真值与其他 extra。
fn resolve_central(item: &Central, index: usize) -> Result<(Truths, Vec<u8>)> {
    let compressed_field = le32(&item.fixed, 20);
    let uncompressed_field = le32(&item.fixed, 24);
    let disk_field = le16(&item.fixed, 34);
    let offset_field = le32(&item.fixed, 42);

    let mut need = 0_usize;
    for sentinel in [
        uncompressed_field == U32_SENTINEL,
        compressed_field == U32_SENTINEL,
        offset_field == U32_SENTINEL,
    ] {
        if sentinel {
            need += 8;
        }
    }
    if disk_field == U16_SENTINEL {
        need += 4;
    }

    let (zip64, others) = split_extra(&item.extra, index, "中央目录项")?;
    let payload = match zip64 {
        Some(payload) => {
            if payload.len() != need {
                bail!(
                    "中央目录项 {index} 的 Zip64 extra 长度为 {}，按 32 位哨兵字段应恰好为 {need} 字节",
                    payload.len()
                );
            }
            payload
        }
        None => {
            if need != 0 {
                bail!("中央目录项 {index} 含 32 位哨兵值却没有 Zip64 extra field");
            }
            &[][..]
        }
    };

    // 字段顺序固定：原始大小、压缩大小、本地头偏移、磁盘号，且只为哨兵字段出现。
    let mut at = 0_usize;
    let uncompressed = if uncompressed_field == U32_SENTINEL {
        next_u64(payload, &mut at, index)?
    } else {
        u64::from(uncompressed_field)
    };
    let compressed = if compressed_field == U32_SENTINEL {
        next_u64(payload, &mut at, index)?
    } else {
        u64::from(compressed_field)
    };
    let local_offset = if offset_field == U32_SENTINEL {
        next_u64(payload, &mut at, index)?
    } else {
        u64::from(offset_field)
    };
    let disk = if disk_field == U16_SENTINEL {
        let value = next_u32(payload, &mut at, index)?;
        u16::try_from(value)
            .map_err(|_| anyhow!("中央目录项 {index} 的 Zip64 磁盘号 {value} 超出 16 位范围"))?
    } else {
        disk_field
    };
    if at != payload.len() {
        bail!(
            "中央目录项 {index} 的 Zip64 extra 还有 {} 字节无法解释",
            payload.len() - at
        );
    }

    // 描述符宽度只看该条目自己的大小字段：任一大小写哨兵、或真实值超过 32 位
    // 即为 Zip64；只为本地头偏移引入的 Zip64 extra 不会让描述符变宽。
    let zip64_sizes = compressed_field == U32_SENTINEL
        || uncompressed_field == U32_SENTINEL
        || compressed > u64::from(U32_SENTINEL)
        || uncompressed > u64::from(U32_SENTINEL);

    Ok((
        Truths {
            uncompressed,
            compressed,
            local_offset,
            disk,
            zip64_sizes,
        },
        others,
    ))
}

/// 已读取的中央目录项：固定部分、名称、extra、注释。
struct Central {
    fixed: [u8; CENTRAL_FIXED],
    name: Vec<u8>,
    extra: Vec<u8>,
    comment: Vec<u8>,
}

/// 从内存中的中央目录字节解析一项，返回该项与下一项的起始下标。
fn read_central(cd: &[u8], at: usize, index: usize) -> Result<(Central, usize)> {
    let fixed_end = at
        .checked_add(CENTRAL_FIXED)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的偏移溢出"))?;
    let fixed = cd
        .get(at..fixed_end)
        .ok_or_else(|| anyhow!("中央目录项 {index} 在 {at} 处截断"))?;
    if !fixed.starts_with(&CENTRAL_SIG) {
        bail!("中央目录项 {index} 在 {at} 处的签名不是 PK\\x01\\x02");
    }

    let name_start = fixed_end;
    let name_end = name_start
        .checked_add(usize::from(le16(fixed, 28)))
        .ok_or_else(|| anyhow!("中央目录项 {index} 的名称长度溢出"))?;
    let extra_end = name_end
        .checked_add(usize::from(le16(fixed, 30)))
        .ok_or_else(|| anyhow!("中央目录项 {index} 的 extra 长度溢出"))?;
    let comment_end = extra_end
        .checked_add(usize::from(le16(fixed, 32)))
        .ok_or_else(|| anyhow!("中央目录项 {index} 的注释长度溢出"))?;

    let name = cd
        .get(name_start..name_end)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的名称越过声明的中央目录长度"))?;
    let extra = cd
        .get(name_end..extra_end)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的 extra 越过声明的中央目录长度"))?;
    let comment = cd
        .get(extra_end..comment_end)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的注释越过声明的中央目录长度"))?;

    let mut fixed_out = [0_u8; CENTRAL_FIXED];
    fixed_out.copy_from_slice(fixed);
    Ok((
        Central {
            fixed: fixed_out,
            name: name.to_vec(),
            extra: extra.to_vec(),
            comment: comment.to_vec(),
        },
        comment_end,
    ))
}

/// 按本地头的哨兵字段解析局部 Zip64 extra，返回(原始大小, 压缩大小)。
fn resolve_local(
    fixed: &[u8; LOCAL_FIXED],
    zip64: Option<&[u8]>,
    index: usize,
) -> Result<(u64, u64)> {
    let compressed_field = le32(fixed, 18);
    let uncompressed_field = le32(fixed, 22);
    let need = 8 * usize::from(uncompressed_field == U32_SENTINEL)
        + 8 * usize::from(compressed_field == U32_SENTINEL);

    let payload = match zip64 {
        Some(payload) => {
            if payload.len() < need {
                bail!(
                    "中央目录项 {index} 的本地头 Zip64 extra 长度 {} 小于所需的 {need} 字节",
                    payload.len()
                );
            }
            payload
        }
        None => {
            if need != 0 {
                bail!("中央目录项 {index} 的本地头含 32 位哨兵大小却没有 Zip64 extra field");
            }
            &[][..]
        }
    };

    let mut at = 0_usize;
    let uncompressed = if uncompressed_field == U32_SENTINEL {
        next_u64(payload, &mut at, index)?
    } else {
        u64::from(uncompressed_field)
    };
    let compressed = if compressed_field == U32_SENTINEL {
        next_u64(payload, &mut at, index)?
    } else {
        u64::from(compressed_field)
    };
    Ok((uncompressed, compressed))
}

/// 校验一项的本地头与其压缩数据范围，返回数据区结束位置。
fn validate_local<T: Read + Seek>(
    reader: &mut T,
    item: &Central,
    truths: &Truths,
    index: usize,
    cd_start: u64,
    header_start: u64,
) -> Result<u64> {
    let mut fixed = [0_u8; LOCAL_FIXED];
    read_at(reader, header_start, &mut fixed)?;
    if !fixed.starts_with(&LOCAL_SIG) {
        bail!("中央目录项 {index} 的本地头签名不是 PK\\x03\\x04");
    }

    let flags = le16(&item.fixed, 8);
    let method = le16(&item.fixed, 10);
    let local_flags = le16(&fixed, 6);
    let local_method = le16(&fixed, 8);
    let local_crc = le32(&fixed, 14);
    let name_len = usize::from(le16(&fixed, 26));
    let extra_len = usize::from(le16(&fixed, 28));

    if local_flags != flags {
        bail!("中央目录项 {index} 的本地头标志位与中央目录不一致");
    }
    if local_method != method {
        bail!("中央目录项 {index} 的本地头压缩方法与中央目录不一致");
    }
    if name_len != item.name.len() {
        bail!("中央目录项 {index} 的本地头名称长度与中央目录不一致");
    }
    // bit 3 允许本地头把 CRC 与大小写成零占位（Zip64 本地头写 0xFFFFFFFF 时
    // 对应 0x0001 extra 的两项也必须是 0，解析后即零）；其余任何非零矛盾都
    // 拒绝。未置 bit 3 时保持严格相等。
    let placeholder = flags & descriptor::FLAG_DESCRIPTOR != 0;
    let central_crc = le32(&item.fixed, 16);
    if local_crc != central_crc && !(placeholder && local_crc == 0) {
        if placeholder {
            bail!(
                "中央目录项 {index} 的本地头 CRC {local_crc:08x} 既不是零占位也不等于中央目录的 {central_crc:08x}，拒绝矛盾的数据描述符条目"
            );
        }
        bail!("中央目录项 {index} 的本地头 CRC 与中央目录不一致");
    }

    let name_start = header_start
        .checked_add(LOCAL_FIXED as u64)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的本地头偏移溢出"))?;
    let name_end = name_start
        .checked_add(u64::try_from(name_len).context("本地头名称长度超出 64 位范围")?)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的本地头名称长度溢出"))?;
    let extra_end = name_end
        .checked_add(u64::try_from(extra_len).context("本地头 extra 长度超出 64 位范围")?)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的本地头 extra 长度溢出"))?;

    let name = read_vec_at(reader, name_start, name_len)?;
    if name != item.name {
        bail!("中央目录项 {index} 的本地头名称与中央目录不一致");
    }
    let extra = read_vec_at(reader, name_end, extra_len)?;
    let (zip64, _others) = split_extra(&extra, index, "本地头")?;
    let (local_uncompressed, local_compressed) = resolve_local(&fixed, zip64, index)?;
    if local_uncompressed != truths.uncompressed && !(placeholder && local_uncompressed == 0) {
        if placeholder {
            bail!(
                "中央目录项 {index} 的本地头原始大小 {local_uncompressed} 既不是零占位也不等于中央目录的 {}，拒绝矛盾的数据描述符条目",
                truths.uncompressed
            );
        }
        bail!(
            "中央目录项 {index} 的本地头原始大小 {local_uncompressed} 与中央目录的 {} 不一致",
            truths.uncompressed
        );
    }
    if local_compressed != truths.compressed && !(placeholder && local_compressed == 0) {
        if placeholder {
            bail!(
                "中央目录项 {index} 的本地头压缩大小 {local_compressed} 既不是零占位也不等于中央目录的 {}，拒绝矛盾的数据描述符条目",
                truths.compressed
            );
        }
        bail!(
            "中央目录项 {index} 的本地头压缩大小 {local_compressed} 与中央目录的 {} 不一致",
            truths.compressed
        );
    }

    // 单个文件的数据可以跨越卷边界（分卷压缩不要求一条数据落在一卷内），
    // 因此这里不能按卷限制数据范围：虚拟流本来就是把各卷首尾相接的连续字节，
    // 只要起点由“磁盘号 + 卷内相对偏移”正确换算，剩下的长度就是连续的。
    // 唯一的上界是中央目录起点。
    let data_end = extra_end
        .checked_add(truths.compressed)
        .ok_or_else(|| anyhow!("中央目录项 {index} 的压缩数据长度溢出"))?;
    if data_end > cd_start {
        bail!("中央目录项 {index} 的压缩数据越过中央目录起点 {cd_start}");
    }
    Ok(data_end)
}

/// 把 `value` 收窄成 32 位字段；需要 64 位时写入哨兵。
fn narrow32(value: u64, wide: bool, index: usize, what: &str) -> Result<u32> {
    if wide {
        return Ok(U32_SENTINEL);
    }
    u32::try_from(value).map_err(|_| anyhow!("中央目录项 {index} 的{what} {value} 超出 32 位范围"))
}

/// 重新组装单卷中央目录项：磁盘号 0、绝对本地头偏移、重建的 Zip64 extra。
fn build_central(
    item: &Central,
    truths: &Truths,
    others: &[u8],
    local_offset: u64,
    index: usize,
) -> Result<Vec<u8>> {
    // 字段顺序固定，因此任何靠后的 64 位字段都必须让前面的字段一起出现；
    // 对应的 32 位字段同时写成哨兵，顺序解析与哨兵解析两种读法都不会歧义。
    // 边界必须包含“恰好等于 0xFFFFFFFF”：这个值本身就是哨兵，32 位读法会把它
    // 解释成“真值在 Zip64 extra 里”，所以它同样必须走 64 位路径。
    let offset_wide = local_offset >= u64::from(U32_SENTINEL);
    let compressed_wide = truths.compressed >= u64::from(U32_SENTINEL) || offset_wide;
    let uncompressed_wide = truths.uncompressed >= u64::from(U32_SENTINEL) || compressed_wide;

    let mut extra: Vec<u8> = Vec::new();
    if uncompressed_wide {
        let payload_len = 8 * (1 + usize::from(compressed_wide) + usize::from(offset_wide));
        extra.try_reserve(payload_len + 4).map_err(|error| {
            anyhow!("无法为中央目录项 {index} 的 Zip64 extra 分配内存: {error}")
        })?;
        extra.extend_from_slice(&ZIP64_EXTRA_ID.to_le_bytes());
        extra.extend_from_slice(
            &u16::try_from(payload_len)
                .context("Zip64 extra 长度超出 16 位范围")?
                .to_le_bytes(),
        );
        extra.extend_from_slice(&truths.uncompressed.to_le_bytes());
        if compressed_wide {
            extra.extend_from_slice(&truths.compressed.to_le_bytes());
        }
        if offset_wide {
            extra.extend_from_slice(&local_offset.to_le_bytes());
        }
    }
    extra.extend_from_slice(others);
    let extra_len = u16::try_from(extra.len())
        .map_err(|_| anyhow!("中央目录项 {index} 的 extra 超过 65535 字节"))?;

    let capacity = CENTRAL_FIXED + item.name.len() + extra.len() + item.comment.len();
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve(capacity)
        .map_err(|error| anyhow!("无法为中央目录项 {index} 分配 {capacity} 字节: {error}"))?;

    // 签名、版本、标志、方法、时间、CRC 原样保留。
    out.extend_from_slice(&item.fixed[0..20]);
    out.extend_from_slice(
        &narrow32(truths.compressed, compressed_wide, index, "压缩大小")?.to_le_bytes(),
    );
    out.extend_from_slice(
        &narrow32(truths.uncompressed, uncompressed_wide, index, "原始大小")?.to_le_bytes(),
    );
    // 名称长度与注释长度保持不变，extra 长度按重建结果改写。
    out.extend_from_slice(&item.fixed[28..30]);
    out.extend_from_slice(&extra_len.to_le_bytes());
    out.extend_from_slice(&item.fixed[32..34]);
    // 单卷化：磁盘号 0。
    out.extend_from_slice(&0_u16.to_le_bytes());
    // 内部属性与外部属性原样保留。
    out.extend_from_slice(&item.fixed[36..42]);
    out.extend_from_slice(&narrow32(local_offset, offset_wide, index, "本地头偏移")?.to_le_bytes());
    out.extend_from_slice(&item.name);
    out.extend_from_slice(&extra);
    out.extend_from_slice(&item.comment);
    Ok(out)
}

/// 在合成好的中央目录后追加 Zip64 EOCD、定位记录与只含哨兵的 32 位 EOCD。
fn build_tail(mut cd: Vec<u8>, cd_start: u64, entries: u64, comment: &[u8]) -> Result<Vec<u8>> {
    let cd_size = u64::try_from(cd.len()).context("中央目录长度超出 64 位范围")?;
    let zip64_pos = cd_start
        .checked_add(cd_size)
        .ok_or_else(|| anyhow!("Zip64 EOCD 位置溢出"))?;
    let comment_len = u16::try_from(comment.len()).context("归档注释超过 65535 字节")?;
    let trailer = ZIP64_EOCD_FIXED
        .checked_add(ZIP64_LOCATOR_LEN)
        .and_then(|value| value.checked_add(EOCD_FIXED as u64))
        .and_then(|value| value.checked_add(u64::from(comment_len)))
        .ok_or_else(|| anyhow!("尾部长度溢出"))?;
    let total = cd_size
        .checked_add(trailer)
        .ok_or_else(|| anyhow!("合成尾部长度溢出"))?;
    if total > MAX_TAIL as u64 {
        bail!("合成尾部 {total} 字节，超过 {MAX_TAIL} 字节上限，拒绝分配");
    }
    cd.try_reserve(usize::try_from(trailer).context("尾部长度超出本机地址空间")?)
        .map_err(|error| anyhow!("无法为合成尾部保留内存: {error}"))?;

    // Zip64 EOCD：单卷真值，中央目录起点仍是原来的虚拟偏移。
    cd.extend_from_slice(&ZIP64_EOCD_SIG);
    cd.extend_from_slice(&ZIP64_EOCD_BODY.to_le_bytes());
    cd.extend_from_slice(&VERSION_ZIP64.to_le_bytes());
    cd.extend_from_slice(&VERSION_ZIP64.to_le_bytes());
    cd.extend_from_slice(&0_u32.to_le_bytes());
    cd.extend_from_slice(&0_u32.to_le_bytes());
    cd.extend_from_slice(&entries.to_le_bytes());
    cd.extend_from_slice(&entries.to_le_bytes());
    cd.extend_from_slice(&cd_size.to_le_bytes());
    cd.extend_from_slice(&cd_start.to_le_bytes());

    // 定位记录：Zip64 EOCD 就在中央目录之后，磁盘 0，共 1 卷。
    cd.extend_from_slice(&ZIP64_LOCATOR_SIG);
    cd.extend_from_slice(&0_u32.to_le_bytes());
    cd.extend_from_slice(&zip64_pos.to_le_bytes());
    cd.extend_from_slice(&1_u32.to_le_bytes());

    // 常规 EOCD 只保留哨兵值，强制读者使用 Zip64 记录。
    cd.extend_from_slice(&EOCD_SIG);
    cd.extend_from_slice(&0_u16.to_le_bytes());
    cd.extend_from_slice(&0_u16.to_le_bytes());
    cd.extend_from_slice(&U16_SENTINEL.to_le_bytes());
    cd.extend_from_slice(&U16_SENTINEL.to_le_bytes());
    cd.extend_from_slice(&U32_SENTINEL.to_le_bytes());
    cd.extend_from_slice(&U32_SENTINEL.to_le_bytes());
    cd.extend_from_slice(&comment_len.to_le_bytes());
    cd.extend_from_slice(comment);
    Ok(cd)
}

/// 为超过 4 GiB 的传统 ZIP 分卷虚拟流合成单卷尾部。
///
/// `starts[i]` 是第 `i` 卷在去标记虚拟流中的起点，`len` 是虚拟总长度。返回
/// `(原始虚拟中央目录起点, 替换字节)`：调用方应当从该起点到虚拟流末尾整段
/// 换成返回的字节，本地头与压缩数据的位置不变，中央目录起点也不变。函数只读
/// 解析，不写盘，也不修改任何输入。
pub(super) fn normalized_tail<T: Read + Seek>(
    reader: &mut T,
    starts: &[u64],
    len: u64,
) -> anyhow::Result<(u64, Vec<u8>)> {
    let layout = Layout::new(starts, len)?;
    let last_disk = starts.len() - 1;
    let last_number = u16::try_from(last_disk).context("分卷数超出 u16 范围")?;

    let eocd = find_eocd(reader, len)?;
    if eocd.pos < starts[last_disk] {
        bail!(
            "EOCD 起点 {} 早于最后一卷起点 {}：分卷边界穿过尾部记录",
            eocd.pos,
            starts[last_disk]
        );
    }
    if eocd.disk != last_number && eocd.disk != U16_SENTINEL {
        bail!(
            "EOCD 所在磁盘号为 {}，与实际最后一卷 {last_number} 不一致：存在多余卷或错误磁盘号",
            eocd.disk
        );
    }

    let mut zip64 = None;
    if let Some(locator_pos) = eocd.pos.checked_sub(ZIP64_LOCATOR_LEN) {
        let mut signature = [0_u8; 4];
        read_at(reader, locator_pos, &mut signature)?;
        if signature == ZIP64_LOCATOR_SIG {
            // 定位记录和它指向的 Zip64 EOCD 都必须完整落在最后一卷内，避免
            // 一条记录被分卷边界切开后仍被当作可信的尾部。
            if locator_pos < starts[last_disk] {
                bail!(
                    "Zip64 定位记录起点 {locator_pos} 早于最后一卷起点 {}：尾部记录跨越分卷边界",
                    starts[last_disk]
                );
            }
            zip64 = Some(parse_zip64(
                reader,
                &layout,
                locator_pos,
                last_number,
                &eocd,
            )?);
        }
    }

    // EOCD 的磁盘号写成 0xFFFF 时它本身不携带信息，只允许由 Zip64 定位记录
    // 和 Zip64 EOCD 严格核对出实际末卷；没有定位记录就无从核对，必须拒绝。
    if zip64.is_none() && eocd.disk == U16_SENTINEL {
        bail!("EOCD 磁盘号为哨兵 0xFFFF 却没有 Zip64 定位记录，无法核对实际末卷");
    }

    let directory = match zip64 {
        Some(directory) => directory,
        None => {
            // 没有定位记录时，32 位 EOCD 必须是全部真值。
            if eocd.cd_disk == U16_SENTINEL
                || eocd.entries_disk == U16_SENTINEL
                || eocd.entries_total == U16_SENTINEL
                || eocd.cd_size == U32_SENTINEL
                || eocd.cd_offset == U32_SENTINEL
            {
                bail!("EOCD 含 32 位哨兵值却没有 Zip64 定位记录，无法确定真实的中央目录位置");
            }
            Directory {
                cd_disk: u64::from(eocd.cd_disk),
                cd_offset: u64::from(eocd.cd_offset),
                cd_size: u64::from(eocd.cd_size),
                entries_disk: u64::from(eocd.entries_disk),
                entries_total: u64::from(eocd.entries_total),
                end: eocd.pos,
            }
        }
    };

    if directory.cd_disk > u64::from(last_number) {
        bail!(
            "中央目录起始磁盘 {} 大于实际最后一卷 {last_number}",
            directory.cd_disk
        );
    }
    if directory.entries_disk > directory.entries_total {
        bail!(
            "本磁盘条目数 {} 大于总条目数 {}",
            directory.entries_disk,
            directory.entries_total
        );
    }
    if directory.entries_total == 0 {
        bail!("分卷组没有中央目录项，拒绝合成空尾部");
    }
    if directory.entries_total > MAX_ENTRIES as u64 {
        bail!(
            "中央目录项数 {} 超过上限 {MAX_ENTRIES}",
            directory.entries_total
        );
    }
    if directory.cd_size > MAX_CD {
        bail!(
            "中央目录长度 {} 超过 {} MiB 上限",
            directory.cd_size,
            MAX_CD / 1024 / 1024
        );
    }

    let cd_disk = u16::try_from(directory.cd_disk)
        .map_err(|_| anyhow!("中央目录起始磁盘号 {} 超出 16 位范围", directory.cd_disk))?;
    let cd_start = layout.relative_to_virtual(cd_disk, directory.cd_offset, "中央目录起点")?;
    let cd_end = cd_start
        .checked_add(directory.cd_size)
        .ok_or_else(|| anyhow!("中央目录结束位置溢出"))?;
    if cd_end != directory.end {
        bail!(
            "中央目录区间 [{cd_start}, {cd_end}) 没有与尾部记录起点 {} 精确衔接",
            directory.end
        );
    }

    let cd_len = usize::try_from(directory.cd_size).context("中央目录长度超出本机地址空间")?;
    let mut cd = Vec::new();
    cd.try_reserve_exact(cd_len)
        .map_err(|error| anyhow!("无法为中央目录分配 {cd_len} 字节: {error}"))?;
    cd.resize(cd_len, 0);
    read_at(reader, cd_start, &mut cd)?;

    let entries =
        usize::try_from(directory.entries_total).context("中央目录项数超出本机地址空间")?;
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve(cd_len)
        .map_err(|error| anyhow!("无法为合成中央目录分配 {cd_len} 字节: {error}"))?;
    let mut records: Vec<descriptor::Record> = Vec::new();
    records
        .try_reserve(entries)
        .map_err(|error| anyhow!("无法记录 {entries} 个条目区间: {error}"))?;

    let mut at = 0_usize;
    let mut on_last_disk = 0_u64;
    for index in 0..entries {
        let (item, next) = read_central(&cd, at, index)?;
        let record_start = cd_start
            .checked_add(u64::try_from(at).context("中央目录偏移超出 64 位范围")?)
            .ok_or_else(|| anyhow!("中央目录项 {index} 的虚拟偏移溢出"))?;

        let flags = le16(&item.fixed, 8);
        let method = le16(&item.fixed, 10);
        if flags & !ALLOWED_FLAGS != 0 {
            bail!("中央目录项 {index} 含不支持的标志位 0x{flags:04X}（加密或其它不支持的选项）");
        }
        if !matches!(method, METHOD_STORED | METHOD_DEFLATED) {
            bail!("中央目录项 {index} 使用不支持的压缩方法 {method}，只支持 Store 与 Deflate");
        }

        let (truths, others) = resolve_central(&item, index)?;
        // 磁盘号 + 卷内相对偏移，绝不把卷相对偏移直接当全局偏移。
        let header_start = layout.relative_to_virtual(
            truths.disk,
            truths.local_offset,
            &format!("中央目录项 {index} 的本地头偏移"),
        )?;
        if header_start >= cd_start {
            bail!("中央目录项 {index} 的本地头起点 {header_start} 落在中央目录内");
        }
        let data_end = validate_local(reader, &item, &truths, index, cd_start, header_start)?;

        // bit 3：描述符必须紧跟在实际数据末尾，字段逐项等于中央目录。宽度只
        // 由该条目自己的大小字段决定；候选结束位置在读完中央目录后再定案。
        let mut descriptor_ends = Vec::new();
        if flags & descriptor::FLAG_DESCRIPTOR != 0 {
            let expected = descriptor::Expected {
                crc: le32(&item.fixed, 16),
                compressed: truths.compressed,
                uncompressed: truths.uncompressed,
                zip64: truths.zip64_sizes,
            };
            descriptor_ends = descriptor::read_descriptor(
                reader,
                data_end,
                &expected,
                cd_start,
                &format!("中央目录项 {index}"),
            )?;
        }

        if record_start >= starts[last_disk] {
            on_last_disk += 1;
        }
        let record = build_central(&item, &truths, &others, header_start, index)?;
        out.try_reserve(record.len())
            .map_err(|error| anyhow!("无法扩充合成中央目录: {error}"))?;
        out.extend_from_slice(&record);
        records.push(descriptor::Record {
            index,
            header_start,
            data_end,
            descriptor_ends,
        });
        at = next;
    }

    if at != cd.len() {
        bail!("中央目录解析在 {at} 处结束，而声明长度为 {}", cd.len());
    }
    // 本磁盘条目数必须严格等于“目录项起点落在最后一卷”的项数：这是分卷边界
    // 与目录内容的独立交叉核对，写成总条目数不能作为替代。
    if directory.entries_disk != on_last_disk {
        bail!(
            "本磁盘条目数 {} 与最后一卷上实际起始的中央目录条目数 {on_last_disk} 不一致（必须严格相等，不能写总条目数 {}）",
            directory.entries_disk,
            directory.entries_total
        );
    }

    // 描述符宽度与位置只有在读完整个中央目录、拿到全部本地头起点之后才能定案：
    // 按本地头起点排序，带描述符的条目必须精确衔接到下一条本地头或中央目录起点。
    descriptor::verify_records(&mut records, cd_start, "分卷虚拟流")?;
    let Some(first) = records.first() else {
        bail!("分卷组没有可用的本地头区间");
    };
    if first.header_start != 0 {
        bail!(
            "第一个本地头位于虚拟偏移 {}，压缩包前面有多余数据或分卷边界错误，拒绝回收式解压",
            first.header_start
        );
    }

    let tail = build_tail(out, cd_start, directory.entries_total, &eocd.comment)?;
    Ok((cd_start, tail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    use super::descriptor;

    /// 夹具里的条目名；中央目录与本地头必须逐字节一致。
    const NAME: &[u8] = b"a";
    /// 每个条目的压缩数据长度。
    const DATA_LEN: usize = 5;
    /// 夹具里统一的本地头与中央目录 CRC。
    const CRC: u32 = 0x1234_5678;

    fn len16(len: usize) -> u16 {
        u16::try_from(len).expect("测试长度必须落在 16 位范围")
    }

    fn len32(len: usize) -> u32 {
        u32::try_from(len).expect("测试长度必须落在 32 位范围")
    }

    fn len64(len: usize) -> u64 {
        u64::try_from(len).expect("测试长度必须落在 64 位范围")
    }

    /// 首卷里虚拟偏移 `position` 对应的“卷内相对偏移”：传统 ZIP 从含 4 字节
    /// 标记的原始卷首起算，而虚拟流已经去掉了标记。
    fn first_volume_offset(position: usize) -> u32 {
        len32(position + usize::try_from(SPLIT_MARKER_LEN).expect("标记长度必须落在本机范围"))
    }

    fn push16(out: &mut Vec<u8>, value: u16) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push64(out: &mut Vec<u8>, value: u64) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    /// 最小的本地头 + Store 数据。
    fn local_record(name: &[u8], crc: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&LOCAL_SIG);
        push16(&mut out, VERSION_ZIP64); // 解压所需版本
        push16(&mut out, 0); // 通用标志位
        push16(&mut out, METHOD_STORED);
        push16(&mut out, 0); // 修改时间
        push16(&mut out, 0); // 修改日期
        push32(&mut out, crc);
        push32(&mut out, len32(DATA_LEN)); // 压缩大小
        push32(&mut out, len32(DATA_LEN)); // 原始大小
        push16(&mut out, len16(name.len()));
        push16(&mut out, 0); // 局部 extra
        out.extend_from_slice(name);
        out.resize(out.len() + DATA_LEN, 0);
        out
    }

    /// 对应的中央目录项；`disk` 与 `offset` 都是分卷相对值。
    fn central_record(name: &[u8], crc: u32, disk: u16, offset: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&CENTRAL_SIG);
        push16(&mut out, VERSION_ZIP64); // 制作版本
        push16(&mut out, VERSION_ZIP64); // 解压所需版本
        push16(&mut out, 0); // 通用标志位
        push16(&mut out, METHOD_STORED);
        push16(&mut out, 0); // 修改时间
        push16(&mut out, 0); // 修改日期
        push32(&mut out, crc);
        push32(&mut out, len32(DATA_LEN)); // 压缩大小
        push32(&mut out, len32(DATA_LEN)); // 原始大小
        push16(&mut out, len16(name.len()));
        push16(&mut out, 0); // extra
        push16(&mut out, 0); // 注释
        push16(&mut out, disk);
        push16(&mut out, 0); // 内部属性
        push32(&mut out, 0); // 外部属性
        push32(&mut out, offset);
        out.extend_from_slice(name);
        out
    }

    /// 追加一条 44 字节记录体的 Zip64 EOCD。
    fn push_zip64_eocd(
        out: &mut Vec<u8>,
        disk: u32,
        cd_disk: u32,
        entries_disk: u64,
        entries_total: u64,
        cd_size: u64,
        cd_offset: u64,
    ) {
        out.extend_from_slice(&ZIP64_EOCD_SIG);
        push64(out, ZIP64_EOCD_BODY);
        push16(out, VERSION_ZIP64); // 制作版本
        push16(out, VERSION_ZIP64); // 解压所需版本
        push32(out, disk);
        push32(out, cd_disk);
        push64(out, entries_disk);
        push64(out, entries_total);
        push64(out, cd_size);
        push64(out, cd_offset);
    }

    /// 追加一条 Zip64 定位记录。
    fn push_zip64_locator(out: &mut Vec<u8>, disk: u32, record_offset: u64, total_disks: u32) {
        out.extend_from_slice(&ZIP64_LOCATOR_SIG);
        push32(out, disk);
        push64(out, record_offset);
        push32(out, total_disks);
    }

    /// 追加一条不带注释的 32 位 EOCD。
    fn push_eocd(
        out: &mut Vec<u8>,
        disk: u16,
        cd_disk: u16,
        entries_disk: u16,
        entries_total: u16,
        cd_size: u32,
        cd_offset: u32,
    ) {
        out.extend_from_slice(&EOCD_SIG);
        push16(out, disk);
        push16(out, cd_disk);
        push16(out, entries_disk);
        push16(out, entries_total);
        push32(out, cd_size);
        push32(out, cd_offset);
        push16(out, 0); // 注释长度
    }

    /// 合成好的传统分卷虚拟流，附带尾部记录位置，方便测试里局部改坏。
    struct Fixture {
        bytes: Vec<u8>,
        starts: Vec<u64>,
        record_pos: usize,
        locator_pos: usize,
        eocd_pos: usize,
        len: u64,
    }

    impl Fixture {
        fn run(&self) -> Result<(u64, Vec<u8>)> {
            let mut reader = Cursor::new(self.bytes.clone());
            normalized_tail(&mut reader, &self.starts, self.len)
        }
    }

    fn patch32(fixture: &mut Fixture, at: usize, value: u32) {
        fixture.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn patch64(fixture: &mut Fixture, at: usize, value: u64) {
        fixture.bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// 2 卷、1 个条目：本地头在首卷，中央目录与全部尾部记录都在末卷。
    fn single_fixture(eocd_disk: u16) -> Fixture {
        let local = local_record(NAME, CRC);
        let item = central_record(NAME, CRC, 0, first_volume_offset(0));
        let starts1 = local.len();
        let cd_size = len32(item.len());
        let mut bytes = local;
        bytes.extend_from_slice(&item);
        let record_pos = bytes.len();
        push_zip64_eocd(&mut bytes, 1, 1, 1, 1, u64::from(cd_size), 0);
        let locator_pos = bytes.len();
        push_zip64_locator(&mut bytes, 1, len64(record_pos - starts1), 2);
        let eocd_pos = bytes.len();
        push_eocd(&mut bytes, eocd_disk, 1, 1, 1, cd_size, 0);
        let len = len64(bytes.len());
        Fixture {
            bytes,
            starts: vec![0, len64(starts1)],
            record_pos,
            locator_pos,
            eocd_pos,
            len,
        }
    }

    /// 2 卷、1 个条目、没有 Zip64 记录：32 位 EOCD 全是真值。
    fn no_locator_fixture(eocd_disk: u16) -> Fixture {
        let local = local_record(NAME, CRC);
        let item = central_record(NAME, CRC, 0, first_volume_offset(0));
        let starts1 = local.len();
        let cd_size = len32(item.len());
        let mut bytes = local;
        bytes.extend_from_slice(&item);
        let eocd_pos = bytes.len();
        push_eocd(&mut bytes, eocd_disk, 1, 1, 1, cd_size, 0);
        let len = len64(bytes.len());
        Fixture {
            bytes,
            starts: vec![0, len64(starts1)],
            record_pos: 0,
            locator_pos: 0,
            eocd_pos,
            len,
        }
    }

    /// 2 卷、2 个条目：中央目录从首卷开始跨进末卷，只有第二项的起点落在末卷。
    fn split_fixture(entries_disk: u16) -> Fixture {
        let local_a = local_record(b"a", 0x1111_1111);
        let local_b = local_record(b"b", 0x2222_2222);
        let item_a = central_record(b"a", 0x1111_1111, 0, first_volume_offset(0));
        let item_b = central_record(b"b", 0x2222_2222, 0, first_volume_offset(local_a.len()));
        let mut bytes = local_a;
        bytes.extend_from_slice(&local_b);
        let cd_start = bytes.len();
        // 末卷从第二项的目录项开始，所以首卷里只有第一项那一条目录项。
        let starts1 = cd_start + item_a.len();
        let cd_size = len32(item_a.len() + item_b.len());
        let cd_offset = first_volume_offset(cd_start);
        bytes.extend_from_slice(&item_a);
        bytes.extend_from_slice(&item_b);
        let record_pos = bytes.len();
        push_zip64_eocd(
            &mut bytes,
            1,
            0,
            u64::from(entries_disk),
            2,
            u64::from(cd_size),
            u64::from(cd_offset),
        );
        let locator_pos = bytes.len();
        push_zip64_locator(&mut bytes, 1, len64(record_pos - starts1), 2);
        let eocd_pos = bytes.len();
        push_eocd(&mut bytes, 1, 0, entries_disk, 2, cd_size, cd_offset);
        let len = len64(bytes.len());
        Fixture {
            bytes,
            starts: vec![0, len64(starts1)],
            record_pos,
            locator_pos,
            eocd_pos,
            len,
        }
    }

    /// 只用于字段重写边界测试的中央目录项。
    fn raw_central(
        compressed: u32,
        uncompressed: u32,
        offset: u32,
        disk: u16,
        extra: &[u8],
    ) -> Central {
        let mut fixed = [0_u8; CENTRAL_FIXED];
        fixed[0..4].copy_from_slice(&CENTRAL_SIG);
        fixed[4..6].copy_from_slice(&VERSION_ZIP64.to_le_bytes());
        fixed[6..8].copy_from_slice(&VERSION_ZIP64.to_le_bytes());
        fixed[10..12].copy_from_slice(&METHOD_STORED.to_le_bytes());
        fixed[20..24].copy_from_slice(&compressed.to_le_bytes());
        fixed[24..28].copy_from_slice(&uncompressed.to_le_bytes());
        fixed[28..30].copy_from_slice(&len16(NAME.len()).to_le_bytes());
        fixed[30..32].copy_from_slice(&len16(extra.len()).to_le_bytes());
        fixed[34..36].copy_from_slice(&disk.to_le_bytes());
        fixed[42..46].copy_from_slice(&offset.to_le_bytes());
        Central {
            fixed,
            name: NAME.to_vec(),
            extra: extra.to_vec(),
            comment: Vec::new(),
        }
    }

    /// 组装只含给定负载的 Zip64 extra field。
    fn zip64_extra(payload: &[u8]) -> Vec<u8> {
        let mut extra = Vec::new();
        push16(&mut extra, ZIP64_EXTRA_ID);
        push16(&mut extra, len16(payload.len()));
        extra.extend_from_slice(payload);
        extra
    }

    /// 恰好等于 0xFFFFFFFF 的大小与偏移必须继续走 Zip64。
    ///
    /// 这个值本身就是哨兵：把它写成 32 位真值会被读成“真值在 extra 里”，
    /// 而 extra 里没有对应字段，zip 读取器就会拿到错误大小或直接失败。
    #[test]
    fn build_central_keeps_exact_sentinel_values_wide() {
        let boundary = u64::from(U32_SENTINEL);
        let mut payload = Vec::new();
        push64(&mut payload, boundary); // 原始大小
        push64(&mut payload, boundary); // 压缩大小
        push64(&mut payload, boundary); // 本地头偏移
        push32(&mut payload, 0); // 磁盘号
        let item = raw_central(
            U32_SENTINEL,
            U32_SENTINEL,
            U32_SENTINEL,
            U16_SENTINEL,
            &zip64_extra(&payload),
        );
        let (truths, others) = resolve_central(&item, 0).expect("哨兵样本必须可解析");
        assert_eq!(truths.uncompressed, boundary);
        assert_eq!(truths.compressed, boundary);
        assert_eq!(truths.local_offset, boundary);

        let record = build_central(&item, &truths, &others, truths.local_offset, 0)
            .expect("边界值必须能写入");
        let (rebuilt, next) = read_central(&record, 0, 0).expect("合成结果必须可再解析");
        assert_eq!(next, record.len());
        assert_eq!(le32(&rebuilt.fixed, 20), U32_SENTINEL);
        assert_eq!(le32(&rebuilt.fixed, 24), U32_SENTINEL);
        assert_eq!(le32(&rebuilt.fixed, 42), U32_SENTINEL);
        assert_eq!(le16(&rebuilt.fixed, 34), 0);

        let (round, round_others) = resolve_central(&rebuilt, 0).expect("合成结果必须自洽");
        assert_eq!(round.uncompressed, boundary);
        assert_eq!(round.compressed, boundary);
        assert_eq!(round.local_offset, boundary);
        assert_eq!(round.disk, 0);
        assert!(round_others.is_empty());
    }

    /// 只有本地头偏移碰到边界时，排在它前面的大小也必须一起写成哨兵。
    #[test]
    fn build_central_offset_boundary_forces_wide_sizes() {
        let boundary = u64::from(U32_SENTINEL);
        let item = raw_central(
            len32(DATA_LEN),
            len32(DATA_LEN),
            U32_SENTINEL,
            0,
            &zip64_extra(&boundary.to_le_bytes()),
        );
        let (truths, others) = resolve_central(&item, 0).expect("偏移哨兵样本必须可解析");
        assert_eq!(truths.compressed, u64::from(len32(DATA_LEN)));
        assert_eq!(truths.local_offset, boundary);

        let record =
            build_central(&item, &truths, &others, boundary, 0).expect("边界偏移必须能写入");
        let (rebuilt, _) = read_central(&record, 0, 0).expect("合成结果必须可再解析");
        assert_eq!(le32(&rebuilt.fixed, 20), U32_SENTINEL);
        assert_eq!(le32(&rebuilt.fixed, 24), U32_SENTINEL);
        assert_eq!(le32(&rebuilt.fixed, 42), U32_SENTINEL);
        let (round, _) = resolve_central(&rebuilt, 0).expect("合成结果必须自洽");
        assert_eq!(round.compressed, u64::from(len32(DATA_LEN)));
        assert_eq!(round.uncompressed, u64::from(len32(DATA_LEN)));
        assert_eq!(round.local_offset, boundary);
    }

    /// 低于边界的 32 位真值保持窄写法，不额外制造 Zip64 extra。
    #[test]
    fn build_central_keeps_values_below_boundary_narrow() {
        let below = U32_SENTINEL - 1;
        let item = raw_central(below, below, below, 0, &[]);
        let (truths, others) = resolve_central(&item, 0).expect("窄样本必须可解析");
        let record =
            build_central(&item, &truths, &others, u64::from(below), 0).expect("窄值必须能写入");
        let (rebuilt, _) = read_central(&record, 0, 0).expect("合成结果必须可再解析");
        assert!(
            rebuilt.extra.is_empty(),
            "低于哨兵的 32 位真值不应产生 Zip64 extra"
        );
        assert_eq!(le32(&rebuilt.fixed, 20), below);
        assert_eq!(le32(&rebuilt.fixed, 24), below);
        assert_eq!(le32(&rebuilt.fixed, 42), below);
    }

    /// 定位记录的卷数必须精确等于实际卷数，0xFFFFFFFF 与 0xFFFF 不是豁免。
    #[test]
    fn zip64_locator_total_disks_must_equal_volumes() {
        single_fixture(1)
            .run()
            .expect("卷数精确等于实际卷数时必须接受");
        for bogus in [0_u32, u32::from(U16_SENTINEL), U32_SENTINEL] {
            let mut fixture = single_fixture(1);
            let at = fixture.locator_pos + 16;
            patch32(&mut fixture, at, bogus);
            let error = fixture.run().expect_err("非精确卷数必须拒绝");
            assert!(format!("{error:#}").contains("卷"), "{bogus}：{error:#}");
        }
    }

    /// 更长的 Zip64 EOCD 记录体不能被静默截短，必须整体拒绝。
    #[test]
    fn zip64_eocd_extended_record_body_rejected() {
        let mut fixture = single_fixture(1);
        let at = fixture.record_pos + 4;
        patch64(&mut fixture, at, ZIP64_EOCD_BODY + 4);
        let error = fixture.run().expect_err("扩展记录体必须拒绝");
        let text = format!("{error:#}");
        assert!(text.contains("44"), "{text}");
        assert!(text.contains("扩展"), "{text}");
        assert!(text.contains("普通解压"), "必须建议改用普通解压：{text}");
        assert!(text.contains("不会删除原包"), "{text}");
    }

    /// EOCD 的 0xFFFF 磁盘号只允许由定位记录与 Zip64 记录核对出实际末卷。
    #[test]
    fn eocd_disk_sentinel_requires_verified_locator() {
        let fixture = single_fixture(U16_SENTINEL);
        let (cd_start, tail) = fixture.run().expect("带定位记录的 0xFFFF 磁盘号必须接受");
        assert_eq!(cd_start, fixture.starts[1]);
        assert_eq!(len64(tail.len()), fixture.len - cd_start);

        // 定位记录在，但 Zip64 记录里的磁盘号不是实际末卷：必须拒绝。
        let mut fixture = single_fixture(U16_SENTINEL);
        let at = fixture.record_pos + 16;
        patch32(&mut fixture, at, 0);
        let error = fixture
            .run()
            .expect_err("Zip64 记录磁盘号与末卷不符时必须拒绝");
        assert!(format!("{error:#}").contains("最后一卷"), "{error:#}");

        let fixture = no_locator_fixture(U16_SENTINEL);
        let error = fixture
            .run()
            .expect_err("没有定位记录的 0xFFFF 磁盘号必须拒绝");
        assert!(format!("{error:#}").contains("Zip64"), "{error:#}");

        // 没有定位记录、但 32 位 EOCD 全是真值的大包必须继续通过。
        let fixture = no_locator_fixture(1);
        assert_ne!(
            &fixture.bytes[fixture.eocd_pos - 20..fixture.eocd_pos - 16],
            ZIP64_LOCATOR_SIG.as_slice(),
            "该夹具必须走无定位记录路径"
        );
        let (cd_start, _) = fixture
            .run()
            .expect("没有定位记录但 32 位字段全是真值时必须接受");
        assert_eq!(cd_start, fixture.starts[1]);
    }

    /// 本磁盘条目数必须等于末卷上真正起始的目录项数，写总数不算通过。
    #[test]
    fn entries_disk_counts_entries_starting_on_last_volume() {
        let fixture = split_fixture(1);
        let (cd_start, _) = fixture.run().expect("末卷起点条目数为 1 时必须接受");
        assert!(cd_start < fixture.starts[1], "中央目录必须跨过分卷边界");

        let fixture = split_fixture(2);
        let error = fixture
            .run()
            .expect_err("把总条目数写进本磁盘条目数必须拒绝");
        assert!(format!("{error:#}").contains("中央目录条目数"), "{error:#}");
    }

    /// 描述符字节：可选签名 + CRC + 两个长度（`zip64` 时各 8 字节）。
    fn descriptor_bytes(signature: bool, zip64: bool, crc: u32) -> Vec<u8> {
        let mut out = Vec::new();
        if signature {
            out.extend_from_slice(&descriptor::DESCRIPTOR_SIG);
        }
        push32(&mut out, crc);
        if zip64 {
            push64(&mut out, len64(DATA_LEN));
            push64(&mut out, len64(DATA_LEN));
        } else {
            push32(&mut out, len32(DATA_LEN));
            push32(&mut out, len32(DATA_LEN));
        }
        out
    }

    /// bit 3 条目夹具：本地头把 CRC 与大小写成占位值（`zip64` 时是
    /// `0xFFFFFFFF` 加两项为 0 的 `0x0001` extra），数据之后紧跟调用方给出的
    /// 描述符字节。中央目录仍然是权威值；整个归档用 Zip64 目录，但描述符宽度
    /// 只看条目自己的大小字段。
    fn descriptor_fixture(zip64: bool, crc: u32, tail: &[u8]) -> Fixture {
        let mut local = Vec::new();
        local.extend_from_slice(&LOCAL_SIG);
        push16(&mut local, VERSION_ZIP64); // 解压所需版本
        push16(&mut local, descriptor::FLAG_DESCRIPTOR);
        push16(&mut local, METHOD_STORED);
        push16(&mut local, 0); // 修改时间
        push16(&mut local, 0); // 修改日期
        push32(&mut local, 0); // 本地 CRC 零占位
        if zip64 {
            push32(&mut local, U32_SENTINEL);
            push32(&mut local, U32_SENTINEL);
        } else {
            push32(&mut local, 0); // 压缩大小零占位
            push32(&mut local, 0); // 原始大小零占位
        }
        push16(&mut local, len16(NAME.len()));
        push16(&mut local, if zip64 { 20 } else { 0 });
        local.extend_from_slice(NAME);
        if zip64 {
            push16(&mut local, ZIP64_EXTRA_ID);
            push16(&mut local, 16);
            push64(&mut local, 0); // 原始大小占位
            push64(&mut local, 0); // 压缩大小占位
        }
        local.resize(local.len() + DATA_LEN, 0);
        local.extend_from_slice(tail);

        let mut extra = Vec::new();
        if zip64 {
            push16(&mut extra, ZIP64_EXTRA_ID);
            push16(&mut extra, 16);
            push64(&mut extra, len64(DATA_LEN)); // 原始大小
            push64(&mut extra, len64(DATA_LEN)); // 压缩大小
        }

        let mut item = Vec::new();
        item.extend_from_slice(&CENTRAL_SIG);
        push16(&mut item, VERSION_ZIP64); // 制作版本
        push16(&mut item, VERSION_ZIP64); // 解压所需版本
        push16(&mut item, descriptor::FLAG_DESCRIPTOR);
        push16(&mut item, METHOD_STORED);
        push16(&mut item, 0); // 修改时间
        push16(&mut item, 0); // 修改日期
        push32(&mut item, crc);
        if zip64 {
            push32(&mut item, U32_SENTINEL);
            push32(&mut item, U32_SENTINEL);
        } else {
            push32(&mut item, len32(DATA_LEN)); // 压缩大小
            push32(&mut item, len32(DATA_LEN)); // 原始大小
        }
        push16(&mut item, len16(NAME.len()));
        push16(&mut item, len16(extra.len())); // extra
        push16(&mut item, 0); // 注释
        push16(&mut item, 0); // 磁盘
        push16(&mut item, 0); // 内部属性
        push32(&mut item, 0); // 外部属性
        push32(&mut item, first_volume_offset(0)); // 本地头相对偏移
        item.extend_from_slice(NAME);
        item.extend_from_slice(&extra);

        let starts1 = local.len();
        let cd_size = len32(item.len());
        let mut bytes = local;
        bytes.extend_from_slice(&item);
        let record_pos = bytes.len();
        push_zip64_eocd(&mut bytes, 1, 1, 1, 1, u64::from(cd_size), 0);
        let locator_pos = bytes.len();
        push_zip64_locator(&mut bytes, 1, len64(record_pos - starts1), 2);
        let eocd_pos = bytes.len();
        push_eocd(&mut bytes, 1, 1, 1, 1, cd_size, 0);
        let len = len64(bytes.len());
        Fixture {
            bytes,
            starts: vec![0, len64(starts1)],
            record_pos,
            locator_pos,
            eocd_pos,
            len,
        }
    }

    /// bit 3 条目在本地头写零占位或 Zip64 占位时必须接受，且 32 位与 64 位
    /// 描述符、带签名与不带签名都通过；整个归档仍是 Zip64 目录，但描述符宽度
    /// 只由条目自己的大小字段决定。
    #[test]
    fn descriptor_entries_with_placeholder_local_headers_are_accepted() {
        for zip64 in [false, true] {
            for signature in [false, true] {
                let bytes = descriptor_bytes(signature, zip64, CRC);
                let fixture = descriptor_fixture(zip64, CRC, &bytes);
                let original_span = usize::try_from(fixture.len - fixture.starts[1])
                    .expect("原始尾部长度必须落在本机地址空间");
                let (cd_start, tail) = fixture.run().unwrap_or_else(|error| {
                    panic!("zip64={zip64} signature={signature}：{error:#}")
                });
                // 中央目录起点不变，仍在原来的虚拟偏移上。
                assert_eq!(cd_start, fixture.starts[1]);

                // 归一化尾部 = 单卷中央目录 + Zip64 EOCD + 定位记录 + 32 位 EOCD。
                // 这里的小文件用 32 位真值就能完整表示大小，合成中央目录项时
                // 会去掉只为大小哨兵服务的 20 字节 0x0001 extra，因此合成目录
                // 比原始目录短；长度只能按语义算，不能拿原始区间长度当期望值。
                let trailer =
                    usize::try_from(ZIP64_EOCD_FIXED + ZIP64_LOCATOR_LEN + EOCD_FIXED as u64)
                        .expect("尾部固定长度必须落在本机地址空间");
                assert!(
                    tail.len() > trailer,
                    "zip64={zip64} signature={signature}：合成尾部必须含中央目录"
                );
                let cd_len = tail.len() - trailer;
                let cd = &tail[..cd_len];
                let zip64_pos = cd_len;
                let locator_pos =
                    zip64_pos + usize::try_from(ZIP64_EOCD_FIXED).expect("Zip64 EOCD 长度");
                let eocd_pos =
                    locator_pos + usize::try_from(ZIP64_LOCATOR_LEN).expect("定位记录长度");
                assert_eq!(
                    eocd_pos + EOCD_FIXED,
                    tail.len(),
                    "尾部必须由中央目录与三种尾部记录精确收尾"
                );

                // Zip64 EOCD 写单卷真值，中央目录偏移仍是原来的虚拟起点。
                assert_eq!(&tail[zip64_pos..zip64_pos + 4], ZIP64_EOCD_SIG.as_slice());
                assert_eq!(le64(&tail, zip64_pos + 4), ZIP64_EOCD_BODY);
                assert_eq!(le32(&tail, zip64_pos + 16), 0, "磁盘号必须单卷化为 0");
                assert_eq!(le32(&tail, zip64_pos + 20), 0, "中央目录起始磁盘必须为 0");
                assert_eq!(le64(&tail, zip64_pos + 24), 1, "本磁盘条目数");
                assert_eq!(le64(&tail, zip64_pos + 32), 1, "总条目数");
                assert_eq!(
                    le64(&tail, zip64_pos + 40),
                    len64(cd_len),
                    "Zip64 EOCD 声明的中央目录大小必须等于合成目录长度"
                );
                assert_eq!(
                    le64(&tail, zip64_pos + 48),
                    cd_start,
                    "Zip64 EOCD 的中央目录偏移必须仍是原来的虚拟起点"
                );

                // 定位记录必须指向真正的 Zip64 EOCD（虚拟绝对偏移），声明单卷。
                assert_eq!(
                    &tail[locator_pos..locator_pos + 4],
                    ZIP64_LOCATOR_SIG.as_slice()
                );
                assert_eq!(le32(&tail, locator_pos + 4), 0, "定位记录所在磁盘");
                assert_eq!(
                    le64(&tail, locator_pos + 8),
                    cd_start + len64(cd_len),
                    "定位记录必须指向中央目录之后的 Zip64 EOCD"
                );
                assert_eq!(le32(&tail, locator_pos + 16), 1, "定位记录必须声明单卷");

                // 32 位 EOCD 只写哨兵，强制读者改用 Zip64 记录。
                assert_eq!(&tail[eocd_pos..eocd_pos + 4], EOCD_SIG.as_slice());
                assert_eq!(le16(&tail, eocd_pos + 8), U16_SENTINEL);
                assert_eq!(le16(&tail, eocd_pos + 10), U16_SENTINEL);
                assert_eq!(le32(&tail, eocd_pos + 12), U32_SENTINEL);
                assert_eq!(le32(&tail, eocd_pos + 16), U32_SENTINEL);

                // 合成后的中央目录项：本地头偏移指向合成流开头的本地头，CRC 与
                // 两个大小仍是中央目录的权威值，磁盘号单卷化为 0，且不再需要
                // 文件级 Zip64 extra。
                let (item, next) = read_central(cd, 0, 0).expect("合成中央目录项必须可再解析");
                assert_eq!(next, cd_len, "中央目录必须恰好只含这一项");
                assert_eq!(item.name.as_slice(), NAME);
                assert_eq!(le16(&item.fixed, 8), descriptor::FLAG_DESCRIPTOR);
                assert_eq!(le32(&item.fixed, 16), CRC);
                assert_eq!(le32(&item.fixed, 20), len32(DATA_LEN));
                assert_eq!(le32(&item.fixed, 24), len32(DATA_LEN));
                assert_eq!(le16(&item.fixed, 34), 0, "合成项的磁盘号必须为 0");
                assert_eq!(le32(&item.fixed, 42), 0, "本地头必须仍在虚拟偏移 0");
                assert!(
                    item.extra.is_empty(),
                    "zip64={zip64}：32 位真值足以表示的小文件不应保留 Zip64 extra"
                );
                let (truths, others) = resolve_central(&item, 0).expect("合成项必须自洽");
                assert!(others.is_empty());
                assert_eq!(truths.compressed, len64(DATA_LEN));
                assert_eq!(truths.uncompressed, len64(DATA_LEN));
                assert_eq!(truths.local_offset, 0);
                assert_eq!(truths.disk, 0);

                // 归一化只丢弃那条不再需要的 20 字节 0x0001 extra，其余字节数不变。
                assert_eq!(
                    original_span - tail.len(),
                    if zip64 { 20 } else { 0 },
                    "zip64={zip64} signature={signature}：归一化只应丢弃冗余的 Zip64 extra"
                );
            }
        }
    }

    /// 无签名且 CRC 恰好等于签名值 `PK\x07\x08` 时不能当成假签名拒绝，带签名
    /// 的同值写法也必须通过。
    #[test]
    fn descriptor_crc_equal_to_the_signature_is_accepted() {
        let crc = u32::from_le_bytes(descriptor::DESCRIPTOR_SIG);
        let plain = descriptor_bytes(false, false, crc);
        descriptor_fixture(false, crc, &plain)
            .run()
            .expect("CRC 等于签名值的无签名描述符必须接受");
        let signed = descriptor_bytes(true, false, crc);
        descriptor_fixture(false, crc, &signed)
            .run()
            .expect("CRC 等于签名值的带签名描述符必须接受");
    }

    /// 本地头既不写零占位也不等于中央目录的 CRC/大小必须拒绝；未置 bit 3 的
    /// 条目仍然严格相等。
    #[test]
    fn descriptor_entries_reject_contradicting_local_values() {
        let bytes = descriptor_bytes(false, false, CRC);
        let mut crc = descriptor_fixture(false, CRC, &bytes);
        patch32(&mut crc, 14, !CRC);
        let error = crc.run().expect_err("本地 CRC 矛盾必须拒绝");
        assert!(format!("{error:#}").contains("本地头 CRC"), "{error:#}");

        let mut compressed = descriptor_fixture(false, CRC, &bytes);
        patch32(&mut compressed, 18, 1);
        let error = compressed.run().expect_err("本地压缩大小矛盾必须拒绝");
        assert!(format!("{error:#}").contains("压缩大小"), "{error:#}");

        let mut uncompressed = descriptor_fixture(false, CRC, &bytes);
        patch32(&mut uncompressed, 22, 1);
        let error = uncompressed.run().expect_err("本地原始大小矛盾必须拒绝");
        assert!(format!("{error:#}").contains("原始大小"), "{error:#}");

        let mut strict = single_fixture(1);
        patch32(&mut strict, 14, CRC ^ 1);
        let error = strict
            .run()
            .expect_err("未置 bit 3 时本地 CRC 必须严格相等");
        assert!(format!("{error:#}").contains("本地头 CRC"), "{error:#}");
    }

    /// 描述符与中央目录矛盾、被截断、缺失或宽度不符都必须拒绝。
    #[test]
    fn descriptor_entries_reject_malformed_descriptors() {
        let wrong = descriptor_bytes(false, false, CRC ^ 1);
        let error = descriptor_fixture(false, CRC, &wrong)
            .run()
            .expect_err("描述符 CRC 与中央目录矛盾必须拒绝");
        assert!(format!("{error:#}").contains("描述符"), "{error:#}");

        let truncated = descriptor_bytes(true, false, CRC);
        let error = descriptor_fixture(false, CRC, &truncated[..8])
            .run()
            .expect_err("描述符被截断必须拒绝");
        assert!(format!("{error:#}").contains("截断"), "{error:#}");

        let error = descriptor_fixture(false, CRC, &[])
            .run()
            .expect_err("缺少描述符必须拒绝");
        assert!(format!("{error:#}").contains("缺少数据描述符"), "{error:#}");

        // 64 位条目却写了 32 位描述符：宽度不符必须拒绝。
        let narrow = descriptor_bytes(false, false, CRC);
        let error = descriptor_fixture(true, CRC, &narrow)
            .run()
            .expect_err("描述符宽度与条目大小字段不符必须拒绝");
        assert!(format!("{error:#}").contains("描述符"), "{error:#}");
    }
}
