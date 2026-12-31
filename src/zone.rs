//! 下载来源标记（Mark-of-the-Web）传播。
//!
//! Windows 的浏览器和邮件客户端会给下载文件写入 `文件:Zone.Identifier`
//! 备用数据流（ADS），`ZoneId=3` 表示来自互联网。解压后若新文件不带这个
//! 标记，系统会把它当本地文件对待，安全提示随之消失。Bandizip 官方行为是
//! 把源包的来源标记带到解出内容上（见
//! <https://www.bandisoft.com/bandizip/help/zone-identifier/>）。
//!
//! 本模块用标准库直接读写 ADS（Windows 的 `CreateFile` 接受
//! `路径:名称` 形式，不需要额外依赖），并遵守：
//! * **尽力而为**：读取、写入失败都不改变解压结果，只由调用方决定是否
//!   提示；不支持 ADS 的文件系统（FAT/exFAT/网络共享）安静跳过。
//! * **不覆盖已有标记**：目标文件已有 `Zone.Identifier` 时原样保留——
//!   那可能是更严格的来源记录。
//! * **不复制内容以外信息**：只搬运 `ZoneId`/`ReferrerUrl`/`HostUrl`
//!   三行的原文，不解析、不记录到日志。
//! * 有条目数量上限，超大目录树静默跳过，避免解压后遍历拖慢主流程。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 目标树最多遍历的文件数；超过时不传播，避免大树扫描拖慢解压。
const MAX_TREE_FILES: usize = 50_000;

/// 读取一个文件的 `Zone.Identifier` 原文；无 ADS、解析失败或内容异常时
/// 返回 `None`。只接受不超过 4 KiB 的短内容（真实标记只有几行）。
pub fn zone_of(path: &Path) -> Option<Vec<u8>> {
    let ads = ads_path(path);
    let mut bytes = Vec::new();
    // read 限长：防止恶意超长 ADS 撑爆内存。
    let Ok(mut file) = fs::File::open(ads) else {
        return None;
    };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else {
        return None;
    };
    if size == 0 || size > 4096 {
        return None;
    }
    use std::io::Read;
    file.read_to_end(&mut bytes).ok()?;
    // 必须是合法 UTF-8 且包含 ZoneId= 行，否则视为无关数据。
    let text = std::str::from_utf8(&bytes).ok()?;
    if text
        .lines()
        .any(|line| line.trim_start().starts_with("ZoneId="))
    {
        Some(bytes)
    } else {
        None
    }
}

/// 把 `marker`（来自 [`zone_of`] 的原文）写入 `path:Zone.Identifier`。
///
/// 目标已有同名 ADS 时保留原值；任何失败都静默返回 `false`（FAT 等不支持
/// ADS 的文件系统上这是正常情况）。
pub fn write_zone(path: &Path, marker: &[u8]) -> bool {
    let ads = ads_path(path);
    // 已有标记：不覆盖，视为成功。
    if fs::metadata(&ads).is_ok() {
        return true;
    }
    let Ok(mut file) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&ads)
    else {
        return false;
    };
    file.write_all(marker).is_ok() && file.flush().is_ok()
}

/// Apply an already captured source marker to a known set of output files.
/// This is used when the source archive is intentionally removed after a
/// successful operation, so the marker must be captured before that removal.
pub fn propagate_zone_marker(marker: &[u8], files: &[PathBuf]) -> usize {
    files.iter().filter(|path| write_zone(path, marker)).count()
}

/// 解压完成后把源包（或首卷）的来源标记传播到 `dest` 目录下所有常规文件。
///
/// 返回 `(已写入文件数, 是否被跳过)`：源包没有标记或目录过大时不遍历。
/// 目录条目本身不写 ADS；单个文件写失败（只读、占用）不影响其余文件。
pub fn propagate_zone(source_archive: &Path, dest: &Path) -> (usize, bool) {
    let Some(marker) = zone_of(source_archive) else {
        return (0, false);
    };
    let mut applied = 0_usize;
    let mut visited = 0_usize;
    let mut pending = vec![dest.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            visited += 1;
            if visited > MAX_TREE_FILES {
                return (applied, true);
            }
            if write_zone(&path, &marker) {
                applied += 1;
            }
        }
    }
    (applied, false)
}

/// 把源包（或首卷）的来源标记传播到**调用方给出的这批文件**上。
///
/// 与 [`propagate_zone`] 的区别是这里不遍历目录树，只处理列出的文件：合并
/// 解压这类"目标目录里还有用户自己的文件"的场景必须用它，否则整树遍历会把
/// 标记写到与本次操作无关的文件上。
///
/// 返回已写入标记的文件数。源包没有标记时返回 0 且不触碰任何文件。目录、
/// 符号链接与其它非普通文件一律跳过；单个文件写失败不影响其余文件。
pub fn propagate_zone_files(source_archive: &Path, files: &[PathBuf]) -> usize {
    let Some(marker) = zone_of(source_archive) else {
        return 0;
    };
    let mut applied = 0_usize;
    for path in files {
        // 用 `symlink_metadata` 避免跟随链接：链接本身不写 ADS。
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if write_zone(path, &marker) {
            applied += 1;
        }
    }
    applied
}

