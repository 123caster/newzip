#![cfg(all(windows, feature = "gui"))]
//! Windows/NTFS 真实回归：解压回收必须在真实临时文件上完成。
//!
//! 这些用例自己生成 1 MiB 以上的确定性、不可压缩样本，不调用任何外部程序。
//! 磁盘占用统一用独立的 Win32 `GetCompressedFileSizeW` 读取，证明源包的
//! 分配字节确实下降，而不是只看 `progress` 回调的一面之词。

use std::fs::{self, File};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use tempfile::{Builder, TempDir};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// 首轮解压后写在目标目录里的恢复清单。
const MANIFEST: &str = ".newzip-recovery";
/// 稀疏打洞的最小完整块。
const BLOCK: u64 = 64 * 1024;

#[link(name = "kernel32")]
unsafe extern "system" {
    /// 返回 NTFS 实际分配（压缩/稀疏后）的字节数，低 32 位；高 32 位经由
    /// `high` 带回。`INVALID_FILE_SIZE` 且高位为 0 才表示失败。
    #[allow(non_snake_case)]
    fn GetCompressedFileSizeW(file_name: *const u16, high: *mut u32) -> u32;
}

/// 独立的磁盘占用读数，不依赖被测模块的回调或返回值的自述。
fn allocated(path: &Path) -> u64 {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut high = 0_u32;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == u32::MAX && high == 0 {
        panic!(
            "GetCompressedFileSizeW({}) 失败: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// xorshift64 生成的确定性伪随机字节；Deflate 基本压不动，适合做真实样本。
fn deterministic(seed: u64, len: usize) -> Vec<u8> {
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

struct Sample {
    name: &'static str,
    data: Vec<u8>,
    method: CompressionMethod,
}

fn file(name: &'static str, seed: u64, len: usize, method: CompressionMethod) -> Sample {
    Sample {
        name,
        data: deterministic(seed, len),
        method,
    }
}

fn dir(name: &'static str) -> Sample {
    Sample {
        name,
        data: Vec::new(),
        method: CompressionMethod::Stored,
    }
}

fn write_zip_to(sink: File, samples: &[Sample]) -> Result<()> {
    let mut writer = ZipWriter::new(sink);
    for sample in samples {
        if sample.name.ends_with('/') {
            writer.add_directory(
                sample.name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )?;
        } else {
            writer.start_file(
                sample.name,
                SimpleFileOptions::default().compression_method(sample.method),
            )?;
            writer.write_all(&sample.data)?;
        }
    }
    writer.finish()?;
    Ok(())
}

fn write_zip(archive: &Path, samples: &[Sample]) -> Result<()> {
    write_zip_to(File::create(archive)?, samples)
}

/// 子进程专用：只允许 `create_new`，绝不截断或覆盖任何预先存在的文件。
fn write_new_zip(archive: &Path, samples: &[Sample]) -> Result<()> {
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(archive)
        .with_context(|| format!("子进程只能新建 {}", archive.display()))?;
    write_zip_to(file, samples)
}

/// 混合 Stored/Deflate，全部大于 1 MiB。
fn standard_samples() -> Vec<Sample> {
    vec![
        file(
            "alpha.bin",
            0x000A_11CE,
            1_300_000,
            CompressionMethod::Stored,
        ),
        file("beta.bin", 0xB0B, 1_500_000, CompressionMethod::Deflated),
        file(
            "gamma.bin",
            0x00C0_FFEE,
            1_200_000,
            CompressionMethod::Stored,
        ),
    ]
}

/// 全 Stored，便于制造同长度的“另一个原包”和定位后段损坏。
fn stored_samples() -> Vec<Sample> {
    vec![
        file("alpha.bin", 0x1111, 1_300_000, CompressionMethod::Stored),
        file("beta.bin", 0x2222, 1_400_000, CompressionMethod::Stored),
        file("gamma.bin", 0x3333, 1_500_000, CompressionMethod::Stored),
    ]
}

fn manifest(dest: &Path) -> PathBuf {
    dest.join(MANIFEST)
}

fn assert_outputs(dest: &Path, samples: &[Sample]) -> Result<()> {
    for sample in samples.iter().filter(|sample| !sample.name.ends_with('/')) {
        let path = dest.join(sample.name);
        let actual =
            fs::read(&path).with_context(|| format!("缺少或无法读取输出 {}", path.display()))?;
        assert_eq!(actual, sample.data, "输出内容不一致: {}", path.display());
    }
    Ok(())
}

/// 跑首轮并在第一项完成后立刻置位取消，返回保留现场的归档、目标与样本。
fn cancel_after_first(tmp: &TempDir) -> Result<(PathBuf, PathBuf, Vec<Sample>)> {
    let archive = tmp.path().join("cancel.zip");
    let dest = tmp.path().join("out");
    let samples = standard_samples();
    write_zip(&archive, &samples)?;

    let cancel = AtomicBool::new(false);
    let error = newzip::reclaim::run(&archive, &dest, false, &cancel, |done, _, _| {
        if done == 1 {
            cancel.store(true, Ordering::SeqCst);
        }
    })
    .expect_err("第一项后取消时 run 必须返回错误");
    println!("取消现场: {error:#}");
    assert!(archive.is_file(), "取消不得删除源包");
    assert!(manifest(&dest).is_file(), "取消后必须保留恢复清单");
    assert_outputs(&dest, &samples[..1])?;
    Ok((archive, dest, samples))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 取消后源包逻辑长度不变、分配字节至少释放一个完整 64 KiB 块；随后
/// `resume=true` 必须移除源包和清单，并把所有条目还原正确。
#[test]
fn cancel_after_first_entry_punches_space_and_resume_finishes() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("multi.zip");
    let dest = tmp.path().join("out");
    let samples = standard_samples();
    write_zip(&archive, &samples)?;

    let logical_before = fs::metadata(&archive)?.len();
    let allocated_before = allocated(&archive);
    let cancel = AtomicBool::new(false);
    let mut seen: Vec<(usize, usize, u64)> = Vec::new();

    let error = newzip::reclaim::run(&archive, &dest, false, &cancel, |done, total, released| {
        seen.push((done, total, released));
        if done == 1 {
            cancel.store(true, Ordering::SeqCst);
        }
    })
    .expect_err("取消后 run 必须返回错误");
    println!(
        "取消: {error:#}; progress={seen:?}; 分配字节 {allocated_before} -> {}",
        allocated(&archive)
    );

    assert_eq!(
        fs::metadata(&archive)?.len(),
        logical_before,
        "取消不得改变源包逻辑长度"
    );
    assert!(archive.is_file(), "取消不得删除源包");
    assert!(manifest(&dest).is_file(), "取消后必须保留恢复清单");
    assert_outputs(&dest, &samples[..1])?;
    assert!(
        !dest.join("beta.bin").exists(),
        "取消后不得继续解出后续条目"
    );

    let first = seen
        .iter()
        .copied()
        .find(|(done, _, _)| *done == 1)
        .expect("取消前应报告第一项完成");
    assert_eq!(first.1, samples.len(), "总文件数应为 3");
    assert!(first.2 > 0, "第一项完成后应报告已释放字节");

    let allocated_after = allocated(&archive);
    assert!(
        allocated_after + BLOCK <= allocated_before,
        "取消后源包磁盘占用必须实际下降至少一个块: {allocated_before} -> {allocated_after}"
    );

    let resume_cancel = AtomicBool::new(false);
    let mut resume_seen: Vec<(usize, usize, u64)> = Vec::new();
    let released = newzip::reclaim::run(
        &archive,
        &dest,
        true,
        &resume_cancel,
        |done, total, bytes| {
            resume_seen.push((done, total, bytes));
        },
    )?;
    println!(
        "恢复完成: 返回释放 {released} 字节; progress={resume_seen:?}; 原分配 {allocated_before} -> {allocated_after}"
    );

    assert!(!archive.exists(), "恢复成功后应移除源包");
    assert!(!manifest(&dest).exists(), "恢复成功后应移除恢复清单");
    assert_outputs(&dest, &samples)?;
    assert_eq!(
        resume_seen.last().map(|(done, total, _)| (*done, *total)),
        Some((samples.len(), samples.len())),
        "恢复结束时进度必须到达总数"
    );
    Ok(())
}

/// 取消后用同长度但不同内容覆盖已完成项：恢复必须拒绝，不覆盖用户改动，
/// 不删除源包，也不再释放空间。
#[test]
fn resume_rejects_same_length_tampered_output() -> Result<()> {
    let tmp = TempDir::new()?;
    let (archive, dest, samples) = cancel_after_first(&tmp)?;
    let output = dest.join(samples[0].name);
    let len = usize::try_from(fs::metadata(&output)?.len())?;
    let tampered = deterministic(0xDEAD_BEEF, len);
    fs::write(&output, &tampered)?;

    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);
    let error = newzip::reclaim::run(&archive, &dest, true, &AtomicBool::new(false), |_, _, _| {})
        .expect_err("同长度篡改必须被恢复校验发现");
    println!("同长度篡改被拒绝: {error:#}");

    assert_eq!(fs::read(&output)?, tampered, "不得覆盖用户改动后的输出");
    assert_eq!(fs::read(&archive)?, archive_bytes, "失败时不得改动源包");
    assert!(archive.is_file(), "失败时不得删除源包");
    assert_eq!(
        allocated(&archive),
        archive_allocated,
        "失败时不得再释放源包空间"
    );
    assert!(manifest(&dest).is_file(), "失败时应保留恢复清单");
    Ok(())
}

/// 取消后把原包换成同长度、同条目名、不同内容的另一个合法 ZIP。恢复必须
/// 识别原包身份变化，保留替换后的包，不覆盖已完成输出。
#[test]
fn resume_rejects_replaced_archive_of_same_length() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("replace.zip");
    let dest = tmp.path().join("out");
    let original = stored_samples();
    write_zip(&archive, &original)?;

    let cancel = AtomicBool::new(false);
    newzip::reclaim::run(&archive, &dest, false, &cancel, |done, _, _| {
        if done == 1 {
            cancel.store(true, Ordering::SeqCst);
        }
    })
    .expect_err("第一项后取消时 run 必须返回错误");
    let original_len = fs::metadata(&archive)?.len();
    let first_output = fs::read(dest.join(original[0].name))?;

    let replacement: Vec<Sample> = original
        .iter()
        .map(|sample| Sample {
            name: sample.name,
            data: deterministic(0x9000 + sample.data.len() as u64, sample.data.len()),
            method: CompressionMethod::Stored,
        })
        .collect();
    write_zip(&archive, &replacement)?;
    assert_eq!(
        fs::metadata(&archive)?.len(),
        original_len,
        "替换样本必须与原包等长，才能证明不是只靠长度识别"
    );
    let replacement_bytes = fs::read(&archive)?;
    let replacement_allocated = allocated(&archive);

    let error = newzip::reclaim::run(&archive, &dest, true, &AtomicBool::new(false), |_, _, _| {})
        .expect_err("替换原包后恢复必须失败");
    println!("替换原包被拒绝: {error:#}");

    assert!(archive.is_file(), "失败时不得删除替换后的源包");
    assert_eq!(fs::read(&archive)?, replacement_bytes, "不得改动替换后的包");
    assert_eq!(
        allocated(&archive),
        replacement_allocated,
        "不得对新包误打洞"
    );
    assert_eq!(
        fs::read(dest.join(original[0].name))?,
        first_output,
        "不得覆盖已完成的输出"
    );
    Ok(())
}

/// 清单被破坏时恢复必须失败；源包、清单和输出都不得被动过。
#[test]
fn resume_rejects_corrupt_manifest() -> Result<()> {
    let tmp = TempDir::new()?;
    let (archive, dest, samples) = cancel_after_first(&tmp)?;
    let output = dest.join(samples[0].name);
    let output_before = fs::read(&output)?;
    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);

    fs::write(manifest(&dest), b"this is not a newzip recovery manifest\n")?;
    let error = newzip::reclaim::run(&archive, &dest, true, &AtomicBool::new(false), |_, _, _| {})
        .expect_err("损坏的清单必须导致恢复失败");
    println!("损坏清单被拒绝: {error:#}");

    assert!(archive.is_file(), "不得删除源包");
    assert_eq!(fs::read(&archive)?, archive_bytes, "不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得释放源包空间");
    assert_eq!(fs::read(&output)?, output_before, "不得覆盖已完成输出");
    Ok(())
}

/// 目标目录已经存在且含有同名文件时，首轮必须拒绝，绝不覆盖现有内容。
#[test]
fn existing_dest_is_not_overwritten() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("existing.zip");
    let dest = tmp.path().join("out");
    let samples = standard_samples();
    write_zip(&archive, &samples)?;
    fs::create_dir_all(&dest)?;
    let sentinel = dest.join(samples[0].name);
    fs::write(&sentinel, b"keep this sentinel")?;

    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);
    let error = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    )
    .expect_err("目标已存在时首轮必须拒绝");
    println!("目标已存在被拒绝: {error:#}");

    assert_eq!(
        fs::read(&sentinel)?,
        &b"keep this sentinel"[..],
        "不得覆盖目标中的同名文件"
    );
    assert_eq!(fs::read(&archive)?, archive_bytes, "不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得释放源包空间");
    assert!(
        !manifest(&dest).exists(),
        "拒绝时不应在既有目录里留下恢复清单"
    );
    Ok(())
}

