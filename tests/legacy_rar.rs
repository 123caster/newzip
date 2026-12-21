//! 旧式 RAR 真实分卷回归：`Rar2.multi.rar` + `Rar2.multi.r00` … `.r05`。
//!
//! 样例来源由 `NEWZIP_V10_FIXTURES` 指向，保持只读；本测试只把各卷复制到
//! 临时目录后操作，绝不改写源卷，也绝不运行压缩包内的任何文件。
//!
//! 独立 `7z l -slt -sccUTF-8` 报告给出的内容基准：
//! * `exe/test.exe`：45056 字节，CRC32 `CFB109C8`
//! * `jpg/test.jpg`：40372 字节，CRC32 `088814E3`
//! * `тест.txt`：15498 字节，CRC32 `9BD160FA`
//! * 共 2 个目录、3 个文件、7 个卷、60623 字节。

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use newzip::{
    Entry, archive_footprint, extract, extract_selected, list, read_entry, stream_entry, test,
};

const FIXTURE_ENV: &str = "NEWZIP_V10_FIXTURES";

const FIRST_VOLUME: &str = "Rar2.multi.rar";
const R00_VOLUME: &str = "Rar2.multi.r00";
const R01_VOLUME: &str = "Rar2.multi.r01";
const R02_VOLUME: &str = "Rar2.multi.r02";
const R03_VOLUME: &str = "Rar2.multi.r03";
const R04_VOLUME: &str = "Rar2.multi.r04";
const R05_VOLUME: &str = "Rar2.multi.r05";
const R06_VOLUME: &str = "Rar2.multi.r06";

const VOLUME_NAMES: [&str; 7] = [
    FIRST_VOLUME,
    R00_VOLUME,
    R01_VOLUME,
    R02_VOLUME,
    R03_VOLUME,
    R04_VOLUME,
    R05_VOLUME,
];

const TOTAL_BYTES: u64 = 60_623;
const VOLUME_COUNT: usize = 7;
const DIR_NAMES: [&str; 2] = ["exe", "jpg"];

#[derive(Clone, Copy, Debug)]
struct FileSpec {
    name: &'static str,
    size: u64,
    crc: u32,
}

const FILE_SPECS: [FileSpec; 3] = [
    FileSpec {
        name: "exe/test.exe",
        size: 45_056,
        crc: 0xCFB1_09C8,
    },
    FileSpec {
        name: "jpg/test.jpg",
        size: 40_372,
        crc: 0x0888_14E3,
    },
    FileSpec {
        name: "тест.txt",
        size: 15_498,
        crc: 0x9BD1_60FA,
    },
];

#[test]
#[ignore = "需要 NEWZIP_V10_FIXTURES 中的旧式 RAR 七卷真实样例"]
fn old_style_rar_multivolume_real_fixture() {
    let Some(source_dir) = fixture_dir() else {
        return;
    };
    let source_volumes = source_volumes(&source_dir);
    let source_before = source_snapshots(&source_volumes);

    let root = tempfile::Builder::new()
        .prefix("newzip-legacy-rar-")
        .tempdir()
        .expect("创建临时目录失败");

    let normal = root.path().join("normal");
    fs::create_dir(&normal).expect("创建正常分卷副本目录失败");
    copy_volumes(&source_volumes, &normal);
    assert_volume_set(&normal);

    for (name, label) in [
        (FIRST_VOLUME, "first"),
        (R00_VOLUME, "r00"),
        (R05_VOLUME, "r05"),
    ] {
        verify_entry_point(&normal.join(name), label, root.path());
    }

    check_structural_negatives(&source_volumes, root.path());
    check_corruption_negatives(&source_volumes, root.path());
    assert_sources_unchanged(&source_before);
}

fn fixture_dir() -> Option<PathBuf> {
    let Some(dir) = std::env::var_os(FIXTURE_ENV) else {
        eprintln!("跳过：未设置 {FIXTURE_ENV}");
        return None;
    };
    let dir = PathBuf::from(dir);
    assert!(dir.is_dir(), "{FIXTURE_ENV} 不是目录: {}", dir.display());
    Some(dir)
}

