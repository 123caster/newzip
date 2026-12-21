#![cfg(windows)]
//! 无需真实写满磁盘的“失败后保留现场并显式续解”定向回归。
//!
//! 所有归档、输出、清单及 `.newzip-part-*` 都在 NEWZIP_RECLAIM_LIMITED_ROOT
//! 指向的隔离目录里新建；默认根是项目 `.work/v10/tmp`。测试只改写自己创建的样本。
//!
//! 重要边界：`src/reclaim/chunks/disk_full.rs` 是库内私有 `cfg(test)` 模块，
//! 集成测试无法让它接管正式发布库的写入。本文件只复用同样的线程局部故障原理，
//! 由测试工具真实写出合法分段前缀并产生 ERROR_DISK_FULL，再调用公开
//! `run_streaming_volumes` 验证续解。它不是生产段写失败的故障注入验收。
//! 没有 GUI feature 时，公开回收模块根本不编译；此配置只检查故障工具和隔离现场。

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(feature = "gui")]
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use tempfile::{Builder, TempDir};
#[cfg(feature = "gui")]
use zip::CompressionMethod;
#[cfg(feature = "gui")]
use zip::write::{SimpleFileOptions, ZipWriter};

const ROOT_ENV: &str = "NEWZIP_RECLAIM_LIMITED_ROOT";
const MANIFEST: &str = ".newzip-recovery";
const PART: &str = ".newzip-part-1";
const SMALL_NAME: &str = "small.bin";
#[cfg(feature = "gui")]
const LARGE_NAME: &str = "large.bin";
const SMALL_DATA: &[u8] = b"NewZip controlled metadata/small output\x00\x01\x02";
const BUFFER: usize = 1024 * 1024;
const CHUNK: u64 = 16 * 1024 * 1024;
#[cfg(feature = "gui")]
const LARGE_SIZE: u64 = 4 * CHUNK + 8 * 1024 * 1024 + 12_345;
const FAULT_AT: u64 = 64 * 1024 * 1024;
const SHORT_PREFIX: usize = 12_345;
const DISK_FULL: i32 = 112;

thread_local! {
    static FAULT: RefCell<Option<(u64, usize)>> = const { RefCell::new(None) };
}

fn arm_fault(at: u64, prefix: usize) {
    FAULT.with(|slot| *slot.borrow_mut() = Some((at, prefix)));
}

fn disarm_fault() {
    FAULT.with(|slot| *slot.borrow_mut() = None);
}

struct FaultGuard;

impl Drop for FaultGuard {
    fn drop(&mut self) {
        disarm_fault();
    }
}

/// 与库内私有 disk_full 模块同原理；仅由本集成测试的工具直接调用。
fn fault_write_all<W: Write + Seek>(writer: &mut W, data: &[u8]) -> io::Result<()> {
    let position = writer.stream_position()?;
    let fault = FAULT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let hit = matches!(slot.as_ref(), Some((at, _)) if *at == position);
        if hit { slot.take() } else { None }
    });
    if let Some((_, prefix)) = fault {
        writer.write_all(&data[..prefix.min(data.len())])?;
        return Err(io::Error::from_raw_os_error(DISK_FULL));
    }
    writer.write_all(data)
}

/// 与既有 disk_full 单元样本相同：1..=251、非零、可精确重建的 Stored 数据。
fn fill_pattern(offset: u64, out: &mut [u8]) {
    for (position, byte) in (offset..).zip(out.iter_mut()) {
        *byte = (position % 251) as u8 + 1;
    }
}

fn write_pattern(writer: &mut impl Write, start: u64, len: u64) -> Result<()> {
    let mut offset = start;
    let end = start
        .checked_add(len)
        .ok_or_else(|| anyhow!("样本长度溢出"))?;
    let mut buffer = vec![0_u8; BUFFER];
    while offset < end {
        let take = usize::try_from((end - offset).min(BUFFER as u64))?;
        fill_pattern(offset, &mut buffer[..take]);
        writer.write_all(&buffer[..take])?;
        offset += take as u64;
    }
    Ok(())
}