/// 后段条目初始损坏：完整预检应在解出任何一项、写入任何清单之前失败的
/// 场景下保持源包原样；至少不得开始回收或覆盖输出。
#[test]
fn precheck_rejects_later_corrupt_entry_before_releasing() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("corrupt-later.zip");
    let dest = tmp.path().join("out");
    let samples = stored_samples();
    write_zip(&archive, &samples)?;

    let marker = samples[2].data[..64].to_vec();
    let mut bytes = fs::read(&archive)?;
    let at = find_bytes(&bytes, &marker)
        .ok_or_else(|| anyhow!("无法在归档中定位第三个条目的确定性标记"))?;
    let flip = at + 32;
    bytes[flip] ^= 0x5A;
    fs::write(&archive, &bytes)?;

    let archive_allocated = allocated(&archive);
    let error = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    )
    .expect_err("后段条目 CRC 损坏必须被完整预检发现");
    println!("后段损坏被拒绝: {error:#}");

    assert_eq!(fs::read(&archive)?, bytes, "失败时不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得释放源包空间");
    for sample in &samples {
        assert!(
            !dest.join(sample.name).exists(),
            "预检失败时不应解出 {}",
            sample.name
        );
    }
    Ok(())
}

/// 加密 ZIP 没有密码入口：必须拒绝，不得把密文当成普通条目回收。
#[test]
fn encrypted_archive_is_kept() -> Result<()> {
    let tmp = TempDir::new()?;
    let source = tmp.path().join("secret.bin");
    fs::write(&source, deterministic(0xE0C1, 1_200_000))?;
    let archive = tmp.path().join("encrypted.zip");
    newzip::create_many(&archive, std::slice::from_ref(&source), Some("test"))?;
    let dest = tmp.path().join("out");

    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);
    let error = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    )
    .expect_err("无密码时加密包必须被拒绝");
    println!("加密包被拒绝: {error:#}");

    assert!(archive.is_file(), "不得删除加密源包");
    assert_eq!(fs::read(&archive)?, archive_bytes, "不得改动加密源包");
    assert_eq!(
        allocated(&archive),
        archive_allocated,
        "不得释放加密源包空间"
    );
    assert!(!dest.join("secret.bin").exists(), "不得写出明文输出");
    Ok(())
}

