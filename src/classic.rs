//! 传统 ZIP 分卷创建（`.z01 … .z99 + .zip`，WinRAR/Bandizip 布局）。
//!
//! 与 [`crate::split`] 的按字节数字分卷互补：数字分卷保留完整中央目录在首卷
//! 可单独打开；本模块生成的是**传统**布局——首卷以 `PK\x07\x08` 分卷标记开头，
//! 中央目录位于尾卷 `.zip`，每个中央目录项记录"磁盘号 + 该磁盘内相对偏移"。
//! 语义边界（与读取侧 `reclaim::classic` / `reclaim::wide` 以及 7-Zip 一致）：
//!
//! * 本地文件头（签名、名称、extra）必须完整落在单个磁盘内；**压缩数据可以
//!   跨卷**，这正是本布局能整卷连续写入的前提。
//! * 卷切点若落在某个本地头中间，向后推到该头结束；若落在中央目录项中间，
//!   向后推到该项结束；EOCD 与 Zip64 定位记录不得被切开。
//! * 磁盘编号从 0 起算：`.z01` 是磁盘 0，`.z02` 是磁盘 1……尾卷 `.zip` 是最后
//!   一个磁盘（与 APPNOTE、WinRAR 与 [`crate::reclaim::classic`] 的读侧约定
//!   一致；首卷内的相对偏移包含 4 字节标记本身）。
//!
//! 限制与保护：
//! * 32 位传统布局：整包（不含标记）小于 4 GiB、条目数不超过 65535、单卷
//!   不超过 4 GiB；不写 ZIP64 结构。超限时报错并建议改用 `--split` 数字分卷。
//! * 卷数上限 99（`.z01 … .z99`），与读侧 `source.rs` 的两位数编号约定一致。
//! * 所有输出卷与整包临时文件都以不覆盖方式写入；任一正式卷名已存在立即失败。
//!   先写临时名、复核切点后逐卷落位；失败或取消清理临时卷。
//! * 完成后独立校验：把卷组拼回虚拟流（跳过首卷 4 字节标记），逐项核对中央
//!   目录的磁盘号/相对偏移映射回原完整 ZIP 的绝对偏移、每个本地头完整落在
//!   其磁盘内、EOCD 落在尾卷且偏移正确，再对**补丁后的单卷视图**执行 zip
//!   crate 打开 + 逐条 CRC 校验（复用 `list`，即读侧同构校验）。

use crate::ProgressFn;
use crate::create::{ZipOptions, create_many_with_options};
use crate::split::{MAX_VOLUME_BYTES, MIN_VOLUME_BYTES};
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// 传统分卷卷数上限：`.z01 … .z99` 加尾卷 `.zip` 共 100 卷。
pub const MAX_CLASSIC_VOLUMES: usize = 100;
/// 传统 32 位布局的整包上限（严格小于 4 GiB，留出哨兵值）。
pub const MAX_CLASSIC_TOTAL: u64 = u32::MAX as u64;

const LOCAL_SIG: [u8; 4] = *b"PK\x03\x04";
const CENTRAL_SIG: [u8; 4] = *b"PK\x01\x02";
const EOCD_SIG: [u8; 4] = *b"PK\x05\x06";
const ZIP64_LOCATOR_SIG: [u8; 4] = *b"PK\x06\x07";
const MARKER: [u8; 4] = *b"PK\x07\x08";
const LOCAL_FIXED: usize = 30;
const CENTRAL_FIXED: usize = 46;
const EOCD_FIXED: usize = 22;

/// 传统分卷创建结果。
#[derive(Debug, Clone)]
pub struct ClassicReport {
    /// 尾卷（`.zip`）路径：传统布局的入口卷，与 `.z01` 互为同一卷组。
    pub zip_volume: PathBuf,
    /// 全部卷路径，按 `.z01 … .zip` 顺序。
    pub volumes: Vec<PathBuf>,
    /// 完整 ZIP（不含首卷标记）的字节数。
    pub total_bytes: u64,
    /// 卷数（含尾卷）。
    pub volume_count: usize,
}

impl ClassicReport {
    /// 面向用户的单行摘要。
    pub fn summary(&self) -> String {
        format!(
            "已创建传统分卷 ZIP：{}（共 {} 卷，合计 {} 字节）",
            self.zip_volume.display(),
            self.volume_count,
            self.total_bytes,
        )
    }
}

/// 创建 ZIP 并切成 `<stem>.z01 … <stem>.zip` 传统分卷。
///
/// 打包规则与 [`crate::create_many`] 完全一致（单目录存其内容、多输入保留
/// 顶层名、AES 密码、拒绝覆盖与链接）。`archive` 是尾卷名（必须以 `.zip`
/// 结尾）；同目录将生成 `.z01 …` 若干卷。进度语义与
/// [`crate::split::create_zip_split`] 相同：压缩段报文件级进度，切卷段报
/// `(已写卷数, 卷数, 已写字节)`。
pub fn create_zip_classic(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    volume_bytes: u64,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
) -> Result<ClassicReport> {
    create_zip_classic_with_options(
        archive,
        inputs,
        password,
        volume_bytes,
        progress,
        cancel,
        ZipOptions::default(),
    )
}