fn assert_pattern(path: &Path, start: u64, len: u64) -> Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut offset = start;
    let end = start
        .checked_add(len)
        .ok_or_else(|| anyhow!("样本长度溢出"))?;
    let mut expected = vec![0_u8; BUFFER];
    let mut actual = vec![0_u8; BUFFER];
    while offset < end {
        let take = usize::try_from((end - offset).min(BUFFER as u64))?;
        fill_pattern(offset, &mut expected[..take]);
        file.read_exact(&mut actual[..take])?;
        assert_eq!(
            actual[..take],
            expected[..take],
            "{} 在偏移 {offset} 起的内容与原始确定性数据不符",
            path.display()
        );
        offset += take as u64;
    }
    Ok(())
}

fn isolated_dir() -> Result<TempDir> {
    let root = std::env::var_os(ROOT_ENV).map_or_else(
        || std::env::current_dir().map(|cwd| cwd.join(".work/v10/tmp")),
        |value| Ok(PathBuf::from(value)),
    )?;
    if !root.is_absolute() {
        return Err(anyhow!("{ROOT_ENV} 必须是绝对路径: {}", root.display()));
    }
    let expected_root = std::env::current_dir()?.join(".work/v10/tmp");
    let metadata = fs::symlink_metadata(&root)
        .with_context(|| format!("隔离根目录不存在或不可读: {}", root.display()))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(anyhow!("隔离根必须是普通目录: {}", root.display()));
    }
    if fs::canonicalize(&root)? != fs::canonicalize(&expected_root)? {
        return Err(anyhow!("隔离根必须在 .work/v10/tmp: {}", root.display()));
    }
    Ok(Builder::new().prefix("newzip-limited-").tempdir_in(root)?)
}

/// 测试辅助程序：先有一个真实分段前缀，再在 64 MiB 处真实短写并返回 112。
/// 返回新前缀的精确长度；不声称这就是正式库的写入失败路径。
fn grow_part_to_error112(part: &Path) -> Result<u64> {
    let original = fs::metadata(part)?.len();
    assert!(original <= FAULT_AT, "前缀必须位于故障点之前");
    let mut file = File::options().write(true).open(part)?;
    file.seek(SeekFrom::Start(original))?;
    let _guard = FaultGuard;
    arm_fault(FAULT_AT, SHORT_PREFIX);
    let mut offset = original;
    let mut buffer = vec![0_u8; BUFFER];
    let failed = loop {
        fill_pattern(offset, &mut buffer);
        match fault_write_all(&mut file, &buffer) {
            Ok(()) => offset += BUFFER as u64,
            Err(error) if error.raw_os_error() == Some(DISK_FULL) => break error,
            Err(error) => return Err(error.into()),
        }
    };
    file.flush()?;
    file.sync_all()?;
    drop(file);
    let expected_len = FAULT_AT + SHORT_PREFIX as u64;
    assert_eq!(fs::metadata(part)?.len(), expected_len);
    assert_pattern(part, 0, expected_len)?;
    println!(
        "受控工具得到 OS error 112: {failed}; part={} bytes, fault_at={}, short_prefix={}",
        expected_len, FAULT_AT, SHORT_PREFIX
    );
    Ok(expected_len)
}

#[cfg(feature = "gui")]
fn build_archive(dir: &Path) -> Result<PathBuf> {
    let archive = dir.join("limited.zip");
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&archive)
        .with_context(|| format!("只能新建测试归档 {}", archive.display()))?;
    let mut writer = ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file(SMALL_NAME, stored)?;
    writer.write_all(SMALL_DATA)?;
    writer.start_file(LARGE_NAME, stored)?;
    write_pattern(&mut writer, 0, LARGE_SIZE)?;
    let file = writer.finish()?;
    file.sync_all()?;
    Ok(archive)
}

#[cfg(feature = "gui")]
fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut buffer = vec![0_u8; BUFFER];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        sha.update(&buffer[..read]);
    }
    Ok(sha.finalize().into())
}

#[cfg(feature = "gui")]
fn expected_large_sha256() -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut sha = Sha256::new();
    let mut buffer = vec![0_u8; BUFFER];
    for offset in (0..LARGE_SIZE).step_by(BUFFER) {
        let take = usize::try_from((LARGE_SIZE - offset).min(BUFFER as u64))?;
        fill_pattern(offset, &mut buffer[..take]);
        sha.update(&buffer[..take]);
    }
    Ok(sha.finalize().into())
}

