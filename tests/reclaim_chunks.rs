#![cfg(all(windows, feature = "gui"))]
//! 分块回收式解压（streaming reclaim）的真实回归测试。
//!
//! 只有显式调用 [`newzip::reclaim::run_streaming_volumes`] 才会启用分块回收：
//! ≥64 MiB 的 Stored 条目按 16 MiB 分块，写进输出根的 `.newzip-part-{entry.index}`
//! 之后立刻把源卷里对应的整块挖空，因此进度回调在文件尚未完成时
//! `done == 0` 但 `released > 0`；旧接口 [`run_volumes`] 既不启用分块，也绝不
//! 接受分块运行留下的清单。
//!
//! 所有样本都在用例自己的临时目录里按小批量流式生成：64 MiB 再多几百字节的
//! 非零伪随机数据（绝不组装成大 `Vec`），外加一个嵌套大文件与一个小文件。
//! 取消、崩溃与篡改只作用于这些自建文件。64 MiB 级用例共用 [`HEAVY`] 闸门，
//! 避免并行时同时占用数份大样本的磁盘与内存。

use newzip::reclaim::{run_streaming_volumes, run_volumes, volume_paths};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

/// 1 MiB。
const MIB: u64 = 1024 * 1024;
/// 分块大小，与实现约定一致：16 MiB。
const CHUNK: u64 = 16 * MIB;
/// 大条目长度：64 MiB 再多几百字节，刚好越过分块回收门槛。
const BIG_LEN: u64 = 64 * MIB + 300;
/// 大条目是第一个写入的条目（样本不写显式目录条目），因此中央目录索引为 0。
const BIG_INDEX: usize = 0;
/// 大条目的分块临时文件名，紧跟在输出根下。
const BIG_PART: &str = ".newzip-part-0";
/// 嵌套的大文件输出名。
const BIG_NAME: &str = "deep/nested/large.bin";
/// 小文件的输出名。
const SMALL_NAME: &str = "notes.txt";
/// Deflate 小条目的输出名。
const README_NAME: &str = "readme.txt";
/// 小条目长度（远低于门槛，绝不触发分块回收）。
const SMALL_LEN: usize = 300 * 1024;
/// 大、小条目与 Deflate 小条目的确定性种子。
const BIG_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
const SMALL_SEED: u64 = 0xD1B5_4A32_D192_ED03;
const README_SEED: u64 = 0xA24B_AED4_963E_E407;
/// 恢复清单与分块临时文件的公共前缀。
const MANIFEST_PREFIX: &str = ".newzip-recovery";
const PART_PREFIX: &str = ".newzip-part-";
/// 取消用例要求“第一次进度就已经实际释放”的下限。
const EARLY_RELEASE: u64 = 15 * MIB;
/// 样本的条目总数（三个文件，没有显式目录条目）。
const SAMPLE_FILES: usize = 3;

/// 进度回调的一次采样：`(已完成项, 总项数, 累计实际释放字节)`。
type Step = (usize, usize, u64);

/// 大样本用例共用的串行闸门：同一时间只允许一个 64 MiB 级样本在跑。
static HEAVY: Mutex<()> = Mutex::new(());

fn heavy() -> MutexGuard<'static, ()> {
    HEAVY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// xorshift64 非零伪随机字节流：按调用方的小缓冲区分批填充。
struct Stream {
    state: u64,
}

impl Stream {
    fn new(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    fn fill(&mut self, buffer: &mut [u8]) {
        for target in buffer.chunks_mut(8) {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            let bytes = self.state.to_le_bytes();
            target.copy_from_slice(&bytes[..target.len()]);
        }
    }
}

/// 一套自建样本：期望摘要、小文件内容与卷组路径。
struct Sample {
    big_sha: [u8; 32],
    small: Vec<u8>,
    readme: Vec<u8>,
    volumes: Vec<PathBuf>,
    first: PathBuf,
}

fn small_payload() -> Vec<u8> {
    let mut data = vec![0_u8; SMALL_LEN];
    Stream::new(SMALL_SEED).fill(&mut data);
    data
}

fn readme_payload() -> Vec<u8> {
    let mut data = vec![0_u8; 4096];
    Stream::new(README_SEED).fill(&mut data);
    data
}

/// 大条目的期望 SHA256：同一条伪随机流，按 64 KiB 分批累加。
fn expected_big_sha() -> [u8; 32] {
    let mut stream = Stream::new(BIG_SEED);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut remaining = BIG_LEN;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
        stream.fill(&mut buffer[..want]);
        hasher.update(&buffer[..want]);
        remaining -= want as u64;
    }
    hasher.finalize().into()
}

