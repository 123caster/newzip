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

    show(
        "解压完成",
        &format!("已解压 {} 个条目到：\n{}", entries.len(), target.display()),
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
fn free_dir(parent: &Path, base: &str) -> PathBuf {
    for index in 0..10_000 {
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
