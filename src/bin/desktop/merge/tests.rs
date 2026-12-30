//! 合并面板的单元测试：比对、策略、回滚与来源保护。

use super::*;

use std::sync::atomic::AtomicBool;

/// 建一个暂存目录，按 `(相对路径, 内容)` 写入文件。
fn stage(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (rel, content) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    dir
}

fn item(rel: &str, policy: Policy, verdict: TimeVerdict) -> Item {
    Item {
        rel: PathBuf::from(rel),
        policy,
        verdict,
        sig: None,
        archive_time: None,
        target_time: None,
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// 文件的 `Zone.Identifier` 备用数据流路径；用于给源包造下载来源标记。
fn ads_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(":Zone.Identifier");
    PathBuf::from(os)
}

fn stamp(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

#[test]
fn nested_merge_publishes_new_files_and_dirs() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[("a/b/c.txt", "深"), ("a/d.txt", "浅"), ("root.txt", "根")]);
    let archive = dest.path().join("待合并.zip");
    fs::write(&archive, b"not used by commit").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[],
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(report.published, 3);
    assert_eq!(read(&dest.path().join("a/b/c.txt")), "深");
    assert_eq!(read(&dest.path().join("a/d.txt")), "浅");
    assert_eq!(read(&dest.path().join("root.txt")), "根");
}

#[test]
fn empty_directories_are_merged_and_nested_ones_too() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[("root.txt", "根")]);
    fs::create_dir_all(staging.path().join("空/更空/最深")).unwrap();
    fs::create_dir_all(staging.path().join("有内容/子空")).unwrap();
    fs::write(staging.path().join("有内容/a.txt"), "内容").unwrap();
    // 暂存里没有任何同名冲突，整批都是新增。
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[],
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert!(dest.path().join("空/更空/最深").is_dir(), "空目录必须合并");
    assert!(dest.path().join("有内容/子空").is_dir());
    assert_eq!(read(&dest.path().join("有内容/a.txt")), "内容");
}

#[test]
fn cancelled_commit_creates_no_empty_directories() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[]);
    fs::create_dir_all(staging.path().join("新/空")).unwrap();
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[],
        &AtomicBool::new(true),
    );

    assert!(report.cancelled, "{:?}", report.lines);
    assert!(!dest.path().join("新").exists(), "取消后不得留下新建目录");
}

#[test]
fn failure_removes_directories_created_for_empty_dirs() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("zzz"), "挡路").unwrap();
    let staging = stage(&[("zzz/b.txt", "新")]);
    // 目录按名称排序先于挡路项处理：这个空目录已建成后才轮到失败项。
    fs::create_dir_all(staging.path().join("aaa/空")).unwrap();
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[],
        &AtomicBool::new(false),
    );

    assert!(!report.ok, "{:?}", report.lines);
    assert_eq!(read(&dest.path().join("zzz")), "挡路");
    assert!(
        !dest.path().join("aaa").exists(),
        "失败回滚必须清理为目录新建的内容：{:?}",
        report.lines
    );
}

#[test]
fn directory_conflicts_are_rejected_before_creating_anything() {
    let work = tempfile::tempdir().unwrap();
    let archive = work.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    // 目标里同名位置是文件，暂存里是目录：拒绝，且不创建目标内容。
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("空槽"), "挡路").unwrap();
    let staging = stage(&[]);
    fs::create_dir_all(staging.path().join("空槽")).unwrap();

    let message = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(message.contains("类型冲突"), "{message}");
    assert_eq!(read(&dest.path().join("空槽")), "挡路");

    // 嵌套的目录链中途被文件挡路，同样在预览阶段拒绝。
    let nested = tempfile::tempdir().unwrap();
    fs::write(nested.path().join("甲"), "挡路").unwrap();
    let nested_staging = stage(&[]);
    fs::create_dir_all(nested_staging.path().join("甲/乙/丙")).unwrap();
    let message = build_plan(&archive, nested_staging.path(), nested.path()).unwrap_err();
    assert!(message.contains("类型冲突"), "{message}");

    // 提交阶段也不得跟随同名文件创建目录。
    let report = commit(
        &archive,
        nested.path(),
        nested_staging.path(),
        &[],
        &AtomicBool::new(false),
    );
    assert!(!report.ok);
    assert_eq!(read(&nested.path().join("甲")), "挡路");
    assert!(!nested.path().join("甲/乙").exists());
}

#[test]
fn skip_policy_leaves_target_untouched() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    let staging = stage(&[("a.txt", "新")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[item("a.txt", Policy::Skip, TimeVerdict::Unknown)],
        &AtomicBool::new(false),
    );

    assert!(report.ok);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.published, 0);
    assert_eq!(read(&dest.path().join("a.txt")), "旧");
}

