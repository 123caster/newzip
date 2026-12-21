//! 测试专用的“磁盘满”故障点。
//!
//! 本模块只在 `cfg(test)` 下由父模块编译并调用：`finish` 的每次 stage 写入都经过
//! [`write_all`]，它可以在真实写出一段前缀后返回 `ERROR_DISK_FULL`（112），
//! 用来在没有写满真实磁盘的前提下覆盖短写、失败保留与显式续解。
//!
//! 故障点放在线程局部变量中且只生效一次，不使用环境变量，也没有跨线程共享状态。
//! 正常构建根本不包含本文件，生产逻辑不受影响。

use std::cell::RefCell;
use std::io::{self, Seek, Write};

/// Windows `ERROR_DISK_FULL`，与 `io::Error::from_raw_os_error` 配合使用。
const DISK_FULL: i32 = 112;

/// 一次性故障点：stage 的写入位置正好到达 `at` 时，真实写出 `prefix` 字节后失败。
struct Fault {
    /// 触发故障的 stage 绝对写入位置。
    at: u64,
    /// 失败前真实写出的前缀字节数。
    prefix: usize,
}

thread_local! {
    // 每个线程独立的一次性故障点；未设置时为空。
    static FAULT: RefCell<Option<Fault>> = const { RefCell::new(None) };
}

/// 设置一次性故障点；同一线程下一次位置匹配的写入触发后自动清除。
pub(super) fn arm(at: u64, prefix: usize) {
    FAULT.with(|slot| *slot.borrow_mut() = Some(Fault { at, prefix }));
}

/// 清除尚未触发的故障点，确保后续显式续解不会被测试故障干扰。
pub(super) fn disarm() {
    FAULT.with(|slot| *slot.borrow_mut() = None);
}

