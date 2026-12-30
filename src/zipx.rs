//! ZIP 压缩方法（ZIPX）的只读支持，以及缺少解码器时的明确说明。
//!
//! 阶段 4.3 的口径是「能列出即算第一步通过」：列出只读中央目录，任何压缩方法
//! 都能显示；真正解码时，只有本项目编译进来的解码器（Store、Deflate、
//! Deflate64、BZIP2、LZMA、XZ、Zstd、PPMd，加 AES 解密）才放行，其余方法在
//! **写盘之前**按方法编号与名称拒绝，不笼统报「压缩包损坏」。
//!
//! 这里不做任何 I/O，也不信任条目数据；方法编号到名称的对照取自 ZIP APPNOTE
//! 4.4.5。未列出的编号按「未知方法」处理。

use std::path::Path;

use zip::CompressionMethod;

/// 方法编号对应的常见名称（APPNOTE 4.4.5）。
fn method_name(number: u16) -> &'static str {
    match number {
        0 => "Store",
        1 => "Shrink",
        2 => "Reduce(1)",
        3 => "Reduce(2)",
        4 => "Reduce(3)",
        5 => "Reduce(4)",
        6 => "Implode",
        7 => "Tokenizing",
        8 => "Deflate",
        9 => "Deflate64",
        10 => "PKWARE DCL Implode",
        12 => "BZIP2",
        14 => "LZMA",
        16 => "z/OS CMPSC",
        18 => "IBM TERSE",
        19 => "IBM LZ77",
        20 => "Zstd（旧编号）",
        93 => "Zstd",
        94 => "MP3",
        95 => "XZ",
        96 => "JPEG",
        97 => "WavPack",
        98 => "PPMd",
        99 => "AES",
        _ => "未知方法",
    }
}

/// 方法编号；`CompressionMethod::to_u16` 在 zip 9.10 中已标记弃用，但它是唯一
/// 公开的编号出口。
#[allow(deprecated)]
fn method_number(method: CompressionMethod) -> u16 {
    method.to_u16()
}

/// 条目行显示的压缩方式。
///
/// 编译进来的方法沿用 `zip` 的调试名（`Stored`、`Deflated`、`Bzip2`、`Lzma`、
/// `Xz`、`Zstd`、`Ppmd`、`Deflate64`），与历史列表文字一致；没有解码器的方法
/// 显示为「名称（不支持）」，让浏览列表就能看出这个包能不能解开。
pub(crate) fn method_label(method: CompressionMethod) -> String {
    match missing_decoder(method) {
        None => format!("{method:?}"),
        Some(number) => format!("{}（不支持）", method_name(number)),
    }
}
/// 缺少解码器时返回方法编号；`None` 表示本项目能解开。
///
/// `Aes` 本身不是压缩方法（加密条目的中央目录会把它换成真实方法），但只要
/// 编译了 AES 解密就按可解码处理。方法编号一律经 [`method_number`] 取得：
/// `CompressionMethod::Shrink` 等变体没有编译进来时并不存在，编号是唯一稳定的
/// 对照。
#[allow(deprecated)]
fn missing_decoder(method: CompressionMethod) -> Option<u16> {
    match method_number(method) {
        0 | 8 | 9 | 12 | 14 | 93 | 95 | 98 | 99 => None,
        number => Some(number),
    }
}

/// 压缩方法能否解码。
pub(crate) fn is_decodable(method: CompressionMethod) -> bool {
    missing_decoder(method).is_none()
}

/// 面向用户的「缺少解码器」错误。
///
/// 同时给出方法编号与名称（例如 `9（Deflate64）` 之外的 `1（Shrink）`），并
/// 说明条目来自 ZIPX 或旧式 ZIP，便于用户换工具或先解压再处理。调用方负责
/// 在写盘之前使用它。
pub(crate) fn unsupported_method_error(
    archive: &Path,
    name: &str,
    method: CompressionMethod,
) -> anyhow::Error {
    let number = method_number(method);
    anyhow::anyhow!(
        "条目 {name:?} 使用压缩方法 {number}（{}），当前缺少对应解码器，拒绝解压 {}；\
         该条目可能来自 ZIPX 或旧式 ZIP，可换用支持该方法工具或先解压后重新压缩",
        method_name(number),
        archive.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn compiled_methods_are_decodable_and_labelled_with_their_debug_names() {
        for method in [
            CompressionMethod::Stored,
            CompressionMethod::Deflated,
            CompressionMethod::Deflate64,
            CompressionMethod::Bzip2,
            CompressionMethod::Lzma,
            CompressionMethod::Xz,
            CompressionMethod::Zstd,
            CompressionMethod::Ppmd,
        ] {
            assert!(is_decodable(method), "{method:?} 应当可解码");
            assert_eq!(method_label(method), format!("{method:?}"));
        }
    }

    #[test]
    fn missing_methods_name_the_number_and_readable_method() {
        // 方法 1（Shrink）没有编译解码器：显示名称而不是 `Unsupported(1)`。
        let shrink = CompressionMethod::SHRINK;
        assert!(!is_decodable(shrink));
        assert_eq!(method_label(shrink), "Shrink（不支持）");

        let error =
            unsupported_method_error(&PathBuf::from("old.zip"), "a.txt", CompressionMethod::JPEG);
        let text = format!("{error:#}");
        assert!(text.contains("96"), "错误缺少方法编号: {text}");
        assert!(text.contains("JPEG"), "错误缺少方法名称: {text}");
        assert!(text.contains("缺少对应解码器"), "错误缺少说明: {text}");
        assert!(text.contains("a.txt"), "错误缺少条目名: {text}");
    }

    #[test]
    #[allow(deprecated)]
    fn unknown_numbers_are_reported_as_unknown_instead_of_guessing() {
        let odd = CompressionMethod::Unsupported(0x1234);
        assert_eq!(method_label(odd), "未知方法（不支持）");
        assert!(!is_decodable(odd));
    }
}
