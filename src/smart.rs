//! 智能解压目标目录推断（纯计算，不触碰文件系统）。
//!
//! [`smart_destination`] 根据归档条目名给 NewZip「智能解压到此处」提供候选
//! **目录**（不是文件）：
//!
//! - 只有一个根项（单个根文件、单个根文件夹——含显式目录条目、空文件夹，
//!   或同一隐式目录树，例如 `docs/a.txt` + `docs/b.txt`）时，解压到归档
//!   所在目录，让解压结果与归档同级展开；
//! - 多个散落的根项时，解压到 `归档父目录/去掉最后一层扩展名后的包名`，
//!   避免把多个顶层条目直接铺到用户目录；`.tar.gz` / `.tar.xz` /
//!   `.tar.bz2` 视为复合后缀，只剥掉整段（`bundle.tar.gz` → `bundle`）。
//!
//! 拒绝：空归档、不安全条目名（交给 [`crate::safe_path`] 校验）、大小写
//! 冲突（含祖先目录拼写不一致）、同名文件夹与文件冲突、重复条目，以及不能
//! 作为目标目录名的包名（空、保留设备名、非法字符、尾部点/空格等）。
//!
//! 本模块不做任何路径的实际读写，所有拒绝都发生在计算阶段。
//!
//! # 上层约定（不可省略）
//!
//! 这里返回的只是候选目录。调用方（GUI）在真正解压前仍必须：
//!
//! 1. 把目标目录与磁盘上已有的文件树做冲突预览，由用户确认；
//! 2. 对已存在的同名文件/目录由用户选择覆盖、跳过或重命名；
//! 3. 绝不因为本模块返回了某个路径就自动覆盖或删除任何已有数据。
//!    本模块的返回值不构成"可以覆盖"的授权。

use anyhow::{Context, Result, anyhow};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// 需要整体剥掉的复合后缀（`foo.tar.gz` 的包名是 `foo` 而不是 `foo.tar`）。
const COMPOUND_SUFFIXES: [&str; 3] = [".tar.gz", ".tar.xz", ".tar.bz2"];

/// 推断智能解压的目标目录。
///
/// 返回目录路径；归档只有一个根项时返回归档所在目录，多个根项时返回
/// `父目录/包名`。仅做路径计算，不读也不写任何路径。条目不安全、出现
/// 冲突或包名不可用时返回错误，调用方应回退到让用户手动选择目录。
pub fn smart_destination(archive: &Path, entries: &[crate::Entry]) -> Result<PathBuf> {
    if entries.is_empty() {
        return Err(anyhow!("归档没有任何条目，无法推断智能解压目录"));
    }

    // 小写路径 -> 首次出现的原始拼写；用于检测大小写冲突（含祖先目录）。
    let mut spellings: BTreeMap<String, String> = BTreeMap::new();
    // 小写完整路径 -> 是否目录；只记录条目自身，用于同名文件夹/文件冲突。
    let mut kinds: BTreeMap<String, bool> = BTreeMap::new();
    // 顶层组件（小写），用来判断是否只有一个根项。
    let mut roots: BTreeSet<String> = BTreeSet::new();

    for entry in entries {
        let rel = crate::safe_path(&entry.name)
            .with_context(|| format!("归档条目路径不安全：{:?}", entry.name))?;
        let parts =
            normal_parts(&rel).with_context(|| format!("归档条目路径不安全：{:?}", entry.name))?;

        // 逐层登记路径及所有祖先目录的拼写。
        let mut prefix = String::new();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                prefix.push('/');
            }
            prefix.push_str(part);
            let key = prefix.to_lowercase();
            match spellings.get(&key) {
                Some(existing) if *existing != prefix => {
                    return Err(anyhow!(
                        "大小写冲突：{existing} 与 {prefix} 在大小写不敏感的文件系统上是同一路径"
                    ));
                }
                Some(_) => {}
                None => {
                    spellings.insert(key, prefix.clone());
                }
            }
        }

        let display = parts.join("/");
        let key = display.to_lowercase();
        let is_dir = entry.is_dir || entry.name.ends_with(['/', '\\']);
        if let Some(previous_is_dir) = kinds.get(&key) {
            return Err(if *previous_is_dir == is_dir {
                anyhow!("归档存在重复条目：{display}")
            } else {
                anyhow!("同名文件夹与文件冲突：{display}")
            });
        }
        kinds.insert(key.clone(), is_dir);
        if let Some(root) = key.split('/').next() {
            roots.insert(root.to_owned());
        }
    }

    // 所有条目的祖先目录，加上显式的目录条目。
    let mut directories: BTreeSet<String> = BTreeSet::new();
    for key in spellings.keys() {
        let mut cursor = key.as_str();
        while let Some(position) = cursor.rfind('/') {
            cursor = &cursor[..position];
            directories.insert(cursor.to_owned());
        }
    }
    for (key, is_dir) in &kinds {
        if *is_dir {
            directories.insert(key.clone());
        }
    }
    // 一个条目既是文件又是别的条目的上级目录 => 文件夹与文件同名冲突。
    for (key, is_dir) in &kinds {
        if !*is_dir && directories.contains(key) {
            let display = spellings.get(key).map_or(key.as_str(), String::as_str);
            return Err(anyhow!("同名文件夹与文件冲突：{display} 既是文件又是目录"));
        }
    }

    let parent = archive_parent(archive);
    if roots.len() <= 1 {
        return Ok(parent);
    }
    Ok(parent.join(package_base(archive)?))
}