/// 分块临时文件的开头必须就是大文件真实数据的前 4096 字节。
fn assert_part_prefix(part: &Path) {
    let mut expected = vec![0_u8; 4096];
    Stream::new(BIG_SEED).fill(&mut expected);
    let mut actual = vec![0_u8; expected.len()];
    fs::File::open(part)
        .unwrap()
        .read_exact(&mut actual)
        .unwrap();
    assert_eq!(actual, expected, "分块临时文件的内容必须来自源数据");
}

/// 在 `root` 下现场生成样本；`volume_size` 为 `Some` 时切成 `<stem>.001` 起的数字分片。
///
/// 暂存 ZIP 只用 `create_new` 原子新建，绝不覆盖任何既有文件。
fn build_sample(root: &Path, stem: &str, volume_size: Option<usize>) -> Sample {
    let staging = root.join(".newzip-staging.bin");
    let small = small_payload();
    let readme = readme_payload();
    let mut big_hasher = Sha256::new();
    {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .expect("样本暂存文件必须原子新建");
        let mut zip = ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file(BIG_NAME, stored).unwrap();
        let mut stream = Stream::new(BIG_SEED);
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut remaining = BIG_LEN;
        while remaining > 0 {
            let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
            stream.fill(&mut buffer[..want]);
            big_hasher.update(&buffer[..want]);
            zip.write_all(&buffer[..want]).unwrap();
            remaining -= want as u64;
        }

        zip.start_file(SMALL_NAME, stored).unwrap();
        zip.write_all(&small).unwrap();
        zip.start_file(README_NAME, deflated).unwrap();
        zip.write_all(&readme).unwrap();

        let file = zip.finish().unwrap();
        file.sync_all().unwrap();
    }
    let big_sha: [u8; 32] = big_hasher.finalize().into();

    let volumes = match volume_size {
        Some(size) => {
            let volumes = split_volumes(&staging, root, stem, size);
            fs::remove_file(&staging).unwrap();
            volumes
        }
        None => {
            let archive = root.join(stem);
            fs::rename(&staging, &archive).unwrap();
            vec![archive]
        }
    };
    let first = volumes[0].clone();
    Sample {
        big_sha,
        small,
        readme,
        volumes,
        first,
    }
}

/// 把暂存 ZIP 按固定分片长度切成 `<stem>.001`、`<stem>.002`…（尾片可短）。
fn split_volumes(staging: &Path, root: &Path, stem: &str, size: usize) -> Vec<PathBuf> {
    let mut input = fs::File::open(staging).unwrap();
    let mut buffer = vec![0_u8; size];
    let mut paths: Vec<PathBuf> = Vec::new();
    loop {
        let mut filled = 0;
        while filled < buffer.len() {
            let read = input.read(&mut buffer[filled..]).unwrap();
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 {
            break;
        }
        let path = root.join(format!("{stem}.{:03}", paths.len() + 1));
        fs::write(&path, &buffer[..filled]).unwrap();
        paths.push(path);
        if filled < buffer.len() {
            break;
        }
    }
    assert!(paths.len() > 1, "样本必须跨多个分卷");
    paths
}

/// 只比较分卷文件名序列，避免依赖实现返回路径的规范化形式。
fn volume_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
        })
        .collect()
}

/// 目标目录根部的恢复清单（按公共前缀识别，忽略目录）。
fn find_manifest(dest: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dest).ok()?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(MANIFEST_PREFIX) && entry.path().is_file() {
            return Some(entry.path());
        }
    }
    None
}

/// 输出根下的分块临时文件名（排序后），取消或失败后必须原样保留。
fn part_names(dest: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dest) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(PART_PREFIX))
        .collect();
    names.sort();
    names
}

/// 递归收集 `root` 下所有相对路径（目录以 `/` 结尾），用于确认没有遗留文件。
fn tree(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    collect_tree(root, Path::new(""), &mut found);
    found.sort();
    found
}

