#![cfg(all(windows, feature = "gui"))]
//! 分卷 ZIP 回收式解压的真实回归测试。
//!
//! 所有样本都在用例自己的临时目录里现场生成：确定性、不可压缩的数据，
//! Stored 与 Deflate 混合、带子目录，再按 1 MiB 左右切成 `.zip.001` / `.zip.002` …
//! （另一组使用 Bandizip 的 `.z01` … `.zip` 形态，文件数据天然跨卷）。
//! 用例只操作自己创建的文件；真实样本仅在 `#[ignore]` 用例里先复制到全新的
//! 独立临时目录，再对副本执行回收。

use newzip::reclaim::{run, run_volumes, volume_paths};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

/// 分片长度。用例只要求各卷等长（最后一卷除外）。
const VOLUME_SIZE: usize = 1024 * 1024;
/// 恢复清单的公共前缀；具体名称由实现决定，用例只按前缀识别。
const MANIFEST_PREFIX: &str = ".newzip-recovery";
/// 放在第一个 Stored 条目载荷开头的唯一标记，用来定位并破坏它的数据区。
const ALPHA_MARKER: &[u8] = b"NEWZIP-VOLUME-ALPHA-MARKER/0123456789";

/// 一份文件的原始期望内容（相对路径、字节、是否 Stored）。
type Payload = (&'static str, Vec<u8>, bool);
type Payloads = Vec<Payload>;

/// 目录树快照节点，只用于“前后完全相等”的比较。
#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir,
    File(Vec<u8>),
    Other,
}

/// 一套自建分卷样本。
struct Fixture {
    payloads: Payloads,
    volumes: Vec<PathBuf>,
    first: PathBuf,
}

/// 确定性、不可压缩的伪随机字节。
fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// 四个文件：Stored + Deflate 混合、含两级子目录，总长约 4.8 MiB。
fn payloads() -> Payloads {
    let mut payloads: Payloads = [
        (
            "alpha.bin",
            1_700_000_usize,
            true,
            0x9E37_79B9_7F4A_7C15_u64,
        ),
        ("deep/beta.bin", 1_500_000, false, 0xD1B5_4A32_D192_ED03),
        (
            "deep/nested/gamma.txt",
            700_000,
            false,
            0xA24B_AED4_963E_E407,
        ),
        (
            "deep/nested/delta.bin",
            900_000,
            true,
            0x2545_F491_4F6C_DD1D,
        ),
    ]
    .into_iter()
    .map(|(name, len, stored, seed)| (name, pseudo_random(seed, len), stored))
    .collect();
    payloads[0].1[..ALPHA_MARKER.len()].copy_from_slice(ALPHA_MARKER);
    payloads
}

/// 五个 32 KiB 的小条目：按 32 KiB 分片后每一卷都装不下一个完整 64 KiB 块。
fn tiny_payloads() -> Payloads {
    const NAMES: [&str; 5] = ["a.bin", "b.bin", "c.bin", "d.bin", "e.bin"];
    NAMES
        .iter()
        .enumerate()
        .map(|(index, name)| {
            (
                *name,
                pseudo_random(0x51ED_2701_u64.wrapping_add(index as u64), 32 * 1024),
                true,
            )
        })
        .collect()
}

/// 在内存里生成一个标准 ZIP（目录条目 + 四个文件）。
fn build_zip(payloads: &[Payload]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.add_directory("deep/", stored).unwrap();
        zip.add_directory("deep/nested/", stored).unwrap();
        for (name, data, is_stored) in payloads {
            zip.start_file(*name, if *is_stored { stored } else { deflated })
                .unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

/// 按 1 MiB 切成 `<stem>.001`、`<stem>.002` …（`stem` 以 `.zip` 结尾）。
fn write_numeric(dir: &Path, stem: &str, bytes: &[u8]) -> Vec<PathBuf> {
    write_numeric_sized(dir, stem, bytes, VOLUME_SIZE)
}

/// 按任意分片长度切分；用于刻意制造非 64 KiB 整数倍的卷长。
fn write_numeric_sized(dir: &Path, stem: &str, bytes: &[u8], size: usize) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for (position, chunk) in bytes.chunks(size).enumerate() {
        let path = dir.join(format!("{stem}.{:03}", position + 1));
        fs::write(&path, chunk).unwrap();
        paths.push(path);
    }
    assert!(paths.len() > 1, "样本必须跨多个分卷");
    paths
}

/// 按 Bandizip 形态切成 `<stem>.z01` … `<stem>.zip`（尾卷是 `.zip`）。
fn write_bandizip(dir: &Path, stem: &str, bytes: &[u8]) -> Vec<PathBuf> {
    let total = bytes.chunks(VOLUME_SIZE).count();
    assert!(total > 1, "样本必须跨多个分卷");
    let mut paths = Vec::with_capacity(total);
    for (position, chunk) in bytes.chunks(VOLUME_SIZE).enumerate() {
        let path = if position + 1 == total {
            dir.join(format!("{stem}.zip"))
        } else {
            dir.join(format!("{stem}.z{:02}", position + 1))
        };
        fs::write(&path, chunk).unwrap();
        paths.push(path);
    }
    paths
}

fn fixture(root: &Path) -> Fixture {
    let payloads = payloads();
    let bytes = build_zip(&payloads);
    let volumes = write_numeric(root, "bundle.zip", &bytes);
    let first = volumes[0].clone();
    Fixture {
        payloads,
        volumes,
        first,
    }
}

/// 只比较分卷文件名序列，避免依赖实现返回路径的规范化形式。
fn volume_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
        })
        .collect()
}

