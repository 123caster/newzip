#![cfg(all(windows, feature = "gui"))]
//! 传统分卷（`.z01` … `.zip`）中 bit 3 数据描述符的端到端回收用例。
//!
//! 每个样本都在用例自己的临时目录里现场拼装：首卷以 `PK\x07\x08` 分卷标记
//! 开头，中央目录项写“磁盘号 + 该磁盘内的相对偏移”，首卷偏移从包含标记的
//! 原始卷首算起。条目使用 bit 3，CRC 与长度写在压缩数据之后的数据描述符里；
//! 描述符允许带 `PK\x07\x08` 签名，也允许完全省略签名。只有本地头真的带
//! 文件级 Zip64 extra 时，描述符的长度字段才是 64 位；仅仅使用 Zip64 EOCD、
//! 或中央目录里的普通字段，都不会改变描述符宽度。
//!
//! 验收用例覆盖普通 EOCD 与 Zip64 EOCD + 定位记录、32/64 位描述符的签名与
//! 无签名写法、描述符跨卷、跨卷后仍有下一条目，以及中断后从末卷续解。拒绝
//! 用例覆盖错误 CRC、错误大小、错误宽度、缺失、截断、覆盖下一条目和位 3
//! 矛盾：全部必须在创建目标之前失败，原卷字节与目录内容保持不变。

use flate2::Compression;
use flate2::write::DeflateEncoder;
use newzip::reclaim::{run_volumes, volume_paths};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::tempdir;

/// 传统分卷首卷开头的分卷标记；虚拟流里不包含这 4 字节。
const MARKER: [u8; 4] = *b"PK\x07\x08";
/// 标记长度：首卷内的相对偏移从包含标记的原始卷首算起。
const MARKER_LEN: usize = 4;
/// 首个 Stored 文件的长度，必须不少于 512 KiB 且内容非零。
const BIG_LEN: usize = 700_000;
/// 成功用例至少应回收的字节数（两个完整块）。
const MIN_RELEASED: u64 = 128 * 1024;
/// 通用标志位 bit 3：CRC 与大小由数据描述符给出。
const DATA_DESCRIPTOR_FLAG: u16 = 0x0008;
/// Zip64 extra field 的 header id。
const ZIP64_EXTRA: u16 = 0x0001;
/// 16 位 Zip64 哨兵值。
const U16_SENTINEL: u16 = u16::MAX;
/// 32 位 Zip64 哨兵值。
const U32_SENTINEL: u32 = u32::MAX;
/// 可选的数据描述符签名。
const DESCRIPTOR_SIGNATURE: u32 = 0x0807_4B50;
/// 恢复清单的公共前缀；成功后目标里不得残留。
const MANIFEST_PREFIX: &str = ".newzip-recovery";

// ---------------------------------------------------------------------------
// 样本描述
// ---------------------------------------------------------------------------

/// 一个文件条目：原始字节、实际写入的压缩字节与压缩方法。
struct EntrySpec {
    name: &'static str,
    raw: Vec<u8>,
    compressed: Vec<u8>,
    stored: bool,
}

impl EntrySpec {
    /// Stored 条目：压缩数据与原始数据完全相同。
    fn stored(name: &'static str, raw: Vec<u8>) -> Self {
        Self {
            name,
            compressed: raw.clone(),
            raw,
            stored: true,
        }
    }

    /// Deflate 条目：现场压缩，保留原始数据用于逐字节核对。
    fn deflated(name: &'static str, raw: Vec<u8>) -> Self {
        let compressed = deflate(&raw);
        Self {
            name,
            raw,
            compressed,
            stored: false,
        }
    }
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .expect("测试数据必须能写入 Deflate 编码器");
    encoder.finish().expect("测试数据必须能完成 Deflate 压缩")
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

/// 数据描述符的宽度与可选签名。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Descriptor {
    Signed32,
    Unsigned32,
    Signed64,
    Unsigned64,
}

impl Descriptor {
    fn signed(self) -> bool {
        matches!(self, Self::Signed32 | Self::Signed64)
    }

    fn wide(self) -> bool {
        matches!(self, Self::Signed64 | Self::Unsigned64)
    }

