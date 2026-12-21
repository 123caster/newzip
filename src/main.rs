use clap::{Parser, Subcommand};

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use zeroize::Zeroizing;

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
        /// 从管道/重定向的标准输入读取一行密码（不接受终端输入）
        #[arg(long)]
        password_stdin: bool,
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
        /// 并行解压线程数（默认 4）
        #[arg(long, default_value_t = 4, value_name = "N")]
        jobs: usize,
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
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            newzip::create_many(&archive, &inputs, password.as_deref().map(String::as_str))?;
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
            password_stdin,
        } => {
            let password = read_password(password_stdin)?;
            newzip::extract_with_password(
                &archive,
                &dest,
                jobs,
                password.as_deref().map(String::as_str),
            )?;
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
    }
    Ok(())
}
