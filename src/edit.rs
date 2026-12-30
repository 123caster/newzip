//! 包内编辑：新增、删除、改名、建目录、替换内容与包注释。
//!
//! 对外暴露的路径全部是包内相对路径：`/` 分隔、无尾斜杠、根目录为空串。
//! [`Change::Rename`] 的 `from`/`to` 都是完整的相对路径且必须同父目录，改名会
//! 一并搬移目标目录的全部后代（包括包内并未显式记录的隐式目录）；
//! [`Change::Delete`] 需要调用方传入所有后代的原始索引，缺少任何一个都会被拒绝，
//! 以免留下孤儿条目。[`Change::Replace`] 按原始索引直接替换单个文件条目的内容，
//! 名称、索引顺序、其余条目和包注释都保持不变；只接受不超过 2 MiB 的内容，
//! 越界索引与目录条目一律拒绝。
//!
//! 每次编辑都先把结果写进原包同目录下的独立临时 ZIP，重新打开并逐条比对名称、
//! 大小、压缩大小、CRC 与压缩方法后，才原子替换原包；任何一步失败都会删除临时
//! 文件，原包字节保持不变。未改动的条目通过 `raw_copy_file` 原样复制，压缩数据、
//! 时间戳和额外字段都不重新编码；包注释默认按原始字节保留，只有
//! [`Change::Comment`] 才会重写。
//!
//! 加密条目只读：含加密条目的包可以编辑，但加密条目会自动原样搬运（加密标志、
//! AES 校验值与压缩数据都不解密、不重编码），针对它们的删除、改名与替换一律
//! 拒绝；新增与替换的条目不会加密。整条链路都不需要密码，因此也没有任何密码
//! 被读入内存或写入磁盘。
//!
//! 只接受普通 `.zip` 文件：非 Stored/Deflated 的未加密条目、不安全的包内路径、
//! 符号链接/重解析点、重名或仅大小写不同的条目、文件与目录的父子冲突、与调用方
//! 传入快照不一致的条目，以及编辑期间被其他程序改动过的包，都会在写盘前被拒绝。

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use walkdir::WalkDir;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::{CompressionMethod, ZipArchive};

/// 条目数上限，与 extract / seven 模块保持一致。
const MAX_ENTRIES: usize = 1_000_000;
/// 总解压大小上限（512 GiB），与 extract / seven 模块保持一致。
const MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// 打开原包时的读缓冲（128 KiB），与 extract 保持一致。
const ARCHIVE_BUF: usize = 128 * 1024;
/// 单个条目达到 4 GiB - 1 字节时需要 ZIP64。
const LARGE_FILE_THRESHOLD: u64 = u32::MAX as u64;
/// 包注释长度上限（ZIP 注释长度为 16 位）。
const MAX_COMMENT: usize = u16::MAX as usize;
/// 直接替换单个文件内容的大小上限（2 MiB），避免编辑时把整包撑得过大。
const MAX_REPLACE: usize = 2 * 1024 * 1024;

/// `FILE_ATTRIBUTE_REPARSE_POINT`（junction / 挂载点 / 符号链接）。
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// 一次编辑操作。所有包内路径都是 `/` 分隔、无尾斜杠的相对路径，
/// 根目录用空串表示。
#[derive(Debug, Clone)]
pub enum Change {
    /// 把本机路径加入包内目录 `dir`（空串表示根目录）。
    ///
    /// 每个文件或目录都保留自己的顶层名，可一次多选；目录会递归加入并保留空目录。
    Add { dir: String, paths: Vec<PathBuf> },
    /// 按原始索引删除条目，必须同时给出被删目录的全部后代。
    Delete(Vec<usize>),
    /// 在同一父目录内把 `from` 改成 `to`，目录会连同全部后代一起改名。
    Rename { from: String, to: String },
    /// 新建目录条目。
    Mkdir(String),
    /// 重写包注释。
    Comment(String),
    /// 按原始索引直接替换单个文件条目的内容，名称与顺序保持不变。
    Replace { index: usize, bytes: Vec<u8> },
}

/// 一个来自原包的条目，用于原样复制与写后校验。
struct SourceEntry {
    /// 中央目录中的原始名称，未改动时原样写回。
    raw_name: String,
    /// 归一化后的包内相对路径（目录不带尾斜杠）。
    rel: String,
    /// 小写比较键，用于大小写冲突检查。
    key: String,
    is_dir: bool,
    size: u64,
    compressed_size: u64,
    crc: u32,
    method: String,
    /// 加密条目只读：可以原样搬运，但不能删除、改名或替换。
    encrypted: bool,
}

/// 待追加的新条目。
struct Added {
    /// 归一化后的包内相对路径（目录不带尾斜杠）。
    rel: String,
    is_dir: bool,
    /// 文件条目的本机源路径；目录条目为 `None`。
    source: Option<PathBuf>,
    /// 计划时的文件大小，用于总大小上限检查；目录为 0。
    size: u64,
}

/// 一次编辑的完整计划。
struct Plan {
    /// 每个原始条目在输出中的新名称；`None` 表示删除。
    names: Vec<Option<String>>,
    /// 追加到输出末尾的新条目，按名称排序。
    added: Vec<Added>,
    /// 新的包注释（UTF-8）；`None` 表示按原始字节保留。
    comment: Option<String>,
    /// 按原始索引就地替换内容的新条目；名称、顺序与注释都不变。
    replaced: HashMap<usize, Vec<u8>>,
}

/// 写后校验期望看到的条目。
struct OutputEntry {
    raw_name: String,
    is_dir: bool,
    size: u64,
    /// 原始数据复制时还要求压缩大小、CRC 与压缩方法完全一致。
    raw: Option<(u64, u32, String)>,
    /// 直接重写内容的条目在校验时逐字节比对的期望数据。
    data: Option<Vec<u8>>,
}

/// 原包在编辑开始时的指纹，用来发现编辑期间的外部改动。
struct Snapshot {
    len: u64,
    modified: Option<SystemTime>,
}

impl Snapshot {
    fn take(archive: &Path) -> Result<Self> {
        let meta = fs::metadata(archive)
            .with_context(|| format!("读取压缩包信息失败: {}", archive.display()))?;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    fn verify(&self, archive: &Path) -> Result<()> {
        let meta = fs::metadata(archive)
            .with_context(|| format!("读取压缩包信息失败: {}", archive.display()))?;
        if meta.len() != self.len || meta.modified().ok() != self.modified {
            bail!(
                "压缩包 {} 在编辑期间被其他程序修改，已放弃写入",
                archive.display()
            );
        }
        Ok(())
    }
}

/// 应用一次编辑；成功后原包被原子替换，失败时原包保持不变。
///
/// `expected` 必须是调用方最近一次 [`crate::list`] / 上层列表得到的结果，用于
/// 拒绝过期快照：条目数量、名称、大小、压缩大小与压缩方法必须与当前包完全一致。
pub fn apply(archive: &Path, expected: &[crate::Entry], change: Change) -> Result<()> {
    ensure_plain_zip(archive)?;
    let snapshot = Snapshot::take(archive)?;

    let mut zip = open_archive(archive)?;
    let entries = preflight(&mut zip, archive)?;
    check_expected(&entries, expected, archive)?;
    let stored_comment = zip.comment().to_vec();

    let plan = match change {
        Change::Add { dir, paths } => plan_add(&entries, archive, &dir, &paths)?,
        Change::Delete(indices) => plan_delete(&entries, &indices)?,
        Change::Rename { from, to } => plan_rename(&entries, &from, &to)?,
        Change::Mkdir(path) => plan_mkdir(&entries, &path)?,
        Change::Comment(text) => plan_comment(&entries, &text)?,
        Change::Replace { index, bytes } => plan_replace(&entries, index, bytes)?,
    };
    let plan = finish_plan(&entries, plan)?;

    let comment = match &plan.comment {
        Some(text) => text.as_bytes().to_vec(),
        None => stored_comment,
    };

    let parent = archive
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("无法在 {} 创建临时压缩包", parent.display()))?;