    fn size(self) -> usize {
        let signature = if self.signed() { 4 } else { 0 };
        let lengths = if self.wide() { 16 } else { 8 };
        signature + 4 + lengths
    }

    /// 描述符字节：可选签名、CRC、压缩大小、原始大小。
    fn bytes(self, crc: u32, compressed: usize, uncompressed: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.size());
        if self.signed() {
            push_u32(&mut out, DESCRIPTOR_SIGNATURE);
        }
        push_u32(&mut out, crc);
        if self.wide() {
            push_u64(&mut out, u64_of(compressed));
            push_u64(&mut out, u64_of(uncompressed));
        } else {
            push_u32(
                &mut out,
                u32::try_from(compressed).expect("压缩大小必须放进 32 位描述符"),
            );
            push_u32(
                &mut out,
                u32::try_from(uncompressed).expect("原始大小必须放进 32 位描述符"),
            );
        }
        out
    }
}

/// 描述符写入方式；`Omit` 与 `Prefix` 只用于拒绝用例。
#[derive(Clone, Copy)]
enum DescriptorMode {
    Full,
    Omit,
    Prefix(usize),
}

/// 虚拟流的切分位置。
#[derive(Clone, Copy)]
enum Split {
    /// 切分点正好在中央目录之前：所有本地头都在首卷。
    BeforeCentralDirectory,
    /// 切分点落在指定条目的描述符内部。
    InsideDescriptor { entry: usize, offset: usize },
}

/// 结构层面的故障注入；全部保持默认即为合规样本。
#[derive(Default)]
struct Twist {
    /// 中央目录项的通用标志位覆盖值。
    central_flags: Option<u16>,
    /// 本地头的通用标志位覆盖值。
    local_flags: Option<u16>,
    /// 组装完成后对字节的就地改写。
    patch: Option<fn(&mut Built)>,
}

/// 一套样本：条目、容器形态、描述符形态、切分点与故障注入。
struct Spec {
    entries: Vec<EntrySpec>,
    /// 是否写 Zip64 EOCD、定位记录，并让常规 EOCD 使用哨兵值。
    zip64_eocd: bool,
    /// 本地头与中央目录是否使用文件级 Zip64 extra（本地写 0xFFFFFFFF 与零值）。
    zip64_file: bool,
    descriptor: Descriptor,
    descriptor_mode: DescriptorMode,
    split: Split,
    twist: Twist,
}

impl Spec {
    /// 基线：Stored 大文件 + Deflate 小文件，普通 EOCD，带签名的 32 位描述符。
    fn baseline() -> Self {
        Self {
            entries: vec![
                EntrySpec::stored("payload.bin", pseudo_random(0x9E37_79B9_7F4A_7C15, BIG_LEN)),
                EntrySpec::deflated("tail.txt", b"NewZip data descriptor tail\n".repeat(512)),
            ],
            zip64_eocd: false,
            zip64_file: false,
            descriptor: Descriptor::Signed32,
            descriptor_mode: DescriptorMode::Full,
            split: Split::BeforeCentralDirectory,
            twist: Twist::default(),
        }
    }
}

/// 已经拼好的虚拟流（不含首卷那 4 字节标记）。
struct Built {
    stream: Vec<u8>,
    split: usize,
    descriptor: Descriptor,
    /// 每个描述符的 (起点, 完整期望长度)。
    descriptor_positions: Vec<(usize, usize)>,
}