fn collect_tree(root: &Path, relative: &Path, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(root.join(relative)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = relative.join(&name);
        let text = child.to_string_lossy().replace('\\', "/");
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.push(format!("{text}/"));
            collect_tree(root, &child, found);
        } else {
            found.push(text);
        }
    }
}

/// 成功回收后目标目录应有的完整内容。
fn expected_tree() -> Vec<String> {
    let mut entries = vec![
        "deep/".to_string(),
        "deep/nested/".to_string(),
        BIG_NAME.to_string(),
        SMALL_NAME.to_string(),
        README_NAME.to_string(),
    ];
    entries.sort();
    entries
}

fn sha256_file(path: &Path) -> [u8; 32] {
    let mut file = fs::File::open(path).unwrap();
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 128 * 1024];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    hasher.finalize().into()
}

#[link(name = "kernel32")]
unsafe extern "system" {
    // `kernel32!GetCompressedFileSizeW`：低 32 位是返回值，高 32 位写入 `high`。
    fn GetCompressedFileSizeW(file_name: *const u16, file_size_high: *mut u32) -> u32;
}

/// 文件在卷上真正占用的字节数（稀疏空洞不计入）。
fn allocated(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut high = 0_u32;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    assert_ne!(low, u32::MAX, "读取 {} 的分配大小失败", path.display());
    (u64::from(high) << 32) | u64::from(low)
}

/// 逻辑长度 + 实际分配字节：证明“长度不变、占用变少”。
fn fingerprint(path: &Path) -> (u64, u64) {
    let len = fs::metadata(path).unwrap().len();
    (len, allocated(path))
}

/// 跑到第一次真正释放字节的进度就立刻取消，返回该次进度采样。
fn cancel_after_first_chunk(sample: &Sample, dest: &Path) -> Step {
    let cancel = AtomicBool::new(false);
    let mut observed: Option<Step> = None;
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        dest,
        false,
        &cancel,
        |done, total, released| {
            if observed.is_none() && released > 0 {
                observed = Some((done, total, released));
                cancel.store(true, Ordering::SeqCst);
            }
        },
    );
    let observed = observed.expect("进度从未报告实际释放的字节");
    assert!(
        outcome.is_err(),
        "取消后 run_streaming_volumes 必须报错而不是正常收尾"
    );
    observed
}