#[cfg(feature = "gui")]
struct Scenario {
    _dir: TempDir,
    archive: PathBuf,
    dest: PathBuf,
    part: PathBuf,
    expected_large_sha: [u8; 32],
}

#[cfg(feature = "gui")]
fn cancelled_scenario() -> Result<Scenario> {
    let dir = isolated_dir()?;
    let archive = build_archive(dir.path())?;
    let dest = dir.path().join("out");
    let part = dest.join(PART);
    let approved = [archive.clone()];
    let archive_len = fs::metadata(&archive)?.len();
    let cancel = AtomicBool::new(false);
    part_progress_cancel(&archive, &approved, &dest, &part, &cancel)?;
    assert!(cancel.load(Ordering::SeqCst));
    assert!(archive.is_file(), "取消不得删除自建源包");
    assert_eq!(fs::metadata(&archive)?.len(), archive_len);
    assert!(dest.join(MANIFEST).is_file(), "取消必须留下清单");
    assert_eq!(fs::read(dest.join(SMALL_NAME))?, SMALL_DATA);
    assert!(!dest.join(LARGE_NAME).exists(), "取消前不得发布大输出");
    assert_eq!(
        fs::metadata(&part)?.len(),
        CHUNK,
        "取消点应为第一个 16 MiB 块"
    );
    assert_pattern(&part, 0, CHUNK)?;
    println!("取消后保留 part={} bytes, manifest={}", CHUNK, MANIFEST);
    Ok(Scenario {
        _dir: dir,
        archive,
        dest,
        part,
        expected_large_sha: expected_large_sha256()?,
    })
}

#[cfg(feature = "gui")]
fn part_progress_cancel(
    archive: &Path,
    approved: &[PathBuf],
    dest: &Path,
    part: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut first_released = 0;
    let error = newzip::reclaim::run_streaming_volumes(
        archive,
        approved,
        dest,
        false,
        cancel,
        |done, total, released| {
            println!("initial progress done={done}/{total} released={released}");
            if done == 1 && released > 0 && part.is_file() {
                if first_released == 0 {
                    first_released = released;
                }
                cancel.store(true, Ordering::SeqCst);
            }
        },
    )
    .expect_err("大文件首个回收增量后必须取消");
    println!("受控取消: {error:#}");
    assert!(format!("{error:#}").contains("取消"), "错误必须是受控取消");
    assert!(first_released > 0);
    Ok(())
}

#[cfg(feature = "gui")]
fn resume_and_verify(scene: &Scenario) -> Result<()> {
    let approved = [scene.archive.clone()];
    let mut last = (0, 0);
    let released = newzip::reclaim::run_streaming_volumes(
        &scene.archive,
        &approved,
        &scene.dest,
        true,
        &AtomicBool::new(false),
        |done, total, released| {
            println!("resume progress done={done}/{total} released={released}");
            last = (done, total);
        },
    )?;
    assert_eq!(last, (2, 2));
    assert!(released > 0);
    assert_eq!(fs::read(scene.dest.join(SMALL_NAME))?, SMALL_DATA);
    let large = scene.dest.join(LARGE_NAME);
    assert_eq!(fs::metadata(&large)?.len(), LARGE_SIZE);
    assert_pattern(&large, 0, LARGE_SIZE)?;
    assert_eq!(sha256_file(&large)?, scene.expected_large_sha);
    assert!(!scene.part.exists(), "成功发布后 stage 路径必须不存在");
    assert!(!scene.dest.join(MANIFEST).exists());
    assert!(!scene.archive.exists());
    println!(
        "恢复完成: released={}, small_sha256={}, large_sha256={}, size={}",
        released,
        hex(&sha256_file(&scene.dest.join(SMALL_NAME))?),
        hex(&scene.expected_large_sha),
        LARGE_SIZE
    );
    Ok(())
}