    let (tmp, written) = write_archive(tmp, &mut zip, &entries, &plan, &comment)?;
    // 替换前必须先关掉原包的读句柄（Windows 上打开着的文件无法被替换）。
    drop(zip);

    verify_archive(tmp.path(), &written, &comment)?;
    snapshot.verify(archive)?;
    tmp.persist(archive)
        .map_err(|error| anyhow!("替换压缩包失败（原包保持原样）: {error}"))?;
    Ok(())
}

/// 读取包注释；注释不是有效 UTF-8 时报错，而不是给出可能被改写的文本。
pub fn comment(archive: &Path) -> Result<String> {
    ensure_plain_zip(archive)?;
    let zip = open_archive(archive)?;
    String::from_utf8(zip.comment().to_vec()).with_context(|| {
        format!(
            "压缩包 {} 的注释不是有效 UTF-8，无法安全显示",
            archive.display()
        )
    })
}

/// 只接受普通 `.zip`：扩展名必须是 `.zip`，路径本身不能是链接/重解析点，
/// 且内容不能是按签名识别的 7z/RAR。
fn ensure_plain_zip(archive: &Path) -> Result<()> {
    match archive.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("zip") => {}
        _ => bail!("只支持普通 .zip 压缩包: {}", archive.display()),
    }
    let meta = fs::symlink_metadata(archive)
        .with_context(|| format!("压缩包不存在或无法访问: {}", archive.display()))?;
    if is_linkish(&meta) {
        bail!("压缩包路径是符号链接或重解析点: {}", archive.display());
    }
    if !meta.is_file() {
        bail!("压缩包必须是普通文件: {}", archive.display());
    }
    if crate::is_seven_container(archive)? {
        bail!(
            "按内容识别的 7z/RAR 压缩包不支持编辑: {}",
            archive.display()
        );
    }
    Ok(())
}

fn open_archive(archive: &Path) -> Result<ZipArchive<BufReader<File>>> {
    let file =
        File::open(archive).with_context(|| format!("打开压缩包失败: {}", archive.display()))?;
    let reader = BufReader::with_capacity(ARCHIVE_BUF, file);
    ZipArchive::new(reader)
        .with_context(|| format!("读取压缩包 {} 失败（可能不是普通 ZIP）", archive.display()))
}

/// 校验原包并快照每个条目。
///
/// 拒绝重名（含仅大小写不同）、符号链接、无法识别的未加密压缩方法、
/// 不安全路径、声明了数据的目录条目，以及超过条目数/总大小上限的包。
///
/// 加密条目不再让整包拒绝编辑：它们被标记为只读，由各计划函数拒绝针对它们的
/// 写操作，写盘时原样搬运。加密条目的压缩方法来自 AES extra field，不能按普通
/// 条目的白名单判断；它的数据不参与重新编码，因此这里也不再校验方法。
fn preflight(zip: &mut ZipArchive<BufReader<File>>, archive: &Path) -> Result<Vec<SourceEntry>> {
    let count = zip.len();
    if count > MAX_ENTRIES {
        bail!(
            "压缩包 {} 含 {count} 个条目，超过上限 {MAX_ENTRIES}",
            archive.display()
        );
    }
    if zip.has_duplicate_names() {
        bail!("压缩包 {} 含重名条目，拒绝编辑", archive.display());
    }

    let mut entries = Vec::with_capacity(count);
    let mut keys: HashSet<String> = HashSet::with_capacity(count);
    let mut total: u64 = 0;

    for index in 0..count {
        let entry = zip
            .by_index_raw(index)
            .with_context(|| format!("读取 {} 的第 {index} 个条目失败", archive.display()))?;
        let raw_name = entry.name()?.into_owned();
        if entry.is_symlink() {
            bail!("条目 {raw_name:?} 是符号链接，不支持编辑");
        }
        // 加密条目只读：数据不解密、不重编码，压缩方法由 AES extra field 决定，
        // 不能套用未加密条目的白名单。
        let encrypted = entry.encrypted();
        if !encrypted
            && !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            bail!("条目 {raw_name:?} 使用了不支持的压缩方法，拒绝编辑");
        }
        let is_dir = entry.is_dir();
        // 加密目录条目同样只读，但它不携带明文，声明大小对读取没有影响，
        // 因此只在未加密目录上坚持「目录不能有数据」。
        if is_dir && !encrypted && entry.size() > 0 {
            bail!(
                "目录条目 {raw_name:?} 声明了 {} 字节数据，拒绝编辑",
                entry.size()
            );
        }
        let rel = rel_of_name(&raw_name)?;
        let key = rel.to_lowercase();
        if !keys.insert(key.clone()) {
            bail!(
                "压缩包 {} 含重名或仅大小写不同的条目: {rel}",
                archive.display()
            );
        }
        if !is_dir {
            total = total
                .checked_add(entry.size())
                .ok_or_else(|| anyhow!("压缩包 {} 的总大小溢出", archive.display()))?;
            if total > MAX_TOTAL_SIZE {
                bail!(
                    "压缩包 {} 超过 {} GiB 上限，拒绝编辑",
                    archive.display(),
                    MAX_TOTAL_SIZE / 1024 / 1024 / 1024
                );
            }
        }
        entries.push(SourceEntry {
            raw_name,
            rel,
            key,
            is_dir,
            size: entry.size(),
            compressed_size: entry.compressed_size(),
            crc: entry.crc32(),
            method: format!("{:?}", entry.compression()),
            encrypted,
        });
    }

    let layout: Vec<(String, bool)> = entries
        .iter()
        .map(|entry| (entry.rel.clone(), entry.is_dir))
        .collect();
    check_layout(&layout)?;
    Ok(entries)
}

/// 拒绝过期快照：条目数量与逐条字段都必须与当前包一致。
fn check_expected(
    entries: &[SourceEntry],
    expected: &[crate::Entry],
    archive: &Path,
) -> Result<()> {
    if entries.len() != expected.len() {
        bail!(
            "条目快照已过期：{} 现有 {} 条，传入的列表是 {} 条，请重新列表",
            archive.display(),
            entries.len(),
            expected.len()
        );
    }
    for (index, (current, listed)) in entries.iter().zip(expected).enumerate() {
        if current.raw_name != listed.name
            || current.is_dir != listed.is_dir
            || current.size != listed.size
            || current.compressed_size != listed.compressed_size
            || current.method != listed.method
        {
            bail!(
                "条目快照已过期：索引 {index} 的条目现在是 {:?}，列表中是 {:?}，请重新列表",
                current.raw_name,
                listed.name
            );
        }
    }
    Ok(())
}