/// 取消后把已完成输出换成指向外部文件的硬链接。恢复校验必须失败，外部
/// 文件、链接目标和源包都不能被覆盖或删除。
#[test]
fn resume_rejects_hard_linked_output_without_touching_target() -> Result<()> {
    let tmp = TempDir::new()?;
    let (archive, dest, samples) = cancel_after_first(&tmp)?;
    let output = dest.join(samples[0].name);
    let saved = tmp.path().join("saved-output.bin");
    fs::rename(&output, &saved)?;

    let outside = tmp.path().join("outside.bin");
    let outside_data = deterministic(0x5151_5151, samples[0].data.len());
    fs::write(&outside, &outside_data)?;
    fs::hard_link(&outside, &output)?;

    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);
    let error = newzip::reclaim::run(&archive, &dest, true, &AtomicBool::new(false), |_, _, _| {})
        .expect_err("硬链接输出必须被恢复校验拒绝");
    println!("硬链接输出被拒绝: {error:#}");

    assert_eq!(
        fs::read(&outside)?,
        outside_data,
        "硬链接指向的外部文件不得被覆盖"
    );
    assert_eq!(
        fs::read(&output)?,
        outside_data,
        "输出路径上的硬链接不得被替换"
    );
    assert_eq!(fs::read(&saved)?, samples[0].data, "备份内容不得被改动");
    assert_eq!(fs::read(&archive)?, archive_bytes, "不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得释放源包空间");
    Ok(())
}

