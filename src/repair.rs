//! 损坏 ZIP 修复：只读扫描源包，把**可独立验证**的条目写入新包。
//!
//! 语义与[方案文档](../docs/Bandizip功能与实现方案.md)四.4"损坏 ZIP 修复"一致：
//! 头部损坏的包可以抢救出仍完好的数据条目，**已损坏的数据无法还原**，只会逐项
//! 报告，绝不改写、绝不覆盖源包。三条边界：
//!
//! * 源包始终以只读句柄打开；输出写到目标目录的临时文件，全部条目处理完并
//!   复核输出可重新打开后，才以**不覆盖**方式落位。取消或失败删除临时输出，
//!   目标目录不留半成品；没有任何可恢复条目时不落盘空包。
//! * 一个条目只有满足下列条件才计入"已恢复"：名称通过 [`crate::safe_path`]
//!   且不是符号链接、数据能完整读出、CRC-32 与中央目录记录一致、实际字节数
//!   与声明一致。加密条目只在提供密码并成功解密、CRC 复核通过时恢复；
//!   缺密码或解密失败计入"无法确认 / 损坏"，绝不带猜测写入。
//! * 中央目录可用时按目录逐项处理；中央目录损坏或缺失时退化为**本地头顺序
//!   扫描**：从文件头起逐个解析 `PK\x03\x04`，仅当本地头自洽（方法为
//!   Store/Deflate、非数据描述符占位、区间不越界、无 Zip64 哨兵）且 CRC
//!   复核通过时才写入；解析失败按 4 字节步进继续寻找下一个签名。扫描路径
//!   不支持加密与数据描述符条目，一律如实计入"无法确认"。
//!
//! 修复产物是重新压缩的普通 ZIP，可被 NewZip 与 7-Zip 直接读取；源包字节
//! 全程不变。恢复条目逐条读入内存（单条目上限 [`MAX_ENTRY_SIZE`]），因此
//! 内存峰值取决于最大单个条目而不是整包。

use crate::ProgressFn;
use anyhow::{Context, Result, bail};
use crc32fast::Hasher;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

/// 单条目读入内存与写入输出的上限，与解压侧一致。
const MAX_ENTRY_SIZE: u64 = 512 * 1024 * 1024 * 1024;
/// 条目总数上限，防止恶意中央目录耗尽内存。
const MAX_ENTRIES: usize = 1_000_000;
/// 读取分块大小。
const CHUNK: usize = 128 * 1024;
const LOCAL_SIG: [u8; 4] = *b"PK\x03\x04";

/// 逐项修复结果。
#[derive(Debug, Clone, Default)]
pub struct RepairReport {
    /// 已恢复条目名（按输出包内顺序）。
    pub recovered: Vec<String>,
    /// 数据损坏条目：（名称或位置描述，原因）。
    pub corrupted: Vec<(String, String)>,
    /// 无法确认条目：（名称或位置描述，原因）。例如加密缺密码、名称不安全、
    /// 数据描述符或 Zip64 导致区间不可判定。
    pub unverifiable: Vec<(String, String)>,
    /// 已恢复条目的解压字节合计。
    pub recovered_bytes: u64,
}

impl RepairReport {
    /// 面向用户的单行摘要。
    pub fn summary(&self) -> String {
        format!(
            "修复完成：恢复 {} 项（{} 字节），损坏 {} 项，无法确认 {} 项",
            self.recovered.len(),
            self.recovered_bytes,
            self.corrupted.len(),
            self.unverifiable.len(),
        )
    }
}

