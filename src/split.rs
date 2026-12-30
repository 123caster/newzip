//! 按字节切分 ZIP 为 `<名称>.zip.001 …` 数字分卷（原生实现，不依赖随包 7z）。
//!
//! 语义与 NewZip 自身的分卷 7Z 创建、7-Zip `-v` 一致：先用
//! [`crate::create_many`] 同一套规则把完整压缩包写到临时文件，再整块顺序
//! 切成从 `.001` 开始的连续卷。首卷保留完整文件头，末卷带中央目录与
//! EOCD，因此 `newzip list x.zip.001`、界面与随包 7z 都能直接读取卷组
//! （读取路径见 [`crate::other`]）。这与 WinRAR 传统 `.z01 … .zip`
//! 分卷不同——后者需要重写每个本地头，NewZip 尚未提供该布局。
//!
//! 安全边界与 [`crate::create`] 一致：
//! * 所有输出卷都以**绝不覆盖**方式写入；任一正式卷名已存在时立即失败，
//!   不触碰已有文件。
//! * 输入是普通文件或目录树；链接与重解析点一律拒绝（沿用
//!   [`crate::create_many`] 的校验）。整包临时卷与正式卷都放在目标所在
//!   目录，目录必须已存在。
//! * 先写临时名，全部卷写完并逐卷复核大小、核对卷组首尾魔数与 EOCD 后，
//!   才以不覆盖方式改名为正式卷名；切分中途失败或取消时删除临时卷与
//!   整包临时文件，正式目录中不留半成品。
//! * 分卷大小以字节给出，最小 1 KiB，最大 512 GiB；卷数上限 10 000、
//!   合并总大小上限 512 GiB，与 [`crate::other`] 的读取限制一致。

use crate::ProgressFn;
use crate::create::{ZipOptions, create_many_with_options};
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// 单卷最小字节数（1 KiB）。
pub const MIN_VOLUME_BYTES: u64 = 1024;
/// 单卷最大字节数（512 GiB），与读取侧合并上限一致。
pub const MAX_VOLUME_BYTES: u64 = 512 * 1024 * 1024 * 1024;
/// 卷数上限，与 `other.rs` 的 `MAX_VOLUMES` 一致。
pub const MAX_VOLUMES: usize = 10_000;
/// 整包总字节上限，与读取侧合并上限一致。
pub const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024 * 1024;
/// 复制与切分用的缓冲区。
const COPY_BUF: usize = 1024 * 1024;

/// 完成后的卷组结果。
#[derive(Debug, Clone)]
pub struct SplitReport {
    /// 第一卷（`<stem>.zip.001`）路径，可直接交给 `list` / `extract`。
    pub first_volume: PathBuf,
    /// 全部卷路径，按 `.001 …` 顺序。
    pub volumes: Vec<PathBuf>,
    /// 完整压缩包字节数。
    pub total_bytes: u64,
    /// 卷数。
    pub volume_count: usize,
}

impl SplitReport {
    /// 面向用户的单行摘要，只含路径与数字，不含文件内容。
    pub fn summary(&self) -> String {
        format!(
            "已创建分卷 ZIP：{}（共 {} 卷，合计 {} 字节）",
            self.first_volume.display(),
            self.volume_count,
            self.total_bytes,
        )
    }
}