/// 正常归档中的空目录必须被重建，同时文件内容正确、源包和清单被移除。
#[test]
fn empty_directories_are_recreated_on_success() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("dirs.zip");
    let dest = tmp.path().join("out");
    let samples = [
        dir("empty/"),
        dir("nested/"),
        dir("nested/deep/"),
        file(
            "nested/data.bin",
            0xD1D1,
            1_250_000,
            CompressionMethod::Stored,
        ),
    ];
    write_zip(&archive, &samples)?;

    let cancel = AtomicBool::new(false);
    let released = newzip::reclaim::run(&archive, &dest, false, &cancel, |_, _, _| {})?;
    println!("含空目录的归档回收完成，释放 {released} 字节");

    assert!(dest.join("empty").is_dir(), "空目录必须被创建");
    assert!(dest.join("nested/deep").is_dir(), "嵌套空目录必须被创建");
    assert_outputs(&dest, &samples)?;
    assert!(!archive.exists(), "成功后应移除源包");
    assert!(!manifest(&dest).exists(), "成功后应移除恢复清单");
    Ok(())
}

/// 只有空目录、没有任何数据块的归档不可回收；不得因此删除源包。
#[test]
fn archive_with_only_empty_directories_is_not_deleted() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("only-dirs.zip");
    let dest = tmp.path().join("out");
    let samples = [dir("empty/"), dir("empty/nested/")];
    write_zip(&archive, &samples)?;

    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);
    let result = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    );
    match &result {
        Ok(released) => println!("仅空目录归档返回 Ok({released})"),
        Err(error) => println!("仅空目录归档被拒绝: {error:#}"),
    }

    assert!(archive.is_file(), "没有可回收数据时不得删除源包");
    assert_eq!(fs::read(&archive)?, archive_bytes, "不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得释放源包空间");
    Ok(())
}

