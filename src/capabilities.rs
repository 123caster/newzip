//! 共享格式能力表：每种归档格式的读/写/编辑/分卷/加密/AMSI 适用范围。
//!
//! 所有入口（GUI 创建、解压、编辑、修复、扫描，以及命令行）都查同一张表，
//! 不再在各处散落独立的 `if format == 0` 判断。组合不支持时在开始前指出原因，
//! 不静默降级。
//!
//! ## 格式编码（与 `extras.rs::FORMAT_CODES` 一致）
//!
//! | 编码 | 格式 | 引擎 |
//! |------|------|------|
//! | 0 | ZIP | 原生（zip crate） |
//! | 1 | 7Z | 随包 7z.exe |
//! | 2 | TAR | 随包 7z.exe |
//! | 3 | GZIP | other.rs 流式 |
//! | 4 | BZIP2 | other.rs 流式 |
//! | 5 | XZ | other.rs 流式 |
//!
//! RAR / CAB / ISO / UDF / LZH 属于「只读」格式，不在写出器编码中，但
//! [`Format::from_extension`] 与 [`is_supported_read`] 仍把它们识别为受支持的读取格式。
//! ZIPX 没有单独编码：它就是 ZIP 容器，条目压缩方法由 [`crate::zipx`] 逐个判定。

use std::path::Path;

// ---------------------------------------------------------------------------
// 格式编码
// ---------------------------------------------------------------------------

/// 归档格式编码。与 `extras.rs::FORMAT_CODES` 的顺序一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Format {
    /// ZIP — 原生读写，支持加密、分卷、编辑。
    #[default]
    Zip = 0,
    /// 7Z — 随包 7z.exe 读写，支持加密、分卷、固实。
    SevenZ = 1,
    /// TAR — 只打包不压缩，无等级、无分卷、无加密。
    Tar = 2,
    /// GZIP — 单流压缩，只支持单输入。
    Gzip = 3,
    /// BZIP2 — 单流压缩，只支持单输入。
    Bzip2 = 4,
    /// XZ — 单流压缩，只支持单输入。
    Xz = 5,
}

impl Format {
    /// 全部写出器格式，按编码顺序排列。
    pub const ALL: [Self; 6] = [
        Self::Zip,
        Self::SevenZ,
        Self::Tar,
        Self::Gzip,
        Self::Bzip2,
        Self::Xz,
    ];

    /// 从 `options.format` 编码映射；未认识的编码回退 ZIP。
    pub fn from_code(code: u32) -> Self {
        match code {
            0 => Self::Zip,
            1 => Self::SevenZ,
            2 => Self::Tar,
            3 => Self::Gzip,
            4 => Self::Bzip2,
            5 => Self::Xz,
            _ => Self::Zip,
        }
    }

    /// 显示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::SevenZ => "7Z",
            Self::Tar => "TAR",
            Self::Gzip => "GZIP",
            Self::Bzip2 => "BZIP2",
            Self::Xz => "XZ",
        }
    }

    /// 文件扩展名（不含点）。
    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Tar => "tar",
            Self::Gzip => "gz",
            Self::Bzip2 => "bz2",
            Self::Xz => "xz",
        }
    }

    /// 7z.exe 的格式开关（`-t<switch>`）。
    pub fn seven_switch(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::Tar => "tar",
            Self::Gzip => "gzip",
            Self::Bzip2 => "bzip2",
            Self::Xz => "xz",
        }
    }
}

// ---------------------------------------------------------------------------
// 能力查询（按格式编码）
// ---------------------------------------------------------------------------

/// 是否支持压缩等级（0–9）。
///
/// TAR 只打包不压缩，因此没有等级；其余写出器都有。
pub fn supports_level(format: Format) -> bool {
    !matches!(format, Format::Tar)
}

/// 是否支持 7Z 固实压缩。只有 7Z 有固实概念。
pub fn supports_solid(format: Format) -> bool {
    matches!(format, Format::SevenZ)
}

/// 是否支持分卷（数字 `.zip.001` 或 7z `-v`）。
pub fn supports_split(format: Format) -> bool {
    matches!(format, Format::Zip | Format::SevenZ)
}

/// 是否支持传统分卷（ZIP 的 `.z01 … .zip` 布局）。
pub fn supports_classic_split(format: Format) -> bool {
    matches!(format, Format::Zip)
}