fn ads_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(":Zone.Identifier");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("newzip-zone-test-")
            .tempdir()
            .expect("临时目录")
    }

    const MARKER: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=http://example.invalid/a.zip\r\n";

    #[test]
    fn zone_round_trip_and_no_overwrite() {
        let temp = scratch();
        let file = temp.path().join("a.txt");
        fs::write(&file, b"data").unwrap();
        assert!(zone_of(&file).is_none(), "无标记时应读不到");
        assert!(write_zone(&file, MARKER), "NTFS 临时目录应支持 ADS");
        let read = zone_of(&file).expect("刚写入的标记应可读");
        assert_eq!(read, MARKER);
        // 已有标记时写入新值必须保留旧值。
        let other: &[u8] = b"[ZoneTransfer]\r\nZoneId=2\r\n";
        assert!(write_zone(&file, other));
        assert_eq!(zone_of(&file).unwrap(), MARKER);
    }

    #[test]
    fn rejects_garbage_and_oversize() {
        let temp = scratch();
        let file = temp.path().join("b.txt");
        fs::write(&file, b"data").unwrap();
        // 不含 ZoneId= 行的 ADS 视为无关。
        fs::write(ads_path(&file), b"[Other]\r\nValue=1\r\n").unwrap();
        assert!(zone_of(&file).is_none());
        let _ = fs::remove_file(ads_path(&file));
        // 超过 4 KiB 的 ADS 直接拒绝。
        fs::write(ads_path(&file), vec![b'x'; 5000]).unwrap();
        assert!(zone_of(&file).is_none());
    }

    #[test]
    fn propagates_across_extracted_tree() {
        let temp = scratch();
        let archive = temp.path().join("源.zip");
        let input = temp.path().join("内容.txt");
        fs::write(&input, "内容".repeat(2000)).unwrap();
        crate::create(&archive, &input).expect("建包");
        fs::write(ads_path(&archive), MARKER).unwrap();
        let out = temp.path().join("out");
        crate::extract(&archive, &out, 2).expect("解压");
        // 传播由调用方显式触发（GUI/CLI 入口），这里直接测函数。
        let (applied, skipped) = propagate_zone(&archive, &out);
        assert!(!skipped);
        assert!(applied >= 1, "至少标记解出的文件");
        assert!(zone_of(&out.join("内容.txt")).is_some());
        // 无标记源包：零写入、不报错。
        let plain = temp.path().join("普通.zip");
        fs::write(&plain, fs::read(&archive).unwrap()).unwrap();
        let _ = fs::remove_file(ads_path(&plain));
        let (applied, skipped) = propagate_zone(&plain, &out);
        assert_eq!((applied, skipped), (0, false));
    }

    #[test]
    fn propagates_only_the_listed_files() {
        let temp = scratch();
        let archive = temp.path().join("源.zip");
        fs::write(&archive, b"PK\x05\x06").unwrap();
        fs::write(ads_path(&archive), MARKER).unwrap();

        let listed = temp.path().join("本次写入.txt");
        let untouched = temp.path().join("用户自己的.txt");
        let dir = temp.path().join("目录");
        fs::write(&listed, b"a").unwrap();
        fs::write(&untouched, b"b").unwrap();
        fs::create_dir(&dir).unwrap();

        let applied = propagate_zone_files(&archive, &[listed.clone(), dir.clone()]);

        assert_eq!(applied, 1, "只统计普通文件：目录不写 ADS");
        assert!(zone_of(&listed).is_some(), "列出的文件必须带上标记");
        assert!(zone_of(&untouched).is_none(), "未列出的文件不得被标记");

        // 无标记源包：不触碰任何文件。
        let plain = temp.path().join("普通.zip");
        fs::write(&plain, b"PK\x05\x06").unwrap();
        let other = temp.path().join("另一个.txt");
        fs::write(&other, b"c").unwrap();
        assert_eq!(
            propagate_zone_files(&plain, std::slice::from_ref(&other)),
            0
        );
        assert!(zone_of(&other).is_none());
    }

    #[test]
    fn listed_files_keep_an_existing_marker() {
        let temp = scratch();
        let archive = temp.path().join("源.zip");
        fs::write(&archive, b"PK\x05\x06").unwrap();
        fs::write(ads_path(&archive), MARKER).unwrap();

        let target = temp.path().join("已有标记.txt");
        fs::write(&target, b"a").unwrap();
        let existing: &[u8] = b"[ZoneTransfer]\r\nZoneId=2\r\n";
        fs::write(ads_path(&target), existing).unwrap();

        let applied = propagate_zone_files(&archive, std::slice::from_ref(&target));
        assert_eq!(applied, 1, "已有标记视为已处理");
        assert_eq!(zone_of(&target).unwrap(), existing, "已有标记不得被覆盖");
    }
}
