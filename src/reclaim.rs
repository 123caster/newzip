#![cfg(all(windows, feature = "gui"))]
//! Destructive "extract and reclaim" path for one local, plain ZIP archive.
//!
//! The user has to opt in explicitly.  Every file is read once from the
//! archive and hashed before the destination is created; only afterwards are
//! the compressed data ranges punched out of the source file.  A binding
//! binary manifest in the destination makes an interrupted run resumable
//! without ever trusting paths from the manifest.  This module never executes
//! any extracted content.
//!
//! Reclaiming only ever releases physically complete 64 KiB blocks *inside a
//! single volume*: the preflight count and the release path share the exact
//! per-volume alignment done in `source::Source`, so an unaligned volume length
//! or the classic 4-byte volume marker can never make the plan overstate what is
//! released, and a group without a single complete block is refused before
//! anything is written.
//!
//! Multi-volume archives are only touched through [`run_volumes`], whose
//! caller first lists [`volume_paths`] and lets the user confirm every path.
//! The legacy [`run`] entry point refuses more than the single `.zip` the user
//! originally selected, so no unreviewed volume can ever be deleted.

mod capacity;
mod chunks;
mod classic;
mod descriptor;
mod ntfs;
mod source;
mod wide;

use anyhow::{Context, Result, anyhow, bail};
use crc32fast::Hasher as Crc32;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::Builder;
use zip::ZipArchive;

use crate::extract::{ReclaimFile, reclaim_plan};

/// File-system allocation unit we are willing to release.
const BLOCK: u64 = 64 * 1024;
/// Fixed manifest name in the destination root.
const MANIFEST: &str = ".newzip-recovery";
/// Reserved prefix of the temporary part files used by chunked reclamation.
const PART_PREFIX: &str = ".newzip-part-";
/// Manifest magic and format version.
const MAGIC: &[u8; 12] = b"NEWZIP-RCLM\0";
const FORMAT: u32 = 1;
/// Fixed part before the per-file hashes, in bytes.
const HEADER_LEN: usize = 88;
/// Trailing binding digest, in bytes.
const DIGEST_LEN: usize = 32;
/// Manifest size ceiling (one million files plus header/digest).
const MAX_MANIFEST: u64 = 64 * 1024 * 1024;
/// Keep in step with the extractor's entry ceiling.
const MAX_FILES: usize = 1_000_000;
const READ_BUF: usize = 128 * 1024;

type FileId = (u32, u64);

/// Validated layout used by both the fresh and the resume path.
struct Plan {
    dirs: Vec<PathBuf>,
    files: Vec<ReclaimFile>,
    /// Identity digest of the whole volume group, or `None` for a legacy
    /// single-volume run.  Folded into the manifest metadata only when
    /// present, so every legacy manifest stays byte-for-byte identical.  The
    /// chunked mode always replaces it with a mode-binding digest.
    binding: Option<[u8; 32]>,
    /// Whether this run uses the opt-in chunked reclamation of large stored
    /// files.  It is folded into [`Plan::binding`] and therefore into the
    /// manifest metadata, so a streaming run can never resume a legacy run (or
    /// the other way around).
    streaming: bool,
}

/// The fixed binary manifest, after structural parsing.
struct Manifest {
    source: FileId,
    source_len: u64,
    target: FileId,
    metadata: [u8; 32],
    hashes: Vec<[u8; 32]>,
    binding: [u8; 32],
}

/// Marker for a failure after every output already landed and the source
/// volumes were disposed: only the private manifest could not be deleted.
#[derive(Debug)]
struct TailCleanup;

impl std::fmt::Display for TailCleanup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("源卷组（单卷时即原包）已按句柄删除、输出已完成，仅专属清单清理失败")
    }
}

impl std::error::Error for TailCleanup {}

/// Marker for a failure while disposing the source volume group after every
/// output landed.  Some volumes may already be gone, so a generic "nothing was
/// deleted" message would be wrong.
#[derive(Debug)]
struct SourceCleanup {
    volumes: usize,
}

impl std::fmt::Display for SourceCleanup {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "全部输出已完成并通过校验；按句柄清理源卷组时失败（共 {} 个卷，其中部分卷可能已删除）",
            self.volumes
        )
    }
}

impl std::error::Error for SourceCleanup {}

/// Enumerates every volume of the archive group that starts at `archive`.
///
/// A plain single-volume `.zip` yields exactly one path; classic split archives
/// (`.z01`, `.z02`, ... plus the final `.zip`) and `.zip.001`-style groups
/// yield all their parts in archive order.  This is read-only discovery: no
/// handle is locked and nothing is modified.
pub fn volume_paths(archive: &Path) -> Result<Vec<PathBuf>> {
    source::discover(archive)
        .with_context(|| format!("枚举压缩包 {} 的卷组失败", archive.display()))
}

/// Extract a local ZIP into `dest`, releasing verified compressed ranges as
/// each output lands.
///
/// `resume` is deliberately explicit.  A cancelled or failed run leaves the
/// source, all completed outputs and the manifest untouched; pass `resume` and
/// the same source/destination to continue it.  The source is only disposed by
/// handle after every output has landed, and the manifest is then disposed the
/// same way (never by path); only that last step is reported without that
/// promise.
///
/// This legacy entry point only accepts the one `.zip` path the user selected.
/// If discovery finds several volumes, the run is refused: use
/// [`volume_paths`] and then [`run_volumes`] after the user has reviewed and
/// approved every path, so no unreviewed volume can be deleted.
pub fn run(
    archive: &Path,
    dest: &Path,
    resume: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(usize, usize, u64),
) -> Result<u64> {
    run_legacy(archive, dest, resume, cancel, progress).map_err(|error| {
        if is_tail_failure(&error) {
            // The outputs already landed (and possibly the source volume group
            // or the manifest is gone), so the "nothing was deleted" wording
            // below would be false.
            return error;
        }
        error.context(format!(
            "回收式解压 {} 到 {} 失败；若目标中已有 {MANIFEST} 清单，可显式续解；取消或失败不会删除源包、已完成输出或清单",
            archive.display(),
            dest.display()
        ))
    })
}

