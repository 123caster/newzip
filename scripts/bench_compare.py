#!/usr/bin/env python3
# -*- coding: utf-8 -*-
r"""NewZip / 7-Zip / Bandizip 的统一 ZIP 创建与完整解压基准。

仅使用 Python 3.11+ 标准库。所有夹具、归档和解压输出都位于 --work-root 下
本次运行独占的 TemporaryDirectory；脚本不会清理用户指定的任意目录。不会运行
归档内的 EXE。

Bandizip 命令行契约由本机 Bandizip 6.29 的 ``bc64.exe`` 实测确定，脚本按此固定
参数，参数顺序本身属于被测契约，改动时必须同步 tests/test_bench_compare.py：

* 创建必须递归：``a -fmt:zip -r -y <archive> *``。缺少 ``-r`` 时只归档 ``*``
  命中的当层条目，子目录内容被静默漏掉，随后 verify_archive 会判定失败。
* 解压必须把全部开关放在归档之前：``x -o:<dest> -y <archive>``。写成
  ``x <archive> -o:<dest> -y`` 时 Bandizip 会忽略目标目录、错误解到当前目录。
* 解压子进程使用本次运行临时根下独占的 cwd，归档与输出一律传绝对路径，使不同
  版本的副作用只落在临时数据里，不污染工作区；该 cwd 必须保持为空，否则判定
  完整性失败。
"""

from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import hashlib
import json
import os
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import zipfile
import zlib
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Sequence

REPO_ROOT = Path(__file__).resolve().parent.parent
TARGET_SPEEDUP = 3.0
MIB = 1024 * 1024
# Bandizip 6.29 的控制台程序名为 bc64.exe（旧版为 bz.exe）；显式 --bandizip 优先。
BANDIZIP_NAMES = ("bz.exe", "bc64.exe", "bz", "bc")


class BenchmarkError(RuntimeError):
    """基准命令或完整性检查失败。"""


def resolve_path(value: str | os.PathLike[str]) -> Path:
    path = Path(value).expanduser()
    if not path.is_absolute():
        path = REPO_ROOT / path
    return path.resolve(strict=False)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(MIB), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _tree_digest(directories: Sequence[str], files: dict[str, dict[str, Any]]) -> str:
    digest = hashlib.sha256()
    for name in sorted(directories):
        digest.update(b"D\0" + name.encode("utf-8") + b"\n")
    for name in sorted(files):
        item = files[name]
        line = f"F\0{name}\0{item['size']}\0{item['sha256']}\n"
        digest.update(line.encode("utf-8"))
    return digest.hexdigest()