/// 新增：把本机文件/目录加入包内 `dir`，保留各自的顶层名。
fn plan_add(entries: &[SourceEntry], archive: &Path, dir: &str, paths: &[PathBuf]) -> Result<Plan> {
    if paths.is_empty() {
        bail!("Add 至少需要一个本机路径");
    }
    let dir = normalize_rel(dir, true)?;

    let mut added: Vec<Added> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for path in paths {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("新增源路径不存在: {}", path.display()))?;
        if is_linkish(&meta) {
            bail!("拒绝新增符号链接或重解析点: {}", path.display());
        }
        ensure_source_outside_archive(archive, path, meta.is_dir())?;

        let name = top_level_name(path)?;
        let top = join_rel(&dir, &name);
        if meta.is_dir() {
            push_added_dir(&mut added, &mut seen, &top)?;
            let walker = WalkDir::new(path).min_depth(1).sort_by_file_name();
            for item in walker {
                let item =
                    item.with_context(|| format!("遍历新增源目录失败: {}", path.display()))?;
                let item_path = item.path();
                let meta = fs::symlink_metadata(item_path)
                    .with_context(|| format!("读取新增源失败: {}", item_path.display()))?;
                if is_linkish(&meta) {
                    bail!("拒绝新增符号链接或重解析点: {}", item_path.display());
                }
                let relative = relative_to(path, item_path)?;
                let target = join_rel(&top, &relative);
                if meta.is_dir() {
                    push_added_dir(&mut added, &mut seen, &target)?;
                } else if meta.is_file() {
                    push_added_file(&mut added, &mut seen, &target, item_path, meta.len())?;
                } else {
                    bail!("新增源既不是普通文件也不是目录: {}", item_path.display());
                }
            }
        } else if meta.is_file() {
            push_added_file(&mut added, &mut seen, &top, path, meta.len())?;
        } else {
            bail!("新增源既不是普通文件也不是目录: {}", path.display());
        }
    }

    // 新增条目一律不得覆盖已有条目；与同名目录条目合并时只是复用该目录。
    let existing: HashMap<String, &SourceEntry> = entries
        .iter()
        .map(|entry| (entry.key.clone(), entry))
        .collect();
    let mut kept: Vec<Added> = Vec::with_capacity(added.len());
    for item in added {
        let key = item.rel.to_lowercase();
        match existing.get(&key) {
            None => kept.push(item),
            Some(candidate) if candidate.is_dir && item.is_dir && candidate.rel == item.rel => {}
            Some(_) => bail!("新增条目会覆盖包内已有条目: {}", item.rel),
        }
    }

    Ok(Plan {
        names: keep_all(entries),
        added: kept,
        comment: None,
        replaced: HashMap::new(),
    })
}

/// 删除：索引必须在范围内且不重复，被删目录的全部后代也必须一并删除。
///
/// 加密条目只读：删到加密条目（或含加密后代的目录）时整次删除被拒绝，
/// 绝不出现「删了一半、留下一个读不出来的包」的结果。
fn plan_delete(entries: &[SourceEntry], indices: &[usize]) -> Result<Plan> {
    if indices.is_empty() {
        bail!("Delete 至少需要一个条目索引");
    }
    let mut removed = vec![false; entries.len()];
    for &index in indices {
        if index >= entries.len() {
            bail!("条目索引 {index} 超出范围（共 {} 条）", entries.len());
        }
        if std::mem::replace(&mut removed[index], true) {
            bail!("条目索引 {index} 重复");
        }
    }
    if let Some(read_only) = entries
        .iter()
        .enumerate()
        .find(|(index, _)| removed[*index] && entry_is_encrypted(entries, *index))
        .map(|(_, entry)| entry)
    {
        bail!(
            "条目 {} 已加密，加密条目只读，不能删除（可先解除加密或新建未加密的包）",
            read_only.rel
        );
    }

    let removed_keys: HashSet<String> = entries
        .iter()
        .enumerate()
        .filter(|(index, _)| removed[*index])
        .map(|(_, entry)| entry.key.clone())
        .collect();
    for (index, entry) in entries.iter().enumerate() {
        if removed[index] {
            continue;
        }
        let mut prefix = entry.rel.as_str();
        while let Some(pos) = prefix.rfind('/') {
            prefix = &prefix[..pos];
            if removed_keys.contains(&prefix.to_lowercase()) {
                bail!(
                    "删除不完整：条目 {} 位于被删除的 {} 之内，必须传入全部后代索引",
                    entry.rel,
                    prefix
                );
            }
        }
    }

    let mut names = keep_all(entries);
    for (index, slot) in names.iter_mut().enumerate() {
        if removed[index] {
            *slot = None;
        }
    }
    Ok(Plan {
        names,
        added: Vec::new(),
        comment: None,
        replaced: HashMap::new(),
    })
}

/// 改名：`from`/`to` 必须同父目录，目标目录带上全部后代（含隐式目录）。
///
/// 只读规则与删除一致：改名会改动条目名，含加密条目（或加密后代）的整棵子树
/// 都拒绝移动。同一父目录内其它未加密条目照常可以改名。
fn plan_rename(entries: &[SourceEntry], from: &str, to: &str) -> Result<Plan> {
    let from = normalize_rel(from, false)?;
    let to = normalize_rel(to, false)?;
    if from == to {
        bail!("Rename 的来源与目标相同: {from}");
    }
    if parent_of(&from) != parent_of(&to) {
        bail!("Rename 只支持在同一父目录内改名: {from} -> {to}");
    }

    let prefix = format!("{from}/");
    let mut names = keep_all(entries);
    let mut moved = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        let new_rel = if entry.rel == from {
            to.clone()
        } else if let Some(suffix) = entry.rel.strip_prefix(prefix.as_str()) {
            format!("{to}/{suffix}")
        } else {
            continue;
        };
        if entry.encrypted {
            bail!("条目 {} 已加密，加密条目只读，不能改名", entry.rel);
        }
        rel_of_name(&new_rel).with_context(|| format!("重命名目标路径不安全: {new_rel}"))?;
        names[index] = Some(if entry.is_dir {
            format!("{new_rel}/")
        } else {
            new_rel
        });
        moved += 1;
    }
    if moved == 0 {
        bail!("包内没有路径 {from}");
    }

    Ok(Plan {
        names,
        added: Vec::new(),
        comment: None,
        replaced: HashMap::new(),
    })
}

/// 建目录：只新增被请求的目录条目，父目录可以保持隐式。
fn plan_mkdir(entries: &[SourceEntry], path: &str) -> Result<Plan> {
    let rel = normalize_rel(path, false)?;
    let key = rel.to_lowercase();
    if let Some(existing) = entries.iter().find(|entry| entry.key == key) {
        bail!(
            "目标路径已存在{}: {rel}",
            if existing.is_dir {
                "（目录）"
            } else {
                "（文件）"
            }
        );
    }

    Ok(Plan {
        names: keep_all(entries),
        added: vec![Added {
            rel,
            is_dir: true,
            source: None,
            size: 0,
        }],
        comment: None,
        replaced: HashMap::new(),
    })
}

/// 注释：不改动任何条目，只替换包注释。
fn plan_comment(entries: &[SourceEntry], text: &str) -> Result<Plan> {
    if text.len() > MAX_COMMENT {
        bail!("包注释过长：{} 字节，上限 {MAX_COMMENT} 字节", text.len());
    }
    if text.contains('\0') {
        bail!("包注释不能包含 NUL 字节");
    }
    Ok(Plan {
        names: keep_all(entries),
        added: Vec::new(),
        comment: Some(text.to_string()),
        replaced: HashMap::new(),
    })
}

