//! RAR 4/5 连续分卷（`.part1.rar` / `.part01.rar` …）的引擎前预检。
//!
//! `7z.exe` 能从**首卷**读取整组分卷，但如果不做预检，缺卷、编号断档、混入
//! 其它格式或指向别处的重解析点都会在引擎内部被“尽力解释”，从而可能返回一个
//! 看似成功、实际只覆盖部分数据的列表。这个模块只做一件事：在调用引擎之前，
//! 把同一目录里的 `.partN.rar` 集合认全、核对签名与编号连续性，并对每个卷持有
//! 只读共享句柄（Windows 上拒绝写共享），使引擎运行期间这些文件无法被替换或
//! 改写。
//!
//! 这里只识别 RAR 分卷：内容签名必须是 RAR 4/5，且只允许从首卷进入。后续卷
//! 单独打开会得到明确的中文提示，而不是让 7z 去猜一个缺失的开头。引擎声明的
//! `Multivolume` / `Volume Index` / `Volumes` / `Total Physical Size` 由
//! [`VolumeSet::verify_declared`] 与实际集合逐项核对。
//!
//! 除 `.partN.rar` 之外，这里还识别 RAR 4 的**旧式**连续分卷
//! （`.rar` + `.r00` … `.r99` + `.s00` …）：[`prepare`] 先按 `.partN` 处理，
//! 文件名不是 `.partN` 形态时才交给 [`legacy`] 识别整组；[`legacy_rar_first`]
//! 则把真正的旧式续卷入口归一化到首卷。旧式组的 7z 头不打印 `Volume Index`，
//! 只有经过 [`legacy`] 严格预检的整组允许这一缺省（见
//! [`VolumeSet::legacy`]），其余入口绝不放松。

use anyhow::{Context, Result, anyhow, bail};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::{RAR4_SIGNATURE, RAR5_SIGNATURE};

mod legacy;

/// 旧式 RAR 续卷入口归一化，见 [`legacy::legacy_rar_first`]。
///
/// 这里用函数包装而不是 `pub(super) use` 再导出：`legacy` 里的实现只有父模块
/// 可见，直接用 `use` 提升可见性会触发 E0364/E0603，包一层转发函数既保留了
/// 同样的签名，也让可见性保持在合法范围内。
pub(super) fn legacy_rar_first(path: &Path) -> Result<Option<PathBuf>> {
    legacy::legacy_rar_first(path)
}

/// `FILE_SHARE_READ`：允许引擎只读打开，同时拒绝任何写入/删除共享。
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x0000_0001;
/// `FILE_ATTRIBUTE_REPARSE_POINT`：重解析点（符号链接、挂载点等）一律拒绝。
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 分卷文件名里的 `.partN` 结构：`<prefix>.part<number><suffix>`。
///
/// `prefix` 以小写形式保存，用于 Windows 上不区分大小写的同组判断；`suffix`
/// 只接受空串或 `.rar`（大小写不敏感），因此 `x.part1.7z`、`x.part1.rar.bak`
/// 都不会被误认成分卷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PartName {
    pub(super) prefix: String,
    pub(super) number: u64,
    pub(super) suffix: String,
}

impl PartName {
    /// 解析一个文件名；不是 `.partN[.rar]` 形态时返回 `None`。
    pub(super) fn parse(name: &str) -> Option<Self> {
        // 只用 ASCII 小写化来查找标记：字节长度不变，因此索引对原串同样有效。
        let lower = name.to_ascii_lowercase();
        let marker = lower.rfind(".part")?;
        let rest = name.get(marker + ".part".len()..)?;
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let number = rest.get(..digits)?.parse::<u64>().ok()?;
        let suffix = rest.get(digits..)?.to_string();
        if !suffix.is_empty() && !suffix.eq_ignore_ascii_case(".rar") {
            return None;
        }
        Some(Self {
            prefix: name.get(..marker)?.to_lowercase(),
            number,
            suffix,
        })
    }

    /// 两个文件名是否属于同一个分卷集合（同前缀、同后缀）。
    fn same_set(&self, other: &Self) -> bool {
        self.prefix == other.prefix && self.suffix.eq_ignore_ascii_case(&other.suffix)
    }
}

/// 分卷内容签名族；同一套分卷必须完全一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeFormat {
    Rar4,
    Rar5,
}