/// 一套已经写到磁盘的分卷组。
struct Fixture {
    volumes: Vec<PathBuf>,
    first: PathBuf,
    expected: Vec<(PathBuf, Vec<u8>)>,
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

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    let mut value = [0_u8; 4];
    value.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(value)
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0_u8; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

fn u64_of(value: usize) -> u64 {
    u64::try_from(value).expect("长度必须放进 64 位字段")
}

/// 文件级 Zip64 extra：两个 64 位大小都写零。bit 3 时本地头还无法知道真实
/// 大小，零值是合法写法；真实大小由中央目录和数据描述符给出。
fn local_zip64_zero_extra() -> Vec<u8> {
    let mut extra = Vec::with_capacity(20);
    push_u16(&mut extra, ZIP64_EXTRA);
    push_u16(&mut extra, 16);
    push_u64(&mut extra, 0);
    push_u64(&mut extra, 0);
    extra
}

/// 中央目录的 Zip64 extra：原始大小在前，压缩大小在后。
fn central_zip64_sizes(uncompressed: usize, compressed: usize) -> Vec<u8> {
    let mut extra = Vec::with_capacity(20);
    push_u16(&mut extra, ZIP64_EXTRA);
    push_u16(&mut extra, 16);
    push_u64(&mut extra, u64_of(uncompressed));
    push_u64(&mut extra, u64_of(compressed));
    extra
}

/// 在内存里拼出完整的虚拟流：本地头、数据、描述符、中央目录与尾部记录。
fn build(spec: &Spec) -> Built {
    let mut stream: Vec<u8> = Vec::new();
    let mut locals: Vec<usize> = Vec::with_capacity(spec.entries.len());
    let mut descriptor_positions: Vec<(usize, usize)> = Vec::with_capacity(spec.entries.len());

    for entry in &spec.entries {
        locals.push(stream.len());
        let version = if spec.zip64_file { 45 } else { 20 };
        let flags = spec.twist.local_flags.unwrap_or(DATA_DESCRIPTOR_FLAG);
        let method = if entry.stored { 0 } else { 8 };
        let (compressed_field, uncompressed_field, extra) = if spec.zip64_file {
            (U32_SENTINEL, U32_SENTINEL, local_zip64_zero_extra())
        } else {
            (0, 0, Vec::new())
        };
        let name = entry.name.as_bytes();

        stream.extend_from_slice(b"PK\x03\x04");
        push_u16(&mut stream, version);
        push_u16(&mut stream, flags);
        push_u16(&mut stream, method);
        push_u16(&mut stream, 0);
        push_u16(&mut stream, 0);
        // bit 3：本地头的 CRC 与两个大小字段留空（Zip64 时写哨兵）。
        push_u32(&mut stream, 0);
        push_u32(&mut stream, compressed_field);
        push_u32(&mut stream, uncompressed_field);
        push_u16(
            &mut stream,
            u16::try_from(name.len()).expect("名称长度必须放进 16 位字段"),
        );
        push_u16(
            &mut stream,
            u16::try_from(extra.len()).expect("extra 长度必须放进 16 位字段"),
        );
        stream.extend_from_slice(name);
        stream.extend_from_slice(&extra);
        stream.extend_from_slice(&entry.compressed);

        let start = stream.len();
        let descriptor = spec.descriptor.bytes(
            crc32fast::hash(&entry.raw),
            entry.compressed.len(),
            entry.raw.len(),
        );
        let full = descriptor.len();
        match spec.descriptor_mode {
            DescriptorMode::Full => stream.extend_from_slice(&descriptor),
            DescriptorMode::Omit => {}
            DescriptorMode::Prefix(length) => {
                assert!(length < full, "截断长度必须短于完整描述符");
                stream.extend_from_slice(&descriptor[..length]);
            }
        }
        descriptor_positions.push((start, full));
    }

    let cd_start = stream.len();
    let split = match spec.split {
        Split::BeforeCentralDirectory => cd_start,
        Split::InsideDescriptor { entry, offset } => {
            let (start, full) = descriptor_positions[entry];
            assert!(offset > 0 && offset < full, "切分点必须真正落在描述符内部");
            let split = start.checked_add(offset).expect("描述符切分点不得溢出");
            assert!(split < cd_start, "描述符切分点必须早于中央目录");
            split
        }
    };

    let mut central_positions: Vec<usize> = Vec::with_capacity(spec.entries.len());
    for (index, entry) in spec.entries.iter().enumerate() {
        central_positions.push(stream.len());
        let local = locals[index];
        // 传统写法：磁盘号 + 该磁盘内的相对偏移；首卷从包含标记的卷首算起。
        let (disk, relative) = if local < split {
            (
                0_u16,
                u32::try_from(local + MARKER_LEN).expect("首卷相对偏移必须放进 32 位字段"),
            )
        } else {
            (
                1_u16,
                u32::try_from(local - split).expect("末卷相对偏移必须放进 32 位字段"),
            )
        };
        let flags = spec.twist.central_flags.unwrap_or(DATA_DESCRIPTOR_FLAG);
        let method = if entry.stored { 0 } else { 8 };
        let version = if spec.zip64_file { 45 } else { 20 };
        let (central_compressed, central_uncompressed, extra) = if spec.zip64_file {
            (
                U32_SENTINEL,
                U32_SENTINEL,
                central_zip64_sizes(entry.raw.len(), entry.compressed.len()),
            )
        } else {
            (
                u32::try_from(entry.compressed.len()).expect("压缩大小必须放进 32 位字段"),
                u32::try_from(entry.raw.len()).expect("原始大小必须放进 32 位字段"),
                Vec::new(),
            )
        };
        let name = entry.name.as_bytes();

        stream.extend_from_slice(b"PK\x01\x02");
        push_u16(&mut stream, version);
        push_u16(&mut stream, version);
        push_u16(&mut stream, flags);
        push_u16(&mut stream, method);
        push_u16(&mut stream, 0);
        push_u16(&mut stream, 0);
        push_u32(&mut stream, crc32fast::hash(&entry.raw));
        push_u32(&mut stream, central_compressed);
        push_u32(&mut stream, central_uncompressed);
        push_u16(
            &mut stream,
            u16::try_from(name.len()).expect("名称长度必须放进 16 位字段"),
        );
        push_u16(
            &mut stream,
            u16::try_from(extra.len()).expect("extra 长度必须放进 16 位字段"),
        );
        push_u16(&mut stream, 0);
        push_u16(&mut stream, disk);
        push_u16(&mut stream, 0);
        push_u32(&mut stream, 0);
        push_u32(&mut stream, relative);
        stream.extend_from_slice(name);
        stream.extend_from_slice(&extra);
    }

    let cd_size = stream.len() - cd_start;
    let cd_disk = if cd_start < split { 0_u16 } else { 1_u16 };
    let cd_offset = if cd_disk == 0 {
        cd_start + MARKER_LEN
    } else {
        cd_start - split
    };
    let entries_on_last = central_positions
        .iter()
        .filter(|position| **position >= split)
        .count();
    let entries_total = spec.entries.len();

    if spec.zip64_eocd {
        let record = stream.len();
        stream.extend_from_slice(b"PK\x06\x06");
        push_u64(&mut stream, 44);
        push_u16(&mut stream, 45);
        push_u16(&mut stream, 45);
        push_u32(&mut stream, 1);
        push_u32(&mut stream, u32::from(cd_disk));
        push_u64(&mut stream, u64_of(entries_on_last));
        push_u64(&mut stream, u64_of(entries_total));
        push_u64(&mut stream, u64_of(cd_size));
        push_u64(&mut stream, u64_of(cd_offset));

        stream.extend_from_slice(b"PK\x06\x07");
        push_u32(&mut stream, 1);
        push_u64(
            &mut stream,
            u64_of(record.checked_sub(split).expect("尾部记录必须位于末卷")),
        );
        push_u32(&mut stream, 2);
    }

    // 常规 EOCD：磁盘号一律写末卷真值；Zip64 样本的条目数/尺寸按需写哨兵。
    let sentinel = spec.zip64_eocd && spec.zip64_file;
    let (entries_disk16, entries_total16, cd_size32, cd_offset32) = if sentinel {
        (U16_SENTINEL, U16_SENTINEL, U32_SENTINEL, U32_SENTINEL)
    } else {
        (
            u16::try_from(entries_on_last).expect("条目数必须放进 16 位字段"),
            u16::try_from(entries_total).expect("条目数必须放进 16 位字段"),
            u32::try_from(cd_size).expect("中央目录长度必须放进 32 位字段"),
            u32::try_from(cd_offset).expect("中央目录偏移必须放进 32 位字段"),
        )
    };
    stream.extend_from_slice(b"PK\x05\x06");
    push_u16(&mut stream, 1);
    push_u16(&mut stream, cd_disk);
    push_u16(&mut stream, entries_disk16);
    push_u16(&mut stream, entries_total16);
    push_u32(&mut stream, cd_size32);
    push_u32(&mut stream, cd_offset32);
    push_u16(&mut stream, 0);

    let mut built = Built {
        stream,
        split,
        descriptor: spec.descriptor,
        descriptor_positions,
    };
    if let Some(patch) = spec.twist.patch {
        patch(&mut built);
    }
    built
}

/// 把虚拟流切成 `<stem>.z01`（带标记）与 `<stem>.zip`。
fn write_fixture(root: &Path, spec: Spec) -> Fixture {
    let expected = spec
        .entries
        .iter()
        .map(|entry| (PathBuf::from(entry.name), entry.raw.clone()))
        .collect();
    let built = build(&spec);
    let first = root.join("bundle.z01");
    let last = root.join("bundle.zip");
    let mut head = MARKER.to_vec();
    head.extend_from_slice(&built.stream[..built.split]);
    assert!(head.len() > MARKER_LEN, "首卷必须容得下标记与数据");
    assert!(
        built.stream.len() - built.split >= 22,
        "尾卷必须容得下结束记录"
    );
    let tail = &built.stream[built.split..];
    fs::write(first.as_path(), head.as_slice()).unwrap();
    fs::write(last.as_path(), tail).unwrap();
    Fixture {
        volumes: vec![first.clone(), last],
        first,
        expected,
    }
}

// ---------------------------------------------------------------------------
// 故障注入：就地改写已完成样本的定长字段
// ---------------------------------------------------------------------------

fn descriptor_crc_position(built: &Built, index: usize) -> usize {
    let (start, _) = built.descriptor_positions[index];
    let signature = if built.descriptor.signed() { 4 } else { 0 };
    start + signature
}

fn descriptor_compressed_position(built: &Built, index: usize) -> usize {
    descriptor_crc_position(built, index) + 4
}

fn descriptor_uncompressed_position(built: &Built, index: usize) -> usize {
    let width = if built.descriptor.wide() { 8 } else { 4 };
    descriptor_compressed_position(built, index) + width
}

fn bump_descriptor_size(built: &mut Built, at: usize) {
    if built.descriptor.wide() {
        let value = read_u64(&built.stream, at) + 1;
        poke_u64(&mut built.stream, at, value);
    } else {
        let value = read_u32(&built.stream, at) + 1;
        poke_u32(&mut built.stream, at, value);
    }
}

/// 描述符 CRC 与中央目录不一致。
fn corrupt_descriptor_crc(built: &mut Built) {
    let at = descriptor_crc_position(built, 0);
    let value = read_u32(&built.stream, at) ^ 1;
    poke_u32(&mut built.stream, at, value);
}

/// 描述符压缩大小与中央目录不一致。
fn corrupt_descriptor_compressed_size(built: &mut Built) {
    let at = descriptor_compressed_position(built, 0);
    bump_descriptor_size(built, at);
}

/// 描述符原始大小与中央目录不一致。
fn corrupt_descriptor_uncompressed_size(built: &mut Built) {
    let at = descriptor_uncompressed_position(built, 0);
    bump_descriptor_size(built, at);
}

// ---------------------------------------------------------------------------
// 目录快照与验收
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

/// 目标目录根部是否残留恢复清单。
fn has_manifest(dest: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dest) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with(MANIFEST_PREFIX)
    })
}