def generate_input(
    root: Path,
    *,
    files: int,
    directories: int,
    max_depth: int,
    max_file_bytes: int,
    seed: int,
) -> dict[str, Any]:
    """生成混合文本/随机字节夹具，并返回可重复的树清单。"""
    rng = random.Random(seed)
    root.mkdir(parents=True, exist_ok=False)
    directory_paths: list[str] = []
    expected_directories: set[str] = set()
    for index in range(directories):
        depth = (index % max_depth) + 1
        parts = [f"d{index:04d}"]
        for level in range(2, depth + 1):
            parts.append(f"d{(index * 17 + level) % 10000:04d}")
        relative = "/".join(parts)
        directory_paths.append(relative)
        for length in range(1, len(parts) + 1):
            expected_directories.add("/".join(parts[:length]))
    for relative in sorted(expected_directories):
        (root / Path(relative)).mkdir(parents=True, exist_ok=True)

    manifest_files: dict[str, dict[str, Any]] = {}
    for index in range(files):
        directory = (
            directory_paths[rng.randrange(len(directory_paths))]
            if directory_paths
            else ""
        )
        name = f"f{index:07d}.bin"
        relative = f"{directory}/{name}" if directory else name
        length = rng.randrange(max_file_bytes + 1)
        if index % 2 == 0:
            kind = "text"
            line = f"NewZip deterministic text file={index} seed={seed}\n".encode()
            data = (line * ((length + len(line) - 1) // len(line)))[:length]
        else:
            kind = "random"
            data = rng.randbytes(length)
        path = root / Path(relative)
        with path.open("xb") as stream:
            stream.write(data)
        manifest_files[relative] = {
            "size": length,
            "sha256": hashlib.sha256(data).hexdigest(),
            "kind": kind,
        }

    ordered_files = {key: manifest_files[key] for key in sorted(manifest_files)}
    ordered_directories = sorted(expected_directories)
    return {
        "seed": seed,
        "file_count": files,
        "directory_count": len(ordered_directories),
        "total_bytes": sum(item["size"] for item in ordered_files.values()),
        "directories": ordered_directories,
        "files": ordered_files,
        "tree_sha256": _tree_digest(ordered_directories, ordered_files),
    }


def _is_reparse(stat_result: os.stat_result) -> bool:
    attributes = getattr(stat_result, "st_file_attributes", 0)
    reparse = getattr(__import__("stat"), "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    return bool(attributes & reparse)


def snapshot_tree(root: Path) -> tuple[list[str], dict[str, dict[str, Any]], str]:
    """返回目录、文件 SHA-256 清单和整个目录树的 SHA-256。"""
    directories: list[str] = []
    files: dict[str, dict[str, Any]] = {}

    def visit(directory: Path, prefix: str = "") -> None:
        with os.scandir(directory) as entries:
            ordered = sorted(entries, key=lambda entry: entry.name)
        for entry in ordered:
            relative = f"{prefix}/{entry.name}" if prefix else entry.name
            path = Path(entry.path)
            stat_result = entry.stat(follow_symlinks=False)
            if entry.is_symlink() or _is_reparse(stat_result):
                raise BenchmarkError(f"目录树含链接或 reparse point：{relative}")
            if entry.is_dir(follow_symlinks=False):
                directories.append(relative)
                visit(path, relative)
            elif entry.is_file(follow_symlinks=False):
                files[relative] = {
                    "size": stat_result.st_size,
                    "sha256": sha256_file(path),
                }
            else:
                raise BenchmarkError(f"目录树含非常规文件：{relative}")

    if not root.is_dir():
        raise BenchmarkError(f"解压目标目录不存在：{root}")
    visit(root)
    directories.sort()
    files = {key: files[key] for key in sorted(files)}
    return directories, files, _tree_digest(directories, files)


def verify_extracted_tree(root: Path, manifest: dict[str, Any]) -> dict[str, Any]:
    """逐文件比对大小/SHA-256，并返回整树 SHA-256（不计入进程耗时）。"""
    errors: list[str] = []
    try:
        directories, files, tree_hash = snapshot_tree(root)
    except (BenchmarkError, OSError) as exc:
        return {"ok": False, "tree_sha256": None, "errors": [str(exc)]}
    expected_directories = set(manifest["directories"])
    expected_files = manifest["files"]
    if set(directories) != expected_directories:
        missing = sorted(expected_directories - set(directories))[:5]
        extra = sorted(set(directories) - expected_directories)[:5]
        errors.append(f"目录集合不符，missing={missing}, extra={extra}")
    if set(files) != set(expected_files):
        missing = sorted(set(expected_files) - set(files))[:5]
        extra = sorted(set(files) - set(expected_files))[:5]
        errors.append(f"文件集合不符，missing={missing}, extra={extra}")
    for name in sorted(set(files) & set(expected_files)):
        actual = files[name]
        expected = expected_files[name]
        if actual["size"] != expected["size"] or actual["sha256"] != expected["sha256"]:
            errors.append(f"文件大小或 SHA-256 不符：{name}")
    return {
        "ok": not errors and tree_hash == manifest["tree_sha256"],
        "tree_sha256": tree_hash,
        "expected_tree_sha256": manifest["tree_sha256"],
        "file_count": len(files),
        "directory_count": len(directories),
        "errors": errors[:20],
    }


def verify_archive(
    archive: Path, input_root: Path, manifest: dict[str, Any]
) -> dict[str, Any]:
    """用 zipfile 逐项读取，直接比对源字节并独立复算 CRC-32。"""
    errors: list[str] = []
    checked = 0
    try:
        with zipfile.ZipFile(archive, "r") as bundle:
            infos = [info for info in bundle.infolist() if not info.is_dir()]
            names = [info.filename for info in infos]
            if len(names) != len(set(names)):
                errors.append("ZIP 含重复文件条目")
            by_name = {info.filename: info for info in infos}
            expected = manifest["files"]
            if set(by_name) != set(expected):
                missing = sorted(set(expected) - set(by_name))[:5]
                extra = sorted(set(by_name) - set(expected))[:5]
                errors.append(f"ZIP 文件集合不符，missing={missing}, extra={extra}")
            for name in sorted(set(by_name) & set(expected)):
                info = by_name[name]
                wanted = expected[name]
                if info.flag_bits & 0x1:
                    errors.append(f"ZIP 条目意外加密：{name}")
                    continue
                if info.file_size != wanted["size"]:
                    errors.append(f"ZIP 条目长度不符：{name}")
                    continue
                crc = 0
                identical = True
                digest = hashlib.sha256()
                with bundle.open(info, "r") as zipped, (input_root / Path(name)).open("rb") as source:
                    while True:
                        zipped_chunk = zipped.read(MIB)
                        source_chunk = source.read(MIB)
                        if zipped_chunk != source_chunk:
                            identical = False
                        if not zipped_chunk and not source_chunk:
                            break
                        crc = zlib.crc32(zipped_chunk, crc)
                        digest.update(zipped_chunk)
                if not identical or digest.hexdigest() != wanted["sha256"]:
                    errors.append(f"ZIP 条目字节不符：{name}")
                if (crc & 0xFFFFFFFF) != info.CRC:
                    errors.append(f"ZIP 条目 CRC 不符：{name}")
                checked += 1
    except (OSError, zipfile.BadZipFile, RuntimeError, NotImplementedError) as exc:
        errors.append(f"ZIP 校验失败：{exc}")
    return {
        "ok": not errors,
        "file_count": checked,
        "sha256": sha256_file(archive) if archive.is_file() else None,
        "errors": errors[:20],
    }


class _JobBasicLimit(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_longlong),
        ("PerJobUserTimeLimit", ctypes.c_longlong),
        ("LimitFlags", wintypes.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", wintypes.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", wintypes.DWORD),
        ("SchedulingClass", wintypes.DWORD),
    ]


class _IoCounters(ctypes.Structure):
    _fields_ = [(name, ctypes.c_ulonglong) for name in (
        "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
        "ReadTransferCount", "WriteTransferCount", "OtherTransferCount",
    )]


class _JobExtendedLimit(ctypes.Structure):
    _fields_ = [
        ("BasicLimitInformation", _JobBasicLimit),
        ("IoInfo", _IoCounters),
        ("ProcessMemoryLimit", ctypes.c_size_t),
        ("JobMemoryLimit", ctypes.c_size_t),
        ("PeakProcessMemoryUsed", ctypes.c_size_t),
        ("PeakJobMemoryUsed", ctypes.c_size_t),
    ]


class _JobBasicAccounting(ctypes.Structure):
    _fields_ = [
        ("TotalUserTime", ctypes.c_longlong),
        ("TotalKernelTime", ctypes.c_longlong),
        ("ThisPeriodTotalUserTime", ctypes.c_longlong),
        ("ThisPeriodTotalKernelTime", ctypes.c_longlong),
        ("TotalPageFaultCount", wintypes.DWORD),
        ("TotalProcesses", wintypes.DWORD),
        ("ActiveProcesses", wintypes.DWORD),
        ("TotalTerminatedProcesses", wintypes.DWORD),
    ]


class WindowsJob:
    """尽力使用 Job Object 采集进程树 PeakJobMemoryUsed；失败时显式为 null。"""

    def __init__(self) -> None:
        self.handle: int | None = None
        self.error: str | None = None
        self.kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        self.kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
        self.kernel32.CreateJobObjectW.restype = wintypes.HANDLE
        self.kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
        self.kernel32.AssignProcessToJobObject.restype = wintypes.BOOL
        self.kernel32.QueryInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD),
        ]
        self.kernel32.QueryInformationJobObject.restype = wintypes.BOOL
        self.kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        self.kernel32.CloseHandle.restype = wintypes.BOOL
        self.handle = self.kernel32.CreateJobObjectW(None, None)
        if not self.handle:
            raise OSError(ctypes.get_last_error(), "CreateJobObjectW failed")

    def assign(self, process: subprocess.Popen[bytes]) -> None:
        if not self.handle:
            return
        process_handle = getattr(process, "_handle", None)
        if process_handle is None:
            self.error = "subprocess process handle unavailable"
            return
        if not self.kernel32.AssignProcessToJobObject(self.handle, process_handle):
            self.error = f"AssignProcessToJobObject failed: {ctypes.get_last_error()}"

    def peak_memory(self) -> int | None:
        if not self.handle:
            return None
        info = _JobExtendedLimit()
        returned = wintypes.DWORD()
        ok = self.kernel32.QueryInformationJobObject(
            self.handle, 9, ctypes.byref(info), ctypes.sizeof(info), ctypes.byref(returned)
        )
        if not ok:
            self.error = f"QueryInformationJobObject failed: {ctypes.get_last_error()}"
            return None
        return int(info.PeakJobMemoryUsed)

    def cpu_time(self) -> dict[str, float | str] | None:
        """Read process-tree CPU in 100 ns units; os.times reports zero on Windows."""
        if not self.handle:
            return None
        info = _JobBasicAccounting()
        returned = wintypes.DWORD()
        ok = self.kernel32.QueryInformationJobObject(
            self.handle, 1, ctypes.byref(info), ctypes.sizeof(info), ctypes.byref(returned)
        )
        if not ok:
            self.error = f"QueryInformationJobObject accounting failed: {ctypes.get_last_error()}"
            return None
        user = info.TotalUserTime / 10_000_000
        system = info.TotalKernelTime / 10_000_000
        return {
            "user_seconds": user,
            "system_seconds": system,
            "total_seconds": user + system,
            "method": "Windows Job Object BasicAccountingInformation",
        }

    def close(self) -> None:
        if self.handle:
            self.kernel32.CloseHandle(self.handle)
            self.handle = None