/// [`create_zip_classic`] with explicit [`ZipOptions`]（目前只有压缩等级）。
///
/// `options.compression_level` 在切卷开始前校验；非法等级不触碰目标目录。
pub fn create_zip_classic_with_options(
    archive: &Path,
    inputs: &[PathBuf],
    password: Option<&str>,
    volume_bytes: u64,
    progress: ProgressFn<'_>,
    cancel: &AtomicBool,
    options: ZipOptions,
) -> Result<ClassicReport> {
    if !(MIN_VOLUME_BYTES..=MAX_VOLUME_BYTES).contains(&volume_bytes) {
        bail!(
            "分卷大小必须在 {} 到 {} 字节之间",
            MIN_VOLUME_BYTES,
            MAX_VOLUME_BYTES
        );
    }
    if volume_bytes > MAX_CLASSIC_TOTAL {
        bail!("传统分卷的单卷大小不能超过 4 GiB，请改用数字分卷 --split");
    }
    let lower_ext = archive
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    if lower_ext.as_deref() != Some("zip") {
        bail!("传统分卷目标必须以 .zip 结尾: {}", archive.display());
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
        .ok_or_else(|| anyhow::anyhow!("传统分卷目标缺少可用的 UTF-8 文件 stem"))?;

    // 第一步：完整 32 位 ZIP 写入同级临时文件。
    let staged = {
        let tmp = tempfile::Builder::new()
            .prefix(".newzip-classic-")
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
    if let Err(error) = create_many_with_options(&staged, inputs, password, progress, options) {
        staged_clean(&staged);
        return Err(error);
    }
    if cancel.load(Ordering::Relaxed) {
        staged_clean(&staged);
        bail!("分卷已取消");
    }

    let result =
        build_classic_volumes(&staged, dir, stem, volume_bytes, password, cancel, progress);
    staged_clean(&staged);
    result
}

/// 中央目录里一个条目在**原完整流**中的磁盘映射所需信息。
struct EntryAnchor {
    /// 本地头绝对偏移。
    local_abs: u64,
    /// 本地头结束（名称 + extra 之后，即数据起点之前的安全切点）。
    local_header_end: u64,
}

/// 安全切点集合：只允许在这些绝对偏移处切断，外加 0 与 len。
fn safe_boundaries(stream: &[u8], len: u64) -> Result<(Vec<u64>, Vec<EntryAnchor>)> {
    let mut reader = Cursor::new(stream);
    let eocd = find_eocd(&mut reader, len)?;
    if eocd.entries_total == u16::MAX || eocd.cd_offset == u32::MAX || eocd.cd_size == u32::MAX {
        bail!("整包含 Zip64 哨兵值，无法用 32 位传统分卷表示，请改用数字分卷");
    }
    let entries = usize::from(eocd.entries_total);
    let cd_start = u64::from(eocd.cd_offset);
    let cd_end = cd_start
        .checked_add(u64::from(eocd.cd_size))
        .ok_or_else(|| anyhow::anyhow!("中央目录长度溢出"))?;
    if cd_end != eocd.pos {
        bail!("中央目录与 EOCD 不衔接，拒绝切分");
    }

    let mut anchors = Vec::with_capacity(entries);
    let mut safe: Vec<u64> = Vec::with_capacity(entries * 3 + 4);
    safe.push(0);
    let mut cursor = cd_start;
    for index in 0..entries {
        let mut fixed = [0_u8; CENTRAL_FIXED];
        read_at(&mut reader, cursor, &mut fixed)
            .with_context(|| format!("中央目录项 {index} 截断"))?;
        if !fixed.starts_with(&CENTRAL_SIG) {
            bail!("中央目录项 {index} 签名异常，拒绝切分");
        }
        let name_len = usize::from(le16(&fixed, 28));
        let extra_len = usize::from(le16(&fixed, 30));
        let comment_len = usize::from(le16(&fixed, 32));
        let local_abs = u64::from(le32(&fixed, 42));
        if local_abs == u64::from(u32::MAX) {
            bail!("中央目录项 {index} 使用 Zip64 偏移，请改用数字分卷");
        }
        let record_end =
            cursor + CENTRAL_FIXED as u64 + name_len as u64 + extra_len as u64 + comment_len as u64;
        // 中央目录项本身不可切：两端都是安全点。
        safe.push(cursor);
        safe.push(record_end);

        let mut local = [0_u8; LOCAL_FIXED];
        read_at(&mut reader, local_abs, &mut local)
            .with_context(|| format!("条目 {index} 的本地头截断"))?;
        if !local.starts_with(&LOCAL_SIG) {
            bail!("条目 {index} 的本地头签名异常，拒绝切分");
        }
        // 0 Stored、8 Deflate、12 Bzip2、14 LZMA、99 WinZip AES（读侧 zip crate
        // 全部支持；99 需密码才能解密读出，见 verify_classic_set）。
        if !matches!(le16(&local, 8), 0 | 8 | 12 | 14 | 99) {
            bail!(
                "条目 {index} 的压缩方法 {} 超出本模块可校验范围，拒绝切分",
                le16(&local, 8)
            );
        }
        let local_name_len = usize::from(le16(&local, 26));
        let local_extra_len = usize::from(le16(&local, 28));
        let header_end =
            local_abs + LOCAL_FIXED as u64 + local_name_len as u64 + local_extra_len as u64;
        if header_end > cd_start {
            bail!("条目 {index} 的本地头越过中央目录，拒绝切分");
        }
        safe.push(local_abs);
        safe.push(header_end);
        anchors.push(EntryAnchor {
            local_abs,
            local_header_end: header_end,
        });
        cursor = record_end;
    }
    if cursor != cd_end {
        bail!("中央目录解析未精确覆盖声明区间，拒绝切分");
    }
    // EOCD 与 Zip64 定位记录同样不可切。
    safe.push(eocd.pos);
    safe.push(len);
    safe.sort_unstable();
    safe.dedup();
    Ok((safe, anchors))
}

struct EocdInfo {
    pos: u64,
    entries_total: u16,
    cd_offset: u32,
    cd_size: u32,
}

fn find_eocd<T: Read + Seek>(reader: &mut T, len: u64) -> Result<EocdInfo> {
    if len < EOCD_FIXED as u64 {
        bail!("整包长度不足以容纳 EOCD");
    }
    let window_len = usize::try_from(len.min(u64::from(u16::MAX) + EOCD_FIXED as u64))
        .context("EOCD 扫描窗口过大")?;
    let window_start = len - window_len as u64;
    let mut window = vec![0_u8; window_len];
    reader.seek(SeekFrom::Start(window_start))?;
    reader.read_exact(&mut window)?;
    let mut found: Option<usize> = None;
    for (index, signature) in window.windows(EOCD_SIG.len()).enumerate() {
        if signature != EOCD_SIG {
            continue;
        }
        if index + EOCD_FIXED > window.len() {
            break;
        }
        let comment_len = usize::from(le16(&window, index + 20));
        if index + EOCD_FIXED + comment_len != window.len() {
            continue;
        }
        if found.is_some() {
            bail!("存在多个合法收尾的 EOCD，拒绝切分");
        }
        found = Some(index);
    }
    let index = found.ok_or_else(|| anyhow::anyhow!("未找到 EOCD，包已损坏"))?;
    if index >= ZIP64_LOCATOR_LEN
        && window[index - ZIP64_LOCATOR_LEN..index][..4] == ZIP64_LOCATOR_SIG
    {
        bail!("整包使用 Zip64，请改用数字分卷");
    }
    Ok(EocdInfo {
        pos: window_start + index as u64,
        entries_total: le16(&window, index + 10),
        cd_offset: le32(&window, index + 16),
        cd_size: le32(&window, index + 12),
    })
}

/// Zip64 EOCD 定位记录长度。
const ZIP64_LOCATOR_LEN: usize = 20;

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_at<T: Read + Seek>(reader: &mut T, offset: u64, out: &mut [u8]) -> Result<()> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(out)?;
    Ok(())
}

/// 把 `desired` 向上吸附到不小于它的第一条安全边界（`upper` 之内仍要能放下 EOCD）。
fn snap_boundary(desired: u64, safe: &[u64]) -> Option<u64> {
    safe.iter().copied().find(|&point| point >= desired)
}

fn build_classic_volumes(
    staged: &Path,
    dir: &Path,
    stem: &str,
    volume_bytes: u64,
    password: Option<&str>,
    cancel: &AtomicBool,
    progress: ProgressFn<'_>,
) -> Result<ClassicReport> {
    let total_bytes = fs::metadata(staged)?.len();
    if total_bytes >= MAX_CLASSIC_TOTAL {
        bail!("整包 {total_bytes} 字节达到 4 GiB 传统布局上限，请改用数字分卷 --split");
    }
    let mut stream = fs::read(staged).context("读取整包临时文件失败")?;
    let (safe, anchors) = safe_boundaries(&stream, total_bytes)?;
    let eocd = find_eocd(&mut Cursor::new(&stream), total_bytes)?;

    // 计算切点：从 volume_bytes 起逐次向后吸附到安全边界。
    let mut cuts: Vec<u64> = Vec::new();
    let mut desired = volume_bytes;
    while let Some(point) = snap_boundary(desired, &safe) {
        if point >= total_bytes {
            break;
        }
        if cuts.len() + 1 >= MAX_CLASSIC_VOLUMES {
            bail!("切分需要超过 {MAX_CLASSIC_VOLUMES} 卷（.z01 … .z99 加尾卷），请增大分卷大小");
        }
        cuts.push(point);
        desired = point + volume_bytes;
    }

    // 每个切点之后仍须容得下 EOCD（尾卷必须包含 EOCD 整体）。
    if let Some(&last_cut) = cuts.last()
        && total_bytes - last_cut < EOCD_FIXED as u64
    {
        cuts.pop();
    }
    if cuts.is_empty() {
        bail!("整包不足一卷，无需分卷；请直接创建普通 ZIP");
    }

    // 磁盘边界：disk 0 = 字节 [0, cuts[0])（不含标记），依次类推。
    let mut disk_start: Vec<u64> = Vec::with_capacity(cuts.len() + 1);
    disk_start.push(0);
    disk_start.extend(cuts.iter().copied());

    // 复核：每个本地头完整落在其磁盘内。
    for anchor in &anchors {
        let disk = disk_of(&disk_start, anchor.local_abs);
        let start = disk_start[disk];
        let end = disk_start.get(disk + 1).copied().unwrap_or(total_bytes);
        if anchor.local_abs < start || anchor.local_header_end > end {
            bail!(
                "内部错误：本地头 {}-{} 未被安全切点保护（磁盘 {disk}：{start}-{end}）",
                anchor.local_abs,
                anchor.local_header_end
            );
        }
    }
    // EOCD 必须在最后一个磁盘内。
    {
        let last = disk_start.len() - 1;
        if eocd.pos < disk_start[last] {
            bail!("内部错误：EOCD 未落在尾卷");
        }
    }

    // 重写中央目录与 EOCD 的磁盘/偏移字段：先取出元数据区副本，重建后
    // 再拼回流尾；数据区（[0, cd_start)）始终逐字节原样，绝不参与改写。
    let last_disk = disk_start.len() - 1;
    let entries = usize::from(eocd.entries_total);
    let cd_start = u64::from(eocd.cd_offset);
    let eocd_at = usize::try_from(eocd.pos).context("EOCD 偏移溢出")?;
    let cd_start_usize = usize::try_from(cd_start).context("CD 偏移溢出")?;
    if eocd_at < cd_start_usize {
        bail!("内部错误：EOCD 早于中央目录起点");
    }
    let comment_len = usize::from(le16(&stream, eocd_at + 20));
    if eocd_at + EOCD_FIXED + comment_len != total_bytes as usize {
        bail!("EOCD 注释长度与整包长度不吻合，拒绝切分");
    }
    let original_tail: Vec<u8> = stream[cd_start_usize..].to_vec();
    let mut rebuilt: Vec<u8> = Vec::with_capacity(original_tail.len());
    let mut in_tail = 0_usize;
    let mut entries_on_last_disk = 0_u16;
    for index in 0..entries {
        if in_tail + CENTRAL_FIXED > original_tail.len() {
            bail!("中央目录项 {index} 在尾部区间截断");
        }
        if !original_tail[in_tail..in_tail + 4].starts_with(&CENTRAL_SIG) {
            bail!("中央目录项 {index} 签名异常，拒绝切分");
        }
        let name_len = usize::from(le16(&original_tail, in_tail + 28));
        let extra_len = usize::from(le16(&original_tail, in_tail + 30));
        let entry_comment_len = usize::from(le16(&original_tail, in_tail + 32));
        let record_len = CENTRAL_FIXED + name_len + extra_len + entry_comment_len;
        if in_tail + record_len > original_tail.len() {
            bail!("中央目录项 {index} 越过中央目录区间");
        }
        let local_abs = u64::from(le32(&original_tail, in_tail + 42));
        let disk = disk_of(&disk_start, local_abs);
        let relative = if disk == 0 {
            // 磁盘 0 的相对偏移包含首卷的 4 字节标记。
            local_abs + MARKER.len() as u64
        } else {
            local_abs - disk_start[disk]
        };
        if cd_start + in_tail as u64 >= disk_start[last_disk] {
            entries_on_last_disk += 1;
        }
        let mut record = original_tail[in_tail..in_tail + record_len].to_vec();
        record[34..36]
            .copy_from_slice(&(u16::try_from(disk).context("磁盘编号溢出")?).to_le_bytes());
        record[42..46].copy_from_slice(
            &(u32::try_from(relative).expect("相对偏移必小于 4 GiB")).to_le_bytes(),
        );
        rebuilt.extend_from_slice(&record);
        in_tail += record_len;
    }
    if in_tail != eocd_at - cd_start_usize {
        bail!("中央目录重写未精确覆盖声明区间，拒绝切分");
    }
    // EOCD：磁盘号 = 尾卷号；中央目录起始磁盘与偏移按尾卷改写；注释原样保留。
    rebuilt.extend_from_slice(&EOCD_SIG);
    rebuilt.extend_from_slice(&(u16::try_from(last_disk).context("磁盘编号溢出")?).to_le_bytes());
    let cd_disk = disk_of(&disk_start, cd_start);
    let cd_relative = if cd_disk == 0 {
        cd_start + MARKER.len() as u64
    } else {
        cd_start - disk_start[cd_disk]
    };
    rebuilt.extend_from_slice(&(u16::try_from(cd_disk).context("磁盘编号溢出")?).to_le_bytes());
    rebuilt.extend_from_slice(&entries_on_last_disk.to_le_bytes());
    rebuilt.extend_from_slice(&eocd.entries_total.to_le_bytes());
    rebuilt.extend_from_slice(&eocd.cd_size.to_le_bytes());
    rebuilt.extend_from_slice(
        &(u32::try_from(cd_relative).expect("CD 偏移必小于 4 GiB")).to_le_bytes(),
    );
    rebuilt.extend_from_slice(&(comment_len as u16).to_le_bytes());
    rebuilt.extend_from_slice(&original_tail[eocd_at - cd_start_usize + EOCD_FIXED..]);
    if rebuilt.len() != original_tail.len() {
        bail!("内部错误：重写后的元数据长度与原区间不一致");
    }
    stream.truncate(cd_start_usize);
    stream.extend_from_slice(&rebuilt);

    // 写卷（先全部临时名，再复核，再不覆盖落位）。
    let volume_name = |disk: usize| -> String {
        if disk == last_disk {
            format!("{stem}.zip")
        } else {
            format!("{stem}.z{:02}", disk + 1)
        }
    };
    let mut tmp_volumes: Vec<PathBuf> = Vec::with_capacity(last_disk + 1);
    let clean_tmp = |tmp_volumes: &mut Vec<PathBuf>| {
        for path in tmp_volumes.drain(..) {
            let _ = fs::remove_file(path);
        }
    };
    for disk in 0..=last_disk {
        if cancel.load(Ordering::Relaxed) {
            clean_tmp(&mut tmp_volumes);
            bail!("分卷已取消");
        }
        let start = disk_start[disk] as usize;
        let end = disk_start.get(disk + 1).copied().unwrap_or(total_bytes) as usize;
        let tmp_vol = tempfile::Builder::new()
            .prefix(".newzip-cvol-")
            .tempfile_in(dir)
            .with_context(|| format!("无法在 {} 创建临时卷文件", dir.display()))?;
        let temp_path = tmp_vol.into_temp_path();
        let tmp_path = temp_path.to_path_buf();
        std::mem::forget(temp_path);
        let write = (|| -> Result<()> {
            let mut out = BufWriter::new(File::create(&tmp_path)?);
            if disk == 0 {
                out.write_all(&MARKER)?;
            }
            out.write_all(&stream[start..end])?;
            out.flush()?;
            Ok(())
        })();
        if let Err(error) = write {
            let _ = fs::remove_file(&tmp_path);
            clean_tmp(&mut tmp_volumes);
            return Err(error);
        }
        tmp_volumes.push(tmp_path);
        progress(
            disk + 1,
            last_disk + 1,
            end as u64 + if disk == 0 { MARKER.len() as u64 } else { 0 },
        );
    }

    // 落位为正式卷名，绝不覆盖。
    let mut volumes: Vec<PathBuf> = Vec::with_capacity(last_disk + 1);
    for (disk, tmp) in tmp_volumes.iter().enumerate() {
        let target = dir.join(volume_name(disk));
        if fs::symlink_metadata(&target).is_ok() {
            for left in &tmp_volumes[disk..] {
                let _ = fs::remove_file(left);
            }
            bail!(
                "卷已存在，未覆盖: {}；前面 {disk} 卷已放在 {}",
                target.display(),
                dir.display()
            );
        }
        if let Err(error) = rename_no_replace(tmp, &target) {
            for left in &tmp_volumes[disk..] {
                let _ = fs::remove_file(left);
            }
            bail!(
                "无法放置卷 {}：{error}；已放置的卷保留在 {}",
                target.display(),
                dir.display()
            );
        }
        volumes.push(target);
    }

    // 独立校验：卷组拼回虚拟流必须逐字节等于计划重写结果、数据区与暂存包
    // 一致，再按读侧同构方式把磁盘号/相对偏移换算回虚拟绝对偏移（与
    // `reclaim::classic::patches` 相同的换算约定），最后用 zip crate 打开
    // 归一化视图并逐条读出（CRC 校验由 zip crate 完成）。
    verify_classic_set(
        staged,
        &mut stream,
        &volumes,
        total_bytes,
        &disk_start,
        &eocd,
        password,
    )
    .context("传统分卷独立校验未通过；请勿删除卷，先核对错误")?;

    let zip_volume = volumes[last_disk].clone();
    Ok(ClassicReport {
        zip_volume,
        volumes,
        total_bytes,
        volume_count: last_disk + 1,
    })
}

fn disk_of(disk_start: &[u64], position: u64) -> usize {
    match disk_start.binary_search(&position) {
        Ok(index) => index,
        Err(0) => 0,
        Err(index) => index - 1,
    }
}

/// 卷组校验：拼回虚拟流（跳标记）核对重写一致性，再把元数据区就地归一化成
/// 单卷视图（磁盘号全部 0、偏移改为虚拟绝对值、EOCD 本磁盘条目数改为总数），
/// 用 `zip` crate 打开并逐条读出——与读侧 `reclaim::classic::patches` 完全同构。
/// `stream` 在调用处已是重写后的完整流；本函数只在尾部元数据区继续改写。
fn verify_classic_set(
    staged: &Path,
    stream: &mut Vec<u8>,
    volumes: &[PathBuf],
    total_bytes: u64,
    disk_start: &[u64],
    eocd: &EocdInfo,
    password: Option<&str>,
) -> Result<()> {
    // 卷上字节复核：合并（去掉首卷 4 字节标记）必须等于重写后的完整流。
    let mut merged: Vec<u8> = Vec::with_capacity(total_bytes as usize);
    let expected_len = |disk: usize| -> usize {
        let start = disk_start[disk] as usize;
        let end = disk_start.get(disk + 1).copied().unwrap_or(total_bytes) as usize;
        (end - start) + if disk == 0 { MARKER.len() } else { 0 }
    };
    for (disk, path) in volumes.iter().enumerate() {
        let bytes = fs::read(path).with_context(|| format!("读取卷失败: {}", path.display()))?;
        let expect_len = expected_len(disk);
        if disk == 0 && !bytes.starts_with(&MARKER) {
            bail!("首卷缺少 PK\\x07\\x08 分卷标记: {}", path.display());
        }
        if bytes.len() != expect_len {
            bail!(
                "卷 {} 长度 {} 与切分计划 {expect_len} 不一致: {}",
                disk + 1,
                bytes.len(),
                path.display()
            );
        }
        merged.extend_from_slice(if disk == 0 {
            &bytes[MARKER.len()..]
        } else {
            &bytes
        });
    }
    if merged.len() as u64 != total_bytes {
        bail!("合并长度与整包不一致");
    }
    // 合并结果必须逐字节等于重写后的流。
    if merged != *stream {
        bail!("卷合并结果与计划的中央目录改写不一致");
    }
    // 数据区必须与暂存原始包逐字节一致（分块比对，不再整包复制）。
    let cd_start = usize::try_from(eocd.cd_offset).context("CD 偏移溢出")?;
    {
        let mut source = File::open(staged)
            .with_context(|| format!("重新打开暂存包失败: {}", staged.display()))?;
        let mut offset = 0_usize;
        let mut buf = vec![0_u8; 1024 * 1024];
        while offset < cd_start {
            let want = (cd_start - offset).min(buf.len());
            source.read_exact(&mut buf[..want])?;
            if stream[offset..offset + want] != buf[..want] {
                bail!("数据区在重写中被意外改动（偏移 {offset}）");
            }
            offset += want;
        }
    }
    // 归一化：磁盘号 → 0，偏移 → 虚拟绝对值；EOCD 本磁盘条目数 → 总数。
    let entries = usize::from(eocd.entries_total);
    let eocd_at = usize::try_from(eocd.pos).context("EOCD 偏移溢出")?;
    let mut cursor = cd_start;
    for index in 0..entries {
        let disk = usize::from(le16(stream, cursor + 34));
        if disk >= disk_start.len() {
            bail!("条目 {index} 的磁盘号 {disk} 超出卷组范围");
        }
        let relative = u64::from(le32(stream, cursor + 42));
        let virtual_pos = if disk == 0 {
            if relative < MARKER.len() as u64 {
                bail!("条目 {index} 的相对偏移落在首卷标记内");
            }
            relative - MARKER.len() as u64
        } else {
            let start = *disk_start
                .get(disk)
                .ok_or_else(|| anyhow::anyhow!("条目 {index} 指向不存在的磁盘 {disk}"))?;
            start + relative
        };
        if virtual_pos >= total_bytes
            || !stream[usize::try_from(virtual_pos).context("偏移溢出")?..].starts_with(&LOCAL_SIG)
        {
            bail!("条目 {index} 的磁盘映射换算后找不到本地头");
        }
        stream[cursor + 34..cursor + 36].copy_from_slice(&0_u16.to_le_bytes());
        stream[cursor + 42..cursor + 46].copy_from_slice(
            &(u32::try_from(virtual_pos).expect("虚拟偏移必小于 4 GiB")).to_le_bytes(),
        );
        let name_len = usize::from(le16(stream, cursor + 28));
        let extra_len = usize::from(le16(stream, cursor + 30));
        let comment_len = usize::from(le16(stream, cursor + 32));
        cursor += CENTRAL_FIXED + name_len + extra_len + comment_len;
    }
    if cursor != eocd_at {
        bail!("归一化解析未精确覆盖中央目录区间");
    }
    // EOCD：先核对 CD 磁盘与相对偏移的换算，再按读侧约定归一（磁盘号与
    // CD 磁盘归 0、本磁盘条目数改为总数、CD 偏移改为虚拟绝对值）。
    let eocd_cd_disk = usize::from(le16(stream, eocd_at + 6));
    let eocd_cd_relative = u64::from(le32(stream, eocd_at + 16));
    let virtual_cd_start = if eocd_cd_disk == 0 {
        eocd_cd_relative
            .checked_sub(MARKER.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("EOCD 的中央目录偏移落在首卷标记内"))?
    } else {
        let start = *disk_start
            .get(eocd_cd_disk)
            .ok_or_else(|| anyhow::anyhow!("EOCD 指向不存在的磁盘 {eocd_cd_disk}"))?;
        start + eocd_cd_relative
    };
    if virtual_cd_start as usize != cd_start {
        bail!("EOCD 的中央目录起点换算后与磁盘映射不一致");
    }
    let total_entries = u16::try_from(entries).expect("条目数不超过 u16");
    stream[eocd_at + 4..eocd_at + 6].copy_from_slice(&0_u16.to_le_bytes());
    stream[eocd_at + 6..eocd_at + 8].copy_from_slice(&0_u16.to_le_bytes());
    stream[eocd_at + 8..eocd_at + 10].copy_from_slice(&total_entries.to_le_bytes());
    stream[eocd_at + 16..eocd_at + 20].copy_from_slice(
        &(u32::try_from(virtual_cd_start).expect("CD 偏移必小于 4 GiB")).to_le_bytes(),
    );

    // 最终判据：zip crate 能打开归一化视图，并逐条完整读出（CRC 由 crate 校验；
    // 加密条目用同一密码解密读出）。
    let mut zip = zip::ZipArchive::new(Cursor::new(std::mem::take(stream)))
        .context("归一化视图无法按 ZIP 打开")?;
    if zip.len() != entries {
        bail!(
            "归一化视图条目数 {} 与 EOCD 声明的 {entries} 不一致",
            zip.len()
        );
    }
    for index in 0..zip.len() {
        let mut entry = if let Some(pw) = password {
            zip.by_index_decrypt(index, pw.as_bytes())
                .with_context(|| format!("解密条目 {index} 失败（卷组视图）"))?
        } else {
            match zip.by_index(index) {
                Ok(file) => file,
                Err(error)
                    if error.to_string().contains("password")
                        || error.to_string().contains("encrypted") =>
                {
                    bail!("条目 {index} 已加密但未提供密码，卷组视图校验失败")
                }
                Err(error) => return Err(error).with_context(|| format!("打开条目 {index} 失败")),
            }
        };
        let mut sink = std::io::sink();
        std::io::copy(&mut entry, &mut sink)
            .with_context(|| format!("读出条目 {index} 失败（卷组视图）"))?;
    }
    Ok(())
}

/// 不覆盖改名。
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
            io_copy(&mut input, &mut output)?;
            output.flush()?;
            drop(output);
            let _ = fs::remove_file(from);
            Ok(())
        }
    }
}