fn run_legacy(
    archive: &Path,
    dest: &Path,
    resume: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(usize, usize, u64),
) -> Result<u64> {
    validate_archive_path(archive)?;
    let approved = source::discover(archive)
        .with_context(|| format!("枚举压缩包 {} 的卷组失败", archive.display()))?;
    if approved.len() != 1 {
        bail!(
            "压缩包 {} 属于多卷组（发现 {} 个卷）；旧接口只允许用户原先指定的单个 .zip，为避免删除未授权卷，请先用 volume_paths 列出全部卷、由用户核对后再调用 run_volumes",
            archive.display(),
            approved.len()
        );
    }
    run_volumes_core(archive, &approved, dest, resume, false, cancel, progress)
}

/// Extract a multi-volume (or single-volume) archive group into `dest`.
///
/// `approved` must be exactly the volume group the user reviewed, in order.
/// [`source::Source::open`] re-discovers the group, refuses any difference and
/// locks every part before a single byte is written.  The manifest binds the
/// whole group: for more than one volume the ordered identity digest returned
/// by [`source::Source::binding`] is folded into the metadata digest, while a
/// single volume keeps the original manifest format and value.
#[allow(clippy::too_many_arguments)]
pub fn run_volumes(
    archive: &Path,
    approved: &[PathBuf],
    dest: &Path,
    resume: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(usize, usize, u64),
) -> Result<u64> {
    run_volumes_core(archive, approved, dest, resume, false, cancel, progress).map_err(|error| {
        if is_tail_failure(&error) {
            return error;
        }
        error.context(format!(
            "回收式解压卷组 {}（{} 个卷）到 {} 失败；若目标中已有 {MANIFEST} 清单，可显式续解；中途中止或校验失败不会删除源卷、已完成输出或清单",
            archive.display(),
            approved.len(),
            dest.display()
        ))
    })
}

/// Chunked variant of [`run_volumes`] for large stored files.
///
/// The signature and the locking approval are identical to [`run_volumes`]:
/// `approved` must name exactly the volume group the user reviewed, and every
/// source volume still goes through the same [`source::Source::open`] discovery
/// and exclusive locks before anything is written.  Only this opt-in entry
/// point enables chunked reclamation: the manifest metadata additionally binds
/// the mode and every entry's stored flag, so a legacy manifest is refused by
/// a streaming run and a streaming manifest is refused by a legacy run.
///
/// An empty `approved` list is refused.  A cancelled or failed run keeps every
/// source volume, every completed output, the `.newzip-recovery` manifest and
/// any `.newzip-part-*` part file, so it can be resumed explicitly.
#[allow(clippy::too_many_arguments)]
pub fn run_streaming_volumes(
    archive: &Path,
    approved: &[PathBuf],
    dest: &Path,
    resume: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(usize, usize, u64),
) -> Result<u64> {
    run_volumes_core(archive, approved, dest, resume, true, cancel, progress).map_err(|error| {
        if is_tail_failure(&error) {
            // The source group (or the manifest) may already be partially
            // disposed, so "nothing was deleted" would be false.
            return error;
        }
        error.context(format!(
            "分块回收式解压卷组 {}（{} 个卷）到 {} 失败；若目标中已有 {MANIFEST} 清单，可显式续解；中途中止或校验失败不会删除源卷（{}）、已完成输出、{MANIFEST} 清单或 {PART_PREFIX}* 分块临时文件",
            archive.display(),
            approved.len(),
            dest.display(),
            volume_list(approved)
        ))
    })
}

#[allow(clippy::too_many_arguments)]
fn run_volumes_core(
    archive: &Path,
    approved: &[PathBuf],
    dest: &Path,
    resume: bool,
    streaming: bool,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize, u64),
) -> Result<u64> {
    if approved.is_empty() {
        bail!(
            "批准列表为空，拒绝回收式解压 {}；请先用 volume_paths 枚举全部卷并由用户逐项核对后再运行",
            archive.display()
        );
    }
    validate_dest_path(dest)?;
    check_cancel(cancel)?;

    let mut source = source::Source::open(archive, approved)
        .with_context(|| format!("打开并锁定压缩包 {} 的卷组失败", archive.display()))?;
    let source_zone = crate::zone::zone_of(archive);
    let source_len = source.len();
    let source_id = source.id();
    let binding = source.binding();

    let reader = source
        .reader()
        .with_context(|| format!("创建压缩包 {} 的单卷虚拟读取器失败", archive.display()))?;
    let mut zip = ZipArchive::new(BufReader::with_capacity(READ_BUF, reader))
        .with_context(|| format!("读取 ZIP 中央目录失败: {}", archive.display()))?;

    let plan = inspect_plan(&mut zip, archive, &source, binding, streaming)?;
    let mut output_locks: Vec<File> = Vec::new();

    let (released, manifest_lock, manifest_id) = if resume {
        resume_run(
            &mut source,
            &source_id,
            source_len,
            &mut zip,
            &plan,
            dest,
            cancel,
            &mut progress,
            &mut output_locks,
        )?
    } else {
        fresh_run(
            &mut source,
            &source_id,
            source_len,
            &mut zip,
            &plan,
            dest,
            cancel,
            &mut progress,
            &mut output_locks,
        )?
    };

    check_cancel(cancel)?;
    source.verify().with_context(|| {
        format!(
            "源卷组 {} 在任务期间发生变化，拒绝删除原卷；已完成输出和清单均保留",
            archive.display()
        )
    })?;
    if ntfs::identity(&manifest_lock)? != manifest_id {
        bail!("专属清单在任务期间被替换，拒绝删除任何文件");
    }

    if let Some(marker) = source_zone.as_deref() {
        let outputs: Vec<PathBuf> = plan
            .files
            .iter()
            .map(|file| dest.join(&file.path))
            .collect();
        crate::zone::propagate_zone_marker(marker, &outputs);
    }

    // Release our archive view before asking NTFS to dispose the source.
    drop(zip);
    let volumes = approved.len();
    let listed = volume_list(approved);
    source
        .dispose()
        .context(SourceCleanup { volumes })
        .with_context(|| {
            format!(
                "删除源卷组 {} 失败；全部输出均已完成并通过校验，部分卷可能已按句柄删除；请核对剩余卷后手动清理：{listed}；专属清单 {} 保留",
                archive.display(),
                dest.join(MANIFEST).display()
            )
        })?;

    // The manifest is still held exclusively (read + write + DELETE, no
    // sharing) and its file id was re-checked above, so disposing it by
    // handle cannot reach a file swapped onto that path after the checks.
    // The manifest is never removed by path.
    ntfs::dispose(&manifest_lock)
        .context(TailCleanup)
        .with_context(|| {
            format!(
                "源卷组 {} 已按句柄删除、{} 个输出均已完成，仅专属清单 {} 按句柄删除失败；请手动确认后删除该清单",
                archive.display(),
                plan.files.len(),
                dest.join(MANIFEST).display()
            )
        })?;
    drop(manifest_lock);
    // Keep all other handles (directories and completed outputs) alive until
    // the very end of the task.
    drop(output_locks);
    Ok(released)
}