#[test]
fn cancel_after_first_chunk_keeps_part_and_manifest_then_resume_finishes() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sample = build_sample(root, "bundle.zip", None);
    let dest = root.join("out");
    assert_eq!(
        volume_names(&volume_paths(&sample.first).unwrap()),
        volume_names(&sample.volumes)
    );
    let before = fingerprint(&sample.first);

    let (done, total, released) = cancel_after_first_chunk(&sample, &dest);
    assert_eq!(done, 0, "大文件尚未完成时进度必须是 done = 0");
    assert!(
        total >= SAMPLE_FILES,
        "进度总数应覆盖全部条目，实际 {total}"
    );
    assert!(
        released >= EARLY_RELEASE,
        "第一次进度就必须已经实际释放至少 15 MiB，实际 {released}"
    );

    // 取消现场：原卷逻辑大小不变但占用变小，清单与分块临时文件都还在。
    let after = fingerprint(&sample.first);
    assert_eq!(after.0, before.0, "取消不得改变原卷的逻辑大小");
    assert!(
        after.1 < before.1,
        "取消后原卷实际占用应变小：{} -> {}",
        before.1,
        after.1
    );
    assert!(
        before.1 - after.1 >= EARLY_RELEASE,
        "首个分块应让原卷占用至少下降 15 MiB，实际只下降 {}",
        before.1 - after.1
    );
    let manifest = find_manifest(&dest).expect("取消后必须保留恢复清单");
    assert_eq!(part_names(&dest), [BIG_PART.to_string()]);
    let part = dest.join(BIG_PART);
    assert_eq!(
        fs::metadata(&part).unwrap().len(),
        CHUNK,
        "分块临时文件必须恰好是 16 MiB"
    );
    assert_part_prefix(&part);
    assert!(!dest.join(BIG_NAME).exists(), "大文件的最终名此时不得存在");
    assert!(
        !dest.join(SMALL_NAME).exists(),
        "尚未轮到的小条目不应被解出"
    );

    // 旧接口续解必须拒绝，且不得新增回收或删除任何文件。
    let legacy_volume = fingerprint(&sample.first);
    let legacy_part = fingerprint(&part);
    let legacy_manifest = fs::read(&manifest).unwrap();
    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(
        outcome.is_err(),
        "旧接口 run_volumes 不得续解分块回收的现场"
    );
    assert_eq!(
        fingerprint(&sample.first),
        legacy_volume,
        "被拒绝的续解不得再回收源卷"
    );
    assert_eq!(
        fingerprint(&part),
        legacy_part,
        "被拒绝的续解不得改动分块临时文件"
    );
    assert_eq!(
        fs::read(&manifest).unwrap(),
        legacy_manifest,
        "被拒绝的续解不得改动恢复清单"
    );

    // 显式续解必须成功：逐项校验内容，并清空卷组、清单与分块文件。
    let cancel = AtomicBool::new(false);
    let mut steps: Vec<Step> = Vec::new();
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |done, total, released| steps.push((done, total, released)),
    );
    assert!(
        outcome.is_ok(),
        "显式续解应成功，实际结果: {:?}",
        outcome.as_ref().err()
    );
    assert!(outcome.unwrap() > 0, "分块回收必须真正释放字节");
    assert!(!steps.is_empty(), "续解也必须报告进度");
    assert!(
        steps
            .iter()
            .any(|(done, total, _)| done == total && *total >= SAMPLE_FILES),
        "续解进度应报告全部条目完成"
    );
    assert_eq!(
        sha256_file(&dest.join(BIG_NAME)),
        sample.big_sha,
        "大文件输出与原始样本 SHA256 不一致"
    );
    assert_eq!(
        fs::read(dest.join(SMALL_NAME)).unwrap().as_slice(),
        sample.small.as_slice(),
        "小文件输出与原始样本不一致"
    );
    assert_eq!(
        fs::read(dest.join(README_NAME)).unwrap().as_slice(),
        sample.readme.as_slice(),
        "Deflate 条目输出与原始样本不一致"
    );
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    assert!(part_names(&dest).is_empty(), "成功后不得残留分块临时文件");
    for volume in &sample.volumes {
        assert!(!volume.exists(), "成功后分卷 {} 必须删除", volume.display());
    }
    assert_eq!(tree(&dest), expected_tree());
}

#[test]
fn numeric_volumes_first_chunk_spans_several_parts_then_resumes() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // 3 MiB 一片：第一个 16 MiB 分块必然横跨多个分片。
    const VOLUME: usize = 3 * 1024 * 1024;
    let sample = build_sample(root, "bundle.zip", Some(VOLUME));
    assert!(
        sample.volumes.len() > 16,
        "分片数应足够让首个分块跨多个卷，实际 {}",
        sample.volumes.len()
    );
    assert_eq!(
        volume_names(&volume_paths(&sample.first).unwrap()),
        volume_names(&sample.volumes)
    );
    let dest = root.join("out");
    let before: Vec<(u64, u64)> = sample
        .volumes
        .iter()
        .map(|path| fingerprint(path.as_path()))
        .collect();

    let (done, total, released) = cancel_after_first_chunk(&sample, &dest);
    assert_eq!(done, 0, "大文件尚未完成时进度必须是 done = 0");
    assert!(total >= SAMPLE_FILES, "进度总数应覆盖全部条目");
    assert!(
        released >= EARLY_RELEASE,
        "第一次进度就必须已经实际释放至少 15 MiB，实际 {released}"
    );

    let after: Vec<(u64, u64)> = sample
        .volumes
        .iter()
        .map(|path| fingerprint(path.as_path()))
        .collect();
    let mut decreased = 0_usize;
    let mut freed = 0_u64;
    for ((before_len, before_alloc), (after_len, after_alloc)) in before.iter().zip(&after) {
        assert_eq!(before_len, after_len, "取消不得改变任何分卷的逻辑大小");
        if after_alloc < before_alloc {
            decreased += 1;
            freed += before_alloc - after_alloc;
        }
    }
    assert!(
        decreased >= 4,
        "首个 16 MiB 分块应跨多个分片挖空，实际只影响 {decreased} 个"
    );
    assert!(
        freed >= EARLY_RELEASE,
        "跨片挖空必须真的释放字节，实际只释放 {freed}"
    );
    let part = dest.join(BIG_PART);
    assert_eq!(
        fs::metadata(&part).unwrap().len(),
        CHUNK,
        "分块临时文件必须恰好是 16 MiB"
    );
    assert!(find_manifest(&dest).is_some(), "取消后必须保留恢复清单");
    assert!(!dest.join(BIG_NAME).exists(), "大文件的最终名此时不得存在");

    let cancel = AtomicBool::new(false);
    let mut steps: Vec<Step> = Vec::new();
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |done, total, released| steps.push((done, total, released)),
    );
    assert!(
        outcome.is_ok(),
        "跨片分块的续解应成功，实际结果: {:?}",
        outcome.as_ref().err()
    );
    assert!(
        steps
            .iter()
            .any(|(done, total, _)| done == total && *total >= SAMPLE_FILES),
        "续解进度应报告全部条目完成"
    );
    assert_eq!(
        sha256_file(&dest.join(BIG_NAME)),
        sample.big_sha,
        "大文件输出与原始样本 SHA256 不一致"
    );
    assert_eq!(
        fs::read(dest.join(SMALL_NAME)).unwrap().as_slice(),
        sample.small.as_slice()
    );
    assert_eq!(
        fs::read(dest.join(README_NAME)).unwrap().as_slice(),
        sample.readme.as_slice()
    );
    assert!(part_names(&dest).is_empty(), "成功后不得残留分块临时文件");
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    for volume in &sample.volumes {
        assert!(!volume.exists(), "成功后分卷 {} 必须删除", volume.display());
    }
    assert_eq!(tree(&dest), expected_tree());
}

