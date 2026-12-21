#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""NewZip 0.3.0 Windows 大型压缩包实测（仅标准库）。

只通过命令行调用 newzip 和同目录 7z.exe，不导入项目源码，也不读取
``--dir`` 中已有的其他文件。每个夹具和每次解压都在 ``--dir`` 下使用独立的
``TemporaryDirectory``，退出时自动清理；唯一持久输出是 ``--out`` 报告。

用法：
    python scripts/bench-v3.py --exe target/release/newzip.exe \
        --dir .work/v3 --out verification/performance-0.3.0.md
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import random
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import zipfile
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path, PurePosixPath
from typing import Callable, Iterator, Sequence

REPO_ROOT = Path(__file__).resolve().parent.parent

MIB = 1024 * 1024
GIB = 1024 * MIB
MIN_FREE_FOR_EXTRACT = 40 * GIB
ZIP_TIME = (1980, 1, 1, 0, 0, 0)

STARTUP_NAME = "00-startup.txt"
SECOND_GATE_NAME = "zz-second-gate.txt"
STARTUP_DATA = (
    b"NewZip 0.3.0 / Windows / ZIP64 benchmark\n"
    b"startup marker: first entry, small deterministic payload\n"
) * 32
SECOND_GATE_DATA = bytes(range(256)) * 16 + b"\nsecond-gate: last entry\n"

LARGE_FILE_COUNT = 17
BLOCKS_PER_LARGE_FILE = GIB // MIB
ZERO_BLOCK = b"\x00" * MIB
LARGE_TOTAL_ZERO_BYTES = LARGE_FILE_COUNT * GIB
LARGE_ENTRY_COUNT = LARGE_FILE_COUNT + 2


def large_block_name(index: int) -> str:
    return f"zeros/block-{index:02d}.bin"


LARGE_EXPECTED: dict[str, int] = {STARTUP_NAME: len(STARTUP_DATA)}
for _block_index in range(LARGE_FILE_COUNT):
    LARGE_EXPECTED[large_block_name(_block_index)] = GIB
LARGE_EXPECTED[SECOND_GATE_NAME] = len(SECOND_GATE_DATA)
LARGE_EXPECTED_TOTAL = sum(LARGE_EXPECTED.values())

MANY_COUNT = 100010
MANY_LAST_INDEX = MANY_COUNT - 1


def many_entry_name(index: int) -> str:
    return f"many/file-{index:06d}.txt"


def many_entry_data(index: int) -> bytes:
    return f"NewZip 0.3.0 many-entry fixture #{index:06d}\n".encode("utf-8")


MANY_LAST_NAME = many_entry_name(MANY_LAST_INDEX)
MANY_LAST_DATA = many_entry_data(MANY_LAST_INDEX)

MEDIUM_COUNT = 500
MEDIUM_TOTAL = 32 * MIB
MEDIUM_DIRS = 20
MEDIUM_SEED = 20260300


def medium_entry_name(index: int) -> str:
    return f"medium/d{index % MEDIUM_DIRS:02d}/file-{index:04d}.bin"


class BenchError(RuntimeError):
    """断言或外部命令失败。"""


def require(condition: bool, message: str) -> None:
    if not condition:
        raise BenchError(message)


def configure_utf8() -> None:
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is None:
            continue
        try:
            reconfigure(encoding="utf-8", errors="backslashreplace", newline="\n")
        except (OSError, ValueError):
            pass


def log(message: str) -> None:
    print(f"[bench-v3] {message}", flush=True)


@dataclass(frozen=True)
class RunResult:
    seconds: float
    returncode: int
    stdout: bytes = b""
    stderr: bytes = b""
    timed_out: bool = False
    launch_error: str | None = None

    @property
    def ok(self) -> bool:
        return (
            self.launch_error is None
            and not self.timed_out
            and self.returncode == 0
        )


@dataclass(frozen=True)
class StreamResult:
    seconds: float
    returncode: int
    bytes_read: int
    sha256: str
    stderr: bytes = b""
    timed_out: bool = False
    launch_error: str | None = None
    read_error: str | None = None

    @property
    def ok(self) -> bool:
        return (
            self.launch_error is None
            and self.read_error is None
            and not self.timed_out
            and self.returncode == 0
        )


class Report:
    def __init__(self) -> None:
        self.lines: list[str] = []

    def add(self, *lines: str) -> None:
        self.lines.extend(lines)


@dataclass
class BenchContext:
    exe: Path
    work_root: Path
    out_path: Path
    timeout: int
    version_text: str
    initial_free: int
    started: datetime
    report: Report


@contextmanager
def temp_stage(root: Path, label: str) -> Iterator[Path]:
    """在 --dir 下新建独立临时目录；离开 with 时自动删除。"""

    with tempfile.TemporaryDirectory(
        prefix=f"newzip-v3-{label}-", dir=os.fspath(root)
    ) as raw:
        yield Path(raw)


def decode_output(data: bytes) -> str:
    return data.decode("utf-8", "replace").replace("\r\n", "\n").replace("\r", "\n")


def _as_bytes(value: object) -> bytes:
    if isinstance(value, bytes):
        return value
    if isinstance(value, str):
        return value.encode("utf-8", "replace")
    return b""


def describe_run(result: RunResult) -> str:
    if result.launch_error:
        return f"无法启动：{result.launch_error}"
    if result.timed_out:
        return "命令超时"
    text = decode_output(result.stderr).strip()
    if not text:
        text = decode_output(result.stdout).strip()
    if text:
        first = text.splitlines()[0].strip()
        return f"退出码 {result.returncode}：{first[:300]}"
    return f"退出码 {result.returncode}"


def describe_stream(result: StreamResult) -> str:
    if result.launch_error:
        return f"无法启动：{result.launch_error}"
    if result.timed_out:
        return "命令超时"
    if result.read_error:
        return f"读取 stdout 失败：{result.read_error}"
    text = decode_output(result.stderr).strip()
    if text:
        return f"退出码 {result.returncode}：{text.splitlines()[0].strip()[:300]}"
    return f"退出码 {result.returncode}"


