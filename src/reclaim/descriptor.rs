//! 数据描述符（PKWARE APPNOTE 4.3.9.1–4.3.9.3）的共享解析与配合校验。
//!
//! 通用标志位 bit 3（`0x0008`）为 1 时，ZIP 允许把 CRC-32 与两个长度从本地
//! 文件头推迟到压缩数据之后的数据描述符里，本地头只写占位值。描述符的字段
//! 顺序是：
//!
//! * 可选签名 `PK\x07\x08`（4 字节）；
//! * CRC-32（4 字节）；
//! * 压缩大小、原始大小：该条目不使用 Zip64 时各 4 字节，使用 Zip64（大小
//!   字段是 64 位，即中央目录的大小写哨兵或真实值超过 32 位）时各 8 字节。
//!
//! 本模块只按调用方给出的**实际数据末尾**精确解析，绝不扫描 payload，也不
//! 处理加密：调用方先从中央目录拿到权威的 CRC 与两个长度，再用
//! [`read_descriptor`] 在数据末尾逐项核对。无签名且 CRC 恰好等于 `PK\x07\x08`
//! 的写法与真正的签名在字节上完全同形，因此两种读法都会被尝试；两者长度不同
//! （相差 4 字节），最终由 [`verify_records`] 用“描述符必须精确衔接到下一个本地
//! 头或中央目录起点”的唯一衔接位置定案，两种读法都能衔接时视为歧义并拒绝。
//!
//! 所有读取都以调用方给出的上界（中央目录起点）封顶：任何截断、越界、与中央
//! 目录矛盾、留下空隙、覆盖后一条本地头或多解的布局都被拒绝。描述符宽度只由
//! 该条目自己的大小字段决定，不会因为整包用了 Zip64 目录就把所有条目当成 64 位。

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Seek, SeekFrom};

/// 数据描述符的可选签名。
pub(super) const DESCRIPTOR_SIG: [u8; 4] = *b"PK\x07\x08";
/// 通用标志位 bit 3：压缩数据之后紧跟数据描述符。
pub(super) const FLAG_DESCRIPTOR: u16 = 0x0008;
/// 32 位描述符长度：CRC-32 与两个 4 字节长度。
const UNSIGNED32: usize = 12;
/// 32 位带签名描述符长度。
const SIGNED32: usize = 16;
/// 64 位描述符长度：CRC-32 与两个 8 字节长度。
const UNSIGNED64: usize = 20;
/// 64 位带签名描述符长度。
const SIGNED64: usize = 24;
/// 最长描述符字节数（64 位带签名）。
const MAX_DESCRIPTOR: usize = SIGNED64;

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