#[test]
fn resume_refuses_a_tampered_part_then_restored_bytes_finish() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sample = build_sample(root, "bundle.zip", None);
    let dest = root.join("out");
    let _ = cancel_after_first_chunk(&sample, &dest);
    let part = dest.join(BIG_PART);
    assert_eq!(fs::metadata(&part).unwrap().len(), CHUNK);
    let original_part_sha = sha256_file(&part);

    // 备份原字节：复制文件，绝不把 16 MiB 读进内存。
    let backup = root.join("part-backup.bin");
    fs::copy(&part, &backup).unwrap();

    // 篡改：尾部追加 4 KiB，长度既不是 16 MiB 的整数倍，也超出已释放的源区间。
    {
        let mut file = fs::OpenOptions::new().append(true).open(&part).unwrap();
        file.write_all(&[0x5A_u8; 4096]).unwrap();
        file.sync_all().unwrap();
    }
    let manifest = find_manifest(&dest).expect("取消现场必须保留恢复清单");
    let manifest_bytes = fs::read(&manifest).unwrap();
    let before = (fingerprint(&sample.first), fingerprint(&part));

    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "被篡改的分块临时文件必须被拒绝续解");
    assert_eq!(
        (fingerprint(&sample.first), fingerprint(&part)),
        before,
        "被拒绝的续解不得新增回收，也不得改动分块临时文件"
    );
    assert_eq!(
        fs::read(&manifest).unwrap(),
        manifest_bytes,
        "被拒绝的续解不得改动恢复清单"
    );
    assert!(
        !dest.join(BIG_NAME).exists(),
        "被拒绝的续解不得落地最终输出"
    );

    // 恢复原字节后显式继续必须成功。
    fs::copy(&backup, &part).unwrap();
    assert_eq!(
        sha256_file(&part),
        original_part_sha,
        "恢复后分块临时文件必须与原字节一致"
    );
    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(
        outcome.is_ok(),
        "恢复原字节后续解应成功，实际结果: {:?}",
        outcome.as_ref().err()
    );
    assert_eq!(
        sha256_file(&dest.join(BIG_NAME)),
        sample.big_sha,
        "大文件输出与原始样本 SHA256 不一致"
    );
    assert_eq!(
        fs::read(dest.join(SMALL_NAME)).unwrap().as_slice(),
        sample.small.as_slice()
    );
    assert_eq!(
        fs::read(dest.join(README_NAME)).unwrap().as_slice(),
        sample.readme.as_slice()
    );
    assert!(part_names(&dest).is_empty(), "成功后不得残留分块临时文件");
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    for volume in &sample.volumes {
        assert!(!volume.exists(), "成功后分卷 {} 必须删除", volume.display());
    }
    assert_eq!(tree(&dest), expected_tree());
}