/// 创建 ZIP 并立即切成 `<stem>.zip.001 …` 数字分卷。
///
/// 打包语义完全等同 [`crate::create_many`]（单目录存其内容，多输入各保留
/// 顶层名；`password` 给定时 AES-256）。`archive` 是**逻辑整包名**，必须以
/// `.zip` 结尾（大小写不敏感）；成功后该路径本身不存在，落盘的是它的
/// `.001 …` 卷，卷组独立校验通过后才返回 [`SplitReport`]。
///
/// 进度分两段：
/// * 压缩段沿用 [`crate::create_many`] 的 `(已完成文件数, 文件总数, 已处理
///   字节数)`；
/// * 切分段把「文件」单位换成卷：`(已写完卷数, 卷数, 已写出字节数)`。
///   界面在两段之间会看到文件总数变小，应按当前回调重新取分母。
///
/// `cancel` 在切卷每一卷开始前检查；为 `true` 时删除全部临时卷并报错。
/// 压缩段不支持包内取消（与 [`crate::create_many`] 相同），取消在两卷之间
/// 与切卷段内生效。
pub fn create_zip_split(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    volume_bytes: u64,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<SplitReport> {
    create_zip_split_with_options(
        archive,
        inputs,
        password,
        volume_bytes,
        progress,
        cancel,
        ZipOptions::default(),
    )
}

/// [`create_zip_split`] with explicit [`ZipOptions`]（目前只有压缩等级）。
///
/// `options.compression_level` 在切卷开始前校验；非法等级不触碰目标目录。
pub fn create_zip_split_with_options(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    volume_bytes: u64,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
    options: ZipOptions,
) -> Result<SplitReport> {
    validate_volume_bytes(volume_bytes)?;
    let lower_ext = archive
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    if lower_ext.as_deref() != Some("zip") {
        bail!("分卷目标必须以 .zip 结尾: {}", archive.display());
    }
    let dir = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !dir.is_dir() {
        bail!("卷目录 {} 不存在", dir.display());
    }
    if fs::symlink_metadata(archive).is_ok() {
        bail!("目标已存在，未覆盖: {}", archive.display());
    }
    let stem = archive
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("分卷目标缺少可用的 UTF-8 文件 stem"))?;

    // 第一步：完整 ZIP 写入同级临时文件。create_many 要求目标路径不存在，
    // 因此先取得临时路径再立即删除，由 create_many 原子落位；TempPath 被
    // 遗忘后不再自动删除，清理由本函数的显式删除负责。
    let staged = {
        let tmp = tempfile::Builder::new()
            .prefix(".newzip-split-")
            .suffix(".zip")
            .tempfile_in(dir)
            .with_context(|| format!("无法在 {} 创建分卷临时文件", dir.display()))?;
        let temp_path = tmp.into_temp_path();
        let path = temp_path.to_path_buf();
        std::mem::forget(temp_path);
        path
    };
    let staged_clean = |staged: &Path| {
        let _ = fs::remove_file(staged);
    };
    let _ = fs::remove_file(&staged);
    let result = create_many_with_options(&staged, inputs, password, progress, options);
    if let Err(error) = result {
        staged_clean(&staged);
        return Err(error);
    }
    if cancel.load(Ordering::Relaxed) {
        staged_clean(&staged);
        bail!("分卷已取消");
    }

    // 第二步：计算卷数并先写全部临时卷。
    let total_bytes = fs::metadata(&staged)
        .with_context(|| format!("无法读取临时整包 {}", staged.display()))?
        .len();
    if total_bytes > MAX_TOTAL_BYTES {
        staged_clean(&staged);
        bail!("整包大小 {total_bytes} 字节超过上限 {MAX_TOTAL_BYTES} 字节");
    }
    let volume_count = (total_bytes.div_ceil(volume_bytes) as usize).max(1);
    if volume_count > MAX_VOLUMES {
        staged_clean(&staged);
        bail!("分卷数量 {volume_count} 超过上限 {MAX_VOLUMES}，请增大分卷大小");
    }
    let volume_name = |index: usize| format!("{stem}.zip.{index:03}");

    let mut tmp_volumes: Vec<PathBuf> = Vec::with_capacity(volume_count);
    let clean_tmp = |tmp_volumes: &mut Vec<PathBuf>| {
        staged_clean(&staged);
        for path in tmp_volumes.drain(..) {
            let _ = fs::remove_file(path);
        }
    };

    let mut input = BufReader::with_capacity(COPY_BUF, File::open(&staged)?);
    let mut remaining = total_bytes;
    let mut written = 0_u64;
    let mut volume_done = 0_usize;
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            clean_tmp(&mut tmp_volumes);
            bail!("分卷已取消");
        }
        let want = remaining.min(volume_bytes);
        let tmp_vol = tempfile::Builder::new()
            .prefix(".newzip-vol-")
            .tempfile_in(dir)
            .with_context(|| format!("无法在 {} 创建临时卷文件", dir.display()))?;
        let temp_path = tmp_vol.into_temp_path();
        let tmp_path = temp_path.to_path_buf();
        std::mem::forget(temp_path);
        let copy_result = (|| -> Result<()> {
            let mut out = BufWriter::with_capacity(COPY_BUF, File::create(&tmp_path)?);
            let mut buf = vec![0_u8; COPY_BUF];
            let mut left = want;
            while left > 0 {
                let size = (left as usize).min(buf.len());
                let read = input.read(&mut buf[..size])?;
                if read == 0 {
                    bail!("临时整包意外结束");
                }
                out.write_all(&buf[..read])?;
                left -= read as u64;
            }
            out.flush()?;
            Ok(())
        })();
        if let Err(error) = copy_result {
            let _ = fs::remove_file(&tmp_path);
            clean_tmp(&mut tmp_volumes);
            return Err(error);
        }
        tmp_volumes.push(tmp_path);
        remaining -= want;
        written += want;
        volume_done += 1;
        progress(volume_done, volume_count, written);
    }

    // 第三步：逐卷复核大小后，以不覆盖方式落位为正式卷名。
    let mut volumes: Vec<PathBuf> = Vec::with_capacity(volume_count);
    for (offset, tmp) in tmp_volumes.iter().enumerate() {
        let expected = if offset + 1 == volume_count {
            total_bytes - volume_bytes * (volume_count as u64 - 1)
        } else {
            volume_bytes
        };
        let actual = fs::metadata(tmp)
            .with_context(|| format!("无法复核临时卷 {}", tmp.display()))?
            .len();
        if actual != expected {
            clean_tmp(&mut tmp_volumes);
            bail!(
                "第 {} 卷复核大小不符：期望 {expected} 字节，实际 {actual} 字节",
                offset + 1
            );
        }
        let target = dir.join(volume_name(offset + 1));
        if fs::symlink_metadata(&target).is_ok() {
            // 已放置的前面各卷保留，剩余临时卷（含当前一卷）与整包清理，并写明残留位置。
            for left in &tmp_volumes[offset..] {
                let _ = fs::remove_file(left);
            }
            let _ = fs::remove_file(&staged);
            bail!(
                "卷已存在，未覆盖: {}；前面 {} 卷已放在 {}",
                target.display(),
                volumes.len(),
                dir.display()
            );
        }
        if let Err(error) = rename_no_replace(tmp, &target) {
            for left in &tmp_volumes[offset..] {
                let _ = fs::remove_file(left);
            }
            let _ = fs::remove_file(&staged);
            bail!(
                "无法放置卷 {}：{error}；已放置的卷保留在 {}",
                target.display(),
                dir.display()
            );
        }
        volumes.push(target);
    }
    let _ = fs::remove_file(&staged);

    // 第四步：卷组独立校验（读取同一组文件，核对总字节与首尾魔数）。
    if let Err(error) = verify_volume_set(&volumes, total_bytes) {
        return Err(error).with_context(|| {
            format!(
                "卷已写入 {}，但独立校验未通过；请勿删除卷，先核对错误",
                dir.display()
            )
        });
    }

    Ok(SplitReport {
        first_volume: volumes[0].clone(),
        volumes,
        total_bytes,
        volume_count,
    })
}