/// 成功路径：完整解出、逐字节核对、原卷与清单全部清理。
fn reclaim_and_verify(label: &str, spec: Spec) {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let fixture = write_fixture(root, spec);
    let dest = root.join("out");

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
        .unwrap_or_else(|error| panic!("{label}：带数据描述符的合法传统分卷回收失败: {error:#}"));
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
            .any(|(completed, files, _)| *completed == *files && *files == fixture.expected.len()),
        "{label}：进度应报告全部文件完成"
    );

    for (path, data) in &fixture.expected {
        let actual = fs::read(dest.join(path))
            .unwrap_or_else(|error| panic!("{label}：缺少输出 {}: {error}", path.display()));
        assert_eq!(
            actual.as_slice(),
            data.as_slice(),
            "{label}：输出 {} 与原始数据不一致",
            path.display()
        );
    }
    assert_eq!(
        files_only(&dest),
        fixture.expected,
        "{label}：目标目录内容必须与原始条目一一对应"
    );
    for volume in &fixture.volumes {
        assert!(
            !volume.exists(),
            "{label}：成功后源卷 {} 必须删除",
            volume.display()
        );
    }
    assert!(!has_manifest(&dest), "{label}：成功后恢复清单必须删除");
}

/// 拒绝路径：预检必须报错，源卷字节与目录内容不变，目标目录未被创建。
fn assert_rejected(label: &str, spec: Spec) {
    let temp = tempdir().unwrap();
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
    assert!(outcome.is_err(), "{label}：非法数据描述符必须被预检拒绝");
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

/// 普通 EOCD、带签名的 32 位描述符：大 Stored 文件可回收，Deflate 小文件一并解出。
#[test]
fn plain_zip_with_signed_32bit_descriptors_reclaims() {
    reclaim_and_verify("普通 ZIP + 带签名 32 位描述符", Spec::baseline());
}

/// 普通 EOCD、无签名 32 位描述符。
#[test]
fn plain_zip_with_unsigned_32bit_descriptors_reclaims() {
    let mut spec = Spec::baseline();
    spec.descriptor = Descriptor::Unsigned32;
    reclaim_and_verify("普通 ZIP + 无签名 32 位描述符", spec);
}

/// 仅使用 Zip64 EOCD 与定位记录、文件本身没有 Zip64 extra 时，描述符仍是 32 位。
#[test]
fn zip64_eocd_without_file_extra_keeps_32bit_descriptors() {
    let mut spec = Spec::baseline();
    spec.zip64_eocd = true;
    spec.descriptor = Descriptor::Unsigned32;
    reclaim_and_verify("Zip64 EOCD + 无文件级 extra 的 32 位描述符", spec);
}

/// 本地头写 0xFFFFFFFF 与合法零值 Zip64 extra，中央目录给出真实大小时，描述符
/// 使用带签名的 64 位长度字段。
#[test]
fn zip64_file_extra_uses_signed_64bit_descriptors() {
    let mut spec = Spec::baseline();
    spec.zip64_eocd = true;
    spec.zip64_file = true;
    spec.descriptor = Descriptor::Signed64;
    reclaim_and_verify("文件级 Zip64 extra + 带签名 64 位描述符", spec);
}

/// 同样的文件级 Zip64 extra，无签名 64 位描述符。
#[test]
fn zip64_file_extra_uses_unsigned_64bit_descriptors() {
    let mut spec = Spec::baseline();
    spec.zip64_eocd = true;
    spec.zip64_file = true;
    spec.descriptor = Descriptor::Unsigned64;
    reclaim_and_verify("文件级 Zip64 extra + 无签名 64 位描述符", spec);
}

/// 描述符本身跨过分卷边界，且末卷在描述符之后还有下一条普通条目。
#[test]
fn descriptor_crossing_the_split_with_a_following_entry_reclaims() {
    let mut spec = Spec::baseline();
    spec.descriptor = Descriptor::Unsigned32;
    spec.split = Split::InsideDescriptor {
        entry: 0,
        offset: 5,
    };
    reclaim_and_verify("描述符跨卷且后面仍有普通条目", spec);
}

/// 首次运行在第一个文件完成后被取消，随后从末卷显式续解；已完成输出、原卷与
/// 清单在中断时都保留，续解后全部输出逐字节一致且源卷被清理。
#[test]
fn interrupted_run_resumes_from_the_last_volume() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let fixture = write_fixture(root, Spec::baseline());
    let dest = root.join("out");

    let cancel = AtomicBool::new(false);
    let mut armed = true;
    let outcome = run_volumes(
        &fixture.first,
        &fixture.volumes,
        &dest,
        false,
        &cancel,
        |completed, _, _| {
            if completed > 0 && armed {
                armed = false;
                cancel.store(true, Ordering::SeqCst);
            }
        },
    );
    assert!(outcome.is_err(), "中断后首次运行必须返回错误");
    assert!(
        fixture.volumes.iter().all(|volume| volume.exists()),
        "中断不得删除任何源卷"
    );
    assert!(dest.is_dir(), "中断时必须保留已完成输出与清单");
    assert!(has_manifest(&dest), "中断时必须保留恢复清单");

    let big = fixture
        .expected
        .iter()
        .find(|(path, _)| path.as_path() == Path::new("payload.bin"))
        .expect("夹具必须包含 payload.bin");
    assert_eq!(
        fs::read(dest.join("payload.bin")).unwrap().as_slice(),
        big.1.as_slice(),
        "中断前完成的输出必须完整"
    );

    let last = fixture.volumes.last().unwrap();
    let approved = volume_paths(last).unwrap();
    assert_eq!(
        volume_names(&approved),
        volume_names(&fixture.volumes),
        "从末卷恢复时必须发现完整卷组"
    );

    let resumed_cancel = AtomicBool::new(false);
    run_volumes(last, &approved, &dest, true, &resumed_cancel, |_, _, _| {})
        .unwrap_or_else(|error| panic!("从末卷续解失败: {error:#}"));

    for (path, data) in &fixture.expected {
        let actual = fs::read(dest.join(path))
            .unwrap_or_else(|error| panic!("续解后缺少输出 {}: {error}", path.display()));
        assert_eq!(
            actual.as_slice(),
            data.as_slice(),
            "续解后输出 {} 必须逐字节一致",
            path.display()
        );
    }
    assert_eq!(
        files_only(&dest),
        fixture.expected,
        "续解后目标目录内容必须与原始条目一一对应"
    );
    for volume in &fixture.volumes {
        assert!(
            !volume.exists(),
            "续解成功后源卷 {} 必须删除",
            volume.display()
        );
    }
    assert!(!has_manifest(&dest), "续解成功后恢复清单必须删除");
}