/// 修复 `archive`，把可验证条目写入新包 `output`。
///
/// * `archive` 只读打开，绝不改动；非普通文件与重解析点拒绝。
/// * `output` 已存在立即失败，绝不覆盖；输出经临时文件复核后不覆盖落位。
/// * 进度沿用 [`crate::ProgressFn`] 的 `(已处理条目数, 条目总数, 已恢复字节)`；
///   本地头扫描路径无法预知总数，总数报 `0`（界面按不确定进度处理）。
/// * `cancel` 在每条目开始前检查；取消删除临时输出并报错。
pub fn repair_zip(
    archive: &Path,
    output: &Path,
    password: Option<&str>,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<RepairReport> {
    let source_meta = fs::symlink_metadata(archive)
        .with_context(|| format!("无法读取源包 {}", archive.display()))?;
    if !source_meta.is_file() {
        bail!("源包不是普通文件: {}", archive.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if source_meta.file_attributes() & 0x400 != 0 {
            bail!("拒绝链接或重解析点的源包: {}", archive.display());
        }
    }
    if std::path::absolute(archive).ok() == std::path::absolute(output).ok() {
        bail!("目标不能与源包相同: {}", output.display());
    }
    if fs::symlink_metadata(output).is_ok() {
        bail!("目标已存在，未覆盖: {}", output.display());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !parent.is_dir() {
        bail!("目标目录 {} 不存在", parent.display());
    }

    let tmp = tempfile::Builder::new()
        .prefix(".newzip-repair-")
        .suffix(".zip")
        .tempfile_in(parent)
        .with_context(|| format!("无法在 {} 创建修复临时文件", parent.display()))?;
    let tmp_path = tmp.into_temp_path();
    let result = repair_into(archive, &tmp_path, password, progress, cancel);
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let _ = fs::remove_file(&*tmp_path);
            return Err(error);
        }
    };
    if report.recovered.is_empty() {
        // 没有可恢复条目：不落盘空包，逐项原因留在报告里由调用方呈现。
        let _ = fs::remove_file(&*tmp_path);
        return Ok(report);
    }
    if let Err(error) = verify_output(&tmp_path, report.recovered.len()) {
        let _ = fs::remove_file(&*tmp_path);
        return Err(error);
    }
    if fs::symlink_metadata(output).is_ok() {
        let _ = fs::remove_file(&*tmp_path);
        bail!("目标已存在，未覆盖: {}", output.display());
    }
    fs::rename(&*tmp_path, output).inspect_err(|_| {
        let _ = fs::remove_file(&*tmp_path);
    })?;
    // Preserve the source archive's download-origin marker on the repaired
    // archive itself. This keeps Windows SmartScreen/Explorer warnings from
    // disappearing when a damaged downloaded ZIP is rebuilt.
    crate::zone::propagate_zone_files(archive, std::slice::from_ref(&output.to_path_buf()));
    std::mem::forget(tmp_path);
    Ok(report)
}

/// 中央目录可用则逐项修复；否则退化为本地头扫描。
fn repair_into(
    archive: &Path,
    tmp_output: &Path,
    password: Option<&str>,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<RepairReport> {
    let file =
        File::open(archive).with_context(|| format!("只读打开失败: {}", archive.display()))?;
    let central = zip::ZipArchive::new(BufReader::new(&file));
    match central {
        Ok(zip) => repair_from_central_directory(zip, tmp_output, password, progress, cancel),
        Err(cd_error) => repair_by_local_scan(file, tmp_output, progress, cancel)
            .with_context(|| format!("中央目录不可用（{cd_error}），本地头扫描也未完成")),
    }
}

fn file_options(size: u64) -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(size > u32::MAX as u64)
}

fn dir_options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

/// 中央目录路径：逐项读出、独立 CRC 复核，能过校验的写入新包。
fn repair_from_central_directory<R: Read + Seek>(
    mut zip: zip::ZipArchive<R>,
    tmp_output: &Path,
    password: Option<&str>,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<RepairReport> {
    let count = zip.len();
    if count > MAX_ENTRIES {
        bail!("源包条目数 {count} 超过上限 {MAX_ENTRIES}");
    }
    let out = File::create(tmp_output)
        .with_context(|| format!("无法创建修复临时输出 {}", tmp_output.display()))?;
    let mut writer = ZipWriter::new(std::io::BufWriter::new(out));
    let mut report = RepairReport::default();

    for index in 0..count {
        if cancel.load(Ordering::Relaxed) {
            bail!("修复已取消");
        }
        let describe = format!("#index{index}");
        // 先只读元数据（`by_index_data` 不解密、不校验密码）判定名称、
        // 类型与加密状态；数据读取失败或密码错误在后面按分类报告。
        let entry = match zip.by_index_data(index) {
            Ok(entry) => entry,
            Err(error) => {
                report
                    .corrupted
                    .push((describe, format!("中央目录条目不可读：{error}")));
                progress(index + 1, count, report.recovered_bytes);
                continue;
            }
        };
        let name = entry
            .name()
            .map(|cow| cow.into_owned())
            .unwrap_or_else(|_| String::new());
        let is_dir = entry.is_dir();
        let is_link = entry.is_symlink();
        let encrypted = entry.encrypted();
        let declared = entry.size();
        let expected_crc = entry.crc32();
        let label = if name.is_empty() {
            describe
        } else {
            name.clone()
        };
        if encrypted && password.is_none() {
            report
                .unverifiable
                .push((label, "条目已加密，未提供密码".to_owned()));
            progress(index + 1, count, report.recovered_bytes);
            continue;
        }
        if is_link {
            report
                .unverifiable
                .push((label, "符号链接条目不写入修复包".to_owned()));
            progress(index + 1, count, report.recovered_bytes);
            continue;
        }
        if let Err(error) = crate::safe_path(&name) {
            report
                .unverifiable
                .push((label, format!("名称不安全：{error}")));
            progress(index + 1, count, report.recovered_bytes);
            continue;
        }
        if !is_dir && declared > MAX_ENTRY_SIZE {
            report
                .corrupted
                .push((label, format!("声明大小 {declared} 超过上限")));
            progress(index + 1, count, report.recovered_bytes);
            continue;
        }
        let plain = match read_and_verify(&mut zip, index, password, is_dir, declared, expected_crc)
        {
            Ok(bytes) => bytes,
            Err(reason) => {
                if reason.is_unverifiable {
                    report.unverifiable.push((label, reason.message));
                } else {
                    report.corrupted.push((label, reason.message));
                }
                progress(index + 1, count, report.recovered_bytes);
                continue;
            }
        };
        let write = (|| -> zip::result::ZipResult<Option<()>> {
            if is_dir {
                let trimmed = name.trim_end_matches(['/', '\\']);
                if trimmed.is_empty() {
                    // 只有 " /" 这类退化目录名：无处安放，按无法确认跳过。
                    return Ok(None);
                }
                writer.add_directory(trimmed.to_owned(), dir_options())?;
            } else {
                writer.start_file(name.clone(), file_options(plain.len() as u64))?;
                writer.write_all(&plain)?;
            }
            Ok(Some(()))
        })();
        match write {
            Ok(Some(())) => {
                report.recovered_bytes += plain.len() as u64;
                report.recovered.push(label);
            }
            Ok(None) => report
                .unverifiable
                .push((label, "目录名退化（仅分隔符），跳过".to_owned())),
            Err(error) => report
                .corrupted
                .push((label, format!("写入输出失败：{error}"))),
        }
        progress(index + 1, count, report.recovered_bytes);
    }
    writer
        .finish()
        .with_context(|| format!("完成修复输出失败: {}", tmp_output.display()))?;
    Ok(report)
}

/// 条目读取失败的分类：是否"无法确认"（其余按损坏）。
struct EntryFailure {
    is_unverifiable: bool,
    message: String,
}

/// 完整读出一个条目并复核 CRC 与声明大小；失败时给出分类原因。
fn read_and_verify<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    index: usize,
    password: Option<&str>,
    is_dir: bool,
    declared: u64,
    expected_crc: u32,
) -> Result<Vec<u8>, EntryFailure> {
    let mut entry = if let Some(pw) = password {
        zip.by_index_decrypt(index, pw.as_bytes())
            .map_err(|error| EntryFailure {
                is_unverifiable: false,
                message: format!("密码错误或数据损坏：{error}"),
            })?
    } else {
        zip.by_index(index).map_err(|error| EntryFailure {
            is_unverifiable: false,
            message: format!("无法打开条目：{error}"),
        })?
    };
    let mut hasher = Hasher::new();
    let mut out: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; CHUNK];
    loop {
        let read = entry.read(&mut chunk).map_err(|error| {
            let text = error.to_string();
            EntryFailure {
                is_unverifiable: text.contains("password") || text.contains("encrypted"),
                message: format!("读取失败：{error}"),
            }
        })?;
        if read == 0 {
            break;
        }
        if (out.len() + read) as u64 > declared.min(MAX_ENTRY_SIZE) {
            return Err(EntryFailure {
                is_unverifiable: false,
                message: format!("实际数据超过声明大小 {declared}"),
            });
        }
        hasher.update(&chunk[..read]);
        out.extend_from_slice(&chunk[..read]);
    }
    let actual_crc = hasher.finalize();
    if !is_dir {
        if actual_crc != expected_crc {
            return Err(EntryFailure {
                is_unverifiable: false,
                message: format!("CRC 校验不符（记录 {expected_crc:08x}，实际 {actual_crc:08x}）"),
            });
        }
        if out.len() as u64 != declared {
            return Err(EntryFailure {
                is_unverifiable: false,
                message: format!("实际读出 {} 字节，中央目录声明 {declared} 字节", out.len()),
            });
        }
    }
    Ok(out)
}

