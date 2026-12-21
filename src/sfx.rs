//! Windows 图形自解压包（SFX）生成。
//!
//! 生成物 = `newzip-sfx.exe` 前缀 + 输入 ZIP 的原始字节。ZIP 的中央目录仍按
//! ZIP 自身起点记录偏移，zip crate 通过尾部 EOCD 自行定位，因此生成的 EXE
//! 依旧能被普通 ZIP 入口（[`crate::list`] / [`crate::test`] /
//! [`crate::extract`]）读取。
//!
//! 本模块只做“读取、校验、复制、验证、发布”：任何输入文件与载荷都不会被
//! 执行；输出先写到目标同目录的临时文件，经 [`crate::test`] 验证后再用
//! `persist_noclobber` 一次发布，绝不覆盖已有文件。

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

/// 自解压前缀程序的文件名；必须与本 crate 的同名 binary 产物一致。
pub(crate) const PREFIX_NAME: &str = "newzip-sfx.exe";
/// ZIP 记录签名（本地文件头、中央目录、EOCD）均以它开头。
const ZIP_SIGNATURE: [u8; 2] = *b"PK";
/// PE 可执行文件签名；输入若已是它，说明本来就是可执行文件/自解压包。
const EXE_SIGNATURE: [u8; 2] = *b"MZ";

/// 由普通 ZIP 生成 Windows 图形自解压包。
///
/// 前缀取当前可执行文件同目录下的 `newzip-sfx.exe`。`archive` 必须是普通
/// 单卷、未加密、至少有一个条目的 ZIP；`dest` 必须以 `.exe` 结尾且尚不存在。
///
/// 写入流程：把“前缀 + ZIP”复制到 `dest` 同目录的临时文件 → [`crate::test`]
/// 校验生成物可读 → `persist_noclobber` 发布。整个过程不执行任何输入文件或
/// 载荷，也不覆盖任何已有文件。
pub fn create_sfx(archive: &Path, dest: &Path) -> Result<()> {
    let prefix = prefix_path()?;
    create_sfx_with_prefix(&prefix, archive, dest)
}

/// 定位与本进程同目录的 `newzip-sfx.exe` 前缀。
fn prefix_path() -> Result<PathBuf> {
    let current = std::env::current_exe().context("无法定位当前可执行文件")?;
    let dir = current
        .parent()
        .ok_or_else(|| anyhow!("当前可执行文件 {} 没有父目录", current.display()))?;
    Ok(dir.join(PREFIX_NAME))
}

/// 生成自解压包的实现；前缀显式传入，便于在不启动任何程序的前提下回归测试。
fn create_sfx_with_prefix(prefix: &Path, archive: &Path, dest: &Path) -> Result<()> {
    validate_prefix(prefix)?;
    validate_plain_zip(archive)?;
    let parent = validate_destination(dest)?;

    let mut temp = tempfile::Builder::new()
        .prefix(".newzip-sfx-")
        .suffix(".tmp")
        .tempfile_in(&parent)
        .with_context(|| format!("无法在 {} 创建临时文件", parent.display()))?;
    {
        let out = temp.as_file_mut();
        append_file(out, prefix).with_context(|| format!("写入前缀 {}", prefix.display()))?;
        append_file(out, archive).with_context(|| format!("写入 ZIP {}", archive.display()))?;
        out.flush().context("刷新临时文件失败")?;
        out.sync_all().context("同步临时文件失败")?;
    }

    crate::test(temp.path()).with_context(|| format!("校验生成的自解压包 {}", dest.display()))?;

    temp.persist_noclobber(dest).map_err(|error| {
        anyhow!(
            "无法创建 {}（目标已存在或不可写）: {}",
            dest.display(),
            error.error
        )
    })?;
    Ok(())
}

/// 把一个文件整体追加到 `out`。
fn append_file(out: &mut File, from: &Path) -> Result<()> {
    let mut input = File::open(from)?;
    io::copy(&mut input, out)?;
    Ok(())
}