/// 代理一次 stage 写入：默认原样调用 `write_all`；命中故障点时先真实写出前缀，
/// 再返回 `ERROR_DISK_FULL`，让上层走真实的失败、保留与续解路径。
pub(super) fn write_all<W: Write + Seek>(writer: &mut W, data: &[u8]) -> io::Result<()> {
    let position = writer.stream_position()?;
    let triggered = FAULT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let hit = matches!(slot.as_ref(), Some(fault) if fault.at == position);
        if hit { slot.take() } else { None }
    });
    let Some(fault) = triggered else {
        return writer.write_all(data);
    };
    writer.write_all(&data[..fault.prefix.min(data.len())])?;
    Err(io::Error::from_raw_os_error(DISK_FULL))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    use anyhow::{Error, Result};
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    use super::super::BUFFER;
    use super::{arm, disarm};
    use crate::reclaim::run_streaming_volumes;

    /// 测试条目的固定大小：恰好 64 MiB，即至少四个完整的 16 MiB 块。
    const SIZE: u64 = 64 * 1024 * 1024;
    /// 每个 16 MiB 回收块。
    const CHUNK: u64 = 16 * 1024 * 1024;
    /// 磁盘回收的物理对齐单位。
    const BLOCK: u64 = 64 * 1024;
    /// 测试条目名与固定路径。
    const NAME: &str = "big.bin";
    const PART: &str = ".newzip-part-0";
    const MANIFEST: &str = ".newzip-recovery";
    /// 短写前缀与故障注入位置。
    const PREFIX: usize = 12_345;
    const DISK_FULL: i32 = 112;

    /// 在 `target/` 下建临时目录，确保位于本地 NTFS 固定盘上。
    fn sample_dir() -> Result<TempDir> {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("disk-full-tests");
        fs::create_dir_all(&base)?;
        Ok(tempfile::Builder::new()
            .prefix("newzip-disk-full-")
            .tempdir_in(&base)?)
    }

    /// 第 `offset` 个原始字节；取值 1..=251，保证正常数据中没有零字节。
    fn pattern_byte(offset: u64) -> u8 {
        (offset % 251) as u8 + 1
    }

    /// 从虚拟偏移 `offset` 开始填充确定性非零数据。
    fn fill_pattern(offset: u64, out: &mut [u8]) {
        for (position, byte) in (offset..).zip(out.iter_mut()) {
            *byte = pattern_byte(position);
        }
    }

    /// 自行生成单卷、Stored、非零的 64 MiB ZIP。
    fn build_archive(dir: &Path) -> Result<PathBuf> {
        let path = dir.join("disk-full.zip");
        let mut zip = ZipWriter::new(File::create(&path)?);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file(NAME, options)?;

        let mut buffer = vec![0_u8; BUFFER];
        let mut written = 0_u64;
        while written < SIZE {
            let take = usize::try_from(SIZE - written)?.min(BUFFER);
            fill_pattern(written, &mut buffer[..take]);
            zip.write_all(&buffer[..take])?;
            written += u64::try_from(take)?;
        }
        zip.finish()?;
        Ok(path)
    }

    /// 第一个本地文件头之后的数据起点；测试样本只含一个 Stored 条目。
    fn stored_data_start(archive: &Path) -> Result<u64> {
        let mut file = File::open(archive)?;
        let mut header = [0_u8; 30];
        file.read_exact(&mut header)?;
        assert_eq!(
            &header[..4],
            &0x0403_4b50_u32.to_le_bytes(),
            "测试样本必须以本地文件头开始"
        );
        assert_eq!(
            u16::from_le_bytes([header[8], header[9]]),
            0,
            "测试样本必须是 Stored 条目"
        );
        let name = u64::from(u16::from_le_bytes([header[26], header[27]]));
        let extra = u64::from(u16::from_le_bytes([header[28], header[29]]));
        Ok(30 + name + extra)
    }

    /// 从 `offset` 开始精确读取 `out` 长度。
    fn read_exact_at(path: &Path, offset: u64, out: &mut [u8]) -> Result<()> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(out)?;
        Ok(())
    }

    /// 流式计算文件 SHA256，避免把大文件整体读入内存。
    fn sha256_file(path: &Path) -> Result<[u8; 32]> {
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; BUFFER];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hasher.finalize().into())
    }

    /// 按同一确定性模式流式计算完整输出的 SHA256。
    fn expected_hash() -> Result<[u8; 32]> {
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; BUFFER];
        let mut written = 0_u64;
        while written < SIZE {
            let take = usize::try_from(SIZE - written)?.min(BUFFER);
            fill_pattern(written, &mut buffer[..take]);
            hasher.update(&buffer[..take]);
            written += u64::try_from(take)?;
        }
        Ok(hasher.finalize().into())
    }

    /// 首次运行：显式关闭续解。
    fn run_initial(archive: &Path, dest: &Path) -> Result<u64> {
        let approved = [archive.to_path_buf()];
        let cancel = AtomicBool::new(false);
        run_streaming_volumes(archive, &approved, dest, false, &cancel, |_, _, _| {})
    }

    /// 断言错误链里确实带 112（ERROR_DISK_FULL）。
    fn assert_disk_full(error: &Error) {
        let root = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<io::Error>())
            .unwrap_or_else(|| panic!("错误链中没有 io::Error: {error:#}"));
        assert_eq!(
            root.raw_os_error(),
            Some(DISK_FULL),
            "错误码必须为磁盘满: {error:#}"
        );
    }

    /// 清除故障后显式续解，并核对完整输出、stage、清单与源包清理。
    fn resume_and_verify(archive: &Path, dest: &Path) -> Result<()> {
        let approved = [archive.to_path_buf()];
        let cancel = AtomicBool::new(false);
        let expected = expected_hash()?;
        run_streaming_volumes(archive, &approved, dest, true, &cancel, |_, _, _| {})?;

        let output = dest.join(NAME);
        assert_eq!(fs::metadata(&output)?.len(), SIZE, "续解输出长度不符");
        assert_eq!(
            sha256_file(&output)?,
            expected,
            "续解输出与已知原始数据不一致"
        );
        assert!(!dest.join(PART).exists(), "续解成功后分块临时文件必须清理");
        assert!(!dest.join(MANIFEST).exists(), "续解成功后专属清单必须清理");
        assert!(!archive.exists(), "续解成功后源包必须按句柄删除");
        Ok(())
    }

    #[test]
    fn disk_full_first_chunk_short_write_keeps_source_then_resumes() -> Result<()> {
        let dir = sample_dir()?;
        let archive = build_archive(dir.path())?;
        let source_hash = sha256_file(&archive)?;
        let dest = dir.path().join("out");

        // 第一块的第二次 1 MiB 写入位置触发：真实写出 12345 字节后报磁盘满。
        let first_fault = u64::try_from(BUFFER)?;
        arm(first_fault, PREFIX);
        let error = run_initial(&archive, &dest).expect_err("首个 16 MiB 未写完时必须失败");
        disarm();
        assert_disk_full(&error);

        let part = dest.join(PART);
        assert_eq!(
            fs::metadata(&part)?.len(),
            first_fault + u64::try_from(PREFIX)?,
            "stage 必须精确保留已真实写出的前缀"
        );
        assert!(dest.join(MANIFEST).is_file(), "失败后专属清单必须保留");
        assert!(archive.is_file(), "失败后源包必须保留");
        assert!(!dest.join(NAME).exists(), "失败时不得出现最终输出");
        assert_eq!(
            sha256_file(&archive)?,
            source_hash,
            "首个 16 MiB 未写完时源包必须逐字节不变"
        );

        resume_and_verify(&archive, &dest)?;
        Ok(())
    }

    #[test]
    fn disk_full_second_chunk_short_write_keeps_unfinished_range_then_resumes() -> Result<()> {
        let dir = sample_dir()?;
        let archive = build_archive(dir.path())?;
        let source_len = fs::metadata(&archive)?.len();
        let data_start = stored_data_start(&archive)?;
        let dest = dir.path().join("out");

        // 第一块完整写入、复核并释放后，在第二块起点真实写出 12345 字节再报磁盘满。
        arm(CHUNK, PREFIX);
        let error = run_initial(&archive, &dest).expect_err("第二块写入时必须失败");
        disarm();
        assert_disk_full(&error);

        let part = dest.join(PART);
        assert_eq!(
            fs::metadata(&part)?.len(),
            CHUNK + u64::try_from(PREFIX)?,
            "stage 必须精确保留第一块与第二块前缀"
        );
        assert!(dest.join(MANIFEST).is_file(), "失败后专属清单必须保留");
        assert!(archive.is_file(), "失败后源包必须保留");
        assert_eq!(
            fs::metadata(&archive)?.len(),
            source_len,
            "回收不得改变源包长度"
        );
        assert!(!dest.join(NAME).exists(), "失败时不得出现最终输出");

        // 第一块已按物理对齐释放：对应源区间必须读到全零。
        let aligned_low = data_start.div_ceil(BLOCK) * BLOCK;
        let aligned_high = (data_start + CHUNK) / BLOCK * BLOCK;
        assert!(
            aligned_low < aligned_high,
            "第一块必须至少覆盖一个完整的 64 KiB 块"
        );
        let mut released = vec![0_u8; usize::try_from(aligned_high - aligned_low)?];
        read_exact_at(&archive, aligned_low, &mut released)?;
        assert!(
            released.iter().all(|&byte| byte == 0),
            "已释放的第一块源区间必须全为零"
        );

        // 未完成的第二块整个源区间仍必须与原始非零数据逐字节一致。
        let mut unfinished = vec![0_u8; usize::try_from(CHUNK)?];
        read_exact_at(&archive, data_start + CHUNK, &mut unfinished)?;
        let mut expected = vec![0_u8; usize::try_from(CHUNK)?];
        fill_pattern(CHUNK, &mut expected);
        assert_eq!(unfinished, expected, "未完成的第二块源区间必须逐字节完好");

        resume_and_verify(&archive, &dest)?;
        Ok(())
    }
}
