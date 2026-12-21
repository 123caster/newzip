#![cfg(all(windows, feature = "gui"))]
//! 自建 ZIP64 传统分卷（`.z01` + `.zip`）的回收式解压用例。
//!
//! 样本全部在用例自己的临时目录里现场拼装，不使用任何外部压缩包。首卷以
//! `PK\x07\x08` 分卷标记开头，中央目录项写传统 ZIP 的“磁盘号 + 该磁盘内相对
//! 偏移”，首卷的相对偏移从包含这 4 字节标记的原始卷首算起。整组同时带 Zip64
//! EOCD、Zip64 定位记录与常规 EOCD，本地头、中央目录、CRC 与大小互相自洽，
//! 因此 `run_volumes` 必须能把它归一成单卷视图后正常解出并回收。
//!
//! 传统分卷允许一个条目的压缩数据从前一卷延续到后一卷：
//! [`zip64_volumes_whose_only_big_entry_crosses_the_split_reclaim`] 特意让首项
//! 700_000 字节的 Stored 数据跨过卷边界，第二项完整落在末卷。
//!
//! 每个用例只操作自己的临时目录：验收用例逐字节核对输出与原卷清理；拒绝用例
//! 都必须在预检阶段失败，源卷字节与目录内容保持不变，目标目录不得被创建。

use newzip::reclaim::{run_volumes, volume_paths};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// 传统分卷首卷开头的分卷标记；虚拟流里不包含这 4 字节。
const MARKER: [u8; 4] = *b"PK\x07\x08";
/// 标记长度：首卷内的相对偏移要从包含标记的原始卷首算起。
const MARKER_LEN: usize = 4;
/// 至少应当回收的字节数（两个完整块）。
const MIN_RELEASED: u64 = 128 * 1024;
/// Zip64 extra field 的 header id。
const ZIP64_EXTRA: u16 = 1;
/// 16 位 Zip64 哨兵值。
const U16_SENTINEL: u16 = u16::MAX;
/// 32 位 Zip64 哨兵值。
const U32_SENTINEL: u32 = u32::MAX;
/// UTF-8 名称标志位（通用标志第 11 位）。
const UTF8_NAME: u16 = 0x0800;
/// 恢复清单的公共前缀；成功后目标里不得残留。
const MANIFEST_PREFIX: &str = ".newzip-recovery";
/// 首项 Stored 数据的长度（不少于 512 KiB，且必须跨卷）。
const BIG_LEN: usize = 700_000;

// ---------------------------------------------------------------------------
// 样本描述
// ---------------------------------------------------------------------------

/// 一个条目：名称、Stored 数据（目录条目为空）。
struct EntrySpec {
    name: &'static str,
    data: Vec<u8>,
}

impl EntrySpec {
    fn file(name: &'static str, len: usize, seed: u64) -> Self {
        Self {
            name,
            data: pseudo_random(seed, len),
        }
    }

    fn dir(name: &'static str) -> Self {
        Self {
            name,
            data: Vec::new(),
        }
    }
}

/// 虚拟流的切分位置。
#[derive(Clone, Copy)]
enum SplitRule {
    /// 切分点落在首项数据内部：首项数据必须跨到末卷。
    InsideFirstFile(usize),
    /// 切分点正好落在第 n 项的本地头之前：没有任何条目跨卷。
    BeforeEntry(usize),
}

/// 结构层面的故障注入；全部保持默认即为合规样本。
#[derive(Default)]
struct Twist {
    /// 中央目录第 0 项的 extra 原始字节（覆盖自动生成的 Zip64 extra）。
    cd0_extra: Option<Vec<u8>>,
    /// 本地头第 0 项写入的名称（必须与中央目录同名同长）。
    local0_name: Option<Vec<u8>>,
    /// 本地头第 0 项写入的 (原始大小, 压缩大小)。
    local0_sizes: Option<(u32, u32)>,
    /// 中央目录第 0 项声明的本地头磁盘号。
    cd0_disk: Option<u16>,
    /// EOCD64 与常规 EOCD 声明的总条目数。
    entries_total: Option<u64>,
    /// 追加在常规 EOCD 之后的字节。
    trailing: Vec<u8>,
    /// 组装完成后对字节的就地改写。
    patch: Option<fn(&mut Built)>,
}