/// 前缀必须是真实存在的、非重解析点的 PE 文件。
fn validate_prefix(prefix: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(prefix).with_context(|| {
        format!(
            "缺少自解压前缀程序 {}（必须与本程序位于同一目录）",
            prefix.display()
        )
    })?;
    ensure!(
        meta.is_file(),
        "自解压前缀 {} 不是普通文件",
        prefix.display()
    );
    ensure!(
        !is_reparse_point(&meta),
        "自解压前缀 {} 是重解析点/符号链接，拒绝使用",
        prefix.display()
    );

    let mut head = [0_u8; EXE_SIGNATURE.len()];
    File::open(prefix)
        .with_context(|| format!("无法打开前缀 {}", prefix.display()))?
        .read_exact(&mut head)
        .with_context(|| format!("无法读取前缀 {}", prefix.display()))?;
    ensure!(
        head == EXE_SIGNATURE,
        "前缀 {} 不是 Windows 可执行文件（缺少 MZ 文件头）",
        prefix.display()
    );
    Ok(())
}

/// 输入必须是普通单卷、未加密、非空的 ZIP。
fn validate_plain_zip(archive: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(archive)
        .with_context(|| format!("无法读取输入 {}", archive.display()))?;
    ensure!(meta.is_file(), "输入 {} 不是普通文件", archive.display());
    ensure!(
        !is_reparse_point(&meta),
        "输入 {} 是重解析点/符号链接，拒绝处理",
        archive.display()
    );
    ensure!(
        !is_split_volume(archive),
        "输入 {} 看起来是分卷压缩包，只支持普通单卷 ZIP",
        archive.display()
    );

    let mut head = [0_u8; EXE_SIGNATURE.len()];
    File::open(archive)
        .with_context(|| format!("无法打开输入 {}", archive.display()))?
        .read_exact(&mut head)
        .with_context(|| format!("无法读取输入 {}", archive.display()))?;
    ensure!(
        head != EXE_SIGNATURE,
        "输入 {} 已是可执行文件（自解压包或其它 PE），拒绝再次封装",
        archive.display()
    );
    ensure!(
        head == ZIP_SIGNATURE,
        "输入 {} 不是普通 ZIP（文件头不是 PK）；仅支持未加密、单卷、非空的 ZIP",
        archive.display()
    );

    let zip = ZipArchive::new(BufReader::new(
        File::open(archive).with_context(|| format!("无法打开输入 {}", archive.display()))?,
    ))
    .with_context(|| format!("无法解析 ZIP {}", archive.display()))?;
    let count = zip.len();
    ensure!(
        count > 0,
        "ZIP {} 没有任何条目，拒绝生成空自解压包",
        archive.display()
    );
    for index in 0..count {
        let entry = zip
            .by_index_data(index)
            .with_context(|| format!("读取 {} 的第 {index} 个条目失败", archive.display()))?;
        let name = entry.name()?.into_owned();
        ensure!(
            !entry.encrypted(),
            "ZIP {} 的条目 {name:?} 已加密，自解压包只支持未加密 ZIP",
            archive.display()
        );
        ensure!(
            !entry.is_symlink(),
            "ZIP {} 的条目 {name:?} 是符号链接，拒绝生成自解压包",
            archive.display()
        );
        crate::safe_path(&name)
            .with_context(|| format!("ZIP {} 的条目名 {name:?} 不安全", archive.display()))?;
    }
    Ok(())
}

/// 目标路径必须以 `.exe` 结尾、尚不存在，且父目录可用；返回父目录。
fn validate_destination(dest: &Path) -> Result<PathBuf> {
    let extension = dest
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    ensure!(
        extension.eq_ignore_ascii_case("exe"),
        "输出文件必须使用 .exe 扩展名: {}",
        dest.display()
    );
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            ensure!(
                !is_reparse_point(&meta),
                "输出 {} 是重解析点/符号链接，拒绝覆盖",
                dest.display()
            );
            bail!("输出 {} 已存在，拒绝覆盖", dest.display());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("无法检查输出 {}", dest.display()));
        }
    }

    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let meta = fs::symlink_metadata(&parent)
        .with_context(|| format!("目标目录 {} 不存在", parent.display()))?;
    ensure!(meta.is_dir(), "目标目录 {} 不是目录", parent.display());
    Ok(parent)
}

/// 是否是分卷压缩包的卷名：`.001`、`.z01`、`.r01`、`.c01` 之类。
fn is_split_volume(archive: &Path) -> bool {
    let Some(extension) = archive.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let lower = extension.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.len() != 3 {
        return false;
    }
    if bytes.iter().all(u8::is_ascii_digit) {
        return true;
    }
    matches!(bytes[0], b'z' | b'r' | b'c') && bytes[1].is_ascii_digit() && bytes[2].is_ascii_digit()
}