@dataclass
class TimedResult:
    elapsed_seconds: float
    returncode: int
    stdout: str
    stderr: str
    cpu: dict[str, float | str]
    memory_peak_bytes: int | None
    memory_method: str | None
    memory_error: str | None


def run_timed(command: Sequence[str | os.PathLike[str]], *, cwd: Path) -> TimedResult:
    """计时范围从进程启动前到退出；管道读取属于进程等待，不做任何校验。"""
    arguments = [os.fspath(item) for item in command]
    job: WindowsJob | None = None
    job_error: str | None = None
    if os.name == "nt":
        try:
            job = WindowsJob()
        except (OSError, AttributeError) as exc:
            job_error = str(exc)
    before = os.times()
    started = time.perf_counter()
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
    try:
        process = subprocess.Popen(
            arguments,
            cwd=os.fspath(cwd),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            creationflags=flags,
        )
        if job is not None:
            job.assign(process)
        stdout, stderr = process.communicate()
        elapsed = time.perf_counter() - started
        after = os.times()
        peak = job.peak_memory() if job is not None else None
        cpu = job.cpu_time() if job is not None else None
        if job is not None and job.error:
            job_error = job.error
    finally:
        if job is not None:
            job.close()
    if cpu is None:
        user = max(0.0, after.children_user - before.children_user)
        system = max(0.0, after.children_system - before.children_system)
        cpu = {
            "user_seconds": user,
            "system_seconds": system,
            "total_seconds": user + system,
            "method": "os.times children delta (fallback; may be zero on Windows)",
        }
    return TimedResult(
        elapsed_seconds=elapsed,
        returncode=process.returncode,
        stdout=stdout.decode("utf-8", "replace"),
        stderr=stderr.decode("utf-8", "replace"),
        cpu=cpu,
        memory_peak_bytes=peak,
        memory_method=(
            "Windows Job Object QueryInformationJobObject PeakJobMemoryUsed"
            if peak is not None else None
        ),
        memory_error=job_error if peak is None else None,
    )


