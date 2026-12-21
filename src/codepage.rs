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

    let file = File::open(archive).with_context(|| format!("打开 {} 失败", archive.display()))?;
    let zip =
        ZipArchive::new(file).with_context(|| format!("读取 ZIP {} 失败", archive.display()))?;

    let mut entries: Vec<crate::Entry> = Vec::with_capacity(zip.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(zip.len());
    for index in 0..zip.len() {
        let data = zip
            .by_index_data(index)
            .with_context(|| format!("读取 {} 的第 {index} 个条目失败", archive.display()))?;
        // 原始字节：名称可能是 GBK、Shift-JIS 等，不能先交给 zip 的默认解码。
        let name = decode_checked(data.name_raw(), cp)
            .with_context(|| format!("解码 {} 的第 {index} 个条目名失败", archive.display()))?;
        // 显示名同样要过写盘预检：危险路径在这里就不能通过，之后即使有人拿
        // 这份列表去解压，也会被同一套规则拦下。
        crate::safe_path(&name).with_context(|| {
            format!(
                "不安全条目名 {name:?}（代码页 {cp}，{}）",
                archive.display()
            )
        })?;
        if !seen.insert(name.to_lowercase()) {
            bail!(
                "代码页 {cp} 解码后出现重名条目 {name:?}（{}），拒绝以此列表写盘",
                archive.display()
            );
        }
        entries.push(crate::Entry {
            name,
            size: data.size(),
            compressed_size: data.compressed_size(),
            method: format!("{:?}", data.compression()),
            is_dir: data.is_dir(),
        });
    }
    Ok(entries)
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
