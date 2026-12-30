//! 按指定代码页解码 ZIP 条目名的浏览列表。
//!
//! ZIP 只用通用标志位第 11 位标记 UTF-8 名称，很多 Windows 工具（尤其是
//! 简体中文、日文、韩文和西文环境）在没有该标志位时直接写入本机代码页的
//! 字节。zip crate 的默认 [`crate::list`] 对这些字节只能按 CP437 猜测，于是
//! 列表出现乱码。本模块把中央目录里的原始名称字节用 Win32 的
//! `MultiByteToWideChar` 按调用方指定的代码页解码成显示的 UTF-8 字符串。
//!
//! 这里的名称只用于浏览：返回值与中央目录一一对应、顺序不变，解压、校验和
//! 读取仍按原始索引进行。为了让显示层的猜测永远不能变成写盘目标，解码失败、
//! 控制字符、解码后重名以及 `safe_path` 会拒绝的危险路径都会让整个列表失败。
//!
//! `kernel32` 的签名在下面本地声明：`windows-sys` 是 `game` 特性的可选依赖，
//! 默认 CLI 构建里并不存在，本地签名保证默认特性也能编译。非 Windows 平台
//! 没有 Win32 代码页表，只接受 UTF-8。

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use zip::ZipArchive;

/// 允许浏览的代码页：泰文、日文、简体中文、韩文、繁体中文、西欧/中欧/波罗的
/// 海/土耳其语系（1250-1257）以及 UTF-8。
const SUPPORTED_CODEPAGES: [u32; 14] = [
    874, 932, 936, 949, 950, 1250, 1251, 1252, 1253, 1254, 1255, 1256, 1257, 65001,
];

/// 非 Windows 平台唯一支持的代码页。
#[cfg(not(windows))]
const CP_UTF8: u32 = 65001;

/// 自动识别结果：实际采用的代码页（`0` 表示沿用默认列表）与仅供浏览的条目。
#[derive(Debug)]
pub struct AutoListing {
    /// 实际使用的代码页；`0` 表示默认列表，其余为 `SUPPORTED_CODEPAGES` 中的值。
    pub codepage: u32,
    /// 仅供浏览的条目，顺序与中央目录一致。
    pub entries: Vec<crate::Entry>,
}

/// ZIP 中央目录里的一个条目的原始名称与元数据。
struct RawEntry {
    raw: Vec<u8>,
    /// zip crate 默认解码出的名称；解码失败时为 `None`。
    default_name: Option<String>,
    size: u64,
    compressed_size: u64,
    method: String,
    is_dir: bool,
}

/// 打开 ZIP：只读中央目录，不解压任何条目数据。
fn open_zip(archive: &Path) -> Result<ZipArchive<File>> {
    let file = File::open(archive).with_context(|| format!("打开 {} 失败", archive.display()))?;
    ZipArchive::new(file).with_context(|| format!("读取 ZIP {} 失败", archive.display()))
}

/// 一次读取全部原始名称与元数据，之后的判定、解码都基于这份快照，避免重复开档。
fn read_raw(zip: &ZipArchive<File>, archive: &Path) -> Result<Vec<RawEntry>> {
    let mut raws = Vec::with_capacity(zip.len());
    for index in 0..zip.len() {
        let data = zip
            .by_index_data(index)
            .with_context(|| format!("读取 {} 的第 {index} 个条目失败", archive.display()))?;
        raws.push(RawEntry {
            // 原始字节：名称可能是 GBK、Shift-JIS 等，不能先交给 zip 的默认解码。
            raw: data.name_raw().to_vec(),
            default_name: data.name().ok().map(|name| name.into_owned()),
            size: data.size(),
            compressed_size: data.compressed_size(),
            method: crate::zipx::method_label(data.compression()),
            is_dir: data.is_dir(),
        });
    }
    Ok(raws)
}