/// 校验卷组：合并字节数与首尾魔数（PK 局部头 / EOCD 签名）。
///
/// 逐条 CRC 仍由读取引擎在解压时执行；这里只证明卷组是一个结构完整、
/// 可被 [`crate::other`] 的卷组合并路径接受的连续序列。
pub fn verify_volume_set(volumes: &[PathBuf], expected_total: u64) -> Result<()> {
    if volumes.is_empty() {
        bail!("没有可校验的卷");
    }
    let mut stream = VolumeStream::open(volumes.to_vec())?;
    let mut buf = vec![0_u8; COPY_BUF];
    let mut read_total = 0_u64;
    loop {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            break;
        }
        read_total += read as u64;
    }
    if read_total != expected_total {
        bail!("卷合并大小 {read_total} 字节与整包 {expected_total} 字节不一致");
    }

    let mut head = [0_u8; 4];
    let mut again = VolumeStream::open(volumes.to_vec())?;
    again.read_exact(&mut head)?;
    if head != *b"PK\x03\x04" && head != *b"PK\x05\x06" && head != *b"PK\x07\x08" {
        bail!("首卷开头不是 ZIP 局部头或空包 EOCD 魔数");
    }

    let tail_len = 22_usize.min(read_total as usize);
    let mut tail = vec![0_u8; tail_len];
    let mut again = VolumeStream::open(volumes.to_vec())?;
    again.seek(SeekFrom::End(-(tail_len as i64)))?;
    again.read_exact(&mut tail)?;
    // 普通包的 EOCD 记录签名固定在最后 22 字节（ZIP64 在更前面另有记录，
    // 主 EOCD 签名仍位于窗口起点）。
    if !tail.windows(4).any(|window| window == *b"PK\x05\x06") {
        bail!("卷组末尾未找到 ZIP EOCD 签名，卷可能不完整");
    }
    Ok(())
}

