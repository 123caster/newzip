//! 最近记录与「上次代码页」的独立、轻量持久化。
//!
//! 本模块只读写一个独立文件（`NewZip/recent-v1.txt`），与外观设置分开：
//!
//! * 保留开关**默认关闭**；关闭时文件里绝不出现任何路径。
//! * 关闭保留或清空历史时立即重写文件；重写失败则直接删除该文件，确保磁盘上
//!   不残留路径。
//! * 读取时只解析文本，绝不访问（`stat`/打开）文件里列出的任何路径，更不会
//!   自动打开压缩包。
//! * 只保存数字形式的代码页；密码、令牌等任何其它内容都不会写入。

use std::path::{Path, PathBuf};

/// 独立文件名；固定，不复用外观设置文件。
const FILE_NAME: &str = "recent-v1.txt";
/// 文件大小上限：超过即视为损坏，绝不读取。10 条路径加文件头远小于此值。
const MAX_BYTES: u64 = 16 * 1024;
/// 最多保留的最近记录条数。
const MAX_RECENT: usize = 10;
/// 单条路径的字节上限；超出即拒绝落盘，保证文件永远不会超过 [`MAX_BYTES`]。
const MAX_PATH_BYTES: usize = 1024;

/// 需要落盘的两个非敏感开关。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Store {
    /// 「退出后保留最近记录」；默认关闭。
    pub keep_recent: bool,
    /// 最后一次手选的非默认合法代码页；只存数字。
    pub last_codepage: Option<u32>,
}

/// 一次解析的结果：开关 + 已去重、已截断的最近记录。
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub store: Store,
    pub recent: Vec<PathBuf>,
}

/// 是否为可记住的非默认合法代码页：以菜单清单为准，绝不记录清单外的数字。
pub(super) fn is_valid_codepage(codepage: u32) -> bool {
    codepage != 0
        && super::chrome::CODEPAGES
            .iter()
            .any(|(_, code)| *code == codepage)
}

/// 独立文件路径：与外观设置同目录，文件名不同。
pub(super) fn store_path() -> Option<PathBuf> {
    let settings = super::more::settings_path()?;
    let dir = settings.parent()?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    Some(dir.join(FILE_NAME))
}

/// 读取并解析；文件缺失、超限、非 UTF-8 或版本不符时一律返回默认值。
///
/// 只读这个文件本身，绝不触碰其中列出的任何路径。
pub(super) fn load_from(path: &Path) -> Snapshot {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Snapshot::default();
    };
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Snapshot::default();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Snapshot::default();
    };
    decode(&text)
}

/// 从默认位置读取。
pub(super) fn load() -> Snapshot {
    store_path().map_or_else(Snapshot::default, |path| load_from(&path))
}

/// 原子写入；`keep_recent` 为假时不写出任何路径行。
pub(super) fn save_to(path: &Path, store: &Store, recent: &[PathBuf]) -> std::io::Result<()> {
    super::more::write_atomic(path, &encode(store, recent))
}