#[cfg(feature = "gui")]
fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
#[ignore = "约 72 MiB 自建 NTFS 样本；显式 --ignored 才运行，不需要管理员权限"]
#[cfg(feature = "gui")]
fn short_write_error112_then_resume_verifies_manifest_and_outputs() -> Result<()> {
    let scene = cancelled_scenario()?;
    let manifest_hash = sha256_file(&scene.dest.join(MANIFEST))?;
    let small_hash = sha256_file(&scene.dest.join(SMALL_NAME))?;
    println!(
        "故障前 manifest_sha256={}, small_sha256={}",
        hex(&manifest_hash),
        hex(&small_hash)
    );
    let source_len = fs::metadata(&scene.archive)?.len();
    let part_len = grow_part_to_error112(&scene.part)?;
    assert!(part_len < LARGE_SIZE);
    assert_eq!(fs::metadata(&scene.part)?.len(), part_len);
    assert_eq!(sha256_file(&scene.dest.join(MANIFEST))?, manifest_hash);
    assert_eq!(sha256_file(&scene.dest.join(SMALL_NAME))?, small_hash);
    assert_eq!(fs::metadata(&scene.archive)?.len(), source_len);
    assert!(!scene.dest.join(LARGE_NAME).exists());
    resume_and_verify(&scene)
}

#[test]
#[ignore = "约 72 MiB 自建 NTFS 样本；显式 --ignored 才运行，不需要管理员权限"]
#[cfg(feature = "gui")]
fn corrupt_manifest_preserves_partial_source_and_completed_output() -> Result<()> {
    let scene = cancelled_scenario()?;
    let part_hash = sha256_file(&scene.part)?;
    let source_hash = sha256_file(&scene.archive)?;
    let source_len = fs::metadata(&scene.archive)?.len();
    let small_hash = sha256_file(&scene.dest.join(SMALL_NAME))?;
    let manifest_hash = sha256_file(&scene.dest.join(MANIFEST))?;
    let damaged = b"not a NewZip recovery manifest; controlled test only\n";
    fs::write(scene.dest.join(MANIFEST), damaged)?;
    let approved = [scene.archive.clone()];
    let error = newzip::reclaim::run_streaming_volumes(
        &scene.archive,
        &approved,
        &scene.dest,
        true,
        &AtomicBool::new(false),
        |_, _, _| {},
    )
    .expect_err("损坏清单必须拒绝续解");
    println!("损坏清单被拒绝: {error:#}");
    assert_eq!(fs::read(scene.dest.join(MANIFEST))?, damaged);
    assert_eq!(sha256_file(&scene.part)?, part_hash);
    assert_eq!(fs::metadata(&scene.archive)?.len(), source_len);
    assert_eq!(sha256_file(&scene.archive)?, source_hash);
    assert_eq!(sha256_file(&scene.dest.join(SMALL_NAME))?, small_hash);
    assert!(!scene.dest.join(LARGE_NAME).exists());
    println!(
        "拒绝后续解零内容变化: original_manifest_sha256={}, damaged_manifest_sha256={}, part_sha256={}, source_sha256={}, small_sha256={}",
        hex(&manifest_hash),
        hex(&sha256_file(&scene.dest.join(MANIFEST))?),
        hex(&part_hash),
        hex(&source_hash),
        hex(&small_hash)
    );
    Ok(())
}

#[test]
#[ignore = "无 GUI feature 的独立故障工具检查；不能验证 feature 已关闭的恢复 API"]
#[cfg(not(feature = "gui"))]
fn no_gui_error112_tool_retains_controlled_partial_and_sidecars() -> Result<()> {
    let dir = isolated_dir()?;
    let dest = dir.path().join("out");
    fs::create_dir(&dest)?;
    let part = dest.join(PART);
    let manifest = dest.join(MANIFEST);
    let small = dest.join(SMALL_NAME);
    // 此分支不伪造正式清单通过验证：只验证测试工具的失败保留前提。
    let sidecar = b"NO-GUI PROBE: recovery API is unavailable without feature gui\n";
    fs::write(&manifest, sidecar)?;
    fs::write(&small, SMALL_DATA)?;
    {
        let file = File::options().write(true).create_new(true).open(&part)?;
        let mut file = io::BufWriter::new(file);
        write_pattern(&mut file, 0, CHUNK)?;
        file.flush()?;
    }
    let length = grow_part_to_error112(&part)?;
    assert_eq!(length, FAULT_AT + SHORT_PREFIX as u64);
    assert_eq!(fs::read(manifest)?, sidecar);
    assert_eq!(fs::read(small)?, SMALL_DATA);
    assert_pattern(&part, 0, length)?;
    println!("NO-GUI 仅验证测试工具；生产回收 API 未编译，未宣称恢复通过");
    Ok(())
}