/// 替换：按原始索引重写单个文件条目的内容，名称、顺序与注释都不变。
///
/// 加密条目的内容无法在不解密的前提下重写（重写会丢掉加密标志并留下明文），
/// 因此一律拒绝；未加密条目照常替换。
fn plan_replace(entries: &[SourceEntry], index: usize, bytes: Vec<u8>) -> Result<Plan> {
    let entry = entries
        .get(index)
        .ok_or_else(|| anyhow!("条目索引 {index} 超出范围（共 {} 条）", entries.len()))?;
    if entry.is_dir {
        bail!("条目索引 {index} 是目录，不能替换内容: {}", entry.rel);
    }
    if entry.encrypted {
        bail!("条目 {} 已加密，加密条目只读，不能替换内容", entry.rel);
    }
    if bytes.len() > MAX_REPLACE {
        bail!(
            "替换内容过大：{} 字节，超过上限 {MAX_REPLACE} 字节",
            bytes.len()
        );
    }

    Ok(Plan {
        names: keep_all(entries),
        added: Vec::new(),
        comment: None,
        replaced: HashMap::from([(index, bytes)]),
    })
}

fn keep_all(entries: &[SourceEntry]) -> Vec<Option<String>> {
    entries
        .iter()
        .map(|entry| Some(entry.raw_name.clone()))
        .collect()
}

/// 加密条目及其加密后代都视为不可写：目录本身不加密，但删掉/改名一个含加密
/// 后代的目录同样会让加密条目跟着移动或消失。
fn entry_is_encrypted(entries: &[SourceEntry], index: usize) -> bool {
    let Some(target) = entries.get(index) else {
        return false;
    };
    if target.encrypted {
        return true;
    }
    if !target.is_dir {
        return false;
    }
    let prefix = format!("{}/", target.rel);
    entries
        .iter()
        .any(|entry| entry.encrypted && entry.rel.starts_with(prefix.as_str()))
}

/// 供界面预检：按 `encrypted`（逐条是否加密）给出每个条目是否只读。
///
/// 规则与写盘时完全一致：加密条目本身只读，含加密后代的目录同样只读。
/// 只读中央目录的元数据，不解压、不需要密码；界面据此在弹出确认框之前
/// 就明确拒绝，而不是让用户确认完才失败。
pub fn read_only_entries(files: &[crate::Entry], encrypted: &[bool]) -> Vec<bool> {
    let mut read_only: Vec<bool> = files
        .iter()
        .enumerate()
        .map(|(index, _)| encrypted.get(index).copied().unwrap_or(false))
        .collect();
    for (index, entry) in files.iter().enumerate() {
        if !entry.is_dir || read_only[index] {
            continue;
        }
        let prefix = format!("{}/", entry.name.trim_end_matches(['/', '\\']));
        let prefix = prefix.to_lowercase();
        if files.iter().enumerate().any(|(inner, other)| {
            read_only[inner] && other.name.to_lowercase().starts_with(prefix.as_str())
        }) {
            read_only[index] = true;
        }
    }
    read_only
}

/// 排序新增条目并校验最终布局：条目数、总大小、重名与父子冲突。
fn finish_plan(entries: &[SourceEntry], mut plan: Plan) -> Result<Plan> {
    plan.added.sort_by(|left, right| {
        left.rel
            .to_lowercase()
            .cmp(&right.rel.to_lowercase())
            .then_with(|| left.rel.cmp(&right.rel))
    });

    let mut layout: Vec<(String, bool)> = Vec::with_capacity(entries.len() + plan.added.len());
    let mut total: u64 = 0;
    for (index, entry) in entries.iter().enumerate() {
        let Some(name) = &plan.names[index] else {
            continue;
        };
        let rel = if name == &entry.raw_name {
            entry.rel.clone()
        } else {
            rel_of_name(name)?
        };
        if !entry.is_dir {
            let size = match plan.replaced.get(&index) {
                Some(bytes) => bytes.len() as u64,
                None => entry.size,
            };
            total = total
                .checked_add(size)
                .ok_or_else(|| anyhow!("包内总大小溢出"))?;
        }
        layout.push((rel, entry.is_dir));
    }
    for item in &plan.added {
        if !item.is_dir {
            total = total
                .checked_add(item.size)
                .ok_or_else(|| anyhow!("包内总大小溢出"))?;
        }
        layout.push((item.rel.clone(), item.is_dir));
    }

    if layout.len() > MAX_ENTRIES {
        bail!("编辑后的条目数 {} 超过上限 {MAX_ENTRIES}", layout.len());
    }
    if total > MAX_TOTAL_SIZE {
        bail!(
            "编辑后的总大小超过 {} GiB 上限",
            MAX_TOTAL_SIZE / 1024 / 1024 / 1024
        );
    }
    check_layout(&layout)?;
    Ok(plan)
}

/// 检查一组最终条目：键必须唯一（忽略大小写），且任何路径的祖先都不能是文件。
fn check_layout(layout: &[(String, bool)]) -> Result<()> {
    let mut kinds: HashMap<String, bool> = HashMap::with_capacity(layout.len());
    for (rel, is_dir) in layout {
        if kinds.insert(rel.to_lowercase(), *is_dir).is_some() {
            bail!("包内条目冲突（重名或仅大小写不同）: {rel}");
        }
    }
    for (rel, _) in layout {
        let mut prefix = rel.as_str();
        while let Some(pos) = prefix.rfind('/') {
            prefix = &prefix[..pos];
            if kinds.get(&prefix.to_lowercase()) == Some(&false) {
                bail!("条目 {rel} 需要 {prefix} 同时是文件与目录");
            }
        }
    }
    Ok(())
}

