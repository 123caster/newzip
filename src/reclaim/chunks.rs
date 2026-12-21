//! 真实未压缩大文件的“边写边回收”。
//!
//! 父模块负责授权、预检、清单与最终源卷清理；这里只做两段机械动作：
//! * [`prepare`] 只读：把已写入的分段前缀与源卷组的真实剩余字节拼成完整文件流，
//!   一次算出整个文件的 SHA256、CRC32 与每块 SHA256，逐项与调用方的期望值比较，
//!   通过后交回持有独占锁的 [`Prepared`]；
//! * [`finish`] 写入：从真实已有长度继续补足每个 16 MiB 块（已完整的块也重读复核），
//!   flush + `sync_all` 后从同一个锁定句柄重读该块核对摘要，再按物理对齐整块释放
//!   该块的源区间，并当场用回调报告本次新增释放字节；首块之后释放起点还会向前
//!   回溯至多 `BLOCK - 1` 字节，把上一块尾部那截未对齐的 64 KiB 边界随本块一起
//!   收回，不让它随文件变大线性堆积；整个文件完成后复核长度、CRC 与 SHA256，最后
//!   按句柄原子重命名到最终输出（绝不覆盖），返回仍然独占打开的句柄。
//!
//! 安全约束：
//! * 分段文件固定为目标根目录下的 `.newzip-part-{index}`，与用户路径无关；
//! * 已存在的分段文件只在续写时由 `ntfs::source` 以“独占读写 + DELETE、普通文件、
//!   单链接、非重解析点”打开；首次运行发现遗留分段文件就拒绝，绝不覆盖或截断；
//! * 任何失败或取消都不删除、不改名分段文件，锁一直保持到调用方决定；
//! * 只按句柄操作（新建、读取、写入、重命名），绝不按路径删除或覆盖；
//! * 释放区间永远落在本条目已复核过的字节内：首块从 `file.start` 起，其后每块最多
//!   向前回溯 `BLOCK - 1` 字节去补收上一块尾部的边界；`source.release` 在每卷真实
//!   偏移上向内对齐，只释放该卷内部完整的块，对已清零的块只回报 0 增量，因此既不
//!   重复回收整块、不越过已验证区间，也不会碰到条目前的头部、别的条目或分卷标记；
//! * 源卷组的最终删除由旧逻辑负责，这里绝不删除源卷。

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, anyhow, bail};
use crc32fast::Hasher as Crc32;
use sha2::{Digest, Sha256};

use super::{check_cancel, ntfs, source, verify_locked_file};
use crate::extract::ReclaimFile;

/// 单个分块：16 MiB，块边界就是复核的粒度；回收在此基础上再按 64 KiB 物理块对齐。
const CHUNK: u64 = 16 * 1024 * 1024;
/// 流式读写的缓冲上限：1 MiB。
const BUFFER: usize = 1024 * 1024;
/// 只有不小于 64 MiB 的真实未压缩条目才值得边写边回收。
const MIN_SIZE: u64 = 64 * 1024 * 1024;

/// [`prepare`] 只读通过后的续写状态：独占的分段锁、每块摘要与真实已有长度。
pub(super) struct Prepared {
    /// 已存在分段文件的独占句柄；首次运行时为 `None`，由 [`finish`] 原子新建。
    part: Option<File>,
    /// 真实已有字节数，可能停在块中间；续写从这里开始，绝不截断。
    length: u64,
    /// 覆盖整个文件内容的每块 SHA256，下标即块序号。
    chunks: Vec<[u8; 32]>,
    /// 分段文件的固定路径，只用于诊断信息。
    part_path: PathBuf,
}

/// 流式摘要累加器：整文件 SHA256、CRC32 与按 16 MiB 切分的每块 SHA256 一次读齐。
struct Digests {
    whole: Sha256,
    crc: Crc32,
    chunk: Sha256,
    filled: u64,
    total: u64,
    per_chunk: Vec<[u8; 32]>,
}