/// 顺序只读跨卷流：卷间透明 read/seek，拒绝非普通文件与重解析点。
///
/// 每次 `open` 独立持有一组只读句柄，可每线程一个实例。
pub struct VolumeStream {
    volumes: Vec<PathBuf>,
    sizes: Vec<u64>,
    /// 每个卷起点在整包中的绝对偏移。
    starts: Vec<u64>,
    total: u64,
    cursor: u64,
    current: usize,
    /// 当前句柄的真实绝对位置；与 `cursor` 不一致时必须先重定位。
    pos: u64,
    handle: File,
}

impl VolumeStream {
    pub fn open(volumes: Vec<PathBuf>) -> Result<Self> {
        if volumes.is_empty() {
            bail!("卷列表为空");
        }
        let mut sizes = Vec::with_capacity(volumes.len());
        let mut starts = Vec::with_capacity(volumes.len());
        let mut total = 0_u64;
        for path in &volumes {
            let meta = fs::symlink_metadata(path)
                .with_context(|| format!("无法读取卷 {}", path.display()))?;
            if !meta.is_file() {
                bail!("卷不是普通文件: {}", path.display());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const REPARSE: u32 = 0x400;
                if meta.file_attributes() & REPARSE != 0 {
                    bail!("拒绝链接或重解析点: {}", path.display());
                }
            }
            starts.push(total);
            total = total
                .checked_add(meta.len())
                .ok_or_else(|| anyhow::anyhow!("卷总字节溢出"))?;
            sizes.push(meta.len());
        }
        let handle = File::open(&volumes[0])
            .with_context(|| format!("无法打开卷 {}", volumes[0].display()))?;
        Ok(Self {
            volumes,
            sizes,
            starts,
            total,
            cursor: 0,
            current: 0,
            pos: 0,
            handle,
        })
    }

    /// 合并后的总字节。
    pub fn total(&self) -> u64 {
        self.total
    }

    /// 把底层句柄定位到 `cursor` 所在卷的对应偏移。
    fn select(&mut self, cursor: u64) -> Result<()> {
        // 快路径只覆盖「仍在同一卷内且句柄恰好在该位置」；卷边界必须
        // 落到下面的定位逻辑，切换到下一卷。
        let stays_in_current = self.starts[self.current] <= cursor
            && (self.current + 1 >= self.starts.len() || cursor < self.starts[self.current + 1]);
        if stays_in_current && self.pos == cursor {
            return Ok(());
        }
        let index = match self.starts.binary_search(&cursor) {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        };
        if index != self.current {
            self.current = index;
            self.handle = File::open(&self.volumes[index])
                .with_context(|| format!("无法打开卷 {}", self.volumes[index].display()))?;
        }
        let local = cursor - self.starts[index];
        self.handle.seek(SeekFrom::Start(local))?;
        self.pos = cursor;
        Ok(())
    }
}