/// 分卷集合的种类，决定入口点校验策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VolumeKind {
    /// RAR `.partN.rar`：只能从首卷进入。
    Rar,
    /// 传统 ZIP 分卷 `.z01`/`.z02`/…/`.zip`：7z 可从任意卷读取。
    SplitZip,
}

/// 一套已预检、并在引擎运行期间保持只读句柄的分卷。
#[derive(Debug)]
pub(super) struct VolumeSet {
    /// 按分卷编号升序排列；传给引擎的文件是入口点本身。
    files: Vec<PathBuf>,
    /// 与 `files` 一一对应的只读句柄；引擎运行期间一直持有。
    locks: Vec<File>,
    /// 预检时从上述句柄读到的各卷字节数之和。
    total_bytes: u64,
    /// 分卷类型。
    kind: VolumeKind,
    /// 是否是旧式 RAR（`.rar` + `.r00`…）组。这种组没有 `.partN` 的卷号，
    /// 7z 的包头与条目都不打印 `Volume Index`；标记只能由 [`legacy`] 的严格
    /// 预检产生。
    legacy: bool,
}

impl VolumeSet {
    /// 分卷类型。
    pub(super) fn kind(&self) -> VolumeKind {
        self.kind
    }

    /// 是否为旧式 RAR（`.rar` + `.r00`…）分卷组。
    pub(super) fn legacy(&self) -> bool {
        self.legacy
    }

    /// 旧式 RAR 分卷组：句柄与合计字节来自 [`legacy`] 的逐卷预检。
    pub(super) fn from_legacy(files: Vec<PathBuf>, locks: Vec<File>, total_bytes: u64) -> Self {
        Self {
            files,
            locks,
            total_bytes,
            kind: VolumeKind::Rar,
            legacy: true,
        }
    }
}

impl VolumeSet {
    /// 实际分卷数。
    pub(super) fn count(&self) -> usize {
        self.files.len()
    }

    /// `index` 是否落在实际卷数范围内；有效整套允许条目 `Volume Index` 在
    /// `[0, n)` 之间。
    pub(super) fn contains_index(&self, index: u64) -> bool {
        index < self.count() as u64
    }

    /// 通过预检时打开的句柄重新读取各卷大小并求和。
    ///
    /// 句柄在 Windows 上以 `FILE_SHARE_READ` 打开，因此这里的读数不会被并发
    /// 写入改变；一旦发现集合已变，调用方必须失败而不是继续解压。
    pub(super) fn actual_total_bytes(&self) -> Result<u64> {
        let mut total = 0_u64;
        for (path, file) in self.files.iter().zip(&self.locks) {
            let meta = file
                .metadata()
                .with_context(|| format!("读取分卷元数据失败: {}", path.display()))?;
            if !meta.is_file() {
                bail!("分卷 {} 已不是普通文件，拒绝处理", path.display());
            }
            total = total
                .checked_add(meta.len())
                .ok_or_else(|| anyhow!("分卷总字节数溢出 u64"))?;
        }
        Ok(total)
    }

    /// 分卷所在目录，仅用于错误信息。
    fn directory(&self) -> &Path {
        self.files
            .first()
            .and_then(|path| path.parent())
            .unwrap_or_else(|| Path::new("."))
    }