/// 写入失败时的兜底：直接删除文件，确保磁盘上不残留路径。
pub(super) fn purge(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// 把一条路径提到最前：去重后截断到最多 10 条。
pub(super) fn push_recent(recent: &mut Vec<PathBuf>, path: &Path) {
    recent.retain(|known| known.as_path() != path);
    recent.insert(0, path.to_path_buf());
    recent.truncate(MAX_RECENT);
}

/// 只保留可安全落盘的路径：必须是合法 UTF-8、绝对路径、不含换行与控制符。
/// 保持输入顺序，丢弃重复路径，最多保留前 `MAX_RECENT` 条合法路径。
pub(super) fn sanitize(recent: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in recent {
        let Some(text) = path.to_str() else {
            continue;
        };
        if !is_valid_path_text(text) || out.iter().any(|known| known == path) {
            continue;
        }
        out.push(path.clone());
        if out.len() == MAX_RECENT {
            break;
        }
    }
    out
}

/// 单行路径文本是否可落盘：非空、不过长、无换行与控制符、且是绝对路径。
fn is_valid_path_text(text: &str) -> bool {
    if text.is_empty() || text.len() > MAX_PATH_BYTES {
        return false;
    }
    if text.chars().any(char::is_control) {
        return false;
    }
    let path = Path::new(text);
    path.is_absolute() && path.file_name().is_some()
}

/// 序列化为纯文本。保留关闭时绝不写出 `path=` 行。
pub(super) fn encode(store: &Store, recent: &[PathBuf]) -> String {
    let mut body = format!(
        "version=1\nkeep_recent={}\n",
        if store.keep_recent { "true" } else { "false" }
    );
    if let Some(codepage) = store.last_codepage
        && is_valid_codepage(codepage)
    {
        body.push_str(&format!("codepage={codepage}\n"));
    }
    if store.keep_recent {
        for path in sanitize(recent) {
            if let Some(text) = path.to_str() {
                body.push_str("path=");
                body.push_str(text);
                body.push('\n');
            }
        }
    }
    body
}

/// 严格解析：未知键、非法值、非法路径一律丢弃；版本不符整体作废。
pub(super) fn decode(input: &str) -> Snapshot {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut snapshot = Snapshot::default();
    let mut version_ok = false;
    for raw in input.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "version" => version_ok = value.trim() == "1",
            "keep_recent" => {
                snapshot.store.keep_recent = parse_bool(value.trim()).unwrap_or(false);
            }
            "codepage" => {
                if let Ok(codepage) = value.trim().parse::<u32>()
                    && is_valid_codepage(codepage)
                {
                    snapshot.store.last_codepage = Some(codepage);
                }
            }
            // 路径值原样保留，不裁剪空白；非法、重复或超限的行直接丢弃。
            "path" => {
                let path = Path::new(value);
                if is_valid_path_text(value)
                    && snapshot.recent.len() < MAX_RECENT
                    && !snapshot.recent.iter().any(|known| known.as_path() == path)
                {
                    snapshot.recent.push(path.to_path_buf());
                }
            }
            _ => {}
        }
    }
    if !version_ok {
        return Snapshot::default();
    }
    // 保留关闭时即使文件里有路径也不采用，磁盘上的残留由调用方清除。
    if !snapshot.store.keep_recent {
        snapshot.recent.clear();
    }
    snapshot
}

