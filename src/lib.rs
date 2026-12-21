mod codepage;
mod create;
pub mod edit;
mod extract;
mod other;
pub mod projection;
#[cfg(all(windows, feature = "gui"))]
pub mod reclaim;
mod seven;
pub mod sfx;

pub use codepage::list_codepage;
pub use create::{create, create_many};
// 同时导出带密码、单条目变体（均在 extract 模块中实现）；list / extract /
// test / extract_selected 由本模块的轻量包装函数提供，以便先按格式选路
// （其它格式 → 7z/RAR/TAR/ISO/CAB → ZIP）再分派。
pub use extract::{extract_zip, read_zip, stream_zip, test_zip};
pub use sfx::create_sfx;

use anyhow::{Context, Result, anyhow};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use zip::ZipArchive;

/// 7z 文件签名：`7z¼¯'␜`。
const SEVENZ_SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
/// PE 可执行文件签名（`MZ`）。自解压包是“可执行前缀 + ZIP 数据”，必须交给
/// zip crate 从尾部中央目录读取；前缀之后的 PE 映像在卷描述符偏移处偶然出现
/// 的字节也不能被误判成 ISO/UDF。
const PE_SIGNATURE: [u8; 2] = *b"MZ";
/// RAR 4.x 文件签名。
const RAR4_SIGNATURE: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
/// RAR 5.x 文件签名。
const RAR5_SIGNATURE: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];
/// CAB 文件签名：`MSCF`。
const CAB_SIGNATURE: [u8; 4] = *b"MSCF";
/// TAR 头里的 ustar/POSIX 魔数及其偏移。
const USTAR_OFFSET: usize = 257;
const USTAR_MAGIC: [u8; 5] = *b"ustar";
/// ISO9660/UDF 卷描述符的偏移（32 KiB + 1）与标识后缀。
const VOLUME_DESCRIPTOR_OFFSET: u64 = 0x8001;
/// 卷描述符标识：ISO9660 `CD001`，UDF `BEA01`/`NSR02`/`NSR03`/`TEA01`。
const VOLUME_DESCRIPTOR_IDS: [[u8; 5]; 5] = [*b"CD001", *b"BEA01", *b"NSR02", *b"NSR03", *b"TEA01"];

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub compressed_size: u64,
    pub method: String,
    pub is_dir: bool,
}