#[test]
fn resume_refuses_a_hardlinked_part_without_new_reclaim() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sample = build_sample(root, "bundle.zip", None);
    let dest = root.join("out");
    let _ = cancel_after_first_chunk(&sample, &dest);
    let part = dest.join(BIG_PART);

    // 换成硬链接：同名路径仍有 16 MiB 内容，但已不是上一轮独占写出的那个文件。
    let kept = root.join("part-original.bin");
    fs::rename(&part, &kept).unwrap();
    fs::hard_link(&kept, &part).unwrap();
    assert_eq!(fs::metadata(&part).unwrap().len(), CHUNK);

    let manifest = find_manifest(&dest).expect("取消现场必须保留恢复清单");
    let before = (
        fingerprint(&sample.first),
        fingerprint(&part),
        fingerprint(&kept),
    );
    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "分块临时文件是硬链接时必须拒绝续解");
    assert_eq!(
        (
            fingerprint(&sample.first),
            fingerprint(&part),
            fingerprint(&kept),
        ),
        before,
        "被拒绝的续解不得新增回收，也不得改动任何文件"
    );
    assert!(manifest.is_file(), "被拒绝的续解必须保留恢复清单");
    assert_eq!(part_names(&dest), [BIG_PART.to_string()]);
    assert!(
        !dest.join(BIG_NAME).exists(),
        "被拒绝的续解不得落地最终输出"
    );
}

#[test]
fn resume_refuses_when_the_unread_source_is_gone() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sample = build_sample(root, "bundle.zip", None);
    let dest = root.join("out");
    let _ = cancel_after_first_chunk(&sample, &dest);
    let part = dest.join(BIG_PART);

    // 未读的源数据被截掉一个字节：续解必须拒绝，绝不能凭残缺的源继续挖空。
    let len = fs::metadata(&sample.first).unwrap().len();
    fs::OpenOptions::new()
        .write(true)
        .open(&sample.first)
        .unwrap()
        .set_len(len - 1)
        .unwrap();

    let manifest = find_manifest(&dest).expect("取消现场必须保留恢复清单");
    let manifest_bytes = fs::read(&manifest).unwrap();
    let before = (fingerprint(&sample.first), fingerprint(&part));
    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        true,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "未读源数据已经缺失时必须拒绝续解");
    assert_eq!(
        (fingerprint(&sample.first), fingerprint(&part)),
        before,
        "被拒绝的续解不得新增回收，也不得改动任何文件"
    );
    assert_eq!(
        fs::read(&manifest).unwrap(),
        manifest_bytes,
        "被拒绝的续解不得改动恢复清单"
    );
    assert!(
        !dest.join(BIG_NAME).exists(),
        "被拒绝的续解不得落地最终输出"
    );
}

#[test]
fn reserved_manifest_name_is_refused_without_touching_anything() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let archive = root.join("bundle.zip");
    {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&archive)
            .unwrap();
        let mut zip = ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut payload = vec![0_u8; 128 * 1024];
        Stream::new(0x51ED_2701_u64).fill(&mut payload);
        zip.start_file("data.bin", stored).unwrap();
        zip.write_all(&payload).unwrap();
        // 输出根里的恢复清单是保留名，压缩包不得占用它。
        zip.start_file(MANIFEST_PREFIX, stored).unwrap();
        zip.write_all(b"collision").unwrap();
        zip.finish().unwrap();
    }

    let dest = root.join("out");
    let before = fingerprint(&archive);
    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(
        &archive,
        std::slice::from_ref(&archive),
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    let error = outcome.expect_err("与恢复清单同名的条目必须被拒绝");
    assert!(
        format!("{error:#}").contains(MANIFEST_PREFIX),
        "拒绝原因应点名保留清单名，实际为: {error:#}"
    );
    assert_eq!(fingerprint(&archive), before, "被拒绝时不得改动原包");
    assert!(!dest.exists(), "被拒绝时不得创建目标目录");
}