fn is_tail_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<TailCleanup>() || cause.is::<SourceCleanup>())
}

fn volume_list(volumes: &[PathBuf]) -> String {
    volumes
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join("；")
}

#[allow(clippy::too_many_arguments)]
fn fresh_run<R: Read + Seek>(
    source: &mut source::Source,
    source_id: &FileId,
    source_len: u64,
    zip: &mut ZipArchive<R>,
    plan: &Plan,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(usize, usize, u64),
    output_locks: &mut Vec<File>,
) -> Result<(u64, File, FileId)> {
    let hashes = full_preflight(zip, &plan.files, cancel)?;
    progress(0, plan.files.len(), 0);
    check_cancel(cancel)?;

    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("目标目录 {} 没有父目录", dest.display()))?;
    let parent_lock = ntfs::lock_dir(parent)
        .with_context(|| format!("锁定目标父目录 {} 失败", parent.display()))?;

    match fs::symlink_metadata(dest) {
        Ok(_) => bail!(
            "目标目录 {} 已存在；首次运行要求新目录，继续旧任务请显式选择续解",
            dest.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("检查目标目录 {} 失败", dest.display()));
        }
    }
    capacity::preflight(source, plan, parent, &parent_lock, cancel).with_context(|| {
        format!(
            "首次省空间解压的可用空间预检失败（目标 {} 尚未创建，源卷未释放）",
            dest.display()
        )
    })?;
    fs::create_dir(dest).with_context(|| format!("创建目标目录 {} 失败", dest.display()))?;
    let target_lock =
        ntfs::lock_dir(dest).with_context(|| format!("锁定目标目录 {} 失败", dest.display()))?;
    let target_id = ntfs::identity(&target_lock)?;

    let metadata = metadata_digest(&plan.dirs, &plan.files, plan.binding.as_ref());
    let bytes = build_manifest(*source_id, source_len, target_id, &metadata, &hashes);
    let (manifest_lock, manifest_id) = write_manifest(dest, &bytes)?;

    output_locks.push(parent_lock);
    output_locks.push(target_lock);
    let mut locked_dirs = HashSet::new();
    create_missing_dirs(dest, &plan.dirs, output_locks, &mut locked_dirs)?;

    let existing = vec![false; plan.files.len()];
    let released = materialize(
        source,
        zip,
        dest,
        plan,
        &hashes,
        &existing,
        HashMap::new(),
        false,
        cancel,
        progress,
        output_locks,
    )?;
    Ok((released, manifest_lock, manifest_id))
}

#[allow(clippy::too_many_arguments)]
fn resume_run<R: Read + Seek>(
    source: &mut source::Source,
    source_id: &FileId,
    source_len: u64,
    zip: &mut ZipArchive<R>,
    plan: &Plan,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(usize, usize, u64),
    output_locks: &mut Vec<File>,
) -> Result<(u64, File, FileId)> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("目标目录 {} 没有父目录", dest.display()))?;
    let parent_lock = ntfs::lock_dir(parent)
        .with_context(|| format!("锁定目标父目录 {} 失败", parent.display()))?;

    match fs::symlink_metadata(dest) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => bail!("续解目标 {} 不是目录", dest.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "续解目标目录 {} 不存在；请选择首次运行或恢复原目标目录",
                dest.display()
            );
        }
        Err(error) => {
            return Err(error).with_context(|| format!("检查目标目录 {} 失败", dest.display()));
        }
    }
    let target_lock =
        ntfs::lock_dir(dest).with_context(|| format!("锁定目标目录 {} 失败", dest.display()))?;
    let target_id = ntfs::identity(&target_lock)?;

    let (manifest_lock, manifest, manifest_id) = read_manifest(dest)?;
    validate_manifest(&manifest, plan, *source_id, source_len, target_id)?;

    output_locks.push(parent_lock);
    output_locks.push(target_lock);
    let mut locked_dirs = HashSet::new();
    lock_existing_dirs(dest, &plan.dirs, output_locks, &mut locked_dirs)?;

    let mut existing = vec![false; plan.files.len()];
    let mut prepared: HashMap<usize, chunks::Prepared> = HashMap::new();
    let mut buf = vec![0_u8; READ_BUF];
    for (position, file) in plan.files.iter().enumerate() {
        check_cancel(cancel)?;
        let path = dest.join(&file.path);

        // A finished output and its own part file must never coexist: the
        // choice between "already complete" and "resume the part" would be
        // ambiguous.  The check is only meaningful for chunked entries.
        if plan.streaming && chunks::eligible(file) && fs::symlink_metadata(&path).is_ok() {
            let part = chunks::path(dest, file);
            match fs::symlink_metadata(&part) {
                Ok(_) => bail!(
                    "续解时最终输出 {} 与同项分块临时文件 {} 同时存在，拒绝继续；请确认后移走其中一个再重试",
                    path.display(),
                    part.display()
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("检查分块临时文件 {} 失败", part.display()));
                }
            }
        }

        match lock_existing_output(&path, file, &manifest.hashes[position])? {
            Some(lock) => {
                output_locks.push(lock);
                existing[position] = true;
            }
            None => {
                if plan.streaming && chunks::eligible(file) {
                    // Read-only validation of the partial progress and of the
                    // remaining source; it holds the part-file lock and does
                    // not release a single source byte yet.
                    let prepared_file = chunks::prepare(
                        source,
                        dest,
                        file,
                        &manifest.hashes[position],
                        true,
                        cancel,
                    )
                    .with_context(|| {
                        format!(
                            "续解时无法为准许分块回收的大文件 {} 准备进度；分块临时文件和源卷均保留",
                            path.display()
                        )
                    })?;
                    prepared.insert(position, prepared_file);
                } else {
                    // A missing output must still be recoverable from the
                    // source.  Reading it now also verifies its ZIP size and
                    // CRC again.
                    let hash = stream_zip_file(zip, file, &mut buf, |_| Ok(()), cancel)
                        .with_context(|| {
                            format!(
                                "续解时无法从原包恢复缺失输出 {}；压缩数据可能已在先前运行中回收",
                                path.display()
                            )
                        })?;
                    if hash != manifest.hashes[position] {
                        bail!(
                            "续解时原包中的 {} 与清单 SHA256 不一致，拒绝继续",
                            path.display()
                        );
                    }
                }
            }
        }
    }

    progress(0, plan.files.len(), 0);
    check_cancel(cancel)?;
    create_missing_dirs(dest, &plan.dirs, output_locks, &mut locked_dirs)?;

    let released = materialize(
        source,
        zip,
        dest,
        plan,
        &manifest.hashes,
        &existing,
        prepared,
        true,
        cancel,
        progress,
        output_locks,
    )?;
    Ok((released, manifest_lock, manifest_id))
}