/// 把解码后的名称组装成浏览列表，并强制走路径安全与大小写不敏感重名检查。
///
/// 显示名同样要过写盘预检：危险路径在这里就不能通过，之后即使有人拿这份列表
/// 去解压，也会被同一套规则拦下。
fn assemble(
    archive: &Path,
    raws: &[RawEntry],
    label: &str,
    mut name_of: impl FnMut(&RawEntry) -> Result<String>,
) -> Result<Vec<crate::Entry>> {
    let mut entries: Vec<crate::Entry> = Vec::with_capacity(raws.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(raws.len());
    for (index, raw) in raws.iter().enumerate() {
        let name = name_of(raw).with_context(|| {
            format!(
                "解码 {} 的第 {index} 个条目名失败（{label}）",
                archive.display()
            )
        })?;
        crate::safe_path(&name)
            .with_context(|| format!("不安全条目名 {name:?}（{label}，{}）", archive.display()))?;
        if !seen.insert(name.to_lowercase()) {
            bail!(
                "{label} 解码后出现重名条目 {name:?}（{}），拒绝以此列表写盘",
                archive.display()
            );
        }
        entries.push(crate::Entry {
            name,
            size: raw.size,
            compressed_size: raw.compressed_size,
            method: raw.method.clone(),
            is_dir: raw.is_dir,
        });
    }
    Ok(entries)
}

/// 按代码页 `cp` 列出 ZIP 条目，名称仅供浏览。
///
/// `cp == 0` 直接沿用 [`crate::list`] 的默认结果（7z/RAR 也照常处理）；其他
/// 代码页只对 ZIP 生效，7z/RAR 会被拒绝，避免把随包引擎的路径当成 ZIP 名称
/// 重新解释。支持的代码页见 `SUPPORTED_CODEPAGES`，其余一律拒绝。
///
/// 条目顺序与中央目录索引保持不变，返回的名称不参与任何写盘：每个解码结果都
/// 要能通过 `safe_path` 的路径预检，解码失败、含控制字符或解码后出现重名
/// （大小写不敏感，与解压预检一致）时整个调用报错，而不是返回可疑列表。
pub fn list_codepage(archive: &Path, cp: u32) -> Result<Vec<crate::Entry>> {
    if cp == 0 {
        return crate::list(archive);
    }
    if !SUPPORTED_CODEPAGES.contains(&cp) {
        bail!(
            "不支持的代码页 {cp}：只接受 0（默认列表）、874、932、936、949、950、\
             1250-1257 和 65001（UTF-8）"
        );
    }
    if crate::is_seven_container(archive)? {
        bail!(
            "代码页 {cp} 只对 ZIP 压缩包生效，{} 是 7z 或 RAR，请改用默认列表",
            archive.display()
        );
    }

    let zip = open_zip(archive)?;
    let raws = read_raw(&zip, archive)?;
    let label = format!("代码页 {cp}");
    assemble(archive, &raws, &label, |raw| decode_checked(&raw.raw, cp))
}

/// 自动识别 ZIP 条目名的代码页并列出仅供浏览的条目。
///
/// 只对 ZIP 生效：7z/RAR 一律拒绝，绝不按 ZIP 名称重新解释随包引擎的路径。
/// 归档只打开一次，全部原始名称先读进快照，再统一判定，结果同样走路径安全与
/// 大小写不敏感重名检查；非默认代码页的结果保持只浏览，不会改写任何路径。
///
/// 判定顺序：
/// 1. 名称是纯 ASCII，或默认列表已经能正确显示（默认解码结果与原始字节一致）时
///    沿用默认列表，返回 `codepage == 0`。
/// 2. 存在非 ASCII 且未标记、但字节本身是合法 UTF-8、默认显示却不匹配的名称时
///    采用 65001。
/// 3. 其余情况在简体中文 GBK（936，本地优先）、日文 Shift-JIS（932）、繁体
///    Big5（950）、韩文（949）之间用严格解码加平假名/片假名、韩文、汉字计数
///    评分；平假名/片假名证据充分时判为 932，GBK 解不出汉字而韩文成立时判为
///    949，否则优先 936，再次为 950。判不出或存在歧义时直接报错并提示手动选择，
///    不返回猜测列表。
pub fn list_auto_codepage(archive: &Path) -> Result<AutoListing> {
    if crate::is_seven_container(archive)? {
        bail!(
            "自动识别只对 ZIP 压缩包生效，{} 是 7z 或 RAR，请改用默认列表",
            archive.display()
        );
    }

    let zip = open_zip(archive)?;
    let raws = read_raw(&zip, archive)?;

    let mut need_utf8 = false;
    let mut need_legacy = false;
    let mut shown_utf8 = false;
    for raw in &raws {
        if raw.raw.is_ascii() {
            continue;
        }
        let as_utf8 = std::str::from_utf8(&raw.raw).ok();
        if raw.default_name.as_deref() == as_utf8 && as_utf8.is_some() {
            // 默认列表已经正确显示这类非 ASCII UTF-8 名称。
            // 但仅由双字节 UTF-8 序列构成的证据是弱的：例如 GBK 的“目录/”
            // (C4 BF C2 BC 2F) 恰好也是合法 UTF-8，会被解成 Ŀ¼/ 并被默认显示，
            // 若据此直接排除 GBK，自动识别就会失败。
            // 因此只有出现明确东亚字形（中日韩，含平假名/片假名）或 3/4 字节
            // UTF-8 字符时，才把 shown_utf8 记为真（用 |=，不覆盖已有证据）。
            let text = as_utf8.unwrap_or_default();
            let strong_utf8 = text.chars().any(|ch| {
                let len = ch.len_utf8();
                len >= 3
                    || matches!(
                        ch as u32,
                        0x3040..=0x30FF // 平假名、片假名
                            | 0x3400..=0x4DBF // CJK 扩展 A
                            | 0x4E00..=0x9FFF // CJK 统一表意文字
                            | 0xF900..=0xFAFF // CJK 兼容表意文字
                            | 0xAC00..=0xD7AF // 谚文音节
                            | 0x3000..=0x303F // CJK 符号和标点
                    )
            });
            shown_utf8 |= strong_utf8;
            continue;
        }
        if as_utf8.is_some() {
            need_utf8 = true;
        } else {
            need_legacy = true;
        }
    }

    if need_legacy && (need_utf8 || shown_utf8) {
        bail!(
            "{} 的条目名混合了非 UTF-8 字节与已正确显示或未标记的 UTF-8 字节，自动识别无法给出单一代码页，请手动选择",
            archive.display()
        );
    }

    if need_legacy {
        let codepage = pick_auto_candidate(&raws)?;
        let label = format!("自动识别代码页 {codepage}");
        let entries = assemble(archive, &raws, &label, |raw| {
            decode_checked(&raw.raw, codepage)
        })?;
        return Ok(AutoListing { codepage, entries });
    }

    if need_utf8 {
        let entries = assemble(archive, &raws, "自动识别代码页 65001", |raw| {
            decode_checked(&raw.raw, 65001)
        })?;
        return Ok(AutoListing {
            codepage: 65001,
            entries,
        });
    }

    let entries = assemble(archive, &raws, "默认列表", |raw| {
        raw.default_name
            .clone()
            .ok_or_else(|| anyhow!("默认列表无法解码条目名"))
    })?;
    Ok(AutoListing {
        codepage: 0,
        entries,
    })
}

/// 各类脚本字符计数：全角假名、半角片假名、韩文音节、汉字。
#[derive(Debug, Default, Clone, Copy)]
struct ScriptCounts {
    kana: i64,
    half_kana: i64,
    hangul: i64,
    han: i64,
}

/// 统计解码结果里的脚本字符，作为自动识别的评分依据。
fn count_script(names: &[String]) -> ScriptCounts {
    let mut counts = ScriptCounts::default();
    for ch in names.iter().flat_map(|name| name.chars()) {
        let code = ch as u32;
        if (0x3040..=0x30FF).contains(&code) {
            counts.kana += 1;
        } else if (0xFF61..=0xFF9F).contains(&code) {
            counts.half_kana += 1;
        } else if (0xAC00..=0xD7A3).contains(&code) {
            counts.hangul += 1;
        } else if (0x4E00..=0x9FFF).contains(&code) {
            counts.han += 1;
        }
    }
    counts
}

/// 用严格解码试出一个候选代码页的全部名称；任何名称解码失败即放弃该候选。
fn try_candidate(raws: &[RawEntry], cp: u32) -> Option<ScriptCounts> {
    let names = raws
        .iter()
        .map(|raw| decode_checked(&raw.raw, cp))
        .collect::<Result<Vec<String>>>()
        .ok()?;
    Some(count_script(&names))
}

/// 在 936/932/950/949 之间选出一个候选；判不出或存在歧义时报错提示手动选择。
fn pick_auto_candidate(raws: &[RawEntry]) -> Result<u32> {
    let gbk = try_candidate(raws, 936);
    let sjis = try_candidate(raws, 932);
    let kor = try_candidate(raws, 949);
    let big5 = try_candidate(raws, 950);
    let gbk_han = gbk.map_or(0, |counts| counts.han);
    let sjis_kana = sjis.map_or(0, |counts| counts.kana);

    // 日文：Shift-JIS 严格解码成功，全角假名足够多，且没有半角片假名（单字节
    // 误读的典型特征）；假名不少于自身解释出的汉字，也不远少于 GBK 解释出的汉字。
    let japanese = sjis.is_some_and(|counts| {
        counts.kana >= 4
            && counts.half_kana == 0
            && counts.kana >= counts.han
            && counts.kana * 3 >= gbk_han
    });
    // 韩文：CP949 严格解码出足够音节，GBK 解释不出汉字，Shift-JIS 也没有假名证据。
    let korean = kor.is_some_and(|counts| counts.hangul >= 4 && gbk_han == 0 && sjis_kana < 4);

    if japanese && korean {
        bail!("自动识别存在歧义（同时符合日文 932 与韩文 949），结果仅为猜测，请手动选择代码页");
    }
    if japanese {
        return Ok(932);
    }
    if korean {
        return Ok(949);
    }
    // 本地优先简体中文：其余候选都缺少证据时，GBK 有汉字即采用 GBK。
    if gbk.is_some_and(|counts| counts.han > 0) {
        return Ok(936);
    }
    if big5.is_some_and(|counts| counts.han > 0) {
        return Ok(950);
    }
    bail!(
        "无法可靠自动识别条目名代码页（GBK/Shift-JIS/Big5/CP949 均无足够证据），请手动选择代码页"
    );
}

/// 解码原始名称并拒绝控制字符。
fn decode_checked(raw: impl AsRef<[u8]>, cp: u32) -> Result<String> {
    let name = decode(raw.as_ref(), cp)?;
    if let Some(control) = name.chars().find(|c| c.is_control()) {
        bail!("条目名 {name:?} 含控制字符 {control:?}，拒绝显示");
    }
    Ok(name)
}

/// Win32 多字节转宽字符接口。
///
/// 只声明这里用到的一个函数，避免把可选依赖带进默认构建。
#[cfg(windows)]
mod win32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// 将多字节字符串转换为 UTF-16；返回写入（查询时为所需）的宽字符数。
        pub fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            multi_byte_str: *const u8,
            multi_byte_len: i32,
            wide_char_str: *mut u16,
            wide_char_len: i32,
        ) -> i32;
    }
}