impl Digests {
    fn new() -> Self {
        Digests {
            whole: Sha256::new(),
            crc: Crc32::new(),
            chunk: Sha256::new(),
            filled: 0,
            total: 0,
            per_chunk: Vec::new(),
        }
    }

    /// 追加一段数据；块边界按 16 MiB 的整文件偏移切分，与调用方的分次读取无关。
    fn feed(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.whole.update(data);
        self.crc.update(data);
        self.total = self
            .total
            .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        let mut offset = 0usize;
        while offset < data.len() {
            let remaining = data.len() - offset;
            let room = usize::try_from(CHUNK - self.filled).unwrap_or(remaining);
            let take = room.min(remaining);
            if take == 0 {
                break;
            }
            self.chunk.update(&data[offset..offset + take]);
            self.filled += u64::try_from(take).unwrap_or(0);
            offset += take;
            if self.filled == CHUNK {
                let done = std::mem::replace(&mut self.chunk, Sha256::new());
                self.per_chunk.push(done.finalize().into());
                self.filled = 0;
            }
        }
    }

    /// 收尾：返回（整文件 SHA256、CRC32、每块摘要、已读总长）。
    fn finish(mut self) -> ([u8; 32], u32, Vec<[u8; 32]>, u64) {
        if self.filled > 0 {
            let done = std::mem::replace(&mut self.chunk, Sha256::new());
            self.per_chunk.push(done.finalize().into());
            self.filled = 0;
        }
        let total = self.total;
        let per_chunk = std::mem::take(&mut self.per_chunk);
        (
            self.whole.finalize().into(),
            self.crc.finalize(),
            per_chunk,
            total,
        )
    }
}

/// 真正未压缩、足够大且压缩区间与大小严格一致的条目才允许边写边回收。
///
/// `end - start == size` 保证 `start..end` 恰好就是这个条目的原始字节，
/// 因此释放该区间只会丢掉已经复核过的内容，不会碰到别的条目或头部。
pub(super) fn eligible(file: &ReclaimFile) -> bool {
    file.stored && file.size >= MIN_SIZE && file.end.checked_sub(file.start) == Some(file.size)
}

/// 分段文件的固定路径：目标根目录下 `.newzip-part-{index}`，不含用户给出的相对路径。
pub(super) fn path(dest: &Path, file: &ReclaimFile) -> PathBuf {
    dest.join(format!(".newzip-part-{}", file.index))
}

/// 块数：除最后一块外都是完整的 16 MiB。
fn chunk_count(size: u64) -> Result<usize> {
    usize::try_from(size.div_ceil(CHUNK)).map_err(|_| anyhow!("分块数量超出本机范围"))
}

/// 入口共用的前置校验：只有存储方式的大文件会走到这里，区间也必须落在源卷组内。
fn validate(source: &source::Source, file: &ReclaimFile) -> Result<()> {
    if !eligible(file) {
        bail!(
            "条目 {}（{}）不满足边写边回收条件：只有未压缩、不小于 64 MiB 且压缩区间与大小一致的条目才使用分段回收",
            file.index,
            file.path.display()
        );
    }
    if file.end > source.len() {
        bail!(
            "条目 {} 的压缩区间终点 {} 超出源卷组长度 {}，拒绝处理",
            file.index,
            file.end,
            source.len()
        );
    }
    Ok(())
}

/// 最终输出必须尚不存在；这里只检查，绝不创建、覆盖或链接。
fn ensure_missing(target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(_) => bail!("最终输出 {} 已存在，拒绝覆盖", target.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("检查最终输出 {} 失败", target.display())),
    }
}

