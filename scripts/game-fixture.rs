#![windows_subsystem = "windows"]

// Controlled local game fixture for NewZip tests. Pure std only.
//
// Every path below is relative to the process current working directory. The
// fixture never opens levels/unused.dat and never deletes any file.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

const LEVELS_DIR: &str = "levels";
const LEVEL1: &str = "levels/level1.dat";
const LEVEL2: &str = "levels/level2.dat";
const SETTINGS: &str = "settings.ini";
const SAVE_DIR: &str = "save";
const SAVE: &str = "save/slot1.sav";
const JOURNAL: &str = "journal.txt";
const FAIL_ENV: &str = "NEWZIP_FIXTURE_FAIL";
const WAIT_ENV: &str = "NEWZIP_FIXTURE_WAIT_MS";
const MAX_WAIT_MS: u64 = 60_000;

fn main() -> ExitCode {
    // The failure switch must have no side effects at all.
    if env::var(FAIL_ENV).map(|value| value == "1").unwrap_or(false) {
        return ExitCode::from(42);
    }

    let is_child = env::args_os()
        .skip(1)
        .any(|arg| arg.to_str() == Some("--level2"));

    let result = if is_child { run_child() } else { run_main() };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

fn run_main() -> io::Result<()> {
    let cwd = env::current_dir()?;

    // Enumerate the directory without opening its entries. unused.dat may be
    // listed by read_dir, but it is never read or otherwise accessed.
    let mut have_level1 = false;
    let mut have_level2 = false;
    for entry in fs::read_dir(LEVELS_DIR)? {
        let entry = entry?;
        let name = entry.file_name();
        match name.to_str() {
            Some("level1.dat") => have_level1 = true,
            Some("level2.dat") => have_level2 = true,
            _ => {}
        }
    }
    if !have_level1 || !have_level2 {
        return Err(invalid("missing level resource"));
    }

    let level1 = read_level(LEVEL1)?;
    append_journal("level1", level1.len())?;

    ensure_settings_high()?;
    ensure_save(true)?;

    // Spawn a second instance in this same working directory. Dropping the
    // Child handle intentionally does not wait for it to exit.
    let exe = env::current_exe()?;
    let _child = Command::new(exe)
        .arg("--level2")
        .current_dir(&cwd)
        .spawn()?;

    // Optional, capped pause for tray/process-lifetime tests. This is not a
    // wait for the child process.
    optional_wait();

    Ok(())
}

fn run_child() -> io::Result<()> {
    // The second stage starts only after the parent has written its state.
    thread::sleep(Duration::from_secs(2));

    let level2 = read_level(LEVEL2)?;
    ensure_settings_high()?;
    ensure_save(false)?;
    append_journal("level2", level2.len())?;

    Ok(())
}

fn read_level(path: &str) -> io::Result<Vec<u8>> {
    let data = fs::read(path)?;
    if data.is_empty() {
        return Err(invalid("level resource is empty"));
    }
    Ok(data)
}

fn ensure_settings_high() -> io::Result<()> {
    let current = fs::read_to_string(SETTINGS)?;
    let value = current.trim();

    if value.eq_ignore_ascii_case("high") {
        return Ok(());
    }
    if value.eq_ignore_ascii_case("low") {
        fs::write(SETTINGS, "high")?;
        return Ok(());
    }

    Err(invalid("unexpected settings.ini content"))
}

// The first launch creates "stage2". On a later launch the previous stage and
// the high setting are verified, then "reloaded" is recorded while retaining
// the prior stage marker. The child uses the same check but may not create the
// first save itself.
fn ensure_save(create_if_missing: bool) -> io::Result<()> {
    match fs::read_to_string(SAVE) {
        Ok(content) => {
            let has_stage2 = content.contains("stage2");
            let has_reloaded = content.contains("reloaded");

            if !has_stage2 {
                return Err(invalid("save has no prior stage marker"));
            }
            if !has_reloaded {
                append_reloaded(&content)?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound && create_if_missing => {
            fs::create_dir_all(SAVE_DIR)?;
            fs::write(SAVE, "stage2")?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn append_reloaded(existing: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().append(true).open(SAVE)?;

    if !existing.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    file.write_all(b"reloaded\n")?;
    file.flush()
}

fn append_journal(label: &str, bytes: usize) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(JOURNAL)?;

    writeln!(file, "{label} {bytes}")?;
    file.flush()
}

fn optional_wait() {
    // Tray experiments may set the pause through a plain file when the
    // environment variable is not present. The file is read from the current
    // working directory and its value is capped separately.
    const WAIT_FILE: &str = "wait-ms.txt";
    const MAX_FILE_WAIT_MS: u64 = 120_000;

    let milliseconds = match env::var_os(WAIT_ENV) {
        Some(value) => {
            let Some(text) = value.to_str() else {
                return;
            };
            let Ok(milliseconds) = text.trim().parse::<u64>() else {
                return;
            };

            milliseconds.min(MAX_WAIT_MS)
        }
        None => fs::read_to_string(WAIT_FILE)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(0)
            .min(MAX_FILE_WAIT_MS),
    };

    if milliseconds > 0 {
        thread::sleep(Duration::from_millis(milliseconds));
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