/// 一套样本：条目、切分点、EOCD 形态与故障注入。
struct Spec {
    entries: Vec<EntrySpec>,
    split: SplitRule,
    /// 常规 EOCD 是否写标准 Zip64 哨兵值（定位记录与 EOCD64 一定存在）。
    sentinels: bool,
    /// 中央目录项的本地头偏移与磁盘号是否走 0x0001 extra。
    zip64_extra: bool,
    /// 归档注释。
    comment: Vec<u8>,
    twist: Twist,
}

impl Spec {
    /// 基线样本：两个 Stored 文件，首项 ≥ 512 KiB 且跨到末卷，第二项在末卷。
    fn baseline() -> Self {
        Self {
            entries: vec![
                EntrySpec::file("payload.bin", BIG_LEN, 0x9E37_79B9_7F4A_7C15),
                EntrySpec::file("tail.txt", 4_096, 0xD1B5_4A32_D192_ED03),
            ],
            split: SplitRule::InsideFirstFile(300_000),
            sentinels: false,
            zip64_extra: false,
            comment: Vec::new(),
            twist: Twist::default(),
        }
    }
}

/// 已经拼好的虚拟流（不含首卷那 4 字节标记）。
struct Built {
    stream: Vec<u8>,
    split: usize,
    cd_start: usize,
    eocd64: usize,
    locator: usize,
}

/// 一套已经写到磁盘的分卷组。
struct Fixture {
    spec: Spec,
    volumes: Vec<PathBuf>,
    first: PathBuf,
}

// ---------------------------------------------------------------------------
// 拼装
// ---------------------------------------------------------------------------

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn poke_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn poke_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn offset_u64(value: usize) -> u64 {
    u64::try_from(value).expect("偏移必须放进 64 位字段")
}

/// 一条 0x0001 extra：8 字节本地头相对偏移 + 4 字节磁盘号。
fn zip64_extra_bytes(offset: u64, disk: u32) -> Vec<u8> {
    let mut extra = Vec::with_capacity(16);
    push_u16(&mut extra, ZIP64_EXTRA);
    push_u16(&mut extra, 12);
    push_u64(&mut extra, offset);
    push_u32(&mut extra, disk);
    extra
}

/// 确定性、不可压缩的伪随机字节。
fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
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

