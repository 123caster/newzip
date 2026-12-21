#![cfg(all(windows, feature = "gui"))]
//! 真实 Bandizip 传统分卷 ZIP64 的回收式解压回归测试。
//!
//! 样本是受控的 5 卷组：`world.z01` … `world.z04`（每卷 1 GiB）加
//! `world.zip`（尾卷 1 056 722 字节）。尾卷里是 ZIP64 EOCD 定位记录、
//! ZIP64 EOCD 和两条中央目录记录；第一条目 `level.dat` 的压缩数据跨过
//! 前四卷，第二条目 `note.txt` 完全落在尾卷。
//!
//! 用例只读原始卷，从不修改或删除它们：先把固定命名的五个原始卷复制到
//! 工作区 `.work/v9` 下的全新临时目录，所有破坏性字段负测和回收都只对副本
//! 进行。每次负测只改副本尾卷的一个字段，验证整组被拒绝、目标目录不创建、
//! 副本卷组字节与元数据不变，然后重新从原始尾卷复制修复。正测从中间卷进入，
//! 首项完成且实际回收超过 4 000 000 000 字节后立即取消，再显式从尾卷续解。
//!
//! 所有文件哈希都用固定小缓冲区流式读取；原始卷组在复制前与全部完成后各
//! 计算一次 SHA256，证明原始样本前后完全一致。
//!
//! 另一个独立用例专门验证分块（streaming）回收：`level.dat` 的首个 16 MiB 块
//! 落盘后立即取消，再从尾卷显式续解，确认首个文件完成前已累计释放超过 4 GB。
//! 两个大样本用例共用同一把静态互斥锁串行执行，避免同时占用约 10 GiB 磁盘；
//! 两者都只读原始样本，所有破坏性操作只针对 `.work/v9` 下的临时副本。

use newzip::reclaim::{run_streaming_volumes, run_volumes, volume_paths};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

/// 受控样本的固定卷名，顺序即归档顺序。
const VOLUME_NAMES: [&str; 5] = [
    "world.z01",
    "world.z02",
    "world.z03",
    "world.z04",
    "world.zip",
];
/// 前四卷各自长度。
const VOLUME_SIZE: u64 = 1024 * 1024 * 1024;
/// 尾卷长度（由样本实测固定）。
const TAIL_LEN: u64 = 1_056_722;
/// 尾卷内中央目录起点。
const CD_START: usize = 0x0010_1eef;
/// 第一条中央目录记录长度（`level.dat` + ZIP64 extra）。
const FIRST_CD_LEN: usize = 75;
/// 第二条中央目录记录长度（`note.txt`，无 extra）。
const SECOND_CD_LEN: usize = 54;
/// 尾卷内 ZIP64 EOCD 起点。
const ZIP64_EOCD_AT: usize = 0x0010_1f70;
/// ZIP64 EOCD 的 size 字段值。
const ZIP64_EOCD_BODY: usize = 44;
/// ZIP64 EOCD 定位记录起点。
const LOCATOR_AT: usize = ZIP64_EOCD_AT + 12 + ZIP64_EOCD_BODY;
/// 普通 EOCD 起点。
const EOCD_AT: usize = LOCATOR_AT + 20;
/// 定位记录声明的总卷数。
const TOTAL_DISKS: u32 = 5;
/// 第二条目所在的磁盘号（尾卷）。
const SECOND_DISK_START: u16 = 4;

const CENTRAL_SIG: u32 = 0x0201_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const EOCD_SIG: u32 = 0x0605_4b50;