/// 打开（或确认不存在）分段文件，返回独占句柄与真实已有长度。
///
/// 续写时才用 `ntfs::source` 打开：要求普通文件、单链接、非重解析点，索取
/// 读 + 写 + DELETE 且不共享。只有“确实不存在”才视为 0 字节；其它打开失败
/// 一律上报，绝不退化成“重新新建”。
fn open_part(part: &Path, size: u64, resume: bool) -> Result<(Option<File>, u64)> {
    if resume {
        match ntfs::source(part) {
            Ok(lock) => {
                let length = lock
                    .metadata()
                    .with_context(|| format!("读取分段文件 {} 长度失败", part.display()))?
                    .len();
                if length > size {
                    bail!(
                        "分段文件 {} 已有 {} 字节，超过条目大小 {}，拒绝续写",
                        part.display(),
                        length,
                        size
                    );
                }
                Ok((Some(lock), length))
            }
            Err(error) if super::is_not_found(&error) => Ok((None, 0)),
            Err(error) => Err(error)
                .with_context(|| format!("续写时独占打开分段文件 {} 失败", part.display())),
        }
    } else {
        match fs::symlink_metadata(part) {
            Ok(_) => bail!(
                "首次运行发现遗留的分段文件 {}；请显式选择续写，本工具不会覆盖或截断它",
                part.display()
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((None, 0)),
            Err(error) => {
                Err(error).with_context(|| format!("检查分段文件 {} 失败", part.display()))
            }
        }
    }
}

/// 精确读取 `want` 字节并喂给摘要累加器；提前结束说明源或分段前缀被篡改 / 缺失。
fn feed_exact<R: Read>(
    reader: &mut R,
    want: u64,
    digests: &mut Digests,
    buffer: &mut [u8],
    cancel: &AtomicBool,
    what: &str,
) -> Result<()> {
    let mut left = want;
    while left > 0 {
        check_cancel(cancel)?;
        let request = usize::try_from(left.min(u64::try_from(buffer.len()).unwrap_or(u64::MAX)))
            .unwrap_or(buffer.len());
        let read = match reader.read(&mut buffer[..request]) {
            Ok(0) => bail!("{what}在声明长度之前结束，还缺 {left} 字节"),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).with_context(|| format!("读取{what}失败")),
        };
        digests.feed(&buffer[..read]);
        left = left.saturating_sub(u64::try_from(read).unwrap_or(left));
    }
    Ok(())
}

/// 从锁定句柄重读 `[start, end)` 并核对块摘要；不一致就拒绝回收这一块。
fn verify_chunk(
    file: &File,
    start: u64,
    end: u64,
    expected: &[u8; 32],
    cancel: &AtomicBool,
) -> Result<()> {
    let mut reader = file;
    reader
        .seek(SeekFrom::Start(start))
        .with_context(|| format!("把分段文件定位到块起点 {start} 失败"))?;
    let mut sha = Sha256::new();
    let mut buffer = vec![0u8; BUFFER];
    let mut left = end.saturating_sub(start);
    while left > 0 {
        check_cancel(cancel)?;
        let request =
            usize::try_from(left.min(u64::try_from(BUFFER).unwrap_or(u64::MAX))).unwrap_or(BUFFER);
        let read = match reader.read(&mut buffer[..request]) {
            Ok(0) => bail!("分段文件在块 [{start}, {end}) 内提前结束"),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("重读分段文件块 [{start}, {end}) 失败"));
            }
        };
        sha.update(&buffer[..read]);
        left = left.saturating_sub(u64::try_from(read).unwrap_or(left));
    }
    let digest: [u8; 32] = sha.finalize().into();
    if digest != *expected {
        bail!("分段文件块 [{start}, {end}) 的 SHA256 与准备阶段不一致，拒绝回收该块");
    }
    Ok(())
}