fn parse_bool(value: &str) -> Option<bool> {
    if ["true", "1", "yes", "on"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        return Some(true);
    }
    if ["false", "0", "no", "off"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        return Some(false);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只用临时目录里的文件，绝不访问本机真实设置。
    fn temp_store() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        (dir, path)
    }

    #[test]
    fn defaults_are_off_and_empty() {
        let snapshot = decode("");
        assert_eq!(snapshot, Snapshot::default());
        assert!(!snapshot.store.keep_recent);
        assert!(snapshot.store.last_codepage.is_none());
        assert!(snapshot.recent.is_empty());
    }

    #[test]
    fn roundtrip_keeps_recent_and_codepage() {
        let store = Store {
            keep_recent: true,
            last_codepage: Some(936),
        };
        let recent = vec![PathBuf::from(r"C:\包\一.zip"), PathBuf::from(r"D:\二.7z")];
        let decoded = decode(&encode(&store, &recent));
        assert_eq!(decoded.store, store);
        assert_eq!(decoded.recent, recent);
    }

    #[test]
    fn keep_off_never_writes_paths() {
        let store = Store {
            keep_recent: false,
            last_codepage: Some(65001),
        };
        let recent = vec![PathBuf::from(r"C:\包\秘密.zip")];
        let body = encode(&store, &recent);
        assert!(!body.contains("path="), "{body}");
        assert!(!body.contains("秘密"));

        let decoded = decode(&body);
        assert!(decoded.recent.is_empty());
        assert_eq!(decoded.store.last_codepage, Some(65001));
    }

    #[test]
    fn saved_file_without_keep_has_no_paths_and_purge_removes_it() {
        let (_dir, path) = temp_store();
        let store = Store {
            keep_recent: true,
            last_codepage: None,
        };
        save_to(&path, &store, &[PathBuf::from(r"C:\包\一.zip")]).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("path="));

        // 关闭保留后立即重写：磁盘上不再有路径。
        let off = Store {
            keep_recent: false,
            last_codepage: None,
        };
        save_to(&path, &off, &[PathBuf::from(r"C:\包\一.zip")]).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(!body.contains("path="), "{body}");
        assert!(!body.contains("一.zip"));

        // 清空/兜底删除后文件不存在。
        purge(&path);
        assert!(!path.exists());
        assert_eq!(load_from(&path), Snapshot::default());
    }

    #[test]
    fn file_roundtrip_and_oversized_file_is_ignored() {
        let (_dir, path) = temp_store();
        let store = Store {
            keep_recent: true,
            last_codepage: Some(950),
        };
        let recent = vec![PathBuf::from(r"C:\包\一.zip")];
        save_to(&path, &store, &recent).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.store, store);
        assert_eq!(loaded.recent, recent);

        std::fs::write(&path, "x".repeat(MAX_BYTES as usize + 1)).unwrap();
        assert_eq!(load_from(&path), Snapshot::default(), "超限文件不得读取");
    }

    #[test]
    fn sanitize_keeps_input_order_dedupes_and_caps() {
        let mut recent: Vec<PathBuf> = (1..=12)
            .map(|n| PathBuf::from(format!(r"C:\包\{n}.zip")))
            .collect();
        // 重复项出现在靠后位置：不得把靠前的条目挤掉。
        recent.push(PathBuf::from(r"C:\包\2.zip"));
        // 非法项：相对路径与含控制符的路径。
        recent.push(PathBuf::from(r"相对\三.zip"));
        recent.push(PathBuf::from("C:\\包\\\u{0007}.zip"));

        let out = sanitize(&recent);
        let expected: Vec<PathBuf> = (1..=MAX_RECENT)
            .map(|n| PathBuf::from(format!(r"C:\包\{n}.zip")))
            .collect();
        assert_eq!(out, expected, "应保持输入顺序、丢弃重复并截断到前 10 条");
    }

    #[test]
    fn path_encode_decode_roundtrip_preserves_order() {
        let store = Store {
            keep_recent: true,
            last_codepage: None,
        };
        let recent = vec![
            PathBuf::from(r"C:\包\一.zip"),
            PathBuf::from(r"C:\包\二.zip"),
            PathBuf::from(r"C:\包\三.zip"),
        ];
        let body = encode(&store, &recent);
        let decoded = decode(&body);
        assert_eq!(decoded.recent, recent, "解码顺序必须与编码顺序一致");
        // 再往返一次，文本应完全稳定。
        assert_eq!(encode(&store, &decoded.recent), body);
        assert_eq!(decode(&encode(&store, &decoded.recent)).recent, recent);
    }

    #[test]
    fn parse_rejects_bad_lines_and_dedupes() {
        let text = concat!(
            "version=1\n",
            "keep_recent=true\n",
            "codepage=936\n",
            "codepage=99999\n", // 非法代码页：忽略，保留上一个合法值
            "path=C:\\包\\一.zip\n",
            "path=C:\\包\\一.zip\n",         // 重复：去重
            "path=相对\\二.zip\n",           // 相对路径：拒绝
            "path=C:\\包\\三\u{0007}.zip\n", // 控制符：拒绝
            "path=C:\\包\\四\n",
            "path=\n",
            "password=abc\n", // 未知键：忽略
            "codepage=abc\n",
        );
        let snapshot = decode(text);
        assert!(snapshot.store.keep_recent);
        assert_eq!(snapshot.store.last_codepage, Some(936));
        assert_eq!(
            snapshot.recent,
            vec![PathBuf::from(r"C:\包\一.zip"), PathBuf::from(r"C:\包\四")]
        );

        // 版本不符：整体作废。
        assert_eq!(decode("version=2\nkeep_recent=true\n"), Snapshot::default());
        // 保留关闭时即使有路径行也不采用。
        let off = decode("version=1\nkeep_recent=false\npath=C:\\包\\一.zip\n");
        assert!(off.recent.is_empty());
        assert!(!off.store.keep_recent);
    }

    #[test]
    fn recent_is_capped_and_deduped_on_push() {
        let mut recent: Vec<PathBuf> = Vec::new();
        for index in 0..15 {
            push_recent(&mut recent, Path::new(&format!(r"C:\包\{index}.zip")));
        }
        assert_eq!(recent.len(), MAX_RECENT);
        assert_eq!(recent[0], PathBuf::from(r"C:\包\14.zip"));

        push_recent(&mut recent, Path::new(r"C:\包\5.zip"));
        assert_eq!(recent[0], PathBuf::from(r"C:\包\5.zip"));
        assert_eq!(
            recent
                .iter()
                .filter(|path| path.as_path() == Path::new(r"C:\包\5.zip"))
                .count(),
            1
        );
        assert!(recent.len() <= MAX_RECENT);
    }

    #[test]
    fn sanitize_drops_unstorable_paths() {
        let recent = vec![
            PathBuf::from(r"C:\包\好.zip"),
            PathBuf::from("相对.zip"),
            PathBuf::from("C:\\包\\换\n行.zip"),
            PathBuf::from("C:\\"),
        ];
        assert_eq!(sanitize(&recent), vec![PathBuf::from(r"C:\包\好.zip")]);
    }

    #[test]
    fn codepage_validation_only_accepts_known_non_default() {
        assert!(!is_valid_codepage(0));
        assert!(is_valid_codepage(936));
        assert!(is_valid_codepage(65001));
        assert!(!is_valid_codepage(12345));
    }
}