    /// 核对 7z 头声明的分卷信息与预检结果。
    ///
    /// 只有 `Multivolume = +`、`Volume Index = 0`（旧式 RAR 组允许完全没有该
    /// 字段）、`Volumes` 等于实际卷数、`Total Physical Size` 等于实际总字节时
    /// 才放行；任何一项缺失或不一致都失败，从而把缺卷、多余卷和非首卷入口挡在
    /// 引擎之外。
    pub(super) fn verify_declared(
        &self,
        archive: &Path,
        declared_index: Option<u64>,
        declared_volumes: Option<u64>,
        declared_total: Option<u64>,
    ) -> Result<()> {
        match declared_index {
            Some(0) => {}
            Some(index) if self.kind == VolumeKind::SplitZip && self.contains_index(index) => {}
            Some(index) => bail!(
                "压缩包 {} 的 7z 头声明 Volume Index = {index}，只有首卷（Volume Index = 0）允许进入",
                archive.display()
            ),
            // 旧式 RAR（`.rar` + `.r00`…）的包头没有 Volume Index：这是旧格式
            // 的既定缺省，只有经过 [`legacy`] 严格预检的整组允许省略；单卷、
            // `.partN` 与传统 ZIP 分卷入口照旧拒绝。
            None if self.legacy => {}
            None => bail!(
                "压缩包 {} 的 7z 头没有声明 Volume Index，无法确认分卷入口位置",
                archive.display()
            ),
        }

        let actual_count = self.count() as u64;
        match declared_volumes {
            Some(declared) if declared == actual_count => {}
            Some(declared) if declared > actual_count => bail!(
                "压缩包 {} 缺卷：7z 声明 {declared} 卷，{} 中只有 {actual_count} 个连续分卷",
                archive.display(),
                self.directory().display()
            ),
            Some(declared) => bail!(
                "压缩包 {} 有多余卷：7z 声明 {declared} 卷，{} 中却有 {actual_count} 个连续分卷",
                archive.display(),
                self.directory().display()
            ),
            None => bail!(
                "压缩包 {} 的分卷头没有声明 Volumes，无法核对分卷数量",
                archive.display()
            ),
        }

        let actual_total = self.actual_total_bytes()?;
        if actual_total != self.total_bytes {
            bail!(
                "压缩包 {} 的分卷合计字节数在预检后由 {} 变为 {}，分卷集合已变化，拒绝处理",
                archive.display(),
                self.total_bytes,
                actual_total
            );
        }
        match declared_total {
            Some(declared) if declared == actual_total => {}
            Some(declared) => bail!(
                "压缩包 {} 的 Total Physical Size = {declared} 与实际 {actual_count} 个分卷合计 \
                 {actual_total} 字节不一致，分卷集合不完整或有多余卷",
                archive.display()
            ),
            None => bail!(
                "压缩包 {} 的分卷头没有声明 Total Physical Size，无法核对分卷总字节",
                archive.display()
            ),
        }
        Ok(())
    }
}