#[allow(clippy::too_many_arguments)]
fn materialize<R: Read + Seek>(
    source: &mut source::Source,
    zip: &mut ZipArchive<R>,
    dest: &Path,
    plan: &Plan,
    hashes: &[[u8; 32]],
    existing: &[bool],
    mut prepared: HashMap<usize, chunks::Prepared>,
    resume: bool,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(usize, usize, u64),
    output_locks: &mut Vec<File>,
) -> Result<u64> {
    let mut buf = vec![0_u8; READ_BUF];
    let mut released = 0_u64;
    let mut completed = 0_usize;

    for (position, file) in plan.files.iter().enumerate() {
        check_cancel(cancel)?;
        if !existing[position] {
            if plan.streaming && chunks::eligible(file) {
                let state = match prepared.remove(&position) {
                    Some(state) => state,
                    None => chunks::prepare(
                        source,
                        dest,
                        file,
                        &hashes[position],
                        resume,
                        cancel,
                    )
                    .with_context(|| {
                        format!(
                            "准备大文件 {} 的分块回收进度失败；源卷、已完成输出、清单和分块临时文件均保留",
                            dest.join(&file.path).display()
                        )
                    })?,
                };
                let mut overflow = false;
                let lock = chunks::finish(
                    state,
                    source,
                    dest,
                    file,
                    &hashes[position],
                    cancel,
                    |delta| {
                        match released.checked_add(delta) {
                            Some(next) => released = next,
                            None => overflow = true,
                        }
                        // The file is not complete yet; report the reclaimed
                        // increments against the completed-file count.
                        progress(completed, plan.files.len(), released);
                    },
                )
                .with_context(|| {
                    format!(
                        "分块写入大文件 {} 失败；源卷、已完成输出、清单和分块临时文件均保留",
                        dest.join(&file.path).display()
                    )
                })?;
                if overflow {
                    bail!("已释放字节数溢出");
                }
                output_locks.push(lock);
            } else {
                let lock = extract_one(zip, dest, file, &hashes[position], &mut buf, cancel)?;
                output_locks.push(lock);
            }
        }
        check_cancel(cancel)?;

        // 与 `inspect_plan` 的计数共用同一套“每卷真实偏移向内对齐”的遍历：
        // 零长度条目或整段都没有完整块时 `release` 返回 0，不报错也不改动字节；
        // 只有每卷内部真正完整的块才会被释放，卷长不对齐也不会误判。
        //
        // 分块路径已经在 `finish` 中按增量释放过，这里再对完整区间释放一次以
        // 收回边界；NTFS 对已清零块返回的增量是 0，因此不会重复计数。
        let reclaimed = source.release(file.start, file.end).with_context(|| {
            format!(
                "回收 {} 的压缩区间 [{}, {}) 失败",
                dest.join(&file.path).display(),
                file.start,
                file.end
            )
        })?;
        released = released
            .checked_add(reclaimed)
            .ok_or_else(|| anyhow!("已释放字节数溢出"))?;

        completed += 1;
        progress(completed, plan.files.len(), released);
        check_cancel(cancel)?;
    }
    Ok(released)
}

