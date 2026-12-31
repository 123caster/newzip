#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""NewZip 0.7.0 黑盒格式自检。

只通过命令行调用 newzip，不导入其源码，也不依赖第三方 Python 包。
所有生成物与解压结果都放在本次运行新建的 TemporaryDirectory 中；
--rar-dir 与 --split-zip-dir 只以只读方式引用外部样本。

0.7.0 覆盖 ZIP/JAR（STORED、DEFLATED、BZIP2、LZMA）、TAR、
TGZ（一步解压内层 TAR 条目）、GZ、BZ2、XZ、普通 7Z、文件头加密 7Z、
.7z.001 分卷读取与 Bandizip ZIP 跨卷。前几版把这些格式记为“预期
拒绝”；现在改为实际执行 list/test/extract/read，并按 SHA-256 与独立
结果比对，同时保留旧的拒绝断言：错误密码、截断流和异常分卷仍必须
失败且无残留。

0.7.0 增加 ZIP 跨卷读取：给出 --split-zip-dir 时，先记录真实 Bandizip
样本组（game.z01 至 game.zip）的整组指纹，再复制到临时目录，分别以
game.zip 与 game.z01 为入口执行 list/test/extract/read，并逐文件比对
input/alpha.bin、input/beta.bin、input/gamma.bin 的 SHA-256；随后用另
一份副本删除中间卷，确认缺卷时全部拒绝且没有残留。样本文件只读取、
复制到临时目录，从不执行；未给 --split-zip-dir 时不增加这些用例。

密码只通过标准输入传给 newzip（--password-stdin）与 7z.exe。
7z.exe 只在创建时收到裸 -p；校验（t）与解压（x）不再传 -p，因为
7-Zip 26.06 会把裸 -p 当成空密码，改由 7z 自行提示、经 stdin 应答。
密码不写入命令行、文档、报告或临时文件。

用法：
    python scripts/check-formats.py [newzip.exe 路径]
        [--rar-dir DIR] [--split-zip-dir DIR]
