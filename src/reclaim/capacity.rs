//! 首次省空间解压的目标盘可用空间预检。
//!
//! 这里只计算并查询，绝不创建输出或释放源数据。估算严格按 `materialize` 的
//! 条目顺序、以及 `chunks::finish` 的 16 MiB 分块与边界回溯顺序模拟“先写后收”；
//! 取已写输出减去同卷源数据可能回收量后的峰值。它是没有额外余量的下限，
//! 通过预检并不代表整个解压过程一定够用。

use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, anyhow, bail};

use super::{BLOCK, Plan, check_cancel, chunks, ntfs, source};
use crate::extract::ReclaimFile;

/// 必须与 `chunks::finish` 的分块大小一致；尾块可以小于这个值。
const CHUNK: u64 = 16 * 1024 * 1024;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        directory_name: *const u16,
        free_bytes_available_to_caller: *mut u64,
        total_number_of_bytes: *mut u64,
        total_number_of_free_bytes: *mut u64,
    ) -> i32;
}

/// 在目标尚不存在、父目录已经锁定之后调用；任何失败都发生在创建输出之前。
pub(super) fn preflight(
    source: &source::Source,
    plan: &Plan,
    parent: &Path,
    parent_lock: &File,
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel)?;
    // 同一目录中的全部源卷都位于同一 NTFS 卷；首卷身份中的卷序列号与
    // `ntfs::identity` 使用的目标卷序列号可以直接比较。
    let target_volume = ntfs::identity(parent_lock)
        .with_context(|| format!("读取目标父目录 {} 的卷身份失败", parent.display()))?
        .0;
    let same_volume = source.id().0 == target_volume;
    let required = minimum_required(
        &plan.files,
        plan.streaming,
        same_volume,
        |start, end| source.reclaimable(start, end),
        cancel,
    )?;
    let available = user_available(parent)?;
    check_cancel(cancel)?;
    ensure_capacity(parent, required, available)
}

/// 按真实写入顺序估算开始时至少需要的用户可用字节数。
///
/// `reclaimable` 就是 `source.reclaimable` 的每卷物理对齐计算。源与目标跨卷时
/// 完全不扣减，因为释放源卷不会增加目标卷的可用空间。分块回收的相邻区间虽然
/// 会为边界回溯而重叠，但对齐后的完整块正好首尾相接，因此不另加整项回收，
/// 也不会重复记账。
fn minimum_required(
    files: &[ReclaimFile],
    streaming: bool,
    same_volume: bool,
    mut reclaimable: impl FnMut(u64, u64) -> Result<u64>,
    cancel: &AtomicBool,
) -> Result<u64> {
    let mut used = 0_i128;
    let mut peak = 0_u64;
    for file in files {
        check_cancel(cancel)?;
        if streaming && chunks::eligible(file) {
            let mut chunk_start = 0_u64;
            while chunk_start < file.size {
                check_cancel(cancel)?;
                let chunk_end = chunk_start.saturating_add(CHUNK).min(file.size);
                write_bytes(&mut used, &mut peak, chunk_end - chunk_start)?;
                if same_volume {
                    // 与 chunks::finish 相同：首块从条目起点开始，后续块最多向前
                    // 回溯 BLOCK - 1 字节，终点始终是本块真实末尾。
                    let release_start = file
                        .start
                        .checked_add(chunk_start.saturating_sub(BLOCK - 1))
                        .ok_or_else(|| anyhow!("容量估算的释放起点溢出"))?;
                    let release_end = file
                        .start
                        .checked_add(chunk_end)
                        .ok_or_else(|| anyhow!("容量估算的释放终点溢出"))?;
                    reclaim_bytes(&mut used, reclaimable(release_start, release_end)?)?;
                }
                check_cancel(cancel)?;
                chunk_start = chunk_end;
            }
        } else {
            // 普通条目先完整落盘，再按整个压缩区间逐卷回收。
            write_bytes(&mut used, &mut peak, file.size)?;
            if same_volume {
                reclaim_bytes(&mut used, reclaimable(file.start, file.end)?)?;
            }
            check_cancel(cancel)?;
        }
    }
    Ok(peak)
}