/// `level.dat` 的原始长度与 SHA256。
const LEVEL_SIZE: u64 = 4_296_015_923;
const LEVEL_SHA: &str = "A588210BB8DA3C0B0F2D79DD1A1FB3F857BD3912126A97726991107F594E54BA";
/// `note.txt` 的原始长度与 SHA256。
const NOTE_SIZE: u64 = 7_767;
const NOTE_SHA: &str = "B05F498184C89A8B83C7FAC940576E92E19C8F2F92BC0A19A95B787658CBD7C5";
/// 恢复清单公共前缀；具体名称由实现决定。
const MANIFEST_PREFIX: &str = ".newzip-recovery";
/// 流式读取/哈希的固定缓冲区。
const READ_BUF: usize = 128 * 1024;
/// 分块回收的单块大小，与实现的 16 MiB 块边界一致。
const CHUNK_LEN: u64 = 16 * 1024 * 1024;
/// 首块落盘后必须观察到的真实释放下限（15 MiB）。
const FIRST_CHUNK_MIN_RELEASE: u64 = 15 * 1024 * 1024;
/// 续解时首个文件完成前应累计释放的下限（4 GB）。
const RESUME_MIN_RELEASE: u64 = 4_000_000_000;
/// `level.dat` 的分块临时文件固定名称（条目下标 0）。
const FIRST_PART_NAME: &str = ".newzip-part-0";

/// 两个约 5 GiB 的大样本用例共用同一把静态互斥锁：同一测试二进制里的用例默认
/// 并行运行，串行后才不会同时复制卷组并写出 4 GB 输出。
static LARGE_SAMPLE_LOCK: Mutex<()> = Mutex::new(());

/// 取大样本锁；某个用例先失败污染锁时仍继续，避免另一个用例被连带跳过。
fn lock_large_sample() -> MutexGuard<'static, ()> {
    LARGE_SAMPLE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 每卷的轻量状态：长度、实际磁盘占用、最后修改时间。
#[derive(Debug, PartialEq, Eq)]
struct VolumeState {
    len: u64,
    allocated: u64,
    modified: SystemTime,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCompressedFileSizeW(file_name: *const u16, file_size_high: *mut u32) -> u32;
    fn SetLastError(error_code: u32);
}

/// 查询文件在磁盘上实际占用的字节数；挖空后的稀疏区间会从这里消失。
fn allocated(path: &Path) -> u64 {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut high = 0_u32;
    let low = unsafe {
        SetLastError(0);
        GetCompressedFileSizeW(wide.as_ptr(), &mut high)
    };
    if low == u32::MAX {
        let error = io::Error::last_os_error();
        if error.raw_os_error().unwrap_or(0) != 0 {
            panic!("读取 {} 的实际磁盘占用失败：{error}", path.display());
        }
    }
    (u64::from(high) << 32) | u64::from(low)
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02X}").unwrap();
    }
    out
}

/// 流式计算一个文件的 SHA256，内存占用固定为一个 `READ_BUF`。
fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0_u8; READ_BUF];
    let mut hasher = Sha256::new();
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// 按归档顺序复制原始卷，同时在复制过程中流式计算每个原始卷的 SHA256。
fn copy_and_hash(originals: &[PathBuf], directory: &Path) -> (Vec<PathBuf>, Vec<[u8; 32]>) {
    fs::create_dir_all(directory).unwrap();
    let mut copies = Vec::with_capacity(originals.len());
    let mut hashes = Vec::with_capacity(originals.len());
    let mut buffer = vec![0_u8; 1024 * 1024];
    for original in originals {
        let target = directory.join(original.file_name().unwrap());
        let mut source = File::open(original).unwrap();
        let mut destination = File::create(&target).unwrap();
        let mut hasher = Sha256::new();
        loop {
            let read = source.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            destination.write_all(&buffer[..read]).unwrap();
        }
        destination.sync_all().unwrap();
        copies.push(target);
        hashes.push(hasher.finalize().into());
    }
    (copies, hashes)
}

fn restore_tail(original: &Path, copy: &Path, expected: [u8; 32]) {
    fs::copy(original, copy).unwrap();
    let actual = sha256_file(copy).unwrap();
    assert_eq!(
        actual,
        expected,
        "从原始尾卷重新复制后 {} 的 SHA256 应恢复",
        copy.display()
    );
}

fn group_snapshot(paths: &[PathBuf]) -> Vec<VolumeState> {
    paths
        .iter()
        .map(|path| {
            let metadata = fs::metadata(path).unwrap();
            VolumeState {
                len: metadata.len(),
                allocated: allocated(path),
                modified: metadata.modified().unwrap(),
            }
        })
        .collect()
}