/// 输出包重新打开自校验：能按 ZIP 打开且条目数一致。
fn verify_output(path: &Path, expected_entries: usize) -> Result<()> {
    let file = File::open(path)?;
    let zip =
        zip::ZipArchive::new(BufReader::new(file)).context("修复输出无法重新打开，已放弃落位")?;
    if zip.len() != expected_entries {
        bail!(
            "修复输出条目数 {} 与预期 {expected_entries} 不一致",
            zip.len()
        );
    }
    Ok(())
}

/// 中央目录缺失/损坏时的本地头顺序扫描（Store/Deflate、非加密、非描述符）。
fn repair_by_local_scan(
    file: File,
    tmp_output: &Path,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<RepairReport> {
    let total_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let out = File::create(tmp_output)
        .with_context(|| format!("无法创建修复临时输出 {}", tmp_output.display()))?;
    let mut writer = ZipWriter::new(std::io::BufWriter::new(out));
    let mut report = RepairReport::default();
    let mut pos: u64 = 0;
    let mut handled = 0_usize;

    while pos + LOCAL_SIG.len() as u64 <= total_len {
        if cancel.load(Ordering::Relaxed) {
            bail!("修复已取消");
        }
        reader.seek(SeekFrom::Start(pos))?;
        let mut signature = [0_u8; 4];
        if reader.read_exact(&mut signature).is_err() || signature != LOCAL_SIG {
            pos += 1;
            continue;
        }
        // 本地头固定 30 字节；签名已读，余下 26 字段的偏移相对本块起点
        // （即规范绝对偏移减 4）：flags +2、method +4、crc +10、csize +14、
        // usize +18、name_len +22、extra_len +24。
        let mut fixed = [0_u8; 26];
        if reader.read_exact(&mut fixed).is_err() {
            report
                .unverifiable
                .push((format!("@{pos}"), "本地头截断".to_owned()));
            handled += 1;
            progress(handled, 0, report.recovered_bytes);
            pos += 4;
            continue;
        }
        let flags = u16::from_le_bytes([fixed[2], fixed[3]]);
        let method = u16::from_le_bytes([fixed[4], fixed[5]]);
        let crc32 = u32::from_le_bytes([fixed[10], fixed[11], fixed[12], fixed[13]]);
        let csize = u32::from_le_bytes([fixed[14], fixed[15], fixed[16], fixed[17]]) as u64;
        let usize_field = u32::from_le_bytes([fixed[18], fixed[19], fixed[20], fixed[21]]) as u64;
        let name_len = u16::from_le_bytes([fixed[22], fixed[23]]) as usize;
        let extra_len = u16::from_le_bytes([fixed[24], fixed[25]]) as usize;
        let mut variable = vec![0_u8; name_len + extra_len];
        if reader.read_exact(&mut variable).is_err() {
            report
                .unverifiable
                .push((format!("@{pos}"), "本地头名称区截断".to_owned()));
            handled += 1;
            progress(handled, 0, report.recovered_bytes);
            pos += 4;
            continue;
        }
        let name = String::from_utf8_lossy(&variable[..name_len]).into_owned();
        let describe = if name.is_empty() {
            format!("@{pos}")
        } else {
            name.clone()
        };
        let header_end = pos + 4 + fixed.len() as u64 + name_len as u64 + extra_len as u64;
        let outcome: Result<(Vec<u8>, bool), EntryFailure> = (|| {
            if flags & 1 != 0 {
                return Err(EntryFailure {
                    is_unverifiable: true,
                    message: "条目已加密，扫描路径不支持解密".to_owned(),
                });
            }
            if flags & 0x08 != 0 {
                return Err(EntryFailure {
                    is_unverifiable: true,
                    message: "数据描述符条目的大小无法从本地头确认".to_owned(),
                });
            }
            if !matches!(method, 0 | 8) {
                return Err(EntryFailure {
                    is_unverifiable: true,
                    message: format!("压缩方法 {method} 不在扫描支持范围"),
                });
            }
            if csize == u64::from(u32::MAX) || usize_field == u64::from(u32::MAX) {
                return Err(EntryFailure {
                    is_unverifiable: true,
                    message: "条目使用 Zip64 哨兵，扫描路径不支持".to_owned(),
                });
            }
            let data_end = header_end.checked_add(csize).ok_or_else(|| EntryFailure {
                is_unverifiable: true,
                message: "数据区间声明溢出".to_owned(),
            })?;
            if data_end > total_len {
                return Err(EntryFailure {
                    is_unverifiable: false,
                    message: format!(
                        "声明数据 {csize} 字节越过文件末尾（{header_end} + {csize} > {total_len}）"
                    ),
                });
            }
            if crate::safe_path(&name).is_err() {
                return Err(EntryFailure {
                    is_unverifiable: true,
                    message: "名称不安全，不写入修复包".to_owned(),
                });
            }
            let is_dir = name.ends_with('/') || name.ends_with('\\');
            let mut payload = vec![0_u8; csize as usize];
            reader
                .seek(SeekFrom::Start(header_end))
                .map_err(|error| EntryFailure {
                    is_unverifiable: false,
                    message: format!("定位数据区失败：{error}"),
                })?;
            reader
                .read_exact(&mut payload)
                .map_err(|error| EntryFailure {
                    is_unverifiable: false,
                    message: format!("数据区读取失败：{error}"),
                })?;
            let plain: Vec<u8> = if method == 0 {
                payload
            } else {
                let decoder = flate2::read::DeflateDecoder::new(std::io::Cursor::new(payload));
                let mut decoded = Vec::new();
                // take(声明 + 1)：解压炸弹最多比声明多读 1 字节即被截断，
                // 下面的长度比对据此判为损坏。
                decoder
                    .take(usize_field.saturating_add(1))
                    .read_to_end(&mut decoded)
                    .map_err(|error| EntryFailure {
                        is_unverifiable: false,
                        message: format!("Deflate 解压失败：{error}"),
                    })?;
                decoded
            };
            if !is_dir {
                if plain.len() as u64 != usize_field {
                    return Err(EntryFailure {
                        is_unverifiable: false,
                        message: format!(
                            "解压得到 {} 字节，本地头声明 {usize_field} 字节",
                            plain.len()
                        ),
                    });
                }
                let mut hasher = Hasher::new();
                hasher.update(&plain);
                if hasher.finalize() != crc32 {
                    return Err(EntryFailure {
                        is_unverifiable: false,
                        message: "CRC-32 校验不符".to_owned(),
                    });
                }
            }
            Ok((plain, is_dir))
        })();

        match outcome {
            Ok((plain, is_dir)) => {
                let write = (|| -> zip::result::ZipResult<()> {
                    if is_dir {
                        let trimmed = name.trim_end_matches(['/', '\\']);
                        if !trimmed.is_empty() {
                            writer.add_directory(trimmed.to_owned(), dir_options())?;
                        }
                    } else {
                        writer.start_file(name.clone(), file_options(plain.len() as u64))?;
                        writer.write_all(&plain)?;
                    }
                    Ok(())
                })();
                match write {
                    Ok(()) => {
                        report.recovered_bytes += plain.len() as u64;
                        report.recovered.push(describe);
                    }
                    Err(error) => report
                        .corrupted
                        .push((describe, format!("写入输出失败：{error}"))),
                }
                pos = header_end + csize;
            }
            Err(reason) => {
                if reason.is_unverifiable {
                    report.unverifiable.push((describe, reason.message));
                } else {
                    report.corrupted.push((describe, reason.message));
                }
                pos += 4;
            }
        }
        handled += 1;
        progress(handled, 0, report.recovered_bytes);
    }
    writer
        .finish()
        .with_context(|| format!("完成修复输出失败: {}", tmp_output.display()))?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("newzip-repair-test-")
            .tempdir()
            .expect("临时目录")
    }

    fn no_progress() -> crate::ProgressFn<'static> {
        &|_, _, _| {}
    }

    /// 自建一个含目录、好文件、随后被改写数据的 ZIP。
    fn sample_zip(dir: &Path) -> PathBuf {
        let archive = dir.join("样本.zip");
        let mut out = File::create(&archive).unwrap();
        let mut writer = ZipWriter::new(std::io::BufWriter::new(&mut out));
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .add_directory("子目录".to_owned(), dir_options())
            .unwrap();
        writer.start_file("子目录/完好.txt", stored).unwrap();
        writer.write_all(b"12345").unwrap();
        writer.start_file("损坏.txt", stored).unwrap();
        writer.write_all(b"abcde").unwrap();
        writer.finish().unwrap();
        // 只破坏第二个条目的数据字节（中央目录保持完好，CRC 因此不再匹配）。
        let mut bytes = fs::read(&archive).unwrap();
        let at = bytes
            .windows(5)
            .rposition(|w| w == b"abcde")
            .expect("找到损坏目标");
        bytes[at..at + 5].copy_from_slice(b"XXXXX");
        fs::write(&archive, &bytes).unwrap();
        archive
    }

    #[test]
    fn repair_recovers_good_entries_and_reports_corrupt() {
        let temp = scratch();
        let archive = sample_zip(temp.path());
        let source_before = fs::read(&archive).unwrap();
        let output = temp.path().join("修复.zip");
        let report = repair_zip(
            &archive,
            &output,
            None,
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            report.recovered.iter().any(|n| n == "子目录/完好.txt"),
            "{:?}",
            report.recovered
        );
        assert!(
            report.recovered.iter().any(|n| n == "子目录/"),
            "{:?}",
            report.recovered
        );
        assert!(
            report.corrupted.iter().any(|(n, _)| n == "损坏.txt"),
            "{:?}",
            report.corrupted
        );
        assert_eq!(report.recovered_bytes, 5);
        assert_eq!(
            fs::read(&archive).unwrap(),
            source_before,
            "源包必须逐字节不变"
        );
        let mut zip = zip::ZipArchive::new(File::open(&output).unwrap()).unwrap();
        assert_eq!(zip.len(), report.recovered.len());
        let mut text = String::new();
        zip.by_name("子目录/完好.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "12345");
    }

    #[test]
    fn repair_without_central_directory_scans_local_headers() {
        let temp = scratch();
        let archive = temp.path().join("无目录.zip");
        {
            let mut out = File::create(&archive).unwrap();
            let mut writer = ZipWriter::new(std::io::BufWriter::new(&mut out));
            writer
                .start_file(
                    "甲.txt",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all("可救的数据可救的数据".as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        // 抹掉 EOCD 与中央目录：只保留本地头 + 数据。
        let mut bytes = fs::read(&archive).unwrap();
        let cut = bytes
            .windows(4)
            .position(|w| w == *b"PK\x01\x02")
            .expect("中央目录起点");
        bytes.truncate(cut);
        fs::write(&archive, &bytes).unwrap();
        let output = temp.path().join("扫描.zip");
        let report = repair_zip(
            &archive,
            &output,
            None,
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.recovered, vec!["甲.txt".to_owned()], "{report:?}");
        let mut text = String::new();
        zip::ZipArchive::new(File::open(&output).unwrap())
            .unwrap()
            .by_name("甲.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "可救的数据可救的数据");
    }

    #[test]
    fn repair_never_overwrites_and_refuses_same_target() {
        let temp = scratch();
        let archive = sample_zip(temp.path());
        let output = temp.path().join("占用.zip");
        fs::write(&output, b"placeholder").unwrap();
        let error = repair_zip(
            &archive,
            &output,
            None,
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("未覆盖"), "{error}");
        assert_eq!(fs::read(&output).unwrap(), b"placeholder");
        let same = repair_zip(
            &archive,
            &archive,
            None,
            no_progress(),
            &AtomicBool::new(false),
        );
        assert!(
            same.err()
                .is_some_and(|e| e.to_string().contains("不能与源包相同"))
        );
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-"))
            .collect();
        assert!(leftovers.is_empty(), "残留: {leftovers:?}");
    }

    #[test]
    fn repair_cancel_leaves_no_output() {
        let temp = scratch();
        let archive = sample_zip(temp.path());
        let output = temp.path().join("取消.zip");
        let cancel = AtomicBool::new(true);
        let error = repair_zip(&archive, &output, None, no_progress(), &cancel).unwrap_err();
        assert!(error.to_string().contains("取消"), "{error}");
        assert!(fs::symlink_metadata(&output).is_err(), "取消不得留下输出");
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-"))
            .collect();
        assert!(leftovers.is_empty(), "残留: {leftovers:?}");
    }

    #[test]
    fn repair_reports_encrypted_entries_and_handles_password() {
        let temp = scratch();
        let input = temp.path().join("payload.bin");
        fs::write(&input, vec![7_u8; 40_000]).unwrap();
        let archive = temp.path().join("加密.zip");
        crate::create_many(&archive, &[input], Some("pass-测试")).unwrap();
        // 无密码：已加密条目计入无法确认，绝不解密写入，也不落空包。
        let no_pw = temp.path().join("无密.zip");
        let report = repair_zip(
            &archive,
            &no_pw,
            None,
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            report
                .unverifiable
                .iter()
                .any(|(_, reason)| reason.contains("加密")),
            "{:?}",
            report.unverifiable
        );
        assert!(
            fs::symlink_metadata(&no_pw).is_err(),
            "无可恢复条目不落空包"
        );
        // 错误密码：CRC 复核不一致，报告损坏，不写入修复包。
        let bad_pw = temp.path().join("错密.zip");
        let report = repair_zip(
            &archive,
            &bad_pw,
            Some("错误密码"),
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(report.recovered.is_empty(), "{:?}", report.recovered);
        // 正确密码：同一条目可验证并恢复，内容逐字节一致。
        let good_pw = temp.path().join("对密.zip");
        let report = repair_zip(
            &archive,
            &good_pw,
            Some("pass-测试"),
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.recovered, vec!["payload.bin".to_owned()]);
        let mut out = Vec::new();
        zip::ZipArchive::new(File::open(&good_pw).unwrap())
            .unwrap()
            .by_name("payload.bin")
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, vec![7_u8; 40_000]);
    }

    #[test]
    fn repair_output_is_readable_by_newzip_listing() {
        let temp = scratch();
        let archive = sample_zip(temp.path());
        let output = temp.path().join("复检.zip");
        repair_zip(
            &archive,
            &output,
            None,
            no_progress(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let entries = crate::list(&output).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.iter().any(|n| n.contains("完好")), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("损坏")), "{names:?}");
        crate::test(&output).unwrap();
    }
}