/// 写入会抬高净占用；峰值只可能出现在释放之前。
fn write_bytes(used: &mut i128, peak: &mut u64, bytes: u64) -> Result<()> {
    *used = used
        .checked_add(i128::from(bytes))
        .ok_or_else(|| anyhow!("容量估算的已写字节数溢出"))?;
    let current = u64::try_from((*used).max(0))
        .map_err(|_| anyhow!("容量估算溢出，最低可用空间超出 64 位字节范围"))?;
    *peak = (*peak).max(current);
    Ok(())
}

/// 只有确实位于目标卷的源数据回收才能降低目标盘的净占用。
fn reclaim_bytes(used: &mut i128, bytes: u64) -> Result<()> {
    *used = used
        .checked_sub(i128::from(bytes))
        .ok_or_else(|| anyhow!("容量估算的回收字节数溢出"))?;
    Ok(())
}

fn ensure_capacity(parent: &Path, required: u64, available: u64) -> Result<()> {
    if required <= available {
        return Ok(());
    }
    let shortage = required - available;
    bail!(
        "目标盘可用空间不足，已在写入和回收前停止：按实际顺序估算，开始时最低需要 {required} 字节，当前用户可用 {available} 字节，差额 {shortage} 字节。原卷未释放，目标目录未创建。请清理目标盘、改选空间更多的本地 NTFS 盘，或先备份后使用普通解压。该估算是不额外保留余量的下限，即使通过也不保证解压全程一定够用：{}",
        parent.display()
    )
}

/// 查询目标父目录所在卷对当前用户实际可用的字节数（包含配额限制）。
fn user_available(parent: &Path) -> Result<u64> {
    #[cfg(test)]
    if let Some(available) = TEST_AVAILABLE.with(|slot| slot.get()) {
        return Ok(available);
    }

    let mut wide: Vec<u16> = parent.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        bail!("目标父目录路径为空或包含内嵌空字符：{}", parent.display());
    }
    wide.push(0);
    let mut available = 0_u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(
            anyhow::Error::new(io::Error::last_os_error()).context(format!(
                "GetDiskFreeSpaceExW 查询目标父目录 {} 的用户可用空间失败",
                parent.display()
            )),
        );
    }
    Ok(available)
}