/// 读取 `file` 开头至多 `want` 字节（文件可能更短）。
fn read_head(file: &mut File, want: usize) -> Result<Vec<u8>> {
    let mut head = vec![0_u8; want];
    let mut len = 0;
    while len < want {
        match file.read(&mut head[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    head.truncate(len);
    Ok(head)
}

/// 文件开头的字节是否命中 7z / RAR 4 / RAR 5 签名。
fn head_is_7z_or_rar(head: &[u8]) -> bool {
    head.starts_with(&SEVENZ_SIGNATURE)
        || head.starts_with(&RAR4_SIGNATURE)
        || head.starts_with(&RAR5_SIGNATURE)
}

/// 扩展名（不区分大小写）是否属于 `names`。
fn has_extension(archive: &Path, names: &[&str]) -> bool {
    archive
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| names.iter().any(|name| ext.eq_ignore_ascii_case(name)))
}

/// 32 KiB 处的卷描述符是否为 ISO9660 / UDF 标识。
fn is_volume_image(file: &mut File) -> Result<bool> {
    if file.metadata()?.len() < VOLUME_DESCRIPTOR_OFFSET + 5 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(VOLUME_DESCRIPTOR_OFFSET))?;
    let mut id = [0_u8; 5];
    let mut len = 0;
    while len < id.len() {
        match file.read(&mut id[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    if len < id.len() {
        return Ok(false);
    }
    Ok(VOLUME_DESCRIPTOR_IDS.contains(&id))
}

/// 判断是否为 7z / RAR 4/5（严格按文件签名）。
fn is_7z_or_rar(archive: &Path) -> Result<bool> {
    let mut file = File::open(archive)?;
    let head = read_head(&mut file, 8)?;
    Ok(head_is_7z_or_rar(&head))
}

/// 判断归档是否应交给 `seven` 模块处理：7z / RAR 4/5、TAR（含无 ustar 的
/// `.tar`）、ISO/UDF、CAB。
///
/// `PK` 开头一律视为 ZIP（含仅改名为 `.tar`、`.iso`、`.cab` 的 ZIP），优先于
/// 扩展名判断；`MZ` 开头的 PE（自解压包）同样交给 zip crate，由它定位追加在
/// 可执行文件尾部的中央目录，绝不能按卷映像或扩展名分派到 `seven`；其余格式
/// 按签名识别，TAR/ISO/CAB 再以扩展名兜底。
/// 判断文件是否为传统 ZIP 分卷形态（`.zNN` + `.zip`）。
///
/// 只做轻量检查：`.zNN` 文件要求对应 `.zip` 存在；`.zip` 文件要求对应 `.z01`
/// 存在。完整连续性校验由 `seven::volumes::split_zip_set` 负责。
fn is_split_zip_volume(archive: &Path) -> bool {
    let Some(ext) = archive.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    let is_numbered =
        lower.starts_with('z') && lower.len() > 1 && lower[1..].chars().all(|c| c.is_ascii_digit());
    if is_numbered {
        return archive.with_extension("zip").exists();
    }
    if lower == "zip" {
        return archive.with_extension("z01").exists();
    }
    false
}

/// 旧式传统 RAR 分卷（`.rar` + `.r00`、`.r01` …）的严格预检代理。
///
/// 仅当 `archive` 是**真实的**传统 RAR 续卷（`.r00`、`.r01` …，以及编号进位
/// 后的 `.s00` … `.z99`）时返回同一目录下的 `.rar` 首卷；`.rar` 首卷本身、非
/// RAR 的同名扩展名文件（含传统 ZIP 分卷 `.z01`…、普通 `.zip`）、单卷 RAR 与
/// 其它格式一律返回 `None`，仍交给原有的普通预检。`.zNN` 与 ZIP 分卷同名，
/// 因此这里不按名字排除，只按 RAR 4 签名判定。
/// 缺卷、断号、续卷单独存在、伪装文件或重解析点等异常直接报错，不会猜测首卷。
///
/// 桌面外壳等二进制在拖放分类阶段也通过这个公开入口调用，避免在界面层重复
/// 实现签名、连续性与缺卷规则。
pub fn legacy_rar_first(archive: &Path) -> Result<Option<PathBuf>> {
    // 非旧式续卷命名直接返回 None，不触碰磁盘；`.rar` 首卷也在此处按约定
    // 返回 None，由 seven 的普通预检处理。
    if !is_legacy_rar_continuation_name(archive) {
        return Ok(None);
    }
    seven::legacy_rar_first(archive)
}

/// 文件名是否为旧式传统 RAR 续卷的扩展名形态：`.r00`…`.r99`，编号用尽后
/// 进位为 `.s00` … `.z99`。这里只做零 I/O 的初筛，真正判断交给
/// [`seven::legacy_rar_first`] 的严格预检。
///
/// 传统 ZIP 分卷使用 `.z01`/`.z02`…，与 `.zNN` 旧式 RAR 续卷同名，**不能**按
/// 文件名盲目排除：`.z01`…`.z99` 同样先经过 [`seven::legacy_rar_first`]，它按
/// RAR 4 签名判定，普通 `.zip`/`.z01` 与同名普通文件返回 `None`，随后仍由
/// `is_split_zip_volume` 与 `seven` 的 ZIP 分卷预检按原逻辑处理。
fn is_legacy_rar_continuation_name(archive: &Path) -> bool {
    let Some(extension) = archive.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    // 统一小写后再按字节判断，避免逐字节的大小写不敏感比较。
    let extension = extension.to_ascii_lowercase();
    let bytes = extension.as_bytes();
    bytes.len() == 3
        && (b'r'..=b'z').contains(&bytes[0])
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
}

/// 顶层入口的统一规范化：旧式 RAR 续卷只在此处映射一次到首卷。
///
/// `.zip`、数字分卷、`.partN.rar`、`.rar` 首卷与普通文件都在零 I/O 初筛后
/// 直接返回原路径；`.r00`…`.z99` 会再读少量文件头按 RAR 4 签名判定，只有
/// 真正的旧式续卷才进入严格预检，普通 `.z01` 等 ZIP 分卷仍返回原路径。
fn normalize_legacy_rar(archive: &Path) -> Result<PathBuf> {
    Ok(match legacy_rar_first(archive)? {
        Some(first) => first,
        None => archive.to_path_buf(),
    })
}

fn is_seven_container(archive: &Path) -> Result<bool> {
    // 传统 ZIP 分卷必须交给 7z 处理，因为 zip crate 不支持跨卷格式。
    if is_split_zip_volume(archive) {
        return Ok(true);
    }
    let mut file = File::open(archive)?;
    let head = read_head(&mut file, 512)?;
    if head.starts_with(b"PK") {
        return Ok(false);
    }
    if head_is_7z_or_rar(&head) || head.starts_with(&CAB_SIGNATURE) {
        return Ok(true);
    }
    if head.get(USTAR_OFFSET..USTAR_OFFSET + USTAR_MAGIC.len()) == Some(&USTAR_MAGIC[..]) {
        return Ok(true);
    }
    if head.starts_with(&PE_SIGNATURE) {
        return Ok(false);
    }
    if has_extension(archive, &["tar", "iso", "udf", "cab"]) {
        return Ok(true);
    }
    is_volume_image(&mut file)
}

/// 列出压缩包内所有条目（名称、大小、压缩大小、压缩方法、是否目录）。
///
/// 这是无密码的稳定入口，实际工作交给 [`list_with_password`]。
pub fn list(archive: &Path) -> Result<Vec<Entry>> {
    list_with_password(archive, None)
}

/// 列出压缩包内所有条目；`password` 只用于加密归档。
///
/// 分派顺序：`other` 支持的格式（gzip/xz/bz2/分卷 `.001`）→ `seven` 容器
/// （7z/RAR/TAR/ISO/CAB）→ ZIP。仅改名的 ZIP 仍按 ZIP 处理。
pub fn list_with_password(archive: &Path, password: Option<&str>) -> Result<Vec<Entry>> {
    let archive = normalize_legacy_rar(archive)?;
    let archive = archive.as_path();
    if other::handles(archive) {
        return other::list(archive, password);
    }
    if is_seven_container(archive)? {
        return if password.is_some() {
            seven::list_pw(archive, password)
        } else {
            seven::list(archive)
        };
    }
    list_zip(archive)
}

/// 列出 ZIP 压缩包内所有条目。
fn list_zip(archive: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let zip = ZipArchive::new(File::open(archive)?)?;
    for i in 0..zip.len() {
        let file = zip.by_index_data(i)?;
        entries.push(Entry {
            // zip 9.10: name() -> Result<Cow<str>>；借用超出循环作用域，转自有
            name: file.name()?.into_owned(),
            size: file.size(),
            compressed_size: file.compressed_size(),
            method: format!("{:?}", file.compression()),
            is_dir: file.is_dir(),
        });
    }
    Ok(entries)
}

/// 解压压缩包到目标目录，自动按格式分派（`other` → 7z/RAR/TAR/ISO/CAB → ZIP）。
///
/// 这是旧接口的稳定入口：实际工作交给 [`extract_with_password`]，因此
/// 7z/RAR 等不会再被误当作 ZIP 处理。ZIP 条目不需要密码。
pub fn extract(archive: &Path, dest: &Path, jobs: usize) -> Result<()> {
    extract_with_password(archive, dest, jobs, None)
}

/// 校验压缩包完整性，自动按格式分派（`other` → 7z/RAR/TAR/ISO/CAB → ZIP）。
///
/// 实际工作交给 [`test_with_password`]；这是旧接口的稳定入口。
pub fn test(archive: &Path) -> Result<()> {
    test_with_password(archive, None)
}

/// 解压压缩包到目标目录；`password` 仅用于需要密码的条目。
pub fn extract_with_password(
    archive: &Path,
    dest: &Path,
    jobs: usize,
    password: Option<&str>,
) -> Result<()> {
    let archive = normalize_legacy_rar(archive)?;
    let archive = archive.as_path();
    if other::handles(archive) {
        return other::extract(archive, dest, password);
    }
    if is_seven_container(archive)? {
        // 有密码时走 `_pw` 入口，交给随包引擎解密。
        return if password.is_some() {
            seven::extract_pw(archive, dest, password)
        } else {
            seven::extract(archive, dest)
        };
    }
    if password.is_none() {
        // 无密码时复用 extract 模块的 ZIP 入口，保持旧行为不变。
        extract::extract(archive, dest, jobs)
    } else {
        extract_zip(archive, dest, jobs, password)
    }
}

/// 校验压缩包完整性；`password` 仅用于需要密码的条目。
pub fn test_with_password(archive: &Path, password: Option<&str>) -> Result<()> {
    let archive = normalize_legacy_rar(archive)?;
    let archive = archive.as_path();
    if other::handles(archive) {
        return other::test(archive, password);
    }
    if is_seven_container(archive)? {
        return if password.is_some() {
            seven::test_pw(archive, password)
        } else {
            seven::test(archive)
        };
    }
    if password.is_none() {
        // 无密码时复用 extract 模块的 ZIP 入口，保持旧行为不变。
        extract::test(archive)
    } else {
        test_zip(archive, password)
    }
}

/// 读取单个条目到内存，最多读取 `limit` 字节。
///
/// 所有格式（含 `other` 与 7z/RAR/TAR/ISO/CAB）都通过一个严格有界 writer
/// 接收流式数据：一旦超过 `limit` 立即失败，绝不会先无界缓存再截断。
pub fn read_entry(
    archive: &Path,
    index: usize,
    password: Option<&str>,
    limit: u64,
) -> Result<Vec<u8>> {
    let mut writer = BoundedVecWriter::new(limit);
    stream_entry(archive, index, password, &mut writer)?;
    Ok(writer.into_inner())
}

/// 将单个条目的原始数据流式写入 `out`。
pub fn stream_entry(
    archive: &Path,
    index: usize,
    password: Option<&str>,
    out: &mut dyn Write,
) -> Result<()> {
    let archive = normalize_legacy_rar(archive)?;
    let archive = archive.as_path();
    if other::handles(archive) {
        return other::stream(archive, index, password, out);
    }
    if is_seven_container(archive)? {
        return if password.is_some() {
            seven::stream_pw(archive, index, password, out)
        } else {
            seven::stream(archive, index, out)
        };
    }
    stream_zip(archive, index, password, out)
}

/// 只解压选中的条目到新目录；选择按下标与快照校验后应用。
///
/// 分派与其它入口一致：`other` 支持的格式、7z/RAR/TAR/ISO/CAB、ZIP。
pub fn extract_selected(
    archive: &Path,
    expected: &[Entry],
    indices: &[usize],
    dest: &Path,
    password: Option<&str>,
) -> Result<()> {
    let archive = normalize_legacy_rar(archive)?;
    let archive = archive.as_path();
    if other::handles(archive) {
        return other::selected(archive, expected, indices, dest, password);
    }
    if is_seven_container(archive)? {
        return seven::extract_selected(archive, expected, indices, dest, password);
    }
    extract::extract_selected(archive, expected, indices, dest, password)
}

/// 判断压缩包是否为固实（solid）归档。
///
/// 只有 7z/RAR 有固实概念；ZIP、`other` 支持的格式与 TAR/ISO/CAB 恒为
/// `false`。
pub fn is_solid(archive: &Path) -> Result<bool> {
    let archive = normalize_legacy_rar(archive)?;
    let archive = archive.as_path();
    if other::handles(archive) {
        return Ok(false);
    }
    if is_7z_or_rar(archive)? {
        seven::is_solid(archive)
    } else {
        Ok(false)
    }
}

/// 汇总一个压缩包实际占用的物理字节数与卷数，返回 `(总字节, 卷数)`。
///
/// 旧式传统 RAR 续卷（`.r00`/`.r01` …）先由 [`legacy_rar_first`] 规范化到
/// `.rar` 首卷，再复用各模块已有的分卷预检：RAR 连续分卷（`.part1.rar` /
/// `.part01.rar`）与旧式分卷走 `seven` 的预检，数字分卷（`.001`/`.002` …）
/// 走 `other::volume_paths`。两者都只读取目录项、元数据和卷签名，**既不合并
/// 分卷，也不读取完整内容**；缺卷、断号、续卷入口、符号链接/重解析点与
/// `u64` 溢出都会返回错误，而不是给出一个偏小的数字。
///
/// 不属于任何分卷形态的单个文件按普通 `metadata` 报告 `(文件长度, 1)`。
pub fn archive_footprint(path: &Path) -> Result<(u64, usize)> {
    let normalized = normalize_legacy_rar(path)?;
    let path = normalized.as_path();
    if let Some(footprint) = other::volume_footprint(path)? {
        return Ok(footprint);
    }
    if let Some(footprint) = seven::volume_footprint(path)? {
        return Ok(footprint);
    }
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("读取压缩包 {} 的元数据失败", path.display()))?;
    Ok((metadata.len(), 1))
}

/// 只接收至多 `limit` 字节的内存 writer；越界立即报错，不产生截断数据。
struct BoundedVecWriter {
    data: Vec<u8>,
    limit: u64,
}

impl BoundedVecWriter {
    fn new(limit: u64) -> Self {
        // 预分配有上限，实际增长只跟随已校验的数据。
        let capacity = usize::try_from(limit.min(8 * 1024 * 1024)).unwrap_or(0);
        Self {
            data: Vec::with_capacity(capacity),
            limit,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.data
    }
}

impl Write for BoundedVecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let additional = u64::try_from(buf.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "单次写入长度超出 u64 范围")
        })?;
        let total = (self.data.len() as u64)
            .checked_add(additional)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "条目大小溢出"))?;
        if total > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("条目数据超过读取上限 {} 字节", self.limit),
            ));
        }
        let target = usize::try_from(total)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "条目大小超出本机内存范围"))?;
        self.data
            .try_reserve(target - self.data.len())
            .map_err(|_| io::Error::other("无法为条目分配内存"))?;
        self.data.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 校验并清洗 ZIP 条目名，返回可安全拼接到目标目录的相对路径。