/// 把计划写成临时 ZIP，返回临时文件与写后校验的期望条目。
fn write_archive(
    tmp: NamedTempFile,
    zip: &mut ZipArchive<BufReader<File>>,
    entries: &[SourceEntry],
    plan: &Plan,
    comment: &[u8],
) -> Result<(NamedTempFile, Vec<OutputEntry>)> {
    let mut writer = ZipWriter::new(tmp);
    match &plan.comment {
        Some(text) => writer
            .set_comment(text.clone())
            .with_context(|| "写入包注释失败")?,
        None if !comment.is_empty() => writer
            .set_raw_comment(comment.to_vec().into())
            .with_context(|| "保留包注释失败")?,
        None => {}
    }

    let mut written: Vec<OutputEntry> = Vec::with_capacity(entries.len() + plan.added.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(new_name) = &plan.names[index] else {
            continue;
        };
        if let Some(data) = plan.replaced.get(&index) {
            // 就地重写：沿用原名称与索引位置，其余条目仍走 raw_copy_file。
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            writer
                .start_file(new_name.clone(), options)
                .with_context(|| format!("替换包内条目 {} 失败", entry.rel))?;
            writer
                .write_all(data)
                .with_context(|| format!("写入替换内容 {} 失败", entry.rel))?;
            written.push(OutputEntry {
                raw_name: new_name.clone(),
                is_dir: false,
                size: data.len() as u64,
                raw: None,
                data: Some(data.clone()),
            });
            continue;
        }
        let copied = zip
            .by_index_raw(index)
            .with_context(|| format!("读取包内条目 {} 失败", entry.rel))?;
        if new_name == &entry.raw_name {
            writer
                .raw_copy_file(copied)
                .with_context(|| format!("复制包内条目 {} 失败", entry.rel))?;
        } else {
            writer
                .raw_copy_file_rename(copied, new_name.clone())
                .with_context(|| format!("重命名包内条目 {} 失败", entry.rel))?;
        }
        written.push(OutputEntry {
            raw_name: new_name.clone(),
            is_dir: entry.is_dir,
            size: entry.size,
            raw: Some((entry.compressed_size, entry.crc, entry.method.clone())),
            data: None,
        });
    }

    let dir_options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for item in &plan.added {
        if item.is_dir {
            let name = format!("{}/", item.rel);
            writer
                .add_directory(name.clone(), dir_options)
                .with_context(|| format!("新增目录 {} 失败", item.rel))?;
            written.push(OutputEntry {
                raw_name: name,
                is_dir: true,
                size: 0,
                raw: None,
                data: None,
            });
            continue;
        }

        let source = item
            .source
            .as_deref()
            .ok_or_else(|| anyhow!("内部错误：文件条目缺少源路径: {}", item.rel))?;
        let before = fs::symlink_metadata(source)
            .with_context(|| format!("读取新增源失败: {}", source.display()))?;
        if is_linkish(&before) || !before.is_file() {
            bail!("新增源已不是普通文件: {}", source.display());
        }
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .large_file(before.len() >= LARGE_FILE_THRESHOLD);
        writer
            .start_file(item.rel.as_str(), options)
            .with_context(|| format!("新增文件 {} 失败", item.rel))?;
        let mut file =
            File::open(source).with_context(|| format!("打开新增源失败: {}", source.display()))?;
        let copied = io::copy(&mut file, &mut writer)
            .with_context(|| format!("写入新增文件 {} 失败", item.rel))?;
        let after = fs::symlink_metadata(source)
            .with_context(|| format!("读取新增源失败: {}", source.display()))?;
        if copied != before.len()
            || after.len() != before.len()
            || after.modified().ok() != before.modified().ok()
        {
            bail!("新增源在复制期间发生变化: {}", source.display());
        }
        written.push(OutputEntry {
            raw_name: item.rel.clone(),
            is_dir: false,
            size: copied,
            raw: None,
            data: None,
        });
    }

    let tmp = writer.finish().with_context(|| "写入临时压缩包失败")?;
    Ok((tmp, written))
}

/// 重新打开临时包，逐条核对名称、大小、注释、原样复制条目的压缩数据指纹，
/// 以及替换条目的实际内容。
fn verify_archive(path: &Path, expected: &[OutputEntry], comment: &[u8]) -> Result<()> {
    let mut zip = open_archive(path)?;
    if zip.comment() != comment {
        bail!("临时压缩包的注释与预期不一致");
    }
    if zip.len() != expected.len() {
        bail!(
            "临时压缩包含 {} 个条目，预期 {} 个",
            zip.len(),
            expected.len()
        );
    }
    for (index, want) in expected.iter().enumerate() {
        {
            let entry = zip
                .by_index_raw(index)
                .with_context(|| format!("校验临时压缩包的第 {index} 个条目失败"))?;
            let name = entry.name()?.into_owned();
            if name != want.raw_name || entry.is_dir() != want.is_dir || entry.size() != want.size {
                bail!("临时压缩包中的条目 {name:?} 与预期不一致");
            }
            if let Some((compressed_size, crc, method)) = &want.raw {
                let current = format!("{:?}", entry.compression());
                if entry.compressed_size() != *compressed_size
                    || entry.crc32() != *crc
                    || &current != method
                {
                    bail!("临时压缩包中的条目 {name:?} 的数据与源条目不一致");
                }
            }
        }
        if let Some(data) = &want.data {
            let mut entry = zip
                .by_index(index)
                .with_context(|| format!("校验临时压缩包的第 {index} 个条目失败"))?;
            let mut actual: Vec<u8> = Vec::with_capacity(data.len());
            io::copy(&mut entry, &mut actual)
                .with_context(|| format!("读取临时压缩包的第 {index} 个条目失败"))?;
            if &actual != data {
                bail!("临时压缩包中的条目 {:?} 的内容与预期不一致", want.raw_name);
            }
        }
    }
    Ok(())
}

/// 归一化调用方给出的包内相对路径，并复用 [`crate::safe_path`] 做安全校验。
fn normalize_rel(raw: &str, allow_root: bool) -> Result<String> {
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        if allow_root {
            return Ok(String::new());
        }
        bail!("包内路径不能为空");
    }
    rel_of_name(trimmed)
}

/// 把中央目录里的名称变成归一化相对路径（`/` 分隔、无尾斜杠）。
fn rel_of_name(name: &str) -> Result<String> {
    let path = crate::safe_path(name).with_context(|| format!("不安全的包内路径: {name:?}"))?;
    path_to_rel(&path)
}

fn path_to_rel(path: &Path) -> Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or_else(|| anyhow!("包内路径含非 UTF-8 路径段: {}", path.display()))?,
            ),
            _ => bail!("包内路径含非法路径段: {}", path.display()),
        }
    }
    if parts.is_empty() {
        bail!("包内路径没有有效路径段: {}", path.display());
    }
    Ok(parts.join("/"))
}

/// 新增源目录下的相对路径，逐段校验后返回 `/` 分隔形式。
fn relative_to(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|error| anyhow!("路径不在新增源目录内: {error}"))?;
    let mut parts: Vec<&str> = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or_else(|| anyhow!("新增源路径含非 UTF-8 路径段: {}", path.display()))?,
            ),
            _ => bail!("新增源路径含非法路径段: {}", path.display()),
        }
    }
    if parts.is_empty() {
        bail!("新增源路径为空: {}", path.display());
    }
    let rel = parts.join("/");
    crate::safe_path(&rel).with_context(|| format!("不安全的包内路径: {rel}"))?;
    Ok(rel)
}

/// 新增源的顶层名，必须是单一路径段。
fn top_level_name(input: &Path) -> Result<String> {
    let name = input
        .file_name()
        .ok_or_else(|| anyhow!("新增源路径没有文件名: {}", input.display()))?
        .to_str()
        .ok_or_else(|| anyhow!("新增源名称不是有效 UTF-8: {}", input.display()))?;
    if name.contains(['/', '\\']) {
        bail!("新增源名称含路径分隔符: {name}");
    }
    crate::safe_path(name).with_context(|| format!("不安全的包内名称: {name}"))?;
    Ok(name.to_string())
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent_of(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(pos) => &rel[..pos],
        None => "",
    }
}

fn push_added_dir(added: &mut Vec<Added>, seen: &mut HashSet<String>, rel: &str) -> Result<()> {
    if !seen.insert(rel.to_lowercase()) {
        bail!("新增条目重名或仅大小写不同: {rel}");
    }
    added.push(Added {
        rel: rel.to_string(),
        is_dir: true,
        source: None,
        size: 0,
    });
    Ok(())
}

fn push_added_file(
    added: &mut Vec<Added>,
    seen: &mut HashSet<String>,
    rel: &str,
    source: &Path,
    size: u64,
) -> Result<()> {
    if !seen.insert(rel.to_lowercase()) {
        bail!("新增条目重名或仅大小写不同: {rel}");
    }
    added.push(Added {
        rel: rel.to_string(),
        is_dir: false,
        source: Some(source.to_path_buf()),
        size,
    });
    Ok(())
}