#[cfg(test)]
thread_local! {
    /// 测试线程自己的容量故障点；生产构建不包含此状态。
    static TEST_AVAILABLE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
struct AvailableOverride;

#[cfg(test)]
impl Drop for AvailableOverride {
    fn drop(&mut self) {
        TEST_AVAILABLE.with(|slot| slot.set(None));
    }
}

#[cfg(test)]
fn override_available(available: u64) -> AvailableOverride {
    TEST_AVAILABLE.with(|slot| slot.set(Some(available)));
    AvailableOverride
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    use anyhow::Result;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    use super::{
        BLOCK, CHUNK, ensure_capacity, minimum_required, override_available, user_available,
    };
    use crate::extract::ReclaimFile;

    fn file(index: usize, size: u64, stored: bool, start: u64, end: u64) -> ReclaimFile {
        ReclaimFile {
            index,
            path: PathBuf::from(format!("{index}.bin")),
            size,
            stored,
            start,
            end,
            crc: 0,
        }
    }

    /// 单卷上与 `Source::reclaimable` 相同的 64 KiB 向内对齐计算。
    fn aligned(start: u64, end: u64) -> u64 {
        let low = start.div_ceil(BLOCK) * BLOCK;
        let high = end / BLOCK * BLOCK;
        high.saturating_sub(low)
    }

    #[test]
    fn ordinary_files_follow_plan_order_and_mix_stored_with_deflate() -> Result<()> {
        let first = file(0, 100, false, 0, 80);
        let second = file(1, 50, true, 100, 140);
        let cancel = AtomicBool::new(false);
        let reclaim = |start, end| Ok(end - start);

        // 第一项：100 - 80 = 20；第二项写入时达到 70，峰值仍是 100。
        assert_eq!(
            minimum_required(
                &[first.clone(), second.clone()],
                false,
                true,
                reclaim,
                &cancel
            )?,
            100
        );
        // 改变顺序后第二项写入前只有 10 字节净占用，写入时峰值变为 110。
        assert_eq!(
            minimum_required(&[second, first], false, true, reclaim, &cancel)?,
            110
        );
        Ok(())
    }

    #[test]
    fn streaming_only_chunks_eligible_stored_entries() -> Result<()> {
        // chunks::eligible 要求 Stored 且不小于 64 MiB（正好四个完整块）。
        let big = 4 * CHUNK;
        let stored = file(0, big, true, 0, big);
        let deflated = file(1, big, false, 0, big);
        let small_stored = file(2, big - 1, true, 0, big - 1);
        let cancel = AtomicBool::new(false);

        // 对齐条目逐块先写后收：峰值只剩一个块。
        assert_eq!(
            minimum_required(&[stored], true, true, |s, e| Ok(aligned(s, e)), &cancel)?,
            CHUNK
        );
        // 即使很大，Deflate 也必须先写完整项；小于 64 MiB 的 Stored 同理。
        assert_eq!(
            minimum_required(&[deflated], true, true, |s, e| Ok(aligned(s, e)), &cancel)?,
            big
        );
        assert_eq!(
            minimum_required(
                &[small_stored],
                true,
                true,
                |s, e| Ok(aligned(s, e)),
                &cancel,
            )?,
            big - 1
        );
        Ok(())
    }

    #[test]
    fn chunks_use_real_tail_and_backtrack_without_double_counting() -> Result<()> {
        // 必须达到 chunks::eligible 的 64 MiB 下限才走分块路径；再多出 123 字节尾块。
        let tail = 123_u64;
        let size = 4 * CHUNK + tail;
        let stored = file(0, size, true, 1, 1 + size);
        let cancel = AtomicBool::new(false);
        let mut ranges = Vec::new();
        let required = minimum_required(
            &[stored],
            true,
            true,
            |start, end| {
                ranges.push((start, end));
                Ok(aligned(start, end))
            },
            &cancel,
        )?;

        assert_eq!(ranges.len(), 5, "123 字节尾块必须单独模拟，不能进位成整块");
        assert_eq!(ranges[0], (1, CHUNK + 1));
        assert_eq!(ranges[1], (CHUNK - BLOCK + 2, 2 * CHUNK + 1));
        assert_eq!(ranges[2], (2 * CHUNK - BLOCK + 2, 3 * CHUNK + 1));
        assert_eq!(ranges[3], (3 * CHUNK - BLOCK + 2, 4 * CHUNK + 1));
        assert_eq!(ranges[4], (4 * CHUNK - BLOCK + 2, 1 + size));
        // 未对齐条目第二块写入前仍保留一个 64 KiB 边界，因此峰值是 CHUNK + BLOCK。
        assert_eq!(required, CHUNK + BLOCK);

        ranges.clear();
        let exact = file(1, 4 * CHUNK, true, 0, 4 * CHUNK);
        assert_eq!(
            minimum_required(
                &[exact],
                true,
                true,
                |start, end| {
                    ranges.push((start, end));
                    Ok(aligned(start, end))
                },
                &cancel,
            )?,
            CHUNK
        );
        assert_eq!(ranges.len(), 4, "整倍数末尾不能再生成空块");
        Ok(())
    }

    #[test]
    fn different_source_and_target_volumes_never_offset_usage() -> Result<()> {
        let files = [
            file(0, 4 * BLOCK, true, 0, 4 * BLOCK),
            file(1, 100, false, 4 * BLOCK, 4 * BLOCK + 50),
        ];
        let required = minimum_required(
            &files,
            false,
            false,
            |_, _| panic!("跨卷时不应把源盘回收量记到目标盘"),
            &AtomicBool::new(false),
        )?;
        assert_eq!(required, 4 * BLOCK + 100);
        Ok(())
    }

    #[test]
    fn source_reclaim_is_applied_per_volume_not_across_volume_edges() -> Result<()> {
        // 两个虚拟卷长分别为 BLOCK + 100 和 BLOCK - 50。整段若错误地跨卷
        // 对齐会回收 2 * BLOCK；逐卷对齐实际只能回收第一卷的一个块。
        let lengths = [BLOCK + 100, BLOCK - 50];
        let total = lengths.iter().sum::<u64>();
        let reclaim = |start: u64, end: u64| {
            let mut base = 0_u64;
            let mut bytes = 0_u64;
            for length in lengths {
                let low = start.max(base);
                let high = end.min(base + length);
                if low < high {
                    bytes += aligned(low - base, high - base);
                }
                base += length;
            }
            Ok(bytes)
        };
        // 后一项不再回收，用来把第一项回收后的净占用反映到峰值中。
        let files = [
            file(0, total, false, 0, total),
            file(1, 2 * BLOCK, false, total, total),
        ];
        assert_eq!(
            minimum_required(&files, false, true, reclaim, &AtomicBool::new(false))?,
            3 * BLOCK + 50
        );
        Ok(())
    }

    #[test]
    fn arithmetic_overflow_and_cancellation_are_errors() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let huge = file(0, u64::MAX, false, 0, 0);
        let error = minimum_required(
            &[huge.clone(), huge.clone()],
            false,
            false,
            |_, _| Ok(0),
            &cancel,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("溢出"), "{error:#}");

        cancel.store(true, Ordering::SeqCst);
        let error = minimum_required(&[huge], false, true, |_, _| Ok(0), &cancel).unwrap_err();
        assert!(format!("{error:#}").contains("操作已取消"), "{error:#}");

        // 回调期间取消也必须在下一项或任何真实创建之前传回。
        cancel.store(false, Ordering::SeqCst);
        let ordinary = file(1, 100, false, 0, 100);
        let error = minimum_required(
            &[ordinary],
            false,
            true,
            |_, _| {
                cancel.store(true, Ordering::SeqCst);
                Ok(0)
            },
            &cancel,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("操作已取消"), "{error:#}");
        Ok(())
    }

    #[test]
    fn exact_capacity_is_accepted_and_shortage_is_explicit() {
        let parent = Path::new(r"C:\target");
        assert!(ensure_capacity(parent, 100, 100).is_ok());
        let error = ensure_capacity(parent, 101, 100).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("最低需要 101 字节"), "{message}");
        assert!(message.contains("当前用户可用 100 字节"), "{message}");
        assert!(message.contains("差额 1 字节"), "{message}");
        assert!(message.contains("原卷未释放"), "{message}");
    }

    /// 生产路径必须真的调用 `GetDiskFreeSpaceExW`；前面的用例都走测试注入，
    /// 这里用真实目录确认系统调用返回成功而不是常量或占位值。
    #[test]
    fn real_api_query_succeeds_for_manifest_dir() -> Result<()> {
        let available = user_available(Path::new(env!("CARGO_MANIFEST_DIR")))?;
        assert!(available > 0, "可用空间应大于 0，实际 {available}");
        Ok(())
    }

    /// 空路径在调用系统 API 之前就被拒绝，错误里不出现编码细节。
    #[test]
    fn empty_parent_is_rejected_before_the_syscall() {
        let error = user_available(Path::new("")).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("目标父目录路径为空"), "{message}");
    }

    /// 用可控容量走真实 fresh_run 入口，证明拒绝早于目录创建和源卷回收。
    #[test]
    fn simulated_low_capacity_preserves_source_and_creates_nothing() -> Result<()> {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("capacity-tests");
        fs::create_dir_all(&base)?;
        let dir = tempfile::Builder::new()
            .prefix("newzip-capacity-")
            .tempdir_in(&base)?;
        let archive = dir.path().join("low.zip");
        let mut writer = ZipWriter::new(File::create(&archive)?);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.start_file("payload.bin", options)?;
        writer.write_all(&vec![0x5A_u8; usize::try_from(2 * BLOCK)?])?;
        drop(writer.finish()?);
        let before = fs::read(&archive)?;
        let dest = dir.path().join("output");
        let _available = override_available(0);

        let error = crate::reclaim::run(
            &archive,
            &dest,
            false,
            &AtomicBool::new(false),
            |_, _, _| {},
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("目标盘可用空间不足"), "{message}");
        assert!(message.contains("目标目录未创建"), "{message}");
        assert!(!dest.exists(), "低空间拒绝不能提前创建目标目录");
        assert_eq!(fs::read(&archive)?, before, "原卷必须逐字节保持不变");
        Ok(())
    }
}