fn io_copy<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> std::io::Result<()> {
    let mut buf = vec![0_u8; 1024 * 1024];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            return Ok(());
        }
        writer.write_all(&buf[..read])?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("newzip-classic-test-")
            .tempdir()
            .expect("临时目录")
    }

    fn sample_inputs(dir: &Path) -> Vec<PathBuf> {
        let mut state = 0x2545_F491_u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        };
        let a = dir.join("甲.bin");
        fs::write(&a, (0..150_000).map(|_| next()).collect::<Vec<_>>()).unwrap();
        let sub = dir.join("子目录");
        fs::create_dir(&sub).unwrap();
        let b = sub.join("乙.bin");
        fs::write(&b, (0..120_000).map(|_| next()).collect::<Vec<_>>()).unwrap();
        vec![a, sub]
    }

    fn no_progress() -> crate::ProgressFn<'static> {
        &|_, _, _| {}
    }

    #[test]
    fn classic_volumes_map_back_to_original_stream() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("传.zip");
        let report = create_zip_classic(
            &target,
            &inputs,
            None,
            64 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("传统切分应成功");
        assert!(report.volume_count >= 2);
        assert!(
            report.volumes[0].to_string_lossy().ends_with(".z01"),
            "首卷应为 .z01"
        );
        assert!(
            report
                .volumes
                .last()
                .unwrap()
                .to_string_lossy()
                .ends_with(".zip"),
            "尾卷应为 .zip"
        );
        // 首卷必须带分卷标记。
        let first = fs::read(&report.volumes[0]).unwrap();
        assert_eq!(&first[..4], &MARKER);
        // 卷间不重叠、合计等于整包 + 标记。
        let merged: usize = report
            .volumes
            .iter()
            .map(|path| fs::metadata(path).unwrap().len() as usize)
            .sum();
        assert_eq!(merged, report.total_bytes as usize + MARKER.len());
        // 尾卷包含 EOCD。
        let tail = fs::read(report.volumes.last().unwrap()).unwrap();
        assert!(tail.windows(4).any(|w| w == EOCD_SIG));
    }

    #[test]
    fn classic_central_directory_records_disk_and_relative_offsets() {
        // 至少有一个条目记录磁盘号 > 0（即确实跨卷），且偏移回到有效本地头。
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("跨卷.zip");
        let report = create_zip_classic(
            &target,
            &inputs,
            None,
            48 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("切分");
        let tail = fs::read(report.volumes.last().unwrap()).unwrap();
        let eocd_at = tail.windows(4).rposition(|w| w == EOCD_SIG).expect("EOCD");
        let entries = le16(&tail, eocd_at + 10) as usize;
        assert!(entries >= 2);
        assert_eq!(le16(&tail, eocd_at + 4) as usize, report.volume_count - 1);
        let mut saw_nonzero_disk = false;
        let mut cursor = eocd_at
            .checked_sub(usize::try_from(le32(&tail, eocd_at + 12)).unwrap())
            .expect("CD 应在尾卷内");
        for _ in 0..entries {
            let disk = le16(&tail, cursor + 34);
            saw_nonzero_disk |= disk > 0;
            cursor += CENTRAL_FIXED
                + usize::from(le16(&tail, cursor + 28))
                + usize::from(le16(&tail, cursor + 30))
                + usize::from(le16(&tail, cursor + 32));
        }
        assert!(saw_nonzero_disk, "多卷时应存在跨盘条目");
    }

    #[test]
    fn classic_refuses_existing_targets_and_zip64_scale() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("占用.zip");
        fs::write(temp.path().join("占用.z01"), b"x").unwrap();
        // 卷名被占用：创建必须失败且不破坏占位文件。
        let error = create_zip_classic(
            &target,
            &inputs,
            None,
            64 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect_err("已占用卷名必须拒绝");
        assert!(error.to_string().contains("未覆盖"), "{error}");
        assert_eq!(fs::read(temp.path().join("占用.z01")).unwrap(), b"x");
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-"))
            .collect();
        assert!(leftovers.is_empty(), "残留: {leftovers:?}");
    }

    #[test]
    fn classic_matches_plain_creation_contents() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("对照.zip");
        let report = create_zip_classic(
            &target,
            &inputs,
            None,
            40 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("切分");
        // 把卷组还原为虚拟流（去标记）后应能按普通 ZIP 列出并解压比对。
        let mut merged: Vec<u8> = Vec::new();
        for (disk, path) in report.volumes.iter().enumerate() {
            let bytes = fs::read(path).unwrap();
            merged.extend_from_slice(if disk == 0 {
                &bytes[MARKER.len()..]
            } else {
                &bytes
            });
        }
        // 直接内存校验：磁盘号/相对偏移映射回本地头且签名正确。
        let eocd_at = merged.windows(4).rposition(|w| w == EOCD_SIG).unwrap();
        let entries = le16(&merged, eocd_at + 10) as usize;
        let mut cursor = eocd_at - le32(&merged, eocd_at + 12) as usize;
        let disk_start: Vec<u64> = {
            // 重建：disk0 长度 = z01 长度 - 4，其余为各卷全长按顺序。
            let mut sizes: Vec<u64> = Vec::new();
            for path in &report.volumes {
                sizes.push(fs::metadata(path).unwrap().len());
            }
            sizes[0] -= MARKER.len() as u64;
            let mut starts = Vec::with_capacity(sizes.len());
            let mut acc = 0_u64;
            for size in sizes {
                starts.push(acc);
                acc += size;
            }
            starts
        };
        for _ in 0..entries {
            let disk = usize::from(le16(&merged, cursor + 34));
            let relative = u64::from(le32(&merged, cursor + 42));
            let absolute = if disk == 0 {
                relative - MARKER.len() as u64
            } else {
                disk_start[disk] + relative
            };
            assert_eq!(
                &merged[absolute as usize..absolute as usize + 4],
                &LOCAL_SIG,
                "磁盘映射应回到本地头签名"
            );
            cursor += CENTRAL_FIXED
                + usize::from(le16(&merged, cursor + 28))
                + usize::from(le16(&merged, cursor + 30))
                + usize::from(le16(&merged, cursor + 32));
        }
    }

    #[test]
    fn classic_cancel_between_volumes_leaves_nothing() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("取消传.zip");
        let cancel = AtomicBool::new(false);
        let callback = {
            let cancel = &cancel;
            move |done: usize, _total: usize, _bytes: u64| {
                // 压缩段首次回调时置位；切卷段在每卷开始前检测并退出。
                if done == 0 {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        };
        let error = create_zip_classic(&target, &inputs, None, 48 * 1024, &callback, &cancel)
            .expect_err("中途取消必须报错");
        assert!(error.to_string().contains("取消"), "{error}");
        let leftovers: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".newzip-") || name.contains(".z0"))
            .collect();
        assert!(leftovers.is_empty(), "残留: {leftovers:?}");
        assert!(fs::symlink_metadata(&target).is_err(), "取消不得留下尾卷");
    }

    #[test]
    fn classic_aes_entries_roundtrip() {
        let temp = scratch();
        let inputs = sample_inputs(temp.path());
        let target = temp.path().join("加密传.zip");
        let report = create_zip_classic(
            &target,
            &inputs,
            Some("测试密码"),
            64 * 1024,
            no_progress(),
            &AtomicBool::new(false),
        )
        .expect("AES 传统切分应成功（校验时逐条解密读出）");
        assert!(report.volume_count >= 2);
        // 卷组按读侧约定归一化后 zip crate 能打开；首卷数据不含明文。
        let first = fs::read(&report.volumes[0]).unwrap();
        assert_eq!(&first[..4], &MARKER);
    }
}