/// 归档所在目录；纯相对文件名（无父目录）时回退到当前目录。
fn archive_parent(archive: &Path) -> PathBuf {
    match archive.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// 去掉扩展名（含 `.tar.*` 复合后缀）后的包名，并确认它可作为单层目录名。
fn package_base(archive: &Path) -> Result<String> {
    let name = archive
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow!("归档路径没有可用的文件名：{}", archive.display()))?;
    let lower = name.to_ascii_lowercase();
    let stripped = match COMPOUND_SUFFIXES
        .iter()
        .find(|suffix| lower.ends_with(*suffix))
    {
        Some(suffix) => &name[..name.len() - suffix.len()],
        None => Path::new(name)
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| anyhow!("无法从归档名去掉扩展名：{name}"))?,
    };
    if stripped.is_empty() {
        return Err(anyhow!("归档名去掉扩展名后为空，不能作为目标目录名"));
    }
    let rel = crate::safe_path(stripped)
        .with_context(|| format!("归档名去掉扩展名后不能作为目标目录名：{stripped}"))?;
    let mut components = rel.components();
    match (components.next(), components.next()) {
        // 必须恰好是一个普通路径段，且没有被清洗改写。
        (Some(Component::Normal(part)), None) if part == OsStr::new(stripped) => {}
        _ => return Err(anyhow!("非法目标基名：{stripped}")),
    }
    Ok(stripped.to_owned())
}

