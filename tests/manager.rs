//! NewZip 0.4.0 管理器的黑盒集成测试。
//!
//! 这里只通过 `newzip` 库的公开入口操作真实的临时压缩包，不启动 GUI，也不改动
//! 任何全局用户设置。ZIP 用例自带夹具；7z / RAR 用例需要随包的官方 7z 引擎，
//! 标记为 `#[ignore]`，由验收人员把 `7z.exe` / `7z.dll` 复制到测试程序
//! （`current_exe`）同目录后手动执行。任何用例都不会执行压缩包内的文件。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use newzip::edit::Change;
use tempfile::tempdir;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::{CompressionMethod, ZipArchive};

/// 递归收集 `root` 下的文件相对路径（`/` 分隔），排序后返回。
fn collect_files(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &relative, out);
            } else {
                out.push(relative);
            }
        }
    }

    let mut files = Vec::new();
    walk(root, "", &mut files);
    files.sort();
    files
}

/// 用 `zip` crate 写一个测试夹具 ZIP，返回 NewZip 读到的条目列表。
fn write_fixture_zip(path: &Path, comment: &str, entries: &[(&str, &[u8])]) -> Vec<newzip::Entry> {
    let mut writer = ZipWriter::new(File::create(path).unwrap());
    if !comment.is_empty() {
        writer.set_comment(comment.to_string()).unwrap();
    }
    let dir_options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in entries {
        if name.ends_with('/') {
            writer.add_directory(*name, dir_options).unwrap();
        } else {
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
    }
    let _ = writer.finish().unwrap();
    newzip::list(path).unwrap()
}

/// 用标准 ZIP 读取器（“原始”工具）查看编辑后的包，验证互操作性。
struct ZipSnapshot {
    comment: String,
    dirs: BTreeSet<String>,
    files: BTreeMap<String, Vec<u8>>,
}

fn standard_zip_snapshot(path: &Path) -> ZipSnapshot {
    let mut archive = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let comment = String::from_utf8(archive.comment().to_vec()).unwrap();
    let mut dirs = BTreeSet::new();
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().into_owned();
        if entry.is_dir() {
            dirs.insert(name);
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        files.insert(name, data);
    }
    ZipSnapshot {
        comment,
        dirs,
        files,
    }
}

/// 管理器：局部解压多层 ZIP 的两个目录子集，保留包内路径且不写兄弟条目。
#[test]
fn selected_extract_keeps_paths_and_skips_siblings() {
    let td = tempdir().unwrap();
    let archive = td.path().join("多层夹具.zip");
    let fixture: &[(&str, &[u8])] = &[
        ("文档/", b""),
        ("文档/readme.txt", "第一层正文".as_bytes()),
        ("文档/子目录/", b""),
        ("文档/子目录/readme.txt", "第二层同名文件".as_bytes()),
        ("资料/", b""),
        ("资料/readme.txt", "未选中的兄弟".as_bytes()),
        ("资料/子目录/报告.md", "# 报告\n正文".as_bytes()),
        ("空目录/", b""),
        ("空目录/里层/", b""),
        ("根文件.txt", "根上的兄弟".as_bytes()),
        ("未选择/兄弟.txt", "另一个兄弟".as_bytes()),
    ];
    let entries = write_fixture_zip(&archive, "", fixture);

    let selected = [
        index_of(&entries, "文档/readme.txt"),
        index_of(&entries, "文档/子目录/readme.txt"),
        index_of(&entries, "资料/子目录/报告.md"),
    ];
    let dest = td.path().join("仅选中");
    newzip::extract_selected(&archive, &entries, &selected, &dest, None).unwrap();

    let mut expected = vec![
        "资料/子目录/报告.md".to_string(),
        "文档/readme.txt".to_string(),
        "文档/子目录/readme.txt".to_string(),
    ];
    expected.sort();
    assert_eq!(collect_files(&dest), expected);

    let contents: [(&str, &[u8]); 3] = [
        ("文档/readme.txt", "第一层正文".as_bytes()),
        ("文档/子目录/readme.txt", "第二层同名文件".as_bytes()),
        ("资料/子目录/报告.md", "# 报告\n正文".as_bytes()),
    ];
    for (name, data) in contents {
        assert_eq!(
            fs::read(dest.join(name)).unwrap(),
            data,
            "条目 {name} 内容不符"
        );
    }
    assert!(dest.join("文档").join("子目录").is_dir());
    assert!(dest.join("资料").join("子目录").is_dir());

    // 包内路径保留，但未选中的兄弟、空目录与根文件都不落盘。
    assert!(!dest.join("资料").join("readme.txt").exists());
    assert!(!dest.join("未选择").exists());
    assert!(!dest.join("根文件.txt").exists());
    assert!(!dest.join("空目录").exists());
    // 局部解压不修改原包，原包仍可整体校验。
    newzip::test(&archive).unwrap();
}

/// 管理器：改名、添加、评论、删除、新建目录后，用 test 与标准读取器互操作校验。
#[test]
fn edits_round_trip_with_test_and_standard_reader() {
    let td = tempdir().unwrap();
    let archive = td.path().join("编辑夹具.zip");
    let initial: &[(&str, &[u8])] = &[
        ("保留.txt", b"keep-original"),
        ("docs/old.txt", b"rename-me"),
        ("docs/other.txt", b"other-doc"),
        ("删除我.txt", b"delete-me"),
        ("zip验证/独立读取.txt", b"independent"),
    ];
    let _entries = write_fixture_zip(&archive, "初始注释", initial);
    assert_eq!(newzip::edit::comment(&archive).unwrap(), "初始注释");

    // 1) 同层改名：内容仍是原始字节，注释保持不变。
    let entries = newzip::list(&archive).unwrap();
    newzip::edit::apply(
        &archive,
        &entries,
        Change::Rename {
            from: "docs/old.txt".to_string(),
            to: "docs/new.txt".to_string(),
        },
    )
    .unwrap();
    let renamed = standard_zip_snapshot(&archive);
    assert_eq!(renamed.comment, "初始注释", "改名不应改动注释");
    assert_eq!(renamed.files.get("docs/new.txt").unwrap(), b"rename-me");
    assert_valid_zip(&archive);

    // 2) 添加本机文件到已有目录。
    let note = td.path().join("note.txt");
    fs::write(&note, b"added-note").unwrap();
    let entries = newzip::list(&archive).unwrap();
    newzip::edit::apply(
        &archive,
        &entries,
        Change::Add {
            dir: "docs".to_string(),
            paths: vec![note],
        },
    )
    .unwrap();
    assert_eq!(standard_zip_snapshot(&archive).comment, "初始注释");
    assert_valid_zip(&archive);

    // 3) 重写包注释（中文 UTF-8）。
    let entries = newzip::list(&archive).unwrap();
    newzip::edit::apply(
        &archive,
        &entries,
        Change::Comment("编辑后的中文注释".to_string()),
    )
    .unwrap();
    assert_eq!(newzip::edit::comment(&archive).unwrap(), "编辑后的中文注释");
    assert_valid_zip(&archive);

    // 4) 删除单个文件条目（不含后代）。
    let entries = newzip::list(&archive).unwrap();
    let deleted = index_of(&entries, "删除我.txt");
    newzip::edit::apply(&archive, &entries, Change::Delete(vec![deleted])).unwrap();
    assert_eq!(newzip::edit::comment(&archive).unwrap(), "编辑后的中文注释");
    assert_valid_zip(&archive);

    // 5) 新建目录条目；之后的编辑仍须保留注释。
    let entries = newzip::list(&archive).unwrap();
    newzip::edit::apply(&archive, &entries, Change::Mkdir("新建/空目录".to_string())).unwrap();
    assert_eq!(newzip::edit::comment(&archive).unwrap(), "编辑后的中文注释");

    // 标准 ZIP 读取器能完整读回，证明与原包格式互操作。
    newzip::test(&archive).unwrap();
    let snapshot = standard_zip_snapshot(&archive);
    assert_eq!(snapshot.comment, "编辑后的中文注释");
    assert!(snapshot.dirs.contains("新建/空目录/"));

    let expected: BTreeMap<String, Vec<u8>> = [
        ("保留.txt", &b"keep-original"[..]),
        ("docs/new.txt", &b"rename-me"[..]),
        ("docs/other.txt", &b"other-doc"[..]),
        ("docs/note.txt", &b"added-note"[..]),
        ("zip验证/独立读取.txt", &b"independent"[..]),
    ]
    .into_iter()
    .map(|(name, data)| (name.to_string(), data.to_vec()))
    .collect();
    assert_eq!(snapshot.files, expected);
    assert!(!snapshot.files.contains_key("docs/old.txt"));
    assert!(!snapshot.files.contains_key("删除我.txt"));

    // NewZip 自己的列表与标准读取器一致。
    let listed = newzip::list(&archive).unwrap();
    assert!(
        listed
            .iter()
            .any(|entry| entry.name == "新建/空目录/" && entry.is_dir)
    );
}

fn index_of(entries: &[newzip::Entry], name: &str) -> usize {
    entries
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("压缩包缺少条目 {name}"))
}