// ---------------------------------------------------------------------------
// 拒绝
// ---------------------------------------------------------------------------

#[test]
fn rejects_a_descriptor_with_a_wrong_crc() {
    let mut spec = Spec::baseline();
    spec.twist.patch = Some(corrupt_descriptor_crc);
    assert_rejected("描述符 CRC 错误", spec);
}

#[test]
fn rejects_a_descriptor_with_a_wrong_size() {
    let mut compressed = Spec::baseline();
    compressed.twist.patch = Some(corrupt_descriptor_compressed_size);
    assert_rejected("描述符压缩大小错误", compressed);

    let mut uncompressed = Spec::baseline();
    uncompressed.twist.patch = Some(corrupt_descriptor_uncompressed_size);
    assert_rejected("描述符原始大小错误", uncompressed);
}

#[test]
fn rejects_a_descriptor_width_that_disagrees_with_the_file_zip64_extra() {
    // 只有 Zip64 容器、没有文件级 extra，却写 64 位描述符：会留下多余的 8 字节
    // 并撞入下一条目。
    let mut too_wide = Spec::baseline();
    too_wide.zip64_eocd = true;
    too_wide.descriptor = Descriptor::Signed64;
    assert_rejected("无文件级 Zip64 extra 却使用 64 位描述符", too_wide);

    // 有文件级 extra，却写 32 位描述符：读取会越过描述符末尾。
    let mut too_narrow = Spec::baseline();
    too_narrow.zip64_eocd = true;
    too_narrow.zip64_file = true;
    too_narrow.descriptor = Descriptor::Unsigned32;
    assert_rejected("有 Zip64 extra 却使用 32 位描述符", too_narrow);
}