/// 拒绝把正在编辑的包本身、或包含该包的目录作为新增源。
fn ensure_source_outside_archive(archive: &Path, source: &Path, is_dir: bool) -> Result<()> {
    let archive_canon = fs::canonicalize(archive)
        .with_context(|| format!("无法解析压缩包路径: {}", archive.display()))?;
    let source_canon = fs::canonicalize(source)
        .with_context(|| format!("无法解析新增源路径: {}", source.display()))?;
    if archive_canon == source_canon {
        bail!("新增源就是正在编辑的压缩包本身: {}", source.display());
    }
    if is_dir {
        let parent = archive
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent_canon = fs::canonicalize(parent)
            .with_context(|| format!("无法解析压缩包所在目录: {}", parent.display()))?;
        if parent_canon.starts_with(&source_canon) {
            bail!(
                "压缩包位于新增源目录内，输出会包含自己: {}",
                source.display()
            );
        }
    }
    Ok(())
}

/// True for symlinks and, on Windows, any reparse point (junctions, mount points).
fn is_linkish(meta: &fs::Metadata) -> bool {
    if meta.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;

    /// 直接写一个 ZIP 作为测试夹具，返回它当前的条目列表。
    fn write_zip(path: &Path, comment: &str, entries: &[(&str, &[u8])]) -> Vec<crate::Entry> {
        let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
        if !comment.is_empty() {
            zip.set_comment(comment.to_string()).unwrap();
        }
        let dir_options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, data) in entries {
            if name.ends_with('/') {
                zip.add_directory(*name, dir_options).unwrap();
            } else {
                let options =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
        }
        let _ = zip.finish().unwrap();
        crate::list(path).unwrap()
    }

    fn names(archive: &Path) -> Vec<String> {
        let mut names: Vec<String> = crate::list(archive)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        names
    }

    fn index_of(archive: &Path, name: &str) -> usize {
        crate::list(archive)
            .unwrap()
            .iter()
            .position(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("压缩包里缺少条目 {name}"))
    }

    fn content(archive: &Path, name: &str) -> Vec<u8> {
        let index = index_of(archive, name);
        crate::read_entry(archive, index, None, 1 << 20).unwrap()
    }

    const PASSWORD: &str = "correct horse battery staple";

    /// 混合包夹具：一个 AES-256 加密条目 + 若干未加密条目。
    fn write_mixed_zip(path: &Path, plain: &[(&str, &[u8])]) -> Vec<crate::Entry> {
        let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
        let secret = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .with_aes_encryption(zip::AesMode::Aes256, PASSWORD);
        zip.start_file("secret.txt", secret).unwrap();
        zip.write_all(b"top secret").unwrap();
        for (name, data) in plain {
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file(*name, options).unwrap();
            zip.write_all(data).unwrap();
        }
        let _ = zip.finish().unwrap();
        crate::list(path).unwrap()
    }

    /// 读出加密条目的明文（测试专用：只在内存里使用固定口令，绝不落盘）。
    fn decrypt(archive: &Path, name: &str) -> String {
        let index = index_of(archive, name);
        let bytes = crate::read_entry(archive, index, Some(PASSWORD), 1 << 20).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// 加密条目的原始密文字节（不读中央目录之外的任何东西）。
    fn raw_bytes(archive: &Path, name: &str) -> Vec<u8> {
        let mut zip = ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
        let index = (0..zip.len())
            .find(|i| zip.by_index_raw(*i).unwrap().name().unwrap() == name)
            .unwrap();
        let mut entry = zip.by_index_raw(index).unwrap();
        let mut out = Vec::new();
        io::copy(&mut entry, &mut out).unwrap();
        out
    }

    #[test]
    fn add_keeps_top_level_names_and_preserves_existing_entries() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("keep.txt", b"keep"), ("dir/", b"")]);

        let docs = td.path().join("docs");
        fs::create_dir_all(docs.join("nested")).unwrap();
        fs::create_dir_all(docs.join("empty")).unwrap();
        fs::write(docs.join("a.txt"), b"alpha").unwrap();
        fs::write(docs.join("nested").join("b.txt"), b"beta").unwrap();
        let note = td.path().join("note.txt");
        fs::write(&note, b"note").unwrap();

        apply(
            &archive,
            &entries,
            Change::Add {
                dir: String::new(),
                paths: vec![note, docs],
            },
        )
        .unwrap();

        assert_eq!(
            names(&archive),
            vec![
                "dir/",
                "docs/",
                "docs/a.txt",
                "docs/empty/",
                "docs/nested/",
                "docs/nested/b.txt",
                "keep.txt",
                "note.txt",
            ]
        );
        assert_eq!(content(&archive, "keep.txt"), b"keep");
        assert_eq!(content(&archive, "docs/a.txt"), b"alpha");
        assert_eq!(content(&archive, "docs/nested/b.txt"), b"beta");
    }

    #[test]
    fn add_uses_requested_directory_and_keeps_names() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("a/b/", b"")]);
        let note = td.path().join("note.txt");
        fs::write(&note, b"note").unwrap();

        // 已存在的显式目录：合并而不是重复写目录条目。
        apply(
            &archive,
            &entries,
            Change::Add {
                dir: "a/b".to_string(),
                paths: vec![note.clone()],
            },
        )
        .unwrap();
        assert_eq!(names(&archive), vec!["a/b/", "a/b/note.txt"]);
        assert_eq!(content(&archive, "a/b/note.txt"), b"note");

        // 隐式目录：不要求先建目录条目。
        let entries = crate::list(&archive).unwrap();
        apply(
            &archive,
            &entries,
            Change::Add {
                dir: "x/y".to_string(),
                paths: vec![note],
            },
        )
        .unwrap();
        assert!(names(&archive).contains(&"x/y/note.txt".to_string()));
    }

    #[test]
    fn add_rejects_overwrite_and_case_conflict() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("a.txt", b"original")]);
        let before = fs::read(&archive).unwrap();

        let clash = td.path().join("A.TXT");
        fs::write(&clash, b"new").unwrap();
        let err = apply(
            &archive,
            &entries,
            Change::Add {
                dir: String::new(),
                paths: vec![clash],
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("覆盖"), "unexpected error: {err}");
        assert_eq!(fs::read(&archive).unwrap(), before);
        assert_eq!(content(&archive, "a.txt"), b"original");
    }

    #[test]
    fn add_refuses_source_containing_the_archive() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("pack.zip");
        let entries = write_zip(&archive, "", &[("a.txt", b"a")]);

        let err = apply(
            &archive,
            &entries,
            Change::Add {
                dir: String::new(),
                paths: vec![root.clone()],
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("包含自己"),
            "unexpected error: {err}"
        );
        assert!(archive.exists());

        let err = apply(
            &archive,
            &entries,
            Change::Add {
                dir: String::new(),
                paths: vec![archive.clone()],
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("压缩包本身"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn delete_removes_entries_and_requires_all_descendants() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(
            &archive,
            "",
            &[("top.txt", b"top"), ("sub/", b""), ("sub/x.txt", b"x")],
        );

        let dir_index = index_of(&archive, "sub/");
        let before = fs::read(&archive).unwrap();
        let err = apply(&archive, &entries, Change::Delete(vec![dir_index])).unwrap_err();
        assert!(
            err.to_string().contains("删除不完整"),
            "unexpected error: {err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);

        apply(
            &archive,
            &entries,
            Change::Delete(vec![dir_index, index_of(&archive, "sub/x.txt")]),
        )
        .unwrap();
        assert_eq!(names(&archive), vec!["top.txt"]);
        assert_eq!(content(&archive, "top.txt"), b"top");
    }

    #[test]
    fn delete_rejects_duplicate_and_out_of_range_indices() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("a.txt", b"a")]);
        let before = fs::read(&archive).unwrap();

        assert!(apply(&archive, &entries, Change::Delete(vec![0, 0])).is_err());
        assert!(apply(&archive, &entries, Change::Delete(vec![9])).is_err());
        assert!(apply(&archive, &entries, Change::Delete(Vec::new())).is_err());
        assert_eq!(fs::read(&archive).unwrap(), before);
    }

    #[test]
    fn delete_last_entry_leaves_valid_empty_archive() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("only.txt", b"only")]);

        apply(&archive, &entries, Change::Delete(vec![0])).unwrap();
        assert!(names(&archive).is_empty());
    }

    #[test]
    fn mkdir_adds_directory_entry_and_rejects_existing_paths() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("a.txt", b"a")]);

        apply(&archive, &entries, Change::Mkdir("new/empty".to_string())).unwrap();
        assert_eq!(names(&archive), vec!["a.txt", "new/empty/"]);
        assert_eq!(content(&archive, "a.txt"), b"a");

        let entries = crate::list(&archive).unwrap();
        let err = apply(&archive, &entries, Change::Mkdir("new/empty".to_string())).unwrap_err();
        assert!(
            err.to_string().contains("已存在"),
            "unexpected error: {err}"
        );
        let err = apply(&archive, &entries, Change::Mkdir("a.txt".to_string())).unwrap_err();
        assert!(err.to_string().contains("文件"), "unexpected error: {err}");
        assert!(apply(&archive, &entries, Change::Mkdir("../evil".to_string())).is_err());
    }

    #[test]
    fn rename_moves_multi_level_tree() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(
            &archive,
            "",
            &[
                ("src/", b""),
                ("src/a.txt", b"a"),
                ("src/sub/", b""),
                ("src/sub/deep/", b""),
                ("src/sub/deep/c.txt", b"c"),
                ("keep.txt", b"k"),
            ],
        );

        apply(
            &archive,
            &entries,
            Change::Rename {
                from: "src".to_string(),
                to: "dst".to_string(),
            },
        )
        .unwrap();
        let entries = crate::list(&archive).unwrap();
        apply(
            &archive,
            &entries,
            Change::Rename {
                from: "dst/sub".to_string(),
                to: "dst/moved".to_string(),
            },
        )
        .unwrap();

        assert_eq!(
            names(&archive),
            vec![
                "dst/",
                "dst/a.txt",
                "dst/moved/",
                "dst/moved/deep/",
                "dst/moved/deep/c.txt",
                "keep.txt",
            ]
        );
        assert_eq!(content(&archive, "dst/a.txt"), b"a");
        assert_eq!(content(&archive, "dst/moved/deep/c.txt"), b"c");
    }

    #[test]
    fn rename_supports_implicit_directory() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "", &[("src/a.txt", b"a")]);

        apply(
            &archive,
            &entries,
            Change::Rename {
                from: "src".to_string(),
                to: "lib".to_string(),
            },
        )
        .unwrap();
        assert_eq!(names(&archive), vec!["lib/a.txt"]);
        assert_eq!(content(&archive, "lib/a.txt"), b"a");
    }

    #[test]
    fn rename_rejects_cross_parent_and_conflicting_target() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(
            &archive,
            "",
            &[("a.txt", b"a"), ("b.txt", b"b"), ("dir/", b"")],
        );
        let before = fs::read(&archive).unwrap();

        let err = apply(
            &archive,
            &entries,
            Change::Rename {
                from: "a.txt".to_string(),
                to: "dir/a.txt".to_string(),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("父目录"),
            "unexpected error: {err}"
        );

        let err = apply(
            &archive,
            &entries,
            Change::Rename {
                from: "a.txt".to_string(),
                to: "b.txt".to_string(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("冲突"), "unexpected error: {err}");
        assert_eq!(fs::read(&archive).unwrap(), before);

        let err = apply(
            &archive,
            &entries,
            Change::Rename {
                from: "missing.txt".to_string(),
                to: "other.txt".to_string(),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("没有路径"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn comment_is_set_preserved_and_readable() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "原始注释", &[("a.txt", b"a")]);

        assert_eq!(comment(&archive).unwrap(), "原始注释");

        apply(
            &archive,
            &entries,
            Change::Comment("新的 UTF-8 注释".to_string()),
        )
        .unwrap();
        assert_eq!(comment(&archive).unwrap(), "新的 UTF-8 注释");
        assert_eq!(content(&archive, "a.txt"), b"a");

        // 之后的编辑（增删改）必须原样保留注释。
        let entries = crate::list(&archive).unwrap();
        let note = td.path().join("note.txt");
        fs::write(&note, b"note").unwrap();
        apply(
            &archive,
            &entries,
            Change::Add {
                dir: String::new(),
                paths: vec![note],
            },
        )
        .unwrap();
        assert_eq!(comment(&archive).unwrap(), "新的 UTF-8 注释");

        let entries = crate::list(&archive).unwrap();
        apply(
            &archive,
            &entries,
            Change::Rename {
                from: "a.txt".to_string(),
                to: "b.txt".to_string(),
            },
        )
        .unwrap();
        assert_eq!(comment(&archive).unwrap(), "新的 UTF-8 注释");

        let entries = crate::list(&archive).unwrap();
        let index = index_of(&archive, "b.txt");
        apply(&archive, &entries, Change::Delete(vec![index])).unwrap();
        assert_eq!(comment(&archive).unwrap(), "新的 UTF-8 注释");
    }

    #[test]
    fn replace_keeps_name_index_other_entries_and_comment() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(
            &archive,
            "保留注释",
            &[
                ("keep.txt", b"keep"),
                ("edit.txt", b"old"),
                ("sub/", b""),
                ("sub/x.txt", b"x"),
            ],
        );
        let before_names = names(&archive);
        let index = index_of(&archive, "edit.txt");

        // 新内容比原内容长，确保大小校验按新数据计算。
        let replacement = "新的内容".repeat(1024);
        apply(
            &archive,
            &entries,
            Change::Replace {
                index,
                bytes: replacement.as_bytes().to_vec(),
            },
        )
        .unwrap();

        // 索引与名称保持不变，其余条目和注释原样保留。
        assert_eq!(index_of(&archive, "edit.txt"), index);
        assert_eq!(names(&archive), before_names);
        assert_eq!(content(&archive, "edit.txt"), replacement.as_bytes());
        assert_eq!(content(&archive, "keep.txt"), b"keep");
        assert_eq!(content(&archive, "sub/x.txt"), b"x");
        assert_eq!(comment(&archive).unwrap(), "保留注释");
    }

    #[test]
    fn replace_rejects_bad_targets_without_touching_archive() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "keep", &[("a.txt", b"a"), ("dir/", b"")]);
        let before = fs::read(&archive).unwrap();

        // 越界索引
        let err = apply(
            &archive,
            &entries,
            Change::Replace {
                index: 9,
                bytes: b"x".to_vec(),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("超出范围"),
            "unexpected error: {err}"
        );
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 目录条目
        let dir_index = index_of(&archive, "dir/");
        let err = apply(
            &archive,
            &entries,
            Change::Replace {
                index: dir_index,
                bytes: b"x".to_vec(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("目录"), "unexpected error: {err}");
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 过期快照
        let err = apply(
            &archive,
            &entries[..1],
            Change::Replace {
                index: 0,
                bytes: b"x".to_vec(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("快照"), "unexpected error: {err}");
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 超过 2 MiB 上限
        let err = apply(
            &archive,
            &entries,
            Change::Replace {
                index: 0,
                bytes: vec![b'x'; MAX_REPLACE + 1],
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("上限"), "unexpected error: {err}");
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 原包仍可正常读取，注释也未变。
        assert_eq!(content(&archive, "a.txt"), b"a");
        assert_eq!(comment(&archive).unwrap(), "keep");
    }

    #[test]
    fn failed_edit_leaves_archive_byte_identical() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("pack.zip");
        let entries = write_zip(&archive, "keep", &[("a.txt", b"a"), ("b.txt", b"b")]);
        let before = fs::read(&archive).unwrap();

        // 过期快照
        let err = apply(&archive, &entries[..1], Change::Mkdir("x".to_string())).unwrap_err();
        assert!(err.to_string().contains("快照"), "unexpected error: {err}");
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 不安全路径
        assert!(apply(&archive, &entries, Change::Mkdir("a/../x".to_string())).is_err());
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 覆盖包内文件
        let note = td.path().join("a.txt");
        fs::write(&note, b"new").unwrap();
        assert!(
            apply(
                &archive,
                &entries,
                Change::Add {
                    dir: String::new(),
                    paths: vec![note],
                },
            )
            .is_err()
        );
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 仍然可以正常读取，注释也未变
        assert_eq!(content(&archive, "a.txt"), b"a");
        assert_eq!(comment(&archive).unwrap(), "keep");
    }

    #[test]
    fn refuses_non_zip_paths_and_disguised_containers() {
        let td = tempfile::tempdir().unwrap();

        let seven = td.path().join("pack.zip");
        fs::write(&seven, b"7z\xbc\xaf\x27\x1c\x00\x04").unwrap();
        let err = comment(&seven).unwrap_err();
        assert!(
            err.to_string().contains("7z/RAR"),
            "unexpected error: {err}"
        );

        let other = td.path().join("pack.7z");
        fs::write(&other, b"anything").unwrap();
        let err = comment(&other).unwrap_err();
        assert!(err.to_string().contains(".zip"), "unexpected error: {err}");
    }

    #[test]
    fn mixed_archive_edits_plain_entries_and_keeps_encrypted_bytes() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("mixed.zip");
        let entries = write_mixed_zip(&archive, &[("a.txt", b"alpha"), ("b.txt", b"beta")]);
        let secret_before = raw_bytes(&archive, "secret.txt");
        let secret_index = index_of(&archive, "secret.txt");
        assert_eq!(decrypt(&archive, "secret.txt"), "top secret");

        // 删除并新增未加密条目：加密条目原样搬运。
        let delete: Vec<usize> = vec![index_of(&archive, "b.txt")];
        apply(&archive, &entries, Change::Delete(delete)).unwrap();
        assert_eq!(names(&archive), vec!["a.txt", "secret.txt"]);

        let fresh = td.path().join("c.txt");
        fs::write(&fresh, b"gamma").unwrap();
        let entries = crate::list(&archive).unwrap();
        apply(
            &archive,
            &entries,
            Change::Add {
                dir: String::new(),
                paths: vec![fresh],
            },
        )
        .unwrap();

        assert_eq!(names(&archive), vec!["a.txt", "c.txt", "secret.txt"]);
        assert_eq!(content(&archive, "a.txt"), b"alpha");
        assert_eq!(content(&archive, "c.txt"), b"gamma");
        // 加密条目的密文字节、索引位置与明文都完全不变，口令也仍然有效。
        assert_eq!(raw_bytes(&archive, "secret.txt"), secret_before);
        assert_eq!(index_of(&archive, "secret.txt"), secret_index);
        assert_eq!(decrypt(&archive, "secret.txt"), "top secret");
        // 新增的条目不带加密标志。
        let flags = crate::zip_encryption_flags(&archive).unwrap();
        let fresh_index = index_of(&archive, "c.txt");
        assert!(!flags[fresh_index]);
        assert!(flags[secret_index]);
    }

    #[test]
    fn encrypted_entries_reject_delete_rename_and_replace() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("mixed.zip");
        let entries = write_mixed_zip(&archive, &[("a.txt", b"alpha")]);
        let before = fs::read(&archive).unwrap();
        let secret = index_of(&archive, "secret.txt");
        let plain = index_of(&archive, "a.txt");

        let err = apply(&archive, &entries, Change::Delete(vec![secret])).unwrap_err();
        assert!(err.to_string().contains("加密条目只读"), "{err}");
        let err = apply(
            &archive,
            &entries,
            Change::Rename {
                from: "secret.txt".to_owned(),
                to: "moved.txt".to_owned(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("加密条目只读"), "{err}");
        let err = apply(
            &archive,
            &entries,
            Change::Replace {
                index: secret,
                bytes: b"plaintext".to_vec(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("加密条目只读"), "{err}");
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 未加密条目照常可改名、可替换；加密条目依旧可解密。
        apply(
            &archive,
            &entries,
            Change::Rename {
                from: "a.txt".to_owned(),
                to: "renamed.txt".to_owned(),
            },
        )
        .unwrap();
        let entries = crate::list(&archive).unwrap();
        let renamed = index_of(&archive, "renamed.txt");
        apply(
            &archive,
            &entries,
            Change::Replace {
                index: renamed,
                bytes: b"changed".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(content(&archive, "renamed.txt"), b"changed");
        assert_eq!(decrypt(&archive, "secret.txt"), "top secret");
        assert!(plain != secret);
    }

    #[test]
    fn a_directory_holding_an_encrypted_entry_is_read_only() {
        let td = tempfile::tempdir().unwrap();
        let archive = td.path().join("nested.zip");
        let mut zip = ZipWriter::new(fs::File::create(&archive).unwrap());
        let dir = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.add_directory("keep/", dir).unwrap();
        let secret = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .with_aes_encryption(zip::AesMode::Aes256, PASSWORD);
        zip.start_file("keep/inner.txt", secret).unwrap();
        zip.write_all(b"hidden").unwrap();
        let plain = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("keep/plain.txt", plain).unwrap();
        zip.write_all(b"visible").unwrap();
        let _ = zip.finish().unwrap();

        let entries = crate::list(&archive).unwrap();
        let flags = crate::zip_encryption_flags(&archive).unwrap();
        let read_only = read_only_entries(&entries, &flags);
        let dir_index = index_of(&archive, "keep/");
        assert!(read_only[dir_index], "含加密后代的目录必须只读");
        assert!(
            !read_only[index_of(&archive, "keep/plain.txt")],
            "同级未加密文件仍可编辑"
        );

        // 删除整个目录（含后代索引）会被拒绝；改名目录同样会被拒绝。
        let all: Vec<usize> = (0..entries.len()).collect();
        let before = fs::read(&archive).unwrap();
        assert!(apply(&archive, &entries, Change::Delete(all)).is_err());
        assert!(
            apply(
                &archive,
                &entries,
                Change::Rename {
                    from: "keep".to_owned(),
                    to: "moved".to_owned(),
                },
            )
            .is_err()
        );
        assert_eq!(fs::read(&archive).unwrap(), before);

        // 目录内的未加密文件仍可单独替换。
        let index = index_of(&archive, "keep/plain.txt");
        apply(
            &archive,
            &entries,
            Change::Replace {
                index,
                bytes: b"edited".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(content(&archive, "keep/plain.txt"), b"edited");
        assert_eq!(decrypt(&archive, "keep/inner.txt"), "hidden");
    }
}