/// 是否支持压缩后校验（读回时核对 CRC / 长度）。
///
/// 所有写出器都支持；TAR 也能核对长度与 CRC。参数保留是为了接口统一，当前实现不区分格式。
pub fn supports_verify(_format: Format) -> bool {
    true
}

/// 是否支持密码加密。
///
/// 7Z 原生 AES-256；ZIP 原生 AES-256（通过 `create_many` 的 password 参数）。
/// TAR/GZIP/BZIP2/XZ 不支持。
pub fn supports_password(format: Format) -> bool {
    matches!(format, Format::Zip | Format::SevenZ)
}

/// 是否只支持单输入（GZIP/BZIP2/XZ 是单流格式）。
pub fn single_only(format: Format) -> bool {
    matches!(format, Format::Gzip | Format::Bzip2 | Format::Xz)
}

/// 是否支持包内编辑（新增/删除/改名/替换/注释）。只有普通 ZIP 支持。
pub fn supports_edit(format: Format) -> bool {
    matches!(format, Format::Zip)
}

/// 是否支持自动打开（解压后打开目标文件夹）。只有 ZIP 和 7Z 适合。
pub fn auto_open(format: Format) -> bool {
    matches!(format, Format::Zip | Format::SevenZ)
}

/// 是否支持 AMSI 扫描。所有格式都可以扫描原始字节，但只有 Windows 可用。
///
/// 返回 `true` 表示「格式本身不阻止扫描」；实际可用性由 [`crate::amsi`] 在运行时判断。
pub fn supports_amsi(_format: Format) -> bool {
    true
}

/// 是否支持修复。目前只有 ZIP 有原生修复路径。
pub fn supports_repair(format: Format) -> bool {
    matches!(format, Format::Zip)
}

// ---------------------------------------------------------------------------
// 只读格式识别（按扩展名）
// ---------------------------------------------------------------------------

/// 受支持的读取格式扩展名（不含点，忽略大小写）。
///
/// 包含写出器格式（zip/7z/tar/gz/bz2/xz）与只读格式（rar/cab/iso/udf/jar/apk/war
/// 与 lzh/lha/zipx）。`.001` 是数字分卷首卷，由 `other::handles` 接管。
/// `.zipx` 只是用了扩展名的 ZIP 容器，压缩方法按条目逐个判定：缺少解码器时
/// 由 [`crate::zipx`] 报出具体方法。
const READ_EXTENSIONS: &[&str] = &[
    "zip", "zipx", "7z", "rar", "tar", "gz", "gzip", "tgz", "bz2", "bzip2", "tbz", "tbz2", "xz",
    "txz", "001", "cab", "iso", "udf", "jar", "apk", "war", "lzh", "lha", "dmg", "pkg",
];

/// 已确认不支持、但足够常见、值得明确提示的归档扩展名（均不含点）。
const UNSUPPORTED_EXTENSIONS: &[&str] = &["zst", "lz", "lzma", "arj", "ace", "deb", "rpm", "cpio"];

/// 错误提示中的支持范围标签。
pub const SUPPORTED_LABEL: &str = "ZIP、7Z、RAR、TAR、GZ、BZ2、XZ、CAB、ISO、LZH、DMG、PKG 等";

/// 路径的扩展名是否为受支持的读取格式。
///
/// 目录即使名字以 `.zip` / `.7z` / `.rar` 等结尾也返回 `false`。
pub fn is_supported_read(path: &Path) -> bool {
    if path.is_dir() {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            READ_EXTENSIONS
                .iter()
                .any(|wanted| ext.eq_ignore_ascii_case(wanted))
        })
}

/// 路径的扩展名是否在不支持列表中（用于明确的拒绝提示）。
pub fn is_unsupported_extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?;
    if UNSUPPORTED_EXTENSIONS
        .iter()
        .any(|wanted| ext.eq_ignore_ascii_case(wanted))
    {
        Some(ext.to_owned())
    } else {
        None
    }
}