fn extract_one<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    dest: &Path,
    file: &ReclaimFile,
    expected_hash: &[u8; 32],
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> Result<File> {
    let path = dest.join(&file.path);
    match fs::symlink_metadata(&path) {
        Ok(_) => bail!("拒绝覆盖已存在的输出 {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("检查输出 {} 失败", path.display()));
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("输出 {} 没有父目录", path.display()))?;

    let mut temp = Builder::new()
        .prefix(".newzip-recovery-")
        .tempfile_in(parent)
        .with_context(|| format!("在 {} 创建同级临时文件失败", parent.display()))?;

    let hash = stream_zip_file(
        zip,
        file,
        buf,
        |data| temp.as_file_mut().write_all(data),
        cancel,
    )
    .with_context(|| format!("解压 {} 失败", path.display()))?;
    if hash != *expected_hash {
        bail!(
            "解压 {} 得到的数据与预检 SHA256 不一致，拒绝落盘",
            path.display()
        );
    }

    temp.as_file_mut().flush()?;
    temp.as_file_mut().sync_all()?;
    let temp_id = ntfs::identity(temp.as_file())?;
    let persisted = temp.persist_noclobber(&path).map_err(|error| {
        anyhow!(
            "原子创建输出 {} 失败（不会覆盖已有文件）: {}",
            path.display(),
            error.error
        )
    })?;
    persisted.sync_all()?;
    if ntfs::identity(&persisted)? != temp_id {
        bail!("临时输出 {} 在落盘时被替换，拒绝继续", path.display());
    }
    drop(persisted);

    let lock = ntfs::lock_output(&path)
        .with_context(|| format!("锁定已落盘输出 {} 失败", path.display()))?;
    if ntfs::identity(&lock)? != temp_id {
        bail!("输出 {} 在落盘后被替换，拒绝继续", path.display());
    }
    let landed = verify_locked_file(&lock, file.size, file.crc)?;
    if landed != *expected_hash {
        bail!(
            "落盘输出 {} 的长度或 SHA256 与预检不一致，拒绝回收",
            path.display()
        );
    }
    Ok(lock)
}

fn full_preflight<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    files: &[ReclaimFile],
    cancel: &AtomicBool,
) -> Result<Vec<[u8; 32]>> {
    let mut buf = vec![0_u8; READ_BUF];
    let mut hashes = Vec::with_capacity(files.len());
    for file in files {
        check_cancel(cancel)?;
        hashes.push(stream_zip_file(zip, file, &mut buf, |_| Ok(()), cancel)?);
    }
    Ok(hashes)
}

/// Read exactly the declared payload, drive the entry to EOF and verify both
/// the stored CRC and the caller's planned CRC.
fn stream_zip_file<R: Read + Seek, S>(
    zip: &mut ZipArchive<R>,
    file: &ReclaimFile,
    buf: &mut [u8],
    mut sink: S,
    cancel: &AtomicBool,
) -> Result<[u8; 32]>
where
    S: FnMut(&[u8]) -> io::Result<()>,
{
    let mut entry = zip
        .by_index(file.index)
        .with_context(|| format!("打开 ZIP 条目 {} 失败", file.index))?;
    if entry.is_dir() {
        bail!("ZIP 条目 {} 是目录，不能回收", file.index);
    }
    if entry.encrypted() {
        bail!("ZIP 条目 {} 已加密，回收式解压拒绝处理", file.index);
    }
    if entry.size() != file.size {
        bail!(
            "ZIP 条目 {} 的大小在预检后发生变化（{} != {}）",
            file.index,
            entry.size(),
            file.size
        );
    }

    let mut sha = Sha256::new();
    let mut crc = Crc32::new();
    let mut remaining = file.size;
    while remaining > 0 {
        check_cancel(cancel)?;
        let want = (buf.len() as u64).min(remaining) as usize;
        let read = match entry.read(&mut buf[..want]) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("读取 ZIP 条目 {} 失败", file.index));
            }
        };
        if read == 0 {
            bail!("ZIP 条目 {} 在声明长度 {} 之前结束", file.index, file.size);
        }
        sha.update(&buf[..read]);
        crc.update(&buf[..read]);
        sink(&buf[..read]).with_context(|| format!("写出 ZIP 条目 {} 失败", file.index))?;
        remaining -= read as u64;
    }

    let mut probe = [0_u8; 1];
    loop {
        match entry.read(&mut probe) {
            Ok(0) => break,
            Ok(_) => bail!("ZIP 条目 {} 的数据超过声明长度 {}", file.index, file.size),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("校验 ZIP 条目 {} 的 CRC 失败", file.index));
            }
        }
    }

    let actual_crc = crc.finalize();
    if actual_crc != file.crc {
        bail!(
            "ZIP 条目 {} 的 CRC 不符（实际 {:08x}，计划 {:08x}）",
            file.index,
            actual_crc,
            file.crc
        );
    }
    Ok(sha.finalize().into())
}

fn inspect_plan<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    archive: &Path,
    source: &source::Source,
    binding: Option<[u8; 32]>,
    streaming: bool,
) -> Result<Plan> {
    let source_len = source.len();
    let (raw_dirs, files) = reclaim_plan(zip, archive)?;
    if files.len() > MAX_FILES {
        bail!("压缩包文件数超过回收上限 {MAX_FILES}");
    }

    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for dir in raw_dirs {
        validate_relative(&dir)?;
        check_part_reserved(&dir)?;
        dirs.insert(dir);
    }
    let mut file_keys = HashSet::new();
    let mut blocks = 0_u64;
    let mut ranges = Vec::with_capacity(files.len());
    for file in &files {
        validate_relative(&file.path)?;
        check_part_reserved(&file.path)?;
        let key = file.path.to_string_lossy().to_lowercase();
        if !file_keys.insert(key) {
            bail!(
                "压缩包包含重复或仅大小写不同的输出路径 {}",
                file.path.display()
            );
        }
        if file.start > file.end || file.end > source_len {
            bail!(
                "压缩区间 [{}, {}) 超出源包长度 {}",
                file.start,
                file.end,
                source_len
            );
        }
        if file.start < file.end {
            ranges.push((file.start, file.end));
        }
        blocks = blocks
            .checked_add(source.reclaimable(file.start, file.end)?)
            .ok_or_else(|| anyhow!("可回收字节数溢出"))?;
        let mut parent = file.path.parent();
        while let Some(dir) = parent {
            if !dir.as_os_str().is_empty() {
                dirs.insert(dir.to_path_buf());
            }
            parent = dir.parent();
        }
    }
    if blocks == 0 {
        bail!(
            "压缩包内没有可回收的完整 64 KiB 块（按每卷真实偏移向内对齐后计算），请改用普通解压；未删除或改动任何文件"
        );
    }

    ranges.sort_unstable();
    for pair in ranges.windows(2) {
        if pair[1].0 < pair[0].1 {
            bail!("压缩包中的可回收数据区间发生重叠，拒绝处理");
        }
    }

    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    let mut dir_keys = HashSet::new();
    for dir in &dirs {
        let key = dir.to_string_lossy().to_lowercase();
        if !dir_keys.insert(key.clone()) {
            bail!("压缩包包含重复或仅大小写不同的输出目录 {}", dir.display());
        }
        if file_keys.contains(&key) {
            bail!("输出路径 {} 同时被用作文件和目录", dir.display());
        }
        check_reserved(dir)?;
    }
    for file in &files {
        check_reserved(&file.path)?;
    }
    sort_dirs(&mut dirs);

    // Only the opt-in chunked mode replaces the binding.  Including the
    // original binding (or the explicit "single volume" tag) and every entry's
    // stored flag forces the manifest metadata to differ from the legacy mode,
    // so neither mode can resume a manifest written by the other one.
    let binding = if streaming {
        Some(streaming_binding(binding.as_ref(), &files))
    } else {
        binding
    };

    Ok(Plan {
        dirs,
        files,
        binding,
        streaming,
    })
}