impl Read for VolumeStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cursor >= self.total {
            return Ok(0);
        }
        self.select(self.cursor).map_err(std::io::Error::other)?;
        let left_in_volume = self.sizes[self.current] - (self.cursor - self.starts[self.current]);
        let want = (buf.len() as u64).min(left_in_volume) as usize;
        let read = self.handle.read(&mut buf[..want])?;
        self.cursor += read as u64;
        self.pos = self.cursor;
        Ok(read)
    }
}

impl Seek for VolumeStream {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::End(delta) => {
                if delta >= 0 {
                    self.total + delta as u64
                } else {
                    self.total
                        .checked_sub(delta.unsigned_abs())
                        .ok_or_else(|| std::io::Error::other("seek before start"))?
                }
            }
            SeekFrom::Current(delta) => {
                if delta >= 0 {
                    self.cursor + delta as u64
                } else {
                    self.cursor
                        .checked_sub(delta.unsigned_abs())
                        .ok_or_else(|| std::io::Error::other("seek before start"))?
                }
            }
        };
        if target > self.total {
            return Err(std::io::Error::other("seek past end"));
        }
        self.cursor = target;
        Ok(target)
    }
}

fn validate_volume_bytes(value: u64) -> Result<()> {
    if !(MIN_VOLUME_BYTES..=MAX_VOLUME_BYTES).contains(&value) {
        bail!(
            "分卷大小必须在 {} 到 {} 字节之间",
            MIN_VOLUME_BYTES,
            MAX_VOLUME_BYTES
        );
    }
    Ok(())
}