#[test]
fn number_policy_keeps_both_copies() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    let staging = stage(&[("a.txt", "新")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[item("a.txt", Policy::Number, TimeVerdict::Unknown)],
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(report.numbered, 1);
    assert_eq!(read(&dest.path().join("a.txt")), "旧");
    assert_eq!(read(&dest.path().join("a (2).txt")), "新");
}

#[test]
fn overwrite_policy_replaces_and_clears_backup() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    let staging = stage(&[("a.txt", "新")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();
    let sig = Sig::of(&fs::metadata(dest.path().join("a.txt")).unwrap());

    let mut entry = item("a.txt", Policy::Overwrite, TimeVerdict::Unknown);
    entry.sig = Some(sig);
    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[entry],
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(report.replaced, 1);
    assert_eq!(read(&dest.path().join("a.txt")), "新");
    assert!(
        !fs::read_dir(dest.path())
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains("merge-backup")),
        "成功后不应留下备份目录"
    );
}

#[test]
fn newer_policy_honours_archive_and_unknown_times() {
    let dest = tempfile::tempdir().unwrap();
    for name in ["newer.txt", "older.txt", "unknown.txt"] {
        fs::write(dest.path().join(name), "旧").unwrap();
    }
    let staging = stage(&[
        ("newer.txt", "新"),
        ("older.txt", "新"),
        ("unknown.txt", "新"),
    ]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let items = [
        item("newer.txt", Policy::Newer, TimeVerdict::ArchiveNewer),
        item("older.txt", Policy::Newer, TimeVerdict::NotNewer),
        item("unknown.txt", Policy::Newer, TimeVerdict::Unknown),
    ];
    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &items,
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(read(&dest.path().join("newer.txt")), "新");
    assert_eq!(read(&dest.path().join("older.txt")), "旧");
    assert_eq!(read(&dest.path().join("unknown.txt")), "旧");
    assert_eq!(report.unknown_time_skipped, 1);
    assert_eq!(report.skipped, 1);
}

#[test]
fn verdict_requires_trustworthy_archive_time() {
    assert_eq!(
        verdict_of(Some(stamp(200)), Some(stamp(100))),
        TimeVerdict::ArchiveNewer
    );
    assert_eq!(
        verdict_of(Some(stamp(100)), Some(stamp(100))),
        TimeVerdict::NotNewer
    );
    assert_eq!(
        verdict_of(Some(stamp(50)), Some(stamp(100))),
        TimeVerdict::NotNewer
    );
    assert_eq!(verdict_of(None, Some(stamp(1))), TimeVerdict::Unknown);
    assert_eq!(verdict_of(Some(stamp(1)), None), TimeVerdict::Unknown);
}

#[test]
fn type_conflicts_are_rejected_before_writing() {
    let dest = tempfile::tempdir().unwrap();
    fs::create_dir_all(dest.path().join("a.txt")).unwrap();
    let staging = stage(&[("a.txt", "x")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let plan = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(plan.contains("类型冲突"), "{plan}");

    // 目标里同名位置是文件、暂存里却需要目录：同样拒绝。
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("sub"), "挡路").unwrap();
    let staging = stage(&[("sub/b.txt", "x")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();
    let plan = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(plan.contains("类型冲突"), "{plan}");
}

#[test]
fn archive_itself_is_never_a_merge_target() {
    let dest = tempfile::tempdir().unwrap();
    let archive = dest.path().join("原包.zip");
    fs::write(&archive, "原始压缩包").unwrap();
    let staging = stage(&[("原包.zip", "冒名内容")]);

    let plan = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(plan.contains("原压缩包"), "{plan}");
    assert_eq!(read(&archive), "原始压缩包");
}

#[test]
fn sibling_volume_of_the_source_is_never_a_merge_target() {
    // 真实目标是同族的另一卷：ZIP 主文件 + .z01。
    let dest = tempfile::tempdir().unwrap();
    let archive = dest.path().join("a.zip");
    fs::write(&archive, "主卷").unwrap();
    let volume = dest.path().join("a.z01");
    fs::write(&volume, "分卷").unwrap();
    let staging = stage(&[("a.z01", "冒名内容")]);

    let message = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(message.contains("分卷"), "{message}");
    assert_eq!(read(&volume), "分卷");

    // 从非首卷进入：归档是 a.7z.002，同族另一卷 a.7z.001。
    let dest = tempfile::tempdir().unwrap();
    let volume = dest.path().join("a.7z.001");
    fs::write(&volume, "首卷").unwrap();
    let archive = dest.path().join("a.7z.002");
    fs::write(&archive, "次卷").unwrap();
    let staging = stage(&[("a.7z.001", "冒名内容")]);

    let message = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(message.contains("分卷"), "{message}");
    assert_eq!(read(&volume), "首卷");

    // 旧式 RAR：归档 a.rar，分卷 a.r00。
    let dest = tempfile::tempdir().unwrap();
    let archive = dest.path().join("a.rar");
    fs::write(&archive, "主卷").unwrap();
    let volume = dest.path().join("a.r00");
    fs::write(&volume, "分卷").unwrap();
    let staging = stage(&[("a.r00", "冒名内容")]);

    let message = build_plan(&archive, staging.path(), dest.path()).unwrap_err();
    assert!(message.contains("分卷"), "{message}");
    assert_eq!(read(&volume), "分卷");
}

#[test]
fn different_base_name_is_not_treated_as_a_volume() {
    let dest = tempfile::tempdir().unwrap();
    let archive = dest.path().join("a.zip");
    fs::write(&archive, "主卷").unwrap();
    fs::write(dest.path().join("b.z01"), "别人的分卷").unwrap();
    fs::write(dest.path().join("a.zip.bak"), "别人的备份").unwrap();
    let staging = stage(&[("b.z01", "内容"), ("a.zip.bak", "备份内容")]);

    let plan = build_plan(&archive, staging.path(), dest.path()).unwrap();
    assert_eq!(
        plan.conflicts.len(),
        2,
        "不同基名的文件只能算普通冲突：{:?}",
        plan.conflicts
    );
}

#[test]
fn preview_changes_stop_before_replacing() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    let staging = stage(&[("a.txt", "新")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();
    let stale = Sig::of(&fs::metadata(dest.path().join("a.txt")).unwrap());
    // 预览之后目标被改动。
    std::thread::sleep(Duration::from_millis(20));
    fs::write(dest.path().join("a.txt"), "预览后被改动").unwrap();

    let mut entry = item("a.txt", Policy::Overwrite, TimeVerdict::Unknown);
    entry.sig = Some(stale);
    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[entry],
        &AtomicBool::new(false),
    );

    assert!(!report.ok);
    assert_eq!(read(&dest.path().join("a.txt")), "预览后被改动");
    assert!(
        report.lines.iter().any(|line| line.contains("变化")),
        "{:?}",
        report.lines
    );
}

#[test]
fn deleted_target_after_preview_fails_and_is_not_recreated() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    let staging = stage(&[("a.txt", "新")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    // 预览：目标里已有同名文件，冲突项带上当时的指纹。
    let mut plan = build_plan(&archive, staging.path(), dest.path()).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    plan.conflicts[0].policy = Policy::Overwrite;
    let items = plan.conflicts;

    // 预览之后目标文件被删除。
    fs::remove_file(dest.path().join("a.txt")).unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &items,
        &AtomicBool::new(false),
    );

    assert!(!report.ok, "{:?}", report.lines);
    assert_eq!(report.published, 0, "不得写入任何内容");
    assert!(
        !dest.path().join("a.txt").exists(),
        "预览后被删除的目标不得被重建"
    );
    assert!(
        report.lines.iter().any(|line| line.contains("a.txt")),
        "应指出是哪一个目标文件：{:?}",
        report.lines
    );
    assert!(
        report.lines.iter().any(|line| {
            line.contains("删除")
                || line.contains("消失")
                || line.contains("已停止")
                || line.contains("变化")
        }),
        "应说明失败原因：{:?}",
        report.lines
    );
}

#[test]
fn same_name_file_created_after_preview_is_not_overwritten() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[("b.txt", "来自暂存")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    // 预览：目标里还没有这个文件，属于直接写入的新文件。
    let plan = build_plan(&archive, staging.path(), dest.path()).unwrap();
    assert_eq!(plan.new_count, 1);
    assert!(plan.conflicts.is_empty());

    // 预览之后有人在目标目录里新建了同名文件。
    fs::write(dest.path().join("b.txt"), "外部新建").unwrap();

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &plan.conflicts,
        &AtomicBool::new(false),
    );

    assert!(!report.ok, "{:?}", report.lines);
    assert_eq!(report.published, 0, "不得写入任何内容");
    assert_eq!(
        read(&dest.path().join("b.txt")),
        "外部新建",
        "预览后出现的同名文件不得被覆盖"
    );
}

#[test]
fn numbering_does_not_take_names_of_the_same_batch() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "目标旧").unwrap();
    // 暂存里同时有 a.txt 和 a (2).txt。
    let staging = stage(&[("a.txt", "暂存新"), ("a (2).txt", "暂存第二个")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let mut numbered = item("a.txt", Policy::Number, TimeVerdict::Unknown);
    numbered.sig = Some(Sig::of(&fs::metadata(dest.path().join("a.txt")).unwrap()));

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[numbered],
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(report.numbered, 1);
    assert_eq!(report.published, 2);
    assert_eq!(read(&dest.path().join("a.txt")), "目标旧");
    assert_eq!(
        read(&dest.path().join("a (2).txt")),
        "暂存第二个",
        "同名批次里的文件应照原名写出"
    );
    assert_eq!(
        read(&dest.path().join("a (3).txt")),
        "暂存新",
        "自动编号不得抢占同批即将写出的名称"
    );
}

#[test]
fn mid_commit_failure_rolls_back_earlier_files() {
    let dest = tempfile::tempdir().unwrap();
    let target = dest.path().join("a.txt");
    fs::write(&target, "旧").unwrap();
    let original_mtime = stamp(1_600_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(original_mtime)
        .unwrap();
    let sig = Sig::of(&fs::metadata(&target).unwrap());

    let staging = stage(&[("a.txt", "新"), ("z.txt", "新")]);
    // 暂存里的空目录不应在目标中残留。
    fs::create_dir_all(staging.path().join("empty/deep")).unwrap();
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();
    // 冲突清单只有 a.txt；z.txt 在预览之后由外部写入目标，按文件名排序发布到它时才失败。
    fs::write(dest.path().join("z.txt"), "外部").unwrap();

    let mut first = item("a.txt", Policy::Overwrite, TimeVerdict::Unknown);
    first.sig = Some(sig);
    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[first],
        &AtomicBool::new(false),
    );

    assert!(!report.ok);
    assert_eq!(report.published, 1, "{:?}", report.lines);
    assert!(
        report
            .lines
            .iter()
            .any(|line| line.contains("预览后") || line.contains("已回滚")),
        "{:?}",
        report.lines
    );
    assert_eq!(read(&target), "旧", "被覆盖的文件必须还原");
    assert_eq!(
        fs::metadata(&target).unwrap().modified().unwrap(),
        original_mtime,
        "被覆盖的文件必须还原原来的修改时间"
    );
    assert_eq!(read(&dest.path().join("z.txt")), "外部");
    assert!(
        !dest.path().join("empty").exists(),
        "本次新建的空目录必须清理"
    );
}

#[test]
fn cancelled_commit_writes_nothing() {
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    let staging = stage(&[("a.txt", "新")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();
    let mut entry = item("a.txt", Policy::Overwrite, TimeVerdict::Unknown);
    entry.sig = Some(Sig::of(&fs::metadata(dest.path().join("a.txt")).unwrap()));

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[entry],
        &AtomicBool::new(true),
    );

    assert!(!report.ok);
    assert!(report.cancelled);
    assert_eq!(read(&dest.path().join("a.txt")), "旧");
}

#[test]
fn real_zip_merge_keeps_the_source_archive() {
    let work = tempfile::tempdir().unwrap();
    let input = work.path().join("输入");
    fs::create_dir_all(input.join("子目录")).unwrap();
    fs::write(input.join("子目录/新.txt"), "来自压缩包").unwrap();
    fs::write(input.join("冲突.txt"), "压缩包版本").unwrap();
    let archive = work.path().join("包.zip");
    newzip::create(&archive, &input).unwrap();
    let before = fs::read(&archive).unwrap();

    let dest = work.path().join("目标");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("冲突.txt"), "目标版本").unwrap();

    let staging = stage(&[]);
    newzip::extract_with_password(&archive, &staging.path().join("payload"), 2, None).unwrap();
    let plan = build_plan(&archive, &staging.path().join("payload"), &dest).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.new_count, 1);
    assert_eq!(plan.conflicts[0].rel, PathBuf::from("冲突.txt"));
    assert_eq!(plan.conflicts[0].policy, Policy::Skip, "默认跳过");

    let items: Vec<Item> = plan
        .conflicts
        .iter()
        .map(|item| Item {
            policy: Policy::Number,
            ..item.clone()
        })
        .collect();
    let report = commit(
        &archive,
        &dest,
        &staging.path().join("payload"),
        &items,
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(read(&dest.join("冲突.txt")), "目标版本");
    assert_eq!(read(&dest.join("冲突 (2).txt")), "压缩包版本");
    assert_eq!(read(&dest.join("子目录/新.txt")), "来自压缩包");
    assert_eq!(fs::read(&archive).unwrap(), before, "原压缩包不得被改动");
}

#[test]
fn archive_times_only_come_from_zip() {
    let work = tempfile::tempdir().unwrap();
    let input = work.path().join("a.txt");
    fs::write(&input, "x").unwrap();
    let archive = work.path().join("a.zip");
    newzip::create(&archive, &input).unwrap();
    let times = archive_times(&archive).expect("ZIP 应能读出时间");
    assert!(times.contains_key("a.txt"), "{times:?}");

    let other = work.path().join("b.bin");
    fs::write(&other, b"not a zip").unwrap();
    assert!(archive_times(&other).is_none(), "非 ZIP 必须按未知处理");
}

#[test]
fn merge_marks_only_the_files_it_published() {
    const MARKER: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=http://example.invalid/a.zip\r\n";

    let work = tempfile::tempdir().unwrap();
    let input = work.path().join("输入");
    fs::create_dir_all(&input).unwrap();
    fs::write(input.join("新.txt"), "来自压缩包").unwrap();
    fs::write(input.join("冲突.txt"), "压缩包版本").unwrap();
    let archive = work.path().join("包.zip");
    newzip::create(&archive, &input).unwrap();
    // 源包带下载来源标记。
    fs::write(ads_path(&archive), MARKER).unwrap();

    let dest = work.path().join("目标");
    fs::create_dir_all(&dest).unwrap();
    // 目标里已有用户自己的文件：本次合并不得给它加标记。
    fs::write(dest.join("冲突.txt"), "目标版本").unwrap();
    fs::write(dest.join("用户自己.txt"), "别动我").unwrap();

    let staging = stage(&[]);
    newzip::extract_with_password(&archive, &staging.path().join("payload"), 2, None).unwrap();
    let plan = build_plan(&archive, &staging.path().join("payload"), &dest).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    // 冲突项选择「跳过」：它不属于本次发布，不该被标记。
    let report = commit(
        &archive,
        &dest,
        &staging.path().join("payload"),
        &plan.conflicts,
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(report.published, 1, "只发布了新文件");
    assert_eq!(report.zone_applied, 1, "只标记本次发布的文件");
    assert!(
        newzip::zone::zone_of(&dest.join("新.txt")).is_some(),
        "本次发布的文件必须带上来源标记"
    );
    assert!(
        newzip::zone::zone_of(&dest.join("冲突.txt")).is_none(),
        "被跳过的冲突文件不得被标记"
    );
    assert!(
        newzip::zone::zone_of(&dest.join("用户自己.txt")).is_none(),
        "目标里原有的用户文件不得被标记"
    );
}

#[test]
fn merge_without_a_source_marker_marks_nothing() {
    let work = tempfile::tempdir().unwrap();
    let input = work.path().join("输入.txt");
    fs::write(&input, "内容").unwrap();
    let archive = work.path().join("包.zip");
    newzip::create(&archive, &input).unwrap();

    let dest = work.path().join("目标");
    fs::create_dir_all(&dest).unwrap();
    let staging = stage(&[]);
    newzip::extract_with_password(&archive, &staging.path().join("payload"), 2, None).unwrap();

    let report = commit(
        &archive,
        &dest,
        &staging.path().join("payload"),
        &[],
        &AtomicBool::new(false),
    );

    assert!(report.ok, "{:?}", report.lines);
    assert_eq!(report.zone_applied, 0);
    assert!(newzip::zone::zone_of(&dest.join("输入.txt")).is_none());
}

#[test]
fn path_escape_is_refused() {
    assert!(check_rel(Path::new("a/b.txt")).is_ok());
    assert!(check_rel(Path::new("../a")).is_err());
    assert!(check_rel(Path::new("a/../../b")).is_err());
    assert!(check_rel(Path::new("")).is_err());
}

#[test]
fn volume_names_are_protected() {
    assert!(looks_like_volume_of("包.zip", "包.zip"));
    assert!(looks_like_volume_of("包.zip", "包.zip.001"));
    assert!(looks_like_volume_of("包.zip", "包.zip.z01"));
    assert!(looks_like_volume_of("包.part1.rar", "包.part2.rar"));
    assert!(!looks_like_volume_of("包.zip", "其它.zip"));
    assert!(!looks_like_volume_of("包.zip", "包.zip.bak"));
}

#[test]
fn volume_names_cover_real_split_schemes() {
    // ZIP 分卷：a.zip 与 a.z01 互为同族，双向都成立。
    assert!(looks_like_volume_of("a.zip", "a.z01"));
    assert!(looks_like_volume_of("a.z01", "a.zip"));
    assert!(looks_like_volume_of("a.z01", "a.z02"));
    // 7z 分卷：a.7z.001 与 a.7z.002 互为同族。
    assert!(looks_like_volume_of("a.7z.001", "a.7z.002"));
    assert!(looks_like_volume_of("a.7z.002", "a.7z.001"));
    assert!(looks_like_volume_of("a.7z", "a.7z.002"));
    // 旧式 RAR 分卷：a.rar、a.r00、a.r01 同族。
    assert!(looks_like_volume_of("a.rar", "a.r00"));
    assert!(looks_like_volume_of("a.r00", "a.rar"));
    assert!(looks_like_volume_of("a.r01", "a.r00"));
    // 大小写不敏感。
    assert!(looks_like_volume_of("A.ZIP", "a.z01"));

    // 不同基名、不同族一律不得误匹配。
    assert!(!looks_like_volume_of("a.zip", "b.z01"));
    assert!(!looks_like_volume_of("a.7z.001", "b.7z.002"));
    assert!(!looks_like_volume_of("a.rar", "b.r00"));
    assert!(!looks_like_volume_of("a.zip", "a.7z.001"));
    assert!(!looks_like_volume_of("a.7z.001", "a.zip"));
    // 以数字结尾但不是分卷（没有归档扩展名）。
    assert!(!looks_like_volume_of("报告.2024", "报告.2025"));
    assert!(!looks_like_volume_of("a.part1.rar", "a.part2.zip"));
}

#[test]
fn time_helpers_roundtrip() {
    let days = days_from_civil(2026, 12, 22);
    assert_eq!(civil_from_days(days), (2026, 12, 22));
    let time = system_from_fields(2026, 12, 22, 8, 30, 0).unwrap();
    assert_eq!(time, stamp(days as u64 * 86_400 + 8 * 3600 + 30 * 60));
    assert_eq!(format_stamp(Some(time)), "2026-12-22 08:30 UTC".to_owned());
    assert_eq!(format_stamp(None), "未知");
}

#[test]
fn zip_stamp_parsing_rejects_invalid_fields() {
    assert_eq!(
        parse_stamp("2026-12-22 08:30:05"),
        Some((2026, 12, 22, 8, 30, 5))
    );
    assert_eq!(
        parse_stamp("2026-12-22T08:30:05"),
        Some((2026, 12, 22, 8, 30, 5))
    );
    assert_eq!(parse_stamp("garbage"), None);
    assert!(!valid_dos_fields(1979, 1, 1, 0, 0, 0));
    assert!(!valid_dos_fields(2026, 13, 1, 0, 0, 0));
    assert!(!valid_dos_fields(2026, 1, 1, 24, 0, 0));
    assert!(valid_dos_fields(1980, 1, 1, 0, 0, 0));
}

#[test]
fn free_name_skips_taken_numbers() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[]);
    fs::write(dest.path().join("a.txt"), "").unwrap();
    fs::write(dest.path().join("a (2).txt"), "").unwrap();
    assert_eq!(
        free_name(dest.path(), staging.path(), Path::new("a.txt")).unwrap(),
        PathBuf::from("a (3).txt")
    );
    assert_eq!(
        free_name(dest.path(), staging.path(), Path::new("无冲突.txt")).unwrap(),
        PathBuf::from("无冲突 (2).txt")
    );
}

#[test]
fn free_name_avoids_names_already_present_in_staging() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[("a (2).txt", "暂存文件")]);
    fs::write(dest.path().join("a.txt"), "旧").unwrap();
    assert_eq!(
        free_name(dest.path(), staging.path(), Path::new("a.txt")).unwrap(),
        PathBuf::from("a (3).txt"),
        "暂存里已有的文件也必须在编号时避开"
    );

    // 暂存里的目录同样占用名字。
    fs::create_dir_all(staging.path().join("子/a (2).txt")).unwrap();
    assert_eq!(
        free_name(dest.path(), staging.path(), Path::new("子/a.txt")).unwrap(),
        PathBuf::from("子/a (3).txt"),
        "暂存里已有的目录也必须在编号时避开"
    );
}

#[test]
fn dest_must_be_a_real_directory() {
    let dir = tempfile::tempdir().unwrap();
    assert!(check_dest_dir(dir.path()).is_ok());
    let file = dir.path().join("a.txt");
    fs::write(&file, "x").unwrap();
    assert!(check_dest_dir(&file).is_err());
    assert!(check_dest_dir(&dir.path().join("缺失")).is_err());
}

#[test]
fn open_records_request_without_touching_disk() {
    let work = tempfile::tempdir().unwrap();
    let mut merge = Merge::default();
    assert!(!merge.active());
    merge.open(work.path().join("a.zip"), work.path().to_path_buf());
    assert!(merge.active());
    assert_eq!(
        fs::read_dir(work.path()).unwrap().count(),
        0,
        "登记请求不得创建暂存目录或其它文件"
    );
}

#[test]
fn rollback_keeps_the_original_write_time() {
    let dest = tempfile::tempdir().unwrap();
    let target = dest.path().join("a.txt");
    let backup_root = dest.path().join(".newzip-merge-backup-测试");
    fs::create_dir(&backup_root).unwrap();
    let backup = backup_root.join("000000");

    // 备份就是被替换的原文件：内容与最后写入时间都属于它。
    fs::write(&backup, "旧").unwrap();
    let original = stamp(1_600_000_000);
    File::options()
        .write(true)
        .open(&backup)
        .unwrap()
        .set_modified(original)
        .unwrap();

    // 本次发布的文件尚未被外部改动，回滚时应先删除它再还原备份。
    fs::write(&target, "新").unwrap();
    let mut journal = Journal {
        backup_root: Some(backup_root.clone()),
        backups: vec![(target.clone(), backup.clone())],
        published: vec![(target.clone(), Sig::of(&fs::metadata(&target).unwrap()))],
        dirs: Vec::new(),
    };

    let issues = rollback(&mut journal);

    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(read(&target), "旧");
    assert_eq!(
        fs::metadata(&target).unwrap().modified().unwrap(),
        original,
        "回滚必须还原原文件的最后写入时间"
    );
    assert!(!backup.exists(), "还原成功后备份应当被移走");
}

#[test]
fn restore_refuses_an_existing_target_and_keeps_both_files() {
    let dest = tempfile::tempdir().unwrap();
    let target = dest.path().join("a.txt");
    let backup_root = dest.path().join(".newzip-merge-backup-测试");
    fs::create_dir(&backup_root).unwrap();
    let backup = backup_root.join("000000");
    fs::write(&backup, "旧").unwrap();
    let original = stamp(1_600_000_000);
    File::options()
        .write(true)
        .open(&backup)
        .unwrap()
        .set_modified(original)
        .unwrap();

    // 目标已被外部重新创建：还原必须拒绝，绝不覆盖。
    fs::write(&target, "外部新文件").unwrap();
    let external_modified = fs::metadata(&target).unwrap().modified().unwrap();

    assert!(
        restore_backup(&backup, &target).is_err(),
        "已有目标时恢复必须失败"
    );
    assert_eq!(read(&target), "外部新文件", "外部目标必须原样保留");
    assert_eq!(
        fs::metadata(&target).unwrap().modified().unwrap(),
        external_modified
    );
    assert_eq!(read(&backup), "旧", "备份必须保留");
    assert_eq!(
        fs::metadata(&backup).unwrap().modified().unwrap(),
        original,
        "失败的恢复不得改动备份的元数据"
    );

    // 经由回滚同样如此：备份目录整棵保留，交给用户手工处理。
    let mut journal = Journal {
        backup_root: Some(backup_root.clone()),
        backups: vec![(target.clone(), backup.clone())],
        published: Vec::new(),
        dirs: Vec::new(),
    };
    let issues = rollback(&mut journal);

    assert!(!issues.is_empty(), "回滚必须报告无法还原");
    assert_eq!(read(&target), "外部新文件");
    assert_eq!(read(&backup), "旧");
    assert!(backup_root.is_dir(), "备份目录必须保留");
}

#[test]
fn planned_tally_without_conflicts_counts_only_new_files() {
    let tally = PlannedTally::of(3, &[]);
    assert_eq!(
        tally,
        PlannedTally {
            added: 3,
            overwrite: 0,
            numbered: 0,
            skipped: 0,
        }
    );
    assert_eq!(tally.writing(), 3);
    assert_eq!(uniform_policy(&[]), None);
}

#[test]
fn planned_tally_mixes_policies_and_skips() {
    let items = [
        item("a.txt", Policy::Skip, TimeVerdict::Unknown),
        item("b.txt", Policy::Overwrite, TimeVerdict::Unknown),
        item("c.txt", Policy::Number, TimeVerdict::Unknown),
        item("d.txt", Policy::Overwrite, TimeVerdict::Unknown),
    ];
    let tally = PlannedTally::of(10, &items);
    assert_eq!(tally.added, 10);
    assert_eq!(tally.overwrite, 2);
    assert_eq!(tally.numbered, 1);
    assert_eq!(tally.skipped, 1);
    assert_eq!(tally.writing(), 13);
    assert_eq!(uniform_policy(&items), None);
}

#[test]
fn planned_tally_newer_only_counts_archive_newer() {
    let items = [
        item("newer.txt", Policy::Newer, TimeVerdict::ArchiveNewer),
        item("older.txt", Policy::Newer, TimeVerdict::NotNewer),
        item("unknown.txt", Policy::Newer, TimeVerdict::Unknown),
    ];
    let tally = PlannedTally::of(0, &items);
    assert_eq!(tally.added, 0);
    assert_eq!(tally.overwrite, 1);
    assert_eq!(tally.numbered, 0);
    assert_eq!(tally.skipped, 2);
    assert_eq!(tally.writing(), 1);
}

#[test]
fn uniform_policy_follows_item_edits_not_batch_buttons() {
    let mut items = vec![
        item("a.txt", Policy::Skip, TimeVerdict::Unknown),
        item("b.txt", Policy::Skip, TimeVerdict::Unknown),
    ];
    assert_eq!(uniform_policy(&items), Some(Policy::Skip));
    items[1].policy = Policy::Overwrite;
    assert_eq!(uniform_policy(&items), None);
    for item in &mut items {
        item.policy = Policy::Overwrite;
    }
    assert_eq!(uniform_policy(&items), Some(Policy::Overwrite));
}
#[test]
fn commit_refuses_to_overwrite_a_source_volume() {
    let dest = tempfile::tempdir().unwrap();
    let archive = dest.path().join("a.zip");
    fs::write(&archive, "主卷").unwrap();
    let volume = dest.path().join("a.z01");
    fs::write(&volume, "分卷").unwrap();
    let staging = stage(&[("a.z01", "冒名")]);
    let mut entry = item("a.z01", Policy::Overwrite, TimeVerdict::Unknown);
    entry.sig = Some(Sig::of(&fs::metadata(&volume).unwrap()));

    let report = commit(
        &archive,
        dest.path(),
        staging.path(),
        &[entry],
        &AtomicBool::new(false),
    );

    assert!(!report.ok, "{:?}", report.lines);
    assert!(
        report.lines.iter().any(|line| line.contains("分卷")),
        "{:?}",
        report.lines
    );
    assert_eq!(read(&volume), "分卷");
    assert_eq!(read(&archive), "主卷");
}

#[test]
fn commit_reports_progress_up_to_the_file_total() {
    let dest = tempfile::tempdir().unwrap();
    let staging = stage(&[("a.txt", "甲"), ("b.txt", "乙"), ("c.txt", "丙")]);
    let archive = dest.path().join("包.zip");
    fs::write(&archive, b"x").unwrap();

    let seen = std::sync::Mutex::new(Vec::<(usize, usize)>::new());
    let report = commit_with_progress(
        &archive,
        dest.path(),
        staging.path(),
        &[],
        &AtomicBool::new(false),
        &|done, total| seen.lock().unwrap().push((done, total)),
    );

    assert!(report.ok, "{:?}", report.lines);
    let events = seen.into_inner().unwrap();
    assert!(!events.is_empty(), "必须有进度回调");
    assert!(
        events.iter().all(|(_, total)| *total == 3),
        "总数必须恒为文件数：{events:?}"
    );
    assert_eq!(events.first().unwrap(), &(0, 3), "从 0 开始");
    assert_eq!(events.last().unwrap(), &(3, 3), "最后必须报告 100%");
    assert!(
        events.windows(2).all(|pair| pair[0].0 <= pair[1].0),
        "已完成数不得回退：{events:?}"
    );
}

/// 进度事件只更新数字，绝不改变阶段：解压/提交期间界面仍是同一个面板。
#[test]
fn progress_messages_update_numbers_without_changing_phase() {
    let mut panel = Panel::new(PathBuf::from("a.zip"), PathBuf::from("out"));
    panel.phase = Phase::Extracting;

    panel
        .tx
        .send(Msg::ExtractProgress {
            files_done: 2,
            files_total: 5,
            bytes: 4096,
        })
        .unwrap();
    let ctx = egui::Context::default();
    panel.poll(&ctx);

    assert_eq!(panel.phase, Phase::Extracting);
    assert_eq!(panel.extract_progress, (2, 5, 4096));

    panel.phase = Phase::Committing;
    panel
        .tx
        .send(Msg::CommitProgress { done: 1, total: 4 })
        .unwrap();
    panel.poll(&ctx);

    assert_eq!(panel.phase, Phase::Committing);
    assert_eq!(panel.commit_progress, (1, 4));
}

#[test]
fn review_window_renders_planned_tally_text() {
    fn rendered_text(panel: &mut Panel) -> String {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1200.0, 900.0),
            )),
            ..Default::default()
        };
        let mut text = String::new();
        for _ in 0..4 {
            let output = ctx.run(raw.clone(), |ctx| {
                panel.ui(ctx);
            });
            text = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::epaint::Shape::Text(t) => Some(t.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
        }
        text
    }

    let mut panel = Panel::new(PathBuf::from("a.zip"), PathBuf::from("out"));
    panel.phase = Phase::Review;
    panel.new_count = 1;
    panel.items = vec![item("same.txt", Policy::Skip, TimeVerdict::ArchiveNewer)];

    let text = rendered_text(&mut panel);
    assert!(
        text.contains("预计写入 1 个文件，其中新增 1 个、覆盖 0 个、自动编号 0 个，跳过 1 个"),
        "{text}"
    );

    panel.items[0].policy = Policy::Number;
    let text = rendered_text(&mut panel);
    assert!(
        text.contains("预计写入 2 个文件，其中新增 1 个、覆盖 0 个、自动编号 1 个，跳过 0 个"),
        "{text}"
    );
}