/// 目录树内容快照（目录、普通文件字节、其它类型）。
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Node> {
    let mut tree = BTreeMap::new();
    if root.exists() {
        collect_tree(root, Path::new(""), &mut tree);
    }
    tree
}

fn collect_tree(root: &Path, relative: &Path, tree: &mut BTreeMap<PathBuf, Node>) {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(root.join(relative))
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let child = relative.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path).unwrap();
        if metadata.is_dir() {
            tree.insert(child.clone(), Node::Dir);
            collect_tree(root, &child, tree);
        } else if metadata.is_file() {
            tree.insert(child, Node::File(fs::read(&path).unwrap()));
        } else {
            tree.insert(child, Node::Other);
        }
    }
}

/// 成功回收后目标目录应有的完整内容。
fn expected_tree(payloads: &[Payload]) -> BTreeMap<PathBuf, Node> {
    let mut tree = BTreeMap::new();
    let deep = PathBuf::from("deep");
    tree.insert(deep.clone(), Node::Dir);
    tree.insert(deep.join("nested"), Node::Dir);
    for (name, data, _) in payloads {
        tree.insert(PathBuf::from(*name), Node::File(data.clone()));
    }
    tree
}

/// 目标目录根部的恢复清单（按公共前缀识别，忽略目录）。
fn find_manifest(dest: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dest).ok()?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(MANIFEST_PREFIX) && entry.path().is_file() {
            return Some(entry.path());
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 跑到第一项真正完成、并观察到实际回收字节后立刻取消，返回
/// `(取消时已回收字节, 总文件数)`。取消必须让 `run_volumes` 报错而不是成功收尾。
fn cancel_after_first(first: &Path, approved: &[PathBuf], dest: &Path) -> (u64, usize) {
    let cancel = AtomicBool::new(false);
    let mut released = 0_u64;
    let mut total = 0_usize;
    let mut triggered = false;
    let outcome = run_volumes(
        first,
        approved,
        dest,
        false,
        &cancel,
        |completed, files, freed| {
            println!("回收进度：{completed}/{files} 项，已实际释放 {freed} 字节");
            total = files;
            if !triggered && completed > 0 && freed > 0 {
                triggered = true;
                released = freed;
                cancel.store(true, Ordering::SeqCst);
            }
        },
    );
    assert!(triggered, "进度回调没有报告已完成项或实际回收字节");
    assert!(
        outcome.is_err(),
        "取消后 run_volumes 必须报错；成功返回意味着分卷已经被删除"
    );
    (released, total)
}

#[test]
fn cancel_keeps_volumes_manifest_and_outputs_then_resume_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);
    let dest = root.join("out");
    assert_eq!(
        volume_names(&volume_paths(fixture.first.as_path()).unwrap()),
        volume_names(&fixture.volumes)
    );

    let (released, total) = cancel_after_first(fixture.first.as_path(), &fixture.volumes, &dest);
    assert!(released > 0, "第一项完成后必须已经回收出实际字节");
    assert!(total >= fixture.payloads.len(), "进度总数应覆盖全部文件");

    // 取消后：所有分卷名、恢复清单和已完成输出都还在。
    for volume in &fixture.volumes {
        assert!(volume.is_file(), "取消后分卷 {} 不应消失", volume.display());
    }
    assert_eq!(
        volume_names(&volume_paths(fixture.first.as_path()).unwrap()),
        volume_names(&fixture.volumes),
        "取消后仍应能发现全部分卷"
    );
    let manifest = find_manifest(&dest).expect("取消后必须保留恢复清单");
    assert!(manifest.is_file());
    let alpha = fs::read(dest.join("alpha.bin")).unwrap();
    assert_eq!(alpha, fixture.payloads[0].1, "取消后已完成输出必须正确");

    // 续解：逐文件核对，然后分卷与清单必须全部按句柄删除。
    let cancel = AtomicBool::new(false);
    let mut steps: Vec<(usize, usize, u64)> = Vec::new();
    let outcome = run_volumes(
        fixture.first.as_path(),
        &fixture.volumes,
        &dest,
        true,
        &cancel,
        |completed, files, freed| steps.push((completed, files, freed)),
    );
    assert!(outcome.is_ok(), "续解应成功，实际结果: {:?}", outcome.err());
    assert!(!steps.is_empty(), "续解也必须报告进度");
    assert!(
        steps
            .iter()
            .any(|(completed, files, _)| completed == files && *files >= fixture.payloads.len()),
        "续解进度应报告全部文件完成"
    );
    for (name, data, _) in &fixture.payloads {
        let path = dest.join(name);
        assert_eq!(
            fs::read(&path).unwrap(),
            *data,
            "输出 {} 与原始数据不一致",
            path.display()
        );
    }
    assert_eq!(
        fs::read(dest.join("alpha.bin")).unwrap(),
        alpha,
        "续解不得重写已完成的输出"
    );
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    for volume in &fixture.volumes {
        assert!(!volume.exists(), "成功后分卷 {} 必须删除", volume.display());
    }
    assert_eq!(snapshot(&dest), expected_tree(&fixture.payloads));
}