#[test]
fn deflated_and_small_entries_never_reclaim_before_completion() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let archive = root.join("bundle.zip");
    // 65 MiB 的 Deflate 条目（8 KiB 周期重复，源包很小）+ 1 MiB 的 Stored 小条目：
    // 两者都不满足“≥64 MiB 且 Stored”，绝不能触发分块提前回收。
    const DEFLATE_LEN: u64 = 65 * MIB;
    let mut block = vec![0_u8; 8 * 1024];
    Stream::new(0x2545_F491_4F6C_DD1D).fill(&mut block);
    let mut small = vec![0_u8; 1024 * 1024];
    Stream::new(0xC2B2_AE3D_27D4_EB4F).fill(&mut small);

    let mut big_hasher = Sha256::new();
    {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&archive)
            .unwrap();
        let mut zip = ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("big.txt", deflated).unwrap();
        let mut written = 0_u64;
        while written < DEFLATE_LEN {
            let want = usize::try_from((DEFLATE_LEN - written).min(block.len() as u64)).unwrap();
            zip.write_all(&block[..want]).unwrap();
            big_hasher.update(&block[..want]);
            written += want as u64;
        }
        zip.start_file("small.bin", stored).unwrap();
        zip.write_all(&small).unwrap();
        zip.finish().unwrap();
    }
    let big_sha: [u8; 32] = big_hasher.finalize().into();

    let dest = root.join("out");
    let cancel = AtomicBool::new(false);
    let mut steps: Vec<Step> = Vec::new();
    let outcome = run_streaming_volumes(
        &archive,
        std::slice::from_ref(&archive),
        &dest,
        false,
        &cancel,
        |done, total, released| steps.push((done, total, released)),
    );
    assert!(
        outcome.is_ok(),
        "Deflate 与小条目样本应能正常回收，实际结果: {:?}",
        outcome.as_ref().err()
    );
    assert!(!steps.is_empty(), "回收过程必须报告进度");
    assert!(
        steps
            .iter()
            .all(|(done, _, released)| *released == 0 || *done > 0),
        "Deflate 或小文件绝不能在文件完成前提前回收: {steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|(done, total, _)| done == total && *total >= 2),
        "进度应报告全部条目完成"
    );
    assert!(
        part_names(&dest).is_empty(),
        "非分块条目不得产生分块临时文件"
    );
    assert_eq!(
        sha256_file(&dest.join("big.txt")),
        big_sha,
        "Deflate 条目输出与原始数据不一致"
    );
    assert_eq!(
        fs::read(dest.join("small.bin")).unwrap().as_slice(),
        small.as_slice(),
        "Stored 小条目输出与原始数据不一致"
    );
    assert!(!archive.exists(), "成功后原包必须删除");
    assert!(find_manifest(&dest).is_none(), "成功后恢复清单必须删除");
    assert_eq!(
        tree(&dest),
        ["big.txt".to_string(), "small.bin".to_string()]
    );
}

/// 崩溃子进程入口的触发开关：父测试只设置它和子进程 cwd，不传任何路径。
const CRASH_CHILD_ENV: &str = "NEWZIP_RECLAIM_CHUNKS_CRASH_CHILD";
/// 父进程用 `--exact` 运行的同一测试名。
const CRASH_CHILD_TEST: &str = "chunks_crash_child_entry";
/// 子进程崩溃约定的退出码。
const CRASH_EXIT: i32 = 79;
/// 子进程报告自建现场目录的标记行。
const CRASH_DIR_MARKER: &str = "NEWZIP-CHUNKS-CRASH-DIR=";