/// 在内存里拼出完整的虚拟流：本地头与数据、中央目录、EOCD64、定位记录、EOCD。
fn build(spec: &Spec) -> Built {
    let mut stream: Vec<u8> = Vec::new();
    let mut headers: Vec<usize> = Vec::with_capacity(spec.entries.len());
    let mut flags: Vec<u16> = Vec::with_capacity(spec.entries.len());

    for (index, entry) in spec.entries.iter().enumerate() {
        let name = entry.name.as_bytes();
        let flag = if entry.name.is_ascii() { 0 } else { UTF8_NAME };
        let size = u32::try_from(entry.data.len()).expect("条目长度必须放进 32 位字段");
        let crc = crc32fast::hash(&entry.data);
        headers.push(stream.len());
        flags.push(flag);

        stream.extend_from_slice(b"PK\x03\x04");
        push_u16(&mut stream, 45);
        push_u16(&mut stream, flag);
        push_u16(&mut stream, 0);
        push_u16(&mut stream, 0);
        push_u16(&mut stream, 0);
        push_u32(&mut stream, crc);
        // 本地头字段顺序：压缩大小在前，原始大小在后。
        let (uncompressed, compressed) = if index == 0 {
            spec.twist.local0_sizes.unwrap_or((size, size))
        } else {
            (size, size)
        };
        push_u32(&mut stream, compressed);
        push_u32(&mut stream, uncompressed);
        let local_name = if index == 0 {
            spec.twist.local0_name.as_deref().unwrap_or(name)
        } else {
            name
        };
        assert_eq!(
            local_name.len(),
            name.len(),
            "本地头名称必须与中央目录同名同长"
        );
        push_u16(
            &mut stream,
            u16::try_from(local_name.len()).expect("名称长度必须放进 16 位字段"),
        );
        push_u16(&mut stream, 0);
        stream.extend_from_slice(local_name);
        stream.extend_from_slice(&entry.data);
    }

    let split = match spec.split {
        SplitRule::InsideFirstFile(offset) => {
            let data_start = headers[0] + 30 + spec.entries[0].name.len();
            let data_end = data_start + spec.entries[0].data.len();
            assert!(
                offset > data_start && offset < data_end,
                "切分点必须落在首项数据内部 [{data_start}, {data_end})，实际为 {offset}"
            );
            offset
        }
        SplitRule::BeforeEntry(index) => {
            let at = headers[index];
            assert!(
                at >= MARKER_LEN && at < stream.len(),
                "切分点必须落在虚拟流中间"
            );
            at
        }
    };

    let cd_start = stream.len();
    let mut entries_on_last_disk = 0_u64;
    for (index, entry) in spec.entries.iter().enumerate() {
        let name = entry.name.as_bytes();
        let size = u32::try_from(entry.data.len()).expect("条目长度必须放进 32 位字段");
        let crc = crc32fast::hash(&entry.data);
        // 传统写法：磁盘号 + 该磁盘内的相对偏移；首卷从包含标记的卷首算起。
        let disk = if headers[index] < split { 0_u16 } else { 1 };
        let relative = if disk == 0 {
            offset_u64(headers[index] + MARKER_LEN)
        } else {
            offset_u64(headers[index] - split)
        };
        let declared_disk = if index == 0 {
            spec.twist.cd0_disk.unwrap_or(disk)
        } else {
            disk
        };

        let raw_extra = if index == 0 {
            spec.twist.cd0_extra.as_deref()
        } else {
            None
        };
        let extra = if let Some(raw) = raw_extra {
            raw.to_vec()
        } else if spec.zip64_extra {
            zip64_extra_bytes(relative, u32::from(disk))
        } else {
            Vec::new()
        };
        // 带 0x0001 extra 时两个 32 位字段写哨兵值，真值只出现在 extra 里。
        let (offset_field, disk_field) = if extra.is_empty() {
            (
                u32::try_from(relative).expect("相对偏移必须放进 32 位字段"),
                declared_disk,
            )
        } else {
            (U32_SENTINEL, U16_SENTINEL)
        };

        let record_start = stream.len();
        stream.extend_from_slice(b"PK\x01\x02");
        push_u16(&mut stream, 45);
        push_u16(&mut stream, 45);
        push_u16(&mut stream, flags[index]);
        push_u16(&mut stream, 0);
        push_u16(&mut stream, 0);
        push_u16(&mut stream, 0);
        push_u32(&mut stream, crc);
        push_u32(&mut stream, size);
        push_u32(&mut stream, size);
        push_u16(
            &mut stream,
            u16::try_from(name.len()).expect("名称长度必须放进 16 位字段"),
        );
        push_u16(
            &mut stream,
            u16::try_from(extra.len()).expect("extra 长度必须放进 16 位字段"),
        );
        push_u16(&mut stream, 0);
        push_u16(&mut stream, disk_field);
        push_u16(&mut stream, 0);
        push_u32(&mut stream, 0);
        push_u32(&mut stream, offset_field);
        stream.extend_from_slice(name);
        stream.extend_from_slice(&extra);

        if record_start >= split {
            entries_on_last_disk += 1;
        }
    }

    let cd_size = stream.len() - cd_start;
    let cd_disk = if cd_start < split { 0_u16 } else { 1 };
    let cd_offset = if cd_disk == 0 {
        offset_u64(cd_start + MARKER_LEN)
    } else {
        offset_u64(cd_start - split)
    };
    let entries_total = spec
        .twist
        .entries_total
        .unwrap_or_else(|| offset_u64(spec.entries.len()));

    // Zip64 EOCD：真值一律写 64 位；本记录与中央目录都在末卷。
    let eocd64 = stream.len();
    stream.extend_from_slice(b"PK\x06\x06");
    push_u64(&mut stream, 44);
    push_u16(&mut stream, 45);
    push_u16(&mut stream, 45);
    push_u32(&mut stream, 1);
    push_u32(&mut stream, u32::from(cd_disk));
    push_u64(&mut stream, entries_on_last_disk);
    push_u64(&mut stream, entries_total);
    push_u64(&mut stream, offset_u64(cd_size));
    push_u64(&mut stream, cd_offset);

    // 定位记录：指向末卷内的 EOCD64，并声明实际卷数。
    let locator = stream.len();
    stream.extend_from_slice(b"PK\x06\x07");
    push_u32(&mut stream, 1);
    push_u64(&mut stream, offset_u64(eocd64 - split));
    push_u32(&mut stream, 2);

    // 常规 EOCD：磁盘号一律写末卷真值；其余字段按需写标准哨兵值。
    let (disk_entries16, total_entries16, cd_size32, cd_offset32) = if spec.sentinels {
        (U16_SENTINEL, U16_SENTINEL, U32_SENTINEL, U32_SENTINEL)
    } else {
        (
            u16::try_from(entries_on_last_disk).expect("条目数必须放进 16 位字段"),
            u16::try_from(spec.entries.len()).expect("条目数必须放进 16 位字段"),
            u32::try_from(cd_size).expect("中央目录长度必须放进 32 位字段"),
            u32::try_from(cd_offset).expect("中央目录偏移必须放进 32 位字段"),
        )
    };
    stream.extend_from_slice(b"PK\x05\x06");
    push_u16(&mut stream, 1);
    push_u16(&mut stream, cd_disk);
    push_u16(&mut stream, disk_entries16);
    push_u16(&mut stream, total_entries16);
    push_u32(&mut stream, cd_size32);
    push_u32(&mut stream, cd_offset32);
    push_u16(
        &mut stream,
        u16::try_from(spec.comment.len()).expect("注释长度必须放进 16 位字段"),
    );
    stream.extend_from_slice(&spec.comment);
    stream.extend_from_slice(&spec.twist.trailing);

    let mut built = Built {
        stream,
        split,
        cd_start,
        eocd64,
        locator,
    };
    if let Some(patch) = spec.twist.patch {
        patch(&mut built);
    }
    built
}