def run_capture(
    command: Sequence[str | os.PathLike[str]],
    *,
    cwd: Path,
    timeout: int,
) -> RunResult:
    arguments = [os.fspath(item) for item in command]
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
    started = time.perf_counter()
    try:
        completed = subprocess.run(
            arguments,
            cwd=os.fspath(cwd),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
            creationflags=flags,
        )
        return RunResult(
            time.perf_counter() - started,
            completed.returncode,
            completed.stdout or b"",
            completed.stderr or b"",
        )
    except subprocess.TimeoutExpired as exc:
        return RunResult(
            time.perf_counter() - started,
            -1,
            _as_bytes(exc.stdout),
            _as_bytes(exc.stderr),
            timed_out=True,
        )
    except OSError as exc:
        return RunResult(
            time.perf_counter() - started,
            -1,
            launch_error=str(exc),
        )


def run_newzip(ctx: BenchContext, args: Sequence[str | os.PathLike[str]]) -> RunResult:
    return run_capture([ctx.exe, *args], cwd=ctx.work_root, timeout=ctx.timeout)


def check_run(result: RunResult, label: str) -> RunResult:
    if not result.ok:
        raise BenchError(f"{label} 失败（{describe_run(result)}）")
    return result


def stream_read(ctx: BenchContext, archive: Path, index: int) -> StreamResult:
    """运行 newzip read，一边读取 stdout 一边计算 SHA-256，不缓存整块数据。"""

    command = [os.fspath(ctx.exe), "read", os.fspath(archive), str(index)]
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
    started = time.perf_counter()
    try:
        process = subprocess.Popen(
            command,
            cwd=os.fspath(ctx.work_root),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            creationflags=flags,
        )
    except OSError as exc:
        return StreamResult(
            time.perf_counter() - started,
            -1,
            0,
            "",
            launch_error=str(exc),
        )

    timed_out = threading.Event()

    def on_timeout() -> None:
        timed_out.set()
        try:
            process.kill()
        except OSError:
            pass

    timer = threading.Timer(ctx.timeout, on_timeout)
    timer.daemon = True
    timer.start()

    digest = hashlib.sha256()
    total = 0
    read_error: str | None = None
    try:
        if process.stdout is None:
            raise OSError("stdout 管道不可用")
        while True:
            chunk = process.stdout.read(MIB)
            if not chunk:
                break
            digest.update(chunk)
            total += len(chunk)
    except OSError as exc:
        read_error = str(exc)
    finally:
        timer.cancel()

    stderr = b""
    try:
        if process.stderr is not None:
            stderr = process.stderr.read()
        returncode = process.wait(timeout=60)
    except (OSError, subprocess.TimeoutExpired) as exc:
        if read_error is None:
            read_error = str(exc)
        try:
            process.kill()
        except OSError:
            pass
        try:
            returncode = process.wait(timeout=10)
        except (OSError, subprocess.TimeoutExpired):
            returncode = -1

    return StreamResult(
        time.perf_counter() - started,
        returncode,
        total,
        digest.hexdigest(),
        stderr,
        timed_out=timed_out.is_set(),
        read_error=read_error,
    )


def require_stream(
    result: StreamResult,
    label: str,
    expected_size: int,
    expected_sha256: str,
) -> StreamResult:
    if not result.ok:
        raise BenchError(f"{label} 失败（{describe_stream(result)}）")
    if result.bytes_read != expected_size:
        raise BenchError(
            f"{label} 读出 {result.bytes_read:,} 字节，预期 {expected_size:,} 字节"
        )
    if result.sha256 != expected_sha256:
        raise BenchError(
            f"{label} 的 SHA-256 为 {result.sha256}，预期 {expected_sha256}"
        )
    return result


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        while True:
            chunk = stream.read(4 * MIB)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def zero_sha256(size: int) -> str:
    digest = hashlib.sha256()
    full, remainder = divmod(size, len(ZERO_BLOCK))
    for _ in range(full):
        digest.update(ZERO_BLOCK)
    if remainder:
        digest.update(ZERO_BLOCK[:remainder])
    return digest.hexdigest()


def zip_info(name: str) -> zipfile.ZipInfo:
    info = zipfile.ZipInfo(name, date_time=ZIP_TIME)
    info.compress_type = zipfile.ZIP_DEFLATED
    info.create_system = 3
    info.external_attr = 0o100644 << 16
    # ZipFile.open(ZipInfo, "w") 使用 ZipInfo._compresslevel；显式固定为 1。
    info._compresslevel = 1
    return info


def build_large_archive(path: Path) -> tuple[float, int]:
    started = time.perf_counter()
    with zipfile.ZipFile(
        path,
        "w",
        compression=zipfile.ZIP_DEFLATED,
        compresslevel=1,
        allowZip64=True,
    ) as archive:
        archive.writestr(zip_info(STARTUP_NAME), STARTUP_DATA, compresslevel=1)
        for index in range(LARGE_FILE_COUNT):
            info = zip_info(large_block_name(index))
            with archive.open(info, "w", force_zip64=True) as stream:
                for _ in range(BLOCKS_PER_LARGE_FILE):
                    stream.write(ZERO_BLOCK)
        archive.writestr(
            zip_info(SECOND_GATE_NAME), SECOND_GATE_DATA, compresslevel=1
        )
    elapsed = time.perf_counter() - started

    with zipfile.ZipFile(path) as archive:
        infos = archive.infolist()
        require(
            len(infos) == LARGE_ENTRY_COUNT,
            f"大型夹具条目数为 {len(infos)}，预期 {LARGE_ENTRY_COUNT}",
        )
        require(
            [info.filename for info in infos] == list(LARGE_EXPECTED),
            "大型夹具的条目顺序或名称与预期不一致",
        )
        require(
            [info.file_size for info in infos] == list(LARGE_EXPECTED.values()),
            "大型夹具的条目未压缩长度与预期不一致",
        )
    zip64_entries = count_zip64_local_extras(path)
    require(
        zip64_entries == LARGE_FILE_COUNT,
        f"带 ZIP64 本地 extra 的条目为 {zip64_entries}，"
        f"预期 {LARGE_FILE_COUNT}",
    )
    return elapsed, zip64_entries


def build_many_archive(path: Path) -> float:
    started = time.perf_counter()
    with zipfile.ZipFile(
        path,
        "w",
        compression=zipfile.ZIP_DEFLATED,
        compresslevel=1,
        allowZip64=True,
    ) as archive:
        for index in range(MANY_COUNT):
            archive.writestr(
                zip_info(many_entry_name(index)),
                many_entry_data(index),
                compresslevel=1,
            )
    elapsed = time.perf_counter() - started

    with zipfile.ZipFile(path) as archive:
        require(
            len(archive.infolist()) == MANY_COUNT,
            f"十万项夹具条目数不是 {MANY_COUNT}",
        )
    return elapsed


