use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use newzip::{create, extract, list, test};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn zip_options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

fn write_zip(archive: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
    let file = fs::File::create(archive)?;
    let mut writer = ZipWriter::new(file);
    for (name, data) in entries {
        if name.ends_with('/') {
            writer.add_directory(*name, zip_options())?;
        } else {
            writer.start_file(*name, zip_options())?;
            writer.write_all(data)?;
        }
    }
    writer.finish()?;
    Ok(())
}

/// Snapshot a directory tree: directories map to `None`, files to their bytes.
fn snapshot(root: &Path) -> Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path.strip_prefix(root)?.to_path_buf();
            if entry.file_type()?.is_dir() {
                out.insert(rel, None);
                walk(root, &path, out)?;
            } else {
                out.insert(rel, Some(fs::read(&path)?));
            }
        }
        Ok(())
    }

    let mut out = BTreeMap::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

fn assert_same_tree(expected: &Path, actual: &Path) -> Result<()> {
    let expected = snapshot(expected)?;
    let actual = snapshot(actual)?;
    let expected_names: BTreeSet<&PathBuf> = expected.keys().collect();
    let actual_names: BTreeSet<&PathBuf> = actual.keys().collect();
    assert_eq!(
        expected_names,
        actual_names,
        "directory entry sets differ between {} and {}",
        expected_names
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        actual_names
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (rel, content) in &expected {
        assert!(
            content == actual.get(rel).expect("entry checked above"),
            "content mismatch for {}",
            rel.display()
        );
    }
    Ok(())
}

fn build_source_tree(root: &Path) -> Result<Vec<u8>> {
    fs::create_dir_all(root.join("空目录"))?;
    fs::create_dir_all(root.join("嵌套/子目录"))?;
    fs::create_dir_all(root.join("嵌套/空目录"))?;
    fs::create_dir_all(root.join("嵌套/深层"))?;
    fs::write(root.join("中文.txt"), "顶层中文内容\n".as_bytes())?;
    fs::write(
        root.join("嵌套/子目录/文件.txt"),
        "深层中文内容\n".as_bytes(),
    )?;
    fs::write(
        root.join("嵌套/空目录/说明.txt"),
        "空目录里的中文\n".as_bytes(),
    )?;
    let binary: Vec<u8> = (0u16..=255)
        .map(|b| b as u8)
        .chain([0, 255, 10, 13, 0x7f])
        .collect();
    fs::write(root.join("嵌套/深层/数据.bin"), &binary)?;
    Ok(binary)
}

#[test]
fn roundtrip_contents_only_with_chinese_empty_dirs_and_binary() -> Result<()> {
    let tmp = TempDir::new()?;
    let src = tmp.path().join("input");
    fs::create_dir_all(&src)?;
    let binary = build_source_tree(&src)?;

    let archive = tmp.path().join("out.zip");
    create(&archive, &src)?;
    assert!(archive.is_file(), "create did not produce the archive");
    test(&archive)?;

    let entries = list(&archive)?;
    let sizes: BTreeMap<&str, u64> = entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.size))
        .collect();
    let names: BTreeSet<String> = entries
        .iter()
        .map(|entry| entry.name.trim_end_matches('/').replace('\\', "/"))
        .collect();

    for expected in [
        "中文.txt",
        "嵌套/子目录/文件.txt",
        "嵌套/空目录/说明.txt",
        "嵌套/深层/数据.bin",
        "空目录",
    ] {
        assert!(
            names.contains(expected),
            "missing entry {expected:?}; listed: {names:?}"
        );
    }
    assert!(
        !names
            .iter()
            .any(|name| name == "input" || name.starts_with("input/")),
        "archive must contain the input contents only, not the input folder; listed: {names:?}"
    );
    assert_eq!(
        sizes.get("嵌套/深层/数据.bin"),
        Some(&(binary.len() as u64)),
        "binary size mismatch in listing"
    );

    for jobs in [1usize, 4] {
        let dest = tmp.path().join(format!("extracted-{jobs}"));
        assert!(!dest.exists(), "destination must be new");
        extract(&archive, &dest, jobs)?;
        assert_same_tree(&src, &dest)?;
        assert!(
            dest.join("空目录").is_dir(),
            "empty directory was not restored with jobs={jobs}"
        );
    }

    Ok(())
}