def speedup(newzip_median: float, baseline_median: float) -> float:
    """speedup = baseline_median / newzip_median。"""
    if newzip_median <= 0 or baseline_median <= 0:
        raise ValueError("median timings must be positive")
    return baseline_median / newzip_median


def comparison(newzip_median: float, baseline_median: float) -> dict[str, Any]:
    ratio = speedup(newzip_median, baseline_median)
    improvement = (ratio - 1.0) * 100.0
    return {
        "status": "ok",
        "newzip_median_seconds": newzip_median,
        "baseline_median_seconds": baseline_median,
        "speedup": ratio,
        "improvement_percent": improvement,
        "threshold": TARGET_SPEEDUP,
        # “提升超过 200%”是严格大于 3 倍；恰好 3 倍仅为 +200%。
        "exceeds_200_percent": ratio > TARGET_SPEEDUP,
        "target_met": ratio > TARGET_SPEEDUP,
    }


def _run_record(
    result: TimedResult,
    *,
    phase: str,
    trial: int,
    order: int,
    archive_size: int,
    integrity: dict[str, Any],
    cwd: Path,
) -> dict[str, Any]:
    return {
        "phase": phase,
        "trial": trial,
        "order": order,
        "cwd": os.fspath(cwd),
        "elapsed_seconds": result.elapsed_seconds,
        "returncode": result.returncode,
        "cpu": result.cpu,
        "memory_peak_bytes": result.memory_peak_bytes,
        "memory_method": result.memory_method,
        "memory_error": result.memory_error,
        "archive_size_bytes": archive_size,
        "integrity": integrity,
    }


def _require_success(result: TimedResult, label: str) -> None:
    if result.returncode != 0:
        output = (result.stderr.strip() or result.stdout.strip())[:1000]
        raise BenchmarkError(f"{label} 退出码 {result.returncode}：{output}")


def _require_integrity(integrity: dict[str, Any], label: str) -> None:
    if not integrity["ok"]:
        raise BenchmarkError(f"{label} 完整性失败：{integrity['errors']}")


def build_create_command(
    tool: str, executable: Path, archive: Path, input_root: Path
) -> tuple[list[str], Path]:
    if tool == "newzip":
        return [os.fspath(executable), "create", os.fspath(archive), os.fspath(input_root)], input_root.parent
    if tool == "7zip":
        # 7z 自行展开 Windows 通配符；归档根是 input 的内容，不含 input 外层目录。
        return [
            os.fspath(executable), "a", "-tzip", "-mx=6", "-mmt=1",
            os.fspath(archive), "*",
        ], input_root
    if tool == "bandizip":
        # Bandizip 6.29 实测：缺 -r 时子目录内容被漏掉，必须显式递归。
        return [
            os.fspath(executable), "a", "-fmt:zip", "-r", "-y",
            os.fspath(archive), "*",
        ], input_root
    raise ValueError(f"unknown tool: {tool}")


def _require_absolute(tool: str, paths: Sequence[tuple[str, Path]]) -> None:
    """Bandizip 参数顺序依赖绝对路径；相对路径在不同版本下会被解析到 cwd。"""
    for label, path in paths:
        if not Path(os.fspath(path)).is_absolute():
            raise ValueError(f"{tool} 的{label}必须是绝对路径：{path}")