/// 把 [`crate::safe_path`] 的结果拆成普通路径段；理论上不会有别的成分，
/// 这里仍显式拒绝，避免日后 `safe_path` 放宽时静默接受。
fn normal_parts(rel: &Path) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            _ => return Err(anyhow!("路径包含非普通路径段")),
        }
    }
    if parts.is_empty() {
        return Err(anyhow!("路径没有任何有效路径段"));
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> crate::Entry {
        crate::Entry {
            name: name.to_owned(),
            size: 1,
            compressed_size: 1,
            method: "deflate".to_owned(),
            is_dir,
        }
    }

    fn file(name: &str) -> crate::Entry {
        entry(name, false)
    }

    fn dir(name: &str) -> crate::Entry {
        entry(name, true)
    }

    fn archive(name: &str) -> PathBuf {
        Path::new("work").join(name)
    }

    fn parent() -> PathBuf {
        PathBuf::from("work")
    }

    #[test]
    fn empty_archive_is_rejected() {
        assert!(smart_destination(&archive("one.zip"), &[]).is_err());
    }

    #[test]
    fn single_root_file_extracts_into_parent() {
        let entries = [file("readme.txt")];
        assert_eq!(
            smart_destination(&archive("one.zip"), &entries).unwrap(),
            parent()
        );
    }

    #[test]
    fn single_root_folder_extracts_into_parent() {
        let entries = [
            dir("photos/"),
            file("photos/a.jpg"),
            file("photos/sub/b.jpg"),
        ];
        assert_eq!(
            smart_destination(&archive("pics.zip"), &entries).unwrap(),
            parent()
        );
    }

    #[test]
    fn empty_folder_entry_extracts_into_parent() {
        let entries = [dir("empty")];
        assert_eq!(
            smart_destination(&archive("pics.zip"), &entries).unwrap(),
            parent()
        );
    }

    #[test]
    fn implicit_tree_extracts_into_parent() {
        let entries = [file("docs/readme.txt"), file("docs/img/logo.png")];
        assert_eq!(
            smart_destination(&archive("docs.zip"), &entries).unwrap(),
            parent()
        );
    }

    #[test]
    fn single_root_does_not_need_valid_package_name() {
        // 只有一个根项时不会生成包名目录，因此保留名归档名不影响结果。
        let entries = [dir("all")];
        assert_eq!(
            smart_destination(&archive("CON.zip"), &entries).unwrap(),
            parent()
        );
    }

    #[test]
    fn scattered_roots_use_package_name() {
        let entries = [file("readme.txt"), file("src/main.rs")];
        assert_eq!(
            smart_destination(&archive("my-tool-1.2.zip"), &entries).unwrap(),
            parent().join("my-tool-1.2")
        );
    }

    #[test]
    fn compound_suffixes_are_stripped() {
        let entries = [file("a.txt"), file("b.txt")];
        for (name, base) in [
            ("bundle.tar.gz", "bundle"),
            ("bundle.tar.xz", "bundle"),
            ("bundle.tar.bz2", "bundle"),
            ("BUNDLE.TAR.GZ", "BUNDLE"),
        ] {
            assert_eq!(
                smart_destination(&archive(name), &entries).unwrap(),
                parent().join(base),
                "{name}"
            );
        }
    }

    #[test]
    fn archive_without_extension_uses_full_name() {
        let entries = [file("a.txt"), file("b.txt")];
        assert_eq!(
            smart_destination(&archive("bundle"), &entries).unwrap(),
            parent().join("bundle")
        );
    }

    #[test]
    fn relative_archive_path_uses_current_directory() {
        let entries = [file("a.txt"), file("b.txt")];
        let target = smart_destination(Path::new("x.zip"), &entries).unwrap();
        assert!(target.ends_with("x"));
    }

    #[test]
    fn malicious_entries_are_rejected() {
        for bad in [
            "../evil.txt",
            "..\\evil.txt",
            "C:\\Windows\\evil.txt",
            "/etc/passwd",
            "a/../../b.txt",
            "con.txt",
            "trailing.",
            "nul",
        ] {
            let entries = [file(bad), file("ok.txt")];
            assert!(
                smart_destination(&archive("pkg.zip"), &entries).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn case_conflicts_are_rejected() {
        let flat = [file("A.txt"), file("a.txt")];
        assert!(smart_destination(&archive("pkg.zip"), &flat).is_err());
        let nested = [dir("Docs"), file("docs/readme.txt")];
        assert!(smart_destination(&archive("pkg.zip"), &nested).is_err());
    }

    #[test]
    fn folder_and_file_conflicts_are_rejected() {
        let nested = [file("data"), file("data/inner.txt")];
        assert!(smart_destination(&archive("pkg.zip"), &nested).is_err());
        let explicit = [file("data"), dir("data/")];
        assert!(smart_destination(&archive("pkg.zip"), &explicit).is_err());
    }

    #[test]
    fn duplicate_entries_are_rejected() {
        let entries = [file("a.txt"), file("a.txt")];
        assert!(smart_destination(&archive("pkg.zip"), &entries).is_err());
    }

    #[test]
    fn invalid_package_names_are_rejected() {
        let entries = [file("a.txt"), file("b.txt")];
        for name in ["CON.zip", "bad?.zip", "trailing..zip"] {
            assert!(
                smart_destination(&archive(name), &entries).is_err(),
                "{name}"
            );
        }
    }
}