/// 归档小于一个 64 KiB 打洞块：即使完整回收也不会有任何整块可释放，必须
/// 保留源包，且不得改变其分配字节。
#[test]
fn archive_without_full_64k_blocks_is_not_deleted() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("tiny.zip");
    let dest = tmp.path().join("out");
    let samples = [file("tiny.bin", 0x7171, 4096, CompressionMethod::Stored)];
    write_zip(&archive, &samples)?;
    assert!(
        fs::metadata(&archive)?.len() < BLOCK,
        "本用例必须使用小于 64 KiB 的归档"
    );

    let archive_bytes = fs::read(&archive)?;
    let archive_allocated = allocated(&archive);
    let result = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    );
    match &result {
        Ok(released) => println!("无完整块归档返回 Ok({released})"),
        Err(error) => println!("无完整块归档被拒绝: {error:#}"),
    }

    assert!(archive.is_file(), "没有完整 64 KiB 块时不得删除源包");
    assert_eq!(fs::read(&archive)?, archive_bytes, "不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得误释放源包空间");
    Ok(())
}

/// 构造一个最小 Stored ZIP，用来写入 zip 写入器通常不接受的危险条目名。
fn build_raw_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in entries {
        let name = name.as_bytes();
        let crc = crc32fast::hash(data);
        let size = u32::try_from(data.len()).expect("样本长度必须能放进 u32");
        let offset = u32::try_from(out.len()).expect("样本归档必须小于 4 GiB");
        let name_len = u16::try_from(name.len()).expect("条目名必须能放进 u16");

        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0x0800_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0x0021_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x0021_u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }

    let count = u16::try_from(entries.len()).expect("条目数必须能放进 u16");
    let cd_offset = u32::try_from(out.len()).expect("样本归档必须小于 4 GiB");
    let cd_size = u32::try_from(central.len()).expect("中央目录必须小于 4 GiB");
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