fn find_fixture(dir: &Path, expected: &str) -> PathBuf {
    let mut matches = Vec::new();
    for entry in fs::read_dir(dir).unwrap_or_else(|error| {
        panic!("无法读取样例目录 {}: {error}", dir.display());
    }) {
        let entry = entry.expect("读取样例目录项失败");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.eq_ignore_ascii_case(expected) {
            matches.push(entry.path());
        }
    }
    assert_eq!(
        matches.len(),
        1,
        "样例目录 {} 中 {expected} 应恰好有一个",
        dir.display()
    );
    matches.pop().expect("样例路径缺失")
}

fn source_volumes(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut volumes = Vec::with_capacity(VOLUME_NAMES.len());
    let mut total = 0_u64;
    for name in VOLUME_NAMES {
        let path = find_fixture(dir, name);
        let meta = fs::symlink_metadata(&path).expect("读取源卷元数据失败");
        assert!(
            meta.file_type().is_file(),
            "源卷 {} 不是普通文件",
            path.display()
        );
        total = total.checked_add(meta.len()).expect("源卷总字节溢出");
        volumes.push((name.to_string(), path));
    }
    assert_eq!(total, TOTAL_BYTES, "源卷合计字节数不符");
    volumes
}

fn copy_volumes(source: &[(String, PathBuf)], target: &Path) {
    assert!(target.is_dir(), "分卷副本目录不存在: {}", target.display());
    for (name, path) in source {
        let bytes = fs::read(path)
            .unwrap_or_else(|error| panic!("读取源卷 {} 失败: {error}", path.display()));
        let dest = target.join(name);
        fs::write(&dest, bytes)
            .unwrap_or_else(|error| panic!("复制分卷到 {} 失败: {error}", dest.display()));
    }
}

fn copy_case(root: &Path, label: &str, source: &[(String, PathBuf)]) -> PathBuf {
    let dir = root.join(label);
    fs::create_dir(&dir).unwrap_or_else(|error| {
        panic!("创建负例目录 {} 失败: {error}", dir.display());
    });
    copy_volumes(source, &dir);
    dir
}