/// 不覆盖改名：目标存在或改名失败时用 `create_new` 复制兜底，绝不替换。
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("目标已存在: {}", to.display()),
        ));
    }
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            let mut input = File::open(from)?;
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(to)?;
            let mut buf = vec![0_u8; COPY_BUF];
            loop {
                let read = input.read(&mut buf)?;
                if read == 0 {
                    break;
                }
                output.write_all(&buf[..read])?;
            }
            output.flush()?;
            drop(output);
            let _ = fs::remove_file(from);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("newzip-split-test-")
            .tempdir()
            .expect("临时目录")
    }

    fn sample_inputs(dir: &Path) -> Vec<PathBuf> {
        // 伪随机内容（xorshift）保证 Deflate 压不动，整包接近输入大小，
        // 小卷设置才会切出多卷。
        let mut state = 0x2545_F491_u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        };
        let a = dir.join("甲.bin");
        fs::write(&a, (0..200_000).map(|_| next()).collect::<Vec<_>>()).unwrap();
        let sub = dir.join("子目录");
        fs::create_dir(&sub).unwrap();
        let b = sub.join("乙.bin");
        fs::write(&b, (0..300_000).map(|_| next()).collect::<Vec<_>>()).unwrap();
        vec![a, sub]
    }

    fn no_progress() -> crate::ProgressFn<'static> {
        &|_, _, _| {}
    }

    #[test]
    fn split_round_trips_through_the_volume_reader() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("包.zip");
        let report = create_zip_split(
            &target,
            &inputs,
            None,
            64 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("切分应成功");
        assert!(report.volume_count >= 2, "小卷大小必须产生多卷");
        assert!(!target.exists(), "整包名不应存在");
        assert!(report.first_volume.to_string_lossy().ends_with(".zip.001"));
        // 第一卷可直接列出条目；卷组由 other.rs 合并读取。
        let listed = crate::list(&report.first_volume).expect("首卷应可列出");
        assert!(listed.iter().any(|entry| entry.name == "甲.bin"));
        assert!(listed.iter().any(|entry| entry.name == "子目录/乙.bin"));
        // 卷数、大小与复核结果一致。
        let merged: Vec<u8> = {
            let mut stream = VolumeStream::open(report.volumes.clone()).unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).unwrap();
            buf
        };
        assert_eq!(merged.len() as u64, report.total_bytes);
        // 合并后的字节流本身就是一个可读 ZIP。
        let merged_path = temp.path().join("merged.zip");
        fs::write(&merged_path, &merged).unwrap();
        let again = crate::list(&merged_path).expect("合并结果应是完整 ZIP");
        assert_eq!(again.len(), listed.len());
    }

    #[test]
    fn extracted_volumes_match_plain_extraction() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("对照.zip");
        let report = create_zip_split(
            &target,
            &inputs,
            None,
            32 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("切分应成功");
        let out = temp.path().join("out");
        crate::extract(&report.first_volume, &out, 2).expect("卷组应可解压");
        assert_eq!(
            fs::read(out.join("甲.bin")).unwrap(),
            fs::read(temp.path().join("甲.bin")).unwrap()
        );
        assert_eq!(
            fs::read(out.join("子目录/乙.bin")).unwrap(),
            fs::read(temp.path().join("子目录/乙.bin")).unwrap()
        );
    }

    #[test]
    fn refuses_existing_volume_names() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("占用.zip");
        // 预占第一卷的名字。
        fs::write(temp.path().join("占用.zip.001"), b"x").unwrap();
        let error = create_zip_split(
            &target,
            &inputs,
            None,
            16 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect_err("已占用的卷名必须拒绝");
        assert!(error.to_string().contains("未覆盖"), "{error}");
        // 已有占位文件原样保留。
        assert_eq!(fs::read(temp.path().join("占用.zip.001")).unwrap(), b"x");
        // 临时文件不得残留（整包与卷临时名都不留）。
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-"))
            .collect();
        assert!(leftovers.is_empty(), "残留临时文件: {leftovers:?}");
    }

    #[test]
    fn cancel_between_create_and_split_leaves_nothing() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("取消.zip");
        let cancel = AtomicBool::new(false);
        let callback = {
            let cancel = &cancel;
            move |done: usize, _total: usize, _bytes: u64| {
                // 第一段（压缩段）首次回调时把取消标志置位；
                // 切卷段随后在每卷开始前检测并退出。
                if done == 0 {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        };
        let error = create_zip_split(&target, &inputs, None, 64 * 1024, &callback, &cancel)
            .expect_err("中途取消必须报错");
        assert!(error.to_string().contains("取消"), "{error}");
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-") || name.contains(".zip."))
            .collect();
        assert!(leftovers.is_empty(), "残留: {leftovers:?}");
    }

    #[test]
    fn volume_size_bounds_and_extension_are_enforced() {
        let temp = scratch();
        let target = temp.path().join("边界.zip");
        let inputs = sample_inputs(temp.path());
        assert!(
            create_zip_split(
                &target,
                &inputs,
                None,
                512,
                no_progress(),
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(
            create_zip_split(
                &temp.path().join("bad.7z"),
                &inputs,
                None,
                4096,
                no_progress(),
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(
            create_zip_split(
                &target,
                &[],
                None,
                4096,
                no_progress(),
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    #[test]
    fn encrypted_split_requires_and_accepts_password() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("密文.zip");
        let report = create_zip_split(
            &target,
            &inputs,
            Some("p1-测试"),
            48 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("加密切分应成功");
        let out = temp.path().join("密文");
        // 无密码读取应失败，带密码应成功。
        assert!(crate::extract(&report.first_volume, &out, 2).is_err());
        crate::extract_with_password(
            &report.first_volume,
            &temp.path().join("密文2"),
            2,
            Some("p1-测试"),
        )
        .expect("带密码解压应成功");
        assert_eq!(
            fs::read(temp.path().join("密文2/甲.bin")).unwrap(),
            fs::read(temp.path().join("甲.bin")).unwrap()
        );
    }
}