def build_extract_command(
    tool: str, executable: Path, archive: Path, destination: Path, jobs: int
) -> list[str]:
    if tool == "newzip":
        return [
            os.fspath(executable), "extract", os.fspath(archive),
            os.fspath(destination), "--jobs", str(jobs),
        ]
    if tool == "7zip":
        return [
            os.fspath(executable), "x", os.fspath(archive),
            f"-o{destination}", "-y",
        ]
    if tool == "bandizip":
        _require_absolute("bandizip", [("归档", archive), ("解压目标", destination)])
        # Bandizip 6.29 实测：开关放在归档之后会被忽略并解到当前目录，因此
        # -o:<dest> 与 -y 必须全部位于 archive 之前，archive 是最后一个参数。
        return [
            os.fspath(executable), "x", f"-o:{destination}", "-y",
            os.fspath(archive),
        ]
    raise ValueError(f"unknown tool: {tool}")


def create_isolated_cwd(stage: Path, tag: str) -> Path:
    """在本次运行临时根下创建 Bandizip 解压子进程独占的 cwd。"""
    return Path(tempfile.mkdtemp(prefix=f"cwd-{tag}-", dir=os.fspath(stage)))


def verify_isolated_cwd(cwd: Path) -> list[str]:
    """独立临时 cwd 必须保持为空；有产出说明解压落到了工作区而非 -o: 目标。"""
    try:
        names = sorted(entry.name for entry in cwd.iterdir())
    except OSError as exc:
        return [f"无法读取 Bandizip 临时 cwd：{exc}"]
    return [f"Bandizip 临时 cwd 出现额外输出：{names[:10]}"] if names else []


def summarize_runs(runs: list[dict[str, Any]], input_bytes: int) -> dict[str, Any]:
    trials = [run for run in runs if run["phase"] == "trial"]
    elapsed = [run["elapsed_seconds"] for run in trials]
    if not elapsed:
        raise BenchmarkError("没有可汇总的计时轮次")
    cpu = [run["cpu"]["total_seconds"] for run in trials]
    memory = [run["memory_peak_bytes"] for run in trials if run["memory_peak_bytes"] is not None]
    sizes = [run["archive_size_bytes"] for run in trials]
    size_median = statistics.median(sizes)
    return {
        "trial_count": len(trials),
        "median_seconds": statistics.median(elapsed),
        "min_seconds": min(elapsed),
        "max_seconds": max(elapsed),
        "cpu_total_seconds_median": statistics.median(cpu),
        "memory_peak_bytes_median": statistics.median(memory) if memory else None,
        "memory_peak_bytes_max": max(memory) if memory else None,
        "archive_size_bytes_median": size_median,
        "archive_size_bytes_min": min(sizes),
        "archive_size_bytes_max": max(sizes),
        "compression_ratio": size_median / input_bytes if input_bytes else None,
        "integrity_ok": all(run["integrity"]["ok"] for run in runs),
    }


def _rotated(tools: list[dict[str, Any]], trial_index: int) -> list[dict[str, Any]]:
    offset = trial_index % len(tools)
    return tools[offset:] + tools[:offset]


def run_scenario(
    scenario: str,
    tools: list[dict[str, Any]],
    *,
    stage: Path,
    input_root: Path,
    manifest: dict[str, Any],
    reference_archive: Path,
    trials: int,
    jobs: int,
) -> dict[str, Any]:
    available = [tool for tool in tools if tool["status"] == "available"]
    results: dict[str, Any] = {}
    for tool in tools:
        if tool["status"] != "available":
            results[tool["key"]] = {
                "status": "unavailable", "reason": tool["reason"],
                "runs": [], "statistics": None,
            }
    (stage / "archives").mkdir(exist_ok=True)
    (stage / "outputs").mkdir(exist_ok=True)

    def invoke(tool: dict[str, Any], phase: str, trial: int, order: int) -> dict[str, Any]:
        key = tool["key"]
        run_name = f"{scenario}-{phase}-{trial}-{key}"
        executable = Path(tool["path"])
        if scenario == "create":
            archive = stage / "archives" / f"{run_name}.zip"
            command, cwd = build_create_command(key, executable, archive, input_root)
            result = run_timed(command, cwd=cwd)
            _require_success(result, run_name)
            integrity = verify_archive(archive, input_root, manifest)
            _require_integrity(integrity, run_name)
            archive_size = archive.stat().st_size
        else:
            archive = reference_archive
            destination = stage / "outputs" / run_name
            if key != "newzip":
                destination.mkdir(parents=True, exist_ok=False)
            command = build_extract_command(key, executable, archive, destination, jobs)
            cwd = stage
            if key == "bandizip":
                # 独立 cwd：即某版本忽略 -o:，产物也只会落在临时目录里。
                cwd = create_isolated_cwd(stage, run_name)
            result = run_timed(command, cwd=cwd)
            _require_success(result, run_name)
            integrity = verify_extracted_tree(destination, manifest)
            if key == "bandizip":
                leaks = verify_isolated_cwd(cwd)
                if leaks:
                    integrity["ok"] = False
                    integrity["errors"] = [*integrity["errors"], *leaks]
            _require_integrity(integrity, run_name)
            archive_size = archive.stat().st_size
        return _run_record(
            result, phase=phase, trial=trial, order=order,
            archive_size=archive_size, integrity=integrity, cwd=cwd,
        )

    # 每个工具每个场景至少一轮 warmup；warmup 不进入 median/min/max。
    for order, tool in enumerate(available, 1):
        record = invoke(tool, "warmup", 0, order)
        results[tool["key"]] = {"status": "ok", "reason": None, "runs": [record]}
    for trial_index in range(trials):
        for order, tool in enumerate(_rotated(available, trial_index), 1):
            record = invoke(tool, "trial", trial_index + 1, order)
            results[tool["key"]]["runs"].append(record)
    for tool in available:
        item = results[tool["key"]]
        item["statistics"] = summarize_runs(item["runs"], manifest["total_bytes"])
    return results