/// 路径穿越条目必须被拒绝；若目标父目录已有同名文件，也绝不能被覆盖。
#[test]
fn path_traversal_is_rejected_without_escaping_or_overwriting() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("traversal.zip");
    let dest = tmp.path().join("out");
    let sentinel = tmp.path().join("escape.bin");
    fs::write(&sentinel, b"outside sentinel")?;

    let payload = deterministic(0x7A7A, 256);
    let nested = deterministic(0x7B7B, 256);
    let bytes = build_raw_zip(&[
        ("../escape.bin", payload.as_slice()),
        ("nested/../../escape.bin", nested.as_slice()),
    ]);
    fs::write(&archive, &bytes)?;
    let archive_allocated = allocated(&archive);

    let error = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    )
    .expect_err("路径穿越条目必须被拒绝");
    println!("路径穿越被拒绝: {error:#}");

    assert_eq!(
        fs::read(&sentinel)?,
        &b"outside sentinel"[..],
        "目标父目录中的同名文件不得被覆盖"
    );
    assert!(
        !dest.join("escape.bin").exists(),
        "不得把穿越条目写进目标目录"
    );
    assert_eq!(fs::read(&archive)?, bytes, "不得改动源包");
    assert_eq!(allocated(&archive), archive_allocated, "不得释放源包空间");
    Ok(())
}

/// 崩溃子进程入口。未由父测试设置环境变量时只跳过，绝不自行操作。
const CRASH_CHILD_ROOT_ENV: &str = "NEWZIP_RECLAIM_CRASH_CHILD_ROOT";
const CRASH_CHILD_TEST: &str = "reclaim_crash_child_entry";
const CRASH_EXIT: i32 = 79;
const DIR_MARKER: &str = "NEWZIP-CRASH-DIR=";
const ALLOC_MARKER: &str = "NEWZIP-CRASH-ALLOC=";
const LEN_MARKER: &str = "NEWZIP-CRASH-LEN=";

/// 真正进程崩溃：子测试在父测试的临时目录下自行新建随机目录和 ZIP，
/// 首项成功回收后直接 `process::exit(79)`，不跑任何析构。
#[test]
fn reclaim_crash_child_entry() -> Result<()> {
    let Some(root) = std::env::var_os(CRASH_CHILD_ROOT_ENV) else {
        eprintln!("跳过崩溃续解子进程入口：{CRASH_CHILD_ROOT_ENV} 未设置");
        return Ok(());
    };
    let root = PathBuf::from(root);
    if !root.is_absolute() || !root.is_dir() {
        return Err(anyhow!("子进程根目录无效: {}", root.display()));
    }

    // 只新建随机子目录；ZIP 也只 create_new。绝不接受或触碰既有样本。
    let child_dir = Builder::new()
        .prefix(".newzip-crash-")
        .tempdir_in(&root)
        .context("子进程必须能在父测试临时目录下新建随机目录")?;
    let dir = child_dir.path().to_path_buf();
    let archive = dir.join("crash.zip");
    let dest = dir.join("out");
    let samples = standard_samples();
    write_new_zip(&archive, &samples)?;

    let logical_len = fs::metadata(&archive)?.len();
    let allocated_before = allocated(&archive);
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{DIR_MARKER}{}", dir.display())?;
    writeln!(stdout, "{ALLOC_MARKER}{allocated_before}")?;
    writeln!(stdout, "{LEN_MARKER}{logical_len}")?;
    stdout.flush()?;

    let result = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |done, _, _| {
            if done == 1 {
                println!("子进程首项回收完成，立即 process::exit({CRASH_EXIT})");
                let _ = std::io::stdout().flush();
                std::process::exit(CRASH_EXIT);
            }
        },
    );
    Err(anyhow!(
        "子进程首项回收后未按预期退出: {result:?}; 源包={} 目标={}",
        archive.display(),
        dest.display()
    ))
}

struct CrashState {
    dir: PathBuf,
    allocated_before: u64,
    logical_len: u64,
}

fn parse_marker<'a>(stdout: &'a str, marker: &str) -> Option<&'a str> {
    stdout.lines().find_map(|line| line.strip_prefix(marker))
}