/// 把虚拟流切成 `<stem>.z01`（带标记）与 `<stem>.zip`。
fn write_fixture(root: &Path, spec: Spec) -> Fixture {
    let built = build(&spec);
    let first = root.join("bundle.z01");
    let last = root.join("bundle.zip");
    let mut head = MARKER.to_vec();
    head.extend_from_slice(&built.stream[..built.split]);
    assert!(head.len() > MARKER_LEN, "首卷必须容得下标记与数据");
    assert!(
        built.stream.len() - built.split >= 22,
        "尾卷必须容得下中央目录结束记录"
    );
    let tail = &built.stream[built.split..];
    fs::write(first.as_path(), head.as_slice()).unwrap();
    fs::write(last.as_path(), tail).unwrap();
    Fixture {
        spec,
        volumes: vec![first.clone(), last],
        first,
    }
}

// ---------------------------------------------------------------------------
// 故障注入：就地改写已完成样本的定长字段
// ---------------------------------------------------------------------------

/// 定位记录里的 Zip64 EOCD 偏移 +1：指向的不再是 EOCD 签名。
fn misplace_locator(built: &mut Built) {
    let at = built.locator + 8;
    let value = offset_u64(built.eocd64 - built.split) + 1;
    poke_u64(&mut built.stream, at, value);
}

/// 定位记录声明的总卷数 3：与实际两卷不符。
fn add_a_phantom_volume(built: &mut Built) {
    let at = built.locator + 16;
    poke_u32(&mut built.stream, at, 3);
}

/// Zip64 EOCD 的中央目录大小与常规 EOCD 声明的真值不一致。
fn contradict_the_eocd(built: &mut Built) {
    let at = built.eocd64 + 40;
    let value = offset_u64(built.eocd64 - built.cd_start) + 1;
    poke_u64(&mut built.stream, at, value);
}

// ---------------------------------------------------------------------------
// 验收与拒绝
// ---------------------------------------------------------------------------

fn volume_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
        })
        .collect()
}

/// 目录树快照：目录记为 `None`，普通文件记字节。
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut tree = BTreeMap::new();
    collect_tree(root, Path::new(""), &mut tree);
    tree
}

fn collect_tree(root: &Path, relative: &Path, tree: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
    let Ok(entries) = fs::read_dir(root.join(relative)) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = entries.map(|entry| entry.unwrap()).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let child = relative.join(entry.file_name());
        let metadata = fs::symlink_metadata(path.as_path()).unwrap();
        if metadata.is_dir() {
            tree.insert(child.clone(), None);
            collect_tree(root, &child, tree);
        } else {
            tree.insert(child, Some(fs::read(path.as_path()).unwrap()));
        }
    }
}