def build_comparisons(scenarios: dict[str, Any]) -> dict[str, Any]:
    comparisons: dict[str, Any] = {}
    for scenario, tools in scenarios.items():
        newzip_stats = tools["newzip"].get("statistics")
        if not newzip_stats:
            raise BenchmarkError(f"{scenario} 缺少 NewZip 统计")
        scenario_result: dict[str, Any] = {}
        for baseline in ("7zip", "bandizip"):
            item = tools[baseline]
            if item["status"] == "unavailable":
                scenario_result[baseline] = {
                    "status": "unavailable", "reason": item["reason"],
                    "speedup": None, "improvement_percent": None,
                    "threshold": TARGET_SPEEDUP,
                    "exceeds_200_percent": None, "target_met": None,
                }
            else:
                scenario_result[baseline] = comparison(
                    newzip_stats["median_seconds"], item["statistics"]["median_seconds"]
                )
        comparisons[scenario] = scenario_result
    return comparisons


def _fmt(value: Any, digits: int = 6) -> str:
    if value is None:
        return "null"
    if isinstance(value, float):
        return f"{value:.{digits}f}"
    return str(value)


def render_markdown(report: dict[str, Any]) -> str:
    lines = [
        "# NewZip 统一性能基准",
        "",
        f"生成时间：{report['generated_at']}",
        "",
        "> 计时从进程启动到退出；CRC、源字节、SHA-256 和目录树校验均不计时。"
        "每个工具每个场景先执行 1 轮 warmup，统计只使用正式轮次，正式轮次轮换工具顺序。",
        "",
        "## 环境与输入",
        "",
        f"- 平台：`{report['environment']['platform']}`",
        f"- Python：`{report['environment']['python_version']}`",
        f"- CPU 逻辑核心：{report['environment']['cpu_count']}",
        f"- 文件：{report['input']['manifest']['file_count']}；目录：{report['input']['manifest']['directory_count']}；总字节：{report['input']['manifest']['total_bytes']}",
        f"- 参数：seed={report['parameters']['seed']}，trials={report['parameters']['trials']}，jobs={report['parameters']['jobs']}，max-depth={report['parameters']['max_depth']}，max-file-bytes={report['parameters']['max_file_bytes']}",
        f"- 参考 ZIP：由 NewZip 创建，{report['reference_archive']['size_bytes']} 字节，SHA-256 `{report['reference_archive']['sha256']}`，完整性={'通过' if report['reference_archive']['integrity']['ok'] else '失败'}",
        "",
        "所有 ZIP 的归档根均为输入目录的内容，不包含外层 `input` 目录。压缩率 = 压缩包大小 / 原始总字节。",
    ]
    for scenario, title in (("create", "ZIP 创建"), ("extract", "同一参考 ZIP 完整解压")):
        lines.extend([
            "", f"## {title}", "",
            "| 工具 | 状态 | 正式轮次 | median (s) | min (s) | max (s) | CPU median (s) | 峰值内存 median (bytes) | 包大小 median (bytes) | 压缩率 | 完整性 |",
            "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
        ])
        for key, label in (("newzip", "NewZip"), ("7zip", "7-Zip"), ("bandizip", "Bandizip")):
            item = report["scenarios"][scenario][key]
            if item["status"] == "unavailable":
                lines.append(f"| {label} | unavailable：{item['reason']} | - | - | - | - | - | - | - | - | 未比较 |")
                continue
            stats = item["statistics"]
            ratio = stats["compression_ratio"]
            lines.append(
                f"| {label} | {item['status']} | {stats['trial_count']} | "
                f"{_fmt(stats['median_seconds'])} | {_fmt(stats['min_seconds'])} | {_fmt(stats['max_seconds'])} | "
                f"{_fmt(stats['cpu_total_seconds_median'])} | {_fmt(stats['memory_peak_bytes_median'])} | "
                f"{_fmt(stats['archive_size_bytes_median'])} | {f'{ratio:.4f}' if ratio is not None else 'null'} | "
                f"{'通过' if stats['integrity_ok'] else '失败'} |"
            )
        lines.extend([
            "", "### NewZip 相对对照工具", "",
            "| 对照 | speedup = baseline_median / newzip_median | 提升 | 是否 >3.0（提升超过200%） |",
            "| --- | ---: | ---: | --- |",
        ])
        for baseline, label in (("7zip", "7-Zip"), ("bandizip", "Bandizip")):
            item = report["comparisons"][scenario][baseline]
            if item["status"] == "unavailable":
                lines.append(f"| {label} | unavailable | - | unavailable：{item['reason']} |")
            else:
                lines.append(
                    f"| {label} | {_fmt(item['speedup'])}x | {item['improvement_percent']:.2f}% | "
                    f"{'是' if item['exceeds_200_percent'] else '否'} |"
                )
    lines.extend([
        "", "## 工具版本与可用性", "",
        "| 工具 | 状态 | 版本 | 路径/原因 |", "| --- | --- | --- | --- |",
    ])
    for tool in report["tools"]:
        lines.append(
            f"| {tool['label']} | {tool['status']} | {tool.get('version') or 'null'} | "
            f"{tool.get('path') or tool.get('reason') or '-'} |"
        )
    lines.extend([
        "", "Windows 上 CPU 和内存峰值均使用 Job Object（BasicAccountingInformation / PeakJobMemoryUsed）；其他平台 CPU 使用 os.times() 的 children 差值。", 
        "平台不支持或采集失败时 `memory_peak_bytes` 为 `null`，不将缺失值当作 0。",
        "缺失 Bandizip 只标记 `unavailable`，不参与或伪造 speedup。",
        "Bandizip 固定参数：创建 `a -fmt:zip -r -y <archive> *`（缺 `-r` 会静默漏掉子目录），"
        "解压 `x -o:<dest> -y <archive>`（开关必须在归档之前，否则会错误解到当前目录）；"
        "解压子进程在本次运行临时根下的独占 cwd 中执行，只写临时数据，该 cwd 必须保持为空。",
        "",
    ])
    return "\n".join(lines)