///
/// 拒绝：空名、绝对路径/盘符/UNC/ADS（备用数据流）、`..` 穿越、
/// Windows 保留设备名（含 `COM1.txt`、`CONIN$`、`COM¹`）、非法字符
/// `\ / : * ? " < > |`、控制字符、尾部点/空格、空的内层路径段。
/// 反斜杠按分隔符处理；仅允许目录条目以单个 `/` 结尾；容忍常规 `./` 前缀。
pub(crate) fn safe_path(name: &str) -> Result<PathBuf> {
    let trimmed = name.strip_suffix(['/', '\\']).unwrap_or(name);
    let mut out = PathBuf::new();
    for part in trimmed.split(['/', '\\']).skip_while(|s| *s == ".") {
        if part.is_empty() {
            return Err(anyhow!("非法路径（空路径段）: {name}"));
        }
        if part == "." || part == ".." {
            return Err(anyhow!("非法路径（. 或 .. 路径段）: {name}"));
        }
        validate_component(part, name)?;
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        return Err(anyhow!("非法路径（无有效路径段）: {name}"));
    }
    Ok(out)
}

fn validate_component(part: &str, full: &str) -> Result<()> {
    // 禁止字符与控制字符（含 CR/LF）
    for c in part.chars() {
        if matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
            return Err(anyhow!("非法路径（禁用字符 {:?}）: {full}", c));
        }
    }
    // Windows: 尾部点/空格（盘符/UNC/ADS/冒号已在上面拦截）
    if part.ends_with('.') || part.ends_with(' ') {
        return Err(anyhow!("非法路径（尾部点或空格）: {full}"));
    }
    // Windows 保留设备名，含带扩展名形式（COM1.txt）、CONIN$/CONOUT$、
    // 以及 COM/LPT 的 NTSDC 上标变体（COM¹/COM²/COM³、LPT¹/LPT²/LPT³）。
    const RESERVED: [&str; 30] = [
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "CONIN$",
        "CONOUT$",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "COM\u{00B9}",
        "COM\u{00B2}",
        "COM\u{00B3}",
        "LPT\u{00B9}",
        "LPT\u{00B2}",
        "LPT\u{00B3}",
    ];
    let stem = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end()
        .to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(anyhow!("非法路径（Windows 保留设备名）: {full}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_reports_compressed_size_method_and_is_dir() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("tree");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let payload = b"hello newzip";
        std::fs::write(root.join("a.txt"), payload).unwrap();

        let archive = td.path().join("out.zip");
        create(&archive, &root).unwrap();

        let entries = list(&archive).unwrap();
        assert_eq!(entries.len(), 2);

        let file = entries
            .iter()
            .find(|e| e.name == "a.txt")
            .expect("文件条目缺失");
        assert!(!file.is_dir);
        assert_eq!(file.size, payload.len() as u64);
        assert!(file.compressed_size > 0);
        assert_eq!(file.method, "Deflated");

        let dir = entries
            .iter()
            .find(|e| e.name == "sub/")
            .expect("目录条目缺失");
        assert!(dir.is_dir);
        assert_eq!(dir.size, 0);
        assert_eq!(dir.compressed_size, 0);
        assert_eq!(dir.method, "Stored");
    }

    #[test]
    fn accepts_normal_paths() {
        assert_eq!(
            safe_path("a/b.txt").unwrap(),
            PathBuf::from("a").join("b.txt")
        );
        assert_eq!(
            safe_path("./a/b.txt").unwrap(),
            PathBuf::from("a").join("b.txt")
        );
        assert_eq!(safe_path(".hidden").unwrap(), PathBuf::from(".hidden"));
    }

    #[test]
    fn backslash_is_separator() {
        assert_eq!(
            safe_path("a\\b\\c.txt").unwrap(),
            PathBuf::from("a").join("b").join("c.txt")
        );
    }

    #[test]
    fn single_trailing_slash_for_dirs() {
        assert_eq!(safe_path("a/b/").unwrap(), PathBuf::from("a").join("b"));
    }

    #[test]
    fn rejects_empty() {
        assert!(safe_path("").is_err());
        assert!(safe_path("./").is_err());
    }

    #[test]
    fn rejects_traversal() {
        assert!(safe_path("../a").is_err());
        assert!(safe_path("a/../../b").is_err());
        assert!(safe_path("..").is_err());
        assert!(safe_path("a/../b").is_err());
    }

    #[test]
    fn rejects_absolute_drive_unc_ads() {
        assert!(safe_path("/etc/passwd").is_err());
        assert!(safe_path("\\server\\share").is_err());
        assert!(safe_path("C:/windows/x").is_err());
        assert!(safe_path("C:\\x").is_err());
        assert!(safe_path("a:b").is_err()); // ADS / 盘符冒号
        assert!(safe_path("file.txt:evil").is_err());
    }

    #[test]
    fn rejects_reserved_device_names() {
        for n in [
            "CON", "nul", "COM1", "com9", "LPT1", "COM1.txt", "con.txt", "aux.dat",
        ] {
            assert!(safe_path(n).is_err(), "应拒绝保留设备名: {n}");
        }
        assert!(safe_path("dir/COM2/x").is_err());
        // 非保留名不应误杀
        assert!(safe_path("compact.txt").is_ok());
        assert!(safe_path("configuration").is_ok());
    }

    #[test]
    fn rejects_all_extended_reserved_devices() {
        // 与 validate_component 中 RESERVED 清单一一对应
        const DEVICES: [&str; 30] = [
            "CON",
            "PRN",
            "AUX",
            "NUL",
            "CONIN$",
            "CONOUT$",
            "COM1",
            "COM2",
            "COM3",
            "COM4",
            "COM5",
            "COM6",
            "COM7",
            "COM8",
            "COM9",
            "LPT1",
            "LPT2",
            "LPT3",
            "LPT4",
            "LPT5",
            "LPT6",
            "LPT7",
            "LPT8",
            "LPT9",
            "COM\u{00B9}",
            "COM\u{00B2}",
            "COM\u{00B3}",
            "LPT\u{00B9}",
            "LPT\u{00B2}",
            "LPT\u{00B3}",
        ];
        for d in DEVICES {
            assert!(safe_path(d).is_err(), "应拒绝保留设备名: {d}");
            assert!(safe_path(&d.to_lowercase()).is_err(), "应拒绝小写形式: {d}");
        }
        // 带扩展名、尾部空格、子目录/作为目录段等变体
        for n in [
            "COM1.txt",
            "con.txt",
            "aux.dat",
            "NUL .txt",
            "CONIN$.log",
            "CONOUT$ ",
            "COM\u{00B9}.txt",
            "LPT\u{00B3}.log",
            "dir/COM2/x",
            "nul/whatever",
            "a/CONIN$/b",
        ] {
            assert!(safe_path(n).is_err(), "应拒绝保留设备名变体: {n}");
        }
        // 非保留名不应误杀（含相近前缀）
        for ok in [
            "compact.txt",
            "configuration",
            "console",
            "com10.txt",
            "com\u{2070}",
        ] {
            assert!(safe_path(ok).is_ok(), "不应误杀: {ok}");
        }
    }

    #[test]
    fn rejects_forbidden_chars_and_controls() {
        for bad in [
            "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "a\nb", "a\tb", "a\u{1}b",
        ] {
            assert!(safe_path(bad).is_err(), "应拒绝: {bad}");
        }
    }

    #[test]
    fn rejects_trailing_dots_spaces() {
        assert!(safe_path("a.").is_err());
        assert!(safe_path("a ").is_err());
        assert!(safe_path("a/b. ").is_err());
        assert!(safe_path("a .b/c").is_ok()); // 仅尾部受影响，内部空格/点合法
        assert!(safe_path("a/./b").is_err()); // 内层 . 段（仅允许开头 ./）
    }

    #[test]
    fn rejects_empty_interior_components() {
        assert!(safe_path("a//b").is_err());
        assert!(safe_path("a\\\\b").is_err());
        assert_eq!(safe_path("a/").unwrap(), std::path::Path::new("a")); // 单个尾部斜杠合法
    }

    /// 数字分卷：只累加各卷元数据长度，缺卷必须报错而不是只统计已有卷。
    #[test]
    fn archive_footprint_sums_numeric_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let mut total = 0_u64;
        for (name, len) in [
            ("样本.zip.001", 10_usize),
            ("样本.zip.002", 20),
            ("样本.zip.003", 30),
        ] {
            std::fs::write(dir.path().join(name), vec![0x41_u8; len]).unwrap();
            total += len as u64;
        }
        let first = dir.path().join("样本.zip.001");
        assert_eq!(archive_footprint(&first).unwrap(), (total, 3));

        // 非分卷的单文件按普通 metadata 处理。
        let single = dir.path().join("普通.zip");
        std::fs::write(&single, b"single").unwrap();
        assert_eq!(archive_footprint(&single).unwrap(), (6, 1));

        // 缺卷：不连续时拒绝，绝不悄悄给出偏小的合计。
        std::fs::remove_file(dir.path().join("样本.zip.002")).unwrap();
        assert!(archive_footprint(&first).is_err());
    }

    /// RAR 连续分卷：只读取元数据与各卷 RAR 签名，不合并、不解压。
    #[test]
    fn archive_footprint_sums_rar_part_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let mut total = 0_u64;
        for (name, len) in [
            ("合集.part1.rar", 100_usize),
            ("合集.part2.rar", 200),
            ("合集.part3.rar", 300),
        ] {
            let mut bytes = vec![0_u8; len];
            bytes[..RAR4_SIGNATURE.len()].copy_from_slice(&RAR4_SIGNATURE);
            std::fs::write(dir.path().join(name), bytes).unwrap();
            total += len as u64;
        }
        let first = dir.path().join("合集.part1.rar");
        assert_eq!(archive_footprint(&first).unwrap(), (total, 3));

        // 续卷不能单独统计。
        let part3 = dir.path().join("合集.part3.rar");
        assert!(archive_footprint(&part3).is_err());

        // 缺卷：删掉中间一卷后必须报错。
        std::fs::remove_file(dir.path().join("合集.part2.rar")).unwrap();
        assert!(archive_footprint(&first).is_err());
    }

    /// 传统 ZIP 分卷（`.z01`/`.z02`/…/`.zip`）：累加各卷长度，缺卷报错。
    #[test]
    fn archive_footprint_sums_split_zip_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let mut total = 0_u64;
        let sizes = [
            ("demo.z01", 100_usize),
            ("demo.z02", 200),
            ("demo.zip", 300),
        ];
        for (name, len) in sizes {
            std::fs::write(dir.path().join(name), vec![0_u8; len]).unwrap();
            total += len as u64;
        }

        let from_z01 = dir.path().join("demo.z01");
        assert_eq!(archive_footprint(&from_z01).unwrap(), (total, 3));

        let from_zip = dir.path().join("demo.zip");
        assert_eq!(archive_footprint(&from_zip).unwrap(), (total, 3));

        // 普通单文件 .zip 不影响，按单卷处理。
        let single = dir.path().join("single.zip");
        std::fs::write(&single, b"single").unwrap();
        assert_eq!(archive_footprint(&single).unwrap(), (6, 1));

        // 缺少 .zip 尾卷报错。
        std::fs::remove_file(&from_zip).unwrap();
        assert!(archive_footprint(&from_z01).is_err());
    }

    /// 真实 RAR4 三卷样本（`NEWZIP_V6_FIXTURES` 下
    /// `test_rar_multivolume_single_file.part1.rar`）合计 20432 字节。
    #[test]
    #[ignore = "需要 NEWZIP_V6_FIXTURES 中的真实 RAR4 三卷样本"]
    fn archive_footprint_matches_the_real_rar4_sample() {
        let Some(dir) = std::env::var_os("NEWZIP_V6_FIXTURES") else {
            eprintln!("跳过：未设置 NEWZIP_V6_FIXTURES");
            return;
        };
        let first = PathBuf::from(dir).join("test_rar_multivolume_single_file.part1.rar");
        assert!(first.is_file(), "缺少样例 {}", first.display());
        assert_eq!(archive_footprint(&first).unwrap(), (20432, 3));
    }
}