#[test]
fn resume_rejects_a_replaced_volume_with_identical_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);
    let dest = root.join("out");
    let _ = cancel_after_first(fixture.first.as_path(), &fixture.volumes, &dest);

    // 同一份数据换个新文件 ID：旧文件改名保留，ID 不会被复用。
    // 选一个取消时尚未被回收（字节完全没变）的卷，才能只暴露文件 ID 差异。
    let victim = fixture.volumes[2].clone();
    let extension = victim
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .unwrap_or_default();
    let kept = victim.with_extension(format!("{extension}.orig"));
    fs::rename(&victim, &kept).unwrap();
    fs::copy(&kept, &victim).unwrap();
    assert_eq!(fs::read(&victim).unwrap(), fs::read(&kept).unwrap());

    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        fixture.first.as_path(),
        &fixture.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "同一字节但不同文件 ID 的分卷必须被拒绝");
    assert_eq!(snapshot(root), before, "被拒绝的续解不得删除或改动任何文件");
}

#[test]
fn resume_rejects_a_missing_volume() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);
    let dest = root.join("out");
    let _ = cancel_after_first(fixture.first.as_path(), &fixture.volumes, &dest);

    let hidden = root.join("hidden-volume.part");
    fs::rename(&fixture.volumes[2], &hidden).unwrap();

    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        fixture.first.as_path(),
        &fixture.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "缺卷必须被拒绝");
    assert_eq!(snapshot(root), before, "缺卷被拒绝后不得删除或改动任何文件");
}

#[test]
fn resume_rejects_an_extra_volume_that_was_not_approved() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);
    let dest = root.join("out");
    let _ = cancel_after_first(fixture.first.as_path(), &fixture.volumes, &dest);

    // 批准之后磁盘上多出一卷：即使编号连续也必须拒绝。
    let extra = root.join(format!("bundle.zip.{:03}", fixture.volumes.len() + 1));
    fs::copy(&fixture.volumes[0], &extra).unwrap();

    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        fixture.first.as_path(),
        &fixture.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "未批准的额外分卷必须被拒绝");
    assert_eq!(
        snapshot(root),
        before,
        "拒绝未批准分卷时不得删除或改动任何文件"
    );
}

#[test]
fn empty_approval_is_rejected_without_creating_anything() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);
    let dest = root.join("out");
    let before = snapshot(root);

    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        fixture.first.as_path(),
        &[],
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "空批准列表必须被拒绝");
    assert_eq!(snapshot(root), before, "空批准不得改动任何分卷");
    assert!(!dest.exists(), "空批准不得创建目标目录");
}

#[test]
fn non_zip_numeric_entry_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    // 数字分片入口必须真的叫 `<name>.zip.001`；`plain.001` 只是普通数字分片名，
    // 不能当作 ZIP 卷组（非 `.zip.001` 形态必须拒绝）。
    let plain = write_numeric(root, "plain", &build_zip(&payloads()));
    assert!(
        volume_paths(plain[0].as_path()).is_err(),
        "缺少 .zip 的 .001 不是本功能的分卷入口"
    );

    // 单个纯 `.zip` 是合法的一组（只含它自己），但不能被误当成多卷。
    let single = root.join("single.zip");
    fs::write(&single, build_zip(&payloads())).unwrap();
    assert_eq!(volume_paths(&single).unwrap(), [single]);

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        plain[0].as_path(),
        &plain,
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "非 .zip.001 入口必须被拒绝");
    assert_eq!(snapshot(root), before, "拒绝入口时不得改动任何文件");
    assert!(!dest.exists());
}