/// 快照里的全部普通文件（相对路径、字节），按路径排序。
fn files_only(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    snapshot(root)
        .into_iter()
        .filter_map(|(path, bytes)| bytes.map(|data| (path, data)))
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

/// 成功路径：完整解出、逐字节核对、原卷与清单全部清理。
fn reclaim_and_verify(label: &str, spec: Spec) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = write_fixture(root, spec);
    let dest = root.join("out");
    let mut expected: Vec<(PathBuf, Vec<u8>)> = fixture
        .spec
        .entries
        .iter()
        .filter(|entry| !entry.name.ends_with('/'))
        .map(|entry| (PathBuf::from(entry.name), entry.data.clone()))
        .collect();
    expected.sort();
    let file_count = expected.len();

    // 从首卷 .z01 与尾卷 .zip 进入都必须发现同一组卷。
    assert_eq!(
        volume_names(&volume_paths(&fixture.first).unwrap()),
        volume_names(&fixture.volumes),
        "{label}：从首卷枚举的卷组必须完整"
    );
    let tail = fixture.volumes.last().unwrap();
    assert_eq!(
        volume_names(&volume_paths(tail).unwrap()),
        volume_names(&fixture.volumes),
        "{label}：从尾卷枚举的卷组必须完整"
    );

    let cancel = AtomicBool::new(false);
    let mut steps: Vec<(usize, usize, u64)> = Vec::new();
    let outcome = run_volumes(
        &fixture.first,
        &fixture.volumes,
        &dest,
        false,
        &cancel,
        |completed, files, freed| steps.push((completed, files, freed)),
    );
    let released = outcome
        .unwrap_or_else(|error| panic!("{label}：合法 ZIP64 传统分卷的回收式解压失败: {error:#}"));
    assert!(
        released >= MIN_RELEASED,
        "{label}：至少应回收 {MIN_RELEASED} 字节，实际 {released}"
    );
    let last = steps.last().copied().expect("回收必须报告进度");
    assert_eq!(
        last.2, released,
        "{label}：进度里的累计释放量必须与返回值一致"
    );
    assert!(
        steps
            .iter()
            .any(|(completed, files, _)| completed == files && *files == file_count),
        "{label}：进度应报告全部文件完成"
    );

    for (path, data) in &expected {
        let actual = fs::read(dest.join(path))
            .unwrap_or_else(|error| panic!("{label}：缺少输出 {}: {error}", path.display()));
        assert_eq!(
            &actual,
            data,
            "{label}：输出 {} 与原始数据不一致",
            path.display()
        );
    }
    assert_eq!(
        files_only(&dest),
        expected,
        "{label}：目标目录内容必须与原始条目一一对应"
    );
    for volume in &fixture.volumes {
        assert!(
            !volume.exists(),
            "{label}：成功后源卷 {} 必须删除",
            volume.display()
        );
    }
    assert!(
        find_manifest(&dest).is_none(),
        "{label}：成功后恢复清单必须删除"
    );
}

/// 拒绝路径：预检必须报错，源卷字节与目录内容不变，目标目录未被创建。
fn assert_rejected(label: &str, spec: Spec) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = write_fixture(root, spec);
    let dest = root.join("out");
    let before = snapshot(root);

    let cancel = AtomicBool::new(false);
    let outcome = run_volumes(
        &fixture.first,
        &fixture.volumes,
        &dest,
        false,
        &cancel,
        |_, _, _| {},
    );
    assert!(outcome.is_err(), "{label}：非法 ZIP64 分卷组必须被预检拒绝");
    assert_eq!(
        snapshot(root),
        before,
        "{label}：预检拒绝不得改动或删除任何源卷"
    );
    assert!(!dest.exists(), "{label}：预检拒绝不得创建目标目录");
}

// ---------------------------------------------------------------------------
// 验收
// ---------------------------------------------------------------------------

/// 常规 EOCD 不含哨兵值，但定位记录与 Zip64 EOCD 齐全；首项 700_000 字节的
/// Stored 数据从首卷一直延伸到末卷，第二项完整落在末卷。
#[test]
fn zip64_volumes_whose_only_big_entry_crosses_the_split_reclaim() {
    reclaim_and_verify("跨卷首项", Spec::baseline());
}

/// 常规 EOCD 写标准 Zip64 哨兵值，中央目录项的本地头偏移与磁盘号都放进
/// 0x0001 extra；卷边界正好落在两个条目之间，没有任何条目跨卷。
#[test]
fn zip64_volumes_with_sentinel_eocd_and_offset_disk_extras_reclaim() {
    let mut spec = Spec::baseline();
    spec.sentinels = true;
    spec.zip64_extra = true;
    spec.split = SplitRule::BeforeEntry(1);
    spec.comment = "合法注释：NewZip ZIP64 传统分卷".as_bytes().to_vec();
    reclaim_and_verify("标准哨兵 + 偏移磁盘 extra", spec);
}