def _version(executable: Path, key: str) -> str:
    command = [os.fspath(executable), "--version"] if key == "newzip" else [os.fspath(executable)]
    try:
        completed = subprocess.run(
            command, cwd=os.fspath(executable.parent), stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15, check=False,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return f"unknown ({exc})"
    text = (completed.stdout or completed.stderr).decode("utf-8", "replace")
    return next((line.strip() for line in text.splitlines() if line.strip()), f"unknown (exit {completed.returncode})")[:500]


def discover_tools(args: argparse.Namespace) -> list[dict[str, Any]]:
    specs = [("newzip", "NewZip", args.newzip), ("7zip", "7-Zip", args.sevenzip)]
    tools: list[dict[str, Any]] = []
    for key, label, raw in specs:
        path = resolve_path(raw)
        if not path.is_file():
            raise BenchmarkError(f"{label} 可执行文件不存在：{path}")
        tools.append({
            "key": key, "label": label, "path": os.fspath(path),
            "status": "available", "reason": None, "version": _version(path, key),
        })
    raw_bandizip: str | None = args.bandizip
    bandizip = resolve_path(raw_bandizip) if raw_bandizip else None
    if bandizip is None:
        found = next(
            (item for name in BANDIZIP_NAMES if (item := shutil.which(name))), None
        )
        bandizip = Path(found).resolve() if found else None
    if bandizip is not None and bandizip.is_file():
        tools.append({
            "key": "bandizip", "label": "Bandizip", "path": os.fspath(bandizip),
            "status": "available", "reason": None, "version": _version(bandizip, "bandizip"),
        })
    else:
        reason = (
            f"路径不存在：{bandizip}" if raw_bandizip else
            "未提供 --bandizip，且 PATH 中未找到 bz.exe/bc64.exe"
        )
        tools.append({
            "key": "bandizip", "label": "Bandizip", "path": None,
            "status": "unavailable", "reason": reason, "version": None,
        })
    return tools


def environment() -> dict[str, Any]:
    return {
        "platform": platform.platform(),
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "processor": platform.processor(),
        "python_version": platform.python_version(),
        "python_executable": sys.executable,
        "cpu_count": os.cpu_count(),
    }


def run_benchmark(args: argparse.Namespace, tools: list[dict[str, Any]]) -> dict[str, Any]:
    work_root = resolve_path(args.work_root)
    work_root.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="bench-compare-", dir=work_root) as temporary:
        stage = Path(temporary)
        input_root = stage / "input"
        manifest = generate_input(
            input_root, files=args.files, directories=args.directories,
            max_depth=args.max_depth, max_file_bytes=args.max_file_bytes, seed=args.seed,
        )
        reference = stage / "reference.zip"
        command, cwd = build_create_command("newzip", Path(tools[0]["path"]), reference, input_root)
        reference_result = run_timed(command, cwd=cwd)
        _require_success(reference_result, "NewZip 参考 ZIP 创建")
        reference_integrity = verify_archive(reference, input_root, manifest)
        _require_integrity(reference_integrity, "NewZip 参考 ZIP")
        scenarios = {
            scenario: run_scenario(
                scenario, tools, stage=stage, input_root=input_root, manifest=manifest,
                reference_archive=reference, trials=args.trials, jobs=args.jobs,
            )
            for scenario in ("create", "extract")
        }
        return {
            "schema_version": 1,
            "generated_at": datetime.now(timezone.utc).isoformat(),
            "environment": environment(),
            "parameters": {
                "newzip": os.fspath(resolve_path(args.newzip)),
                "sevenzip": os.fspath(resolve_path(args.sevenzip)),
                "bandizip": args.bandizip,
                "work_root": os.fspath(work_root),
                "out": os.fspath(resolve_path(args.out)),
                "json_out": os.fspath(resolve_path(args.json_out)),
                "files": args.files, "directories": args.directories,
                "max_depth": args.max_depth, "max_file_bytes": args.max_file_bytes,
                "seed": args.seed, "trials": args.trials, "jobs": args.jobs,
                "warmup_rounds": 1,
                "bandizip_arguments": {
                    "create": "a -fmt:zip -r -y <archive> *",
                    "extract": "x -o:<dest> -y <archive>",
                    "extract_cwd": "per-run isolated temporary directory under the run temp root",
                },
            },
            "input": {
                "root_layout": "contents of input directory; no outer input directory",
                "manifest": manifest,
            },
            "tools": tools,
            "reference_archive": {
                "created_by": "newzip", "size_bytes": reference.stat().st_size,
                "sha256": sha256_file(reference), "integrity": reference_integrity,
            },
            "scenarios": scenarios,
            "comparisons": build_comparisons(scenarios),
        }