#[test]
fn first_run_rejects_trailing_data_after_the_eocd() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut bytes = build_zip(&payloads());
    // zip crate 会忽略 EOCD 之后的数据；回收路径必须拒绝，否则会连同
    // 这段没有用户授权的内容一起回收并删除全部卷。
    bytes.extend_from_slice(b"NEWZIP-UNAUTHORIZED-TRAILING-DATA");
    let volumes = write_numeric(root, "bundle.zip", &bytes);
    let first = volumes[0].clone();

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(&first, &volumes, &dest, false, &cancel, |_, _, _| {});
    assert!(outcome.is_err(), "EOCD 之后另附数据必须被拒绝");
    assert_eq!(snapshot(root), before, "拒绝尾部数据时不得改动任何分卷");
    assert!(!dest.exists(), "拒绝尾部数据时不得创建目标目录");
}

#[test]
fn first_run_rejects_a_single_zip_with_trailing_data() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let single = root.join("single.zip");
    let mut bytes = build_zip(&payloads());
    bytes.extend_from_slice(b"NEWZIP-UNAUTHORIZED-TAIL");
    fs::write(&single, &bytes).unwrap();

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        &single,
        std::slice::from_ref(&single),
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "单卷 .zip 的尾部多余数据必须被拒绝");
    assert_eq!(snapshot(root), before, "拒绝单卷尾部数据时不得改动原包");
    assert!(!dest.exists(), "拒绝单卷尾部数据时不得创建目标目录");
}

#[test]
fn single_zip_still_reclaims_after_eocd_validation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let payloads = payloads();
    let single = root.join("bundle.zip");
    fs::write(&single, build_zip(&payloads)).unwrap();

    let dest = root.join("out");
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        &single,
        std::slice::from_ref(&single),
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(
        outcome.is_ok(),
        "合法单卷 ZIP 应能通过 EOCD 校验并回收: {:?}",
        outcome.err()
    );
    for (name, data, _) in &payloads {
        assert_eq!(fs::read(dest.join(name)).unwrap(), *data);
    }
    assert!(!single.exists(), "成功后单卷源包必须删除");
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
}

#[test]
fn sub_block_volumes_are_refused_before_any_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bytes = build_zip(&tiny_payloads());
    // 32 KiB 分片：每一卷本身都小于 64 KiB，卷内不可能存在完整块。
    let volumes = write_numeric_sized(root, "tiny.zip", &bytes, 32 * 1024);
    let first = volumes[0].clone();
    assert_eq!(
        volume_names(&volume_paths(&first).unwrap()),
        volume_names(&volumes)
    );

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(&first, &volumes, &dest, false, &cancel, |_, _, _| {});
    let error = outcome.expect_err("整组没有完整 64 KiB 块时必须报错");
    assert!(
        format!("{error:#}").contains("64 KiB"),
        "拒绝原因应是缺少完整块，实际为: {error:#}"
    );
    assert_eq!(snapshot(root), before, "被拒绝时不得改动任何分卷");
    assert!(!dest.exists(), "被拒绝时不得创建目标目录");
}

#[test]
fn unaligned_volume_lengths_still_release_blocks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut payloads = payloads();
    // 零长度条目（Stored、无数据）也必须能正常解出：它不参与整块计数，
    // 也绝不能让整组的回收误报或失败。
    payloads.push(("empty.txt", Vec::new(), true));
    let bytes = build_zip(&payloads);
    // 1_000_000 不是 64 KiB 的整数倍：每卷末尾都会剩一小段无法整块释放的尾巴，
    // 但卷内真正完整的块仍必须被释放，而不是拿虚拟全局偏移去凑跨卷的块。
    let volumes = write_numeric_sized(root, "bundle.zip", &bytes, 1_000_000);
    let first = volumes[0].clone();
    assert_eq!(
        volume_names(&volume_paths(&first).unwrap()),
        volume_names(&volumes)
    );

    let dest = root.join("out");
    let cancel = AtomicBool::new(false);
    let mut freed = 0_u64;
    let mut steps: Vec<(usize, usize, u64)> = Vec::new();
    let outcome = run_volumes(
        &first,
        &volumes,
        &dest,
        false,
        &cancel,
        |completed, files, released| {
            freed = released;
            steps.push((completed, files, released));
        },
    );
    assert!(
        outcome.is_ok(),
        "非对齐卷组的首次回收应成功: {:?}",
        outcome.err()
    );
    let reported = outcome.unwrap();
    assert!(reported > 0, "非对齐卷也必须正向释放至少一个完整块");
    assert_eq!(reported, freed, "进度里的累计释放量必须与返回值一致");
    assert!(
        steps.iter().any(|(completed, files, _)| completed == files),
        "进度应报告全部文件完成"
    );
    for (name, data, _) in &payloads {
        assert_eq!(
            fs::read(dest.join(name)).unwrap(),
            *data,
            "输出 {name} 与原始数据不一致"
        );
    }
    for volume in &volumes {
        assert!(!volume.exists(), "成功后分卷 {} 必须删除", volume.display());
    }
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    assert_eq!(snapshot(&dest), expected_tree(&payloads));
}

