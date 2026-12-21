#![cfg(windows)]
//! Windows 本地分卷 ZIP 的省空间解压底层。
//!
//! 这里只做三件机械动作，授权与策略全部由上层决定：
//! * 非破坏性地把用户指向的任意一卷归一成“同目录、按序、完整”的卷组（`discover`）；
//! * 独占锁住组内全部卷，并给出不复制、不合并、可按虚拟全局偏移随机读取的串联读取器
//!   （`Source::reader` / `Reader`）；
//! * 把虚拟全局区间映射回每卷实区间，用同一套遍历同时提供预检计数
//!   （`Source::reclaimable`）与释放（`Source::release`）：只在每卷自己的真实偏移上
//!   向内对齐，只释放该卷内部真正完整的块；全部完成之后逐句柄删除（`Source::dispose`）。
//!
//! 支持的形态只有三种：
//! * 纯 `.zip`；
//! * 数字分片 `<stem>.zip.001`、`<stem>.zip.002`…（固定分片，尾卷可短，虚拟偏移从 0 开始）；
//! * 传统分卷 `<stem>.z01`、`<stem>.z02`…`<stem>.zip`（首卷以 `PK\x07\x08` 分卷标记开头，
//!   虚拟流跳过这 4 字节）。
//!
//! 其它后缀、缺卷、编号或大小写不规范、空卷、链接 / 重解析点、可疑命名一律拒绝。
//! 本模块绝不删除分卷、绝不写盘。传统分卷的中央目录偏移补丁由 `super::classic` 计算，
//! `Source::reader` 在内存里生成补丁并直接装进 `Reader`：`Read` 只把与本次实际读取
//! 范围相交的补丁覆盖到已经读出的字节上，磁盘上永远是原始分卷。`Source::starts` 给出
//! 各卷在虚拟流中的起点，`Reader` 本身已经跳过首卷那 4 字节标记。
//!
//! 传统分卷的 ZIP64 卷组（EOCD 前有 `PK\x06\x07` 定位记录，或虚拟总长达到 4 GiB）
//! 不再套用 32 位补丁，而是交给 `super::wide::normalized_tail` 生成从中央目录起点到
//! 虚拟末尾的整段内存元数据。`Reader` 可选地装上这段内存尾部：物理卷只读到该起点
//! 为止，其后一律由内存尾部提供，`SeekFrom::End` 与总长度也随之切换。原始条目位置
//! 不变，`Source::len`、绑定摘要和真实回收区间仍按原始虚拟流计算。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use super::{BLOCK, ntfs};

/// 传统分卷首卷开头的分卷标记；虚拟流必须跳过这 4 字节。
const MARKER: [u8; 4] = *b"PK\x07\x08";
/// 分卷标记长度，必须与 `MARKER` 一致。
const MARKER_LEN: u64 = 4;
/// 卷数上限：编号本身超过它的组直接拒绝，绝不按编号做无界遍历。
const MAX_VOLUMES: u32 = 10_000;
/// 传统分卷最多 99 个 `.zNN`，再加一个 `.zip` 尾卷。
const MAX_CLASSIC_PARTS: u32 = 99;
/// 中央目录结束记录至少 22 字节，必须完整落在传统分卷的尾卷里。
const END_MIN: u64 = 22;
/// EOCD 固定部分长度（不含注释）。
const EOCD_FIXED: usize = 22;
/// Zip64 EOCD 定位记录长度。
const ZIP64_LOCATOR_LEN: u64 = 20;
/// Zip64 EOCD 固定记录长度（含签名与记录长度字段）。
const ZIP64_EOCD_FIXED: u64 = 56;
/// EOCD、Zip64 定位记录与 Zip64 EOCD 的签名。
const EOCD_SIG: [u8; 4] = *b"PK\x05\x06";
const ZIP64_LOCATOR_SIG: [u8; 4] = *b"PK\x06\x07";
const ZIP64_EOCD_SIG: [u8; 4] = *b"PK\x06\x06";
/// 重解析点（符号链接 / 联接 / 云占位）属性位。
const ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 卷组形态。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// 单个纯 `.zip`。
    Single,
    /// `<stem>.zip.001` 起的固定分片。
    Split,
    /// `<stem>.z01`…`<stem>.zip` 的传统分卷。
    Classic,
}

/// 文件名去掉卷编号之后的形态；`base` 保留磁盘上的原始大小写。
enum Shape {
    /// `<base>.zip`
    Plain { base: String },
    /// `<base>.zip.<digits>`；这里 `base` 已经包含 `.zip`。
    Numeric { base: String, digits: String },
    /// `<base>.z<digits>`
    Classic { base: String, digits: String },
}

// ---------------------------------------------------------------------------
// 非破坏性枚举
// ---------------------------------------------------------------------------

/// 把任意一卷归一成同目录、按序、完整的绝对路径列表；只读元数据，不打开句柄。
///
/// 纯 `.zip` 返回单元素；数字分片与传统分卷从任意卷进入都整组返回。
///
/// 所有安全拒绝都只针对与输入同干的候选卷组：目录里其它文件名既不参与判定，
/// 也不会因为命名奇怪、编号不规范或属于别的压缩包而让本次枚举失败。
pub(super) fn discover(archive: &Path) -> Result<Vec<PathBuf>> {
    let (dir, name) = split_archive_path(archive)?;
    let entries = read_dir_sorted(&dir)?;
    let index = locate(&entries, name)?;
    let found = entries[index].0.clone();
    let shape = shape(&found).ok_or_else(|| {
        anyhow!(
            "不支持的归档命名（只接受 .zip、.zip.001… 或 .z01… 加 .zip）：{}",
            archive.display()
        )
    })?;
    match shape {
        Shape::Plain { base } => {
            if has_classic_family(&entries, &base)? {
                classic_group(&entries, &base)
            } else {
                reject_numeric_neighbour(&entries, &base)?;
                check_member(&entries[index].1)?;
                Ok(vec![entries[index].1.clone()])
            }
        }
        Shape::Numeric { base, digits } => numeric_group(&entries, &base, &digits),
        Shape::Classic { base, .. } => classic_group(&entries, &base),
    }
}

/// 只接受“盘符 + 根 + 普通组件”的绝对路径，并拆出父目录与文件名。
fn split_archive_path(archive: &Path) -> Result<(PathBuf, &str)> {
    if archive.as_os_str().is_empty() {
        bail!("归档路径为空");
    }
    if !archive.is_absolute() {
        bail!("归档路径必须是绝对路径：{}", archive.display());
    }
    let mut components = archive.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        bail!("归档路径缺少盘符前缀：{}", archive.display());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) {
        bail!(
            "只接受本地盘符绝对路径，拒绝 UNC / 设备 / 卷 GUID：{}",
            archive.display()
        );
    }
    if !matches!(components.next(), Some(Component::RootDir)) {
        bail!("归档路径缺少根目录：{}", archive.display());
    }
    for component in components {
        match component {
            Component::Normal(_) => {}
            Component::CurDir | Component::ParentDir => {
                bail!("归档路径不能包含 . 或 ..：{}", archive.display());
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("归档路径格式异常：{}", archive.display());
            }
        }
    }
    let name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("归档文件名不是有效 UTF-8，拒绝处理：{}", archive.display()))?;
    let dir = archive
        .parent()
        .ok_or_else(|| anyhow!("归档路径没有父目录：{}", archive.display()))?;
    Ok((dir.to_path_buf(), name))
}

/// 列出一层目录（不递归），按文件名字节序排好；权限问题一律上报，不静默跳过。
fn read_dir_sorted(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let reader = fs::read_dir(dir)
        .with_context(|| format!("无法列出目录（权限不足或不存在）：{}", dir.display()))?;
    let mut entries = Vec::new();
    for entry in reader {
        let entry =
            entry.with_context(|| format!("读取目录条目失败（权限不足？）：{}", dir.display()))?;
        // 非 UTF-8 名字不可能与输入名共享同一前缀（输入名已要求合法 UTF-8），直接忽略。
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        entries.push((name, entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

/// 找到输入卷在目录里的那一条；大小写不同靠唯一折叠命中，出现歧义就拒绝。
fn locate(entries: &[(String, PathBuf)], name: &str) -> Result<usize> {
    let exact: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (entry, _))| entry == name)
        .map(|(index, _)| index)
        .collect();
    match exact.len() {
        1 => return Ok(exact[0]),
        0 => {}
        _ => bail!("目录中存在多个完全同名的文件，拒绝处理：{name}"),
    }
    let folded: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (entry, _))| same_stem(entry, name))
        .map(|(index, _)| index)
        .collect();
    match folded.len() {
        1 => Ok(folded[0]),
        0 => bail!("在目录中找不到归档 {name}（可能是短名、尾部空格或已被移动）"),
        _ => bail!(
            "目录中存在 {} 个仅大小写不同的同名文件，拒绝处理：{name}",
            folded.len()
        ),
    }
}

