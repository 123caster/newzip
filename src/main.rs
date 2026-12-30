use clap::{Parser, Subcommand, ValueEnum};

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use zeroize::Zeroizing;

/// 解析 `--jobs` 参数，限制在 1..=32 范围内。
fn parse_jobs(value: &str) -> std::result::Result<usize, String> {
    let jobs: usize = value
        .parse()
        .map_err(|_| format!("无效的线程数: {value}"))?;
    if (1..=32).contains(&jobs) {
        Ok(jobs)
    } else {
        Err(format!("线程数必须在 1 到 32 之间: {jobs}"))
    }
}

/// 解析 `--split` 分卷大小（MiB），限制在 1..=524288（512 GiB）范围内。
fn parse_split_mib(value: &str) -> std::result::Result<u64, String> {
    let mib: u64 = value
        .parse()
        .map_err(|_| format!("无效的分卷大小: {value}"))?;
    if (1..=512 * 1024).contains(&mib) {
        Ok(mib)
    } else {
        Err(format!(
            "分卷大小必须在 1 到 {} MiB 之间: {mib}",
            512 * 1024
        ))
    }
}

/// 解析 `--level` Deflate 压缩等级，限制在 0..=9；省略时沿用库默认（等级 6）。
fn parse_zip_level(value: &str) -> std::result::Result<u32, String> {
    let level: u32 = value
        .parse()
        .map_err(|_| format!("无效的压缩等级: {value}"))?;
    if level <= 9 {
        Ok(level)
    } else {
        Err(format!("压缩等级必须在 0 到 9 之间: {level}"))
    }
}

/// 解析 `--scan-max <MiB>` 扫描上限，限制在 1..=4096（4 GiB）范围内。
fn parse_scan_mib(value: &str) -> std::result::Result<u64, String> {
    let mib: u64 = value
        .parse()
        .map_err(|_| format!("无效的扫描上限: {value}"))?;
    if (1..=4096).contains(&mib) {
        Ok(mib)
    } else {
        Err(format!("扫描上限必须在 1 到 4096 MiB 之间: {mib}"))
    }
}

/// NewZip —— 命令行压缩工具：创建、列出、校验与解压 ZIP/7z/RAR/TAR/ISO/CAB/
/// gzip/xz/bz2 等压缩包。
#[derive(Parser)]
#[command(
    name = "newzip",
    version,
    about = "NewZip 命令行压缩工具",
    long_about = "创建、列出、校验和解压 ZIP/7z/RAR/TAR/ISO/CAB/gzip/xz/bz2 等压缩包。\n\
        示例：newzip create out.zip ./src | newzip list out.zip | \
        newzip test out.zip | newzip extract out.zip ./dest --jobs 8 | \
        newzip read out.zip 0 > entry.bin"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Schedule {
    Count,
    Balanced,
    Auto,
}