/// 识别并预检 `.partN.rar` 分卷集合（随后是旧式 `.rar` + `.r00`… 组）。
///
/// `.partN.rar` 形态优先：返回 `None` 表示文件名不是 `.partN` 分卷形态，此时
/// 继续交给 [`legacy`] 识别旧式 RAR 组；两者都不是就返回 `None`，调用方按原来
/// 的单卷路径处理（单卷头里出现 `Multivolume = +` 仍然会被拒绝）。返回 `Some`
/// 时保证：
///
/// * 传入的是**首卷**（`.part1.rar` / `.part01.rar`，或旧式 `.rar`）；
/// * 同一目录下同组文件编号从 1（或 `.r00`）开始严格连续、没有重号；
/// * 每个卷都是普通文件（符号链接、重解析点、目录一律拒绝）；
/// * 每个卷开头都是同一版本的 RAR 4/5 签名（旧式组进一步要求 RAR 4 主头）；
/// * 所有卷的只读句柄被持有到集合被丢弃为止。
pub(super) fn prepare(archive: &Path) -> Result<Option<VolumeSet>> {
    let Some(name) = archive.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let Some(part) = PartName::parse(name) else {
        // 不是 `.partN.rar`：继续识别旧式 RAR 组（`.rar` + `.r00`…）。
        return legacy::prepare(archive);
    };
    if part.number != 1 {
        bail!(
            "压缩包 {} 是 RAR 分卷的续卷（第 {} 卷），只能从首卷 .part1.rar / .part01.rar 进入",
            archive.display(),
            part.number
        );
    }

    let directory = match archive.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let listing = fs::read_dir(directory)
        .with_context(|| format!("无法列出分卷所在目录 {}", directory.display()))?;
    let mut found: Vec<(u64, PathBuf)> = Vec::new();
    for entry in listing {
        let entry =
            entry.with_context(|| format!("读取分卷目录项失败: {}", directory.display()))?;
        let file_name = entry.file_name();
        let Some(other_name) = file_name.to_str() else {
            continue;
        };
        let Some(other) = PartName::parse(other_name) else {
            continue;
        };
        if !part.same_set(&other) {
            continue;
        }
        found.push((other.number, entry.path()));
    }
    found.sort_by_key(|(number, _)| *number);

    let mut numbers: Vec<u64> = found.iter().map(|(number, _)| *number).collect();
    let unique_len = {
        numbers.dedup();
        numbers.len()
    };
    if unique_len != found.len() {
        bail!(
            "压缩包 {} 所在目录下存在编号相同的多个分卷文件，拒绝歧义",
            archive.display()
        );
    }
    match numbers.first().copied() {
        Some(1) => {}
        Some(first) => bail!(
            "压缩包 {} 缺卷：找不到首卷 .part1.rar / .part01.rar（编号从第 {first} 卷开始）",
            archive.display()
        ),
        None => bail!("压缩包 {} 的分卷集合为空，拒绝处理", archive.display()),
    }
    for window in numbers.windows(2) {
        if window[1] != window[0].saturating_add(1) {
            bail!(
                "压缩包 {} 缺卷：缺少第 {} 卷（第 {} 卷与第 {} 卷之间不连续）",
                archive.display(),
                window[0].saturating_add(1),
                window[0],
                window[1]
            );
        }
    }

    let first = &found[0].1;
    let first_name = first
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !first_name.eq_ignore_ascii_case(name) {
        bail!(
            "压缩包 {} 不是该分卷集合的首卷（首卷为 {}），只能从首卷进入",
            archive.display(),
            first.display()
        );
    }

    let mut files = Vec::with_capacity(found.len());
    let mut locks = Vec::with_capacity(found.len());
    let mut total_bytes = 0_u64;
    let mut format: Option<VolumeFormat> = None;
    for (_, path) in found {
        let (mut file, len) = open_locked(&path)?;
        let signature = read_signature(&mut file)
            .with_context(|| format!("读取分卷签名失败: {}", path.display()))?;
        let Some(signature) = signature else {
            bail!(
                "分卷 {} 不是 RAR 4/5 分卷文件（缺少 RAR 签名），拒绝按多卷处理",
                path.display()
            );
        };
        match format {
            None => format = Some(signature),
            Some(expected) if expected == signature => {}
            Some(_) => bail!(
                "分卷 {} 的 RAR 版本与首卷不一致，拒绝混合处理",
                path.display()
            ),
        }
        total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| anyhow!("分卷总字节数溢出 u64"))?;
        files.push(path);
        locks.push(file);
    }

    Ok(Some(VolumeSet {
        files,
        locks,
        total_bytes,
        kind: VolumeKind::Rar,
        legacy: false,
    }))
}

/// 传统 ZIP 分卷（`.z01` / `.z02` / … / `.zip`）的索引类型。
enum SplitZipIndex {
    Numbered(u64),
    Zip,
}

/// 解析传统 ZIP 分卷文件名。
///
/// 返回 `(stem, index)`，其中 `stem` 是去掉最后一段扩展名之前的原始文件名，
/// `index` 指示它是 `.zip` 还是 `.zNN`。
fn split_zip_name(name: &str) -> Option<(&str, SplitZipIndex)> {
    let lower = name.to_ascii_lowercase();
    let dot = lower.rfind('.')?;
    let ext = &lower[dot + 1..];
    let stem = name.get(..dot)?;
    if ext == "zip" {
        return Some((stem, SplitZipIndex::Zip));
    }
    if ext.starts_with('z') && ext.len() > 1 && ext[1..].chars().all(|c| c.is_ascii_digit()) {
        let number = ext[1..].parse::<u64>().ok()?;
        return Some((stem, SplitZipIndex::Numbered(number)));
    }
    None
}