/// 用 Win32 代码页表解码原始字节。
#[cfg(windows)]
fn decode(raw: &[u8], cp: u32) -> Result<String> {
    if raw.is_empty() {
        // 空名称随后由 safe_path 拒绝；这里不交给 Win32，长度为 0 会失败。
        return Ok(String::new());
    }
    let len = i32::try_from(raw.len())
        .map_err(|_| anyhow!("条目名长度 {} 超出 Win32 解码上限", raw.len()))?;
    // SAFETY: raw 指针与 len 描述同一个有效切片；宽字符缓冲为空且长度为 0，
    // 这次调用只查询所需长度，不会写入任何内存。
    let needed =
        unsafe { win32::MultiByteToWideChar(cp, 0, raw.as_ptr(), len, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        bail!("代码页 {cp} 无法解码 {} 字节的条目名", raw.len());
    }
    let capacity = usize::try_from(needed).context("Win32 返回的所需宽字符数无效")?;
    let mut wide = vec![0u16; capacity];
    // SAFETY: wide 恰好有 capacity 个元素，等于上面查询到的长度，函数最多写入
    // 这么多宽字符；raw 与 len 仍描述同一个有效切片。
    let written =
        unsafe { win32::MultiByteToWideChar(cp, 0, raw.as_ptr(), len, wide.as_mut_ptr(), needed) };
    if written != needed {
        bail!("代码页 {cp} 解码条目名失败：写入 {written} 个宽字符，预期 {needed} 个");
    }
    let name = String::from_utf16(&wide).context("条目名解码出非法 UTF-16 序列")?;
    if name.contains('\u{FFFD}') {
        bail!("代码页 {cp} 无法完整解码条目名，出现替换字符 U+FFFD");
    }
    Ok(name)
}

/// 非 Windows 平台没有 Win32 代码页表，只接受 UTF-8。
#[cfg(not(windows))]
fn decode(raw: &[u8], cp: u32) -> Result<String> {
    if cp != CP_UTF8 {
        bail!("代码页 {cp} 只在 Windows 上可用，其他平台只支持 UTF-8（65001）");
    }
    let name = std::str::from_utf8(raw).map_err(|_| anyhow!("条目名不是合法的 UTF-8 字节"))?;
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 写一个只有 Stored 条目的最小 ZIP。
    ///
    /// 名称按给定原始字节写入，通用标志位为 0（不带 UTF-8 标志），这样测试能
    /// 构造真实的 GBK/CP1252 文件名，而不是让写入端先做一次转换。
    fn stored_zip(path: &Path, entries: &[(&[u8], &[u8])]) {
        fn u16b(out: &mut Vec<u8>, value: u16) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        fn u32b(out: &mut Vec<u8>, value: u32) {
            out.extend_from_slice(&value.to_le_bytes());
        }

        let mut body: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let offset = u32::try_from(body.len()).unwrap();
            let size = u32::try_from(data.len()).unwrap();
            let name_len = u16::try_from(name.len()).unwrap();
            let crc = crc32fast::hash(data);

            // 本地文件头
            u32b(&mut body, 0x0403_4b50);
            u16b(&mut body, 20); // 解压所需版本
            u16b(&mut body, 0); // 通用标志位：不带 UTF-8 标志
            u16b(&mut body, 0); // Stored
            u16b(&mut body, 0); // 修改时间
            u16b(&mut body, 0x5821); // 修改日期：2024-01-01
            u32b(&mut body, crc);
            u32b(&mut body, size);
            u32b(&mut body, size);
            u16b(&mut body, name_len);
            u16b(&mut body, 0); // 扩展字段长度
            body.extend_from_slice(name);
            body.extend_from_slice(data);

            // 中央目录项
            u32b(&mut central, 0x0201_4b50);
            u16b(&mut central, 20); // 制作版本
            u16b(&mut central, 20); // 解压所需版本
            u16b(&mut central, 0);
            u16b(&mut central, 0);
            u16b(&mut central, 0);
            u16b(&mut central, 0x5821);
            u32b(&mut central, crc);
            u32b(&mut central, size);
            u32b(&mut central, size);
            u16b(&mut central, name_len);
            u16b(&mut central, 0); // 扩展字段
            u16b(&mut central, 0); // 注释
            u16b(&mut central, 0); // 起始磁盘
            u16b(&mut central, 0); // 内部属性
            u32b(&mut central, 0); // 外部属性
            u32b(&mut central, offset);
            central.extend_from_slice(name);
        }

        let cd_offset = u32::try_from(body.len()).unwrap();
        let cd_size = u32::try_from(central.len()).unwrap();
        let count = u16::try_from(entries.len()).unwrap();
        body.extend_from_slice(&central);

        // 中央目录结束记录
        u32b(&mut body, 0x0605_4b50);
        u16b(&mut body, 0);
        u16b(&mut body, 0);
        u16b(&mut body, count);
        u16b(&mut body, count);
        u32b(&mut body, cd_size);
        u32b(&mut body, cd_offset);
        u16b(&mut body, 0);

        std::fs::write(path, &body).unwrap();
    }

    #[test]
    fn zero_codepage_reuses_default_listing() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"alpha").unwrap();

        let archive = td.path().join("plain.zip");
        crate::create(&archive, &root).unwrap();

        let default = crate::list(&archive).unwrap();
        let listed = list_codepage(&archive, 0).unwrap();
        assert_eq!(listed.len(), default.len());
        for (actual, expected) in listed.iter().zip(&default) {
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.size, expected.size);
            assert_eq!(actual.compressed_size, expected.compressed_size);
            assert_eq!(actual.method, expected.method);
            assert_eq!(actual.is_dir, expected.is_dir);
        }
    }

    #[test]
    fn decodes_chinese_utf8_with_codepage_65001() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("utf8.zip");
        stored_zip(&archive, &[("中文.txt".as_bytes(), &b"utf8"[..])]);

        let entries = list_codepage(&archive, 65001).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "中文.txt");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[0].size, 4);
    }

    #[cfg(windows)]
    #[test]
    fn decodes_real_gbk_bytes_with_codepage_936() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("gbk.zip");
        // “中文.txt” 与 “目录/” 的 GBK 字节，都不带 UTF-8 标志位。
        let file_name: &[u8] = &[0xD6, 0xD0, 0xCE, 0xC4, b'.', b't', b'x', b't'];
        let dir_name: &[u8] = &[0xC4, 0xBF, 0xC2, 0xBC, b'/'];
        stored_zip(
            &archive,
            &[(file_name, &b"zhong wen"[..]), (dir_name, &b""[..])],
        );

        let entries = list_codepage(&archive, 936).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "中文.txt");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "目录/");
        assert!(entries[1].is_dir);
    }

    #[cfg(windows)]
    #[test]
    fn decodes_single_byte_codepage_1252() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("latin1.zip");
        // “café.txt” 的 CP1252 字节：0xE9 是 é。
        let name: &[u8] = &[b'c', b'a', b'f', 0xE9, b'.', b't', b'x', b't'];
        stored_zip(&archive, &[(name, &b"cafe"[..])]);

        let entries = list_codepage(&archive, 1252).unwrap();
        assert_eq!(entries[0].name, "café.txt");
    }

    #[cfg(windows)]
    #[test]
    fn rejects_control_chars_duplicates_and_traversal() {
        let td = tempfile::tempdir().unwrap();

        // 控制字符即使能被代码页解码也必须拒绝。
        let control = td.path().join("control.zip");
        let name: &[u8] = &[b'a', 0x01, b'b'];
        stored_zip(&control, &[(name, &b"x"[..])]);
        let err = list_codepage(&control, 936).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("控制"), "unexpected error: {err}");

        // 仅大小写不同的两个名称：解码后按大小写不敏感判定为重名。
        // 原始字节必须不同，否则 zip crate 会把同名条目折叠成一条。
        let duplicate = td.path().join("dup.zip");
        stored_zip(
            &duplicate,
            &[(&b"A.txt"[..], &b"one"[..]), (&b"a.txt"[..], &b"two"[..])],
        );
        let err = list_codepage(&duplicate, 936).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("重名"), "unexpected error: {err}");

        // 危险路径不能变成可写盘的目标。
        let evil = td.path().join("evil.zip");
        stored_zip(&evil, &[(&b"../evil.txt"[..], &b"x"[..])]);
        let err = list_codepage(&evil, 936).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("不安全"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_undecodable_bytes() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("broken.zip");
        // 0xC3 后面跟 ASCII 不是合法的 UTF-8 组合。
        let name: &[u8] = &[0xC3, b'a'];
        stored_zip(&archive, &[(name, &b"x"[..])]);

        let err = list_codepage(&archive, 65001).unwrap_err();
        assert!(err.to_string().contains("解码"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_unsupported_codepage() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("plain.zip");
        stored_zip(&archive, &[(&b"a.txt"[..], &b"alpha"[..])]);

        for cp in [1, 437, 1200, 1258, 54936, u32::MAX] {
            let err = list_codepage(&archive, cp).unwrap_err();
            assert!(err.to_string().contains("代码页"), "cp {cp}: {err}");
        }
    }

    #[test]
    fn codepage_listing_is_zip_only() {
        let td = tempfile::tempdir().unwrap();

        // 7z 签名会被识别为随包引擎负责的格式，不允许按代码页重解名称。
        let seven = td.path().join("fake.7z");
        let signature: [u8; 8] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0, 0];
        std::fs::write(&seven, signature).unwrap();
        let err = list_codepage(&seven, 936).unwrap_err();
        assert!(err.to_string().contains("ZIP"), "unexpected error: {err}");

        // 既不是 7z/RAR 也不是 ZIP 的文件同样失败，而不是返回空列表。
        let garbage = td.path().join("garbage.bin");
        std::fs::write(&garbage, b"not an archive at all").unwrap();
        assert!(list_codepage(&garbage, 936).is_err());
    }

    #[test]
    fn auto_keeps_default_for_ascii_names() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("ascii.zip");
        stored_zip(
            &archive,
            &[(&b"a.txt"[..], &b"alpha"[..]), (&b"dir/"[..], &b""[..])],
        );

        let listing = list_auto_codepage(&archive).unwrap();
        assert_eq!(listing.codepage, 0);
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].name, "a.txt");
        assert!(listing.entries[1].is_dir);
    }

    #[test]
    fn auto_keeps_default_when_unflagged_utf8_names_already_display_correctly() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("utf8.zip");
        // 默认列表已正确解码未标记的 UTF-8 名称，保持默认显示。
        stored_zip(&archive, &[("中文.txt".as_bytes(), &b"utf8"[..])]);

        let listing = list_auto_codepage(&archive).unwrap();
        assert_eq!(listing.codepage, 0);
        assert_eq!(listing.entries[0].name, "中文.txt");
    }

    #[test]
    fn auto_rejects_mix_of_shown_utf8_and_legacy_names() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("mixed.zip");
        // 一个默认已正确显示的 UTF-8 名称，加一个非 UTF-8（GBK）名称。
        stored_zip(
            &archive,
            &[
                ("中文.txt".as_bytes(), &b"utf8"[..]),
                (&b"\xD6\xD0\xCE\xC4.txt"[..], &b"gbk"[..]),
            ],
        );

        assert!(list_auto_codepage(&archive).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn auto_detects_gbk_names() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("gbk.zip");
        let file_name: &[u8] = &[0xD6, 0xD0, 0xCE, 0xC4, b'.', b't', b'x', b't'];
        let dir_name: &[u8] = &[0xC4, 0xBF, 0xC2, 0xBC, b'/'];
        stored_zip(
            &archive,
            &[(file_name, &b"zhong"[..]), (dir_name, &b""[..])],
        );

        let listing = list_auto_codepage(&archive).unwrap();
        assert_eq!(listing.codepage, 936);
        assert_eq!(listing.entries[0].name, "中文.txt");
        assert_eq!(listing.entries[1].name, "目录/");
    }

    #[cfg(windows)]
    #[test]
    fn auto_detects_shift_jis_names() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("sjis.zip");
        // “あいうえ.txt” 的 Shift-JIS 字节。
        let name: &[u8] = &[
            0x82, 0xA0, 0x82, 0xA2, 0x82, 0xA4, 0x82, 0xA6, b'.', b't', b'x', b't',
        ];
        stored_zip(&archive, &[(name, &b"kana"[..])]);

        let listing = list_auto_codepage(&archive).unwrap();
        assert_eq!(listing.codepage, 932);
        assert_eq!(listing.entries[0].name, "あいうえ.txt");
    }

    #[test]
    fn auto_rejects_traversal_and_duplicates() {
        let td = tempfile::tempdir().unwrap();

        // 自动识别结果同样必须过路径安全检查。
        let evil = td.path().join("evil.zip");
        stored_zip(&evil, &[(&b"../evil.txt"[..], &b"x"[..])]);
        let err = format!("{:#}", list_auto_codepage(&evil).unwrap_err());
        assert!(err.contains("不安全"), "unexpected error: {err}");

        // 解码后仅大小写不同的名称同样按重名拒绝。
        let duplicate = td.path().join("dup.zip");
        stored_zip(
            &duplicate,
            &[(&b"A.txt"[..], &b"one"[..]), (&b"a.txt"[..], &b"two"[..])],
        );
        let err = format!("{:#}", list_auto_codepage(&duplicate).unwrap_err());
        assert!(err.contains("重名"), "unexpected error: {err}");
    }

    #[test]
    fn auto_gives_up_when_no_candidate_decodes() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("unknown.zip");
        // 0xFF 在 936/932/950/949 下都不是合法字节。
        let name: &[u8] = &[0xFF, 0xFE, b'.', b't', b'x', b't'];
        stored_zip(&archive, &[(name, &b"x"[..])]);

        let err = format!("{:#}", list_auto_codepage(&archive).unwrap_err());
        assert!(err.contains("手动"), "unexpected error: {err}");
    }

    #[test]
    fn auto_rejects_non_zip_containers() {
        let td = tempfile::tempdir().unwrap();
        let seven = td.path().join("fake.7z");
        let signature: [u8; 8] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0, 0];
        std::fs::write(&seven, signature).unwrap();

        let err = list_auto_codepage(&seven).unwrap_err().to_string();
        assert!(err.contains("ZIP"), "unexpected error: {err}");
    }

    #[cfg(not(windows))]
    #[test]
    fn non_utf8_codepages_are_rejected_off_windows() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("gbk.zip");
        let name: &[u8] = &[0xD6, 0xD0, 0xCE, 0xC4];
        stored_zip(&archive, &[(name, &b"x"[..])]);

        let err = list_codepage(&archive, 936).unwrap_err();
        assert!(
            err.to_string().contains("Windows"),
            "unexpected error: {err}"
        );
    }
}