/// Domain-separated digest that opts a manifest into the chunked mode.
///
/// The legacy binding (explicitly tagged when absent, i.e. a single volume)
/// and the ordered stored flags of all files are mixed together.  Because the
/// result is stored through the unchanged `metadata_digest(..., Some(binding))`
/// path, the manifest layout and every legacy manifest stay byte-for-byte
/// identical while cross-mode resumes are rejected.
fn streaming_binding(binding: Option<&[u8; 32]>, files: &[ReclaimFile]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"NEWZIP-RCLM-STREAM-BIND\0");
    match binding {
        Some(binding) => {
            hasher.update([1_u8]);
            hasher.update(binding);
        }
        None => hasher.update([0_u8]),
    }
    hasher.update((files.len() as u64).to_le_bytes());
    for file in files {
        hasher.update([u8::from(file.stored)]);
    }
    hasher.finalize().into()
}

fn validate_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("清单包含空输出路径");
    }
    for component in path.components() {
        if !matches!(component, Component::Normal(_)) {
            bail!("不安全的相对输出路径 {}", path.display());
        }
    }
    Ok(())
}

fn check_reserved(path: &Path) -> Result<()> {
    if let Some(Component::Normal(name)) = path.components().next()
        && name.to_string_lossy().eq_ignore_ascii_case(MANIFEST)
    {
        bail!("压缩包使用了保留清单名 {}", path.display());
    }
    Ok(())
}

/// Refuses any entry whose first root component starts with the part-file
/// prefix (ASCII case-insensitive), which would collide with a residual
/// `.newzip-part-*` file.  Both the legacy and the chunked mode apply it.
fn check_part_reserved(path: &Path) -> Result<()> {
    if let Some(Component::Normal(name)) = path.components().next()
        && name
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(PART_PREFIX)
    {
        bail!(
            "压缩包根目录条目 {} 使用了分块临时文件保留前缀 {PART_PREFIX}*，会与残留临时文件冲突；请移除该条目后再运行",
            path.display()
        );
    }
    Ok(())
}

fn sort_dirs(dirs: &mut [PathBuf]) {
    dirs.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
}

fn validate_archive_path(archive: &Path) -> Result<()> {
    if !archive.is_absolute() {
        bail!("压缩包路径必须是绝对路径: {}", archive.display());
    }
    if archive
        .components()
        .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        bail!("压缩包路径不能包含 . 或 ..: {}", archive.display());
    }
    if !archive
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        bail!("只接受扩展名为 .zip 的本地压缩包: {}", archive.display());
    }
    let metadata = fs::symlink_metadata(archive)
        .with_context(|| format!("检查压缩包 {} 失败", archive.display()))?;
    if !metadata.file_type().is_file() {
        bail!("压缩包 {} 不是普通文件", archive.display());
    }
    Ok(())
}

fn validate_dest_path(dest: &Path) -> Result<()> {
    if !dest.is_absolute() {
        bail!("目标目录必须是绝对路径: {}", dest.display());
    }
    if dest.file_name().is_none() {
        bail!("目标目录不能是文件系统根目录: {}", dest.display());
    }
    for part in dest.components() {
        match part {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {}
            Component::CurDir | Component::ParentDir => {
                bail!("目标目录不能包含 . 或 ..: {}", dest.display());
            }
        }
    }
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::SeqCst) {
        bail!("操作已取消；源包、已完成输出和专属清单均保留，可显式续解");
    }
    Ok(())
}

fn verify_locked_file(file: &File, size: u64, expected_crc: u32) -> Result<[u8; 32]> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != size {
        bail!("输出长度不符（期望 {size} 字节）");
    }
    let mut reader = BufReader::with_capacity(READ_BUF, file);
    let mut sha = Sha256::new();
    let mut crc = Crc32::new();
    let mut remaining = size;
    let mut buf = vec![0_u8; READ_BUF];
    while remaining > 0 {
        let want = (buf.len() as u64).min(remaining) as usize;
        let read = reader.read(&mut buf[..want])?;
        if read == 0 {
            bail!("输出在声明长度之前结束");
        }
        sha.update(&buf[..read]);
        crc.update(&buf[..read]);
        remaining -= read as u64;
    }
    let mut probe = [0_u8; 1];
    if reader.read(&mut probe)? != 0 {
        bail!("输出超过声明长度");
    }
    let actual_crc = crc.finalize();
    if actual_crc != expected_crc {
        bail!("输出 CRC 与 ZIP 不一致（实际 {actual_crc:08x}，期望 {expected_crc:08x}）");
    }
    Ok(sha.finalize().into())
}

