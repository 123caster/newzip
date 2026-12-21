use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_newzip");

fn newzip(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to spawn newzip")
}

fn expect_ok(dir: &Path, args: &[&str]) -> Output {
    let out = newzip(dir, args);
    assert!(
        out.status.success(),
        "expected success for {args:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn expect_fail(dir: &Path, args: &[&str]) -> Output {
    let out = newzip(dir, args);
    assert!(
        !out.status.success(),
        "expected failure for {args:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Parsed `list` output: (uncompressed size, entry name).
fn list_entries(dir: &Path, archive: &str) -> Vec<(u64, String)> {
    let out = expect_ok(dir, &["list", archive]);
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let (size, name) = line.split_once('\t').expect("expected size<TAB>name");
            (size.parse().expect("numeric size"), name.to_string())
        })
        .collect()
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().to_path_buf())
        .collect()
}

fn write_file(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, data).unwrap();
}

/// Build a ZIP with stored (uncompressed) entries so payload bytes are verbatim.
fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}

#[test]
fn create_list_test_extract_roundtrip_uses_relative_basenames() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    write_file(&d.join("in/a.txt"), b"alpha");
    write_file(&d.join("in/sub/b.bin"), &[1, 2, 3, 4, 5]);

    expect_ok(d, &["create", "out.zip", "in"]);
    assert_eq!(
        list_entries(d, "out.zip"),
        vec![
            (5, "a.txt".to_string()),
            (0, "sub/".to_string()),
            (5, "sub/b.bin".to_string()),
        ]
    );

    // A file input is stored under its basename, with no parent prefix.
    expect_ok(d, &["create", "single.zip", "in/a.txt"]);
    assert_eq!(
        list_entries(d, "single.zip"),
        vec![(5, "a.txt".to_string())]
    );

    expect_ok(d, &["test", "out.zip"]);
    expect_ok(d, &["extract", "out.zip", "dest", "--jobs", "4"]);

    assert_eq!(fs::read(d.join("dest/a.txt")).unwrap(), b"alpha".to_vec());
    assert_eq!(
        fs::read(d.join("dest/sub/b.bin")).unwrap(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(files_under(&d.join("dest")).len(), 2);
}

#[test]
fn list_and_test_read_only_archive_leave_bytes_unchanged() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    let payload = b"read-only payload";
    write_file(&d.join("src/data.txt"), payload);
    expect_ok(d, &["create", "ro.zip", "src"]);

    let archive = d.join("ro.zip");
    let original_perms = fs::metadata(&archive).unwrap().permissions();
    let mut perms = original_perms.clone();
    perms.set_readonly(true);
    fs::set_permissions(&archive, perms).unwrap();

    let before = fs::read(&archive).unwrap();

    assert_eq!(
        list_entries(d, "ro.zip"),
        vec![(payload.len() as u64, "data.txt".to_string())]
    );
    expect_ok(d, &["test", "ro.zip"]);

    assert_eq!(fs::read(&archive).unwrap(), before);

    fs::set_permissions(&archive, original_perms).unwrap();
}

#[test]
fn corrupted_stored_crc_fails_test_and_extract_without_leftovers() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    let payload: &[u8] = b"CRC-SENTINEL-PAYLOAD-0123456789";
    write_zip(&d.join("bad.zip"), &[("data.bin", payload)]);

    let archive = d.join("bad.zip");
    let bytes = fs::read(&archive).unwrap();
    let pos = bytes
        .windows(payload.len())
        .position(|w| w == payload)
        .expect("stored payload should appear verbatim in the archive");
    let mut corrupted = bytes.clone();
    corrupted[pos + payload.len() / 2] ^= 0xff;
    assert_eq!(corrupted.len(), bytes.len());
    fs::write(&archive, &corrupted).unwrap();

    expect_fail(d, &["test", "bad.zip"]);
    assert_eq!(
        fs::read_dir(d).unwrap().count(),
        1,
        "failed test must not create files"
    );
    expect_fail(d, &["extract", "bad.zip", "out", "--jobs", "2"]);

    assert!(
        files_under(&d.join("out")).is_empty(),
        "failed extract must not leave files behind"
    );
    assert_eq!(fs::read(&archive).unwrap(), corrupted);
}

#[test]
fn extract_rejects_out_of_range_jobs_and_keeps_archive_untouched() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    write_file(&d.join("in/one.txt"), b"jobs");
    expect_ok(d, &["create", "ok.zip", "in"]);

    let archive = d.join("ok.zip");
    let before = fs::read(&archive).unwrap();

    for jobs in ["0", "33"] {
        expect_fail(d, &["extract", "ok.zip", "dest", "--jobs", jobs]);
        assert_eq!(
            fs::read(&archive).unwrap(),
            before,
            "jobs={jobs} altered the archive"
        );
        assert!(
            files_under(&d.join("dest")).is_empty(),
            "jobs={jobs} must not extract anything"
        );
    }

    // The archive is still fully usable afterwards.
    expect_ok(d, &["test", "ok.zip"]);
    expect_ok(d, &["extract", "ok.zip", "dest-final", "--jobs", "1"]);
    assert_eq!(
        fs::read(d.join("dest-final/one.txt")).unwrap(),
        b"jobs".to_vec()
    );
}

#[test]
fn extract_rejects_case_insensitive_duplicate_paths() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();
    write_zip(
        &d.join("dup.zip"),
        &[
            ("A.txt", b"upper".as_slice()),
            ("a.txt", b"lower".as_slice()),
        ],
    );

    expect_fail(d, &["extract", "dup.zip", "out"]);
    assert!(
        files_under(&d.join("out")).is_empty(),
        "case-insensitive duplicate must not extract anything"
    );
}

#[test]
fn extract_rejects_file_prefix_conflicts_in_both_orders() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();

    let cases: [&[(&str, &[u8])]; 2] = [
        &[("a", b"file".as_slice()), ("a/b.txt", b"nested".as_slice())],
        &[("a/b.txt", b"nested".as_slice()), ("a", b"file".as_slice())],
    ];

    for (i, entries) in cases.iter().enumerate() {
        let archive = format!("prefix{i}.zip");
        let dest = format!("dest{i}");
        write_zip(&d.join(archive.as_str()), entries);

        expect_fail(
            d,
            &["extract", archive.as_str(), dest.as_str(), "--jobs", "1"],
        );
        assert!(
            files_under(&d.join(dest.as_str())).is_empty(),
            "prefix conflict case {i} must not extract anything"
        );
    }
}