fn assert_valid_zip(archive: &Path) {
    newzip::test(archive).unwrap();
    let snapshot = standard_zip_snapshot(archive);
    assert!(!snapshot.files.is_empty());
}

/// 定位与 `current_exe` 同目录的官方 7z 引擎；缺失时给出可执行的提示。
fn engine_7z() -> PathBuf {
    let current = std::env::current_exe().expect("无法获取测试程序路径");
    let dir = current.parent().expect("测试程序没有父目录").to_path_buf();
    for name in ["7z.exe", "7z.dll"] {
        let path = dir.join(name);
        assert!(
            path.is_file(),
            "缺少 {name}：请把 7z.exe 与 7z.dll 复制到 {}（与测试程序 current_exe 同目录）后重新执行",
            dir.display()
        );
    }
    dir.join("7z.exe")
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| (index as u8).wrapping_mul(37).wrapping_add(seed))
        .collect()
}

/// 在独立临时目录里铺一棵含嵌套同名根条目的源树。
fn build_seven_tree(root: &Path) {
    for dir in ["alpha/nested", "beta/nested", "zz-last"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("alpha").join("root.txt"), pattern(4096, 1)).unwrap();
    fs::write(
        root.join("alpha").join("nested").join("root.txt"),
        pattern(65536, 2),
    )
    .unwrap();
    fs::write(root.join("beta").join("root.txt"), pattern(8192, 3)).unwrap();
    fs::write(
        root.join("beta").join("nested").join("root.txt"),
        pattern(16384, 4),
    )
    .unwrap();
    fs::write(
        root.join("zz-last").join("最后的文件.bin"),
        pattern(131072, 5),
    )
    .unwrap();
}