def medium_sizes() -> list[int]:
    """固定种子生成 500 个不同长度，总和精确为 32 MiB。"""

    rng = random.Random(MEDIUM_SEED)
    weights = [rng.randint(1, 1000) for _ in range(MEDIUM_COUNT)]
    minimum = 1024
    available = MEDIUM_TOTAL - minimum * MEDIUM_COUNT
    total_weight = sum(weights)
    sizes = [minimum + available * weight // total_weight for weight in weights]
    remainder = MEDIUM_TOTAL - sum(sizes)
    for index in range(remainder):
        sizes[index % MEDIUM_COUNT] += 1
    require(
        len(sizes) == MEDIUM_COUNT and sum(sizes) == MEDIUM_TOTAL,
        "中等夹具的长度分配没有精确达到 32 MiB",
    )
    return sizes


def pseudo_random_bytes(seed: int, index: int, size: int) -> bytes:
    output = bytearray()
    prefix = f"newzip-v3-medium-{seed}-{index}-".encode("ascii")
    counter = 0
    while len(output) < size:
        output.extend(
            hashlib.sha256(prefix + counter.to_bytes(8, "little")).digest()
        )
        counter += 1
    del output[size:]
    return bytes(output)


def medium_data(index: int, size: int) -> bytes:
    if size <= 0:
        return b""
    mode = index % 5
    if mode == 0:
        return b"\x00" * size
    if mode == 2:
        return pseudo_random_bytes(MEDIUM_SEED, index, size)
    if mode == 1:
        pattern = b"NewZip 0.3.0 medium fixture; deflate level=1\n"
    elif mode == 3:
        pattern = bytes(range(256))
    else:
        pattern = b"\x00" * 4096 + b"\xff" * 4096
    repeats = (size + len(pattern) - 1) // len(pattern)
    return (pattern * repeats)[:size]


def build_medium_archive(
    path: Path,
) -> tuple[float, dict[str, int], dict[str, str]]:
    sizes = medium_sizes()
    entries: list[tuple[str, bytes]] = []
    expected_sizes: dict[str, int] = {}
    expected_hashes: dict[str, str] = {}
    for index, size in enumerate(sizes):
        name = medium_entry_name(index)
        data = medium_data(index, size)
        require(len(data) == size, f"中等夹具 {name} 生成长度不符")
        entries.append((name, data))
        expected_sizes[name] = size
        expected_hashes[name] = sha256_bytes(data)

    require(
        sum(expected_sizes.values()) == MEDIUM_TOTAL,
        "中等夹具未压缩总量不是 32 MiB",
    )

    started = time.perf_counter()
    with zipfile.ZipFile(
        path,
        "w",
        compression=zipfile.ZIP_DEFLATED,
        compresslevel=1,
        allowZip64=True,
    ) as archive:
        for name, data in entries:
            archive.writestr(zip_info(name), data, compresslevel=1)
    elapsed = time.perf_counter() - started

    with zipfile.ZipFile(path) as archive:
        infos = archive.infolist()
        require(len(infos) == MEDIUM_COUNT, "中等夹具条目数不是 500")
        require(
            [info.filename for info in infos] == list(expected_sizes),
            "中等夹具条目顺序或名称与预期不一致",
        )
        require(
            [info.file_size for info in infos] == list(expected_sizes.values()),
            "中等夹具条目长度与预期不一致",
        )
    return elapsed, expected_sizes, expected_hashes


def parse_list_output(data: bytes) -> list[tuple[int, str]]:
    rows: list[tuple[int, str]] = []
    for line in decode_output(data).splitlines():
        if line == "":
            raise BenchError("newzip list 输出包含空行")
        size_text, separator, name = line.partition("\t")
        if not separator:
            raise BenchError("newzip list 输出缺少制表符")
        if not size_text.isascii() or not size_text.isdigit():
            raise BenchError("newzip list 的大小不是十进制整数")
        if not name:
            raise BenchError("newzip list 的条目名为空")
        rows.append((int(size_text), name))
    return rows


def has_zip64_eocd(path: Path) -> bool:
    size = path.stat().st_size
    if size <= 0:
        return False
    with path.open("rb") as stream:
        stream.seek(max(0, size - (65535 + 22 + 20)))
        tail = stream.read()
    return b"PK\x06\x06" in tail


def count_zip64_local_extras(path: Path) -> int:
    """统计本地文件头中带 ZIP64 extra（ID 0x0001）的条目数。"""

    with zipfile.ZipFile(path) as archive:
        infos = archive.infolist()
    count = 0
    with path.open("rb") as stream:
        for info in infos:
            stream.seek(info.header_offset)
            header = stream.read(30)
            require(
                len(header) == 30,
                f"无法读取 {info.filename} 的本地文件头",
            )
            fields = struct.unpack("<IHHHHHIIIHH", header)
            require(
                fields[0] == 0x04034B50,
                f"{info.filename} 的本地文件头签名不正确",
            )
            # 30 字节定长头之后紧跟文件名（fields[9] 字节），extra 在文件名之后；
            # 不先跳过文件名就会把名称字节当成 extra 起点，导致子字段越界。
            name_length = fields[9]
            skipped = stream.read(name_length)
            require(
                len(skipped) == name_length,
                f"{info.filename} 的本地文件名字段不完整",
            )
            extra_length = fields[10]
            extra = stream.read(extra_length)
            require(
                len(extra) == extra_length,
                f"{info.filename} 的本地 extra 字段不完整",
            )
            offset = 0
            found = False
            while offset + 4 <= len(extra):
                header_id, field_size = struct.unpack_from("<HH", extra, offset)
                offset += 4
                require(
                    offset + field_size <= len(extra),
                    f"{info.filename} 的本地 extra 子字段越界",
                )
                if header_id == 0x0001:
                    found = True
                offset += field_size
            if found:
                count += 1
    return count


def parent_dirs(names: Sequence[str]) -> set[str]:
    result: set[str] = set()
    for name in names:
        parts = PurePosixPath(name).parts
        for length in range(1, len(parts)):
            result.add("/".join(parts[:length]))
    return result


def scan_tree(root: Path) -> tuple[dict[str, Path], set[str]]:
    files: dict[str, Path] = {}
    directories: set[str] = set()
    for current_text, dirnames, filenames in os.walk(
        os.fspath(root), followlinks=False
    ):
        current = Path(current_text)
        for dirname in dirnames:
            path = current / dirname
            if path.is_symlink():
                raise BenchError(f"解压结果含符号链接目录：{path.name}")
            directories.add(path.relative_to(root).as_posix())
        for filename in filenames:
            path = current / filename
            if path.is_symlink():
                raise BenchError(f"解压结果含符号链接文件：{filename}")
            relative = path.relative_to(root).as_posix()
            if relative in files:
                raise BenchError(f"解压结果含重复路径：{relative}")
            files[relative] = path
    return files, directories


def verify_tree(
    root: Path,
    expected_sizes: dict[str, int],
    expected_hashes: dict[str, str] | None = None,
) -> tuple[int, int]:
    if root.is_symlink():
        raise BenchError(f"解压目标本身是符号链接：{root}")
    require(root.is_dir(), f"解压目标不存在：{root}")

    actual_files, actual_dirs = scan_tree(root)
    expected_dirs = parent_dirs(list(expected_sizes))
    if set(actual_files) != set(expected_sizes):
        missing = sorted(set(expected_sizes) - set(actual_files))
        extra = sorted(set(actual_files) - set(expected_sizes))
        parts = []
        if missing:
            parts.append(f"缺少 {missing[:3]}")
        if extra:
            parts.append(f"多出 {extra[:3]}")
        raise BenchError("解压文件集合不一致：" + "；".join(parts))
    if actual_dirs != expected_dirs:
        missing = sorted(expected_dirs - actual_dirs)
        extra = sorted(actual_dirs - expected_dirs)
        parts = []
        if missing:
            parts.append(f"缺少目录 {missing[:3]}")
        if extra:
            parts.append(f"多出目录 {extra[:3]}")
        raise BenchError("解压目录集合不一致：" + "；".join(parts))

    total = 0
    for name, expected_size in expected_sizes.items():
        path = actual_files[name]
        actual_size = path.stat().st_size
        if actual_size != expected_size:
            raise BenchError(
                f"解压文件长度不符：{name} 实际 {actual_size:,}，"
                f"预期 {expected_size:,}"
            )
        total += actual_size
        if expected_hashes is not None:
            actual_hash = sha256_file(path)
            if actual_hash != expected_hashes[name]:
                raise BenchError(f"解压文件 SHA-256 不一致：{name}")
    return len(actual_files), total


def add_table(report: Report, headers: Sequence[str], rows: Sequence[Sequence[str]]) -> None:
    report.add("| " + " | ".join(md_cell(item) for item in headers) + " |")
    report.add("| " + " | ".join("---" for _ in headers) + " |")
    for row in rows:
        report.add("| " + " | ".join(md_cell(item) for item in row) + " |")
    report.add("")


def md_cell(value: object) -> str:
    return str(value).replace("|", "\\|").replace("\r", " ").replace("\n", " ")


def one_line(value: object, limit: int = 500) -> str:
    text = " ".join(str(value).split())
    if len(text) > limit:
        return text[:limit] + "…"
    return text


def human_bytes(value: int) -> str:
    if value >= GIB:
        return f"{value:,} 字节（{value / GIB:.3f} GiB）"
    if value >= MIB:
        return f"{value:,} 字节（{value / MIB:.2f} MiB）"
    if value >= 1024:
        return f"{value:,} 字节（{value / 1024:.1f} KiB）"
    return f"{value:,} 字节"


def seconds_text(value: float) -> str:
    return f"{value:.3f}"


def throughput_text(size: int, seconds: float) -> str:
    if seconds <= 0:
        return "—"
    return f"{size / seconds / MIB:,.1f}"


def short_hash(value: str) -> str:
    return f"{value[:16]}…"


def resolve_executable(value: str) -> Path:
    supplied = Path(value).expanduser()
    candidates = (
        [supplied]
        if supplied.is_absolute()
        else [Path.cwd() / supplied, REPO_ROOT / supplied]
    )
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    raise BenchError(
        f"找不到 NewZip 可执行文件：{value}。请先构建，或把 --exe 指向 newzip.exe。"
    )


def resolve_work_root(value: str) -> Path:
    path = Path(value).expanduser()
    if not path.is_absolute():
        path = Path.cwd() / path
    return path.resolve()


def resolve_output(value: str) -> Path:
    path = Path(value).expanduser()
    if not path.is_absolute():
        path = Path.cwd() / path
    return path.resolve()


def scenario_large(ctx: BenchContext) -> None:
    report = ctx.report
    report.add("## 1. 大型 ZIP64 压缩包（17 GiB 未压缩）", "")
    report.add(
        "构造：`zipfile` 以 `allowZip64=True` 写入；17 个 1 GiB 条目使用 "
        "`force_zip64=True` 写 ZIP64 本地头；1 MiB 零块复用 1024 次组成一个 "
        "1 GiB 条目。第一条是小启动数据，最后一条是第二关小数据。",
        "",
    )

    log("场景 1/3：生成 17 GiB（未压缩）ZIP64 夹具")
    with temp_stage(ctx.work_root, "large") as stage:
        archive = stage / "newzip-v3-large-17gib.zip"
        build_seconds, zip64_entries = build_large_archive(archive)
        archive_size = archive.stat().st_size
        archive_digest = sha256_file(archive)
        log(
            f"场景 1/3：夹具完成，归档 {archive_size / MIB:,.1f} MiB，"
            "开始 list/read/test"
        )

        add_table(
            report,
            ("项目", "值"),
            (
                ("ZIP 写入", "zipfile；allowZip64=True；force_zip64=True"),
                ("压缩方法", "Deflate level=1"),
                (
                    "条目",
                    f"{LARGE_ENTRY_COUNT}（启动小数据 1 + 1 GiB 零块 "
                    f"{LARGE_FILE_COUNT} + 第二关小数据 1）",
                ),
                ("零块总量", human_bytes(LARGE_TOTAL_ZERO_BYTES)),
                ("未压缩总量", human_bytes(LARGE_EXPECTED_TOTAL)),
                ("归档大小", human_bytes(archive_size)),
                ("归档 SHA-256", f"`{archive_digest}`"),
                (
                    "ZIP64 条目",
                    f"{zip64_entries}/{LARGE_FILE_COUNT} 个零块条目"
                    "（本地 extra ID 0x0001）",
                ),
                ("夹具生成耗时", f"{seconds_text(build_seconds)} 秒（不计入指标）"),
                ("固定 ZIP 时间戳", "1980-01-01 00:00:00"),
            ),
        )
        report.add(
            "说明：17 GiB 是未压缩总量，零块压缩后归档远小于 4 GiB；"
            "ZIP64 体现在 17 个 1 GiB 条目的本地 extra（ID 0x0001），"
            "而不是 ZIP64 EOCD。",
            "",
        )

        list_run = check_run(
            run_newzip(ctx, ["list", archive]), "newzip list（大型包）"
        )
        entries = parse_list_output(list_run.stdout)
        expected_items = list(LARGE_EXPECTED.items())
        require(
            len(entries) == LARGE_ENTRY_COUNT,
            f"newzip list 返回 {len(entries)} 项，预期 {LARGE_ENTRY_COUNT} 项",
        )
        require(
            [name for _size, name in entries] == [name for name, _size in expected_items],
            "newzip list 的条目顺序或名称与预期不一致",
        )
        require(
            [size for size, _name in entries] == [size for _name, size in expected_items],
            "newzip list 的条目长度与预期不一致",
        )
        report.add(
            f"- `newzip list`：{len(entries)} 项，全部名称和未压缩长度一致，"
            f"耗时 {seconds_text(list_run.seconds)} 秒。"
        )

        boundary_rows: list[tuple[str, str, str, str]] = []
        for index, name, expected in (
            (0, STARTUP_NAME, STARTUP_DATA),
            (LARGE_ENTRY_COUNT - 1, SECOND_GATE_NAME, SECOND_GATE_DATA),
        ):
            result = check_run(
                run_newzip(ctx, ["read", archive, str(index)]),
                f"newzip read 边界条目（索引 {index}）",
            )
            require(
                result.stdout == expected,
                f"边界条目 {name} 的 read 输出与夹具不一致",
            )
            boundary_rows.append(
                (
                    f"索引 {index}",
                    name,
                    str(len(expected)),
                    seconds_text(result.seconds),
                )
            )
        add_table(
            report,
            ("边界读取", "条目", "字节", "秒"),
            boundary_rows,
        )
        report.add(
            "小启动数据与第二关小数据均逐字节一致；它们分别位于第一条和最后一条，"
            "用于覆盖归档开头与 ZIP64 偏移较大的末尾。",
            "",
        )

        expected_zero_digest = zero_sha256(GIB)
        read_results: list[StreamResult] = []
        for trial in (1, 2):
            log(f"场景 1/3：newzip read 1 GiB 零块，第 {trial}/2 次")
            result = stream_read(ctx, archive, 1)
            require_stream(
                result,
                f"newzip read 1 GiB 零块第 {trial} 次",
                GIB,
                expected_zero_digest,
            )
            read_results.append(result)

        require(
            read_results[0].sha256 == read_results[1].sha256
            and read_results[0].bytes_read == read_results[1].bytes_read,
            "两次 newzip read 的输出字节不一致",
        )
        add_table(
            report,
            ("读取对象", "运行", "秒", "MiB/s", "读出字节", "SHA-256"),
            tuple(
                (
                    "1 GiB 零块（索引 1）",
                    f"第 {trial} 次",
                    seconds_text(result.seconds),
                    throughput_text(result.bytes_read, result.seconds),
                    f"{result.bytes_read:,}",
                    f"`{short_hash(result.sha256)}`",
                )
                for trial, result in enumerate(read_results, start=1)
            ),
        )
        report.add(
            f"- 两次 read 的完整 SHA-256 均为 `{expected_zero_digest}`，"
            "且字节数相同；因此断言两次输出一致。",
            "- **读取口径**：`read` 只解压并输出一个条目，不写目标目录；"
            "这里的 MiB/s 是单条目流式读取吞吐，不能当作整包解压吞吐。",
            "",
        )

        log("场景 1/3：newzip test 全包校验")
        test_run = check_run(
            run_newzip(ctx, ["test", archive]), "newzip test（大型包）"
        )
        report.add(
            f"- `newzip test`：{seconds_text(test_run.seconds)} 秒，"
            f"{throughput_text(LARGE_EXPECTED_TOTAL, test_run.seconds)} MiB/s"
            "（按全部未压缩数据计），退出码 0。",
            "- **测试口径**：`test` 真实解压并遍历全部 17 GiB 零块和两个小条目，"
            "逐项核对 CRC 与声明长度；它不是 Windows 游戏兼容性测试，"
            "也未启用 `game` 特性或 ProjFS 虚拟文件系统。",
            "",
        )

        free = shutil.disk_usage(ctx.work_root).free
        report.add(
            f"- 完整解压前 `--dir` 所在卷可用空间：{human_bytes(free)}；"
            f"门槛为 40 GiB。"
        )
        if free < MIN_FREE_FOR_EXTRACT:
            report.add(
                "> 可用空间低于 40 GiB，按测试约定跳过 17 GiB 完整解压；"
                "该跳过不是失败，也不计入读取或解压指标。",
                "",
            )
            return

        log("场景 1/3：完整解压 17 GiB 到独立临时目录")
        with temp_stage(ctx.work_root, "large-extract") as extraction:
            destination = extraction / "out"
            extract_run = check_run(
                run_newzip(
                    ctx,
                    ["extract", archive, destination, "--jobs", "4"],
                ),
                "newzip extract（大型包）",
            )
            file_count, total = verify_tree(destination, LARGE_EXPECTED)
            require(
                file_count == LARGE_ENTRY_COUNT,
                f"完整解压得到 {file_count} 个文件，预期 {LARGE_ENTRY_COUNT}",
            )
            require(
                total == LARGE_EXPECTED_TOTAL,
                f"完整解压总长度 {total:,}，预期 {LARGE_EXPECTED_TOTAL:,}",
            )
            add_table(
                report,
                ("整包解压", "值"),
                (
                    ("耗时", f"{seconds_text(extract_run.seconds)} 秒"),
                    (
                        "吞吐",
                        f"{throughput_text(total, extract_run.seconds)} MiB/s"
                        "（按全部未压缩数据计）",
                    ),
                    ("目标", "`--dir` 下新建的独立 TemporaryDirectory"),
                    ("并行参数", "`--jobs 4`"),
                    ("文件数", f"{file_count}（期望 {LARGE_ENTRY_COUNT}）"),
                    ("总长度", human_bytes(total)),
                    ("名称核对", "逐项相对路径完全一致"),
                    ("长度核对", "19 个文件均用实际 stat 长度与期望值比较"),
                ),
            )
            report.add(
                "- **整包解压口径**：`extract` 将全部条目写入新目录，"
                "与只读取单条目的 `read` 分开计时；本项确认所有文件名和实际长度，"
                "但不额外读取 17 GiB 做哈希（哈希只用于小条目和中等包）。",
                "",
            )


def scenario_many(ctx: BenchContext) -> None:
    report = ctx.report
    report.add("## 2. 100010 项小文件 ZIP（只做 list 计数、test、read 末尾）", "")
    report.add(
        "为避免在磁盘上创建十万个小文件，夹具直接由 `zipfile` 写入一个 ZIP；"
        "本场景不解压整包，也不创建十万个目标文件。",
        "",
    )

    log("场景 2/3：生成 100010 项小文件 ZIP")
    with temp_stage(ctx.work_root, "many") as stage:
        archive = stage / "newzip-v3-many-100010.zip"
        build_seconds = build_many_archive(archive)
        archive_size = archive.stat().st_size
        archive_digest = sha256_file(archive)
        log(
            f"场景 2/3：夹具完成，归档 {archive_size / MIB:,.2f} MiB，开始 list/test/read"
        )

        add_table(
            report,
            ("项目", "值"),
            (
                ("条目数", f"{MANY_COUNT:,}"),
                ("未压缩内容", "每条一段固定格式文本，索引唯一"),
                ("压缩方法", "Deflate level=1"),
                ("归档大小", human_bytes(archive_size)),
                ("归档 SHA-256", f"`{archive_digest}`"),
                (
                    "ZIP64 EOCD",
                    "存在（条目数超过 65535）"
                    if has_zip64_eocd(archive)
                    else "未检测到（不影响本场景断言）",
                ),
                ("夹具生成耗时", f"{seconds_text(build_seconds)} 秒（不计入指标）"),
            ),
        )

        list_run = check_run(
            run_newzip(ctx, ["list", archive]), "newzip list（100010 项）"
        )
        entries = parse_list_output(list_run.stdout)
        require(
            len(entries) == MANY_COUNT,
            f"newzip list 返回 {len(entries):,} 项，预期 {MANY_COUNT:,} 项",
        )
        require(
            entries[0] == (len(many_entry_data(0)), many_entry_name(0)),
            "100010 项 ZIP 的第一项名称或长度不符",
        )
        require(
            entries[-1] == (len(MANY_LAST_DATA), MANY_LAST_NAME),
            "100010 项 ZIP 的最后一项名称或长度不符",
        )
        report.add(
            f"- `newzip list`：计数 {len(entries):,}，首项 `{entries[0][1]}`，"
            f"末项 `{entries[-1][1]}`，耗时 {seconds_text(list_run.seconds)} 秒。",
            "- `list` 只读中央目录，不读取全部条目数据。",
            "",
        )

        test_run = check_run(
            run_newzip(ctx, ["test", archive]), "newzip test（100010 项）"
        )
        report.add(
            f"- `newzip test`：{seconds_text(test_run.seconds)} 秒，"
            f"退出码 0；真实遍历全部 {MANY_COUNT:,} 项并核对 CRC。",
            "",
        )

        read_run = check_run(
            run_newzip(ctx, ["read", archive, str(MANY_LAST_INDEX)]),
            "newzip read 末尾条目（100010 项）",
        )
        require(
            read_run.stdout == MANY_LAST_DATA,
            "newzip read 末尾条目的输出与夹具不一致",
        )
        add_table(
            report,
            ("操作", "结果", "秒"),
            (
                ("list", f"{len(entries):,} 行", seconds_text(list_run.seconds)),
                (
                    "test",
                    f"{MANY_COUNT:,} 项 CRC 校验通过",
                    seconds_text(test_run.seconds),
                ),
                (
                    f"read 末尾（索引 {MANY_LAST_INDEX}）",
                    f"{len(MANY_LAST_DATA)} 字节，内容一致",
                    seconds_text(read_run.seconds),
                ),
            ),
        )
        report.add(
            "- 本场景未做整包解压，避免创建十万个磁盘小文件；"
            "`read` 使用最后一个索引验证末项可读。",
            "",
        )


def scenario_medium(ctx: BenchContext) -> None:
    report = ctx.report
    report.add(
        "## 3. 同一中等 ZIP 对比：500 文件 / 32 MiB，NewZip 与同目录 7z.exe",
        "",
    )

    seven = ctx.exe.parent / "7z.exe"
    require(
        seven.is_file(),
        f"同目录缺少 7z.exe：{seven}。本场景要求 NewZip 与同目录 7z.exe 对比。",
    )

    log("场景 3/3：生成 500 文件 / 32 MiB 可重复混合夹具")
    with temp_stage(ctx.work_root, "medium-fixture") as stage:
        archive = stage / "newzip-v3-medium-32mib.zip"
        build_seconds, expected_sizes, expected_hashes = build_medium_archive(
            archive
        )
        archive_size = archive.stat().st_size
        archive_digest = sha256_file(archive)
        log("场景 3/3：开始 NewZip / 7z.exe 各 3 轮独立解压")

        add_table(
            report,
            ("项目", "值"),
            (
                ("文件数", f"{MEDIUM_COUNT}"),
                ("目录数", f"{MEDIUM_DIRS}（`medium/d00` … `medium/d19`）"),
                ("未压缩总量", human_bytes(MEDIUM_TOTAL)),
                ("混合内容", "零块、重复文本、SHA-256 伪随机、字节序列、0x00/0xFF 块"),
                ("固定种子", f"`{MEDIUM_SEED}`"),
                ("压缩方法", "Deflate level=1"),
                ("归档大小", human_bytes(archive_size)),
                ("归档 SHA-256", f"`{archive_digest}`"),
                ("夹具生成耗时", f"{seconds_text(build_seconds)} 秒（不计入指标）"),
                ("7z.exe", f"`{seven}`"),
            ),
        )

        newzip_times: list[float] = []
        seven_times: list[float] = []
        round_rows: list[tuple[str, str, str, str, str, str]] = []

        for round_index in (1, 2, 3):
            log(f"场景 3/3：第 {round_index}/3 轮 NewZip 解压")
            with temp_stage(ctx.work_root, f"medium-newzip-r{round_index}") as temp:
                destination = temp / "out"
                result = check_run(
                    run_newzip(
                        ctx,
                        ["extract", archive, destination, "--jobs", "4"],
                    ),
                    f"NewZip 中等包第 {round_index} 轮解压",
                )
                count, total = verify_tree(
                    destination, expected_sizes, expected_hashes
                )
                require(
                    count == MEDIUM_COUNT and total == MEDIUM_TOTAL,
                    f"NewZip 第 {round_index} 轮解压结果数量或总长度不符",
                )
                newzip_times.append(result.seconds)

            log(f"场景 3/3：第 {round_index}/3 轮 7z.exe 解压")
            with temp_stage(ctx.work_root, f"medium-7z-r{round_index}") as temp:
                destination = temp / "out"
                destination.mkdir()
                result = check_run(
                    run_capture(
                        [
                            seven,
                            "x",
                            "-bd",
                            "-y",
                            f"-o{destination}",
                            archive,
                        ],
                        cwd=temp,
                        timeout=ctx.timeout,
                    ),
                    f"7z.exe 中等包第 {round_index} 轮解压",
                )
                count, total = verify_tree(
                    destination, expected_sizes, expected_hashes
                )
                require(
                    count == MEDIUM_COUNT and total == MEDIUM_TOTAL,
                    f"7z.exe 第 {round_index} 轮解压结果数量或总长度不符",
                )
                seven_times.append(result.seconds)

            round_rows.append(
                (
                    str(round_index),
                    seconds_text(newzip_times[-1]),
                    throughput_text(MEDIUM_TOTAL, newzip_times[-1]),
                    seconds_text(seven_times[-1]),
                    throughput_text(MEDIUM_TOTAL, seven_times[-1]),
                    "500 个文件路径、长度、SHA-256 一致",
                )
            )

        require(
            len(newzip_times) == 3 and len(seven_times) == 3,
            "中等包对比没有完成 3 轮",
        )
        add_table(
            report,
            (
                "轮次",
                "NewZip 秒",
                "NewZip MiB/s",
                "7z 秒",
                "7z MiB/s",
                "每轮核对",
            ),
            round_rows,
        )

        newzip_median = statistics.median(newzip_times)
        seven_median = statistics.median(seven_times)
        add_table(
            report,
            ("工具", "3 次耗时（秒）", "中位数（秒）", "中位数吞吐（MiB/s）"),
            (
                (
                    "NewZip（--jobs 4）",
                    " / ".join(seconds_text(value) for value in newzip_times),
                    seconds_text(newzip_median),
                    throughput_text(MEDIUM_TOTAL, newzip_median),
                ),
                (
                    "7z.exe",
                    " / ".join(seconds_text(value) for value in seven_times),
                    seconds_text(seven_median),
                    throughput_text(MEDIUM_TOTAL, seven_median),
                ),
            ),
        )
        report.add(
            f"- 每轮 NewZip 与 7z.exe 都解压到各自独立的 TemporaryDirectory；"
            f"6 次解压均逐文件核对相对路径、实际长度和 SHA-256，全部一致。",
            f"- 中位数比值（NewZip / 7z.exe）："
            f"{newzip_median / seven_median:.3f}；仅作同机参考。",
            "- 7z.exe 在这里只是独立解压对照工具，不表示 NewZip 依赖它。",
            "",
        )


def build_header(
    args: argparse.Namespace,
    ctx: BenchContext | None,
    started: datetime,
    ended: datetime,
    errors: Sequence[tuple[str, str, str]],
) -> list[str]:
    status = "失败" if errors else "通过"
    exit_code = 1 if errors else 0
    exe_text = str(ctx.exe) if ctx is not None else str(args.exe)
    work_text = str(ctx.work_root) if ctx is not None else str(args.dir)
    out_text = str(ctx.out_path) if ctx is not None else str(args.out)
    version = ctx.version_text if ctx is not None else "未获取"
    free_text = (
        human_bytes(ctx.initial_free) if ctx is not None else "未获取"
    )
    command_line = subprocess.list2cmdline([sys.executable, *sys.argv])

    return [
        "# NewZip 0.3.0 Windows 大型压缩包性能实测",
        "",
        f"- 开始时间：{started.isoformat(timespec='seconds')}",
        f"- 结束时间：{ended.isoformat(timespec='seconds')}",
        f"- 最终状态：**{status}**（脚本退出码 {exit_code}）",
        f"- NewZip 版本：`{version}`",
        f"- 可执行文件：`{exe_text}`",
        f"- 工作目录：`{work_text}`（所有夹具/解压目录均在此新建）",
        f"- 报告路径：`{out_text}`",
        f"- 操作系统：`{platform.platform()}`",
        f"- Python：`{platform.python_version()}`；逻辑 CPU：{os.cpu_count()}",
        f"- 单条命令超时：{args.timeout} 秒",
        f"- 初始可用空间：{free_text}",
        "",
        "```powershell",
        command_line,
        "```",
        "",
        "## 指标口径",
        "",
        "- **单项读取（read）**：只解压指定的一个条目并写入 stdout；"
        "本报告对 1 GiB 零块连续读取两次，用完整 SHA-256 和字节数断言两次输出一致。",
        "- **整包校验（test）**：解压并遍历整包全部条目，核对 CRC 与声明长度，"
        "不写目标目录。",
        "- **整包解压（extract）**：把全部条目写入新目录；受磁盘写入影响，"
        "与单项 `read` 的吞吐不可直接等同。",
        "",
        "> `test` 是真实的整包数据校验，不是 Windows 游戏兼容性测试，"
        "也不使用 `game` 特性、ProjFS 或任何虚拟文件系统兼容层。",
        ">",
        "> 脚本只在 `--dir` 下创建本次运行的独立 TemporaryDirectory，"
        "不读取其中已有的其他文件；退出时自动清理。任何命令非 0 退出、"
        "条目数量/长度/哈希不符都会记为失败，脚本最终返回 1。",
        "",
    ]


def conclusion_lines(errors: Sequence[tuple[str, str, str]]) -> list[str]:
    lines = ["## 结论与限制", ""]
    if errors:
        lines.append(
            f"- 本次有 {len(errors)} 个失败项，不能视为全部通过；详见失败明细。"
        )
    else:
        lines.append("- 所有已执行断言通过。")
    lines.extend(
        [
            "- 计时为单机墙钟时间，包含进程启动；未做多次预热或统计显著性分析，"
            "不构成性能承诺。",
            "- `read`（单条目流式输出）与 `extract`（整包写盘）分开报告；"
            "`test` 的吞吐按整包未压缩数据计算。",
            "- 若 17 GiB 完整解压因可用空间不足 40 GiB 而跳过，报告会明确标注，"
            "不会把跳过写成通过。",
            "- 7z.exe 仅用于同一中等 ZIP 的独立解压对照；不据此推断压缩算法优劣。",
            "- 固定种子、固定长度和固定 ZIP 时间戳保证夹具可重复生成；"
            "Deflate 的字节级输出可能随 zlib 版本略有差异。",
            "",
        ]
    )
    return lines


def failure_lines(errors: Sequence[tuple[str, str, str]]) -> list[str]:
    if not errors:
        return []
    lines = ["## 失败明细", ""]
    for index, (label, _message, detail) in enumerate(errors, start=1):
        lines.extend([f"### {index}. {label}", "", "```text"])
        text = detail.strip() or _message
        if len(text) > 8000:
            text = text[:8000] + "\n...（已截断）"
        lines.extend([text, "```", ""])
    return lines


def compose_report(
    args: argparse.Namespace,
    ctx: BenchContext | None,
    started: datetime,
    ended: datetime,
    errors: Sequence[tuple[str, str, str]],
    report: Report,
) -> str:
    lines = build_header(args, ctx, started, ended, errors)
    lines.extend(report.lines)
    lines.extend(conclusion_lines(errors))
    lines.extend(failure_lines(errors))
    return "\n".join(lines).rstrip() + "\n"


def write_report(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".tmp")
    try:
        with temporary.open("w", encoding="utf-8", newline="\n") as stream:
            stream.write(text)
        os.replace(temporary, path)
    except BaseException:
        try:
            temporary.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def parse_arguments(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "NewZip 0.3.0 Windows 大型压缩包实测；"
            "夹具与解压目录均使用 --dir 下独立 TemporaryDirectory。"
        )
    )
    parser.add_argument(
        "--exe",
        default="target/release/newzip.exe",
        help="newzip.exe 路径（默认 target/release/newzip.exe）",
    )
    parser.add_argument(
        "--dir",
        default=".work/v3",
        help="临时夹具根目录（默认 .work/v3）",
    )
    parser.add_argument(
        "--out",
        default="verification/performance-0.3.0.md",
        help="Markdown 报告路径（默认 verification/performance-0.3.0.md）",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=7200,
        help="单条命令超时秒数（默认 7200）",
    )
    arguments = parser.parse_args(list(argv))
    if arguments.timeout < 60:
        parser.error("--timeout 至少为 60 秒")
    return arguments