fn lock_existing_output(
    path: &Path,
    file: &ReclaimFile,
    expected_hash: &[u8; 32],
) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                bail!("既有输出 {} 不是普通文件，拒绝续解", path.display());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("检查既有输出 {} 失败", path.display()));
        }
    }

    match ntfs::lock_output(path) {
        Ok(lock) => {
            let hash = verify_locked_file(&lock, file.size, file.crc).with_context(|| {
                format!("既有输出 {} 的长度或内容已变化，拒绝覆盖", path.display())
            })?;
            if hash != *expected_hash {
                bail!(
                    "既有输出 {} 的 SHA256 与清单不一致，拒绝覆盖；请移走该文件后显式续解",
                    path.display()
                );
            }
            Ok(Some(lock))
        }
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("锁定既有输出 {} 失败", path.display())),
    }
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
    })
}

fn lock_existing_dirs(
    dest: &Path,
    dirs: &[PathBuf],
    locks: &mut Vec<File>,
    locked: &mut HashSet<PathBuf>,
) -> Result<()> {
    for dir in dirs {
        let path = dest.join(dir);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                    bail!("既有子目录 {} 不是普通目录", path.display());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查既有子目录 {} 失败", path.display()));
            }
        }
        match ntfs::lock_dir(&path) {
            Ok(lock) => {
                if !lock.metadata()?.is_dir() {
                    bail!("输出目录 {} 不是目录", path.display());
                }
                locks.push(lock);
                locked.insert(dir.clone());
            }
            Err(error) if is_not_found(&error) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("锁定既有子目录 {} 失败", path.display()));
            }
        }
    }
    Ok(())
}

fn create_missing_dirs(
    dest: &Path,
    dirs: &[PathBuf],
    locks: &mut Vec<File>,
    locked: &mut HashSet<PathBuf>,
) -> Result<()> {
    for dir in dirs {
        if locked.contains(dir) {
            continue;
        }
        if let Some(parent) = dir.parent()
            && !parent.as_os_str().is_empty()
            && !locked.contains(parent)
        {
            bail!("内部错误：父目录 {} 尚未锁定", parent.display());
        }
        let path = dest.join(dir);
        match fs::symlink_metadata(&path) {
            Ok(_) => bail!("子目录 {} 在校验后被替换或新建，拒绝穿越", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("检查子目录 {} 失败", path.display()));
            }
        }
        fs::create_dir(&path).with_context(|| format!("创建子目录 {} 失败", path.display()))?;
        let lock = ntfs::lock_dir(&path)
            .with_context(|| format!("锁定新建子目录 {} 失败", path.display()))?;
        locks.push(lock);
        locked.insert(dir.clone());
    }
    Ok(())
}

/// Digest of the layout the manifest binds.
///
/// A legacy single volume passes `binding = None`, which produces exactly the
/// same bytes (and therefore the same digest value) as previous releases.  A
/// multi-volume group appends its ordered identity digest after the file
/// records, and the chunked mode passes its own mode-binding digest instead,
/// so a different volume set or a different mode can never satisfy an old
/// manifest.
fn metadata_digest(
    dirs: &[PathBuf],
    files: &[ReclaimFile],
    binding: Option<&[u8; 32]>,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"NEWZIP-RCLM-META\0");
    hasher.update((dirs.len() as u64).to_le_bytes());
    for dir in dirs {
        hasher.update(b"D");
        hash_path(&mut hasher, dir);
    }
    hasher.update((files.len() as u64).to_le_bytes());
    for file in files {
        hasher.update(b"F");
        hasher.update((file.index as u64).to_le_bytes());
        hash_path(&mut hasher, &file.path);
        hasher.update(file.size.to_le_bytes());
        hasher.update(file.start.to_le_bytes());
        hasher.update(file.end.to_le_bytes());
        hasher.update(file.crc.to_le_bytes());
    }
    if let Some(binding) = binding {
        hasher.update(b"V");
        hasher.update(binding);
    }
    hasher.finalize().into()
}

fn hash_path(hasher: &mut Sha256, path: &Path) {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn binding_digest(
    source: FileId,
    source_len: u64,
    target: FileId,
    metadata: &[u8; 32],
    hashes: &[[u8; 32]],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"NEWZIP-RCLM-BIND\0");
    hasher.update(source.0.to_le_bytes());
    hasher.update(source.1.to_le_bytes());
    hasher.update(source_len.to_le_bytes());
    hasher.update(target.0.to_le_bytes());
    hasher.update(target.1.to_le_bytes());
    hasher.update((hashes.len() as u64).to_le_bytes());
    hasher.update(metadata);
    for hash in hashes {
        hasher.update(hash);
    }
    hasher.finalize().into()
}

fn build_manifest(
    source: FileId,
    source_len: u64,
    target: FileId,
    metadata: &[u8; 32],
    hashes: &[[u8; 32]],
) -> Vec<u8> {
    let binding = binding_digest(source, source_len, target, metadata, hashes);
    let mut out = Vec::with_capacity(HEADER_LEN + hashes.len() * 32 + DIGEST_LEN);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT.to_le_bytes());
    out.extend_from_slice(&source.0.to_le_bytes());
    out.extend_from_slice(&source.1.to_le_bytes());
    out.extend_from_slice(&source_len.to_le_bytes());
    out.extend_from_slice(&target.0.to_le_bytes());
    out.extend_from_slice(&target.1.to_le_bytes());
    out.extend_from_slice(&(hashes.len() as u64).to_le_bytes());
    out.extend_from_slice(metadata);
    for hash in hashes {
        out.extend_from_slice(hash);
    }
    out.extend_from_slice(&binding);
    out
}