#[test]
fn single_file_input_uses_basename_only() -> Result<()> {
    let tmp = TempDir::new()?;
    let source = tmp.path().join("单文件.txt");
    fs::write(&source, b"single file contents")?;
    let archive = tmp.path().join("single.zip");

    create(&archive, &source)?;
    let entries = list(&archive)?;
    assert_eq!(entries.len(), 1, "single file input must yield one entry");
    assert_eq!(entries[0].name, "单文件.txt");
    assert_eq!(entries[0].size, b"single file contents".len() as u64);

    let dest = tmp.path().join("single-out");
    extract(&archive, &dest, 4)?;
    assert_eq!(
        fs::read(dest.join("单文件.txt"))?,
        b"single file contents".as_slice()
    );
    Ok(())
}

#[test]
fn create_never_overwrites_an_existing_archive() -> Result<()> {
    let tmp = TempDir::new()?;
    let src = tmp.path().join("input");
    fs::create_dir_all(&src)?;
    build_source_tree(&src)?;

    let archive = tmp.path().join("existing.zip");
    fs::write(&archive, b"sentinel archive contents")?;
    assert!(
        create(&archive, &src).is_err(),
        "create must fail when the archive already exists"
    );
    assert_eq!(fs::read(&archive)?, b"sentinel archive contents".as_slice());
    Ok(())
}

#[test]
fn create_rejects_archive_inside_input_and_leaves_no_output() -> Result<()> {
    let tmp = TempDir::new()?;
    let src = tmp.path().join("input");
    fs::create_dir_all(src.join("嵌套"))?;
    fs::write(src.join("文件.txt"), b"data")?;

    let archive = src.join("嵌套/内部.zip");
    assert!(
        create(&archive, &src).is_err(),
        "create must reject an archive path inside the input tree"
    );
    assert!(
        !archive.exists(),
        "failed create must not leave an archive behind"
    );
    Ok(())
}

#[test]
fn extract_requires_new_destination_and_never_overwrites() -> Result<()> {
    let tmp = TempDir::new()?;
    let src = tmp.path().join("input");
    fs::create_dir_all(&src)?;
    fs::write(src.join("文件.txt"), b"new contents")?;
    let archive = tmp.path().join("data.zip");
    create(&archive, &src)?;

    let dest = tmp.path().join("existing-dest");
    fs::create_dir_all(&dest)?;
    fs::write(dest.join("keep.txt"), b"must be preserved")?;
    fs::write(dest.join("文件.txt"), b"old contents")?;
    let before = snapshot(&dest)?;

    assert!(
        extract(&archive, &dest, 4).is_err(),
        "extract must fail when the destination already exists"
    );
    assert_eq!(before, snapshot(&dest)?, "destination was modified");
    Ok(())
}

#[test]
fn extract_rejects_traversal_archive_without_leaving_outputs() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("unsafe.zip");
    write_zip(
        &archive,
        &[
            ("safe.txt", b"safe" as &[u8]),
            ("../escape.txt", b"escaped" as &[u8]),
            ("嵌套/../../escape2.txt", b"escaped" as &[u8]),
        ],
    )?;

    let dest = tmp.path().join("out");
    let result = extract(&archive, &dest, 4);
    assert!(
        result.is_err(),
        "extracting a traversal archive must fail, got success"
    );

    assert!(
        !tmp.path().join("escape.txt").exists(),
        "archive escaped the destination via ../escape.txt"
    );
    assert!(
        !tmp.path().join("escape2.txt").exists(),
        "archive escaped the destination via 嵌套/../../escape2.txt"
    );
    assert!(
        !dest.exists(),
        "failed extraction must not leave output at {}",
        dest.display()
    );

    let leftovers: Vec<PathBuf> = fs::read_dir(tmp.path())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()?;
    assert_eq!(
        leftovers,
        vec![archive.clone()],
        "failed extraction left unexpected outputs behind"
    );
    Ok(())
}

#[test]
fn test_accepts_valid_archives_and_rejects_corrupted_ones() -> Result<()> {
    let tmp = TempDir::new()?;
    let src = tmp.path().join("input");
    fs::create_dir_all(&src)?;
    fs::write(src.join("中文.txt"), "内容".as_bytes())?;
    let archive = tmp.path().join("valid.zip");
    create(&archive, &src)?;
    test(&archive)?;

    let bytes = fs::read(&archive)?;
    fs::write(&archive, &bytes[..bytes.len() / 2])?;
    assert!(
        test(&archive).is_err(),
        "test must reject a truncated archive"
    );
    Ok(())
}