"""

from __future__ import annotations

import bz2
import gzip
import hashlib
import io
import lzma
import os
import secrets
import shutil
import subprocess
import sys
import tarfile
import tempfile
import traceback
import zipfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

REPORT_VERSION = "0.9.1"
REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_EXE = REPO_ROOT / "target" / "release" / "newzip.exe"

FIXED_EPOCH = 1_600_000_000
ZIP_TIME = (1980, 1, 1, 0, 0, 0)
UTF8_FLAG = 0x800
ENCRYPTED_FLAG = 0x1
SEVEN_Z_SIGNATURE = bytes.fromhex("377abcaf271c")

ALPHA_TEXT = (
    "NewZip 格式自检\n"
    "这是可公开的确定性测试数据，不含任何凭据。\n"
    "The quick brown fox jumps over the lazy dog.\n"
    "0123456789\n"
).encode("utf-8")

NESTED_TEXT = (
    "嵌套目录中的 UTF-8 文本。\n"
    "用于检查 ZIP 的 UTF-8 名称标志与解压数据。\n"
    "格式：ZIP / TAR / GZ / BZ2 / XZ\n"
).encode("utf-8")

BLOB = (
    bytes(range(256)) * 8
    + b"NewZip\x00\xffdeterministic-binary-fixture"
    + b"".join(index.to_bytes(2, "little") for index in range(1024))
)


def deterministic_bytes(length: int, seed: bytes) -> bytes:
    """生成确定性的、近似不可压缩的字节，用于强制 7z 分成多卷。"""

    chunks: list[bytes] = []
    total = 0
    counter = 0
    while total < length:
        chunk = hashlib.sha256(seed + counter.to_bytes(4, "little")).digest()
        chunks.append(chunk)
        total += len(chunk)
        counter += 1
    return b"".join(chunks)[:length]


# .7z.001 分卷夹具：384 KiB 不可压缩数据配合 -v64k 会得到足够多的卷。
SPLIT_FILES: dict[str, bytes] = {
    "payload.bin": deterministic_bytes(384 * 1024, b"newzip-split-fixture"),
}

# 插入顺序也是 ZIP 夹具中的条目顺序。
SAMPLE_FILES: dict[str, bytes] = {
    "alpha.txt": ALPHA_TEXT,
    "bin/blob.bin": BLOB,
    "empty.bin": b"",
    "nested/说明.txt": NESTED_TEXT,
}
DIGESTS: dict[str, str] = {
    name: hashlib.sha256(data).hexdigest() for name, data in SAMPLE_FILES.items()
}
SINGLE_PAYLOAD = ALPHA_TEXT

# 多项 create 保留每个输入自身的顶层名称；夹具目录名固定为 input。
# 单项目录 create 沿用旧语义，只存目录内容（不带 input/ 前缀）。
INPUT_DIR_NAME = "input"
LOOSE_NAME = "loose.txt"
LOOSE_TEXT = b"NewZip create_many loose input (deterministic fixture).\n"

# 用 7z.exe 生成加密对照样本时使用的扁平文件集合（名称均为 ASCII）。
CRYPT_FILES: dict[str, bytes] = {
    "alpha.txt": ALPHA_TEXT,
    "blob.bin": BLOB,
    "notes.txt": NESTED_TEXT,
}

# libarchive 测试数据中的两个 RAR5 样本：普通与固实。
RAR_SAMPLES: tuple[tuple[str, str, str], ...] = (
    ("rar_binary_data", "rar_binary_data.rar", "普通 RAR"),
    (
        "rar5_multiple_files_solid",
        "rar5_multiple_files_solid.rar",
        "固实 RAR5",
    ),
)

# Bandizip ZIP 跨卷真实样本（--split-zip-dir）：game.z01 至 game.zip + input/。
SPLIT_ZIP_MAIN_NAME = "game.zip"
SPLIT_ZIP_INPUT_DIR = "input"
SPLIT_ZIP_INPUT_FILES = ("alpha.bin", "beta.bin", "gamma.bin")

USAGE = (
    "用法：python scripts/check-formats.py [newzip.exe 路径] "
    "[--rar-dir DIR] [--split-zip-dir DIR]"
)


class CheckError(RuntimeError):
    """自检无法继续时抛出的错误。"""


@dataclass(frozen=True)
class ProcResult:
    returncode: int
    stdout: bytes
    stderr: bytes
    timed_out: bool = False
    launch_error: str | None = None

    @property
    def ok(self) -> bool:
        return (
            self.launch_error is None
            and not self.timed_out
            and self.returncode == 0
        )


@dataclass
class Row:
    category: str
    label: str
    supported: bool
    expected: str
    independent: str
    list_state: str = "未执行"
    test_state: str = "未执行"
    extract_state: str = "未执行"
    read_state: str = "未执行"
    conclusion: str = ""
    details: list[str] = field(default_factory=list)
    hard_fail: bool = False

    @property
    def skipped(self) -> bool:
        return self.conclusion == "跳过"


def configure_utf8() -> None:
    """即使 Windows 控制台默认代码页不是 UTF-8，也输出可读的中文。"""

    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is None:
            continue
        try:
            reconfigure(encoding="utf-8", errors="backslashreplace", newline="\n")
        except (OSError, ValueError):
            pass

    if os.name == "nt":
        # 让子进程也尽量使用 UTF-8；不影响 Rust 程序的二进制 I/O。
        os.environ.setdefault("PYTHONUTF8", "1")


def decode_output(data: bytes) -> str:
    return data.decode("utf-8", "replace").replace("\r\n", "\n").replace("\r", "\n")


def describe_process_failure(result: ProcResult) -> str:
    if result.launch_error:
        return result.launch_error
    if result.timed_out:
        return "命令超时"
    text = decode_output(result.stderr).strip()
    if not text:
        text = decode_output(result.stdout).strip()
    if not text:
        return f"退出码 {result.returncode}"
    first = text.splitlines()[0].strip()
    return first[:180]


def describe_expected_rejection(result: ProcResult) -> str:
    """预期被拒绝时的摘要：只报退出码，避免把绝对临时路径写进报告。"""

    if result.launch_error:
        return "无法启动"
    if result.timed_out:
        return "命令超时"
    return f"退出码 {result.returncode}"


def run_process(
    args: Sequence[str | os.PathLike[str]],
    *,
    cwd: Path,
    timeout: int = 180,
    stdin_data: bytes | None = None,
) -> ProcResult:
    command = [os.fspath(arg) for arg in args]
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
    options: dict[str, object] = {
        "cwd": os.fspath(cwd),
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
        "timeout": timeout,
        "check": False,
        "creationflags": flags,
    }
    if stdin_data is None:
        options["stdin"] = subprocess.DEVNULL
    else:
        # 密码只经 stdin 传给 newzip；ProcResult 不保留输入数据。
        options["input"] = stdin_data
    try:
        completed = subprocess.run(command, **options)
        return ProcResult(
            completed.returncode,
            completed.stdout or b"",
            completed.stderr or b"",
        )
    except subprocess.TimeoutExpired as exc:
        stdout = exc.stdout if isinstance(exc.stdout, bytes) else b""
        stderr = exc.stderr if isinstance(exc.stderr, bytes) else b""
        return ProcResult(-1, stdout, stderr, timed_out=True)
    except OSError as exc:
        return ProcResult(-1, b"", b"", launch_error=str(exc))


def password_input(password: str | None) -> bytes | None:
    if password is None:
        return None
    return (password + "\n").encode("utf-8")


def seven_password_input(password: str) -> bytes:
    """7z.exe 的密码只由标准输入应答，命令行里始终没有口令。

    创建时 7z.exe 收到裸 -p（提示模式）；校验（t）与解压（x）刻意不传 -p，
    因为 7-Zip 26.06 会把裸 -p 当成空密码并把它当作“无密码”处理，导致
    已有的加密包被误判。两行相同口令兼容可能出现的确认提示；多出的行在
    引擎关闭管道后自然失效，不会出现在命令行、环境变量或报告里。
    """

    return ((password + "\n") * 2).encode("utf-8")


def ensure_no_secret(
    result: ProcResult, secret: str | None, row: Row, what: str
) -> None:
    """密码明文绝不能出现在 newzip 的标准输出或标准错误里。"""

    if secret is None:
        return
    needle = secret.encode("utf-8")
    if needle in result.stdout or needle in result.stderr:
        row.hard_fail = True
        row.details.append(f"{what} 的输出包含密码明文")


def run_newzip(
    exe: Path,
    args: Sequence[str | os.PathLike[str]],
    cwd: Path,
    *,
    stdin_data: bytes | None = None,
) -> ProcResult:
    return run_process([exe, *args], cwd=cwd, timeout=180, stdin_data=stdin_data)


def resolve_executable(supplied: str | None) -> Path:
    if supplied is not None:
        supplied_path = Path(supplied).expanduser()
        if supplied_path.is_absolute():
            candidates = [supplied_path]
        else:
            candidates = [Path.cwd() / supplied_path, REPO_ROOT / supplied_path]
        for candidate in candidates:
            if candidate.is_file():
                return candidate.resolve()
        raise CheckError(f"找不到 newzip 可执行文件：{supplied}")

    if not DEFAULT_EXE.is_file():
        raise CheckError(
            "找不到默认可执行文件 target/release/newzip.exe，"
            "请先 cargo build --release，或传入 argv[1]。"
        )
    return DEFAULT_EXE.resolve()


def parse_arguments(
    argv: Sequence[str],
) -> tuple[str | None, Path | None, Path | None]:
    supplied: str | None = None
    rar_dir: Path | None = None
    split_zip_dir: Path | None = None
    index = 1
    while index < len(argv):
        argument = argv[index]
        if argument == "--rar-dir":
            if rar_dir is not None:
                raise CheckError("--rar-dir 只能指定一次")
            index += 1
            if index >= len(argv):
                raise CheckError("--rar-dir 需要一个目录参数")
            rar_dir = Path(argv[index])
        elif argument.startswith("--rar-dir="):
            if rar_dir is not None:
                raise CheckError("--rar-dir 只能指定一次")
            value = argument.split("=", 1)[1]
            if not value:
                raise CheckError("--rar-dir 需要一个目录参数")
            rar_dir = Path(value)
        elif argument == "--split-zip-dir":
            if split_zip_dir is not None:
                raise CheckError("--split-zip-dir 只能指定一次")
            index += 1
            if index >= len(argv):
                raise CheckError("--split-zip-dir 需要一个目录参数")
            split_zip_dir = Path(argv[index])
        elif argument.startswith("--split-zip-dir="):
            if split_zip_dir is not None:
                raise CheckError("--split-zip-dir 只能指定一次")
            value = argument.split("=", 1)[1]
            if not value:
                raise CheckError("--split-zip-dir 需要一个目录参数")
            split_zip_dir = Path(value)
        elif argument.startswith("-"):
            raise CheckError(f"未知参数：{argument}\n{USAGE}")
        else:
            if supplied is not None:
                raise CheckError(USAGE)
            supplied = argument
        index += 1

    if rar_dir is not None:
        rar_dir = rar_dir.expanduser()
        if not rar_dir.is_absolute():
            rar_dir = Path.cwd() / rar_dir
        rar_dir = rar_dir.resolve()
        if not rar_dir.is_dir():
            raise CheckError(f"--rar-dir 不是目录：{rar_dir}")

    if split_zip_dir is not None:
        split_zip_dir = split_zip_dir.expanduser()
        if not split_zip_dir.is_absolute():
            split_zip_dir = Path.cwd() / split_zip_dir
        split_zip_dir = split_zip_dir.resolve()
        if not split_zip_dir.is_dir():
            # 报告与错误信息都不展示用户的绝对样本路径。
            raise CheckError("--split-zip-dir 不是目录")

    return supplied, rar_dir, split_zip_dir


def print_usage() -> None:
    print(USAGE)
    print("  newzip.exe 路径  省略时使用 target/release/newzip.exe。")
    print("  --rar-dir DIR    可选；读取其下 libarchive RAR5 样本并独立复核。")
    print("  --split-zip-dir DIR")
    print("                   可选；只读复核 Bandizip ZIP 跨卷")
    print("                   （game.z01 至 game.zip 与 input/）。")
    print("                   样本只复制到临时目录，不执行其中文件。")
    print("  TAR/gzip/7Z/加密/分卷用例需要 7z.exe 与 7z.dll 位于 newzip.exe 同目录；")
    print("  缺少引擎时这些用例标记为跳过。密码只经标准输入传递。")


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def write_tree(root: Path, files: Mapping[str, bytes]) -> None:
    root.mkdir(parents=True)
    for relative, data in files.items():
        path = root.joinpath(*relative.split("/"))
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        os.utime(path, (FIXED_EPOCH, FIXED_EPOCH))

    # 固定目录时间，尽量让重复运行的夹具元数据也保持一致。
    directories = [root, *(path for path in root.rglob("*") if path.is_dir())]
    for directory in sorted(directories, key=lambda path: len(path.parts), reverse=True):
        os.utime(directory, (FIXED_EPOCH, FIXED_EPOCH))


def build_zip(path: Path, method: int, files: Mapping[str, bytes]) -> None:
    with zipfile.ZipFile(path, "w", compression=method, allowZip64=True) as archive:
        for name, data in files.items():
            info = zipfile.ZipInfo(name, date_time=ZIP_TIME)
            info.compress_type = method
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            archive.writestr(info, data)


def validate_zip(
    path: Path,
    method: int,
    files: Mapping[str, bytes],
    *,
    require_utf8: bool = False,
) -> None:
    if not zipfile.is_zipfile(path):
        raise CheckError(f"{path.name} 不是有效 ZIP")
    try:
        with zipfile.ZipFile(path) as archive:
            bad = archive.testzip()
            if bad is not None:
                raise CheckError(f"{path.name} 的 ZIP 条目损坏：{bad}")
            infos = archive.infolist()
            if [info.filename for info in infos] != list(files):
                raise CheckError(f"{path.name} 的 ZIP 条目名与夹具定义不一致")
            for info in infos:
                if info.flag_bits & ENCRYPTED_FLAG:
                    raise CheckError(f"{path.name} 的条目被加密：{info.filename}")
                if info.compress_type != method:
                    raise CheckError(
                        f"{path.name} 的条目 {info.filename!r} 方法为 "
                        f"{info.compress_type}，预期 {method}"
                    )
                if not info.filename.isascii() and not (info.flag_bits & UTF8_FLAG):
                    raise CheckError(
                        f"{path.name} 的非 ASCII 条目未设置 UTF-8 标志：{info.filename}"
                    )
                data = archive.read(info)
                if sha256_hex(data) != DIGESTS[info.filename]:
                    raise CheckError(f"{path.name} 的条目哈希不一致：{info.filename}")
    except (OSError, zipfile.BadZipFile, ValueError) as exc:
        raise CheckError(f"{path.name} 校验失败：{exc}") from exc

    if require_utf8 and not any(not name.isascii() for name in files):
        raise CheckError(f"{path.name} 没有可用于验证 UTF-8 标志的非 ASCII 名称")


def build_tar_bytes(files: Mapping[str, bytes]) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(
        fileobj=buffer,
        mode="w",
        format=tarfile.PAX_FORMAT,
        encoding="utf-8",
        errors="strict",
    ) as archive:
        for name in sorted(files):
            data = files[name]
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = FIXED_EPOCH
            info.mode = 0o644
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            info.type = tarfile.REGTYPE
            archive.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def validate_tar(path: Path, mode: str, files: Mapping[str, bytes]) -> None:
    if not tarfile.is_tarfile(path):
        raise CheckError(f"{path.name} 不是有效 TAR")
    found: dict[str, bytes] = {}
    try:
        with tarfile.open(path, mode=mode, encoding="utf-8", errors="strict") as archive:
            for member in archive.getmembers():
                if member.isdir():
                    continue
                if not member.isfile():
                    raise CheckError(f"{path.name} 含非普通文件条目：{member.name}")
                stream = archive.extractfile(member)
                if stream is None:
                    raise CheckError(f"{path.name} 无法读取条目：{member.name}")
                if member.name in found:
                    raise CheckError(f"{path.name} 含重复条目：{member.name}")
                found[member.name] = stream.read()
    except (OSError, tarfile.TarError) as exc:
        raise CheckError(f"{path.name} 校验失败：{exc}") from exc

    if set(found) != set(files):
        raise CheckError(f"{path.name} 的 TAR 条目名与夹具定义不一致")
    for name, data in files.items():
        if sha256_hex(found[name]) != DIGESTS[name]:
            raise CheckError(f"{path.name} 的 TAR 条目哈希不一致：{name}")


def validate_compressed(
    path: Path,
    decompress,
    expected: bytes,
    label: str,
) -> None:
    try:
        actual = decompress(path.read_bytes())
    except (OSError, EOFError, ValueError, lzma.LZMAError) as exc:
        raise CheckError(f"{path.name} 不是有效 {label}：{exc}") from exc
    if actual != expected:
        raise CheckError(f"{path.name} 解压后的数据与夹具定义不一致")


def expected_parent_dirs(files: Mapping[str, bytes]) -> set[str]:
    directories: set[str] = set()
    for name in files:
        for parent in Path(name).parents:
            text = parent.as_posix()
            if text not in ("", "."):
                directories.add(text)
    return directories


def expected_list(
    files: Mapping[str, bytes], *, include_directories: bool
) -> dict[str, int]:
    result = {name: len(data) for name, data in files.items()}
    if include_directories:
        for directory in expected_parent_dirs(files):
            result[f"{directory}/"] = 0
    return result


def parse_list_output(stdout: str) -> dict[str, int]:
    if stdout == "":
        return {}
    result: dict[str, int] = {}
    for line in stdout.splitlines():
        if line == "":
            raise ValueError("空行")
        size_text, separator, name = line.partition("\t")
        if separator == "":
            raise ValueError("缺少制表符")
        if not size_text.isascii() or not size_text.isdigit():
            raise ValueError("大小不是十进制整数")
        if not name:
            raise ValueError("条目名为空")
        if name in result:
            raise ValueError(f"重复条目 {name!r}")
        result[name] = int(size_text)
    return result


def normalize_dir_name(name: str) -> str:
    """把条目名规范化为不带末尾分隔符的形式，便于与目录集合比较。"""

    return name.replace("\\", "/").rstrip("/")


def verify_extracted(
    destination: Path,
    files: Mapping[str, bytes],
    expected_dirs: set[str] | None = None,
) -> tuple[bool, str]:
    if not destination.is_dir():
        return False, "目标目录不存在"

    actual_files: dict[str, bytes] = {}
    actual_dirs: set[str] = set()
    for root_text, dirnames, filenames in os.walk(destination):
        root = Path(root_text)
        for dirname in dirnames:
            path = root / dirname
            if path.is_symlink():
                return False, f"出现符号链接目录：{path.name}"
            actual_dirs.add(path.relative_to(destination).as_posix())
        for filename in filenames:
            path = root / filename
            if path.is_symlink():
                return False, f"出现符号链接文件：{filename}"
            relative = path.relative_to(destination).as_posix()
            if relative in actual_files:
                return False, f"重复解压路径：{relative}"
            actual_files[relative] = path.read_bytes()

    wanted_dirs = (
        expected_parent_dirs(files) if expected_dirs is None else set(expected_dirs)
    )
    if set(actual_files) != set(files):
        missing = sorted(set(files) - set(actual_files))
        extra = sorted(set(actual_files) - set(files))
        parts = []
        if missing:
            parts.append(f"缺少 {missing[:3]}")
        if extra:
            parts.append(f"多出 {extra[:3]}")
        return False, "；".join(parts) or "文件集合不一致"
    if actual_dirs != wanted_dirs:
        missing = sorted(wanted_dirs - actual_dirs)
        extra = sorted(actual_dirs - wanted_dirs)
        parts = []
        if missing:
            parts.append(f"缺少目录 {missing[:3]}")
        if extra:
            parts.append(f"多出目录 {extra[:3]}")
        return False, "；".join(parts) or "目录集合不一致"

    for name, data in files.items():
        if sha256_hex(actual_files[name]) != sha256_hex(data):
            return False, f"哈希不一致：{name}"
    return True, f"{len(files)} 个文件哈希一致"


def inspect_created_zip(
    path: Path, files: Mapping[str, bytes], directories: set[str]
) -> tuple[bool, str]:
    if not path.is_file():
        return False, "未生成文件"
    if not zipfile.is_zipfile(path):
        return False, "不是 ZIP（zipfile 无法识别）"

    try:
        with path.open("rb") as stream:
            if stream.read(4) != b"PK\x03\x04":
                return False, "不是 ZIP 本地文件头"
        with zipfile.ZipFile(path) as archive:
            infos = archive.infolist()
            names = [info.filename for info in infos]
            wanted = set(files) | {f"{directory}/" for directory in directories}
            if len(names) != len(set(names)):
                return False, "含重复条目"
            if set(names) != wanted:
                missing = sorted(wanted - set(names))
                extra = sorted(set(names) - wanted)
                return False, f"条目集合不符（缺少 {missing[:3]}，多出 {extra[:3]}）"

            for info in infos:
                if info.flag_bits & ENCRYPTED_FLAG:
                    return False, f"条目被加密：{info.filename}"
                if not info.filename.isascii() and not (info.flag_bits & UTF8_FLAG):
                    return False, f"非 ASCII 条目未设置 UTF-8 标志：{info.filename}"
                if info.is_dir():
                    if info.compress_type != zipfile.ZIP_STORED:
                        return False, f"目录未使用 STORED：{info.filename}"
                    if info.file_size != 0 or info.compress_size != 0:
                        return False, f"目录条目含数据：{info.filename}"
                else:
                    if info.filename not in files:
                        return False, f"未预期的文件条目：{info.filename}"
                    if info.compress_type != zipfile.ZIP_DEFLATED:
                        return False, f"文件未使用 DEFLATED：{info.filename}"
                    # read() 会校验 CRC，因此不再调用 testzip()。
                    data = archive.read(info)
                    if sha256_hex(data) != sha256_hex(files[info.filename]):
                        return False, f"文件哈希不一致：{info.filename}"
    except (OSError, zipfile.BadZipFile, ValueError) as exc:
        return False, f"ZIP 校验失败：{exc}"

    return (
        True,
        f"ZIP 容器；目录 STORED、文件 DEFLATE；{len(files)} 个文件 SHA-256 一致",
    )


@dataclass
class ExtractedTree:
    files: dict[str, bytes]
    dirs: set[str]
    list_sizes: dict[str, int]


def inspect_tar_archive(
    tar_exe: str,
    archive: Path,
    work: Path,
    slug: str,
    *,
    known_files: Mapping[str, bytes] | None = None,
) -> tuple[ExtractedTree | None, str]:
    """用 Windows tar.exe 独立解压，并以解压结果作为比对基准。"""

    destination = work / "tar-independent" / slug / "dest"
    if destination.exists():
        raise CheckError(f"独立解压目标不是全新目录：{destination}")
    destination.mkdir(parents=True)

    extract = run_process(
        [tar_exe, "-xf", archive.resolve()],
        cwd=destination,
        timeout=180,
    )
    if not extract.ok:
        return None, f"tar.exe 独立解压失败（{describe_process_failure(extract)}）"

    files: dict[str, bytes] = {}
    actual_dirs: set[str] = set()
    try:
        for root_text, dirnames, filenames in os.walk(destination):
            root = Path(root_text)
            for dirname in dirnames:
                path = root / dirname
                if path.is_symlink():
                    return None, "tar.exe 解压结果含符号链接目录"
                actual_dirs.add(path.relative_to(destination).as_posix())
            for filename in filenames:
                path = root / filename
                if path.is_symlink():
                    return None, "tar.exe 解压结果含符号链接文件"
                relative = path.relative_to(destination).as_posix()
                files[relative] = path.read_bytes()
    except OSError as exc:
        return None, f"读取 tar.exe 解压结果失败：{exc}"

    dirs = actual_dirs | expected_parent_dirs(files)
    matched, message = verify_extracted(destination, files, dirs)
    if not matched:
        return None, f"tar.exe 独立解压结构异常：{message}"

    if known_files is not None:
        if set(files) != set(known_files):
            return None, "tar.exe 独立解压的文件集合与夹具不一致"
        for name, data in known_files.items():
            if sha256_hex(files[name]) != sha256_hex(data):
                return None, f"tar.exe 独立解压哈希不一致：{name}"

    # 只比较文件条目；目录由解压结果单独核对，避免依赖 tar 列表输出的编码。
    sizes = {name: len(data) for name, data in files.items()}
    return (
        ExtractedTree(files, dirs, sizes),
        f"tar.exe 独立解压 {len(files)} 文件"
        + ("并与夹具哈希一致" if known_files is not None else "（作为比对基准）"),
    )


def describe_tool_failure(result: ProcResult, tool: str) -> str:
    """外部工具的失败摘要绝不包含命令行参数或密码。"""

    if result.launch_error:
        return f"{tool} 无法启动"
    if result.timed_out:
        return f"{tool} 超时"
    return f"{tool} 退出码 {result.returncode}"


def make_password() -> str:
    # 随机测试口令，从不打印，也不写入报告或临时文件。
    return "nz-" + secrets.token_hex(16)


def make_wrong_password() -> str:
    return "wrong-" + secrets.token_hex(16)


def exercise_reads(
    exe: Path,
    archive: Path,
    row: Row,
    *,
    work: Path,
    ordered_names: Sequence[str],
    files_expected: Mapping[str, bytes],
    password: str | None = None,
    sanitize_failures: bool = False,
) -> None:
    tested = 0
    for index, name in enumerate(ordered_names):
        # 7z 的目录条目带末尾斜杠；目录没有数据，read 只覆盖文件条目。
        if name.endswith(("/", "\\")):
            continue
        expected = files_expected.get(name)
        if expected is None:
            continue
        args: list[str | os.PathLike[str]] = ["read", archive, str(index)]
        if password is not None:
            args.append("--password-stdin")
        result = run_newzip(
            exe,
            args,
            work,
            stdin_data=password_input(password),
        )
        ensure_no_secret(result, password, row, f"read 索引 {index}")
        if not result.ok:
            row.read_state = "失败"
            summary = (
                describe_expected_rejection(result)
                if sanitize_failures
                else describe_process_failure(result)
            )
            row.details.append(f"read 索引 {index}（{name}）：{summary}")
            row.hard_fail = True
            continue
        if sha256_hex(result.stdout) != sha256_hex(expected):
            row.read_state = "不符"
            row.details.append(f"read 索引 {index}（{name}）哈希不一致")
            row.hard_fail = True
            continue
        tested += 1

    if row.read_state in ("失败", "不符"):
        return
    if tested != len(files_expected):
        row.read_state = "不完整"
        row.details.append(
            f"read 仅覆盖 {tested}/{len(files_expected)} 个文件条目"
        )
        row.hard_fail = True
        return
    row.read_state = "通过"


def exercise_archive(
    exe: Path,
    archive: Path,
    row: Row,
    *,
    work: Path,
    slug: str,
    list_expected: Mapping[str, int] | None,
    files_expected: Mapping[str, bytes] | None,
    dirs_expected: set[str] | None = None,
    read_expected: Mapping[str, bytes] | None = None,
    password: str | None = None,
    list_files_only: bool = False,
    sanitize_failures: bool = False,
) -> None:
    ordered_names: list[str] = []
    list_args: list[str | os.PathLike[str]] = ["list", archive]
    if password is not None:
        list_args.append("--password-stdin")
    list_result = run_newzip(
        exe,
        list_args,
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(list_result, password, row, "list")
    if list_result.ok:
        try:
            actual_list = parse_list_output(decode_output(list_result.stdout))
        except ValueError as exc:
            row.list_state = "输出异常"
            row.details.append(f"list 输出异常：{exc}")
            row.hard_fail = True
        else:
            ordered_names = list(actual_list)
            expected_map = dict(list_expected) if list_expected is not None else None
            actual_map = actual_list
            if list_files_only and expected_map is not None:
                # 7z 的目录条目带末尾 /，known_dirs 不带；两边都规范化后再过滤，
                # 过滤后仍按原名称和大小严格比较文件条目。
                known_dirs = {
                    normalize_dir_name(name) for name in (dirs_expected or set())
                }
                actual_map = {
                    name: size
                    for name, size in actual_list.items()
                    if normalize_dir_name(name) not in known_dirs
                }
                expected_map = {
                    name: size
                    for name, size in expected_map.items()
                    if normalize_dir_name(name) not in known_dirs
                }
            if expected_map is None:
                row.list_state = "通过（未比对）"
            elif actual_map == expected_map:
                row.list_state = "通过"
            else:
                row.list_state = "不符"
                row.details.append("list 的名称/大小与预期不一致")
                row.hard_fail = True
    else:
        row.list_state = "失败"
        list_summary = (
            describe_expected_rejection(list_result)
            if sanitize_failures
            else describe_process_failure(list_result)
        )
        row.details.append(f"list：{list_summary}")

    test_args: list[str | os.PathLike[str]] = ["test", archive]
    if password is not None:
        test_args.append("--password-stdin")
    test_result = run_newzip(
        exe,
        test_args,
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(test_result, password, row, "test")
    if test_result.ok:
        row.test_state = "通过"
    else:
        row.test_state = "失败"
        test_summary = (
            describe_expected_rejection(test_result)
            if sanitize_failures
            else describe_process_failure(test_result)
        )
        row.details.append(f"test：{test_summary}")

    destination = work / "extract" / slug / "dest"
    destination.parent.mkdir(parents=True, exist_ok=True)
    if destination.exists():
        raise CheckError(f"解压目标不是全新目录：{destination}")

    extract_args: list[str | os.PathLike[str]] = ["extract", archive, destination]
    if password is not None:
        extract_args.append("--password-stdin")
    extract_result = run_newzip(
        exe,
        extract_args,
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(extract_result, password, row, "extract")
    if extract_result.ok:
        if files_expected is None:
            row.extract_state = "通过（未比对）"
        else:
            matched, message = verify_extracted(
                destination, files_expected, dirs_expected
            )
            if matched:
                row.extract_state = "通过（哈希）"
            else:
                row.extract_state = "数据不符"
                row.details.append(f"extract：{message}")
                row.hard_fail = True
    else:
        row.extract_state = "失败"
        extract_summary = (
            describe_expected_rejection(extract_result)
            if sanitize_failures
            else describe_process_failure(extract_result)
        )
        row.details.append(f"extract：{extract_summary}")
        if destination.exists():
            leftovers = [path for path in destination.rglob("*") if path.is_file()]
            if leftovers:
                row.extract_state = "失败（有残留）"
                row.details.append(f"extract 失败后残留 {len(leftovers)} 个文件")
                row.hard_fail = True

    if read_expected is not None and ordered_names:
        exercise_reads(
            exe,
            archive,
            row,
            work=work,
            ordered_names=ordered_names,
            files_expected=read_expected,
            password=password,
            sanitize_failures=sanitize_failures,
        )


def check_wrong_password(
    exe: Path,
    archive: Path,
    row: Row,
    *,
    work: Path,
    slug: str,
    wrong_password: str,
    require_list_password: bool = False,
) -> None:
    """错误密码必须失败；解压目标与临时暂存目录都不能残留。

    `require_list_password` 用于文件头加密的 7Z：没有密码或密码错误时
    list 也必须失败，否则加密头没有真正保护条目名。
    """

    no_password = run_newzip(exe, ["test", archive], work)
    if no_password.ok:
        row.hard_fail = True
        row.details.append("未提供密码仍通过 test")

    no_password_parent = work / "no-password" / slug
    no_password_parent.mkdir(parents=True)
    no_password_dest = no_password_parent / "dest"
    no_password_extract = run_newzip(
        exe, ["extract", archive, no_password_dest], work
    )
    if no_password_extract.ok:
        row.hard_fail = True
        row.details.append("未提供密码仍解压成功")
    if no_password_dest.exists():
        row.hard_fail = True
        row.details.append("未提供密码失败后仍留下目标目录")
    no_password_leftovers = sorted(
        path.name for path in no_password_parent.iterdir()
    )
    if no_password_leftovers:
        row.hard_fail = True
        row.details.append(
            f"未提供密码失败后残留 {len(no_password_leftovers)} 项"
        )

    if require_list_password:
        no_password_list = run_newzip(exe, ["list", archive], work)
        if no_password_list.ok:
            row.hard_fail = True
            row.details.append("文件头加密但未提供密码仍能 list")
        wrong_list = run_newzip(
            exe,
            ["list", archive, "--password-stdin"],
            work,
            stdin_data=password_input(wrong_password),
        )
        ensure_no_secret(wrong_list, wrong_password, row, "list（错误密码）")
        if wrong_list.ok:
            row.hard_fail = True
            row.details.append("文件头加密但错误密码仍能 list")

    wrong_test = run_newzip(
        exe,
        ["test", archive, "--password-stdin"],
        work,
        stdin_data=password_input(wrong_password),
    )
    ensure_no_secret(wrong_test, wrong_password, row, "test（错误密码）")
    if wrong_test.ok:
        row.hard_fail = True
        row.details.append("错误密码仍通过 test")

    parent = work / "wrong-password" / slug
    parent.mkdir(parents=True)
    destination = parent / "dest"
    if destination.exists():
        raise CheckError(f"错误密码解压目标不是全新目录：{destination}")

    wrong_extract = run_newzip(
        exe,
        ["extract", archive, destination, "--password-stdin"],
        work,
        stdin_data=password_input(wrong_password),
    )
    ensure_no_secret(wrong_extract, wrong_password, row, "extract（错误密码）")
    if wrong_extract.ok:
        row.hard_fail = True
        row.details.append("错误密码仍解压成功")
    if destination.exists():
        row.hard_fail = True
        row.details.append("错误密码失败后仍留下目标目录")
    leftovers = sorted(path.name for path in parent.iterdir())
    if leftovers:
        row.hard_fail = True
        row.details.append(f"错误密码失败后残留 {len(leftovers)} 项")


def exercise_rejection(
    exe: Path,
    archive: Path,
    row: Row,
    *,
    work: Path,
    slug: str,
    password: str | None = None,
) -> None:
    """list/test/extract 都必须拒绝，且不创建目标目录、不留下暂存文件。"""

    listing = run_newzip(
        exe,
        ["list", archive],
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(listing, password, row, "list（拒绝用例）")
    row.list_state = "拒绝" if not listing.ok else "意外通过"
    if listing.ok:
        row.hard_fail = True
        row.details.append("list 意外成功")

    test_args: list[str | os.PathLike[str]] = ["test", archive]
    if password is not None:
        test_args.append("--password-stdin")
    tested = run_newzip(
        exe,
        test_args,
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(tested, password, row, "test（拒绝用例）")
    row.test_state = "拒绝" if not tested.ok else "意外通过"
    if tested.ok:
        row.hard_fail = True
        row.details.append("test 意外成功")

    parent = work / "rejected" / slug
    parent.mkdir(parents=True, exist_ok=True)
    destination = parent / "dest"
    if destination.exists():
        raise CheckError(f"拒绝用例目标不是全新目录：{destination}")
    extract_args: list[str | os.PathLike[str]] = ["extract", archive, destination]
    if password is not None:
        extract_args.append("--password-stdin")
    extracted = run_newzip(
        exe,
        extract_args,
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(extracted, password, row, "extract（拒绝用例）")
    if extracted.ok:
        row.extract_state = "意外通过"
        row.hard_fail = True
        row.details.append("extract 意外成功")
    else:
        if destination.exists():
            row.extract_state = "拒绝后有残留"
            row.hard_fail = True
            row.details.append("拒绝后仍创建目标目录")
        else:
            row.extract_state = "拒绝"
        leftovers = sorted(path.name for path in parent.iterdir())
        if leftovers:
            row.hard_fail = True
            row.details.append(f"拒绝后残留 {len(leftovers)} 项")
    row.read_state = "跳过"


def finalize_row(row: Row) -> None:
    if row.conclusion:
        return

    if row.supported:
        passed = (
            row.list_state == "通过"
            and row.test_state == "通过"
            and row.extract_state.startswith("通过")
            and row.read_state in ("通过", "未执行")
            and not row.hard_fail
        )
        row.conclusion = "通过" if passed else "回归"
        if not passed:
            row.hard_fail = True
        return

    if row.hard_fail:
        row.conclusion = "异常"
    elif row.extract_state.startswith("通过"):
        row.conclusion = (
            "意外支持（数据一致）"
            if row.extract_state == "通过（哈希）"
            else "意外支持（未比对）"
        )
    elif row.test_state == "通过":
        row.conclusion = "部分支持（test）"
    elif row.list_state.startswith("通过"):
        row.conclusion = "不支持（仅 list）"
    else:
        row.conclusion = "符合预期"


def build_7z_fixture(
    fixtures: Path, archive: Path
) -> tuple[Path | None, str]:
    if os.name != "nt":
        return None, "仅 Windows 检查 tar.exe"

    tar_exe = shutil.which("tar.exe")
    if not tar_exe:
        return None, "未找到 Windows tar.exe"

    input_dir = fixtures / "input"
    result = run_process(
        [tar_exe, "-a", "-cf", archive, input_dir.name],
        cwd=fixtures,
        timeout=120,
    )
    if not result.ok:
        archive.unlink(missing_ok=True)
        return None, "tar.exe 未生成有效 7z"

    if not archive.is_file() or archive.stat().st_size < 32:
        archive.unlink(missing_ok=True)
        return None, "tar.exe 产出的文件过小"
    if archive.read_bytes()[: len(SEVEN_Z_SIGNATURE)] != SEVEN_Z_SIGNATURE:
        archive.unlink(missing_ok=True)
        return None, "tar.exe 产物签名不是 7z"

    listing = run_process(
        [tar_exe, "-tf", archive],
        cwd=fixtures,
        timeout=60,
    )
    if not listing.ok:
        archive.unlink(missing_ok=True)
        return None, "生成的 7z 无法由 tar.exe 列出"

    return archive, "7z 签名已校验，且 tar.exe 可列出"


def prepare_fixtures(work: Path) -> tuple[dict[str, Path | None], str]:
    fixtures = work / "fixtures"
    fixtures.mkdir()
    input_tree = fixtures / "input"
    write_tree(input_tree, SAMPLE_FILES)
    loose = fixtures / LOOSE_NAME
    loose.write_bytes(LOOSE_TEXT)
    os.utime(loose, (FIXED_EPOCH, FIXED_EPOCH))

    paths: dict[str, Path | None] = {}

    zip_specs = [
        ("stored", "sample-stored.zip", zipfile.ZIP_STORED),
        ("deflated", "sample-deflated.zip", zipfile.ZIP_DEFLATED),
        ("bzip2", "sample-bzip2.zip", zipfile.ZIP_BZIP2),
        ("lzma", "sample-lzma.zip", zipfile.ZIP_LZMA),
    ]
    for key, filename, method in zip_specs:
        path = fixtures / filename
        build_zip(path, method, SAMPLE_FILES)
        validate_zip(path, method, SAMPLE_FILES)
        paths[key] = path

    jar = fixtures / "sample.jar"
    shutil.copyfile(paths["deflated"], jar)
    validate_zip(jar, zipfile.ZIP_DEFLATED, SAMPLE_FILES, require_utf8=True)
    paths["jar"] = jar

    tar_bytes = build_tar_bytes(SAMPLE_FILES)
    tar_path = fixtures / "sample.tar"
    tar_path.write_bytes(tar_bytes)
    validate_tar(tar_path, "r:", SAMPLE_FILES)
    paths["tar"] = tar_path

    tgz_path = fixtures / "sample.tgz"
    tgz_path.write_bytes(gzip.compress(tar_bytes, mtime=0))
    validate_tar(tgz_path, "r:gz", SAMPLE_FILES)
    paths["tgz"] = tgz_path

    gz_path = fixtures / "sample.gz"
    gz_path.write_bytes(gzip.compress(SINGLE_PAYLOAD, mtime=0))
    validate_compressed(gz_path, gzip.decompress, SINGLE_PAYLOAD, "GZ")
    paths["gz"] = gz_path

    bz2_path = fixtures / "sample.bz2"
    bz2_path.write_bytes(bz2.compress(SINGLE_PAYLOAD, compresslevel=9))
    validate_compressed(bz2_path, bz2.decompress, SINGLE_PAYLOAD, "BZ2")
    paths["bz2"] = bz2_path

    xz_path = fixtures / "sample.xz"
    xz_path.write_bytes(
        lzma.compress(SINGLE_PAYLOAD, format=lzma.FORMAT_XZ, preset=6)
    )
    validate_compressed(xz_path, lzma.decompress, SINGLE_PAYLOAD, "XZ")
    paths["xz"] = xz_path

    seven_path, seven_note = build_7z_fixture(fixtures, fixtures / "sample.7z")
    paths["7z"] = seven_path
    return paths, seven_note


ENGINE_SKIP = (
    "跳过：newzip 同目录缺少 7z.exe/7z.dll；"
    "TAR/gzip/bzip2/xz/tgz/7z 的读取都依赖随包引擎"
)


def require_fixture(paths: Mapping[str, Path | None], key: str) -> Path:
    path = paths[key]
    if path is None:
        raise CheckError(f"夹具缺失：{key}")
    return path


def add_fixture_rows(
    rows: list[Row],
    exe: Path,
    paths: Mapping[str, Path | None],
    seven_note: str,
    work: Path,
) -> None:
    engine = locate_seven_zip(exe)

    specs: list[tuple[str, str, bool, int | None, bool, bool, str]] = [
        # key, 中文标签, 是否受支持, ZIP 方法（None 表示非 ZIP）, 是否比对 list, 是否比对数据, 复核说明
        (
            "stored",
            "ZIP_STORED（sample-stored.zip）",
            True,
            zipfile.ZIP_STORED,
            True,
            True,
            "ZIP；方法 STORED；未加密；4 文件哈希一致",
        ),
        (
            "deflated",
            "ZIP_DEFLATED（sample-deflated.zip）",
            True,
            zipfile.ZIP_DEFLATED,
            True,
            True,
            "ZIP；方法 DEFLATED；未加密；4 文件哈希一致",
        ),
        (
            "bzip2",
            "ZIP_BZIP2（sample-bzip2.zip）",
            True,
            zipfile.ZIP_BZIP2,
            True,
            True,
            "ZIP；方法 BZIP2；未加密；4 文件哈希一致（zip crate bzip2 特性）",
        ),
        (
            "lzma",
            "ZIP_LZMA（sample-lzma.zip）",
            True,
            zipfile.ZIP_LZMA,
            True,
            True,
            "ZIP；方法 LZMA；未加密；4 文件哈希一致（zip crate lzma 特性）",
        ),
        (
            "jar",
            "JAR（sample.jar，ZIP 改名，UTF-8）",
            True,
            zipfile.ZIP_DEFLATED,
            True,
            True,
            "ZIP/JAR；方法 DEFLATED；未加密；UTF-8 标志；4 文件哈希一致",
        ),
        (
            "tar",
            "TAR（sample.tar）",
            True,
            None,
            True,
            True,
            "TAR（PAX/UTF-8）；Python tarfile 独立校验 4 文件哈希一致",
        ),
        (
            "tgz",
            "TGZ（sample.tgz，一步解压内层 TAR 条目）",
            True,
            None,
            True,
            True,
            "TAR.GZ 一步解压；内层 TAR 条目由 Python tarfile 独立校验；4 文件哈希一致",
        ),
        (
            "gz",
            "GZ（sample.gz，单文件还原）",
            True,
            None,
            True,
            True,
            "GZ 单流；Python gzip 独立校验；解出 sample",
        ),
        (
            "bz2",
            "BZ2（sample.bz2，单文件还原）",
            True,
            None,
            True,
            True,
            "BZ2 单流；Python bz2 独立校验；解出 sample",
        ),
        (
            "xz",
            "XZ（sample.xz，单文件还原）",
            True,
            None,
            True,
            True,
            "XZ 单流；Python lzma 独立校验；解出 sample",
        ),
    ]

    engine_keys = {"tar", "tgz", "gz", "bz2", "xz"}
    for key, label, supported, _method, compare_list, compare_files, note in specs:
        path = require_fixture(paths, key)
        if key in engine_keys and engine is None:
            rows.append(skipped_row("读取", label, ENGINE_SKIP))
            continue
        row = Row(
            category="读取",
            label=label,
            supported=supported,
            expected="支持" if supported else "不支持",
            independent=note,
        )
        if key == "tar":
            expected_files = dict(SAMPLE_FILES)
            tar_dirs = expected_parent_dirs(expected_files)
            exercise_archive(
                exe,
                path,
                row,
                work=work,
                slug=f"fixture-{key}",
                list_expected=expected_list(
                    expected_files, include_directories=True
                ),
                files_expected=expected_files,
                dirs_expected=tar_dirs,
                read_expected=expected_files,
                list_files_only=True,
            )
        elif key == "tgz":
            # TGZ 一步解压：内层是有效 TAR 时，NewZip 直接列举/释放内层条目，
            # 不再还原出中间 sample.tar（见 verification/TGZ一步解压-2026-12-29.md）。
            expected_files = dict(SAMPLE_FILES)
            tar_dirs = expected_parent_dirs(expected_files)
            exercise_archive(
                exe,
                path,
                row,
                work=work,
                slug=f"fixture-{key}",
                list_expected=expected_list(
                    expected_files, include_directories=True
                ),
                files_expected=expected_files,
                dirs_expected=tar_dirs,
                read_expected=expected_files,
                list_files_only=True,
            )
        elif key in ("gz", "bz2", "xz"):
            payload = SINGLE_PAYLOAD
            name = path.stem
            expected_stream = {name: payload}
            exercise_archive(
                exe,
                path,
                row,
                work=work,
                slug=f"fixture-{key}",
                list_expected={name: len(payload)},
                files_expected=expected_stream,
                read_expected=expected_stream,
            )
        else:
            # ZIP 家族（STORED/DEFLATED/BZIP2/LZMA/JAR）都由 zip crate 解码；
            # read 按 list 顺序逐条取条目内容，再与夹具 SHA-256 比对。
            exercise_archive(
                exe,
                path,
                row,
                work=work,
                slug=f"fixture-{key}",
                list_expected=expected_list(
                    SAMPLE_FILES, include_directories=False
                )
                if compare_list
                else None,
                files_expected=SAMPLE_FILES if compare_files else None,
                read_expected=SAMPLE_FILES if compare_files else None,
            )
        finalize_row(row)
        rows.append(row)

    # 旧版把这些流格式记为“预期拒绝”；现在验证支持，同时保留拒绝保护：
    # 截断的单流必须让 list/test/extract 全部失败，且不留任何输出。
    if engine is not None:
        negative_root = work / "negative-streams"
        negative_root.mkdir()
        negatives: tuple[tuple[str, str, str], ...] = (
            ("gz", "截断 GZ（只保留前一半）", "-truncated.gz"),
            ("bz2", "截断 BZ2（只保留前一半）", "-truncated.bz2"),
            ("xz", "截断 XZ（只保留前一半）", "-truncated.xz"),
            ("tgz", "截断 TGZ（只保留前一半）", "-truncated.tgz"),
        )
        for key, label, suffix in negatives:
            source = require_fixture(paths, key)
            data = source.read_bytes()
            if len(data) < 4:
                raise CheckError(f"夹具过小，无法构造截断样本：{source.name}")
            broken = negative_root / f"{source.stem}{suffix}"
            broken.write_bytes(data[: len(data) // 2])
            row = Row(
                category="读取",
                label=label,
                supported=False,
                expected="拒绝",
                independent=(
                    "Python 独立确认截断流不完整；"
                    "list/test/extract 必须全部拒绝且无残留"
                ),
            )
            exercise_rejection(
                exe, broken, row, work=work, slug=f"truncated-{key}"
            )
            finalize_row(row)
            rows.append(row)

    seven_path = paths.get("7z")
    if seven_path is None:
        rows.append(
            Row(
                category="读取",
                label="7Z（sample.7z，Windows tar.exe 可选）",
                supported=False,
                expected="支持",
                independent=seven_note,
                list_state="跳过",
                test_state="跳过",
                extract_state="跳过",
                read_state="跳过",
                conclusion="跳过",
            )
        )
    elif engine is None:
        rows.append(
            skipped_row(
                "读取",
                "7Z（sample.7z，Windows tar.exe 生成）",
                ENGINE_SKIP,
            )
        )
    else:
        expected_files = {
            f"{INPUT_DIR_NAME}/{name}": data
            for name, data in SAMPLE_FILES.items()
        }
        row = Row(
            category="读取",
            label="7Z（sample.7z，Windows tar.exe 生成）",
            supported=True,
            expected="支持",
            independent=seven_note,
        )
        tree, note = inspect_tar_archive(
            shutil.which("tar.exe") or "tar.exe",
            seven_path,
            work,
            "fixture-7z",
            known_files=expected_files,
        )
        if tree is None:
            row.independent = note
            row.hard_fail = True
            row.conclusion = "回归"
            row.details.append(f"独立复核：{note}")
            rows.append(row)
        else:
            row.independent = f"{seven_note}；{note}"
            exercise_archive(
                exe,
                seven_path,
                row,
                work=work,
                slug="fixture-7z",
                list_expected=tree.list_sizes,
                files_expected=tree.files,
                dirs_expected=tree.dirs,
                read_expected=tree.files,
                list_files_only=True,
            )
            finalize_row(row)
            rows.append(row)


def add_create_rows(
    rows: list[Row],
    exe: Path,
    work: Path,
    input_tree: Path,
) -> None:
    created = work / "created"
    created.mkdir()
    # 单项目录 create 只存目录内容，不带夹具目录自身的顶层名称。
    expected_files = dict(SAMPLE_FILES)
    directories = expected_parent_dirs(expected_files)
    list_expected = expected_list(expected_files, include_directories=True)

    archive = created / "created.zip"
    row = Row(
        category="新建",
        label="create → .zip（单目录仅存目录内容）",
        supported=True,
        expected="支持",
        independent="未复核",
    )

    result = run_newzip(exe, ["create", archive, input_tree], work)
    if not result.ok:
        row.independent = "创建失败"
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"create：{describe_process_failure(result)}")
        rows.append(row)
    else:
        valid, message = inspect_created_zip(archive, expected_files, directories)
        row.independent = message
        if not valid:
            row.conclusion = "回归"
            row.hard_fail = True
            row.details.append(f"独立校验：{message}")
            rows.append(row)
        else:
            exercise_archive(
                exe,
                archive,
                row,
                work=work,
                slug="create-zip",
                list_expected=list_expected,
                files_expected=expected_files,
            )
            finalize_row(row)
            rows.append(row)

    # 0.3.0 起 create 只接受 .zip；其他扩展名必须拒绝且不能留下任何输出。
    for extension in (".7z", ".tar", ".rar"):
        archive = created / f"created{extension}"
        row = Row(
            category="新建",
            label=f"create → {extension}（非 .zip，拒绝且不产出）",
            supported=False,
            expected="拒绝",
            independent="未复核",
        )
        before = {path.name for path in created.iterdir()}
        result = run_newzip(exe, ["create", archive, input_tree], work)
        after = {path.name for path in created.iterdir()}
        if result.ok:
            row.hard_fail = True
            row.details.append("create 意外成功")
        if archive.exists():
            row.hard_fail = True
            row.details.append("create 被拒绝后仍生成输出文件")
        unexpected = sorted(after - before)
        if unexpected:
            row.hard_fail = True
            row.details.append(f"create 失败后残留：{unexpected[:3]}")
        if not result.ok and not archive.exists():
            row.independent = (
                "create 已拒绝；未生成文件"
                f"（{describe_expected_rejection(result)}）"
            )
        else:
            row.independent = "未按预期拒绝"
        row.list_state = "跳过"
        row.test_state = "跳过"
        row.extract_state = "跳过"
        row.read_state = "跳过"
        finalize_row(row)
        rows.append(row)


def skipped_row(category: str, label: str, note: str) -> Row:
    return Row(
        category=category,
        label=label,
        supported=False,
        expected="支持",
        independent=note,
        list_state="跳过",
        test_state="跳过",
        extract_state="跳过",
        read_state="跳过",
        conclusion="跳过",
    )


def skipped_rejection_row(category: str, label: str, note: str) -> Row:
    row = skipped_row(category, label, note)
    row.expected = "拒绝"
    return row


def locate_seven_zip(exe: Path) -> Path | None:
    """只使用与 newzip.exe 同目录的官方 7z.exe + 7z.dll。"""

    candidate = exe.parent / "7z.exe"
    companion = exe.parent / "7z.dll"
    if candidate.is_file() and companion.is_file():
        return candidate
    return None


def seven_zip_create_zip(
    seven_exe: Path,
    source: Path,
    archive: Path,
    mode: str,
    password: str,
    names: Sequence[str],
) -> tuple[bool, str]:
    archive.unlink(missing_ok=True)
    result = run_process(
        [
            seven_exe,
            "a",
            "-tzip",
            "-bd",
            "-y",
            "-sccUTF-8",
            f"-mem={mode}",
            # 裸 -p 让 7z.exe 从标准输入读取密码，命令行上没有口令。
            "-p",
            archive.resolve(),
            *names,
        ],
        cwd=source,
        timeout=180,
        stdin_data=seven_password_input(password),
    )
    if not result.ok or not archive.is_file():
        archive.unlink(missing_ok=True)
        return False, describe_tool_failure(result, "7z.exe")
    return True, "7z.exe 已创建样本"


def seven_zip_create_seven(
    seven_exe: Path,
    source: Path,
    archive: Path,
    names: Sequence[str],
    password: str,
    *,
    header_encryption: bool,
) -> tuple[bool, str]:
    """用 7z.exe 创建加密 7Z；文件头加密只通过 -mhe=on 开启。"""

    archive.unlink(missing_ok=True)
    args: list[str | os.PathLike[str]] = [
        seven_exe,
        "a",
        "-t7z",
        "-bd",
        "-y",
        "-sccUTF-8",
        "-mx=5",
    ]
    if header_encryption:
        args.append("-mhe=on")
    args.extend(["-p", archive.resolve(), *names])
    result = run_process(
        args,
        cwd=source,
        timeout=180,
        stdin_data=seven_password_input(password),
    )
    if not result.ok or not archive.is_file():
        archive.unlink(missing_ok=True)
        return False, describe_tool_failure(result, "7z.exe")
    return True, "7z.exe 已创建 7Z 样本（-mhe=on）"


def seven_zip_create_split(
    seven_exe: Path,
    source: Path,
    archive: Path,
    names: Sequence[str],
) -> tuple[bool, str, Path | None]:
    """用 7z.exe 创建 .7z.001 分卷；返回首卷路径。"""

    first = archive.with_name(f"{archive.name}.001")
    for volume in split_volumes(first):
        volume.unlink(missing_ok=True)
    archive.unlink(missing_ok=True)
    result = run_process(
        [
            seven_exe,
            "a",
            "-t7z",
            "-bd",
            "-y",
            "-sccUTF-8",
            "-mx=0",
            "-v64k",
            archive.resolve(),
            *names,
        ],
        cwd=source,
        timeout=180,
    )
    volumes = split_volumes(first)
    if not result.ok or not volumes:
        for volume in volumes:
            volume.unlink(missing_ok=True)
        return False, describe_tool_failure(result, "7z.exe"), None
    return True, f"7z.exe 已创建 {len(volumes)} 个分卷", first


def seven_zip_verify_volume(
    seven_exe: Path,
    first_volume: Path,
    work: Path,
    slug: str,
    files_expected: Mapping[str, bytes],
) -> tuple[bool, str]:
    """用 7z.exe 独立校验并解压 .7z.001 分卷。"""

    test_result = run_process(
        [
            seven_exe,
            "t",
            "-bd",
            "-y",
            "-sccUTF-8",
            "--",
            first_volume.resolve(),
        ],
        cwd=work,
        timeout=180,
    )
    if not test_result.ok:
        return False, f"7z.exe 分卷校验失败（{describe_tool_failure(test_result, '7z.exe')}）"

    destination = work / "seven-independent" / slug / "dest"
    if destination.exists():
        raise CheckError(f"7z.exe 分卷解压目标不是全新目录：{destination}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    extract_result = run_process(
        [
            seven_exe,
            "x",
            "-bd",
            "-y",
            "-sccUTF-8",
            f"-o{destination}",
            "--",
            first_volume.resolve(),
        ],
        cwd=work,
        timeout=180,
    )
    if not extract_result.ok:
        return False, f"7z.exe 分卷解压失败（{describe_tool_failure(extract_result, '7z.exe')}）"
    if not destination.is_dir():
        return False, "7z.exe 未生成分卷解压目录"

    matched, message = verify_extracted(destination, files_expected, set())
    if not matched:
        return False, f"7z.exe 分卷解压结果异常：{message}"
    return True, f"7z.exe 独立校验/解压分卷 {len(files_expected)} 文件哈希一致"


def split_volumes(first: Path) -> list[Path]:
    """按数字后缀收集同一分卷组，只接受 .001/.002 这种三位序号。"""

    prefix = first.name[:-3]
    volumes: list[tuple[int, Path]] = []
    if not first.parent.is_dir():
        return []
    for candidate in first.parent.iterdir():
        name = candidate.name
        if not name.startswith(prefix):
            continue
        suffix = name[len(prefix):]
        if suffix and suffix.isdigit():
            volumes.append((int(suffix), candidate))
    volumes.sort(key=lambda item: item[0])
    return [path for _index, path in volumes]


def copy_split_set(
    volumes: Sequence[Path],
    target: Path,
    *,
    skip: Path | None = None,
    extra: bool = False,
) -> Path:
    """复制分卷组用于反例；可删除一卷或复制末卷制造多余卷。"""

    target.mkdir(parents=True)
    copies: list[Path] = []
    for volume in volumes:
        if skip is not None and volume.name == skip.name:
            continue
        destination = target / volume.name
        shutil.copyfile(volume, destination)
        copies.append(destination)
    if extra and copies:
        last = copies[-1]
        base, _, number = last.name.rpartition(".")
        copies.append(target / f"{base}.{int(number) + 1:03d}")
        shutil.copyfile(last, copies[-1])
    return target / volumes[0].name


def seven_zip_verify(
    seven_exe: Path,
    archive: Path,
    work: Path,
    slug: str,
    password: str,
    files_expected: Mapping[str, bytes],
    dirs_expected: set[str] | None = None,
) -> tuple[bool, str]:
    """用 7z.exe 独立校验并解压加密 ZIP 或 7Z（密码只走标准输入）。

    校验和解压都不传 -p：7-Zip 26.06 会把裸 -p 当作空密码，直接判定
    “无法打开加密的压缩包”或按空密码失败。省略 -p 时 7z 会自行提示，
    密码仍只经标准输入应答，不出现在命令行、环境变量或报告里。
    """

    test_result = run_process(
        [
            seven_exe,
            "t",
            "-bd",
            "-y",
            "-sccUTF-8",
            # 刻意不传 -p，由 7z 提示并从标准输入读口令。
            "--",
            archive.resolve(),
        ],
        cwd=work,
        timeout=180,
        stdin_data=seven_password_input(password),
    )
    if not test_result.ok:
        return False, f"7z.exe 校验失败（{describe_tool_failure(test_result, '7z.exe')}）"

    destination = work / "seven-independent" / slug / "dest"
    if destination.exists():
        raise CheckError(f"7z.exe 独立解压目标不是全新目录：{destination}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    extract_result = run_process(
        [
            seven_exe,
            "x",
            "-bd",
            "-y",
            "-sccUTF-8",
            # 同样不传 -p，只靠 7z 的提示经标准输入取密码。
            f"-o{destination}",
            "--",
            archive.resolve(),
        ],
        cwd=work,
        timeout=180,
        stdin_data=seven_password_input(password),
    )
    if not extract_result.ok:
        return False, f"7z.exe 解压失败（{describe_tool_failure(extract_result, '7z.exe')}）"
    if not destination.is_dir():
        return False, "7z.exe 未生成解压目录"

    matched, message = verify_extracted(destination, files_expected, dirs_expected)
    if not matched:
        return False, f"7z.exe 解压结果异常：{message}"
    return True, f"7z.exe 独立校验/解压 {len(files_expected)} 文件哈希一致"


def add_rar_rows(
    rows: list[Row],
    exe: Path,
    work: Path,
    rar_dir: Path | None,
) -> None:
    if rar_dir is None:
        for _key, filename, label in RAR_SAMPLES:
            rows.append(
                skipped_row(
                    "读取",
                    f"{label}（{filename}，--rar-dir 未提供）",
                    "跳过：未提供 --rar-dir",
                )
            )
        return

    tar_exe = shutil.which("tar.exe")
    if os.name != "nt" or not tar_exe:
        for _key, filename, label in RAR_SAMPLES:
            rows.append(
                skipped_row(
                    "读取",
                    f"{label}（{filename}，libarchive 样本）",
                    "跳过：未找到 Windows tar.exe",
                )
            )
        return

    for key, filename, label in RAR_SAMPLES:
        archive = rar_dir / filename
        if not archive.is_file():
            raise CheckError(f"--rar-dir 中缺少样本：{filename}")
        row = Row(
            category="读取",
            label=f"{label}（{filename}，libarchive 样本）",
            supported=True,
            expected="支持",
            independent="未复核",
        )
        tree, note = inspect_tar_archive(
            tar_exe,
            archive,
            work,
            f"rar-{key}",
        )
        if tree is None:
            row.independent = note
            row.hard_fail = True
            row.conclusion = "回归"
            row.details.append(f"独立复核：{note}")
            rows.append(row)
            continue
        if not tree.files:
            row.independent = "tar.exe 未解压出文件"
            row.hard_fail = True
            row.conclusion = "回归"
            row.details.append(f"独立复核：{row.independent}")
            rows.append(row)
            continue

        row.independent = note
        exercise_archive(
            exe,
            archive,
            row,
            work=work,
            slug=f"rar-{key}",
            list_expected=tree.list_sizes,
            files_expected=tree.files,
            dirs_expected=tree.dirs,
            read_expected=tree.files,
            list_files_only=True,
        )
        finalize_row(row)
        rows.append(row)


def sha256_file(path: Path) -> str:
    """流式计算文件哈希，避免把大分卷整体读入内存。"""

    digest = hashlib.sha256()
    try:
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
    except OSError as exc:
        raise CheckError(
            f"无法读取 {path.name}：{exc.strerror or 'I/O 错误'}"
        ) from exc
    return digest.hexdigest()


@dataclass(frozen=True)
class FileFingerprint:
    name: str
    size: int
    sha256: str


def fingerprint_group(paths: Sequence[Path]) -> tuple[FileFingerprint, ...]:
    """记录有序分卷组的名称、大小和内容指纹，用于只读前后比对。"""

    fingerprints: list[FileFingerprint] = []
    for path in paths:
        try:
            size = path.stat().st_size
        except OSError as exc:
            raise CheckError(
                f"无法读取 {path.name}：{exc.strerror or 'I/O 错误'}"
            ) from exc
        fingerprints.append(FileFingerprint(path.name, size, sha256_file(path)))
    return tuple(fingerprints)


def describe_group_fingerprint(fingerprints: Sequence[FileFingerprint]) -> str:
    combined = hashlib.sha256()
    for item in fingerprints:
        combined.update(item.name.encode("utf-8"))
        combined.update(b"\0")
        combined.update(str(item.size).encode("ascii"))
        combined.update(b"\0")
        combined.update(item.sha256.encode("ascii"))
        combined.update(b"\n")
    total = sum(item.size for item in fingerprints)
    return (
        f"整组 {len(fingerprints)} 卷共 {total} 字节，"
        f"SHA-256 指纹 {combined.hexdigest()[:16]}"
    )


def archive_basename(name: str) -> str:
    normalized = name.replace("\\", "/").rstrip("/")
    return normalized.rsplit("/", 1)[-1]


def discover_split_zip_sample(
    directory: Path,
) -> tuple[list[Path], dict[str, bytes]]:
    """严格校验 game.z01 至 game.zip 的连续分卷组与 input/ 三文件。"""

    if not directory.is_dir():
        raise CheckError("--split-zip-dir 不是目录")

    main: Path | None = None
    numbered: dict[int, Path] = {}
    try:
        entries = sorted(directory.iterdir(), key=lambda item: item.name.lower())
    except OSError as exc:
        raise CheckError(
            f"无法读取 --split-zip-dir：{exc.strerror or 'I/O 错误'}"
        ) from exc

    for path in entries:
        name = path.name
        lower = name.lower()
        if lower == SPLIT_ZIP_MAIN_NAME:
            if name != SPLIT_ZIP_MAIN_NAME:
                raise CheckError("主分卷名必须为 game.zip")
            if main is not None:
                raise CheckError("game.zip 重名")
            main = path
            continue
        if not lower.startswith("game.z"):
            continue
        suffix = lower[len("game.z"):]
        if not suffix.isdigit():
            continue
        number = int(suffix)
        if number <= 0:
            raise CheckError("game.zNN 分卷序号必须从 1 开始")
        expected_name = f"game.z{number:02d}"
        if lower != expected_name:
            raise CheckError("分卷名必须为 game.z01、game.z02 …")
        if number in numbered:
            raise CheckError("game.zNN 分卷序号重复")
        if path.is_symlink() or not path.is_file():
            raise CheckError(f"{expected_name} 不是普通文件")
        numbered[number] = path

    if main is None or main.is_symlink() or not main.is_file():
        raise CheckError("--split-zip-dir 缺少可读的 game.zip")
    numbers = sorted(numbered)
    if not numbers:
        raise CheckError("--split-zip-dir 缺少 game.z01 至 game.zNN 分卷")
    if numbers != list(range(1, len(numbers) + 1)):
        raise CheckError("game.zNN 分卷序号必须从 1 开始且连续")

    volumes = [numbered[number] for number in numbers]
    volumes.append(main)

    input_dir = directory / SPLIT_ZIP_INPUT_DIR
    if input_dir.is_symlink() or not input_dir.is_dir():
        raise CheckError("--split-zip-dir 下缺少 input/ 目录")
    inputs: dict[str, bytes] = {}
    try:
        input_entries = sorted(input_dir.iterdir(), key=lambda item: item.name)
    except OSError as exc:
        raise CheckError(
            f"无法读取 input/：{exc.strerror or 'I/O 错误'}"
        ) from exc
    for path in input_entries:
        if path.is_symlink() or not path.is_file():
            raise CheckError("input/ 只能包含普通文件")
        if path.name not in SPLIT_ZIP_INPUT_FILES:
            raise CheckError(
                "input/ 只能包含 alpha.bin、beta.bin、gamma.bin"
            )
        try:
            inputs[path.name] = path.read_bytes()
        except OSError as exc:
            raise CheckError(
                f"无法读取 input/{path.name}：{exc.strerror or 'I/O 错误'}"
            ) from exc
    if set(inputs) != set(SPLIT_ZIP_INPUT_FILES):
        raise CheckError("input/ 缺少 alpha.bin、beta.bin 或 gamma.bin")
    return volumes, inputs


def copy_group_files(sources: Sequence[Path], target: Path) -> list[Path]:
    """把分卷副本复制到临时目录；原件只读，不在此处修改。"""

    try:
        target.mkdir(parents=True)
    except OSError as exc:
        raise CheckError(
            f"无法创建临时目录：{exc.strerror or 'I/O 错误'}"
        ) from exc
    copies: list[Path] = []
    for source in sources:
        destination = target / source.name
        try:
            shutil.copyfile(source, destination)
        except OSError as exc:
            raise CheckError(
                f"无法复制分卷 {source.name}：{exc.strerror or 'I/O 错误'}"
            ) from exc
        copies.append(destination)
    return copies


def inspect_seven_zip_archive(
    seven_exe: Path,
    archive: Path,
    work: Path,
    slug: str,
) -> tuple[ExtractedTree | None, str]:
    """用 7z.exe 独立校验并解压 ZIP 跨卷，作为逐文件比对基准。"""

    test_result = run_process(
        [
            seven_exe,
            "t",
            "-bd",
            "-y",
            "-sccUTF-8",
            "--",
            archive.resolve(),
        ],
        cwd=work,
        timeout=300,
    )
    if not test_result.ok:
        return (
            None,
            "7z.exe 独立校验失败"
            f"（{describe_tool_failure(test_result, '7z.exe')}）",
        )

    destination = work / "split-zip-independent" / slug / "dest"
    if destination.exists():
        raise CheckError("7z.exe 独立解压目标不是全新目录")
    destination.mkdir(parents=True)
    extract_result = run_process(
        [
            seven_exe,
            "x",
            "-bd",
            "-y",
            "-sccUTF-8",
            f"-o{destination}",
            "--",
            archive.resolve(),
        ],
        cwd=work,
        timeout=300,
    )
    if not extract_result.ok:
        return (
            None,
            "7z.exe 独立解压失败"
            f"（{describe_tool_failure(extract_result, '7z.exe')}）",
        )
    if not destination.is_dir():
        return None, "7z.exe 未生成独立解压目录"

    files: dict[str, bytes] = {}
    actual_dirs: set[str] = set()
    try:
        for root_text, dirnames, filenames in os.walk(destination):
            root = Path(root_text)
            for dirname in dirnames:
                path = root / dirname
                if path.is_symlink():
                    return None, "7z.exe 解压结果含符号链接目录"
                actual_dirs.add(path.relative_to(destination).as_posix())
            for filename in filenames:
                path = root / filename
                if path.is_symlink():
                    return None, "7z.exe 解压结果含符号链接文件"
                relative = path.relative_to(destination).as_posix()
                if relative in files:
                    return None, f"7z.exe 解压结果含重复路径：{relative}"
                files[relative] = path.read_bytes()
    except OSError as exc:
        return None, f"读取 7z.exe 解压结果失败：{exc.strerror or 'I/O 错误'}"

    dirs = actual_dirs | expected_parent_dirs(files)
    matched, message = verify_extracted(destination, files, dirs)
    if not matched:
        return None, f"7z.exe 解压结果结构异常：{message}"
    return (
        ExtractedTree(
            files,
            dirs,
            {name: len(data) for name, data in files.items()},
        ),
        f"7z.exe 独立校验/解压 {len(files)} 文件",
    )


def match_input_files(
    files: Mapping[str, bytes], inputs: Mapping[str, bytes]
) -> tuple[dict[str, bytes] | None, str]:
    """独立解压结果必须与 input/ 三个文件逐名、逐 SHA-256 对应。"""

    by_name: dict[str, list[str]] = {}
    for name in files:
        by_name.setdefault(archive_basename(name), []).append(name)

    expected_names = set(inputs)
    actual_names = set(by_name)
    if actual_names != expected_names:
        parts: list[str] = []
        missing = sorted(expected_names - actual_names)
        extra = sorted(actual_names - expected_names)
        if missing:
            parts.append(f"缺少 {', '.join(missing)}")
        if extra:
            parts.append(f"多出 {', '.join(extra)}")
        return None, "独立解压文件名与 input/ 不一致（" + "；".join(parts) + "）"

    matched: dict[str, bytes] = {}
    for base, data in inputs.items():
        names = by_name[base]
        if len(names) != 1:
            return None, f"独立解压出现重复文件：{base}"
        name = names[0]
        if sha256_hex(files[name]) != sha256_hex(data):
            return None, f"独立解压内容与 input/{base} 的 SHA-256 不一致"
        matched[name] = data
    return (
        matched,
        f"input/ {len(inputs)} 文件与独立解压逐文件 SHA-256 一致",
    )


def expectation_from_listing(
    exe: Path,
    archive: Path,
    work: Path,
    inputs: Mapping[str, bytes],
) -> tuple[ExtractedTree | None, str]:
    """没有 7z.exe 时，用 newzip list 的条目名配合 input/ 建立基准。"""

    listing = run_newzip(exe, ["list", archive], work)
    if not listing.ok:
        return (
            None,
            "newzip list 无法列出样本"
            f"（{describe_expected_rejection(listing)}）",
        )
    try:
        actual = parse_list_output(decode_output(listing.stdout))
    except ValueError as exc:
        return None, f"newzip list 输出异常：{exc}"

    files: dict[str, bytes] = {}
    explicit_dirs: set[str] = set()
    seen: set[str] = set()
    for name, size in actual.items():
        if name.endswith(("/", "\\")):
            if size != 0:
                return None, f"目录条目含数据：{name}"
            explicit_dirs.add(normalize_dir_name(name))
            continue
        base = archive_basename(name)
        if base not in inputs:
            return None, f"样本含 input/ 之外的条目：{name}"
        if base in seen:
            return None, f"样本含重复文件名：{base}"
        if size != len(inputs[base]):
            return None, f"样本条目大小与 input/{base} 不一致"
        seen.add(base)
        files[name] = inputs[base]

    if seen != set(inputs):
        missing = sorted(set(inputs) - seen)
        return None, "样本缺少文件：" + "、".join(missing)

    dirs = explicit_dirs | expected_parent_dirs(files)
    return (
        ExtractedTree(
            files,
            dirs,
            {name: len(data) for name, data in files.items()},
        ),
        "未找到 7z.exe；以 newzip list 条目名和 input/ 大小/哈希为复核基准",
    )


def add_split_zip_rows(
    rows: list[Row],
    exe: Path,
    work: Path,
    split_zip_dir: Path | None,
) -> None:
    """只读复核真实 Bandizip ZIP 跨卷；未提供参数时不增加任何用例。"""

    if split_zip_dir is None:
        return

    group, inputs = discover_split_zip_sample(split_zip_dir)
    original_fingerprint = fingerprint_group(group)
    original_note = describe_group_fingerprint(original_fingerprint)
    seven_exe = locate_seven_zip(exe)

    root = work / "split-zip"
    root.mkdir()
    sample_dir = root / "sample"
    copies = copy_group_files(group, sample_dir)
    copied_fingerprint = fingerprint_group(copies)
    if copied_fingerprint != original_fingerprint:
        raise CheckError("复制后的分卷组指纹与原始样本不一致")

    main_name = group[-1].name
    first_name = group[0].name
    if seven_exe is not None:
        tree, independent_note = inspect_seven_zip_archive(
            seven_exe,
            sample_dir / main_name,
            work,
            "split-zip",
        )
        if tree is not None:
            expected, match_note = match_input_files(tree.files, inputs)
            if expected is None:
                tree = None
                independent_note = match_note
            else:
                tree = ExtractedTree(
                    expected,
                    tree.dirs,
                    {name: len(data) for name, data in expected.items()},
                )
                independent_note = f"{independent_note}；{match_note}"
    else:
        tree, independent_note = expectation_from_listing(
            exe,
            sample_dir / main_name,
            work,
            inputs,
        )

    created_rows: list[Row] = []
    entries = (
        (sample_dir / main_name, "game.zip", "main"),
        (sample_dir / first_name, "game.z01", "first"),
    )
    for archive, entry_label, slug_suffix in entries:
        row = Row(
            category="分卷",
            label=f"Bandizip ZIP 跨卷（{entry_label} 入口，真实样本）",
            supported=True,
            expected="支持",
            independent=f"{original_note}；{independent_note}",
        )
        if tree is None:
            row.hard_fail = True
            row.conclusion = "回归"
            row.details.append(f"独立复核：{independent_note}")
        else:
            exercise_archive(
                exe,
                archive,
                row,
                work=work,
                slug=f"split-zip-{slug_suffix}",
                list_expected=tree.list_sizes,
                files_expected=tree.files,
                dirs_expected=tree.dirs,
                read_expected=tree.files,
                list_files_only=True,
                sanitize_failures=True,
            )
            finalize_row(row)
        rows.append(row)
        created_rows.append(row)

    copied_after = fingerprint_group(copies)
    try:
        sample_names = {path.name for path in sample_dir.iterdir()}
    except OSError as exc:
        raise CheckError(
            f"无法读取临时样本目录：{exc.strerror or 'I/O 错误'}"
        ) from exc
    sample_unchanged = (
        copied_after == copied_fingerprint
        and sample_names == {path.name for path in copies}
    )

    rejected_rows: list[Row] = []
    data_volumes = group[:-1]
    if len(data_volumes) < 2:
        skipped = skipped_rejection_row(
            "分卷",
            "Bandizip ZIP 跨卷缺少中间卷（拒绝）",
            "跳过：样本只有 game.z01 与 game.zip，没有可删除的中间卷",
        )
        rows.append(skipped)
        rejected_rows.append(skipped)
    else:
        negative_dir = root / "missing-middle"
        negative_copies = copy_group_files(group, negative_dir)
        # 选一个真正的中间卷：既不是 game.z01，也不是末尾的 game.zip。
        middle_index = (len(negative_copies) - 1) // 2
        middle_index = min(max(middle_index, 1), len(negative_copies) - 2)
        removed = negative_copies[middle_index]
        removed_name = removed.name
        try:
            removed.unlink()
        except OSError as exc:
            raise CheckError(
                "无法删除副本中的中间卷："
                f"{exc.strerror or 'I/O 错误'}"
            ) from exc

        remaining = [
            path for path in negative_copies if path.name != removed_name
        ]
        remaining_before = fingerprint_group(remaining)
        negative_names = {path.name for path in remaining}

        for archive, entry_label, slug in (
            (negative_dir / main_name, "game.zip", "split-zip-missing-main"),
            (negative_dir / first_name, "game.z01", "split-zip-missing-first"),
        ):
            row = Row(
                category="分卷",
                label=(
                    "Bandizip ZIP 跨卷缺少中间卷"
                    f"（{entry_label} 入口，拒绝）"
                ),
                supported=False,
                expected="拒绝",
                independent=(
                    f"复制后删除 {removed_name}；分卷序号不连续时"
                    " list/test/extract 必须全部拒绝且无残留"
                ),
            )
            exercise_rejection(exe, archive, row, work=work, slug=slug)
            try:
                current_names = {
                    path.name for path in negative_dir.iterdir()
                }
            except OSError as exc:
                raise CheckError(
                    "无法读取缺卷副本目录："
                    f"{exc.strerror or 'I/O 错误'}"
                ) from exc
            if current_names != negative_names:
                row.hard_fail = True
                row.details.append("拒绝后缺卷副本目录出现残留或分卷缺失")
            if fingerprint_group(remaining) != remaining_before:
                row.hard_fail = True
                row.details.append("拒绝后其余分卷指纹发生变化")
            if not row.hard_fail:
                row.independent += "；其余分卷指纹未变且无残留"
            finalize_row(row)
            rows.append(row)
            rejected_rows.append(row)

    original_unchanged = fingerprint_group(group) == original_fingerprint
    if original_unchanged:
        for row in (*created_rows, *rejected_rows):
            row.independent = f"{row.independent}；原始整组指纹运行前后未变"
    else:
        for row in (*created_rows, *rejected_rows):
            row.hard_fail = True
            row.details.append("原始样本整组指纹发生变化")
            row.conclusion = "回归" if row.supported else "异常"

    if not sample_unchanged:
        for row in created_rows:
            row.hard_fail = True
            row.details.append("读取后临时样本副本发生变化")
            row.conclusion = "回归"


def add_seven_rows(
    rows: list[Row],
    exe: Path,
    work: Path,
    root: Path,
    seven_exe: Path,
    password: str,
    wrong_password: str,
) -> None:
    """文件头加密 7Z：正确密码可读，缺密/错密必须拒绝且无残留。"""

    source = root / "seven-src"
    write_tree(source, CRYPT_FILES)
    archive = root / "header-encrypted.7z"
    crypt_list = {name: len(data) for name, data in CRYPT_FILES.items()}

    row = Row(
        category="加密",
        label="7Z 文件头加密（7z.exe -p -mhe=on，--password-stdin）",
        supported=True,
        expected="支持",
        independent="7z.exe 创建文件头加密 7Z 样本",
    )
    created, note = seven_zip_create_seven(
        seven_exe,
        source,
        archive,
        sorted(CRYPT_FILES),
        password,
        header_encryption=True,
    )
    if not created:
        row.independent = note
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"7z.exe 创建加密 7Z 失败：{note}")
        rows.append(row)
        return

    valid, message = seven_zip_verify(
        seven_exe,
        archive,
        work,
        "encrypted-7z",
        password,
        CRYPT_FILES,
    )
    if not valid:
        row.independent = message
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"独立复核：{message}")
        rows.append(row)
        return

    row.independent = message
    exercise_archive(
        exe,
        archive,
        row,
        work=work,
        slug="encrypted-7z",
        list_expected=crypt_list,
        files_expected=CRYPT_FILES,
        read_expected=CRYPT_FILES,
        password=password,
    )
    check_wrong_password(
        exe,
        archive,
        row,
        work=work,
        slug="encrypted-7z",
        wrong_password=wrong_password,
        require_list_password=True,
    )
    if not row.hard_fail:
        row.independent += "；正确密码往返、缺密/错密拒绝且无残留"
    finalize_row(row)
    rows.append(row)


def add_split_rows(
    rows: list[Row],
    exe: Path,
    work: Path,
    root: Path,
    seven_exe: Path,
) -> None:
    """7Z 分卷读取：正例验证全流程，反例验证缺卷/多卷/续卷直读被拒绝。"""

    source = root / "split-src"
    write_tree(source, SPLIT_FILES)
    archive = root / "split.7z"
    files_expected = dict(SPLIT_FILES)
    list_expected = {name: len(data) for name, data in files_expected.items()}

    row = Row(
        category="分卷",
        label="7Z .7z.001 分卷读取（7z.exe -v64k 创建）",
        supported=True,
        expected="支持",
        independent="7z.exe 创建分卷样本",
    )
    created, note, first = seven_zip_create_split(
        seven_exe, source, archive, sorted(SPLIT_FILES)
    )
    if not created or first is None:
        row.independent = note
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"7z.exe 创建分卷失败：{note}")
        rows.append(row)
        for label in (
            "7Z .7z.001 缺少中间卷（拒绝）",
            "7Z .7z.001 多余卷（拒绝）",
            "7Z .7z.001 首卷签名损坏（拒绝）",
            "7Z .7z.002 续卷不能直接作为入口（拒绝）",
        ):
            rows.append(
                skipped_rejection_row(
                    "分卷", label, "跳过：分卷样本创建失败"
                )
            )
        return

    volumes = split_volumes(first)
    if len(volumes) < 3:
        row.independent = f"7z.exe 只生成 {len(volumes)} 卷"
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append("分卷数量不足，无法验证缺卷/多余卷反例")
        rows.append(row)
        return

    valid, message = seven_zip_verify_volume(
        seven_exe, first, work, "split-7z", files_expected
    )
    if not valid:
        row.independent = message
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"独立复核：{message}")
        rows.append(row)
    else:
        row.independent = f"{note}（{len(volumes)} 卷）；{message}"
        exercise_archive(
            exe,
            first,
            row,
            work=work,
            slug="split-7z",
            list_expected=list_expected,
            files_expected=files_expected,
            read_expected=files_expected,
        )
        finalize_row(row)
        rows.append(row)

    def append_rejection(
        slug: str, label: str, note_text: str, target: Path
    ) -> None:
        rejected = Row(
            category="分卷",
            label=label,
            supported=False,
            expected="拒绝",
            independent=note_text,
        )
        exercise_rejection(exe, target, rejected, work=work, slug=slug)
        finalize_row(rejected)
        rows.append(rejected)

    missing_first = copy_split_set(
        volumes, root / "split-missing", skip=volumes[1]
    )
    append_rejection(
        "split-missing",
        "7Z .7z.001 缺少中间卷（拒绝）",
        "复制样本后删除 .002；分卷序号必须连续",
        missing_first,
    )

    extra_first = copy_split_set(volumes, root / "split-extra", extra=True)
    append_rejection(
        "split-extra",
        "7Z .7z.001 多余卷（拒绝）",
        "复制末卷为下一卷；合并长度必须与 7z 文件头一致",
        extra_first,
    )

    bad_first = copy_split_set(volumes, root / "split-bad-signature")
    corrupted = bytearray(bad_first.read_bytes())
    corrupted[0] ^= 0xFF
    bad_first.write_bytes(bytes(corrupted))
    append_rejection(
        "split-bad-signature",
        "7Z .7z.001 首卷签名损坏（拒绝）",
        "首字节翻转后不再是 7z 签名",
        bad_first,
    )

    append_rejection(
        "split-continuation",
        "7Z .7z.002 续卷不能直接作为入口（拒绝）",
        "只有 .001 能作为分卷入口；.002 必须拒绝",
        volumes[1],
    )


def add_encryption_rows(
    rows: list[Row],
    exe: Path,
    work: Path,
    input_tree: Path,
) -> None:
    seven_exe = locate_seven_zip(exe)
    if seven_exe is None:
        for label in (
            "AES-256 ZIP（7z.exe 生成）",
            "ZipCrypto ZIP（7z.exe 生成）",
            "create secure.zip 多项（AES-256，7z.exe 反向验证）",
            "7Z 文件头加密（7z.exe -p -mhe=on）",
            "7Z .7z.001 分卷读取",
            "7Z .7z.001 分卷反例（缺卷/多卷/续卷直读）",
        ):
            factory = (
                skipped_rejection_row if "反例" in label else skipped_row
            )
            category = "分卷" if "分卷" in label else "加密"
            rows.append(
                factory(
                    category,
                    label,
                    "跳过：newzip 同目录缺少 7z.exe/7z.dll",
                )
            )
        return

    root = work / "encryption"
    root.mkdir()
    source = root / "src"
    write_tree(source, CRYPT_FILES)
    password = make_password()
    wrong_password = make_wrong_password()
    crypt_list = {name: len(data) for name, data in CRYPT_FILES.items()}
    names = sorted(CRYPT_FILES)

    samples = (
        (
            "AES256",
            "AES-256 ZIP（7z.exe 生成，--password-stdin）",
            "seven-aes256.zip",
            "encrypted-aes256",
        ),
        (
            "ZipCrypto",
            "ZipCrypto ZIP（7z.exe 生成，--password-stdin）",
            "seven-zipcrypto.zip",
            "encrypted-zipcrypto",
        ),
    )
    for mode, label, filename, slug in samples:
        archive = root / filename
        row = Row(
            category="加密",
            label=label,
            supported=True,
            expected="支持",
            independent="7z.exe 生成加密样本",
        )
        created, note = seven_zip_create_zip(
            seven_exe,
            source,
            archive,
            mode,
            password,
            names,
        )
        if not created:
            row.independent = note
            row.conclusion = "回归"
            row.hard_fail = True
            row.details.append(f"7z.exe 创建加密样本失败：{note}")
            rows.append(row)
            continue

        valid, message = seven_zip_verify(
            seven_exe,
            archive,
            work,
            slug,
            password,
            CRYPT_FILES,
        )
        if not valid:
            row.independent = message
            row.conclusion = "回归"
            row.hard_fail = True
            row.details.append(f"独立复核：{message}")
            rows.append(row)
            continue

        row.independent = message
        exercise_archive(
            exe,
            archive,
            row,
            work=work,
            slug=slug,
            list_expected=crypt_list,
            files_expected=CRYPT_FILES,
            read_expected=CRYPT_FILES,
            password=password,
        )
        check_wrong_password(
            exe,
            archive,
            row,
            work=work,
            slug=slug,
            wrong_password=wrong_password,
        )
        if not row.hard_fail:
            row.independent += "；正确密码往返、错密拒绝且无残留"
        finalize_row(row)
        rows.append(row)

    add_seven_rows(rows, exe, work, root, seven_exe, password, wrong_password)
    add_split_rows(rows, exe, work, root, seven_exe)

    created_dir = root / "created"
    created_dir.mkdir()
    archive = created_dir / "secure.zip"
    loose = work / "fixtures" / LOOSE_NAME
    expected_files = {
        f"{INPUT_DIR_NAME}/{name}": data for name, data in SAMPLE_FILES.items()
    }
    expected_files[LOOSE_NAME] = LOOSE_TEXT

    row = Row(
        category="加密",
        label="create secure.zip 多项（AES-256，7z.exe 反向验证）",
        supported=True,
        expected="支持",
        independent="7z.exe 反向验证",
    )
    result = run_newzip(
        exe,
        [
            "create",
            archive,
            input_tree,
            loose,
            "--password-stdin",
        ],
        work,
        stdin_data=password_input(password),
    )
    ensure_no_secret(result, password, row, "create（加密 ZIP）")
    if not result.ok or not archive.is_file():
        row.independent = "create 失败"
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"create：{describe_process_failure(result)}")
        rows.append(row)
        return

    valid, message = seven_zip_verify(
        seven_exe,
        archive,
        work,
        "encrypted-created",
        password,
        expected_files,
    )
    if not valid:
        row.independent = message
        row.conclusion = "回归"
        row.hard_fail = True
        row.details.append(f"7z.exe 反向验证：{message}")
        rows.append(row)
        return

    row.independent = message
    exercise_archive(
        exe,
        archive,
        row,
        work=work,
        slug="encrypted-created",
        list_expected=expected_list(expected_files, include_directories=True),
        files_expected=expected_files,
        read_expected=expected_files,
        password=password,
    )
    check_wrong_password(
        exe,
        archive,
        row,
        work=work,
        slug="encrypted-created",
        wrong_password=wrong_password,
    )
    if not row.hard_fail:
        row.independent += "；正确密码往返、错密拒绝且无残留"
    finalize_row(row)
    rows.append(row)


def format_cell(value: object) -> str:
    text = str(value).replace("\r", " ").replace("\n", " ")
    text = text.replace("|", "\\|")
    return text if text else "—"


def print_report(rows: Sequence[Row]) -> None:
    headers = [
        "类别",
        "用例",
        "预期",
        "list",
        "test",
        "extract",
        "read",
        "独立复核",
        "结论",
    ]
    print(f"## NewZip {REPORT_VERSION} 黑盒格式自检")
    print()
    print(
        "> 覆盖 ZIP/JAR（STORED/DEFLATED/BZIP2/LZMA）、TAR、TGZ、GZ、BZ2、XZ、"
        "7Z（含文件头加密）、.7z.001 分卷与 Bandizip ZIP 跨卷"
        "（--split-zip-dir 可选）；密码只经标准输入，不出现在命令行或输出。"
        "7z.exe 只在创建时传裸 -p，校验/解压改为让 7z 提示（兼容 26.06）。"
    )
    print()
    print("| " + " | ".join(headers) + " |")
    print("| " + " | ".join("---" for _ in headers) + " |")
    for row in rows:
        values = [
            row.category,
            row.label,
            row.expected,
            row.list_state,
            row.test_state,
            row.extract_state,
            row.read_state,
            row.independent,
            row.conclusion,
        ]
        print("| " + " | ".join(format_cell(value) for value in values) + " |")


def summarize(rows: Sequence[Row]) -> tuple[int, list[Row], list[Row]]:
    supported = [row for row in rows if row.supported]
    passed_supported = [row for row in supported if row.conclusion == "通过"]
    regressions = [
        row for row in supported if row.conclusion not in ("通过", "跳过")
    ]
    other_failures = [
        row
        for row in rows
        if not row.supported and row.hard_fail and row.conclusion != "跳过"
    ]
    skipped = [row for row in rows if row.skipped]

    print()
    print(
        f"> 支持用例：{len(passed_supported)}/{len(supported)} 通过；"
        f"不支持用例：{len(rows) - len(supported) - len(skipped)} 个；"
        f"跳过：{len(skipped)} 个。"
    )
    failed = bool(regressions or other_failures)
    if failed:
        print(
            "> 结果：失败"
            f"（支持用例回归 {len(regressions)} 个，其他校验错误 "
            f"{len(other_failures)} 个）。"
        )
    else:
        print("> 结果：通过。")
    return (1 if failed else 0), regressions, other_failures


def print_failure_details(regressions: Sequence[Row], other_failures: Sequence[Row]) -> None:
    failures = [*regressions, *other_failures]
    if not failures:
        return
    print("\n失败详情：", file=sys.stderr)
    for row in failures:
        reason = "；".join(row.details) if row.details else row.conclusion
        print(f"- [{row.category}] {row.label}：{reason}", file=sys.stderr)


def run_checks(
    exe: Path,
    rar_dir: Path | None,
    split_zip_dir: Path | None,
) -> tuple[list[Row], str]:
    with tempfile.TemporaryDirectory(prefix="newzip-formats-") as temporary:
        work = Path(temporary)
        paths, seven_note = prepare_fixtures(work)
        input_tree = work / "fixtures" / "input"

        rows: list[Row] = []
        add_fixture_rows(rows, exe, paths, seven_note, work)
        add_rar_rows(rows, exe, work, rar_dir)
        add_split_zip_rows(rows, exe, work, split_zip_dir)
        add_create_rows(rows, exe, work, input_tree)
        add_encryption_rows(rows, exe, work, input_tree)
        return rows, seven_note


def main(argv: Sequence[str] | None = None) -> int:
    configure_utf8()
    if sys.version_info < (3, 11):
        print("错误：需要 Python 3.11 或更高版本。", file=sys.stderr)
        return 2
    arguments = list(sys.argv if argv is None else argv)

    try:
        if any(argument in ("-h", "--help") for argument in arguments[1:]):
            print_usage()
            return 0
        supplied, rar_dir, split_zip_dir = parse_arguments(arguments)
        exe = resolve_executable(supplied)
        rows, _seven_note = run_checks(exe, rar_dir, split_zip_dir)
        print_report(rows)
        exit_code, regressions, other_failures = summarize(rows)
        print_failure_details(regressions, other_failures)
        return exit_code
    except CheckError as exc:
        print(f"错误：{exc}", file=sys.stderr)
        return 2
    except Exception as exc:  # 保留可诊断信息，但仍只做临时文件写入
        print(f"意外错误：{exc}", file=sys.stderr)
        traceback.print_exc(file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())