/// 用提供的 7z.exe 在 `cwd` 下创建一个 7z 包（可指定固实模式）。
fn create_seven_archive(exe: &Path, cwd: &Path, archive: &Path, solid: bool, items: &[&str]) {
    let mut command = Command::new(exe);
    command
        .current_dir(cwd)
        .arg("a")
        .arg("-t7z")
        .arg(if solid { "-ms=on" } else { "-ms=off" })
        .arg("-sccUTF-8")
        .arg("-bd")
        .arg("-y")
        .arg(archive)
        .stdin(Stdio::null());
    for item in items {
        command.arg(*item);
    }
    let output = command.output().expect("启动 7z.exe 创建测试压缩包失败");
    assert!(
        output.status.success(),
        "7z 创建 {} 失败（状态 {:?}）\nstdout: {}\nstderr: {}",
        archive.display(),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(archive.is_file(), "7z 未生成 {}", archive.display());
}

/// 只选中最后一个普通文件做局部解压，并与整包解压、单条读取逐字节对照。
///
/// 该函数假定 `work` 是独立临时目录；`full` / `selected` 都由本函数创建。
fn verify_selected_extract(archive: &Path, work: &Path) {
    let entries = newzip::list(archive).unwrap();
    let last = entries
        .iter()
        .rposition(|entry| !entry.is_dir)
        .unwrap_or_else(|| panic!("压缩包 {} 没有普通文件条目", archive.display()));
    let name = entries[last].name.clone();
    let size = entries[last].size;

    let full = work.join("full");
    newzip::extract(archive, &full, 1).unwrap();
    let whole = fs::read(full.join(name.as_str())).unwrap();
    let full_files = collect_files(&full);
    assert!(!full_files.is_empty(), "整包解压没有产出任何文件");

    let selected = work.join("selected");
    newzip::extract_selected(archive, &entries, &[last], &selected, None).unwrap();
    assert_eq!(
        collect_files(&selected),
        vec![name.clone()],
        "局部解压只应写出最后一个普通文件"
    );
    assert_eq!(
        fs::read(selected.join(name.as_str())).unwrap(),
        whole,
        "局部解压的字节与整包结果不一致"
    );

    let streamed = newzip::read_entry(archive, last, None, size).unwrap();
    assert_eq!(streamed, whole, "单条读取的字节与整包结果不一致");
    newzip::test(archive).unwrap();

    // 每个兄弟条目都不得出现在局部解压目录中。
    for sibling in &full_files {
        if *sibling == name {
            continue;
        }
        assert!(
            !selected.join(sibling.as_str()).exists(),
            "未选中的兄弟 {sibling} 被写到了 {}",
            selected.display()
        );
    }
}

/// 7z 外部引擎验收：固实与非固实各建一个包，只解压最后一个普通文件。
#[test]
#[ignore = "手动验收：需把 7z.exe 与 7z.dll 复制到测试程序 current_exe 同目录"]
fn seven_selected_extract_matches_full_for_solid_and_plain() {
    let engine = engine_7z();
    for (solid, archive_name) in [(true, "solid.7z"), (false, "plain.7z")] {
        let td = tempdir().unwrap();
        let source = td.path().join("src");
        build_seven_tree(&source);
        let archive = td.path().join(archive_name);
        create_seven_archive(
            &engine,
            &source,
            &archive,
            solid,
            &["alpha", "beta", "zz-last"],
        );
        assert_eq!(
            newzip::is_solid(&archive).unwrap(),
            solid,
            "样本 {} 的固实状态与创建参数不一致",
            archive.display()
        );
        let listed = newzip::list(&archive).unwrap();
        assert_eq!(
            listed.iter().filter(|entry| !entry.is_dir).count(),
            5,
            "7z 样本应包含 5 个普通文件"
        );
        verify_selected_extract(&archive, td.path());
    }
}

/// RAR 外部引擎验收：从 `NEWZIP_RAR_FIXTURES` 读取两个样本，只解压最后一个普通文件。
#[test]
#[ignore = "手动验收：需 7z.exe/7z.dll 与 NEWZIP_RAR_FIXTURES 指定的 RAR 样本"]
fn rar_selected_extract_matches_full_with_fixtures() {
    let _engine = engine_7z();
    let fixtures = std::env::var_os("NEWZIP_RAR_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            panic!("请设置环境变量 NEWZIP_RAR_FIXTURES，指向包含 rar_binary_data.rar 和 rar5_multiple_files_solid.rar 的目录")
        });
    for name in ["rar_binary_data.rar", "rar5_multiple_files_solid.rar"] {
        let archive = fixtures.join(name);
        assert!(archive.is_file(), "缺少 RAR 样本 {}", archive.display());
        let td = tempdir().unwrap();
        verify_selected_extract(&archive, td.path());
    }
}