def main(argv: Sequence[str] | None = None) -> int:
    if argv is None:
        argv = sys.argv[1:]
    args = parse_arguments(argv)
    configure_utf8()

    report = Report()
    errors: list[tuple[str, str, str]] = []
    started = datetime.now().astimezone()
    ctx: BenchContext | None = None
    out_path: Path | None = None

    try:
        out_path = resolve_output(args.out)
        work_root = resolve_work_root(args.dir)
        work_root.mkdir(parents=True, exist_ok=True)
        require(work_root.is_dir(), f"--dir 不是目录：{work_root}")
        exe = resolve_executable(args.exe)

        version_run = check_run(
            run_capture([exe, "--version"], cwd=work_root, timeout=60),
            "newzip --version",
        )
        version_text = decode_output(version_run.stdout).strip()
        if not version_text:
            version_text = decode_output(version_run.stderr).strip()
        require(
            "0.3.0" in version_text,
            f"可执行文件版本不是 0.3.0：{version_text or '无输出'}",
        )

        ctx = BenchContext(
            exe=exe,
            work_root=work_root,
            out_path=out_path,
            timeout=args.timeout,
            version_text=version_text,
            initial_free=shutil.disk_usage(work_root).free,
            started=started,
            report=report,
        )
        log(f"NewZip：{exe}（{version_text}）")
        log(f"临时根目录：{work_root}")

        scenarios: tuple[tuple[str, Callable[[BenchContext], None]], ...] = (
            ("大型 ZIP64（17 GiB）", scenario_large),
            ("100010 项小文件 ZIP", scenario_many),
            ("500 文件 / 32 MiB 对比 7z.exe", scenario_medium),
        )
        for label, scenario in scenarios:
            log(f"开始：{label}")
            try:
                scenario(ctx)
            except Exception as exc:
                detail = traceback.format_exc()
                errors.append((label, str(exc), detail))
                report.add(
                    "",
                    f"> **本节失败（{label}）**：{one_line(str(exc), 500)}",
                    "",
                )
                log(f"失败：{label}：{one_line(str(exc), 300)}")
            else:
                log(f"完成：{label}")
    except Exception as exc:
        detail = traceback.format_exc()
        errors.append(("初始化", str(exc), detail))
        log(f"初始化失败：{one_line(str(exc), 300)}")

    ended = datetime.now().astimezone()
    if out_path is None:
        try:
            out_path = resolve_output(args.out)
        except Exception:
            out_path = Path(args.out)

    text = compose_report(args, ctx, started, ended, errors, report)
    try:
        write_report(out_path, text)
    except Exception as exc:
        print(f"[bench-v3] 写入报告失败：{exc}", file=sys.stderr)
        return 1

    print(f"[bench-v3] 报告已写入：{out_path}", flush=True)
    if errors:
        print(
            f"[bench-v3] 失败 {len(errors)} 项；退出码 1",
            file=sys.stderr,
            flush=True,
        )
        return 1
    print("[bench-v3] 全部断言通过；退出码 0", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