#[test]
fn first_run_rejects_a_fake_eocd_appended_at_the_tail() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut bytes = build_zip(&payloads());
    // 尾部再放一条全零 EOCD：它能通过签名与注释长度检查，但中央目录
    // 不会精确衔接，必须被拒绝而不是被当成真正的末尾记录。
    bytes.extend_from_slice(b"PK\x05\x06");
    bytes.extend_from_slice(&[0_u8; 18]);
    let volumes = write_numeric(root, "bundle.zip", &bytes);
    let first = volumes[0].clone();

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(&first, &volumes, &dest, false, &cancel, |_, _, _| {});
    assert!(outcome.is_err(), "伪装的末尾 EOCD 必须被拒绝");
    assert_eq!(snapshot(root), before, "拒绝伪装 EOCD 时不得改动任何分卷");
    assert!(!dest.exists(), "拒绝伪装 EOCD 时不得创建目标目录");
}

#[test]
fn first_run_rejects_an_extra_volume_that_was_not_approved() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);

    let extra = root.join(format!("bundle.zip.{:03}", fixture.volumes.len() + 1));
    fs::copy(&fixture.volumes[0], &extra).unwrap();

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        fixture.first.as_path(),
        &fixture.volumes,
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "首次运行发现未批准的额外卷时必须拒绝");
    assert_eq!(snapshot(root), before, "拒绝额外卷时不得改动或删除任何文件");
    assert!(!dest.exists(), "拒绝额外卷时不得创建目标目录");
}

#[test]
fn legacy_single_archive_run_never_deletes_a_volume_group() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bytes = build_zip(&payloads());
    let volumes = write_bandizip(root, "legacy", &bytes);
    assert_eq!(
        volume_names(&volume_paths(volumes[0].as_path()).unwrap()),
        volume_names(&volumes)
    );
    let last = volumes.last().unwrap().clone();
    assert!(
        last.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("zip")),
        "Bandizip 尾卷必须是 .zip"
    );

    let before = snapshot(root);
    let dest = root.join("legacy-out");
    let cancel = AtomicBool::new(false);
    let outcome = run(last.as_path(), &dest, false, &cancel, |_, _, _| {});
    assert!(
        outcome.is_err(),
        "旧单卷 run 不得把 .zip 尾卷当成完整压缩包并删除卷组"
    );
    let outcome = run(volumes[0].as_path(), &dest, false, &cancel, |_, _, _| {});
    assert!(outcome.is_err(), "旧单卷 run 只接受 .zip，必须拒绝 .z01");
    assert_eq!(snapshot(root), before, "失败的旧单卷调用不得改动分卷");
    assert!(!dest.exists());
}

#[test]
fn symlinked_volume_is_rejected_without_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = fixture(root);

    let link = fixture.volumes[1].clone();
    let moved = root.join("bundle.zip.002.moved");
    fs::rename(&link, &moved).unwrap();
    if std::os::windows::fs::symlink_file(&fixture.volumes[0], &link).is_err() {
        eprintln!("跳过链接用例：当前环境不允许创建符号链接");
        return;
    }
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        fixture.first.as_path(),
        &fixture.volumes,
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "分卷是符号链接时必须拒绝");
    assert_eq!(snapshot(root), before, "拒绝链接分卷时不得改动任何文件");
    assert!(!dest.exists());
}

#[test]
fn crc_mismatch_in_a_volume_does_not_touch_the_group() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let payloads = payloads();
    let mut bytes = build_zip(&payloads);
    let at = find_bytes(&bytes, ALPHA_MARKER).expect("找不到 alpha 数据标记");
    bytes[at + 13] ^= 0xA5;
    let volumes = write_numeric(root, "bundle.zip", &bytes);
    let first = volumes[0].clone();

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(&first, &volumes, &dest, false, &cancel, |_, _, _| {});
    assert!(outcome.is_err(), "Stored 条目 CRC 错误必须导致整组被拒绝");
    assert_eq!(snapshot(root), before, "CRC 错误不得改动任何分卷");
    assert!(!dest.exists(), "CRC 错误不得创建目标目录");
}