fn assert_volume_set(dir: &Path) {
    let mut names = Vec::new();
    let mut total = 0_u64;
    for entry in fs::read_dir(dir).expect("读取分卷副本目录失败") {
        let entry = entry.expect("读取分卷副本目录项失败");
        assert!(
            entry.file_type().expect("读取文件类型失败").is_file(),
            "分卷副本目录中出现非普通文件: {}",
            entry.path().display()
        );
        names.push(entry.file_name().to_string_lossy().into_owned());
        total = total
            .checked_add(entry.metadata().expect("读取副本元数据失败").len())
            .expect("副本总字节溢出");
    }
    names.sort();
    let mut expected: Vec<String> = VOLUME_NAMES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    expected.sort();
    assert_eq!(names, expected, "分卷副本名称不符");
    assert_eq!(total, TOTAL_BYTES, "分卷副本合计字节数不符");
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceSnapshot {
    len: u64,
    modified: Option<SystemTime>,
    hash: u64,
}

fn source_snapshots(volumes: &[(String, PathBuf)]) -> Vec<(PathBuf, SourceSnapshot)> {
    volumes
        .iter()
        .map(|(_, path)| (path.clone(), snapshot(path)))
        .collect()
}

fn snapshot(path: &Path) -> SourceSnapshot {
    let meta = fs::metadata(path)
        .unwrap_or_else(|error| panic!("读取源卷元数据 {} 失败: {error}", path.display()));
    let bytes =
        fs::read(path).unwrap_or_else(|error| panic!("读取源卷 {} 失败: {error}", path.display()));
    assert_eq!(
        bytes.len() as u64,
        meta.len(),
        "源卷 {} 读取长度与元数据不符",
        path.display()
    );
    SourceSnapshot {
        len: meta.len(),
        modified: meta.modified().ok(),
        hash: content_hash(&bytes),
    }
}

fn content_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn assert_sources_unchanged(snapshots: &[(PathBuf, SourceSnapshot)]) {
    for (path, expected) in snapshots {
        let actual = snapshot(path);
        assert_eq!(
            &actual,
            expected,
            "源卷内容或元数据被改动: {}",
            path.display()
        );
    }
}

fn verify_entry_point(archive: &Path, label: &str, work: &Path) {
    let footprint = archive_footprint(archive)
        .unwrap_or_else(|error| panic!("{label}: archive_footprint 失败: {error:#}"));
    assert_eq!(
        footprint,
        (TOTAL_BYTES, VOLUME_COUNT),
        "{label}: 分卷总字节或卷数不符"
    );

    let entries = list(archive).unwrap_or_else(|error| panic!("{label}: list 失败: {error:#}"));
    assert_listing(&entries, label);
    test(archive).unwrap_or_else(|error| panic!("{label}: test 失败: {error:#}"));

    let all_dest = work.join(format!("{label}-all"));
    extract(archive, &all_dest, 1)
        .unwrap_or_else(|error| panic!("{label}: extract 失败: {error:#}"));
    assert_tree(&all_dest, &DIR_NAMES, &FILE_SPECS);

    for spec in FILE_SPECS {
        let name = spec.name;
        let index = entry_index(&entries, name, label);
        let bytes = read_entry(archive, index, None, spec.size)
            .unwrap_or_else(|error| panic!("{label}: read_entry({name}) 失败: {error:#}"));
        assert_payload(&bytes, &spec, label);

        assert!(
            read_entry(archive, index, None, spec.size - 1).is_err(),
            "{label}: read_entry({name}) 必须在 {} 字节上限处失败",
            spec.size - 1
        );

        let mut bounded = LimitedWriter::new(spec.size);
        stream_entry(archive, index, None, &mut bounded)
            .unwrap_or_else(|error| panic!("{label}: stream_entry({name}) 失败: {error:#}"));
        assert_payload(&bounded.into_inner(), &spec, label);

        let mut too_small = LimitedWriter::new(spec.size - 1);
        assert!(
            stream_entry(archive, index, None, &mut too_small).is_err(),
            "{label}: stream_entry({name}) 必须在 {} 字节上限处失败",
            spec.size - 1
        );
    }

    let selected_dest = work.join(format!("{label}-selected"));
    let selected = [entry_index(&entries, FILE_SPECS[0].name, label)];
    extract_selected(archive, &entries, &selected, &selected_dest, None)
        .unwrap_or_else(|error| panic!("{label}: extract_selected 失败: {error:#}"));
    assert_tree(&selected_dest, &["exe"], &FILE_SPECS[..1]);
}

fn assert_listing(entries: &[Entry], label: &str) {
    let mut names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    names.sort();
    assert_eq!(names, all_paths(), "{label}: 条目路径集合不符");

    for dir in DIR_NAMES {
        let listed = format!("{dir}/");
        let entry = entries
            .iter()
            .find(|entry| entry.name.as_str() == listed.as_str())
            .unwrap_or_else(|| panic!("{label}: 缺少目录条目 {listed}"));
        assert!(entry.is_dir, "{label}: {listed} 应标记为目录");
        assert_eq!(entry.size, 0, "{label}: 目录 {listed} 的大小应为 0");
    }

    for spec in FILE_SPECS {
        let name = spec.name;
        let entry = entries
            .iter()
            .find(|entry| entry.name.as_str() == name)
            .unwrap_or_else(|| panic!("{label}: 缺少文件条目 {name}"));
        assert!(!entry.is_dir, "{label}: {name} 应标记为文件");
        assert_eq!(entry.size, spec.size, "{label}: {name} 的列表大小不符");
    }
}

fn all_paths() -> Vec<String> {
    let mut paths: Vec<String> = DIR_NAMES.iter().map(|dir| format!("{dir}/")).collect();
    paths.extend(FILE_SPECS.iter().map(|spec| spec.name.to_string()));
    paths.sort();
    paths
}

fn entry_index(entries: &[Entry], name: &str, label: &str) -> usize {
    entries
        .iter()
        .position(|entry| entry.name.as_str() == name)
        .unwrap_or_else(|| panic!("{label}: 列表缺少 {name}"))
}

fn assert_tree(root: &Path, dirs: &[&str], files: &[FileSpec]) {
    let mut expected: Vec<String> = dirs.iter().map(|dir| format!("{dir}/")).collect();
    expected.extend(files.iter().map(|spec| spec.name.to_string()));
    expected.sort();
    assert_eq!(
        collect_tree(root),
        expected,
        "解压路径集合不符: {}",
        root.display()
    );

    for dir in dirs {
        let path = root.join(*dir);
        assert!(path.is_dir(), "缺少解压目录: {}", path.display());
    }
    for spec in files {
        assert_file(root, spec);
    }
}

fn collect_tree(root: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    visit_tree(root, root, &mut paths);
    paths.sort();
    paths
}

fn visit_tree(root: &Path, dir: &Path, paths: &mut Vec<String>) {
    for entry in fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("读取解压目录 {} 失败: {error}", dir.display()))
    {
        let entry = entry.expect("读取解压目录项失败");
        let path = entry.path();
        let file_type = entry.file_type().expect("读取解压条目类型失败");
        let relative = path
            .strip_prefix(root)
            .expect("解压条目不在目标目录内")
            .to_string_lossy()
            .replace('\\', "/");
        if file_type.is_dir() {
            paths.push(format!("{relative}/"));
            visit_tree(root, &path, paths);
        } else {
            assert!(
                file_type.is_file(),
                "解压结果含非普通文件: {}",
                path.display()
            );
            paths.push(relative);
        }
    }
}

