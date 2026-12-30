#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! NewZip 自解压包启动器。
//!
//! 由 NewZip 的 `create_sfx` 生成的 `newzip-sfx.exe` 在前缀之后附带了完整
//! ZIP。本程序只做一件事：用文件对话框询问目标父目录，在用户明确确认后，
//! 把附带的 ZIP 解压到一个全新子目录。它绝不覆盖已有文件、绝不执行解压出来
//! 的任何内容，也不会静默或在未确认时写入任何东西。

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

/// 自动避让重名时最多尝试的目录序号。
const MAX_DIR_ATTEMPTS: usize = 10_000;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            show("解压失败", &format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let exe = std::env::current_exe().context("无法定位自身程序文件")?;

    // 没有附加 ZIP（或数据损坏）时只做友好提示，不弹目录选择。
    let entries = match newzip::list(&exe) {
        Ok(entries) if entries.is_empty() => {
            show(
                "没有附加内容",
                "这个程序后面没有附加的 ZIP 条目，未写入任何文件。",
            );
            return Ok(());
        }
        Ok(entries) => entries,
        Err(_) => {
            show(
                "没有附加内容",
                "没有在这个程序后面找到可用的 ZIP 数据，\
                 它可能不是自解压包，或者文件已经损坏。未写入任何文件。",
            );
            return Ok(());
        }
    };

    let Some(parent) = rfd::FileDialog::new()
        .set_title("选择解压到哪个文件夹")
        .pick_folder()
    else {
        return Ok(());
    };
    if !parent.is_dir() {
        bail!("所选位置 {} 不是可用目录", parent.display());
    }

    let base = folder_name(&exe);
    let target = free_dir(&parent, &base);
    let confirmed = matches!(
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Info)
            .set_title("确认解压位置")
            .set_description(format!(
                "将把附带的 {} 个条目解压到全新文件夹：\n{}\n\n\
                 只写入新文件，不覆盖任何已有内容，也不会运行解压出的任何程序。",
                entries.len(),
                target.display()
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show(),
        rfd::MessageDialogResult::Yes
    );
    if !confirmed {
        show("已取消", "没有写入任何文件。");
        return Ok(());
    }

    // newzip::extract 先校验整个包，再在目标旁暂存目录里完成写入与校验，
    // 最后整体重命名；目标已存在时直接拒绝，因此绝不会覆盖任何内容。
    let jobs = std::thread::available_parallelism()
        .map_or(4, |parallelism| parallelism.get())
        .clamp(1, 8);
    newzip::extract(&exe, &target, jobs).with_context(|| {
        format!(
            "解压到 {} 时失败（失败时会清理暂存目录，不会留下半个结果）",
            target.display()
        )
    })?;

    // 自解压包通常来自浏览器下载：把程序文件上的下载来源标记带到解出的每个
    // 文件上，否则解出的文件会丢失“来自互联网”提示（与主界面解压一致）。
    // 尽力而为：源包没有标记、文件系统不支持 ADS 或写失败都不影响解压结果。
    let zone_note = if newzip::zone::zone_of(&exe).is_some() {
        let (applied, _skipped) = newzip::zone::propagate_zone(&exe, &target);
        if applied > 0 {
            format!("；已把下载来源标记带到 {applied} 个文件")
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    show(
        "解压完成",
        &format!(
            "已解压 {} 个条目到：\n{}{zone_note}",
            entries.len(),
            target.display()
        ),
    );
    Ok(())
}

/// 由程序文件名推导一个安全的文件夹名；为空时使用固定中文名。
fn folder_name(exe: &Path) -> String {
    let stem = exe
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['_', '-']);
    let short: String = trimmed.chars().take(60).collect();
    if short.is_empty() {
        "NewZip 解压".to_owned()
    } else {
        short
    }
}

/// 在 `parent` 下挑一个名字尚未被占用的子目录；真正落地时由
/// `newzip::extract` 的“目标必须不存在”检查兜底，因此绝不会覆盖。
///
/// 编号从 1 起：原名被占用时依次尝试 `名称 (1)`、`名称 (2)`……
fn free_dir(parent: &Path, base: &str) -> PathBuf {
    free_dir_within(parent, base, MAX_DIR_ATTEMPTS)
}

/// [`free_dir`] 的可测版本：最多尝试 `attempts` 个名字，全部占用时退回
/// `名称 (new)`。
fn free_dir_within(parent: &Path, base: &str, attempts: usize) -> PathBuf {
    for index in 0..attempts {
        let name = if index == 0 {
            base.to_owned()
        } else {
            format!("{base} ({index})")
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{base} (new)"))
}

/// 显示一个只读信息对话框。
fn show(title: &str, text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Info)
        .set_title(title)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 文件名里的特殊字符被替换成下划线，首尾的 `_` 与 `-` 被去掉。
    #[test]
    fn folder_name_sanitises_the_executable_name() {
        assert_eq!(folder_name(Path::new("C:/工具/setup-1.0.exe")), "setup-1_0");
        assert_eq!(folder_name(Path::new("C:/工具/我的 包.exe")), "我的_包");
        assert_eq!(folder_name(Path::new("C:/工具/名字.2024.exe")), "名字_2024");
    }

    /// 清洗后为空（全是特殊字符、或名字被 `_`/`-` 包围）时退回固定中文名。
    #[test]
    fn folder_name_falls_back_when_nothing_survives() {
        assert_eq!(folder_name(Path::new("C:/工具/__.exe")), "NewZip 解压");
        assert_eq!(folder_name(Path::new("C:/工具/---.exe")), "NewZip 解压");
        assert_eq!(folder_name(Path::new("C:/工具/***.exe")), "NewZip 解压");
    }

    /// 名字最多保留 60 个字符；中文按字符计数，不按字节。
    #[test]
    fn folder_name_truncates_to_sixty_characters() {
        let long = "a".repeat(80);
        let name = folder_name(&Path::new("C:/工具").join(&long));
        assert_eq!(name.chars().count(), 60);

        let cjk = "文".repeat(80);
        let name = folder_name(&Path::new("C:/工具").join(&cjk));
        assert_eq!(name.chars().count(), 60);
    }

    /// 目标名没有被占用时直接用原名。
    #[test]
    fn free_dir_uses_the_base_name_when_it_is_free() {
        let parent = tempfile::tempdir().unwrap();
        assert_eq!(free_dir(parent.path(), "包"), parent.path().join("包"));
    }

    /// 原名被占用时按 `名称 (1)`、`名称 (2)` 递增；编号从 1 起。
    #[test]
    fn free_dir_numbers_from_one() {
        let parent = tempfile::tempdir().unwrap();
        fs::create_dir(parent.path().join("包")).unwrap();
        assert_eq!(free_dir(parent.path(), "包"), parent.path().join("包 (1)"));

        fs::create_dir(parent.path().join("包 (1)")).unwrap();
        assert_eq!(free_dir(parent.path(), "包"), parent.path().join("包 (2)"));
    }

    /// 编号一直递增；尝试次数用尽后统一退回 `名称 (new)`。
    #[test]
    fn free_dir_falls_back_after_the_attempt_limit() {
        let parent = tempfile::tempdir().unwrap();
        fs::create_dir(parent.path().join("包")).unwrap();
        fs::create_dir(parent.path().join("包 (1)")).unwrap();
        fs::create_dir(parent.path().join("包 (2)")).unwrap();

        // 3 次尝试（原名 + (1) + (2)）全部被占用后兜底。
        assert_eq!(
            free_dir_within(parent.path(), "包", 3),
            parent.path().join("包 (new)")
        );
        // 尝试次数够用时不会走到兜底。
        assert_eq!(
            free_dir_within(parent.path(), "包", 10),
            parent.path().join("包 (3)")
        );
    }

    /// 返回的目标一定尚不存在；调用方仍由 `newzip::extract` 的"目标必须不存在"
    /// 检查兜底，因此绝不会覆盖已有内容。
    #[test]
    fn free_dir_never_returns_an_existing_directory() {
        let parent = tempfile::tempdir().unwrap();
        fs::create_dir(parent.path().join("包")).unwrap();
        let chosen = free_dir(parent.path(), "包");
        assert!(
            !chosen.exists(),
            "选出的目标不得已存在：{}",
            chosen.display()
        );
    }
}