fn dir_names(directory: &Path) -> Vec<String> {
    if !directory.exists() {
        return Vec::new();
    }
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn expected_volume_names() -> Vec<String> {
    VOLUME_NAMES.iter().map(|name| (*name).to_owned()).collect()
}

fn volume_names(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|path| file_name(path)).collect()
}

/// 成功回收后在目标目录根部找恢复清单。
fn find_manifest(dest: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dest).ok()?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(MANIFEST_PREFIX) && entry.path().is_file() {
            return Some(entry.path());
        }
    }
    None
}

/// 校验原始尾卷的固定结构；数值不符时说明样本被替换，测试应立即失败。
fn assert_structure(tail: &[u8]) {
    assert_eq!(tail.len(), TAIL_LEN as usize, "尾卷长度不符");
    assert_eq!(tail.len(), EOCD_AT + 22, "EOCD 应恰好收尾于尾卷末尾");
    assert_eq!(
        CD_START + FIRST_CD_LEN + SECOND_CD_LEN,
        ZIP64_EOCD_AT,
        "中央目录长度应恰好衔接 ZIP64 EOCD"
    );

    assert_eq!(le32(tail, CD_START), CENTRAL_SIG, "中央目录签名不符");
    assert_eq!(le16(tail, CD_START + 28), 9, "第一条目名称长度");
    assert_eq!(le16(tail, CD_START + 30), 20, "第一条目 ZIP64 extra 长度");
    assert_eq!(
        &tail[CD_START + 46..CD_START + 55],
        b"level.dat",
        "第一条目名称"
    );

    let second = CD_START + FIRST_CD_LEN;
    assert_eq!(le32(tail, second), CENTRAL_SIG, "第二条目签名不符");
    assert_eq!(le16(tail, second + 28), 8, "第二条目名称长度");
    assert_eq!(le16(tail, second + 30), 0, "第二条目不应有 extra");
    assert_eq!(le16(tail, second + 32), 0, "第二条目不应有注释");
    assert_eq!(
        le16(tail, second + 34),
        SECOND_DISK_START,
        "第二条目必须位于尾卷"
    );
    assert_eq!(&tail[second + 46..second + 54], b"note.txt", "第二条目名称");

    assert_eq!(le32(tail, ZIP64_EOCD_AT), ZIP64_EOCD_SIG, "ZIP64 EOCD 签名");
    assert_eq!(
        le64(tail, ZIP64_EOCD_AT + 4),
        ZIP64_EOCD_BODY as u64,
        "ZIP64 EOCD 长度字段"
    );
    assert_eq!(le64(tail, ZIP64_EOCD_AT + 32), 2, "ZIP64 EOCD 总条目数");
    assert_eq!(
        le64(tail, ZIP64_EOCD_AT + 40),
        (FIRST_CD_LEN + SECOND_CD_LEN) as u64,
        "ZIP64 EOCD 中央目录长度"
    );
    assert_eq!(
        le64(tail, ZIP64_EOCD_AT + 48),
        CD_START as u64,
        "ZIP64 EOCD 中央目录相对偏移"
    );

    assert_eq!(le32(tail, LOCATOR_AT), ZIP64_LOCATOR_SIG, "定位记录签名");
    assert_eq!(le32(tail, LOCATOR_AT + 4), 4, "定位记录应指向磁盘 4");
    assert_eq!(
        le64(tail, LOCATOR_AT + 8),
        ZIP64_EOCD_AT as u64,
        "定位记录中的 ZIP64 EOCD 偏移"
    );
    assert_eq!(le32(tail, LOCATOR_AT + 16), TOTAL_DISKS, "定位记录总卷数");

    assert_eq!(le32(tail, EOCD_AT), EOCD_SIG, "普通 EOCD 签名");
    for offset in [4usize, 6, 8, 10] {
        assert_ne!(
            le16(tail, EOCD_AT + offset),
            u16::MAX,
            "普通 EOCD 的 16 位字段不得使用 Zip64 哨兵"
        );
    }
    for offset in [12usize, 16] {
        assert_ne!(
            le32(tail, EOCD_AT + offset),
            u32::MAX,
            "普通 EOCD 的 32 位字段不得使用 Zip64 哨兵"
        );
    }
}