fn parse_manifest(data: &[u8]) -> Result<Manifest> {
    if data.len() < HEADER_LEN + DIGEST_LEN {
        bail!("专属清单被截断");
    }
    let mut position = 0_usize;
    if take(data, &mut position, MAGIC.len())? != MAGIC.as_slice() {
        bail!("专属清单魔数不符");
    }
    let format = take_u32(data, &mut position)?;
    if format != FORMAT {
        bail!("不支持的清单版本 {format}");
    }
    let source = (
        take_u32(data, &mut position)?,
        take_u64(data, &mut position)?,
    );
    let source_len = take_u64(data, &mut position)?;
    let target = (
        take_u32(data, &mut position)?,
        take_u64(data, &mut position)?,
    );
    let count = take_u64(data, &mut position)?;
    if count > MAX_FILES as u64 {
        bail!("清单文件数 {count} 超过上限 {MAX_FILES}");
    }
    let count = usize::try_from(count).map_err(|_| anyhow!("清单文件数超出本机范围"))?;
    let mut metadata = [0_u8; 32];
    metadata.copy_from_slice(take(data, &mut position, 32)?);

    let expected = count
        .checked_mul(32)
        .and_then(|value| value.checked_add(DIGEST_LEN))
        .ok_or_else(|| anyhow!("清单长度溢出"))?;
    if data.len().saturating_sub(position) != expected {
        bail!("专属清单长度与文件数不匹配");
    }

    let mut hashes = Vec::with_capacity(count);
    for _ in 0..count {
        let mut hash = [0_u8; 32];
        hash.copy_from_slice(take(data, &mut position, 32)?);
        hashes.push(hash);
    }
    let mut binding = [0_u8; 32];
    binding.copy_from_slice(take(data, &mut position, DIGEST_LEN)?);
    if position != data.len() {
        bail!("专属清单末尾有多余数据");
    }

    Ok(Manifest {
        source,
        source_len,
        target,
        metadata,
        hashes,
        binding,
    })
}

fn take<'a>(data: &'a [u8], position: &mut usize, length: usize) -> Result<&'a [u8]> {
    let end = (*position)
        .checked_add(length)
        .ok_or_else(|| anyhow!("清单偏移溢出"))?;
    let value = data
        .get(*position..end)
        .ok_or_else(|| anyhow!("专属清单被截断"))?;
    *position = end;
    Ok(value)
}

fn take_u32(data: &[u8], position: &mut usize) -> Result<u32> {
    let bytes: [u8; 4] = take(data, position, 4)?
        .try_into()
        .map_err(|_| anyhow!("清单整数被截断"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn take_u64(data: &[u8], position: &mut usize) -> Result<u64> {
    let bytes: [u8; 8] = take(data, position, 8)?
        .try_into()
        .map_err(|_| anyhow!("清单整数被截断"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn validate_manifest(
    manifest: &Manifest,
    plan: &Plan,
    source: FileId,
    source_len: u64,
    target: FileId,
) -> Result<()> {
    if manifest.source != source || manifest.source_len != source_len {
        bail!("专属清单不属于当前源包，拒绝续解");
    }
    if manifest.target != target {
        bail!("专属清单不属于当前目标目录，拒绝续解");
    }
    if manifest.hashes.len() != plan.files.len() {
        bail!(
            "专属清单文件数 {} 与当前压缩包 {} 不一致",
            manifest.hashes.len(),
            plan.files.len()
        );
    }
    let metadata = metadata_digest(&plan.dirs, &plan.files, plan.binding.as_ref());
    if manifest.metadata != metadata {
        bail!("专属清单的条目元数据摘要不匹配，拒绝续解");
    }
    let binding = binding_digest(
        manifest.source,
        manifest.source_len,
        manifest.target,
        &manifest.metadata,
        &manifest.hashes,
    );
    if manifest.binding != binding {
        bail!("专属清单的校验摘要不匹配，拒绝续解");
    }
    Ok(())
}

fn write_manifest(dest: &Path, bytes: &[u8]) -> Result<(File, FileId)> {
    let path = dest.join(MANIFEST);
    match fs::symlink_metadata(&path) {
        Ok(_) => bail!("保留清单名 {} 已存在，拒绝覆盖", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("检查清单 {} 失败", path.display()));
        }
    }

    let mut temp = Builder::new()
        .prefix(".newzip-recovery-")
        .tempfile_in(dest)
        .with_context(|| format!("在 {} 创建清单临时文件失败", dest.display()))?;
    temp.write_all(bytes)?;
    temp.as_file_mut().flush()?;
    temp.as_file_mut().sync_all()?;
    let persisted = temp
        .persist_noclobber(&path)
        .map_err(|error| anyhow!("原子创建专属清单 {} 失败: {}", path.display(), error.error))?;
    persisted.sync_all()?;
    drop(persisted);

    // Exclusive read + write + DELETE, no sharing: this very handle can be
    // disposed by handle later, without trusting the path a second time.
    let lock =
        ntfs::source(&path).with_context(|| format!("独占锁定专属清单 {} 失败", path.display()))?;
    let id = ntfs::identity(&lock)?;
    let stored = read_limited(&lock, MAX_MANIFEST)?;
    if stored.as_slice() != bytes {
        bail!("专属清单写入后内容不一致，拒绝回收");
    }
    Ok((lock, id))
}

fn read_manifest(dest: &Path) -> Result<(File, Manifest, FileId)> {
    let path = dest.join(MANIFEST);
    // Same exclusive handle contract as `write_manifest`.
    let lock = ntfs::source(&path).with_context(|| {
        format!(
            "续解需要有效的专属清单 {}；请确认目标目录和清单未被移动、删除或被其他程序占用",
            path.display()
        )
    })?;
    let id = ntfs::identity(&lock)?;
    if lock.metadata()?.len() > MAX_MANIFEST {
        bail!("专属清单 {} 过大，拒绝读取", path.display());
    }
    let bytes = read_limited(&lock, MAX_MANIFEST)?;
    let manifest =
        parse_manifest(&bytes).with_context(|| format!("解析专属清单 {} 失败", path.display()))?;
    Ok((lock, manifest, id))
}

fn read_limited(file: &File, limit: u64) -> Result<Vec<u8>> {
    let mut reader = BufReader::with_capacity(READ_BUF, file);
    let mut data = Vec::new();
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        bail!("文件超过读取上限 {limit} 字节");
    }
    Ok(data)
}