/// 只读预检：绝不写入、绝不新建、绝不改名任何文件。
///
/// 分段文件只有在 `resume` 为真且确实存在时才会被 `ntfs::source` 独占打开；
/// 首次运行发现遗留分段文件就直接拒绝。随后把“已写前缀 + 源卷组剩余字节”
/// 按原始虚拟流顺序拼成完整文件，`Seek` 到 `file.start + prefix` 直接读取，
/// 不重新解析中央目录。整文件 SHA256、CRC32 与每块 SHA256 全部通过后才返回
/// [`Prepared`]；前缀或源字节被篡改、缺失，或分段文件过长，都在这里拒绝。
pub(super) fn prepare(
    source: &source::Source,
    dest: &Path,
    file: &ReclaimFile,
    expected: &[u8; 32],
    resume: bool,
    cancel: &AtomicBool,
) -> Result<Prepared> {
    check_cancel(cancel)?;
    validate(source, file)?;
    ensure_missing(&dest.join(&file.path)).with_context(|| {
        format!(
            "检查条目 {} 的最终输出 {} 失败",
            file.index,
            file.path.display()
        )
    })?;

    let part_path = path(dest, file);
    let (mut part, length) = open_part(&part_path, file.size, resume)?;
    check_cancel(cancel)?;

    let mut digests = Digests::new();
    let mut buffer = vec![0u8; BUFFER];
    if length > 0 {
        if let Some(lock) = part.as_mut() {
            lock.seek(SeekFrom::Start(0))
                .with_context(|| format!("定位分段文件 {} 失败", part_path.display()))?;
        }
        let lock = part
            .as_ref()
            .ok_or_else(|| anyhow!("内部错误：已有 {length} 字节却没有分段句柄"))?;
        let mut reader = lock.take(length);
        feed_exact(
            &mut reader,
            length,
            &mut digests,
            &mut buffer,
            cancel,
            "已有的分段前缀",
        )
        .with_context(|| format!("复核已写入的分段前缀 {} 失败", part_path.display()))?;
    }

    if length < file.size {
        let mut reader = source
            .data_reader()
            .with_context(|| format!("为条目 {} 创建源压缩数据读取器失败", file.index))?;
        let offset = file
            .start
            .checked_add(length)
            .ok_or_else(|| anyhow!("源偏移溢出"))?;
        reader
            .seek(SeekFrom::Start(offset))
            .with_context(|| format!("把条目 {} 的源数据定位到偏移 {offset} 失败", file.index))?;
        feed_exact(
            &mut reader,
            file.size - length,
            &mut digests,
            &mut buffer,
            cancel,
            "源压缩数据",
        )
        .with_context(|| format!("读取条目 {} 的源压缩数据失败", file.index))?;
    }

    let (sha, crc, chunks, total) = digests.finish();
    if total != file.size {
        bail!(
            "条目 {} 的完整数据只有 {total} 字节，声明为 {} 字节，拒绝回收",
            file.index,
            file.size
        );
    }
    if chunks.len() != chunk_count(file.size)? {
        bail!("条目 {} 的分块数量与文件大小不一致，拒绝回收", file.index);
    }
    if sha != *expected {
        bail!(
            "条目 {} 的完整 SHA256 与清单不一致（分段前缀或源数据被篡改 / 缺失），拒绝回收",
            file.index
        );
    }
    if crc != file.crc {
        bail!(
            "条目 {} 的 CRC32 不符（实际 {crc:08x}，期望 {:08x}），拒绝回收",
            file.index,
            file.crc
        );
    }
    Ok(Prepared {
        part,
        length,
        chunks,
        part_path,
    })
}