/// 负测：拒绝后目标目录、卷组字节与元数据、卷目录内容都必须原样不变。
fn assert_rejected_without_changes(
    archive: &Path,
    approved: &[PathBuf],
    dest: &Path,
    volume_dir: &Path,
    expected_names: &[String],
    label: &str,
) {
    let before_state = group_snapshot(approved);
    let before_tail = sha256_file(approved.last().unwrap()).unwrap();
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(archive, approved, dest, false, &cancel, |_, _, _| {});
    let error = outcome.expect_err("破坏性字段负测必须被拒绝");
    println!("{label}：按预期拒绝（{error:#}）");

    assert!(!dest.exists(), "{label} 被拒绝后不得创建目标目录");
    assert_eq!(
        group_snapshot(approved),
        before_state,
        "{label} 被拒绝后分卷长度、磁盘占用与修改时间必须不变"
    );
    assert_eq!(
        sha256_file(approved.last().unwrap()).unwrap(),
        before_tail,
        "{label} 被拒绝后尾卷内容必须不变"
    );
    assert_eq!(
        dir_names(volume_dir).as_slice(),
        expected_names,
        "{label} 被拒绝后卷目录不得出现任何输出或清单"
    );
}

/// 流式核对一个输出的长度与 SHA256，并打印实测值。
fn assert_output(path: &Path, size: u64, expected_sha: &str) {
    let metadata = fs::metadata(path).unwrap();
    assert_eq!(metadata.len(), size, "输出 {} 的长度不符", path.display());
    let digest = sha256_file(path).unwrap();
    println!(
        "输出 {}：{} 字节，SHA256={}",
        file_name(path),
        metadata.len(),
        hex(&digest)
    );
    assert!(
        hex(&digest).eq_ignore_ascii_case(expected_sha),
        "输出 {} 的 SHA256 不符：{}",
        path.display(),
        hex(&digest)
    );
}