/// 解析卷后缀；与本工具无关的文件名返回 `None`。
fn shape(name: &str) -> Option<Shape> {
    let lower = name.to_ascii_lowercase();
    let dot = lower.rfind('.')?;
    let head = &name[..dot];
    let rest = &name[dot + 1..];
    if rest.is_empty() {
        return None;
    }
    if rest.bytes().all(|byte| byte.is_ascii_digit()) {
        if head.len() > 4 && lower[..dot].ends_with(".zip") {
            return Some(Shape::Numeric {
                base: head.to_owned(),
                digits: rest.to_owned(),
            });
        }
        return None;
    }
    if rest.eq_ignore_ascii_case("zip") && !head.is_empty() {
        return Some(Shape::Plain {
            base: head.to_owned(),
        });
    }
    if rest.len() == 3
        && lower.as_bytes().get(dot + 1) == Some(&b'z')
        && rest.as_bytes()[1..].iter().all(u8::is_ascii_digit)
        && !head.is_empty()
    {
        return Some(Shape::Classic {
            base: head.to_owned(),
            digits: rest[1..].to_owned(),
        });
    }
    None
}

/// 卷编号的规范写法：至少三位，超过 999 之后自然变长。
fn canonical_digits(number: u32) -> String {
    if number < 1000 {
        format!("{number:03}")
    } else {
        number.to_string()
    }
}

/// 校验磁盘上的编号写法与取值范围，拒绝 `.000`、`.01`、`.0001` 这类混淆。
fn parse_volume_number(digits: &str) -> Result<u32> {
    let number: u32 = digits
        .parse()
        .map_err(|_| anyhow!("分卷编号 {digits} 过大，拒绝处理"))?;
    if number == 0 {
        bail!("分卷编号从 001 开始，拒绝 .000");
    }
    if canonical_digits(number) != digits {
        bail!(
            "分卷编号 {digits} 不是规范补零写法（应为 {}）",
            canonical_digits(number)
        );
    }
    if number > MAX_VOLUMES {
        bail!("分卷编号 {digits} 超过上限 {MAX_VOLUMES}，拒绝处理");
    }
    Ok(number)
}