/// 子进程专用：入口不接受任何传入路径，只在父测试设置的 cwd 下原子新建随机
/// 子目录并在其中生成样本；首块写入并释放后直接 `process::exit(79)`，不跑析构。
#[test]
fn chunks_crash_child_entry() {
    if std::env::var_os(CRASH_CHILD_ENV).is_none() {
        eprintln!("跳过分块回收崩溃子进程入口：{CRASH_CHILD_ENV} 未设置");
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let fresh = tempfile::Builder::new()
        .prefix(".newzip-chunks-crash-")
        .tempdir_in(&cwd)
        .expect("子进程必须能在 cwd 下新建全新子目录");
    let dir = fresh.path().to_path_buf();
    let sample = build_sample(&dir, "bundle.zip", None);
    let dest = dir.join("out");
    println!("{CRASH_DIR_MARKER}{}", dir.display());
    std::io::stdout().flush().unwrap();

    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(
        &sample.first,
        &sample.volumes,
        &dest,
        false,
        &cancel,
        |_, _, released| {
            if released > 0 {
                println!("子进程首个分块已释放 {released} 字节，立即 process::exit({CRASH_EXIT})");
                let _ = std::io::stdout().flush();
                std::process::exit(CRASH_EXIT);
            }
        },
    );
    panic!(
        "子进程首个分块回收后未按预期退出: {:?}",
        outcome.map(|released| (released, fresh.path().display().to_string()))
    );
}

/// 父测试：真实进程崩溃后全部卷、分块临时文件、已完成输出与恢复清单都还在，
/// 再由本进程显式续解，逐项校验内容并确认卷组、清单与分块文件被清理。
#[test]
fn crash_after_first_chunk_then_resume_finishes() {
    let _guard = heavy();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("--nocapture")
        .arg(CRASH_CHILD_TEST)
        .current_dir(root)
        .env(CRASH_CHILD_ENV, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code(),
        Some(CRASH_EXIT),
        "子进程必须按约定 process::exit({CRASH_EXIT})；stdout={stdout}; stderr={stderr}"
    );

    let reported = stdout
        .lines()
        .find_map(|line| line.strip_prefix(CRASH_DIR_MARKER))
        .unwrap_or_else(|| panic!("子进程未报告自建现场目录；stdout={stdout}"));
    let dir = PathBuf::from(reported);
    assert!(
        dir.starts_with(root),
        "子进程现场必须位于本用例临时目录内: {}",
        dir.display()
    );

    let dest = dir.join("out");
    let first = dir.join("bundle.zip");
    let volumes = volume_paths(&first).unwrap();
    assert_eq!(
        volumes.as_slice(),
        std::slice::from_ref(&first),
        "子进程样本必须是单卷 .zip"
    );
    let logical = fs::metadata(&first).unwrap().len();
    assert!(
        logical > BIG_LEN,
        "样本卷必须完整包含大文件，实际只有 {logical} 字节"
    );
    assert!(
        allocated(&first) < logical,
        "崩溃前首个分块必须已经挖空：占用 {} / 逻辑 {logical}",
        allocated(&first)
    );
    let part = dest.join(BIG_PART);
    assert_eq!(
        fs::metadata(&part).unwrap().len(),
        CHUNK,
        "崩溃后分块临时文件必须保留完整的 16 MiB"
    );
    assert!(
        !dest.join(BIG_NAME).exists(),
        "崩溃后大文件的最终名不得存在"
    );
    let manifest = find_manifest(&dest).expect("崩溃后必须保留恢复清单");
    assert!(manifest.is_file(), "崩溃后恢复清单必须仍在");

    let cancel = AtomicBool::new(false);
    let outcome = run_streaming_volumes(&first, &volumes, &dest, true, &cancel, |_, _, _| {});
    assert!(
        outcome.is_ok(),
        "崩溃后续解应成功，实际结果: {:?}",
        outcome.as_ref().err()
    );
    assert_eq!(
        sha256_file(&dest.join(BIG_NAME)),
        expected_big_sha(),
        "续解输出的大文件与原始数据不一致"
    );
    assert_eq!(
        fs::read(dest.join(SMALL_NAME)).unwrap().as_slice(),
        small_payload().as_slice()
    );
    assert_eq!(
        fs::read(dest.join(README_NAME)).unwrap().as_slice(),
        readme_payload().as_slice()
    );
    assert!(
        part_names(&dest).is_empty(),
        "续解成功后不得残留分块临时文件"
    );
    assert!(!manifest.exists(), "续解成功后恢复清单必须删除");
    for volume in &volumes {
        assert!(
            !volume.exists(),
            "续解成功后分卷 {} 必须删除",
            volume.display()
        );
    }
    assert_eq!(tree(&dest), expected_tree());
}

/// 分块临时文件名必须紧跟条目的中央目录索引（样本的大文件是第一个条目）。
#[test]
fn part_name_matches_the_entry_index() {
    let expected = format!("{PART_PREFIX}{BIG_INDEX}");
    assert_eq!(BIG_PART, expected, "分块临时文件名与条目索引不一致");
}