fn crc_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| anyhow!("描述符字段偏移溢出"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("描述符字段被截断"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn length_at(bytes: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| anyhow!("描述符字段偏移溢出"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| anyhow!("描述符字段被截断"))?;
    let mut value = [0_u8; 8];
    value.copy_from_slice(slice);
    Ok(u64::from_le_bytes(value))
}

/// 中央目录为某个条目声明的权威值，描述符必须逐项与之相等。
#[derive(Clone, Copy, Debug)]
pub(super) struct Expected {
    /// 中央目录里的 CRC-32。
    pub(super) crc: u32,
    /// 中央目录里的压缩大小。
    pub(super) compressed: u64,
    /// 中央目录里的原始大小。
    pub(super) uncompressed: u64,
    /// 该条目是否用 8 字节大小字段（文件级 Zip64）。只由大小字段决定：仅为
    /// 本地头偏移引入的 Zip64 extra 不会让描述符变宽。
    pub(super) zip64: bool,
}

/// 一个已经校验过本地头的条目记录。
///
/// 记录只描述布局：`data_end` 仍是压缩数据末尾（回收区间只含 payload），描述符
/// 位于它之后、不计入任何回收区间。
pub(super) struct Record {
    /// 中央目录索引，仅用于错误信息。
    pub(super) index: usize,
    /// 本地头起点。
    pub(super) header_start: u64,
    /// 压缩数据末尾，也就是描述符的起点。
    pub(super) data_end: u64,
    /// 带描述符时的候选结束位置（升序）；不带描述符时为空。
    pub(super) descriptor_ends: Vec<u64>,
}

/// 核对一段描述符字段：CRC 与两个长度必须与中央目录完全相等。
fn body_matches(body: &[u8], signed: bool, expected: &Expected) -> Result<bool> {
    let at = if signed { 4 } else { 0 };
    let crc = crc_at(body, at)?;
    let (compressed, uncompressed) = if expected.zip64 {
        (length_at(body, at + 4)?, length_at(body, at + 12)?)
    } else {
        (
            u64::from(crc_at(body, at + 4)?),
            u64::from(crc_at(body, at + 8)?),
        )
    };
    Ok(crc == expected.crc
        && compressed == expected.compressed
        && uncompressed == expected.uncompressed)
}

/// 在 `at`（压缩数据末尾）解析并核对数据描述符，返回所有自洽的结束位置。
///
/// 无签名的读法总是候选；首 4 字节恰好等于签名时再加一个带签名的读法（因此
/// CRC 恰好等于签名值的无签名写法也能通过，见模块文档）。候选为空表示内容与
/// 中央目录矛盾或读取越界/截断；候选有两个时调用方必须用 [`verify_records`]
/// 的精确衔接把它收敛成唯一位置。`limit` 是绝对上界（中央目录起点），任何
/// 字段都不允许越过它。
pub(super) fn read_descriptor<T: Read + Seek>(
    reader: &mut T,
    at: u64,
    expected: &Expected,
    limit: u64,
    what: &str,
) -> Result<Vec<u64>> {
    let (unsigned, signed) = if expected.zip64 {
        (UNSIGNED64, SIGNED64)
    } else {
        (UNSIGNED32, SIGNED32)
    };
    let width = if expected.zip64 { 64 } else { 32 };
    let available = limit
        .checked_sub(at)
        .ok_or_else(|| anyhow!("{what} 的数据末尾 {at} 越过上界 {limit}"))?;
    if available < unsigned as u64 {
        bail!(
            "{what} 在 {at} 处缺少数据描述符：距离上界 {limit} 只剩 {available} 字节，{width} 位描述符至少需要 {unsigned} 字节，视为截断"
        );
    }
    let want = available.min(MAX_DESCRIPTOR as u64) as usize;
    let mut buf = [0_u8; MAX_DESCRIPTOR];
    read_at(reader, at, &mut buf[..want])?;

    // 无签名读法：不成立时不会把 payload 或后继结构误当成描述符，因为 CRC
    // 与两个长度必须与中央目录逐项相等。
    let mut ends: Vec<u64> = Vec::with_capacity(2);
    if body_matches(&buf[..unsigned], false, expected)? {
        ends.push(at + unsigned as u64);
    }
    // 带签名读法：只有首 4 字节恰好是签名时才可能，且无签名读法（CRC 恰好
    // 等于签名值）可能同时成立。
    let signed_candidate = want >= signed
        && buf.starts_with(&DESCRIPTOR_SIG)
        && body_matches(&buf[..signed], true, expected)?;
    if signed_candidate {
        ends.push(at + signed as u64);
    }
    if ends.is_empty() {
        bail!(
            "{what} 在 {at} 处的数据描述符与中央目录矛盾（期望 CRC {:08x}、压缩 {}、原始 {}、{width} 位长度）",
            expected.crc,
            expected.compressed,
            expected.uncompressed
        );
    }
    Ok(ends)
}

/// 按本地头起点排序后核对全部记录：任何覆盖、空隙与多解都拒绝。
///
/// 带描述符的条目必须以唯一一个候选位置**精确**衔接到下一条记录的本地头，
/// 最后一条则以中央目录起点为上界；不带描述符的条目只要求不与后继重叠。
/// 该检查必须在读完整个中央目录、拿到所有本地头起点之后进行。
pub(super) fn verify_records(records: &mut [Record], cd_start: u64, what: &str) -> Result<()> {
    records.sort_unstable_by_key(|record| (record.header_start, record.data_end));
    for (position, record) in records.iter().enumerate() {
        let boundary = records
            .get(position + 1)
            .map_or(cd_start, |next| next.header_start);
        if boundary < record.data_end {
            bail!(
                "{what} 的条目 {} 压缩数据结束于 {}，其后从 {} 开始的结构与它重叠，拒绝覆盖",
                record.index,
                record.data_end,
                boundary
            );
        }
        if record.descriptor_ends.is_empty() {
            continue;
        }
        let mut chosen = None;
        for &end in &record.descriptor_ends {
            if end == boundary && chosen.replace(end).is_some() {
                bail!(
                    "{what} 的条目 {} 的数据描述符在 {boundary} 处存在多种长度都能衔接的歧义读法，拒绝多解",
                    record.index
                );
            }
        }
        if chosen.is_none() {
            bail!(
                "{what} 的条目 {} 的数据描述符结束位置（候选 {:?}）没有与下一条本地头或中央目录起点 {boundary} 精确衔接，拒绝空隙、截断或越界描述符",
                record.index,
                record.descriptor_ends
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const CRC: u32 = 0x1234_5678;
    const COMPRESSED: u64 = 5;
    const UNCOMPRESSED: u64 = 9;

    fn push32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push64(out: &mut Vec<u8>, value: u64) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn expected(zip64: bool) -> Expected {
        Expected {
            crc: CRC,
            compressed: COMPRESSED,
            uncompressed: UNCOMPRESSED,
            zip64,
        }
    }

    /// 描述符字节：可选签名 + CRC + 两个长度（`zip64` 时各 8 字节）。
    fn descriptor(signature: bool, zip64: bool, crc: u32) -> Vec<u8> {
        let mut out = Vec::new();
        if signature {
            out.extend_from_slice(&DESCRIPTOR_SIG);
        }
        push32(&mut out, crc);
        if zip64 {
            push64(&mut out, COMPRESSED);
            push64(&mut out, UNCOMPRESSED);
        } else {
            push32(&mut out, COMPRESSED as u32);
            push32(&mut out, UNCOMPRESSED as u32);
        }
        out
    }

    fn read(bytes: &[u8], at: u64, expected: &Expected) -> Result<Vec<u64>> {
        let limit = bytes.len() as u64;
        let mut reader = Cursor::new(bytes.to_vec());
        read_descriptor(&mut reader, at, expected, limit, "测试条目")
    }

    #[test]
    fn parses_32_bit_descriptors_with_and_without_signature() {
        let plain = descriptor(false, false, CRC);
        assert_eq!(plain.len(), 12);
        assert_eq!(read(&plain, 0, &expected(false)).unwrap(), vec![12]);

        let signed = descriptor(true, false, CRC);
        assert_eq!(signed.len(), 16);
        assert_eq!(read(&signed, 0, &expected(false)).unwrap(), vec![16]);

        // 描述符起点不在 0：返回的是绝对结束位置。
        let mut prefixed = vec![0xAA; 7];
        prefixed.extend_from_slice(&signed);
        assert_eq!(read(&prefixed, 7, &expected(false)).unwrap(), vec![23]);
    }

    #[test]
    fn parses_64_bit_descriptors_with_and_without_signature() {
        let plain = descriptor(false, true, CRC);
        assert_eq!(plain.len(), 20);
        assert_eq!(read(&plain, 0, &expected(true)).unwrap(), vec![20]);

        let signed = descriptor(true, true, CRC);
        assert_eq!(signed.len(), 24);
        assert_eq!(read(&signed, 0, &expected(true)).unwrap(), vec![24]);
    }

    /// 无签名且 CRC 恰好等于签名值时，两种读法都合法，必须按长度给出候选，
    /// 由调用方的精确衔接定案。
    #[test]
    fn crc_equal_to_the_signature_is_not_mistaken_for_a_signature() {
        let signature_value = u32::from_le_bytes(DESCRIPTOR_SIG);
        let plain = descriptor(false, false, signature_value);
        let mut expected = expected(false);
        expected.crc = signature_value;
        assert_eq!(read(&plain, 0, &expected).unwrap(), vec![12]);

        // 带签名且 CRC 同样等于签名值时只有带签名读法成立。
        let signed = descriptor(true, false, signature_value);
        assert_eq!(read(&signed, 0, &expected).unwrap(), vec![16]);
    }

    #[test]
    fn rejects_contradicting_truncated_and_out_of_bounds_descriptors() {
        let wrong_crc = descriptor(false, false, CRC ^ 1);
        let error = read(&wrong_crc, 0, &expected(false)).unwrap_err();
        assert!(format!("{error:#}").contains("描述符"), "{error:#}");

        // 32 位条目声明的大小与描述符不一致：同样是矛盾。
        let mut wrong_size = descriptor(false, false, CRC);
        wrong_size[8..12].copy_from_slice(&(COMPRESSED as u32 + 1).to_le_bytes());
        assert!(read(&wrong_size, 0, &expected(false)).is_err());

        // 只剩 11 字节：不足最长的 32 位描述符，必须报截断而不是猜测。
        let truncated = descriptor(true, false, CRC);
        let error = read(&truncated[..11], 0, &expected(false)).unwrap_err();
        assert!(format!("{error:#}").contains("截断"), "{error:#}");

        // 上界（中央目录起点）落在描述符之前。
        let signed = descriptor(true, false, CRC);
        let mut reader = Cursor::new(signed);
        let error = read_descriptor(&mut reader, 0, &expected(false), 8, "测试条目").unwrap_err();
        assert!(format!("{error:#}").contains("缺少数据描述符"), "{error:#}");

        let mut reader = Cursor::new(Vec::<u8>::new());
        let error = read_descriptor(&mut reader, 4, &expected(false), 2, "测试条目").unwrap_err();
        assert!(format!("{error:#}").contains("越过上界"), "{error:#}");
    }

    fn record(index: usize, header_start: u64, data_end: u64, ends: &[u64]) -> Record {
        Record {
            index,
            header_start,
            data_end,
            descriptor_ends: ends.to_vec(),
        }
    }

    #[test]
    fn records_must_abut_the_next_local_header_or_the_directory() {
        // 描述符精确衔接到下一条本地头：首条（输入故意乱序）数据在 24 结束，
        // 32 位描述符的两个自洽读法分别到 36（无签名）与 40（带签名），只有
        // 40 与下一条本地头相接；首条占 [0, 24) 数据 + [24, 40) 描述符。末条
        // 的本地头在 40，数据在 60 结束，64 位读法到 80、带签名到 84，只有 80
        // 与中央目录起点 80 相接。
        let mut records = vec![record(1, 40, 60, &[80, 84]), record(0, 0, 24, &[36, 40])];
        verify_records(&mut records, 80, "测试流").unwrap();

        // 最后一条精确衔接到中央目录起点。
        let mut records = vec![record(0, 0, 25, &[40])];
        verify_records(&mut records, 40, "测试流").unwrap();

        // 描述符结束位置留下空隙：拒绝。
        let mut records = vec![record(0, 0, 25, &[40]), record(1, 44, 50, &[])];
        let error = verify_records(&mut records, 80, "测试流").unwrap_err();
        assert!(format!("{error:#}").contains("精确衔接"), "{error:#}");

        // 描述符越过中央目录起点：拒绝（候选与上界都不相等）。
        let mut records = vec![record(0, 0, 25, &[44])];
        let error = verify_records(&mut records, 40, "测试流").unwrap_err();
        assert!(format!("{error:#}").contains("精确衔接"), "{error:#}");

        // 无描述符条目覆盖了后一条的本地头：拒绝。
        let mut records = vec![record(0, 0, 30, &[]), record(1, 29, 35, &[])];
        let error = verify_records(&mut records, 80, "测试流").unwrap_err();
        assert!(format!("{error:#}").contains("拒绝覆盖"), "{error:#}");

        // 两个等长候选都能衔接：歧义，拒绝。长度不同的两个候选不可能同时
        // 衔接，因此这里用人工构造的重复候选覆盖该分支。
        let mut records = vec![record(0, 0, 25, &[40, 40]), record(1, 40, 50, &[])];
        let error = verify_records(&mut records, 80, "测试流").unwrap_err();
        assert!(format!("{error:#}").contains("多解"), "{error:#}");
    }
}