#[test]
#[ignore = "需要 NEWZIP_V9_FIXTURES 指向受控 Bandizip 5 卷 ZIP64 样本目录（world.z01…world.z04 + world.zip，约 5 GiB）"]
fn reclaims_real_bandizip_zip64_volumes_after_negative_field_checks() {
    let Some(root) = std::env::var_os("NEWZIP_V9_FIXTURES").map(PathBuf::from) else {
        eprintln!("跳过：未设置 NEWZIP_V9_FIXTURES");
        return;
    };
    let _serial = lock_large_sample();
    let originals: Vec<PathBuf> = VOLUME_NAMES.iter().map(|name| root.join(name)).collect();
    for (index, path) in originals.iter().enumerate() {
        assert!(path.is_file(), "缺少固定原始卷 {}", path.display());
        let expected = if index + 1 == VOLUME_NAMES.len() {
            TAIL_LEN
        } else {
            VOLUME_SIZE
        };
        assert_eq!(
            fs::metadata(path).unwrap().len(),
            expected,
            "原始卷 {} 的长度不符",
            path.display()
        );
    }

    let original_tail = fs::read(&originals[4]).unwrap();
    assert_structure(&original_tail);

    // 只在当前工作区的 .work/v9 下新建全新临时目录，并复制固定命名的五个卷。
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".work")
        .join("v9");
    fs::create_dir_all(&workspace).unwrap();
    let work = tempfile::Builder::new()
        .prefix("newzip-v9-zip64-")
        .tempdir_in(&workspace)
        .unwrap();
    let volumes_dir = work.path().join("volumes");
    let (copies, before_hashes) = copy_and_hash(&originals, &volumes_dir);
    println!("原始测试卷组前置 SHA256（复制时流式计算）：");
    for (path, digest) in originals.iter().zip(&before_hashes) {
        println!("  {} = {}", file_name(path), hex(digest));
    }
    assert_eq!(
        sha256_file(&copies[4]).unwrap(),
        before_hashes[4],
        "复制出的尾卷必须与原始尾卷一致"
    );

    let middle = copies[2].clone();
    let tail = copies[4].clone();
    assert_eq!(
        volume_names(&volume_paths(&middle).unwrap()),
        volume_names(&copies),
        "从中间卷应能发现完整五卷"
    );

    let dest = work.path().join("out");
    let expected_names = expected_volume_names();
    assert_eq!(
        dir_names(&volumes_dir).as_slice(),
        expected_names.as_slice()
    );

    // 负测 1：定位记录多声明一卷。只改副本尾卷。
    {
        let mut bytes = original_tail.clone();
        assert_eq!(le32(&bytes, LOCATOR_AT), ZIP64_LOCATOR_SIG);
        assert_eq!(le32(&bytes, LOCATOR_AT + 16), TOTAL_DISKS);
        bytes[LOCATOR_AT + 16..LOCATOR_AT + 20].copy_from_slice(&(TOTAL_DISKS + 1).to_le_bytes());
        fs::write(&tail, &bytes).unwrap();
        assert_rejected_without_changes(
            &middle,
            &copies,
            &dest,
            &volumes_dir,
            &expected_names,
            "定位记录总卷数被改为 6",
        );
    }
    restore_tail(&originals[4], &tail, before_hashes[4]);

    // 负测 2：第二条中央目录记录指向错误的所在卷。只改副本尾卷。
    {
        let mut bytes = original_tail.clone();
        let second = CD_START + FIRST_CD_LEN;
        assert_eq!(le32(&bytes, second), CENTRAL_SIG);
        assert_eq!(le16(&bytes, second + 34), SECOND_DISK_START);
        bytes[second + 34..second + 36].copy_from_slice(&3_u16.to_le_bytes());
        fs::write(&tail, &bytes).unwrap();
        assert_rejected_without_changes(
            &middle,
            &copies,
            &dest,
            &volumes_dir,
            &expected_names,
            "第二条目磁盘号被改为 3",
        );
    }
    restore_tail(&originals[4], &tail, before_hashes[4]);

    // 正测第一段：从中间卷进入，首项完成且真实回收超过 4 GB 后立刻取消。
    let allocated_before: u64 = copies.iter().map(|path| allocated(path)).sum();
    println!("解压前副本卷组实际磁盘占用：{allocated_before} 字节");
    let cancel = AtomicBool::new(false);
    let mut triggered = false;
    let mut released = 0_u64;
    let mut previous = 0_u64;
    let mut last_reported = 0_u64;
    let outcome = run_volumes(
        &middle,
        &copies,
        &dest,
        false,
        &cancel,
        |completed, files, freed| {
            println!(
                "ZIP64 分卷回收进度：{completed}/{files} 项，累计真实释放 {freed} 字节（本阶段 +{}）",
                freed.saturating_sub(previous)
            );
            previous = freed;
            last_reported = freed;
            if !triggered && completed > 0 && freed > 4_000_000_000 {
                triggered = true;
                released = freed;
                println!("首项已完成且回收 {released} 字节 > 4_000_000_000，立即请求取消");
                cancel.store(true, Ordering::SeqCst);
            }
        },
    );
    let error = outcome.expect_err("首项完成后请求取消，run_volumes 必须报错");
    assert!(triggered, "进度回调没有观察到首项完成且回收超过 4 GB");
    assert!(
        released > 4_000_000_000,
        "取消时实际回收字节应超过 4 000 000 000，实际 {released}"
    );
    assert_eq!(last_reported, released, "取消后不应再出现新的回收进度");
    println!("取消结果：{error:#}");

    for path in &copies {
        assert!(path.is_file(), "取消后分卷 {} 不得消失", path.display());
    }
    assert_eq!(
        volume_names(&volume_paths(&middle).unwrap()),
        volume_names(&copies),
        "取消后仍应能发现完整五卷"
    );
    let manifest = find_manifest(&dest).expect("取消后必须保留恢复清单");
    assert!(manifest.is_file(), "取消后恢复清单必须仍在");
    assert_output(&dest.join("level.dat"), LEVEL_SIZE, LEVEL_SHA);
    assert!(
        !dest.join("note.txt").exists(),
        "取消必须发生在第二项完成之前"
    );

    // 进度报告的是真实释放量：副本卷组的实际磁盘占用必须同步下降。
    let allocated_after: u64 = copies.iter().map(|path| allocated(path)).sum();
    let dropped = allocated_before.saturating_sub(allocated_after);
    println!(
        "取消后副本卷组实际磁盘占用：{allocated_after} 字节，较解压前减少 {dropped} 字节（进度报告 {released} 字节）"
    );
    assert!(
        allocated_after < allocated_before,
        "取消后实际磁盘占用必须下降：{allocated_before} -> {allocated_after}"
    );
    assert!(
        dropped >= 4_000_000_000,
        "实际磁盘占用下降应超过 4 GB，实际 {dropped}"
    );

    // 正测第二段：从尾卷显式续解，核对两项输出并确认清理完成。
    let cancel = AtomicBool::new(false);
    let mut steps: Vec<(usize, usize, u64)> = Vec::new();
    let outcome = run_volumes(
        &tail,
        &copies,
        &dest,
        true,
        &cancel,
        |completed, files, freed| {
            println!("从尾卷续解进度：{completed}/{files} 项，累计释放 {freed} 字节");
            steps.push((completed, files, freed));
        },
    );
    assert!(outcome.is_ok(), "从尾卷显式续解失败：{:?}", outcome.err());
    assert!(
        steps
            .iter()
            .any(|(completed, files, _)| completed == files && *files == 2),
        "续解进度应报告两项全部完成"
    );
    assert_output(&dest.join("level.dat"), LEVEL_SIZE, LEVEL_SHA);
    assert_output(&dest.join("note.txt"), NOTE_SIZE, NOTE_SHA);
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    for path in &copies {
        assert!(!path.exists(), "成功后副本分卷 {} 必须删除", path.display());
    }
    assert!(dir_names(&volumes_dir).is_empty(), "成功后副本卷目录应为空");
    assert_eq!(
        dir_names(&dest),
        vec!["level.dat".to_owned(), "note.txt".to_owned()],
        "成功后目标目录只应有两个输出"
    );

    // 原始卷组只读：全部完成后逐卷流式复核 SHA256 与复制前一致。
    println!("原始测试卷组后置 SHA256（流式复核）：");
    for (path, before) in originals.iter().zip(&before_hashes) {
        let after = sha256_file(path).unwrap();
        println!("  {} = {}", file_name(path), hex(&after));
        assert_eq!(&after, before, "原始卷 {} 在测试期间被改动", path.display());
    }
    println!("原始测试卷组前后 SHA256 完全一致");
}