#[derive(Subcommand)]
enum Command {
    /// 创建压缩包：将一个或多个输入文件或目录打包为 ZIP
    #[command(name = "create")]
    Create {
        /// 输出的 ZIP 压缩包路径
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 要打包的输入文件或目录（可多个）
        #[arg(value_name = "INPUT", required = true)]
        inputs: Vec<PathBuf>,
        /// 按大小切分为 <archive>.001 … 数字分卷（单位 MiB）；完成后
        /// ARCHIVE 本身不存在，落盘的是卷组
        #[arg(long, value_name = "MIB", value_parser = parse_split_mib)]
        split: Option<u64>,
        /// 按大小切分为 <stem>.z01 … <stem>.zip 传统分卷（单位 MiB，与
        /// WinRAR/Bandizip 布局一致；ARCHIVE 是尾卷 .zip，不能与 --split 同用）
        #[arg(long, value_name = "MIB", value_parser = parse_split_mib, conflicts_with = "split")]
        classic_split: Option<u64>,
        /// 完成后向标准错误输出单行 JSON 统计信息
        #[arg(long)]
        stats: bool,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
        /// Deflate 压缩等级 0–9（省略时保持库默认等级 6；与 Bandizip 档位一致）
        #[arg(long, value_name = "0-9", value_parser = parse_zip_level)]
        level: Option<u32>,
    },
    /// 列出压缩包内容（每行输出：大小<TAB>名称）
    #[command(name = "list")]
    List {
        /// 要列出的压缩包路径
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 校验压缩包完整性（CRC 与结构）
    #[command(name = "test")]
    Test {
        /// 要校验的压缩包路径
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 解压压缩包到目标目录
    #[command(name = "extract")]
    Extract {
        /// 要解压的压缩包路径
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 解压目标目录
        #[arg(value_name = "DEST")]
        dest: PathBuf,
        /// 并行解压线程数（默认 4；auto 调度时作为上限）
        #[arg(long, default_value_t = 4, value_name = "N", value_parser = parse_jobs)]
        jobs: usize,
        /// ZIP 解压调度方式（count 保持旧行为，auto 自动调度）
        #[arg(long, value_enum, default_value_t = Schedule::Count)]
        schedule: Schedule,
        /// 解压完成后向标准错误输出单行 JSON 统计信息
        #[arg(long)]
        stats: bool,
        /// 把源包的下载来源标记（Zone.Identifier）尽力带到解出的每个文件
        #[arg(long)]
        propagate_zone: bool,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 读取单个条目：将原始数据写入标准输出
    #[command(name = "read")]
    Read {
        /// 要读取的压缩包路径
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 条目索引（从 0 开始）
        #[arg(value_name = "INDEX")]
        index: usize,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 把 7Z/RAR/TAR 等容器转换为单文件 ZIP（源包只读，输出不覆盖已有文件）
    #[command(name = "convert")]
    Convert {
        /// 要转换的源压缩包（只读）
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 输出的 ZIP 路径（必须不存在，绝不覆盖）
        #[arg(value_name = "OUTPUT")]
        output: PathBuf,
        /// 用同一密码加密输出的 ZIP（与源密码相同的 AES-256 口令）
        #[arg(long)]
        encrypt: bool,
        /// Deflate 压缩等级 0–9（省略时保持库默认等级 6）
        #[arg(long, value_name = "0-9", value_parser = parse_zip_level)]
        level: Option<u32>,
        /// 完成后向标准错误输出单行 JSON 统计信息
        #[arg(long)]
        stats: bool,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 修复损坏的 ZIP：把可独立验证的条目抢救到新包，绝不改动源包
    #[command(name = "repair")]
    Repair {
        /// 要修复的 ZIP 压缩包路径（只读）
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 修复输出包路径（必须不存在，绝不覆盖）
        #[arg(value_name = "OUTPUT")]
        output: PathBuf,
        /// 完成后向标准错误输出单行 JSON 修复报告
        #[arg(long)]
        stats: bool,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 恶意软件扫描：把压缩包原始字节交给 Windows AMSI（判定由系统防护软件给出）
    #[command(name = "scan")]
    Scan {
        /// 要扫描的压缩包路径（只读）
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        /// 扫描上限（MiB，默认 100；超限只扫前 N 字节并在结果里注明）
        #[arg(long = "scan-max", value_name = "MIB", default_value_t = 100, value_parser = parse_scan_mib)]
        max_mib: u64,
        /// 完成后向标准错误输出单行 JSON 扫描结果
        #[arg(long)]
        stats: bool,
        /// 逐项扫描：解出包内每个文件条目再送 AMSI（加密条目与超限条目记为跳过）
        #[arg(long)]
        entries: bool,
        /// 逐项扫描时单条目解出上限（MiB，默认 32）
        #[arg(long = "entry-max", value_name = "MIB", default_value_t = 32, value_parser = parse_scan_mib)]
        entry_max_mib: u64,
        /// 逐项扫描时本次允许解出的总量上限（MiB，默认 512）
        #[arg(long = "entry-total", value_name = "MIB", default_value_t = 512, value_parser = parse_scan_mib)]
        entry_total_mib: u64,
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
    },
}

/// 仅从管道/重定向的标准输入读取一行密码，并去掉行尾 CR/LF。
///
/// `--password-stdin` 无法关闭终端回显，因此标准输入是终端时直接报错，
/// 提示改用管道或重定向；密码缓冲使用 [`Zeroizing`]，离开作用域时清零。
fn read_password(password_stdin: bool) -> anyhow::Result<Option<Zeroizing<String>>> {
    if !password_stdin {
        return Ok(None);
    }

    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        anyhow::bail!(
            "--password-stdin 只接受管道/重定向输入，不接受终端交互；\
             请改用 `... --password-stdin < 密码文件` 或由管道传入"
        );
    }

    let mut line = Zeroizing::new(String::new());
    stdin.read_line(&mut line)?;
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(Some(line))
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Create {
            archive,
            inputs,
            split,
            classic_split,
            stats,
            password_stdin,
            level,
        } => {
            let password = read_password(password_stdin)?;
            let password = password.as_deref().map(String::as_str);
            let zip_options = newzip::ZipOptions {
                compression_level: level,
            };
            let started = std::time::Instant::now();
            if let Some(mib) = split {
                let report = newzip::create_zip_split_with_options(
                    &archive,
                    &inputs,
                    password,
                    mib * 1024 * 1024,
                    &|_, _, _| {},
                    &std::sync::atomic::AtomicBool::new(false),
                    zip_options,
                )?;
                if stats {
                    eprintln!(
                        "{{\"engine\":\"native\",\"mode\":\"split\",\"volumes\":{},\"total_bytes\":{},\"total_us\":{}}}",
                        report.volume_count,
                        report.total_bytes,
                        started.elapsed().as_micros()
                    );
                }
            } else if let Some(mib) = classic_split {
                let report = newzip::create_zip_classic_with_options(
                    &archive,
                    &inputs,
                    password,
                    mib * 1024 * 1024,
                    &|_, _, _| {},
                    &std::sync::atomic::AtomicBool::new(false),
                    zip_options,
                )?;
                if stats {
                    eprintln!(
                        "{{\"engine\":\"native\",\"mode\":\"classic-split\",\"volumes\":{},\"total_bytes\":{},\"total_us\":{}}}",
                        report.volume_count,
                        report.total_bytes,
                        started.elapsed().as_micros()
                    );
                }
            } else {
                newzip::create_many_with_options(
                    &archive,
                    &inputs,
                    password,
                    &|_, _, _| {},
                    zip_options,
                )?;
                if stats {
                    let total_bytes = std::fs::metadata(&archive)
                        .map(|meta| meta.len())
                        .unwrap_or(0);
                    eprintln!(
                        "{{\"engine\":\"native\",\"mode\":\"single\",\"total_bytes\":{},\"total_us\":{}}}",
                        total_bytes,
                        started.elapsed().as_micros()
                    );
                }
            }
        }
        Command::List {
            archive,
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            for entry in
                newzip::list_with_password(&archive, password.as_deref().map(String::as_str))?
            {
                println!("{}\t{}", entry.size, entry.name);
            }
        }
        Command::Test {
            archive,
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            newzip::test_with_password(&archive, password.as_deref().map(String::as_str))?;
        }
        Command::Extract {
            archive,
            dest,
            jobs,
            schedule,
            stats,
            propagate_zone,
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            let password = password.as_deref().map(String::as_str);
            if schedule == Schedule::Count && !stats {
                newzip::extract_with_password(&archive, &dest, jobs, password)?;
            } else {
                let report = newzip::extract_with_stats(
                    &archive,
                    &dest,
                    jobs,
                    password,
                    schedule == Schedule::Balanced,
                    schedule == Schedule::Auto,
                )?;
                if stats {
                    eprintln!("{report}");
                }
            }
            if propagate_zone {
                let (applied, skipped) = newzip::zone::propagate_zone(&archive, &dest);
                eprintln!("{{\"zone_applied\":{applied},\"zone_skipped\":{skipped}}}");
            }
        }
        Command::Read {
            archive,
            index,
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            newzip::stream_entry(
                &archive,
                index,
                password.as_deref().map(String::as_str),
                &mut out,
            )?;
            out.flush()?;
        }
        Command::Convert {
            archive,
            output,
            encrypt,
            level,
            stats,
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            let password = password.as_deref().map(String::as_str);
            // 输出加密只复用同一个口令：用户明确选择 --encrypt 才生效。
            let output_password = if encrypt { password } else { None };
            let started = std::time::Instant::now();
            let report = newzip::convert_to_zip(
                &archive,
                &output,
                password,
                output_password,
                newzip::ZipOptions {
                    compression_level: level,
                },
                &|_, _, _| {},
                &std::sync::atomic::AtomicBool::new(false),
            )?;
            eprintln!("{}", report.summary());
            for note in &report.notes {
                eprintln!("注意\t{note}");
            }
            if stats {
                eprintln!(
                    "{{\"engine\":\"native\",\"mode\":\"convert\",\"files\":{},\"bytes\":{},\"encrypted\":{},\"total_us\":{}}}",
                    report.files,
                    report.bytes,
                    report.encrypted_output,
                    started.elapsed().as_micros()
                );
            }
        }
        Command::Repair {
            archive,
            output,
            stats,
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            let started = std::time::Instant::now();
            let report = newzip::repair_zip(
                &archive,
                &output,
                password.as_deref().map(String::as_str),
                &|_, _, _| {},
                &std::sync::atomic::AtomicBool::new(false),
            )?;
            for (name, reason) in &report.corrupted {
                eprintln!("损坏\t{name}\t{reason}");
            }
            for (name, reason) in &report.unverifiable {
                eprintln!("无法确认\t{name}\t{reason}");
            }
            eprintln!("{}", report.summary());
            if stats {
                eprintln!(
                    "{{\"engine\":\"native\",\"mode\":\"repair\",\"recovered\":{},\"recovered_bytes\":{},\"corrupted\":{},\"unverifiable\":{},\"total_us\":{}}}",
                    report.recovered.len(),
                    report.recovered_bytes,
                    report.corrupted.len(),
                    report.unverifiable.len(),
                    started.elapsed().as_micros()
                );
            }
        }
        Command::Scan {
            archive,
            max_mib,
            stats,
            entries,
            entry_max_mib,
            entry_total_mib,
            password_stdin,
        } => {
            let started = std::time::Instant::now();
            if entries {
                let password = read_password(password_stdin)?;
                let options = newzip::amsi::EntryScanOptions {
                    entry_max_bytes: entry_max_mib * 1024 * 1024,
                    // 两个上限都按用户显式给的值执行，不做「悄悄抬高总量」的修正：
                    // 把总量设得比单条还小，就应当一个条目都不扫并在报告里写明原因。
                    total_bytes: entry_total_mib * 1024 * 1024,
                    ..newzip::amsi::EntryScanOptions::default()
                };
                let report = newzip::amsi::scan_entries(
                    &archive,
                    password.as_deref().map(String::as_str),
                    &options,
                    &|_, _| {},
                )?;
                for item in &report.items {
                    let detail = match &item.verdict {
                        newzip::amsi::EntryVerdict::Scanned(outcome) => match outcome {
                            newzip::amsi::AmsiOutcome::Threat { description, .. } => {
                                format!("\t{description}")
                            }
                            newzip::amsi::AmsiOutcome::Unavailable { reason } => {
                                format!("\t{reason}")
                            }
                            newzip::amsi::AmsiOutcome::Clean { .. } => String::new(),
                        },
                        newzip::amsi::EntryVerdict::Skipped(reason) => format!("\t{reason}"),
                    };
                    eprintln!(
                        "{}\t{}\t{}{}",
                        item.verdict.status_word(),
                        item.size,
                        item.name,
                        detail
                    );
                }
                eprintln!("{}", report.summary());
                if stats {
                    let status = if report.threats() > 0 {
                        "threat"
                    } else if report.skipped() > 0 || !report.is_complete() {
                        "incomplete"
                    } else if report.unavailable() > 0 {
                        "unavailable"
                    } else {
                        "clean"
                    };
                    eprintln!(
                        "{{\"engine\":\"native\",\"mode\":\"scan-entries\",\"status\":\"{status}\",\"items\":{},\"clean\":{},\"threats\":{},\"unavailable\":{},\"skipped\":{},\"scanned_bytes\":{},\"complete\":{},\"total_us\":{}}}",
                        report.items.len(),
                        report.clean(),
                        report.threats(),
                        report.unavailable(),
                        report.skipped(),
                        report.scanned_bytes,
                        report.is_complete(),
                        started.elapsed().as_micros()
                    );
                }
                if report.threats() > 0 {
                    std::process::exit(2);
                }
                return Ok(());
            }
            let (outcome, limit) = newzip::amsi::scan_file_capped(&archive, max_mib * 1024 * 1024)?;
            eprintln!("AMSI 扫描：{}", outcome.status_word());
            eprintln!("{}", limit.note());
            if let newzip::amsi::AmsiOutcome::Threat {
                description,
                offset,
            } = &outcome
            {
                eprintln!("威胁\t{description}\t偏移 {offset}");
            }
            if let newzip::amsi::AmsiOutcome::Unavailable { reason } = &outcome {
                eprintln!("不可用\t{reason}");
            }
            if stats {
                let status = match &outcome {
                    newzip::amsi::AmsiOutcome::Clean { .. } => "clean",
                    newzip::amsi::AmsiOutcome::Threat { .. } => "threat",
                    newzip::amsi::AmsiOutcome::Unavailable { .. } => "unavailable",
                };
                eprintln!(
                    "{{\"engine\":\"native\",\"mode\":\"scan\",\"status\":\"{status}\",\"scanned_bytes\":{},\"total_bytes\":{},\"partial\":{},\"total_us\":{}}}",
                    limit.scanned_bytes,
                    limit.total_bytes,
                    limit.is_partial(),
                    started.elapsed().as_micros()
                );
            }
            if matches!(outcome, newzip::amsi::AmsiOutcome::Threat { .. }) {
                std::process::exit(2);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 解析一条 `extract` 命令行，返回 `(archive, dest, jobs, schedule, stats)`。
    fn parse_extract(
        args: &[&str],
    ) -> std::result::Result<(PathBuf, PathBuf, usize, Schedule, bool), clap::Error> {
        let argv = std::iter::once("newzip")
            .chain(std::iter::once("extract"))
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        match Cli::try_parse_from(argv)?.command {
            Command::Extract {
                archive,
                dest,
                jobs,
                schedule,
                stats,
                ..
            } => Ok((archive, dest, jobs, schedule, stats)),
            _ => panic!("期望 extract 子命令"),
        }
    }

    #[test]
    fn extract_defaults_keep_old_behavior() {
        let (archive, dest, jobs, schedule, stats) =
            parse_extract(&["a.zip", "out"]).expect("默认参数应可解析");
        assert_eq!(archive, PathBuf::from("a.zip"));
        assert_eq!(dest, PathBuf::from("out"));
        assert_eq!(jobs, 4);
        assert_eq!(schedule, Schedule::Count);
        assert!(!stats);
    }

    #[test]
    fn extract_accepts_all_schedule_values() {
        for (value, expected) in [
            ("count", Schedule::Count),
            ("balanced", Schedule::Balanced),
            ("auto", Schedule::Auto),
        ] {
            let (_, _, _, schedule, _) =
                parse_extract(&["a.zip", "out", "--schedule", value]).expect("应接受合法调度值");
            assert_eq!(schedule, expected, "--schedule {value}");
        }
        // `=` 形式同样合法。
        let (_, _, _, schedule, _) =
            parse_extract(&["a.zip", "out", "--schedule=auto"]).expect("应接受 --schedule=auto");
        assert_eq!(schedule, Schedule::Auto);
    }

    #[test]
    fn extract_rejects_unknown_schedule() {
        assert!(parse_extract(&["a.zip", "out", "--schedule", "turbo"]).is_err());
    }

    #[test]
    fn extract_stats_flag() {
        let (_, _, _, schedule, stats) =
            parse_extract(&["a.zip", "out", "--stats"]).expect("--stats 应可解析");
        assert!(stats);
        assert_eq!(schedule, Schedule::Count);

        let (_, _, _, schedule, stats) =
            parse_extract(&["a.zip", "out", "--stats", "--schedule", "balanced"])
                .expect("--stats 与 --schedule 可组合");
        assert!(stats);
        assert_eq!(schedule, Schedule::Balanced);
    }

    #[test]
    fn extract_jobs_bounds() {
        for value in ["1", "4", "32"] {
            let (_, _, jobs, _, _) =
                parse_extract(&["a.zip", "out", "--jobs", value]).expect("--jobs 1..=32 应可解析");
            assert_eq!(jobs, value.parse::<usize>().unwrap());
        }
        assert!(parse_extract(&["a.zip", "out", "--jobs", "0"]).is_err());
        assert!(parse_extract(&["a.zip", "out", "--jobs", "33"]).is_err());
    }

    #[test]
    fn extract_jobs_with_auto_schedule_is_still_bounded() {
        let (_, _, jobs, schedule, stats) = parse_extract(&[
            "a.zip",
            "out",
            "--jobs",
            "16",
            "--schedule",
            "auto",
            "--stats",
        ])
        .expect("auto 调度下 --jobs 作为上限仍可解析");
        assert_eq!(jobs, 16);
        assert_eq!(schedule, Schedule::Auto);
        assert!(stats);
    }

    /// 解析一条 `create` 命令行，返回 `(archive, split_mib, classic_split_mib, stats)`。
    fn parse_create(
        args: &[&str],
    ) -> std::result::Result<(PathBuf, Option<u64>, Option<u64>, bool), clap::Error> {
        let argv = std::iter::once("newzip")
            .chain(std::iter::once("create"))
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        match Cli::try_parse_from(argv)?.command {
            Command::Create {
                archive,
                split,
                classic_split,
                stats,
                ..
            } => Ok((archive, split, classic_split, stats)),
            _ => panic!("期望 create 子命令"),
        }
    }

    #[test]
    fn create_defaults_keep_old_behavior() {
        let (archive, split, classic_split, stats) =
            parse_create(&["out.zip", "in"]).expect("默认参数应可解析");
        assert_eq!(archive, PathBuf::from("out.zip"));
        assert_eq!(split, None);
        assert_eq!(classic_split, None);
        assert!(!stats);
    }

    #[test]
    fn create_split_bounds() {
        for value in ["1", "700", "524288"] {
            let (_, split, _, _) = parse_create(&["out.zip", "in", "--split", value])
                .expect("--split 1..=524288 应可解析");
            assert_eq!(split, Some(value.parse::<u64>().unwrap()));
        }
        assert!(parse_create(&["out.zip", "in", "--split", "0"]).is_err());
        assert!(parse_create(&["out.zip", "in", "--split", "524289"]).is_err());
        assert!(parse_create(&["out.zip", "in", "--split", "abc"]).is_err());
    }

    #[test]
    fn create_stats_and_split_combine() {
        let (_, split, _, stats) =
            parse_create(&["out.zip", "a", "b", "--split", "700", "--stats"])
                .expect("--split 与 --stats 可组合");
        assert_eq!(split, Some(700));
        assert!(stats);
    }

    #[test]
    fn create_classic_split_parses_and_conflicts() {
        let (_, split, classic_split, stats) =
            parse_create(&["out.zip", "a", "--classic-split", "700", "--stats"])
                .expect("--classic-split 与 --stats 可组合");
        assert_eq!(classic_split, Some(700));
        assert_eq!(split, None);
        assert!(stats);
        // 两种分卷布局互斥。
        assert!(parse_create(&["out.zip", "a", "--split", "1", "--classic-split", "1"]).is_err());
        // 沿用同一大小边界解析器。
        assert!(parse_create(&["out.zip", "a", "--classic-split", "0"]).is_err());
        assert!(parse_create(&["out.zip", "a", "--classic-split", "abc"]).is_err());
    }

    /// 解析一条 `repair` 命令行，返回 `(archive, output, stats, password_stdin)`。
    fn parse_repair(
        args: &[&str],
    ) -> std::result::Result<(PathBuf, PathBuf, bool, bool), clap::Error> {
        let argv = std::iter::once("newzip")
            .chain(std::iter::once("repair"))
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        match Cli::try_parse_from(argv)?.command {
            Command::Repair {
                archive,
                output,
                stats,
                password_stdin,
            } => Ok((archive, output, stats, password_stdin)),
            _ => panic!("期望 repair 子命令"),
        }
    }

    #[test]
    fn repair_requires_both_paths_and_accepts_flags() {
        assert!(parse_repair(&["only.zip"]).is_err(), "缺输出路径必须拒绝");
        let (archive, output, stats, password_stdin) =
            parse_repair(&["bad.zip", "fixed.zip"]).expect("默认参数应可解析");
        assert_eq!(archive, PathBuf::from("bad.zip"));
        assert_eq!(output, PathBuf::from("fixed.zip"));
        assert!(!stats);
        assert!(!password_stdin);
        let (_, _, stats, password_stdin) =
            parse_repair(&["bad.zip", "fixed.zip", "--stats", "--password-stdin"])
                .expect("--stats 与 --password-stdin 可组合");
        assert!(stats);
        assert!(password_stdin);
    }

    /// 解析一条 `scan` 命令行，返回 `(archive, max_mib, stats, entries, entry_max, entry_total)`。
    #[allow(clippy::type_complexity)]
    fn parse_scan(
        args: &[&str],
    ) -> std::result::Result<(PathBuf, u64, bool, bool, u64, u64), clap::Error> {
        let argv = std::iter::once("newzip")
            .chain(std::iter::once("scan"))
            .chain(args.iter().copied())
            .collect::<Vec<_>>();
        match Cli::try_parse_from(argv)?.command {
            Command::Scan {
                archive,
                max_mib,
                stats,
                entries,
                entry_max_mib,
                entry_total_mib,
                ..
            } => Ok((
                archive,
                max_mib,
                stats,
                entries,
                entry_max_mib,
                entry_total_mib,
            )),
            _ => panic!("期望 scan 子命令"),
        }
    }

    #[test]
    fn scan_defaults_and_bounds() {
        let (archive, max_mib, stats, entries, entry_max, entry_total) =
            parse_scan(&["a.zip"]).expect("默认参数应可解析");
        assert_eq!(archive, PathBuf::from("a.zip"));
        assert_eq!(max_mib, 100, "默认上限 100 MiB");
        assert!(!stats);
        assert!(!entries, "默认仍是原始字节扫描");
        assert_eq!(entry_max, 32);
        assert_eq!(entry_total, 512);
        let (_, max_mib, stats, entries, entry_max, entry_total) = parse_scan(&[
            "a.zip",
            "--scan-max",
            "512",
            "--stats",
            "--entries",
            "--entry-max",
            "8",
            "--entry-total",
            "64",
        ])
        .expect("显式上限可解析");
        assert_eq!(max_mib, 512);
        assert!(stats);
        assert!(entries);
        assert_eq!(entry_max, 8);
        assert_eq!(entry_total, 64);
        assert!(parse_scan(&["a.zip", "--scan-max", "0"]).is_err());
        assert!(parse_scan(&["a.zip", "--scan-max", "4097"]).is_err());
        assert!(parse_scan(&["a.zip", "--entry-max", "0"]).is_err());
        assert!(parse_scan(&["a.zip", "--entry-total", "4097"]).is_err());
        assert!(parse_scan(&[]).is_err(), "缺路径必须拒绝");
    }
}