/// 从扩展名推断写出器格式；只读格式（rar/cab/iso 等）返回 `None`。
pub fn format_from_extension(ext: &str) -> Option<Format> {
    let lower = ext.to_ascii_lowercase();
    match lower.as_str() {
        "zip" => Some(Format::Zip),
        "7z" => Some(Format::SevenZ),
        "tar" => Some(Format::Tar),
        "gz" | "gzip" | "tgz" => Some(Format::Gzip),
        "bz2" | "bzip2" | "tbz" | "tbz2" => Some(Format::Bzip2),
        "xz" | "txz" => Some(Format::Xz),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 组合校验：开始前指出原因，不静默降级
// ---------------------------------------------------------------------------

/// 校验一个压缩计划是否可行。返回 `Err` 时字符串即为面向用户的原因。
///
/// 在创建开始前调用，不触碰文件系统。
pub fn validate_create_plan(
    format: Format,
    level: Option<u32>,
    split: bool,
    classic_split: bool,
    password: bool,
    solid: bool,
    input_count: usize,
) -> Result<(), String> {
    if !supports_level(format) && level.is_some_and(|l| l > 0) {
        return Err(format!("{} 只打包不压缩，不支持压缩等级", format.label()));
    }
    if solid && !supports_solid(format) {
        return Err(format!("{} 不支持固实压缩", format.label()));
    }
    if split && !supports_split(format) {
        return Err(format!("{} 不支持分卷", format.label()));
    }
    if classic_split && !supports_classic_split(format) {
        return Err(format!("{} 不支持传统分卷", format.label()));
    }
    if password && !supports_password(format) {
        return Err(format!("{} 不支持密码加密", format.label()));
    }
    if single_only(format) && input_count > 1 {
        return Err(format!("{} 是单流格式，只支持单个输入", format.label()));
    }
    Ok(())
}

/// 校验一个编辑操作是否可行。
pub fn validate_edit(format: Format) -> Result<(), String> {
    if !supports_edit(format) {
        return Err(format!("{} 不支持包内编辑，只有 ZIP 可以", format.label()));
    }
    Ok(())
}

/// 校验一个修复操作是否可行。
pub fn validate_repair(format: Format) -> Result<(), String> {
    if !supports_repair(format) {
        return Err(format!("{} 不支持修复，只有 ZIP 可以", format.label()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_from_code_round_trips() {
        for code in 0..=5 {
            let format = Format::from_code(code);
            assert_eq!(format as u32, code);
        }
        // 未知编码回退 ZIP
        assert_eq!(Format::from_code(99), Format::Zip);
    }

    #[test]
    fn supports_level_excludes_tar() {
        assert!(supports_level(Format::Zip));
        assert!(supports_level(Format::SevenZ));
        assert!(!supports_level(Format::Tar));
        assert!(supports_level(Format::Gzip));
    }

    #[test]
    fn supports_solid_only_sevenz() {
        assert!(supports_solid(Format::SevenZ));
        assert!(!supports_solid(Format::Zip));
        assert!(!supports_solid(Format::Tar));
    }

    #[test]
    fn supports_split_zip_and_sevenz() {
        assert!(supports_split(Format::Zip));
        assert!(supports_split(Format::SevenZ));
        assert!(!supports_split(Format::Tar));
        assert!(!supports_split(Format::Gzip));
    }

    #[test]
    fn supports_classic_split_only_zip() {
        assert!(supports_classic_split(Format::Zip));
        assert!(!supports_classic_split(Format::SevenZ));
        assert!(!supports_classic_split(Format::Tar));
    }

    #[test]
    fn supports_password_zip_and_sevenz() {
        assert!(supports_password(Format::Zip));
        assert!(supports_password(Format::SevenZ));
        assert!(!supports_password(Format::Tar));
        assert!(!supports_password(Format::Gzip));
    }

    #[test]
    fn single_only_gzip_bzip2_xz() {
        assert!(!single_only(Format::Zip));
        assert!(!single_only(Format::SevenZ));
        assert!(!single_only(Format::Tar));
        assert!(single_only(Format::Gzip));
        assert!(single_only(Format::Bzip2));
        assert!(single_only(Format::Xz));
    }

    #[test]
    fn supports_edit_only_zip() {
        assert!(supports_edit(Format::Zip));
        assert!(!supports_edit(Format::SevenZ));
        assert!(!supports_edit(Format::Tar));
    }

    #[test]
    fn supports_repair_only_zip() {
        assert!(supports_repair(Format::Zip));
        assert!(!supports_repair(Format::SevenZ));
    }

    #[test]
    fn is_supported_read_covers_write_and_readonly() {
        assert!(is_supported_read(Path::new("a.zip")));
        assert!(is_supported_read(Path::new("a.7z")));
        assert!(is_supported_read(Path::new("a.rar")));
        assert!(is_supported_read(Path::new("a.tar")));
        assert!(is_supported_read(Path::new("a.gz")));
        assert!(is_supported_read(Path::new("a.cab")));
        assert!(is_supported_read(Path::new("a.iso")));
        // ZIPX 只是 ZIP 容器，LZH/LHA 交给随包引擎只读。
        assert!(is_supported_read(Path::new("a.zipx")));
        assert!(is_supported_read(Path::new("a.ZIPX")));
        assert!(is_supported_read(Path::new("a.lzh")));
        assert!(is_supported_read(Path::new("a.LHA")));
        // DMG / PKG：macOS 安装介质，按只读登记，仅做目录列表与普通文件提取。
        assert!(is_supported_read(Path::new("a.dmg")));
        assert!(is_supported_read(Path::new("a.PKG")));
        assert!(!is_supported_read(Path::new("a.txt")));
        assert!(!is_supported_read(Path::new("a.zst")));
    }

    #[test]
    fn is_unsupported_extension_detects_known_unsupported() {
        assert_eq!(
            is_unsupported_extension(Path::new("a.zst")),
            Some("zst".into())
        );
        assert_eq!(is_unsupported_extension(Path::new("a.zip")), None);
        assert_eq!(is_unsupported_extension(Path::new("a.txt")), None);
    }

    #[test]
    fn format_from_extension_maps_write_formats() {
        assert_eq!(format_from_extension("zip"), Some(Format::Zip));
        assert_eq!(format_from_extension("7Z"), Some(Format::SevenZ));
        assert_eq!(format_from_extension("tar"), Some(Format::Tar));
        assert_eq!(format_from_extension("gz"), Some(Format::Gzip));
        assert_eq!(format_from_extension("tgz"), Some(Format::Gzip));
        assert_eq!(format_from_extension("bz2"), Some(Format::Bzip2));
        assert_eq!(format_from_extension("xz"), Some(Format::Xz));
        assert_eq!(format_from_extension("rar"), None);
        assert_eq!(format_from_extension("cab"), None);
    }

    #[test]
    fn validate_create_plan_rejects_unsupported_combinations() {
        // TAR 不支持等级
        assert!(validate_create_plan(Format::Tar, Some(5), false, false, false, false, 1).is_err());
        // GZIP 不支持分卷
        assert!(validate_create_plan(Format::Gzip, None, true, false, false, false, 1).is_err());
        // GZIP 不支持密码
        assert!(validate_create_plan(Format::Gzip, None, false, false, true, false, 1).is_err());
        // GZIP 多输入
        assert!(validate_create_plan(Format::Gzip, None, false, false, false, false, 2).is_err());
        // ZIP 支持全部
        assert!(validate_create_plan(Format::Zip, Some(5), true, true, true, false, 3).is_ok());
        // 7Z 支持分卷和固实
        assert!(validate_create_plan(Format::SevenZ, Some(5), true, false, true, true, 3).is_ok());
        // 7Z 不支持传统分卷
        assert!(validate_create_plan(Format::SevenZ, None, true, true, false, false, 1).is_err());
    }

    #[test]
    fn validate_edit_and_repair_only_zip() {
        assert!(validate_edit(Format::Zip).is_ok());
        assert!(validate_edit(Format::SevenZ).is_err());
        assert!(validate_repair(Format::Zip).is_ok());
        assert!(validate_repair(Format::SevenZ).is_err());
    }

    #[test]
    fn auto_open_zip_and_sevenz() {
        assert!(auto_open(Format::Zip));
        assert!(auto_open(Format::SevenZ));
        assert!(!auto_open(Format::Tar));
        assert!(!auto_open(Format::Gzip));
    }

    #[test]
    fn supports_verify_all_formats() {
        for format in Format::ALL {
            assert!(supports_verify(format));
        }
    }

    #[test]
    fn supports_amsi_all_formats() {
        for format in Format::ALL {
            assert!(supports_amsi(format));
        }
    }
}