/// 是否是重解析点（符号链接、目录联接等）；Windows 上按文件属性判断。
#[cfg(windows)]
fn is_reparse_point(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// 是否是重解析点；非 Windows 平台按符号链接判断（仅用于语法与测试覆盖）。
#[cfg(not(windows))]
fn is_reparse_point(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: &[u8] = b"hello newzip sfx";

    /// 构造一个只用于测试的假前缀：以 MZ 开头，但绝不会被执行。
    fn sample_prefix(dir: &Path) -> PathBuf {
        let path = dir.join(PREFIX_NAME);
        let mut data = Vec::new();
        data.extend_from_slice(b"MZ");
        data.extend(std::iter::repeat_n(0x90_u8, 0x800));
        data.extend_from_slice(b"sample prefix, never executed");
        fs::write(&path, &data).unwrap();
        path
    }

    /// 构造一个普通 ZIP（两个文件 + 一个子目录），返回其路径。
    fn sample_zip(dir: &Path) -> PathBuf {
        let root = dir.join("tree");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), PAYLOAD).unwrap();
        fs::write(root.join("sub").join("b.txt"), b"nested").unwrap();
        let archive = dir.join("payload.zip");
        crate::create(&archive, &root).unwrap();
        archive
    }

    /// 手写一个只有 EOCD 的空 ZIP（22 字节、0 条目）。
    fn empty_zip_bytes() -> Vec<u8> {
        let mut bytes = Vec::with_capacity(22);
        bytes.extend_from_slice(b"PK\x05\x06");
        bytes.extend_from_slice(&[0_u8; 18]);
        bytes
    }

    #[test]
    fn creates_readable_sfx_that_extracts_and_never_overwrites() {
        let td = tempfile::tempdir().unwrap();
        let prefix = sample_prefix(td.path());
        let archive = sample_zip(td.path());
        let out = td.path().join("setup.exe");

        create_sfx_with_prefix(&prefix, &archive, &out).unwrap();

        // 输出必须恰好是“前缀 + 原 ZIP 字节”，且不启动任何程序。
        let produced = fs::read(&out).unwrap();
        let prefix_bytes = fs::read(&prefix).unwrap();
        assert_eq!(&produced[..prefix_bytes.len()], prefix_bytes.as_slice());
        assert_eq!(
            &produced[prefix_bytes.len()..],
            fs::read(&archive).unwrap().as_slice(),
            "ZIP 字节必须原样追加"
        );

        // 普通 ZIP 入口仍能 list/test/extract 生成的 EXE。
        let entries = crate::list(&out).unwrap();
        assert_eq!(entries.len(), 3, "两个文件 + 一个子目录");
        crate::test(&out).unwrap();

        let extracted = td.path().join("extracted");
        crate::extract(&out, &extracted, 2).unwrap();
        assert_eq!(fs::read(extracted.join("a.txt")).unwrap(), PAYLOAD);
        assert_eq!(
            fs::read(extracted.join("sub").join("b.txt")).unwrap(),
            b"nested"
        );

        // 已存在时拒绝覆盖，内容保持不变。
        let before = fs::read(&out).unwrap();
        let error = create_sfx_with_prefix(&prefix, &archive, &out).unwrap_err();
        assert!(error.to_string().contains("已存在"), "错误的错误: {error}");
        assert_eq!(fs::read(&out).unwrap(), before);

        // 不残留临时文件。
        let leftovers = fs::read_dir(td.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".newzip-sfx-")
            })
            .count();
        assert_eq!(leftovers, 0, "不应保留临时文件");
    }

    #[test]
    fn rejects_executable_and_non_zip_inputs() {
        let td = tempfile::tempdir().unwrap();
        let prefix = sample_prefix(td.path());
        let out = td.path().join("setup.exe");

        let exe_input = td.path().join("existing.exe");
        fs::write(&exe_input, b"MZ fake self-extracting payload").unwrap();
        let error = create_sfx_with_prefix(&prefix, &exe_input, &out).unwrap_err();
        assert!(
            error.to_string().contains("可执行文件"),
            "错误的错误: {error}"
        );
        assert!(!out.exists(), "失败时不得留下输出文件");

        let text = td.path().join("notes.txt");
        fs::write(&text, b"just text").unwrap();
        let error = create_sfx_with_prefix(&prefix, &text, &out).unwrap_err();
        assert!(error.to_string().contains("PK"), "错误的错误: {error}");
        assert!(!out.exists(), "失败时不得留下输出文件");
    }

    #[test]
    fn rejects_empty_zip_split_volume_and_bad_destination() {
        let td = tempfile::tempdir().unwrap();
        let prefix = sample_prefix(td.path());
        let out = td.path().join("setup.exe");

        let empty = td.path().join("empty.zip");
        fs::write(&empty, empty_zip_bytes()).unwrap();
        let error = create_sfx_with_prefix(&prefix, &empty, &out).unwrap_err();
        assert!(
            error.to_string().contains("没有任何条目"),
            "错误的错误: {error}"
        );
        assert!(!out.exists());

        let archive = sample_zip(td.path());
        let split = td.path().join("payload.zip.001");
        fs::copy(&archive, &split).unwrap();
        let error = create_sfx_with_prefix(&prefix, &split, &out).unwrap_err();
        assert!(error.to_string().contains("分卷"), "错误的错误: {error}");
        assert!(!out.exists());

        let bad = td.path().join("setup.zip");
        let error = create_sfx_with_prefix(&prefix, &archive, &bad).unwrap_err();
        assert!(error.to_string().contains(".exe"), "错误的错误: {error}");
        assert!(!bad.exists());
    }

    /// 用同目录真实的 `newzip-sfx.exe` 前缀走公开入口 [`create_sfx`]。
    ///
    /// 验收时把编译好的前缀复制到测试程序目录（`target/<profile>/deps` 或其
    /// 上级），再显式运行：
    ///
    /// ```text
    /// cargo test --all-features -- --ignored real_prefix_creates_readable_sfx
    /// ```
    ///
    /// 本测试只读取前缀字节写入临时 EXE，随后用 list/test/extract 验证，
    /// 绝不启动生成的 EXE。
    #[test]
    #[ignore = "需要同目录真实的 newzip-sfx.exe 前缀，验收时显式运行"]
    fn real_prefix_creates_readable_sfx() {
        let current = std::env::current_exe().expect("无法定位测试程序自身路径");
        let prefix = current
            .parent()
            .expect("测试程序没有父目录")
            .join(PREFIX_NAME);
        assert!(
            prefix.is_file(),
            "缺少真实前缀 {}（请把 newzip-sfx.exe 复制到测试程序目录）",
            prefix.display()
        );
        // 真实前缀必须是 Windows 可执行文件，保证公开入口能通过校验。
        let prefix_bytes = fs::read(&prefix).unwrap();
        assert!(
            prefix_bytes.len() > EXE_SIGNATURE.len() && prefix_bytes.starts_with(&EXE_SIGNATURE),
            "前缀 {} 不是有效的 PE 文件",
            prefix.display()
        );

        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path());
        let out = td.path().join("real-prefix.exe");

        create_sfx(&archive, &out).expect("create_sfx 应能使用真实前缀生成自解压包");

        // 生成物必须恰好是“真实前缀 + 原 ZIP 字节”。
        let produced = fs::read(&out).unwrap();
        assert!(produced.starts_with(&prefix_bytes), "前缀字节未原样写入");
        assert_eq!(
            &produced[prefix_bytes.len()..],
            fs::read(&archive).unwrap().as_slice(),
            "ZIP 字节必须原样追加"
        );

        // list / test / extract 三个公开入口都要能读生成的 EXE。
        let entries = crate::list(&out).unwrap();
        assert_eq!(entries.len(), 3, "两个文件 + 一个子目录");
        crate::test(&out).unwrap();

        let extracted = td.path().join("extracted");
        crate::extract(&out, &extracted, 2).unwrap();
        assert_eq!(fs::read(extracted.join("a.txt")).unwrap(), PAYLOAD);
        assert_eq!(
            fs::read(extracted.join("sub").join("b.txt")).unwrap(),
            b"nested"
        );
    }

    #[test]
    fn missing_prefix_is_reported() {
        let td = tempfile::tempdir().unwrap();
        let archive = sample_zip(td.path());
        let out = td.path().join("setup.exe");
        let error =
            create_sfx_with_prefix(&td.path().join(PREFIX_NAME), &archive, &out).unwrap_err();
        assert!(error.to_string().contains("前缀"), "错误的错误: {error}");
        assert!(!out.exists());
    }
}