#[test]
fn rejects_a_missing_descriptor() {
    let mut spec = Spec::baseline();
    spec.descriptor_mode = DescriptorMode::Omit;
    assert_rejected("bit 3 却缺失描述符", spec);
}

#[test]
fn rejects_a_truncated_descriptor() {
    let mut spec = Spec::baseline();
    // 只写签名和 CRC 的前 3 字节，随后立即是下一条目的本地头。
    spec.descriptor_mode = DescriptorMode::Prefix(7);
    assert_rejected("截断的描述符", spec);
}

#[test]
fn rejects_a_descriptor_that_would_overlap_the_next_local_header() {
    let mut spec = Spec::baseline();
    // 只写签名与 CRC；两个大小字段的位置已经被下一本地头覆盖。
    spec.descriptor_mode = DescriptorMode::Prefix(8);
    assert_rejected("描述符覆盖下一条目的本地头", spec);
}

#[test]
fn rejects_bit3_disagreement_between_local_and_central_headers() {
    let mut central_clear = Spec::baseline();
    central_clear.twist.central_flags = Some(0);
    assert_rejected("中央目录未置位 3，本地头置位", central_clear);

    let mut local_clear = Spec::baseline();
    local_clear.twist.local_flags = Some(0);
    assert_rejected("本地头未置位 3，中央目录置位", local_clear);
}