#[test]
fn corruption_in_a_later_volume_does_not_touch_the_group() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let payloads = payloads();
    let mut bytes = build_zip(&payloads);
    // 末 22 字节就是无注释的 EOCD；由它取出中央目录的精确起点。
    let eocd = bytes.len() - 22;
    assert_eq!(&bytes[eocd..eocd + 4], b"PK\x05\x06");
    let central = u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    assert_eq!(&bytes[central..central + 4], b"PK\x01\x02");
    let last_start = (bytes.chunks(VOLUME_SIZE).count() - 1) * VOLUME_SIZE;
    assert!(
        central >= last_start,
        "中央目录应落在最后一卷，才能验证后续卷损坏"
    );

    bytes[central] = 0;
    let volumes = write_numeric(root, "bundle.zip", &bytes);
    let first = volumes[0].clone();

    let dest = root.join("out");
    let before = snapshot(root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(&first, &volumes, &dest, false, &cancel, |_, _, _| {});
    assert!(outcome.is_err(), "后续卷中央目录损坏必须被拒绝");
    assert_eq!(snapshot(root), before, "后续卷损坏不得改动任何分卷");
    assert!(!dest.exists(), "后续卷损坏不得创建目标目录");
}

/// Bandizip 卷组排序键：`.z01` … `.zNN` 在前，尾卷 `.zip` 最后。
fn bandizip_key(path: &Path) -> (u8, u32) {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension == "zip" {
        return (1, 0);
    }
    let number = extension.strip_prefix('z').unwrap_or("");
    (0, number.parse().unwrap_or(u32::MAX))
}

/// 文件长度 + CRC-32，用来证明原 fixture 在整个用例里没有被改动。
fn fingerprint(path: &Path) -> (u64, u32) {
    let mut file = fs::File::open(path).unwrap();
    let mut buffer = vec![0_u8; 128 * 1024];
    let mut crc = crc32fast::Hasher::new();
    let mut total = 0_u64;
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        crc.update(&buffer[..read]);
        total += read as u64;
    }
    (total, crc.finalize())
}

/// 递归收集目标目录里的全部普通文件。
fn regular_files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect_files(root, &mut found);
    found
}

fn collect_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = entries.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_files(&path, found);
        } else if metadata.is_file() {
            found.push(path);
        }
    }
}

/// 把真实样本卷组复制到全新的独立目录，返回按原卷组顺序排列的副本路径。
fn copy_group(originals: &[PathBuf], directory: &Path) -> Vec<PathBuf> {
    fs::create_dir_all(directory).unwrap();
    let mut copies = Vec::with_capacity(originals.len());
    for original in originals {
        let target = directory.join(original.file_name().unwrap());
        fs::copy(original, &target).unwrap();
        copies.push(target);
    }
    copies
}