fn parse_crash_state(stdout: &str) -> Result<CrashState> {
    let dir = parse_marker(stdout, DIR_MARKER)
        .ok_or_else(|| anyhow!("子进程未报告崩溃现场目录；stdout={stdout}"))?;
    let allocated_before = parse_marker(stdout, ALLOC_MARKER)
        .ok_or_else(|| anyhow!("子进程未报告回收前占用；stdout={stdout}"))?
        .parse()
        .context("子进程报告的回收前占用不是整数")?;
    let logical_len = parse_marker(stdout, LEN_MARKER)
        .ok_or_else(|| anyhow!("子进程未报告源包长度；stdout={stdout}"))?
        .parse()
        .context("子进程报告的源包长度不是整数")?;
    Ok(CrashState {
        dir: PathBuf::from(dir),
        allocated_before,
        logical_len,
    })
}

/// 父测试：启动同测试程序的精确子测试，断言其按约定退出码崩溃，现场
/// 完整保留；随后在本进程续解，逐文件精确比对并确认源包与清单消失。
#[test]
fn crash_after_first_reclaim_then_resume_restores_everything() -> Result<()> {
    let tmp = TempDir::new()?;
    let output = Command::new(std::env::current_exe()?)
        .arg("--exact")
        .arg("--nocapture")
        .arg(CRASH_CHILD_TEST)
        .env(CRASH_CHILD_ROOT_ENV, tmp.path())
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(CRASH_EXIT),
        "子进程必须按约定 process::exit({CRASH_EXIT})；stdout={stdout}; stderr={stderr}"
    );

    let state = parse_crash_state(stdout.as_ref())?;
    assert!(
        state.dir.starts_with(tmp.path()),
        "子进程目录必须位于本用例临时目录内: {}",
        state.dir.display()
    );
    let archive = state.dir.join("crash.zip");
    let dest = state.dir.join("out");
    let samples = standard_samples();

    assert!(archive.is_file(), "进程崩溃后源包必须保留");
    assert_eq!(
        fs::metadata(&archive)?.len(),
        state.logical_len,
        "回收不得改变源包逻辑长度"
    );
    let allocated_after = allocated(&archive);
    assert!(
        allocated_after + BLOCK <= state.allocated_before,
        "崩溃前首项回收必须真实释放源包占用: {} -> {allocated_after}",
        state.allocated_before
    );
    assert!(
        manifest(&dest).is_file(),
        "崩溃后必须保留 {MANIFEST} 恢复清单"
    );
    assert_outputs(&dest, &samples[..1])?;
    for sample in &samples[1..] {
        assert!(
            !dest.join(sample.name).exists(),
            "崩溃后不应存在尚未完成的 {}",
            sample.name
        );
    }

    let released =
        newzip::reclaim::run(&archive, &dest, true, &AtomicBool::new(false), |_, _, _| {})?;
    println!("崩溃续解完成，续解阶段释放 {released} 字节");

    assert!(!archive.exists(), "续解成功后应移除源包");
    assert!(!manifest(&dest).exists(), "续解成功后应移除恢复清单");
    assert_outputs(&dest, &samples)?;
    Ok(())
}

/// 只含一个大块文件和一个 0 字节普通文件：两者都必须正确落盘并成功回收。
#[test]
fn large_block_and_zero_byte_file_succeed() -> Result<()> {
    let tmp = TempDir::new()?;
    let archive = tmp.path().join("large-and-empty.zip");
    let dest = tmp.path().join("out");
    let samples = [
        file(
            "large.bin",
            0xB16B_00B5,
            2_100_000,
            CompressionMethod::Stored,
        ),
        file("empty.bin", 0xE000, 0, CompressionMethod::Stored),
    ];
    write_zip(&archive, &samples)?;
    assert!(fs::metadata(&archive)?.len() > BLOCK);

    let released = newzip::reclaim::run(
        &archive,
        &dest,
        false,
        &AtomicBool::new(false),
        |_, _, _| {},
    )?;
    println!("大块与空文件归档回收完成，释放 {released} 字节");
    assert!(released > 0, "大块归档必须真实释放空间");
    assert_outputs(&dest, &samples)?;
    let empty = dest.join("empty.bin");
    assert!(empty.is_file(), "0 字节普通文件必须落盘");
    assert_eq!(fs::metadata(&empty)?.len(), 0, "0 字节输出长度必须为 0");
    assert!(!archive.exists(), "成功后应移除源包");
    assert!(!manifest(&dest).exists(), "成功后应移除恢复清单");
    Ok(())
}