/// 识别并预检传统 ZIP 分卷集合（`.z01`、`.z02` … `.zip`）。
///
/// 返回 `None` 表示文件名不是该分卷形态；返回 `Some` 时保证：
///
/// * 同一目录下存在对应的 `.zip` 尾卷；
/// * 编号从 `.z01` 开始严格连续、没有断档或重号；
/// * 每个卷都是普通文件（符号链接、重解析点、目录一律拒绝）；
/// * 所有卷的只读句柄被持有到集合被丢弃为止。
///
/// 入口点可以是该集合中的任意一个分卷（例如 `.z01` 或 `.zip`）。
pub(super) fn split_zip_set(archive: &Path) -> Result<Option<VolumeSet>> {
    let Some(name) = archive.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let Some((stem, _)) = split_zip_name(name) else {
        return Ok(None);
    };

    let directory = match archive.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };

    let mut z_volumes: Vec<(u64, PathBuf)> = Vec::new();
    let mut zip_volume: Option<PathBuf> = None;

    let listing = fs::read_dir(directory)
        .with_context(|| format!("无法列出分卷所在目录 {}", directory.display()))?;
    for entry in listing {
        let entry =
            entry.with_context(|| format!("读取分卷目录项失败: {}", directory.display()))?;
        let file_name = entry.file_name();
        let Some(other_name) = file_name.to_str() else {
            continue;
        };
        let Some((other_stem, index)) = split_zip_name(other_name) else {
            continue;
        };
        if !other_stem.eq_ignore_ascii_case(stem) {
            continue;
        }
        match index {
            SplitZipIndex::Zip => zip_volume = Some(entry.path()),
            SplitZipIndex::Numbered(n) => z_volumes.push((n, entry.path())),
        }
    }

    let Some(zip_volume) = zip_volume else {
        bail!(
            "压缩包 {} 是传统 ZIP 分卷，但缺少对应的 .zip 尾卷",
            archive.display()
        );
    };

    if z_volumes.is_empty() {
        return Ok(None);
    }

    z_volumes.sort_by_key(|(n, _)| *n);

    let mut files: Vec<PathBuf> = Vec::with_capacity(z_volumes.len() + 1);
    let mut locks: Vec<File> = Vec::with_capacity(z_volumes.len() + 1);
    let mut total_bytes = 0_u64;

    for (i, (number, path)) in z_volumes.iter().enumerate() {
        let expected = i as u64 + 1;
        if *number != expected {
            bail!(
                "压缩包 {} 的分卷编号不连续，缺少 .z{expected:02}，实际为 .z{number:02}",
                archive.display()
            );
        }
        let (file, len) =
            open_locked(path).with_context(|| format!("预检 ZIP 分卷失败: {}", path.display()))?;
        total_bytes = total_bytes
            .checked_add(len)
            .ok_or_else(|| anyhow!("分卷总字节数溢出 u64"))?;
        files.push(path.clone());
        locks.push(file);
    }

    let (zip_file, zip_len) = open_locked(&zip_volume)
        .with_context(|| format!("预检 ZIP 尾卷失败: {}", zip_volume.display()))?;
    total_bytes = total_bytes
        .checked_add(zip_len)
        .ok_or_else(|| anyhow!("分卷总字节数溢出 u64"))?;
    files.push(zip_volume);
    locks.push(zip_file);

    Ok(Some(VolumeSet {
        files,
        locks,
        total_bytes,
        kind: VolumeKind::SplitZip,
        legacy: false,
    }))
}

/// 以只读（Windows 上拒绝写共享）方式打开一个分卷，并要求它是普通文件。
///
/// 句柄随 [`VolumeSet`] 存活到本次操作结束，因此引擎运行期间无法替换卷文件。
fn open_locked(path: &Path) -> Result<(File, u64)> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("读取分卷元数据失败: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("分卷 {} 是符号链接，拒绝处理", path.display());
    }
    if !meta.is_file() {
        bail!("分卷 {} 不是普通文件，拒绝处理", path.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            bail!("分卷 {} 是重解析点，拒绝处理", path.display());
        }
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(FILE_SHARE_READ);
    }
    let file = options
        .open(path)
        .with_context(|| format!("以只读共享方式打开分卷失败: {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("读取已打开分卷的元数据失败: {}", path.display()))?;
    if !meta.is_file() {
        bail!("已打开的分卷 {} 不是普通文件", path.display());
    }
    Ok((file, meta.len()))
}

/// 读取文件开头的 RAR 4/5 签名。
fn read_signature(file: &mut File) -> Result<Option<VolumeFormat>> {
    let mut head = [0_u8; 8];
    let mut len = 0_usize;
    while len < head.len() {
        match file.read(&mut head[len..]) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let head = &head[..len];
    if head.starts_with(&RAR4_SIGNATURE) {
        Ok(Some(VolumeFormat::Rar4))
    } else if head.starts_with(&RAR5_SIGNATURE) {
        Ok(Some(VolumeFormat::Rar5))
    } else {
        Ok(None)
    }
}