#[test]
#[ignore = "需要 NEWZIP_V8_FIXTURES 下真实的 Bandizip 卷组 game.z01…game.zip 与 input/ 原文件"]
fn reclaims_the_real_bandizip_volume_fixture() {
    let Some(root) = std::env::var_os("NEWZIP_V8_FIXTURES").map(PathBuf::from) else {
        eprintln!("跳过：未设置 NEWZIP_V8_FIXTURES");
        return;
    };
    let input = if root.join("input").is_dir() {
        root.join("input")
    } else {
        root.clone()
    };
    let names = ["alpha.bin", "beta.bin", "gamma.bin"];
    for name in names {
        assert!(
            input.join(name).is_file(),
            "缺少原文件 {}",
            input.join(name).display()
        );
    }

    let mut originals: Vec<PathBuf> = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let lower = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            lower.starts_with("game.z") || lower == "game.zip"
        })
        .collect();
    originals.sort_by_key(|path| bandizip_key(path.as_path()));
    assert!(originals.len() > 1, "未找到 game.z01…game.zip 卷组");
    assert!(bandizip_key(&originals[0]).0 == 0, "第一分卷必须是 .zNN");
    let originals_before: Vec<(u64, u32)> = originals
        .iter()
        .map(|path| fingerprint(path.as_path()))
        .collect();

    // 只把卷组复制到全新的独立临时目录，绝不对原 fixture 执行回收。
    let work = tempfile::tempdir().unwrap();
    let approved = copy_group(&originals, &work.path().join("volumes"));
    let first = approved[0].clone();
    assert_eq!(
        volume_names(&volume_paths(&first).unwrap()),
        volume_names(&approved)
    );

    // 第一轮：只回收第一项就主动取消。取消时必须有真实字节被释放，
    // 同时全部卷名、恢复清单和已完成输出都仍然保留。
    let dest = work.path().join("out");
    let (released, total) = cancel_after_first(&first, &approved, &dest);
    assert!(released > 0, "取消前必须已经实际释放字节");
    assert!(total >= names.len(), "进度总数应覆盖全部文件");
    for volume in &approved {
        assert!(volume.is_file(), "取消后分卷 {} 不应消失", volume.display());
    }
    assert_eq!(
        volume_names(&volume_paths(&first).unwrap()),
        volume_names(&approved),
        "取消后仍应能发现全部传统分卷"
    );
    let manifest = find_manifest(&dest).expect("取消后必须保留恢复清单");
    assert!(manifest.is_file(), "取消后恢复清单必须仍在");
    assert!(
        !regular_files(&dest).is_empty(),
        "取消后至少应有一个已完成输出"
    );

    // 保护 1：缺末卷 .zip 时续解必须失败，且不删除、不改动任何文件。
    let missing_root = work.path().join("missing-tail");
    let missing = copy_group(&originals, &missing_root.join("volumes"));
    let missing_dest = missing_root.join("out");
    let _ = cancel_after_first(&missing[0], &missing, &missing_dest);
    let missing_last = missing.last().unwrap().clone();
    fs::remove_file(&missing_last).unwrap();
    let before = snapshot(&missing_root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        &missing[0],
        &missing,
        &missing_dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "缺少尾卷 .zip 时必须拒绝续解");
    assert_eq!(
        snapshot(&missing_root),
        before,
        "缺末卷被拒绝后不得改动或删除任何文件"
    );

    // 保护 2：后续卷损坏（截短但卷名仍在）时续解同样必须失败且原样不动。
    let broken_root = work.path().join("broken-later");
    let broken = copy_group(&originals, &broken_root.join("volumes"));
    let broken_dest = broken_root.join("out");
    let _ = cancel_after_first(&broken[0], &broken, &broken_dest);
    let victim = broken.get(1).cloned().unwrap_or_else(|| broken[0].clone());
    let victim_bytes = fs::read(&victim).unwrap();
    let keep = victim_bytes.len().saturating_sub(1).max(1);
    fs::write(&victim, &victim_bytes[..keep]).unwrap();
    let before = snapshot(&broken_root);
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        broken.last().unwrap(),
        &broken,
        &broken_dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "后续卷损坏时必须拒绝续解");
    assert_eq!(
        snapshot(&broken_root),
        before,
        "后续卷损坏被拒绝后不得改动或删除任何文件"
    );

    // 从同一份取消现场的尾卷 .zip 显式续解，证明传统分卷可以续解。
    let tail = approved.last().unwrap().clone();
    let cancel = AtomicBool::new(false);
    let mut steps = Vec::new();
    let outcome = run_volumes(
        &tail,
        &approved,
        &dest,
        true,
        &cancel,
        |completed, files, freed| {
            println!("Bandizip 续解进度：{completed}/{files} 项，已释放 {freed} 字节");
            steps.push((completed, files, freed));
        },
    );
    assert!(outcome.is_ok(), "从尾卷显式续解失败: {:?}", outcome.err());
    assert!(!steps.is_empty(), "续解必须报告进度");
    assert!(
        steps
            .iter()
            .any(|(completed, files, _)| completed == files && *files >= names.len()),
        "续解进度应报告全部文件完成"
    );

    // 逐文件核对：目标里的每一个输出都必须在 input/ 中有同名原文件且字节完全一致。
    let outputs = regular_files(&dest);
    assert!(!outputs.is_empty(), "回收完成后没有任何输出");
    let mut seen: Vec<&str> = Vec::new();
    for path in &outputs {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_else(|| panic!("输出文件名不是 UTF-8: {}", path.display()));
        let expected = input.join(name);
        assert!(
            expected.is_file(),
            "输出 {name} 在 {} 中没有对应原文件",
            input.display()
        );
        assert_eq!(
            fs::read(path).unwrap(),
            fs::read(&expected).unwrap(),
            "输出 {name} 与原文件不一致"
        );
        seen.push(name);
    }
    for name in names {
        assert!(seen.contains(&name), "缺少输出 {name}");
    }
    for volume in &approved {
        assert!(
            !volume.exists(),
            "成功后复制出的分卷 {} 必须删除",
            volume.display()
        );
    }
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");

    for (original, before) in originals.iter().zip(&originals_before) {
        assert_eq!(
            &fingerprint(original),
            before,
            "原 fixture {} 被改动",
            original.display()
        );
    }
}

/// 崩溃子进程入口的触发开关。父测试只设置它和子进程 cwd，不传任何路径。
const CRASH_CHILD_ENV: &str = "NEWZIP_RECLAIM_VOLUMES_CRASH_CHILD";
/// 父进程用 `--exact` 运行的同一测试名。
const CRASH_CHILD_TEST: &str = "volumes_crash_child_entry";
/// 子进程崩溃约定的退出码。
const CRASH_EXIT: i32 = 79;
/// 子进程报告自建现场目录的标记行。
const CRASH_DIR_MARKER: &str = "NEWZIP-VOLUMES-CRASH-DIR=";