/// 只看“去掉卷编号后的前缀”是否指向同一组；大小写差异在成员校验里另行拒绝。
fn same_stem(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

/// 传统分卷后缀里 `z` 的大小写，用来拒绝同组混用 `.z01` 与 `.Z02`。
fn classic_case(name: &str) -> u8 {
    name.as_bytes()
        .get(name.len().saturating_sub(3))
        .copied()
        .unwrap_or(b'z')
}

/// 若 `name` 形如 `<stem>.z<数字>`（位数不限），返回数字部分。
fn z_suffix_number(name: &str, stem: &str) -> Option<String> {
    let folded = name.to_lowercase();
    let prefix = format!("{}.z", stem.to_lowercase());
    let rest = folded.strip_prefix(&prefix)?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(rest.to_owned())
}

/// 传统分卷编号必须正好两位；`.z1`、`.z000`、`.z100` 都视为混淆。
fn reject_odd_z_suffixes(entries: &[(String, PathBuf)], stem: &str) -> Result<()> {
    for (name, _) in entries {
        if let Some(digits) = z_suffix_number(name, stem)
            && digits.len() != 2
        {
            bail!("传统分卷编号必须写成两位（.z01 … .z99）：{name}");
        }
    }
    Ok(())
}

/// 纯 `.zip` 旁边存在同干 `.zNN` 时，整组按传统分卷处理。
fn has_classic_family(entries: &[(String, PathBuf)], stem: &str) -> Result<bool> {
    reject_odd_z_suffixes(entries, stem)?;
    Ok(entries.iter().any(|(name, _)| {
        matches!(shape(name), Some(Shape::Classic { base, .. }) if same_stem(&base, stem))
    }))
}

/// 纯 `.zip` 与同干数字分片并存时归属不明，必须拒绝而不是挑一个。
fn reject_numeric_neighbour(entries: &[(String, PathBuf)], stem: &str) -> Result<()> {
    let numeric_base = format!("{stem}.zip");
    for (name, _) in entries {
        if let Some(Shape::Numeric { base, .. }) = shape(name)
            && same_stem(&base, &numeric_base)
        {
            bail!("同名并存 {numeric_base} 与数字分片 {name}，分卷归属不明，拒绝处理");
        }
    }
    Ok(())
}

/// 数字分片旁出现同干传统分卷（`.zNN` 或同名 `.zip`）时同样归属不明。
fn reject_classic_neighbour(entries: &[(String, PathBuf)], base: &str) -> Result<()> {
    let Some(stem) = base.get(..base.len().saturating_sub(4)) else {
        return Ok(());
    };
    if stem.is_empty() {
        return Ok(());
    }
    reject_odd_z_suffixes(entries, stem)?;
    for (name, _) in entries {
        if let Some(Shape::Classic { base: other, .. }) = shape(name)
            && same_stem(&other, stem)
        {
            bail!("数字分片 {base} 旁存在同干传统分卷 {name}，分卷归属不明，拒绝处理");
        }
    }
    Ok(())
}

/// 数字分片组：编号 001 起连续、写法规范、每卷都是非空普通文件。
fn numeric_group(entries: &[(String, PathBuf)], base: &str, digits: &str) -> Result<Vec<PathBuf>> {
    let input_number = parse_volume_number(digits)?;
    if entries.iter().any(|(name, _)| same_stem(name, base)) {
        bail!("同名并存纯 .zip 与数字分片，分卷归属不明，拒绝处理：{base}");
    }
    reject_classic_neighbour(entries, base)?;
    let mut members: Vec<(u32, PathBuf)> = Vec::new();
    for (name, path) in entries {
        let Some(Shape::Numeric {
            base: other,
            digits: other_digits,
        }) = shape(name)
        else {
            continue;
        };
        if !same_stem(&other, base) {
            continue;
        }
        if other != base {
            bail!("数字分片前缀大小写不一致：{name}（同组应为 {base}.NNN）");
        }
        let number = parse_volume_number(&other_digits)?;
        if members.iter().any(|(known, _)| *known == number) {
            bail!("同一编号存在多个分卷，拒绝处理：{name}");
        }
        members.push((number, path.clone()));
    }
    if !members.iter().any(|(number, _)| *number == input_number) {
        bail!("输入分卷不在同一组内，拒绝处理：{base}");
    }
    members.sort_by_key(|(number, _)| *number);
    for (offset, (number, _)) in members.iter().enumerate() {
        let expected = u32::try_from(offset + 1).map_err(|_| anyhow!("分卷数量异常"))?;
        if *number != expected {
            bail!("数字分片缺卷：缺少 {base}.{}", canonical_digits(expected));
        }
    }
    let mut paths = Vec::with_capacity(members.len());
    for (_, path) in &members {
        check_member(path)?;
        paths.push(path.clone());
    }
    Ok(paths)
}

/// 传统分卷组：`.z01` 起连续、用同名 `.zip` 收尾，后缀大小写一致。
fn classic_group(entries: &[(String, PathBuf)], stem: &str) -> Result<Vec<PathBuf>> {
    reject_odd_z_suffixes(entries, stem)?;
    reject_numeric_neighbour(entries, stem)?;
    let mut parts: Vec<(u32, PathBuf)> = Vec::new();
    let mut last: Option<PathBuf> = None;
    let mut case: Option<u8> = None;
    for (name, path) in entries {
        match shape(name) {
            Some(Shape::Classic { base, digits }) if same_stem(&base, stem) => {
                if base != stem {
                    bail!("传统分卷前缀大小写不一致：{name}（同组应为 {stem}.zNN）");
                }
                let number: u32 = digits
                    .parse()
                    .map_err(|_| anyhow!("传统分卷编号异常：{name}"))?;
                if number == 0 || number > MAX_CLASSIC_PARTS {
                    bail!("传统分卷编号必须在 .z01 … .z99 之间：{name}");
                }
                let seen = classic_case(name);
                match case {
                    Some(expected) if expected != seen => {
                        bail!("传统分卷后缀大小写不一致：{name}");
                    }
                    Some(_) => {}
                    None => case = Some(seen),
                }
                if parts.iter().any(|(known, _)| *known == number) {
                    bail!("同一编号存在多个传统分卷，拒绝处理：{name}");
                }
                parts.push((number, path.clone()));
            }
            Some(Shape::Plain { base }) if same_stem(&base, stem) => {
                if base != stem {
                    bail!("传统分卷前缀大小写不一致：{name}（同组应为 {stem}.zip）");
                }
                if last.replace(path.clone()).is_some() {
                    bail!("存在多个 .zip 尾卷，分卷归属不明：{stem}.zip");
                }
            }
            _ => {}
        }
    }
    let Some(last) = last else {
        bail!("缺少尾卷 {stem}.zip；传统分卷必须由同名 .zip 收尾");
    };
    if parts.is_empty() {
        bail!("缺少首卷 {stem}.z01；传统分卷至少要有一卷 .z01 加一卷 .zip");
    }
    parts.sort_by_key(|(number, _)| *number);
    for (offset, (number, _)) in parts.iter().enumerate() {
        let expected = u32::try_from(offset + 1).map_err(|_| anyhow!("分卷数量异常"))?;
        if *number != expected {
            bail!("传统分卷缺卷：缺少 {stem}.z{expected:02}");
        }
    }
    let mut paths = Vec::with_capacity(parts.len() + 1);
    for (_, path) in &parts {
        check_member(path)?;
        paths.push(path.clone());
    }
    check_member(&last)?;
    paths.push(last);
    Ok(paths)
}

/// 单卷成员校验：必须是普通文件、非链接 / 重解析点、非空。
fn check_member(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "读取分卷元数据失败（权限不足或已被移动）：{}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink()
        || metadata.file_attributes() & ATTRIBUTE_REPARSE_POINT != 0
    {
        bail!(
            "分卷是符号链接或重解析点（联接 / 云占位），拒绝处理：{}",
            path.display()
        );
    }
    if !metadata.file_type().is_file() {
        bail!("分卷不是普通文件，拒绝处理：{}", path.display());
    }
    if metadata.len() == 0 {
        bail!("分卷为空文件，拒绝处理：{}", path.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 已批准卷组的复核
// ---------------------------------------------------------------------------

/// 从已批准的绝对路径列表重新确认形态与顺序；这里只做纯路径校验，不碰文件系统。
fn layout_of(paths: &[PathBuf]) -> Result<Layout> {
    let Some(first) = paths.first() else {
        bail!("分卷列表为空");
    };
    for path in paths {
        if !path.is_absolute() {
            bail!("分卷路径必须是绝对路径：{}", path.display());
        }
    }
    let name = file_name_str(first)?;
    match shape(name) {
        Some(Shape::Numeric { base, digits }) => {
            if paths.len() == 1 {
                if digits != "001" {
                    bail!("单卷数字分片必须写成 .001：{name}");
                }
                return Ok(Layout::Split);
            }
            for (offset, path) in paths.iter().enumerate() {
                let name = file_name_str(path)?;
                let Some(Shape::Numeric {
                    base: other,
                    digits,
                }) = shape(name)
                else {
                    bail!("数字分片组混入其它文件，拒绝处理：{}", path.display());
                };
                if other != base {
                    bail!("数字分片前缀不一致，拒绝处理：{}", path.display());
                }
                let expected = u32::try_from(offset + 1).map_err(|_| anyhow!("分卷数量异常"))?;
                if digits != canonical_digits(expected) {
                    bail!("数字分片顺序或编号不规范：{}", path.display());
                }
            }
            Ok(Layout::Split)
        }
        Some(Shape::Classic { base, .. }) => {
            if paths.len() < 2 {
                bail!("传统分卷至少需要 .z01 与 .zip 两卷");
            }
            let marker_case = classic_case(name);
            let Some((last, head)) = paths.split_last() else {
                bail!("分卷列表为空");
            };
            for (offset, path) in head.iter().enumerate() {
                let name = file_name_str(path)?;
                let Some(Shape::Classic {
                    base: other,
                    digits,
                }) = shape(name)
                else {
                    bail!("传统分卷组混入其它文件，拒绝处理：{}", path.display());
                };
                if other != base {
                    bail!("传统分卷前缀不一致，拒绝处理：{}", path.display());
                }
                let expected = u32::try_from(offset + 1).map_err(|_| anyhow!("分卷数量异常"))?;
                if digits != format!("{expected:02}") {
                    bail!("传统分卷顺序或编号不规范：{}", path.display());
                }
                if classic_case(name) != marker_case {
                    bail!("传统分卷后缀大小写不一致：{}", path.display());
                }
            }
            match shape(file_name_str(last)?) {
                Some(Shape::Plain { base: other }) if other == base => {}
                _ => bail!("传统分卷必须以同名 .zip 收尾：{}", last.display()),
            }
            Ok(Layout::Classic)
        }
        Some(Shape::Plain { .. }) => {
            if paths.len() == 1 {
                return Ok(Layout::Single);
            }
            bail!("纯 .zip 只能是单卷，实际给了 {} 个路径", paths.len());
        }
        None => bail!("分卷命名不受支持：{name}"),
    }
}

fn file_name_str(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("分卷文件名不是有效 UTF-8，拒绝处理：{}", path.display()))
}

// ---------------------------------------------------------------------------
// 卷组
// ---------------------------------------------------------------------------

/// 一卷：独占句柄、身份、真实长度、虚拟起点与要跳过的字节数。
struct Volume {
    path: PathBuf,
    file: File,
    identity: (u32, u64),
    real_len: u64,
    skip: u64,
    virtual_start: u64,
}

/// 虚拟区间在某一个卷里对应的、已按该卷真实偏移向内对齐的完整块实区间。
struct BlockRange {
    /// 在 `Source::volumes` 里的下标。
    volume: usize,
    /// 卷内真实偏移，已向内对齐到 64 KiB。
    start: u64,
    /// 同上，不含；保证 `start < end` 且至少一个完整块。
    end: u64,
}

/// 已独占锁定的一组本地分卷；句柄一直持有到 `dispose` 或本值被丢弃。
pub(super) struct Source {
    volumes: Vec<Volume>,
    layout: Layout,
    len: u64,
    /// 内存尾部替换的起点；装好之后回收区间不得再触及该点及之后。
    protected: OnceLock<u64>,
}

impl Source {
    /// 重新枚举并与 `approved` 逐项按绝对路径有序比对，然后独占锁住组内全部卷。
    ///
    /// 同时确认：路径组与形态一致、各卷非空、数字分片等长（尾卷可短）、
    /// 传统分卷首卷带 `PK\x07\x08` 标记且尾卷容得下中央目录结束记录。
    pub(super) fn open(archive: &Path, approved: &[PathBuf]) -> Result<Self> {
        let found = discover(archive)?;
        if found.len() != approved.len() {
            bail!(
                "分卷组已变化：现在发现 {} 卷，批准的是 {} 卷，拒绝处理",
                found.len(),
                approved.len()
            );
        }
        if let Some((now, approved_path)) = found
            .iter()
            .zip(approved)
            .find(|(now, approved_path)| now != approved_path)
        {
            bail!(
                "分卷组与批准清单不一致：{} 已不是 {}",
                approved_path.display(),
                now.display()
            );
        }

        let layout = layout_of(&found)?;
        let mut volumes = Vec::with_capacity(found.len());
        let mut seen = HashSet::new();
        for path in found {
            let file = ntfs::source(&path).with_context(|| {
                format!(
                    "独占锁定分卷失败（被占用，或不是本地 NTFS 普通文件）：{}",
                    path.display()
                )
            })?;
            let identity = ntfs::identity(&file)
                .with_context(|| format!("读取分卷身份失败：{}", path.display()))?;
            if !seen.insert(identity) {
                bail!(
                    "有多个分卷指向同一个文件（硬链接或重复），拒绝处理：{}",
                    path.display()
                );
            }
            let real_len = file
                .metadata()
                .with_context(|| format!("读取分卷长度失败：{}", path.display()))?
                .len();
            if real_len == 0 {
                bail!("分卷为空文件，拒绝处理：{}", path.display());
            }
            volumes.push(Volume {
                path,
                file,
                identity,
                real_len,
                skip: 0,
                virtual_start: 0,
            });
        }

        validate_structure(layout, &volumes)?;
        if layout == Layout::Classic {
            check_marker(&volumes[0])?;
        }

        let mut len = 0u64;
        for (index, volume) in volumes.iter_mut().enumerate() {
            volume.skip = if layout == Layout::Classic && index == 0 {
                MARKER_LEN
            } else {
                0
            };
            volume.virtual_start = len;
            len = len
                .checked_add(volume.real_len - volume.skip)
                .ok_or_else(|| anyhow!("分卷总长溢出"))?;
        }
        Ok(Source {
            volumes,
            layout,
            len,
            protected: OnceLock::new(),
        })
    }

    /// 虚拟流总长；传统分卷已扣除首卷那 4 字节标记。
    #[allow(clippy::len_without_is_empty)]
    pub(super) fn len(&self) -> u64 {
        self.len
    }

    /// 首卷的 `ntfs::identity`，供清单绑定源包身份。
    pub(super) fn id(&self) -> (u32, u64) {
        self.volumes
            .first()
            .map_or((0, 0), |volume| volume.identity)
    }

    /// 多卷时给出“每卷文件名 + 身份 + 真实长度 + 顺序”的 SHA256；单卷返回 `None`。
    pub(super) fn binding(&self) -> Option<[u8; 32]> {
        if self.volumes.len() <= 1 {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"NEWZIP-RCLM-VOLUMES\0");
        hasher.update([layout_tag(self.layout)]);
        hasher.update(self.len.to_le_bytes());
        hasher.update(count_bytes(self.volumes.len()));
        for (index, volume) in self.volumes.iter().enumerate() {
            hasher.update(count_bytes(index));
            hasher.update(volume.identity.0.to_le_bytes());
            hasher.update(volume.identity.1.to_le_bytes());
            hasher.update(volume.real_len.to_le_bytes());
            hasher.update(volume.skip.to_le_bytes());
            let name: Vec<u16> = match volume.path.file_name() {
                Some(name) => name.encode_wide().collect(),
                None => Vec::new(),
            };
            hasher.update(count_bytes(name.len()));
            for unit in name {
                hasher.update(unit.to_le_bytes());
            }
        }
        Some(hasher.finalize().into())
    }

    /// 传统分卷各卷在虚拟流中的起点；非传统分卷返回 `None`。
    ///
    /// 这些值只交给 `super::classic::patches(reader, starts, len)`：`reader` 已经
    /// 跳过首卷 4 字节标记，`len` 取 `self.len()`。补丁只允许在内存中覆盖，由
    /// `Source::reader` 直接装进 `Reader`。
    pub(super) fn starts(&self) -> Option<Vec<u64>> {
        if self.layout != Layout::Classic {
            return None;
        }
        Some(
            self.volumes
                .iter()
                .map(|volume| volume.virtual_start)
                .collect(),
        )
    }

    /// 复核独占句柄的身份与长度，确认没被替换或改动。
    pub(super) fn verify(&self) -> Result<()> {
        for volume in &self.volumes {
            let identity = ntfs::identity(&volume.file)
                .with_context(|| format!("复核分卷身份失败：{}", volume.path.display()))?;
            if identity != volume.identity {
                bail!(
                    "分卷在任务期间被替换（卷序列号或文件索引已变）：{}",
                    volume.path.display()
                );
            }
            let len = volume
                .file
                .metadata()
                .with_context(|| format!("复核分卷长度失败：{}", volume.path.display()))?
                .len();
            if len != volume.real_len {
                bail!(
                    "分卷在任务期间长度发生变化：{}（{} -> {} 字节）",
                    volume.path.display(),
                    volume.real_len,
                    len
                );
            }
        }
        Ok(())
    }

    /// 把虚拟全局区间 `[start, end)` 映射成各卷内**物理对齐**的完整块实区间。
    ///
    /// 这是预检计数（`reclaimable`）与真正释放（`release`）共用的唯一遍历：
    /// 卷按虚拟起点升序，二分定位第一个相交卷后只遍历相交卷，遇到起点不小于
    /// `end` 的卷立即停止。每段的虚拟边界先映射回该卷的真实偏移，再在该卷的
    /// 真实偏移上向内对齐到 64 KiB。因此卷长不是 64 KiB 的倍数、或传统分卷首卷
    /// 多出 4 字节标记时，都只按“这一卷内部真正完整”的块计算，绝不跨卷凑块，
    /// 也不会把别的条目或分卷标记算成可回收。
    ///
    /// 零长度区间（`start == end`）返回空表，供零长度条目使用；反向或越界报错。
    fn blocks(&self, start: u64, end: u64) -> Result<Vec<BlockRange>> {
        if start > end {
            bail!("回收范围反向：[{start}, {end})");
        }
        if let Some(limit) = self.protected.get().copied()
            && end > limit
        {
            bail!(
                "回收范围 [{start}, {end}) 越过受保护的内存元数据起点 {limit}，拒绝释放中央目录及其后的数据"
            );
        }
        if end > self.len {
            bail!("回收范围超出归档总长：end={end} len={}", self.len);
        }
        if start == end {
            return Ok(Vec::new());
        }
        let mut blocks = Vec::new();
        let first = self.volumes.partition_point(|volume| {
            volume.virtual_start + (volume.real_len - volume.skip) <= start
        });
        for (index, volume) in self.volumes.iter().enumerate().skip(first) {
            if volume.virtual_start >= end {
                break;
            }
            let virtual_end = volume.virtual_start + (volume.real_len - volume.skip);
            let low = start.max(volume.virtual_start);
            let high = end.min(virtual_end);
            if low >= high {
                continue;
            }
            let real_low = low - volume.virtual_start + volume.skip;
            let real_high = high - volume.virtual_start + volume.skip;
            if real_low < volume.skip || real_high > volume.real_len {
                bail!("分卷区间映射越界（内部错误）：{}", volume.path.display());
            }
            let aligned_low = real_low.div_ceil(BLOCK).saturating_mul(BLOCK);
            let aligned_high = real_high / BLOCK * BLOCK;
            if aligned_low >= aligned_high {
                // 这一卷在区间内没有任何完整块：跳过，绝不凑半个块。
                continue;
            }
            blocks.push(BlockRange {
                volume: index,
                start: aligned_low,
                end: aligned_high,
            });
        }
        Ok(blocks)
    }

    /// 只做计算：虚拟区间 `[start, end)` 按每卷物理对齐后能释放的字节数。
    ///
    /// `inspect_plan` 用它判断整组是否至少有一个完整块，这里不碰任何文件。
    pub(super) fn reclaimable(&self, start: u64, end: u64) -> Result<u64> {
        let mut total = 0_u64;
        for block in self.blocks(start, end)? {
            total = total
                .checked_add(block.end - block.start)
                .ok_or_else(|| anyhow!("可回收字节数溢出"))?;
        }
        Ok(total)
    }

    /// 按物理对齐的实区间逐卷释放，返回各卷 `ntfs::allocated` 前后差之和。
    ///
    /// 与 `reclaimable` 共用 `blocks`：只会对每卷内部、真实覆盖该区间且恰好完整的
    /// 64 KiB 块调用 `ntfs::release`，不向卷外、别的条目或分卷标记扩张。整段没有
    /// 完整块、或区间为空时返回 `Ok(0)`，不失败也不改动任何字节；不删卷，也不改动
    /// 内容长度。传统分卷首卷那 4 字节标记因此永远不会被覆盖。
    pub(super) fn release(&self, start: u64, end: u64) -> Result<u64> {
        let mut released = 0_u64;
        for block in self.blocks(start, end)? {
            let volume = &self.volumes[block.volume];
            let before = ntfs::allocated(&volume.file)
                .with_context(|| format!("读取分卷已分配字节失败：{}", volume.path.display()))?;
            ntfs::release(&volume.file, block.start, block.end).with_context(|| {
                format!(
                    "释放分卷第 {} 卷 [{}, {}) 失败：{}",
                    block.volume + 1,
                    block.start,
                    block.end,
                    volume.path.display()
                )
            })?;
            let after = ntfs::allocated(&volume.file)
                .with_context(|| format!("读取分卷已分配字节失败：{}", volume.path.display()))?;
            released = released
                .checked_add(before.saturating_sub(after))
                .ok_or_else(|| anyhow!("已释放字节数溢出"))?;
        }
        Ok(released)
    }

    /// 全部完成之后逐句柄标记删除；有失败时明确报出已清理与保留的卷数。
    pub(super) fn dispose(&self) -> Result<()> {
        let total = self.volumes.len();
        let mut cleaned = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for volume in &self.volumes {
            match ntfs::dispose(&volume.file) {
                Ok(()) => cleaned += 1,
                Err(error) => failures.push(format!("{}: {error:#}", volume.path.display())),
            }
        }
        if failures.is_empty() {
            return Ok(());
        }
        bail!(
            "已按句柄清理 {cleaned}/{total} 卷，保留 {} 卷未删除：{}",
            total - cleaned,
            failures.join("；")
        );
    }

    /// 只复制各卷独占句柄，按原始虚拟布局构造串联读取器：不解析元数据、不校验
    /// EOCD、不生成传统分卷补丁，也不安装内存尾部。
    ///
    /// 供需要直接按虚拟偏移读取原始分卷字节的上层（例如分块恢复）复用；返回的
    /// `Reader` 仍共享 `Source` 的独占锁。`reader` 也基于它继续做原有校验与补丁。
    pub(super) fn data_reader(&self) -> Result<Reader> {
        let mut handles = Vec::with_capacity(self.volumes.len());
        for volume in &self.volumes {
            handles.push(
                volume
                    .file
                    .try_clone()
                    .with_context(|| format!("复制分卷句柄失败：{}", volume.path.display()))?,
            );
        }
        Ok(Reader {
            handles,
            starts: self
                .volumes
                .iter()
                .map(|volume| volume.virtual_start)
                .collect(),
            lengths: self
                .volumes
                .iter()
                .map(|volume| volume.real_len - volume.skip)
                .collect(),
            bases: self.volumes.iter().map(|volume| volume.skip).collect(),
            patches: Vec::new(),
            tail_start: None,
            tail: Vec::new(),
            position: 0,
            total: self.len,
        })
    }

    /// 复制出的串联读取器：不复制、不合并数据，各卷共享 `Source` 的独占锁。
    ///
    /// 先构造不带补丁的串联读取器；传统分卷再在**本函数内**确认虚拟末尾 EOCD：
    /// 普通卷用 `super::classic::patches` 生成按虚拟偏移升序、互不重叠的内存补丁；
    /// EOCD 前带 Zip64 定位记录或虚拟总长达到 4 GiB 的卷组改用
    /// `super::wide::normalized_tail`，由 `Reader` 用一段内存尾部完全取代原始
    /// 中央目录至 EOF。两条路径都只在内存中进行，任何校验失败都会直接报错，
    /// 不会回退到另一条路径，也不会把任何补丁写回磁盘。
    pub(super) fn reader(&self) -> Result<Reader> {
        let mut reader = self.data_reader()?;
        if let Some(starts) = self.starts() {
            // 传统分卷先确认虚拟末尾确实是一个以合法注释长度收尾的 EOCD，
            // 再据 EOCD 前 20 字节是否为 Zip64 定位记录决定走哪条路径。
            // 这里失败就直接报错，绝不回退到 classic 补丁。
            let (eocd_position, _) =
                locate_eocd(&mut reader, self.len).context("确认传统分卷虚拟末尾 EOCD 失败")?;
            let zip64_locator = if eocd_position >= ZIP64_LOCATOR_LEN {
                let mut signature = [0_u8; 4];
                read_exact_at(
                    &mut reader,
                    eocd_position - ZIP64_LOCATOR_LEN,
                    &mut signature,
                )?;
                signature == ZIP64_LOCATOR_SIG
            } else {
                false
            };
            // 让后续解析从虚拟流起点开始；两个实现都按绝对偏移自行定位。
            reader
                .seek(SeekFrom::Start(0))
                .context("复位传统分卷读取器失败")?;
            if zip64_locator || self.len >= u64::from(u32::MAX) {
                let (tail_start, tail) =
                    super::wide::normalized_tail(&mut reader, &starts, self.len)
                        .context("为传统 ZIP64 分卷生成单卷化内存元数据尾部失败")?;
                reader
                    .install_tail(tail_start, tail)
                    .context("安装传统 ZIP64 分卷内存元数据尾部失败")?;
                // 中央目录及其后的原始字节已被整段替换，回收不得再触及。
                let _ = self.protected.set(tail_start);
            } else {
                let patches = super::classic::patches(&mut reader, &starts, self.len)
                    .context("为传统分卷生成单卷化内存补丁失败")?;
                reader.patches = patches;
            }
        } else {
            // 单卷与按字节切分的数字组必须由自己的尾部记录独立确认：
            // EOCD 的注释长度要严丝合缝地结束在流末，中央目录与 EOCD
            // 精确衔接，且整条虚拟流是单磁盘。传统分卷由 classic/wide 校验。
            verify_container(&mut reader, self.len)
                .context("校验单卷/数字分卷组的 EOCD 与中央目录失败")?;
        }
        reader
            .seek(SeekFrom::Start(0))
            .context("复位虚拟读取器失败")?;
        Ok(reader)
    }
}

fn count_bytes(value: usize) -> [u8; 8] {
    u64::try_from(value).unwrap_or(u64::MAX).to_le_bytes()
}

// ---------------------------------------------------------------------------
// 单卷 / 数字分卷组的尾部记录复核
// ---------------------------------------------------------------------------

/// 在虚拟流尾部 `offset` 处精确读取一段数据；越界立即报错。
fn read_exact_at<T: Read + Seek>(reader: &mut T, offset: u64, out: &mut [u8]) -> Result<()> {
    reader
        .seek(SeekFrom::Start(offset))
        .with_context(|| format!("定位虚拟偏移 {offset} 失败"))?;
    let size = out.len();
    reader
        .read_exact(out)
        .with_context(|| format!("读取虚拟偏移 {offset} 处 {size} 字节失败"))?;
    Ok(())
}

fn read_le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_le64(bytes: &[u8], offset: usize) -> u64 {
    let mut out = [0_u8; 8];
    out.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(out)
}

/// 从虚拟流末尾反向扫描唯一的 EOCD，要求注释长度恰好结束在流末。
///
/// 扫描窗口固定为 22 + 65535 字节，只用于在尾部定位并排除伪装 EOCD；
/// 窗口内即使有先前运行已回收的字节，也只参与签名/长度判定，绝不会被
/// 当作中央目录或条目元数据。出现两个以上“注释长度恰好收尾”的候选时
/// 直接拒绝，避免把注释里的伪装 EOCD 当成真记录。
fn locate_eocd(reader: &mut Reader, len: u64) -> Result<(u64, [u8; EOCD_FIXED])> {
    if len < EOCD_FIXED as u64 {
        bail!("虚拟流只有 {len} 字节，不足以容纳 {EOCD_FIXED} 字节的 EOCD");
    }
    let window_len = usize::try_from(len.min(EOCD_FIXED as u64 + u64::from(u16::MAX)))
        .map_err(|_| anyhow!("EOCD 扫描窗口长度超出本机地址空间"))?;
    let window_start =
        len - u64::try_from(window_len).map_err(|_| anyhow!("EOCD 扫描窗口长度异常"))?;
    let mut window = vec![0_u8; window_len];
    read_exact_at(reader, window_start, &mut window)?;

    let mut candidate: Option<usize> = None;
    for (index, signature) in window.windows(EOCD_SIG.len()).enumerate().rev() {
        if signature != EOCD_SIG.as_slice() {
            continue;
        }
        let fixed_end = index + EOCD_FIXED;
        if fixed_end > window.len() {
            continue;
        }
        let comment = usize::from(read_le16(&window, index + 20));
        if fixed_end + comment != window.len() {
            continue;
        }
        if candidate.is_some() {
            bail!("虚拟流末尾存在多个注释长度恰好收尾的 EOCD，拒绝伪装或歧义记录");
        }
        candidate = Some(index);
    }

    let index = candidate.ok_or_else(|| {
        anyhow!("虚拟流末尾没有注释长度恰好收尾的 EOCD（尾部有多余数据或被截断）")
    })?;
    let mut record = [0_u8; EOCD_FIXED];
    record.copy_from_slice(&window[index..index + EOCD_FIXED]);
    let position = window_start + u64::try_from(index).map_err(|_| anyhow!("EOCD 位置异常"))?;
    Ok((position, record))
}

/// 复核单卷与数字分卷组的尾部记录；传统分卷不经过这里。
///
/// 精确定位贴着 EOCD 之前的 Zip64 定位记录：只要有任一 32 位哨兵值或定位
/// 记录，就一律按 Zip64 严格校验，绝不因为 32 位字段“看起来够用”而回退；
/// 两者都不存在时才走普通单磁盘记录。
fn verify_container(reader: &mut Reader, len: u64) -> Result<()> {
    let (position, eocd) = locate_eocd(reader, len)?;
    let disk = read_le16(&eocd, 4);
    let cd_disk = read_le16(&eocd, 6);
    let entries_disk = read_le16(&eocd, 8);
    let entries_total = read_le16(&eocd, 10);
    let cd_size = read_le32(&eocd, 12);
    let cd_offset = read_le32(&eocd, 16);
    let zip64 = disk == u16::MAX
        || cd_disk == u16::MAX
        || entries_disk == u16::MAX
        || entries_total == u16::MAX
        || cd_size == u32::MAX
        || cd_offset == u32::MAX;
    let locator = if position >= ZIP64_LOCATOR_LEN {
        let mut signature = [0_u8; 4];
        read_exact_at(reader, position - ZIP64_LOCATOR_LEN, &mut signature)?;
        signature == ZIP64_LOCATOR_SIG
    } else {
        false
    };
    if zip64 || locator {
        verify_zip64(reader, position, &eocd)?;
        if !zip64 {
            // 普通 EOCD 全是 32 位真值，zip 读取器不会主动走 Zip64。只在虚拟
            // 视图里把条目数与目录大小/偏移改成哨兵，让它按已经严格核对的定位
            // 记录读取；两个磁盘号保持真值 0。源卷一个字节都不改，前面也逐项
            // 确认了这些真值与 Zip64 完全一致。
            reader.patches.push((position + 8, vec![0xFF_u8; 12]));
        }
        Ok(())
    } else {
        verify_single_disk_eocd(position, &eocd)
    }
}

/// 非 Zip64 的 EOCD：两个磁盘号必须为 0，条目数一致，中央目录长度与偏移
/// 必须精确结束在 EOCD 起点。调用方已确认 EOCD 前没有 Zip64 定位记录。
fn verify_single_disk_eocd(position: u64, eocd: &[u8; EOCD_FIXED]) -> Result<()> {
    let disk = read_le16(eocd, 4);
    let cd_disk = read_le16(eocd, 6);
    let entries_disk = read_le16(eocd, 8);
    let entries_total = read_le16(eocd, 10);
    let cd_size = u64::from(read_le32(eocd, 12));
    let cd_offset = u64::from(read_le32(eocd, 16));
    if disk != 0 || cd_disk != 0 {
        bail!("EOCD 的两个磁盘号必须为 0（单卷或按字节分片的数字组），实际为 {disk} 和 {cd_disk}");
    }
    if entries_disk != entries_total {
        bail!(
            "EOCD 本磁盘条目数 {entries_disk} 与总条目数 {entries_total} 不一致，拒绝非单磁盘记录"
        );
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| anyhow!("中央目录长度溢出"))?;
    if cd_end != position {
        bail!(
            "中央目录区间 [{cd_offset}, {cd_end}) 没有与 EOCD 起点 {position} 精确衔接，尾部可能有多余数据或伪装记录"
        );
    }
    Ok(())
}

/// 普通 EOCD 的 16 位字段与 Zip64 的 64 位真值：非哨兵值必须完全相等。
fn check16(field: u16, truth: u64, what: &str) -> Result<()> {
    if field != u16::MAX && u64::from(field) != truth {
        bail!("普通 EOCD 的{what} {field} 与 Zip64 EOCD 的 64 位真值 {truth} 不一致，拒绝歧义记录");
    }
    Ok(())
}

/// 普通 EOCD 的 32 位字段与 Zip64 的 64 位真值：非哨兵值必须完全相等。
fn check32(field: u32, truth: u64, what: &str) -> Result<()> {
    if field != u32::MAX && u64::from(field) != truth {
        bail!("普通 EOCD 的{what} {field} 与 Zip64 EOCD 的 64 位真值 {truth} 不一致，拒绝歧义记录");
    }
    Ok(())
}

/// 真实 Zip64：定位记录必须紧贴 EOCD 之前并指向单磁盘，EOCD64 必须结束在
/// 定位记录起点，中央目录必须精确结束在 EOCD64 起点，两个磁盘号均为 0；
/// 普通 EOCD 的每个非哨兵字段还必须等于对应的 64 位真值，拒绝歧义或缺失。
fn verify_zip64(reader: &mut Reader, eocd_position: u64, eocd: &[u8; EOCD_FIXED]) -> Result<()> {
    let locator_position = eocd_position
        .checked_sub(ZIP64_LOCATOR_LEN)
        .ok_or_else(|| anyhow!("EOCD 前容不下 Zip64 定位记录"))?;
    let mut locator = [0_u8; ZIP64_LOCATOR_LEN as usize];
    read_exact_at(reader, locator_position, &mut locator)?;
    if &locator[..4] != ZIP64_LOCATOR_SIG.as_slice() {
        bail!("EOCD 使用 Zip64 哨兵值，但前面没有 Zip64 定位记录");
    }
    let eocd64_disk = read_le32(&locator, 4);
    let eocd64_offset = read_le64(&locator, 8);
    let total_disks = read_le32(&locator, 16);
    if eocd64_disk != 0 || total_disks > 1 {
        bail!(
            "Zip64 定位记录必须指向单磁盘（磁盘号 0、总磁盘数 0 或 1），实际为 {eocd64_disk}/{total_disks}"
        );
    }
    let minimum_end = eocd64_offset
        .checked_add(ZIP64_EOCD_FIXED)
        .ok_or_else(|| anyhow!("Zip64 EOCD 偏移溢出"))?;
    if minimum_end > locator_position {
        bail!(
            "Zip64 EOCD 偏移 {eocd64_offset} 不合理：容不下 {ZIP64_EOCD_FIXED} 字节记录或越过定位记录 {locator_position}"
        );
    }
    let mut record = [0_u8; ZIP64_EOCD_FIXED as usize];
    read_exact_at(reader, eocd64_offset, &mut record)?;
    if &record[..4] != ZIP64_EOCD_SIG.as_slice() {
        bail!("Zip64 定位记录指向的偏移 {eocd64_offset} 处没有 PK\\x06\\x06 签名");
    }
    let record_size = read_le64(&record, 4);
    if record_size < 44 {
        bail!("Zip64 EOCD 记录长度 {record_size} 小于 44");
    }
    let record_end = eocd64_offset
        .checked_add(12)
        .and_then(|value| value.checked_add(record_size))
        .ok_or_else(|| anyhow!("Zip64 EOCD 记录长度溢出"))?;
    if record_end != locator_position {
        bail!("Zip64 EOCD 结束于 {record_end}，与定位记录起点 {locator_position} 不衔接");
    }
    let disk = read_le32(&record, 16);
    let cd_disk = read_le32(&record, 20);
    let entries_disk = read_le64(&record, 24);
    let entries_total = read_le64(&record, 32);
    let cd_size = read_le64(&record, 40);
    let cd_offset = read_le64(&record, 48);
    if disk != 0 || cd_disk != 0 {
        bail!("Zip64 EOCD 的两个磁盘号必须为 0，实际为 {disk} 和 {cd_disk}");
    }
    if entries_disk != entries_total {
        bail!(
            "Zip64 EOCD 本磁盘条目数 {entries_disk} 与总条目数 {entries_total} 不一致，拒绝非单磁盘记录"
        );
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| anyhow!("Zip64 中央目录长度溢出"))?;
    if cd_end != eocd64_offset {
        bail!(
            "中央目录区间 [{cd_offset}, {cd_end}) 没有与 Zip64 EOCD 起点 {eocd64_offset} 精确衔接"
        );
    }
    // 普通 EOCD 与 Zip64 记录必须逐项一致；哨兵值交给 Zip64 真值，
    // 非哨兵值则必须是同一个真值，拒绝“两套数字”留下的歧义。
    check16(read_le16(eocd, 4), u64::from(disk), "磁盘号")?;
    check16(read_le16(eocd, 6), u64::from(cd_disk), "中央目录起始磁盘号")?;
    check16(read_le16(eocd, 8), entries_disk, "本磁盘条目数")?;
    check16(read_le16(eocd, 10), entries_total, "总条目数")?;
    check32(read_le32(eocd, 12), cd_size, "中央目录大小")?;
    check32(read_le32(eocd, 16), cd_offset, "中央目录偏移")?;
    Ok(())
}

fn layout_tag(layout: Layout) -> u8 {
    match layout {
        Layout::Single => 0,
        Layout::Split => 1,
        Layout::Classic => 2,
    }
}

/// 只做结构与长度层面的确认；解压正确性由 zip crate 针对内容负责。
fn validate_structure(layout: Layout, volumes: &[Volume]) -> Result<()> {
    match layout {
        Layout::Single => Ok(()),
        Layout::Split => {
            let Some(first) = volumes.first() else {
                bail!("分卷列表为空");
            };
            let Some((last, head)) = volumes.split_last() else {
                bail!("分卷列表为空");
            };
            let shard = first.real_len;
            for volume in head {
                if volume.real_len != shard {
                    bail!(
                        "固定分片长度不一致：{} 为 {} 字节，首卷为 {} 字节",
                        volume.path.display(),
                        volume.real_len,
                        shard
                    );
                }
            }
            if last.real_len > shard {
                bail!(
                    "尾卷长度 {} 超过固定分片长度 {}：{}",
                    last.real_len,
                    shard,
                    last.path.display()
                );
            }
            Ok(())
        }
        Layout::Classic => {
            let Some((last, head)) = volumes.split_last() else {
                bail!("分卷列表为空");
            };
            let Some(first) = head.first() else {
                bail!("传统分卷至少需要 .z01 与 .zip 两卷");
            };
            if first.real_len <= MARKER_LEN {
                bail!(
                    "首卷只有 {} 字节，容不下分卷标记与数据：{}",
                    first.real_len,
                    first.path.display()
                );
            }
            if last.real_len < END_MIN {
                bail!(
                    "尾卷只有 {} 字节，容不下中央目录结束记录：{}",
                    last.real_len,
                    last.path.display()
                );
            }
            Ok(())
        }
    }
}

/// 传统分卷首卷必须以 `PK\x07\x08` 开头。
fn check_marker(volume: &Volume) -> Result<()> {
    let mut marker = MARKER;
    let read = read_at(&volume.file, &mut marker, 0)
        .with_context(|| format!("读取分卷标记失败：{}", volume.path.display()))?;
    if read != MARKER.len() || marker != MARKER {
        bail!(
            "传统分卷首卷必须以 4 字节分卷标记 PK\\x07\\x08 开头：{}",
            volume.path.display()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 跨卷读取
// ---------------------------------------------------------------------------

/// 跨卷串联读取器：只持有复制出的句柄，按虚拟全局偏移读取，不合并整份数据。
///
/// 传统分卷的中央目录补丁只存在于 `patches` 里；`Read` 在读出的字节上覆盖，
/// 任何偏移都不会写回磁盘，也不会为读取再创建第二层读取器。装有内存尾部时，
/// 物理卷只读到尾部起点，之后的字节全部由 `tail` 提供。
pub(super) struct Reader {
    handles: Vec<File>,
    /// 每卷在虚拟流中的起点。
    starts: Vec<u64>,
    /// 每卷贡献给虚拟流的长度。
    lengths: Vec<u64>,
    /// 每卷实文件内部对应虚拟起点的偏移（传统首卷为 4）。
    bases: Vec<u64>,
    /// 按虚拟偏移升序、彼此不重叠的内存补丁。
    patches: Vec<(u64, Vec<u8>)>,
    /// 内存尾部在虚拟流中的起点；`Some` 时该点及之后完全由 `tail` 提供。
    tail_start: Option<u64>,
    /// 由 `super::wide::normalized_tail` 生成的单卷元数据尾部。
    tail: Vec<u8>,
    position: u64,
    total: u64,
}

impl Reader {
    /// 装上从 `start` 起到虚拟末尾完全取代原始字节的内存尾部。
    ///
    /// `total` 随之切换到 `start + tail.len()`，因此 `SeekFrom::End`、越界判定和
    /// 后续读取都以替代尾部为准；`start` 之前仍按原始分卷物理读取。
    fn install_tail(&mut self, start: u64, tail: Vec<u8>) -> Result<()> {
        if start > self.total {
            bail!("内存元数据尾部起点 {start} 超出原始虚拟长度 {}", self.total);
        }
        let tail_len =
            u64::try_from(tail.len()).map_err(|_| anyhow!("内存尾部长度超出本机范围"))?;
        let total = start
            .checked_add(tail_len)
            .ok_or_else(|| anyhow!("内存尾部总长溢出"))?;
        self.tail_start = Some(start);
        self.tail = tail;
        self.total = total;
        Ok(())
    }
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.starts.is_empty() || self.position >= self.total {
            return Ok(0);
        }
        // 覆盖补丁必须按本次实际读取的虚拟起点对齐，而不是按卷或按请求缓冲区对齐。
        let start = self.position;
        // 装了内存尾部时，物理卷只能读到尾部起点为止：该点之后的原始字节
        // （中央目录、EOCD 等）已被整段替换，绝不能再从磁盘读取。
        let physical_limit = self.tail_start.unwrap_or(self.total);
        let mut filled = 0usize;
        while filled < out.len() && self.position < physical_limit {
            let index = self
                .starts
                .partition_point(|start| *start <= self.position)
                .saturating_sub(1);
            let within = self.position - self.starts[index];
            let available = self.lengths[index].saturating_sub(within);
            let remaining = out.len() - filled;
            let physical = usize::try_from(physical_limit - self.position).unwrap_or(remaining);
            let want = usize::try_from(available)
                .unwrap_or(remaining)
                .min(remaining)
                .min(physical);
            if want == 0 {
                break;
            }
            let offset = self.bases[index] + within;
            let read = read_at(
                &self.handles[index],
                &mut out[filled..filled + want],
                offset,
            )?;
            if read != want {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("分卷第 {} 卷在声明长度之前结束", index + 1),
                ));
            }
            filled += read;
            self.position += read as u64;
        }
        // 物理读取到尾部起点后，剩余字节全部来自内存尾部；恰好跨过起点的
        // 单次读取会由这里接上，绝不会再从物理卷读取任何被替换的字节。
        if filled < out.len()
            && let Some(tail_start) = self.tail_start
            && self.position >= tail_start
        {
            let offset = usize::try_from(self.position - tail_start).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "内存尾部偏移超出本机范围")
            })?;
            let take = self
                .tail
                .len()
                .saturating_sub(offset)
                .min(out.len() - filled);
            if take > 0 {
                out[filled..filled + take].copy_from_slice(&self.tail[offset..offset + take]);
                filled += take;
                self.position += take as u64;
            }
        }
        if filled != 0 && !self.patches.is_empty() {
            overlay(&self.patches, start, &mut out[..filled]);
        }
        Ok(filled)
    }
}

