//! 单卷 ZIP 的逐项元数据列表（不解压数据）。
//!
//! 供 `browser.rs` 的子模块使用：按索引返回
//! `[修改时间, 加密算法, CRC32, 外部属性, 单项备注]`。
//! 任何打开失败、非 ZIP 或条目数不一致的情况都返回空 `Vec`。

use std::fs::File;
use std::path::Path;

use zip::HasZipMetadata;

/// 单项备注的最大字符数。
const MAX_COMMENT_CHARS: usize = 200;

/// 读取单卷 ZIP 的逐项元数据。
///
/// - 修改时间：`YYYY-MM-DD HH:MM:SS`，缺失时为空串。
/// - 加密算法：未加密为空串；AES 显示 `AES-128/192/256`；其它加密显示 `已加密`。
/// - CRC32：八位大写十六进制；AES 且 CRC 为零时为空串。
/// - 外部属性：八位大写十六进制。
/// - 单项备注：去除控制字符并限制长度。
pub(super) fn load(path: &Path, count: usize) -> Vec<[String; 5]> {
    load_inner(path, count).unwrap_or_default()
}

fn load_inner(path: &Path, count: usize) -> zip::result::ZipResult<Vec<[String; 5]>> {
    let zip = zip::ZipArchive::new(File::open(path)?)?;
    if zip.len() != count {
        return Ok(Vec::new());
    }
    let mut rows = Vec::with_capacity(count);
    for index in 0..count {
        let entry = zip.by_index_data(index)?;
        let modified = match entry.last_modified() {
            Some(t) => format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year(),
                t.month(),
                t.day(),
                t.hour(),
                t.minute(),
                t.second()
            ),
            None => String::new(),
        };
        let aes = if entry.encrypted() {
            entry.get_metadata().aes_settings().map(|(mode, _)| mode)
        } else {
            None
        };
        let algorithm = if !entry.encrypted() {
            String::new()
        } else {
            match aes {
                Some(zip::AesMode::Aes128) => "AES-128".to_string(),
                Some(zip::AesMode::Aes192) => "AES-192".to_string(),
                Some(zip::AesMode::Aes256) => "AES-256".to_string(),
                _ => "已加密".to_string(),
            }
        };
        let crc32 = entry.crc32();
        let crc = if crc32 == 0 && aes.is_some() {
            String::new()
        } else {
            format!("{crc32:08X}")
        };
        let attributes = format!("{:08X}", entry.external_attributes());
        let comment = clean_comment(entry.comment());
        rows.push([modified, algorithm, crc, attributes, comment]);
    }
    Ok(rows)
}

/// 去除控制字符并截断到 [`MAX_COMMENT_CHARS`] 个字符。
fn clean_comment(comment: &str) -> String {
    comment
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_COMMENT_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    use zip::write::{FullFileOptions, SimpleFileOptions, ZipWriter};

    /// 在自动清理的临时目录中写入未加密 ZIP。
    fn write_plain(path: &Path, entries: &[(&str, &[u8], Option<&str>)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("create temp dir");
        let file = File::create(dir.path().join(path)).expect("create temp zip");
        let mut writer = ZipWriter::new(file);
        for (name, data, comment) in entries {
            let mut options = FullFileOptions::default();
            if let Some(comment) = comment {
                options = options.with_file_comment(*comment);
            }
            writer.start_file(*name, options).expect("start file");
            writer.write_all(data).expect("write data");
        }
        writer.finish().expect("finish zip");
        dir
    }

    fn is_hex8(text: &str) -> bool {
        text.len() == 8 && text.bytes().all(|b| b.is_ascii_hexdigit())
    }

    #[test]
    fn plain_zip_lists_metadata() {
        let dir = write_plain(
            Path::new("plain.zip"),
            &[
                ("a.txt", b"hello", Some("first\u{0007}note")),
                ("dir/b.txt", b"world", None),
            ],
        );

        let rows = load(&dir.path().join("plain.zip"), 2);

        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row[0].len(), 19, "unexpected time: {}", row[0]);
            assert_eq!(row[1], "", "plain entries must not report encryption");
            assert!(is_hex8(&row[2]), "unexpected crc: {}", row[2]);
            assert!(is_hex8(&row[3]), "unexpected attrs: {}", row[3]);
        }
        assert_eq!(rows[0][2], format!("{:08X}", crc32fast::hash(b"hello")));
        assert_eq!(rows[0][4], "firstnote");
        assert_eq!(rows[1][4], "");
    }

    #[test]
    fn aes_zip_reports_algorithm() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("aes.zip");
        {
            let file = File::create(&path).expect("create temp zip");
            let mut writer = ZipWriter::new(file);
            let options = SimpleFileOptions::default()
                .with_aes_encryption(zip::AesMode::Aes256, "correct horse");
            writer
                .start_file("secret.txt", options)
                .expect("start file");
            writer.write_all(b"classified").expect("write data");
            writer.finish().expect("finish zip");
        }

        let rows = load(&path, 1);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1], "AES-256");
        assert!(
            rows[0][2].is_empty() || is_hex8(&rows[0][2]),
            "unexpected crc: {}",
            rows[0][2]
        );
    }

    #[test]
    fn invalid_inputs_return_empty() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let garbage = dir.path().join("garbage.zip");
        std::fs::write(&garbage, b"this is definitely not a zip archive").expect("write temp file");
        assert!(load(&garbage, 1).is_empty());
        assert!(load(&dir.path().join("missing.zip"), 0).is_empty());

        let valid = write_plain(Path::new("only.zip"), &[("only.txt", b"x", None)]);
        let valid = valid.path().join("only.zip");
        assert!(load(&valid, 0).is_empty());
        assert!(load(&valid, 2).is_empty());
        assert_eq!(load(&valid, 1).len(), 1);
    }

    #[test]
    fn comment_is_cleaned_and_truncated() {
        let long = "x".repeat(MAX_COMMENT_CHARS + 50);
        let cleaned = clean_comment(&format!("a\tb\n{long}"));
        assert!(!cleaned.chars().any(char::is_control));
        assert_eq!(cleaned.chars().count(), MAX_COMMENT_CHARS);
        assert!(cleaned.starts_with("abx"));
    }
}