#[test]
#[ignore = "需要 NEWZIP_V9_FIXTURES 指向受控 Bandizip 5 卷 ZIP64 样本目录（world.z01…world.z04 + world.zip，约 5 GiB）"]
fn run_streaming_volumes_cancels_after_first_chunk_and_resumes_from_tail() {
    let Some(root) = std::env::var_os("NEWZIP_V9_FIXTURES").map(PathBuf::from) else {
        eprintln!("跳过：未设置 NEWZIP_V9_FIXTURES");
        return;
    };
    let _serial = lock_large_sample();
    let originals: Vec<PathBuf> = VOLUME_NAMES.iter().map(|name| root.join(name)).collect();
    for (index, path) in originals.iter().enumerate() {
        assert!(path.is_file(), "缺少固定原始卷 {}", path.display());
        let expected = if index + 1 == VOLUME_NAMES.len() {
            TAIL_LEN
        } else {
            VOLUME_SIZE
        };
        assert_eq!(
            fs::metadata(path).unwrap().len(),
            expected,
            "原始卷 {} 的长度不符",
            path.display()
        );
    }
    let original_tail = fs::read(&originals[4]).unwrap();
    assert_structure(&original_tail);

    // 分块回收只对 Stored 大文件生效，这里直接从原始尾卷核对 `level.dat` 的
    // 压缩方法与 ZIP64 长度字段，确认样本就是 4 296 015 923 字节的未压缩条目。
    assert_eq!(
        le16(&original_tail, CD_START + 10),
        0,
        "level.dat 必须是 Stored（压缩方法 0）"
    );
    assert_eq!(
        le64(&original_tail, CD_START + 59),
        LEVEL_SIZE,
        "level.dat 的 ZIP64 原始长度字段"
    );
    assert_eq!(
        le64(&original_tail, CD_START + 67),
        LEVEL_SIZE,
        "level.dat 的 ZIP64 压缩长度字段应与原始长度相同"
    );

    // 仍然只读原始样本：全部操作都发生在 `.work/v9` 下的全新临时副本上。
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".work")
        .join("v9");
    fs::create_dir_all(&workspace).unwrap();
    let work = tempfile::Builder::new()
        .prefix("newzip-v9-stream-")
        .tempdir_in(&workspace)
        .unwrap();
    let volumes_dir = work.path().join("volumes");
    let (copies, before_hashes) = copy_and_hash(&originals, &volumes_dir);
    println!("分块用例原始卷组前置 SHA256（复制时流式计算）：");
    for (path, digest) in originals.iter().zip(&before_hashes) {
        println!("  {} = {}", file_name(path), hex(digest));
    }
    assert_eq!(
        sha256_file(&copies[4]).unwrap(),
        before_hashes[4],
        "复制出的尾卷必须与原始尾卷一致"
    );

    let middle = copies[2].clone();
    let tail = copies[4].clone();
    let expected_names = expected_volume_names();
    assert_eq!(
        dir_names(&volumes_dir).as_slice(),
        expected_names.as_slice()
    );
    assert_eq!(
        volume_names(&volume_paths(&middle).unwrap()),
        volume_names(&copies),
        "从中间卷应能发现完整五卷"
    );

    let dest = work.path().join("out");
    let allocated_before: u64 = copies.iter().map(|path| allocated(path)).sum();
    println!("分块解压前副本卷组实际磁盘占用：{allocated_before} 字节");

    // 第一段：`level.dat`（Stored，4 296 015 923 字节）的首个 16 MiB 块落盘完成时
    // done 仍是 0，真实释放超过 15 MiB 就立刻请求取消。
    let cancel = AtomicBool::new(false);
    let mut triggered = false;
    let mut released = 0_u64;
    let mut previous = 0_u64;
    let outcome = run_streaming_volumes(
        &middle,
        &copies,
        &dest,
        false,
        &cancel,
        |completed, files, freed| {
            assert_eq!(files, 2, "本样本应恰好两个文件条目");
            println!(
                "分块回收进度：{completed}/{files} 项，累计真实释放 {freed} 字节（本阶段 +{}）",
                freed.saturating_sub(previous)
            );
            previous = freed;
            released = freed;
            if !triggered {
                assert_eq!(completed, 0, "首个 16 MiB 块完成时 done 必须仍为 0");
                if freed > FIRST_CHUNK_MIN_RELEASE {
                    triggered = true;
                    println!(
                        "首个 16 MiB 块已落盘且释放 {freed} 字节 > {FIRST_CHUNK_MIN_RELEASE}，立即请求取消"
                    );
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        },
    );
    let error = outcome.expect_err("首块完成后请求取消，run_streaming_volumes 必须报错");
    assert!(triggered, "进度回调没有观察到首块完成且释放超过 15 MiB");
    assert!(
        released > FIRST_CHUNK_MIN_RELEASE,
        "取消时实际释放字节应超过 {FIRST_CHUNK_MIN_RELEASE}，实际 {released}"
    );
    println!("首块取消结果：{error:#}");

    // 取消后：分卷全在、清单在、16 MiB 分段文件在，最终名称尚不存在。
    for path in &copies {
        assert!(path.is_file(), "取消后分卷 {} 不得消失", path.display());
    }
    assert_eq!(
        volume_names(&volume_paths(&middle).unwrap()),
        volume_names(&copies),
        "取消后仍应能发现完整五卷"
    );
    let manifest = find_manifest(&dest).expect("取消后必须保留恢复清单");
    assert!(manifest.is_file(), "取消后恢复清单必须仍在");
    let part = dest.join(FIRST_PART_NAME);
    assert!(
        part.is_file(),
        "取消后分块临时文件 {} 必须存在",
        part.display()
    );
    assert_eq!(
        fs::metadata(&part).unwrap().len(),
        CHUNK_LEN,
        "首个分段临时文件应恰好写完一个 16 MiB 块"
    );
    assert!(
        fs::symlink_metadata(dest.join("level.dat")).is_err(),
        "仅写满 16 MiB 块时不得出现最终名称 level.dat"
    );

    // 进度报告的是真实释放量：副本卷组的实际磁盘占用必须同步下降。
    let allocated_after: u64 = copies.iter().map(|path| allocated(path)).sum();
    let dropped = allocated_before.saturating_sub(allocated_after);
    println!(
        "取消后副本卷组实际磁盘占用：{allocated_after} 字节，较解压前减少 {dropped} 字节（进度报告 {released} 字节）"
    );
    assert!(
        allocated_after < allocated_before,
        "取消后实际磁盘占用必须下降：{allocated_before} -> {allocated_after}"
    );
    assert!(
        dropped >= released,
        "实际磁盘占用下降 {dropped} 应不少于进度报告的 {released}"
    );
    assert!(
        dropped > FIRST_CHUNK_MIN_RELEASE,
        "实际磁盘占用下降应超过 15 MiB，实际 {dropped}"
    );

    // 第二段：从尾卷以同一分块模式显式续解，记录首个文件写完前的最大累计释放量。
    let cancel = AtomicBool::new(false);
    let mut max_before_first = 0_u64;
    let mut first_completed = false;
    let mut first_released = 0_u64;
    let outcome = run_streaming_volumes(
        &tail,
        &copies,
        &dest,
        true,
        &cancel,
        |completed, files, freed| {
            if completed == 0 {
                max_before_first = max_before_first.max(freed);
            } else if !first_completed {
                first_completed = true;
                first_released = freed;
                println!("首个文件完成：{completed}/{files} 项，累计释放 {freed} 字节");
            }
        },
    );
    assert!(outcome.is_ok(), "从尾卷分块续解失败：{:?}", outcome.err());
    assert!(first_completed, "续解应报告首个文件完成");
    assert!(
        max_before_first > RESUME_MIN_RELEASE,
        "首个文件结束前（done=0）累计释放应超过 {RESUME_MIN_RELEASE} 字节，实际 {max_before_first}"
    );
    println!(
        "首个文件写完前的最大累计释放量：{max_before_first} 字节（首个完成时报告 {first_released} 字节）"
    );

    assert_output(&dest.join("level.dat"), LEVEL_SIZE, LEVEL_SHA);
    assert_output(&dest.join("note.txt"), NOTE_SIZE, NOTE_SHA);
    assert!(
        fs::symlink_metadata(&part).is_err(),
        "成功后分段临时文件 {FIRST_PART_NAME} 必须已重命名为最终输出"
    );
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    for path in &copies {
        assert!(!path.exists(), "成功后副本分卷 {} 必须删除", path.display());
    }
    assert!(dir_names(&volumes_dir).is_empty(), "成功后副本卷目录应为空");
    assert_eq!(
        dir_names(&dest),
        vec!["level.dat".to_owned(), "note.txt".to_owned()],
        "成功后目标目录只应有两个输出"
    );

    // 原始卷组只读：全部完成后逐卷流式复核 SHA256 与复制前一致。
    println!("分块用例原始测试卷组后置 SHA256（流式复核）：");
    for (path, before) in originals.iter().zip(&before_hashes) {
        let after = sha256_file(path).unwrap();
        println!("  {} = {}", file_name(path), hex(&after));
        assert_eq!(&after, before, "原始卷 {} 在测试期间被改动", path.display());
    }
    println!("分块用例原始测试卷组前后 SHA256 完全一致");
}