/// 子进程专用：只允许 `create_new`，绝不截断或覆盖任何既有文件。
fn write_new_numeric(dir: &Path, stem: &str, bytes: &[u8]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for (position, chunk) in bytes.chunks(VOLUME_SIZE).enumerate() {
        let path = dir.join(format!("{stem}.{:03}", position + 1));
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap_or_else(|error| panic!("子进程只能新建 {}: {error}", path.display()));
        file.write_all(chunk).expect("写入新建分卷");
        paths.push(path);
    }
    assert!(paths.len() > 1, "样本必须跨多个分卷");
    paths
}

/// 真正进程崩溃：入口不接受任何传入路径，只在父测试设置的 cwd 下新建随机
/// 子目录并在其中生成卷组；首项完成且已释放字节后直接 `process::exit(79)`。
#[test]
fn volumes_crash_child_entry() {
    if std::env::var_os(CRASH_CHILD_ENV).is_none() {
        eprintln!("跳过分卷崩溃子进程入口：{CRASH_CHILD_ENV} 未设置");
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    // 只新建全新子目录；父测试已把 cwd 换成本用例独占的临时目录。
    let fresh = tempfile::Builder::new()
        .prefix(".newzip-volumes-crash-")
        .tempdir_in(&cwd)
        .expect("子进程必须能在 cwd 下新建全新子目录");
    let dir = fresh.path().to_path_buf();
    let volumes = write_new_numeric(&dir, "bundle.zip", &build_zip(&payloads()));
    let dest = dir.join("out");
    println!("{CRASH_DIR_MARKER}{}", dir.display());
    std::io::stdout().flush().unwrap();

    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        &volumes[0],
        &volumes,
        &dest,
        false,
        &cancel,
        |completed, _, freed| {
            if completed > 0 && freed > 0 {
                println!("子进程首项回收完成，立即 process::exit({CRASH_EXIT})");
                let _ = std::io::stdout().flush();
                std::process::exit(CRASH_EXIT);
            }
        },
    );
    panic!(
        "子进程首项回收后未按预期退出: {:?}",
        outcome.map(|freed| (freed, fresh.path().display().to_string()))
    );
}

/// 父测试：启动同测试程序的精确子测试，断言其按约定退出码中断且全部卷、
/// 已完成输出与恢复清单都保留；再由本进程显式续解，逐字节核对并确认
/// 分卷与清单最终被清理。
#[test]
fn crash_after_first_volume_entry_then_resume_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("--nocapture")
        .arg(CRASH_CHILD_TEST)
        .current_dir(root)
        .env(CRASH_CHILD_ENV, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code(),
        Some(CRASH_EXIT),
        "子进程必须按约定 process::exit({CRASH_EXIT})；stdout={stdout}; stderr={stderr}"
    );

    let reported = stdout
        .lines()
        .find_map(|line| line.strip_prefix(CRASH_DIR_MARKER))
        .unwrap_or_else(|| panic!("子进程未报告自建现场目录；stdout={stdout}"));
    let dir = PathBuf::from(reported);
    assert!(
        dir.starts_with(root),
        "子进程现场必须位于本用例临时目录内: {}",
        dir.display()
    );

    let payloads = payloads();
    let first = dir.join("bundle.zip.001");
    let volumes = volume_paths(&first).unwrap();
    let dest = dir.join("out");
    for volume in &volumes {
        assert!(volume.is_file(), "崩溃后分卷 {} 必须保留", volume.display());
    }
    assert_eq!(
        volume_names(&volume_paths(&first).unwrap()),
        volume_names(&volumes),
        "崩溃后仍应能发现全部分卷"
    );
    let manifest = find_manifest(&dest).expect("崩溃后必须保留恢复清单");
    assert!(
        manifest.is_file(),
        "崩溃后恢复清单 {} 必须仍在",
        manifest.display()
    );
    let alpha = fs::read(dest.join("alpha.bin")).unwrap();
    assert_eq!(alpha, payloads[0].1, "崩溃后已完成输出必须正确");
    assert!(
        !dest.join("deep/beta.bin").exists(),
        "中断后不应存在尚未解出的后续条目"
    );

    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(&first, &volumes, &dest, true, &cancel, |_, _, _| {});
    assert!(outcome.is_ok(), "崩溃后续解失败: {:?}", outcome.err());
    for (name, data, _) in &payloads {
        let path = dest.join(name);
        assert_eq!(
            fs::read(&path).unwrap(),
            *data,
            "续解输出 {} 与原始数据不一致",
            path.display()
        );
    }
    assert_eq!(
        fs::read(dest.join("alpha.bin")).unwrap(),
        alpha,
        "续解不得重写已完成的输出"
    );
    for volume in &volumes {
        assert!(
            !volume.exists(),
            "续解成功后分卷 {} 必须删除",
            volume.display()
        );
    }
    assert!(!manifest.exists(), "续解成功后恢复清单必须删除");
    assert_eq!(snapshot(&dest), expected_tree(&payloads));
}