def write_reports(report: dict[str, Any], out: Path, json_out: Path) -> None:
    out.parent.mkdir(parents=True, exist_ok=True)
    json_out.parent.mkdir(parents=True, exist_ok=True)
    with json_out.open("w", encoding="utf-8", newline="\n") as stream:
        json.dump(report, stream, ensure_ascii=False, indent=2, sort_keys=True)
        stream.write("\n")
    out.write_text(render_markdown(report), encoding="utf-8", newline="\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--newzip", default="target/release/newzip.exe")
    parser.add_argument("--sevenzip", default="vendor/7zip/7z.exe")
    parser.add_argument(
        "--bandizip",
        help="可选 Bandizip 控制台程序路径（bc64.exe 或旧版 bz.exe）；"
             "缺省时按 bz.exe/bc64.exe 尝试 PATH，否则标记 unavailable",
    )
    parser.add_argument("--work-root", default=".work/benchmarks/compare")
    parser.add_argument("--out", default=".work/benchmarks/compare/report.md")
    parser.add_argument("--json-out", help="默认与 --out 同目录的 report.json")
    parser.add_argument("--files", type=int, default=2000)
    parser.add_argument("--directories", type=int, default=20)
    parser.add_argument("--max-depth", type=int, default=4)
    parser.add_argument("--max-file-bytes", type=int, default=4096)
    parser.add_argument("--seed", type=int, default=1337)
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--jobs", type=int, default=4)
    return parser


def _validate(args: argparse.Namespace) -> None:
    if args.files < 1:
        raise BenchmarkError("--files 必须至少为 1")
    if args.directories < 0:
        raise BenchmarkError("--directories 不能小于 0")
    if not 1 <= args.max_depth <= 32:
        raise BenchmarkError("--max-depth 必须在 1..32")
    if not 0 <= args.max_file_bytes <= 64 * MIB:
        raise BenchmarkError("--max-file-bytes 必须在 0..67108864")
    if args.trials < 1 or args.jobs < 1:
        raise BenchmarkError("--trials 和 --jobs 必须至少为 1")
    if args.json_out is None:
        args.json_out = os.fspath(resolve_path(args.out).parent / "report.json")


def main(argv: Sequence[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure:
            reconfigure(encoding="utf-8", errors="backslashreplace")
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        _validate(args)
        tools = discover_tools(args)
        report = run_benchmark(args, tools)
        write_reports(report, resolve_path(args.out), resolve_path(args.json_out))
    except (BenchmarkError, OSError, ValueError) as exc:
        parser.exit(1, f"bench_compare: error: {exc}\n")
    print(f"Markdown: {resolve_path(args.out)}")
    print(f"JSON: {resolve_path(args.json_out)}")
    for item in tools:
        if item["status"] == "unavailable":
            print(f"{item['label']}: unavailable ({item['reason']})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