/// 续写并逐块回收，最后把已完整核对的文件按句柄发布到最终输出。
///
/// 缺失分段文件时用 `ntfs::create_stage` 原子新建（独占读 + 写 + DELETE）；
/// 已有分段文件一律按真实长度续写，绝不截断或覆盖。每个块：补足 → flush +
/// `sync_all` → 从同一锁定句柄重读核对 SHA256 → 按物理对齐释放该块源区间（首块
/// 之后起点再向前回溯至多 `BLOCK - 1` 字节，顺带收回上一块尾部的边界）→
/// `on_release(实际新增释放字节)`。出错或取消不删除任何分段文件，锁全部保持。
pub(super) fn finish(
    prepared: Prepared,
    source: &source::Source,
    dest: &Path,
    file: &ReclaimFile,
    expected: &[u8; 32],
    cancel: &AtomicBool,
    mut on_release: impl FnMut(u64),
) -> Result<File> {
    check_cancel(cancel)?;
    validate(source, file)?;

    let Prepared {
        part,
        length,
        chunks,
        part_path,
    } = prepared;
    if part_path != path(dest, file) {
        bail!(
            "分段文件的路径与准备阶段不一致：{}，拒绝续写",
            part_path.display()
        );
    }
    if chunks.len() != chunk_count(file.size)? {
        bail!(
            "条目 {} 的分块摘要数量与文件大小不一致，拒绝续写",
            file.index
        );
    }
    let destination = dest.join(&file.path);
    ensure_missing(&destination)
        .with_context(|| format!("检查最终输出 {} 失败", destination.display()))?;

    let (mut locked, mut length) = match part {
        Some(lock) => {
            let actual = lock
                .metadata()
                .with_context(|| format!("读取分段文件 {} 长度失败", part_path.display()))?
                .len();
            if actual != length {
                bail!(
                    "分段文件 {} 在准备后长度发生变化（{} -> {}），拒绝续写",
                    part_path.display(),
                    length,
                    actual
                );
            }
            (lock, length)
        }
        None => {
            if length != 0 {
                bail!("内部错误：没有分段句柄却报告已有 {length} 字节");
            }
            let created = ntfs::create_stage(&part_path).with_context(|| {
                format!(
                    "以独占读写删除权限原子新建分段文件 {} 失败",
                    part_path.display()
                )
            })?;
            (created, 0_u64)
        }
    };
    if length > file.size {
        bail!(
            "分段文件 {} 已有 {length} 字节，超过条目大小 {}，拒绝续写",
            part_path.display(),
            file.size
        );
    }

    let mut buffer = vec![0u8; BUFFER];
    let mut reader = if length < file.size {
        let mut source_reader = source
            .data_reader()
            .with_context(|| format!("为条目 {} 创建源压缩数据读取器失败", file.index))?;
        let offset = file
            .start
            .checked_add(length)
            .ok_or_else(|| anyhow!("源偏移溢出"))?;
        source_reader
            .seek(SeekFrom::Start(offset))
            .with_context(|| format!("把条目 {} 的源数据定位到偏移 {offset} 失败", file.index))?;
        Some(source_reader)
    } else {
        None
    };

    for (index, expected_chunk) in chunks.iter().enumerate() {
        check_cancel(cancel)?;
        let chunk_start = CHUNK
            .checked_mul(u64::try_from(index).map_err(|_| anyhow!("块下标超出本机范围"))?)
            .ok_or_else(|| anyhow!("块起点溢出"))?;
        let chunk_end = chunk_start.saturating_add(CHUNK).min(file.size);
        if chunk_start >= chunk_end {
            bail!("内部错误：条目 {} 的第 {index} 块为空", file.index);
        }

        if length < chunk_end {
            // 只补这 16 MiB 块里还缺的尾部，绝不回头截断或重写已复核的前缀。
            let source_reader = reader
                .as_mut()
                .ok_or_else(|| anyhow!("内部错误：缺少源压缩数据读取器"))?;
            let mut writer = &locked;
            writer.seek(SeekFrom::Start(length)).with_context(|| {
                format!(
                    "把分段文件 {} 定位到偏移 {length} 失败",
                    part_path.display()
                )
            })?;
            let mut left = chunk_end - length;
            while left > 0 {
                check_cancel(cancel)?;
                let request = usize::try_from(left.min(u64::try_from(BUFFER).unwrap_or(u64::MAX)))
                    .unwrap_or(BUFFER);
                let read = match source_reader.read(&mut buffer[..request]) {
                    Ok(0) => bail!(
                        "源压缩数据在条目 {} 的第 {index} 块内提前结束，拒绝回收",
                        file.index
                    ),
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("读取条目 {} 的源压缩数据失败", file.index));
                    }
                };
                #[cfg(test)]
                let written = disk_full::write_all(&mut writer, &buffer[..read]);
                #[cfg(not(test))]
                let written = writer.write_all(&buffer[..read]);
                written.with_context(|| format!("写入分段文件 {} 失败", part_path.display()))?;
                left = left.saturating_sub(u64::try_from(read).unwrap_or(left));
            }
            writer
                .flush()
                .with_context(|| format!("刷新分段文件 {} 失败", part_path.display()))?;
            length = chunk_end;
        }

        locked
            .sync_all()
            .with_context(|| format!("同步分段文件 {} 失败", part_path.display()))?;
        verify_chunk(&locked, chunk_start, chunk_end, expected_chunk, cancel)
            .with_context(|| format!("复核条目 {} 的第 {index} 块失败", file.index))?;

        // 首块之后把释放起点向前回溯至多 `BLOCK - 1` 字节：`source.release` 会在每卷
        // 真实偏移上向内对齐，若只从本块起点释放，上一块尾部那截落在对齐边界内的
        // 64 KiB 边界永远等不到下一块覆盖（下一块又从自己的起点对齐），未释放的边界
        // 就会随文件变大逐块线性堆积。回溯后它随本块一起落进对齐区间，当场收回。
        //
        // 边界受两头约束：`saturating_sub` 保证不早于本条目起点（绝不碰条目头部或
        // 别的条目），终点仍是本块末尾；因此释放区间完全落在已经复核过的字节内，
        // 不越过已验证区间，也不重复回收整块——上一块已释放的块由 `release` 报 0 增量，
        // 不会被重复计数。
        let release_start = file
            .start
            .checked_add(chunk_start.saturating_sub(super::BLOCK - 1))
            .ok_or_else(|| anyhow!("释放起点溢出"))?;
        let release_end = file
            .start
            .checked_add(chunk_end)
            .ok_or_else(|| anyhow!("释放终点溢出"))?;
        // 复核与释放之间再确认一次取消：一旦开始释放就不可撤销。
        check_cancel(cancel)?;
        let released = source
            .release(release_start, release_end)
            .with_context(|| {
                format!(
                    "回收条目 {} 的第 {index} 块源区间 [{release_start}, {release_end}) 失败",
                    file.index
                )
            })?;
        on_release(released);
    }

    check_cancel(cancel)?;
    if length != file.size {
        bail!(
            "条目 {} 只补到 {length} 字节，声明为 {} 字节，拒绝发布",
            file.index,
            file.size
        );
    }
    let metadata = locked
        .metadata()
        .with_context(|| format!("读取分段文件 {} 长度失败", part_path.display()))?;
    if !metadata.is_file() || metadata.len() != file.size {
        bail!(
            "分段文件 {} 的长度或类型不符（期望普通文件 {} 字节），拒绝发布",
            part_path.display(),
            file.size
        );
    }
    locked
        .sync_all()
        .with_context(|| format!("发布前同步分段文件 {} 失败", part_path.display()))?;

    // `super::verify_locked_file` 从当前文件指针开始读，先复位到 0 再复核。
    locked
        .seek(SeekFrom::Start(0))
        .with_context(|| format!("发布前复位分段文件 {} 失败", part_path.display()))?;
    let sha = verify_locked_file(&locked, file.size, file.crc)
        .with_context(|| format!("全文件复核分段文件 {} 失败", part_path.display()))?;
    if sha != *expected {
        bail!("条目 {} 的完整 SHA256 与清单不一致，拒绝发布", file.index);
    }

    // 按句柄不覆盖地原子重命名到最终输出；失败时保持全部锁，分段文件原样保留。
    ntfs::publish_stage(&locked, &destination).with_context(|| {
        format!(
            "把分段文件 {} 原子重命名到最终输出 {} 失败",
            part_path.display(),
            destination.display()
        )
    })?;
    Ok(locked)
}

#[cfg(test)]
mod disk_full;