fn assert_file(root: &Path, spec: &FileSpec) {
    let path = root.join(spec.name);
    let bytes = fs::read(&path)
        .unwrap_or_else(|error| panic!("读取解压文件 {} 失败: {error}", path.display()));
    assert_payload(&bytes, spec, "解压结果");
}

fn assert_payload(bytes: &[u8], spec: &FileSpec, context: &str) {
    let name = spec.name;
    assert_eq!(
        bytes.len() as u64,
        spec.size,
        "{context}: {name} 的大小不符"
    );
    assert_eq!(crc32(bytes), spec.crc, "{context}: {name} 的 CRC32 不符");
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

struct LimitedWriter {
    data: Vec<u8>,
    limit: usize,
}

impl LimitedWriter {
    fn new(limit: u64) -> Self {
        Self {
            data: Vec::new(),
            limit: usize::try_from(limit).expect("条目上限超出本机 usize 范围"),
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.data
    }
}

impl Write for LimitedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.data.len());
        if buf.len() > remaining {
            return Err(io::Error::other("条目数据超过测试上限"));
        }
        self.data.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check_structural_negatives(source: &[(String, PathBuf)], root: &Path) {
    let case = copy_case(root, "missing-first", source);
    fs::remove_file(case.join(FIRST_VOLUME)).expect("删除首卷副本失败");
    reject_structural(&case.join(R00_VOLUME), &case, "缺首卷");

    let case = copy_case(root, "missing-middle", source);
    fs::remove_file(case.join(R02_VOLUME)).expect("删除中间卷副本失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "缺中间卷");

    let case = copy_case(root, "missing-tail", source);
    fs::remove_file(case.join(R05_VOLUME)).expect("删除尾卷副本失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "缺尾卷");

    let case = copy_case(root, "extra-tail", source);
    fs::write(
        case.join(R06_VOLUME),
        fs::read(case.join(R05_VOLUME)).expect("读取尾卷副本失败"),
    )
    .expect("写入尾后额外卷失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "尾后多一卷");

    let case = copy_case(root, "broken-signature", source);
    let first = case.join(FIRST_VOLUME);
    let mut bytes = fs::read(&first).expect("读取首卷副本失败");
    bytes[..7].fill(0);
    fs::write(&first, bytes).expect("破坏首卷签名失败");
    reject_structural(&first, &case, "首卷签名破坏");

    let case = copy_case(root, "replaced-signature", source);
    fs::write(case.join(R03_VOLUME), b"NOT-A-RAR-VOLUME").expect("替换中间卷副本失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "中间卷签名替换");

    let case = copy_case(root, "directory-volume", source);
    fs::remove_file(case.join(R03_VOLUME)).expect("删除待替换卷副本失败");
    fs::create_dir(case.join(R03_VOLUME)).expect("以目录代替分卷失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "目录代卷");

    let case = copy_case(root, "truncated-tail", source);
    let tail = case.join(R05_VOLUME);
    let mut bytes = fs::read(&tail).expect("读取尾卷副本失败");
    bytes.truncate(bytes.len() / 2);
    fs::write(&tail, bytes).expect("截断尾卷副本失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "尾卷截断");

    let case = copy_case(root, "truncated-middle-one-byte", source);
    let middle = case.join(R02_VOLUME);
    let mut bytes = fs::read(&middle).expect("读取中间卷副本失败");
    let original_len = bytes.len();
    assert!(original_len > 1, "中间卷副本过短，无法截短一字节");
    bytes.truncate(original_len - 1);
    fs::write(&middle, bytes).expect("截短中间卷副本失败");
    reject_structural(&case.join(FIRST_VOLUME), &case, "中间卷末尾截短一字节");
}

fn reject_structural(archive: &Path, case: &Path, label: &str) {
    assert!(list(archive).is_err(), "{label}: list 必须拒绝结构错误");
    assert!(test(archive).is_err(), "{label}: test 必须拒绝结构错误");
    let dest = case.join("out");
    assert!(
        extract(archive, &dest, 1).is_err(),
        "{label}: extract 必须拒绝结构错误"
    );
    assert_no_output(case, &dest, label);
}

fn check_corruption_negatives(source: &[(String, PathBuf)], root: &Path) {
    let case = copy_case(root, "changed-payload", source);
    let target = case.join(R03_VOLUME);
    let mut bytes = fs::read(&target).expect("读取待改动的中间卷失败");
    let offset = bytes.len() / 2;
    bytes[offset] ^= 0xFF;
    fs::write(&target, bytes).expect("改写中间卷 payload 失败");
    reject_test_and_extract(&case.join(FIRST_VOLUME), &case, "中间卷 payload 改动");

    let case = copy_case(root, "swapped-volumes", source);
    let temporary = case.join("swap.tmp");
    fs::rename(case.join(R01_VOLUME), &temporary).expect("暂存第一卷副本失败");
    fs::rename(case.join(R02_VOLUME), case.join(R01_VOLUME)).expect("交换第二卷副本失败");
    fs::rename(&temporary, case.join(R02_VOLUME)).expect("交换第一卷副本失败");
    reject_test_and_extract(&case.join(FIRST_VOLUME), &case, "相邻中间卷交换");
}

fn reject_test_and_extract(archive: &Path, case: &Path, label: &str) {
    assert!(test(archive).is_err(), "{label}: test 必须失败");
    let dest = case.join("out");
    assert!(
        extract(archive, &dest, 1).is_err(),
        "{label}: extract 必须失败"
    );
    assert_no_output(case, &dest, label);
}

fn assert_no_output(case: &Path, dest: &Path, label: &str) {
    assert!(
        !dest.exists(),
        "{label}: 失败后不应创建目标目录 {}",
        dest.display()
    );
    for entry in fs::read_dir(case).expect("读取负例目录失败") {
        let entry = entry.expect("读取负例目录项失败");
        let name = entry.file_name();
        assert!(
            !name.to_string_lossy().starts_with(".newzip-7z-"),
            "{label}: 失败后残留临时解压目录"
        );
    }
}