/// 有序多文件目录、非 ASCII 名称与合法归档注释：条目按中央目录顺序解出，
/// 首卷装前三个条目，末卷装最后一项与全部尾部记录。
#[test]
fn zip64_volumes_keep_directories_and_non_ascii_names_in_order() {
    let spec = Spec {
        entries: vec![
            EntrySpec::dir("资料/"),
            EntrySpec::file("资料/说明.txt", 512, 0xA24B_AED4_963E_E407),
            EntrySpec::file("资料/子目录/数据.bin", 300_000, 0x2545_F491_4F6C_DD1D),
            EntrySpec::file("尾部/最后.txt", 2_048, 0x51ED_2701_1B2C_3D4E),
        ],
        split: SplitRule::BeforeEntry(3),
        sentinels: false,
        zip64_extra: true,
        comment: "带目录与中文名称的 ZIP64 分卷".as_bytes().to_vec(),
        twist: Twist::default(),
    };
    reclaim_and_verify("有序目录与非 ASCII 名称", spec);
}

// ---------------------------------------------------------------------------
// 拒绝
// ---------------------------------------------------------------------------

#[test]
fn rejects_a_locator_that_points_at_the_wrong_offset() {
    let mut spec = Spec::baseline();
    spec.twist.patch = Some(misplace_locator);
    assert_rejected("错误定位记录偏移", spec);
}

#[test]
fn rejects_a_locator_that_declares_a_wrong_volume_count() {
    let mut spec = Spec::baseline();
    spec.twist.patch = Some(add_a_phantom_volume);
    assert_rejected("错误卷数", spec);
}

#[test]
fn rejects_a_zip64_eocd_that_disagrees_with_the_plain_eocd() {
    let mut spec = Spec::baseline();
    spec.twist.patch = Some(contradict_the_eocd);
    assert_rejected("64 位 EOCD 与常规 EOCD 数据不一致", spec);
}

#[test]
fn rejects_duplicate_zip64_extra_fields() {
    let mut extra = zip64_extra_bytes(0, 0);
    extra.extend_from_slice(&zip64_extra_bytes(0, 0));
    let mut spec = Spec::baseline();
    spec.twist.cd0_extra = Some(extra);
    assert_rejected("重复的 0x0001 extra", spec);
}

#[test]
fn rejects_truncated_zip64_extra_fields() {
    // 头里声明 12 字节负载，实际只写了 8 字节。
    let mut extra = zip64_extra_bytes(0, 0);
    extra.truncate(4 + 8);
    let mut spec = Spec::baseline();
    spec.twist.cd0_extra = Some(extra);
    assert_rejected("截断的 0x0001 extra", spec);
}

#[test]
fn rejects_local_headers_that_disagree_with_the_central_directory() {
    let mut sizes = Spec::baseline();
    // 比中央目录多 1 字节，且不是 Zip64 哨兵值，只能被本地头校验拦下。
    let inflated: u32 = 700_001;
    sizes.twist.local0_sizes = Some((inflated, inflated));
    assert_rejected("本地头与中央目录的大小矛盾", sizes);

    let mut name = Spec::baseline();
    name.twist.local0_name = Some(b"payload.biN".to_vec());
    assert_rejected("本地头与中央目录的名称矛盾", name);
}

#[test]
fn rejects_an_entry_count_above_the_limit() {
    let mut spec = Spec::baseline();
    spec.sentinels = true;
    spec.twist.entries_total = Some(1_000_001);
    assert_rejected("超大条目计数", spec);
}

#[test]
fn rejects_trailing_data_after_the_eocd() {
    let mut spec = Spec::baseline();
    spec.twist.trailing = b"NEWZIP-UNAUTHORIZED-TRAILING-DATA".to_vec();
    assert_rejected("EOCD 之后的尾随数据", spec);
}

#[test]
fn rejects_a_central_entry_that_claims_a_nonexistent_local_disk() {
    let mut spec = Spec::baseline();
    spec.twist.cd0_disk = Some(2);
    assert_rejected("错误的 local 卷号", spec);
}

#[test]
fn rejects_an_unsafe_entry_name() {
    let mut spec = Spec::baseline();
    spec.entries[0] = EntrySpec::file("../escape.bin", 256, 0x2545_F491_4F6C_DD1D);
    spec.split = SplitRule::BeforeEntry(1);
    assert_rejected("非法路径", spec);
}