/// 把与本次实际读取范围 `[start, start + out.len())` 相交的补丁覆盖到已读出的字节上。
///
/// 补丁按虚拟偏移升序且互不重叠，因此各补丁的结束位置也单调递增；这里二分定位
/// 第一个“结束位置大于 `start`”的补丁，再向后逐个覆盖，遇到起点不小于本次读取
/// 末尾的补丁立即停止。读取起点落在某个补丁中间时只覆盖该补丁的后半段；跨卷读取
/// 也按虚拟绝对偏移对齐，所以补丁可以横跨两卷。
fn overlay(patches: &[(u64, Vec<u8>)], start: u64, out: &mut [u8]) {
    if out.is_empty() || patches.is_empty() {
        return;
    }
    let end = start.saturating_add(out.len() as u64);
    let first = patches
        .partition_point(|(offset, bytes)| offset.saturating_add(bytes.len() as u64) <= start);
    for (offset, bytes) in &patches[first..] {
        if *offset >= end {
            break;
        }
        let low = (*offset).max(start);
        let high = offset.saturating_add(bytes.len() as u64).min(end);
        if low >= high {
            continue;
        }
        let (Ok(from), Ok(to), Ok(at)) = (
            usize::try_from(low - offset),
            usize::try_from(high - offset),
            usize::try_from(low - start),
        ) else {
            continue;
        };
        let Some(replacement) = bytes.get(from..to) else {
            continue;
        };
        let Some(destination) = out.get_mut(at..at.saturating_add(replacement.len())) else {
            continue;
        };
        destination.copy_from_slice(replacement);
    }
}

impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(target) => Some(target),
            SeekFrom::Current(delta) => shift(self.position, delta),
            SeekFrom::End(delta) => shift(self.total, delta),
        };
        let Some(target) = target else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "定位超出可寻址范围",
            ));
        };
        self.position = target;
        Ok(target)
    }
}

fn shift(base: u64, delta: i64) -> Option<u64> {
    if delta >= 0 {
        base.checked_add(delta as u64)
    } else {
        base.checked_sub(delta.unsigned_abs())
    }
}

/// 在实文件偏移处读取，不移动共享的文件指针（`try_clone` 的句柄共享位置）。
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buffer.len() {
        let position = offset
            .checked_add(filled as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "读取偏移溢出"))?;
        match file.seek_read(&mut buffer[filled..], position) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &[u8] = b"0123456789";
    const SECOND: &[u8] = b"abcdefghij";

    fn fixture() -> (tempfile::TempDir, Reader) {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.z01");
        let second = dir.path().join("b.zip");
        std::fs::write(&first, FIRST).unwrap();
        std::fs::write(&second, SECOND).unwrap();
        let reader = Reader {
            handles: vec![File::open(&first).unwrap(), File::open(&second).unwrap()],
            starts: vec![0, FIRST.len() as u64],
            lengths: vec![FIRST.len() as u64, SECOND.len() as u64],
            bases: vec![0, 0],
            patches: Vec::new(),
            tail_start: None,
            tail: Vec::new(),
            position: 0,
            total: (FIRST.len() + SECOND.len()) as u64,
        };
        (dir, reader)
    }

    #[test]
    fn read_crosses_the_tail_start_without_touching_replaced_bytes() {
        let (_dir, mut reader) = fixture();
        let tail = b"<wide-metadata-tail>".to_vec();
        reader.install_tail(15, tail.clone()).unwrap();
        assert_eq!(reader.total, 15 + tail.len() as u64);

        // 15 落在第二卷中间：跨边界读取只能读第二卷 5 字节，其后全部来自内存尾部。
        let mut buf = [0_u8; 12];
        reader.seek(SeekFrom::Start(10)).unwrap();
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..5], b"abcde");
        assert_eq!(&buf[5..], &tail[..7]);
        // 被替换的物理字节（b"fghij"）绝不能混进结果。
        assert!(!buf.windows(5).any(|window| window == b"fghij"));
    }

    #[test]
    fn read_from_the_start_uses_the_longer_replacement_tail() {
        let (_dir, mut reader) = fixture();
        let tail = b"0123456789ABCDEFGHIJ".to_vec();
        reader.install_tail(16, tail.clone()).unwrap();
        assert_eq!(reader.total, 16 + tail.len() as u64);

        let mut all = Vec::new();
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(&all[..16], b"0123456789abcdef");
        assert_eq!(&all[16..], tail.as_slice());
    }

    #[test]
    fn seek_end_and_total_follow_a_shorter_replacement_tail() {
        let (_dir, mut reader) = fixture();
        let tail = b"XYZ".to_vec();
        reader.install_tail(15, tail).unwrap();

        // 替代尾部更短：总长与 End 定位都要缩短到 18。
        assert_eq!(reader.total, 18);
        assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), 18);
        assert_eq!(reader.seek(SeekFrom::End(-2)).unwrap(), 16);

        let mut buf = [0_u8; 2];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"YZ");
        assert_eq!(reader.read(&mut buf).unwrap(), 0, "总长之后不再有数据");

        // 单次读取恰好跨过尾部起点：物理只读一个字节，其余来自内存尾部。
        let mut cross = [0_u8; 4];
        reader.seek(SeekFrom::Start(14)).unwrap();
        reader.read_exact(&mut cross).unwrap();
        assert_eq!(&cross, b"eXYZ");

        // 从跨边界处一直读到末尾，长度必须停在新总长，不能泄出被替换的物理字节。
        let mut rest = Vec::new();
        reader.seek(SeekFrom::Start(14)).unwrap();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest.as_slice(), b"eXYZ".as_slice());

        reader.seek(SeekFrom::Start(19)).unwrap();
        assert_eq!(reader.read(&mut cross).unwrap(), 0);
    }

    #[test]
    fn reclaim_refuses_ranges_at_or_past_the_memory_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.zip");
        std::fs::write(&path, vec![0_u8; 32]).unwrap();
        let source = Source {
            volumes: vec![Volume {
                file: File::open(&path).unwrap(),
                path,
                identity: (1, 2),
                real_len: 32,
                skip: 0,
                virtual_start: 0,
            }],
            layout: Layout::Single,
            len: 32,
            protected: OnceLock::new(),
        };
        assert_eq!(source.reclaimable(0, 22).unwrap(), 0);
        source.protected.set(20).unwrap();
        let error = source.reclaimable(0, 22).unwrap_err();
        assert!(format!("{error:#}").contains("受保护"), "{error:#}");
        assert_eq!(source.reclaimable(0, 20).unwrap(), 0);
    }

    /// 单卷虚拟读取器：把自造样本写成临时文件，只通过虚拟偏移读取。
    fn single_reader(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> Reader {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let len = bytes.len() as u64;
        Reader {
            handles: vec![File::open(&path).unwrap()],
            starts: vec![0],
            lengths: vec![len],
            bases: vec![0],
            patches: Vec::new(),
            tail_start: None,
            tail: Vec::new(),
            position: 0,
            total: len,
        }
    }

    /// 自造一条 Stored 小文件、带 Zip64 EOCD 与定位记录的 ZIP。
    ///
    /// `sentinels` 为真时普通 EOCD 写全哨兵；为假时写 32 位真值，即
    /// Bandizip 那类“有定位记录但普通 EOCD 不置哨兵”的卷。
    fn craft_zip64(sentinels: bool) -> Vec<u8> {
        let name = b"a.txt";
        let data = b"hello\n";
        let crc = {
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(data);
            hasher.finalize()
        };
        let mut out = Vec::new();

        // 本地文件头与数据。
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&45_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);

        // 中央目录项，偏移与大小都写 32 位真值。
        let cd_offset = u32::try_from(out.len()).unwrap();
        out.extend_from_slice(b"PK\x01\x02");
        out.extend_from_slice(&45_u16.to_le_bytes());
        out.extend_from_slice(&45_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(name);
        let cd_size = u32::try_from(out.len()).unwrap() - cd_offset;

        // Zip64 EOCD。
        let eocd64_offset = u64::try_from(out.len()).unwrap();
        out.extend_from_slice(b"PK\x06\x06");
        out.extend_from_slice(&44_u64.to_le_bytes());
        out.extend_from_slice(&45_u16.to_le_bytes());
        out.extend_from_slice(&45_u16.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&1_u64.to_le_bytes());
        out.extend_from_slice(&1_u64.to_le_bytes());
        out.extend_from_slice(&u64::from(cd_size).to_le_bytes());
        out.extend_from_slice(&u64::from(cd_offset).to_le_bytes());

        // 定位记录。
        out.extend_from_slice(b"PK\x06\x07");
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&eocd64_offset.to_le_bytes());
        out.extend_from_slice(&1_u32.to_le_bytes());

        // 普通 EOCD：要么全哨兵，要么全 32 位真值。
        out.extend_from_slice(b"PK\x05\x06");
        if sentinels {
            out.extend_from_slice(&[0xFF_u8; 16]);
        } else {
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&1_u16.to_le_bytes());
            out.extend_from_slice(&1_u16.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
        }
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }

    #[test]
    fn zip64_locator_without_sentinels_opens_as_a_single_volume() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = craft_zip64(false);
        let mut reader = single_reader(&dir, "small64.zip", &bytes);

        // 定位记录存在而普通 EOCD 全是真值：接受这一种常见 ZIP64。
        verify_container(&mut reader, bytes.len() as u64).unwrap();
        assert_eq!(reader.patches.len(), 1, "只为 zip 读取器补哨兵");
        assert_eq!(reader.patches[0].0, bytes.len() as u64 - 22 + 8);
        assert_eq!(reader.patches[0].1.len(), 12);

        let mut zip = zip::ZipArchive::new(reader).unwrap();
        assert_eq!(zip.offset(), 0);
        assert_eq!(zip.len(), 1);
        let mut entry = zip.by_index(0).unwrap();
        let mut content = Vec::new();
        entry.read_to_end(&mut content).unwrap();
        assert_eq!(content, b"hello\n");
    }

    #[test]
    fn plain_eocd_conflicting_with_the_zip64_truth_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = craft_zip64(false);
        let eocd = bytes.len() - EOCD_FIXED;
        // 只把普通 EOCD 的总条目数改成 2，Zip64 记录仍是真值 1。
        bytes[eocd + 10..eocd + 12].copy_from_slice(&2_u16.to_le_bytes());
        let mut reader = single_reader(&dir, "conflict.zip", &bytes);

        let error = verify_container(&mut reader, bytes.len() as u64).unwrap_err();
        assert!(format!("{error:#}").contains("总条目数"), "{error:#}");
        assert!(reader.patches.is_empty(), "校验失败后不留任何补丁");
    }

    #[test]
    fn zip64_locator_pointing_at_the_wrong_offset_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = craft_zip64(false);
        let locator = bytes.len() - EOCD_FIXED - ZIP64_LOCATOR_LEN as usize;
        // 定位记录指向文件开头：那里没有 Zip64 EOCD，必须拒绝且不回退。
        bytes[locator + 8..locator + 16].copy_from_slice(&0_u64.to_le_bytes());
        let mut reader = single_reader(&dir, "pointer.zip", &bytes);

        let error = verify_container(&mut reader, bytes.len() as u64).unwrap_err();
        assert!(format!("{error:#}").contains("定位记录指向"), "{error:#}");
    }
}
