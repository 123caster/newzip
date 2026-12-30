#!/usr/bin/env python3
"""Reproducible NewZip extract scheduling benchmark; Python 3.11 stdlib only."""

import argparse
import hashlib
import json
import os
import random
import re
import stat
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path, PurePosixPath
from statistics import median

MIB = 1024 * 1024
PLANS = [(jobs, schedule) for jobs in (1, 4)
         for schedule in ("count", "balanced", "auto")]
SCENARIO_NAMES = ("deflate-skew", "store-large", "small-files-2000")
SENSITIVE = re.compile(
    r"password|passwd|token|secret|credential|pwd|密码|口令", re.I)
ABSOLUTE = re.compile(
    r"(?:[a-z]:[\\/]|\\\\|(?<![\w.])/(?!/))", re.I)


class BenchmarkError(Exception):
    pass


class Redactor:
    def __init__(self, root, executable):
        self.executable = executable
        self.paths = sorted(((root, "<work-root>"),
                             (executable, "<newzip>")),
                            key=lambda item: len(str(item[0])), reverse=True)

    def text(self, value):
        value = str(value)
        for path, label in self.paths:
            for spelling in (str(path), str(path).replace("\\", "/"),
                             str(path).replace("/", "\\")):
                value = re.sub(re.escape(spelling), label, value, flags=re.I)
        if SENSITIVE.search(value):
            return "<redacted-sensitive-text>"
        if ABSOLUTE.search(value):
            return "<redacted-text-containing-absolute-path>"
        return value

    def clean(self, value):
        if isinstance(value, dict):
            return {key: ("<redacted>" if SENSITIVE.search(str(key))
                          else self.clean(item)) for key, item in value.items()}
        if isinstance(value, list):
            return [self.clean(item) for item in value]
        if isinstance(value, str):
            return self.text(value)
        return value


def positive_int(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("必须是正整数")
    return number


def sha256_file(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(MIB), b""):
            digest.update(chunk)
    return digest.hexdigest()


def payload(seed, size):
    offset = 0
    while offset < size:
        length = min(MIB, size - offset)
        yield random.Random(f"NewZip-benchmark:{seed}:{offset}").randbytes(length)
        offset += length


def zip_info(name, compression, directory=False):
    info = zipfile.ZipInfo(name, date_time=(2024, 1, 1, 0, 0, 0))
    info.create_system = 3
    info.compress_type = compression
    info.external_attr = ((0o40755 if directory else 0o100644) << 16)
    if directory:
        info.external_attr |= 0x10
    return info


def add_parents(name, directories):
    for parent in PurePosixPath(name.rstrip("/")).parents:
        if str(parent) != ".":
            directories.add(str(parent))


def add_file(archive, name, size, seed, compression, files, directories):
    digest = hashlib.sha256()
    info = zip_info(name, compression)
    info.file_size = size
    with archive.open(info, "w", force_zip64=size >= 0x80000000) as target:
        for chunk in payload(seed, size):
            target.write(chunk)
            digest.update(chunk)
    files[name] = {"size": size, "sha256": digest.hexdigest()}
    add_parents(name, directories)


def add_directory(archive, name, directories):
    name = name.rstrip("/")
    archive.writestr(zip_info(name + "/", zipfile.ZIP_STORED, True), b"")
    directories.add(name)
    add_parents(name, directories)


def build_samples(sample_dir, large_mib):
    large_size = large_mib * MIB
    scenarios = []
    for name in SCENARIO_NAMES:
        archive_path = sample_dir / f"{name}.zip"
        compression = (zipfile.ZIP_STORED if name == "store-large"
                       else zipfile.ZIP_DEFLATED)
        files, directories = {}, set()
        with zipfile.ZipFile(archive_path, "w", compression=compression,
                             compresslevel=6, allowZip64=True) as archive:
            if name == "deflate-skew":
                entries = [
                    ("payload/00-large-a.bin", large_size),
                    ("payload/01-large-b.bin", large_size),
                    ("small/02-tiny.bin", 128),
                    ("small/03-small.bin", 1024),
                    ("small/04-medium.bin", 4096),
                    ("small/05-medium.bin", 16384),
                    ("中文目录/06-数据.bin", 32768),
                    ("中文目录/07-结束.bin", 65536),
                ]
                for file_name, size in entries:
                    add_file(archive, file_name, size,
                             f"{name}:{file_name}", compression, files, directories)
                add_directory(archive, "空文件夹/deflate空", directories)
            elif name == "store-large":
                file_name = "单文件/大型-store.bin"
                add_file(archive, file_name, large_size, name, compression,
                         files, directories)
                add_directory(archive, "空文件夹/store空", directories)
            else:
                for index in range(2000):
                    file_name = f"小文件/组{index // 100:02d}/文件_{index:04d}.bin"
                    add_file(archive, file_name, 128 + (index % 16) * 64,
                             f"{name}:{index}", compression, files, directories)
                add_directory(archive, "空文件夹/小文件空", directories)
        scenarios.append({
            "name": name,
            "path": archive_path,
            "zip_name": archive_path.name,
            "zip_size": archive_path.stat().st_size,
            "zip_sha256": sha256_file(archive_path),
            "files": files,
            "directories": sorted(directories),
        })
    manifest = [{key: value for key, value in scenario.items()
                 if key != "path"} for scenario in scenarios]
    (sample_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8", newline="\n")
    return scenarios


def verify_output(destination, scenario):
    if (not destination.exists() or destination.is_symlink()
            or not destination.is_dir()):
        raise BenchmarkError("解压目标不是普通目录")
    files, directories = {}, set()

    def visit(directory, prefix=""):
        with os.scandir(directory) as entries:
            for entry in entries:
                relative = f"{prefix}{entry.name}"
                mode = entry.stat(follow_symlinks=False).st_mode
                if stat.S_ISDIR(mode):
                    directories.add(relative)
                    visit(entry.path, relative + "/")
                elif stat.S_ISREG(mode):
                    files[relative] = sha256_file(Path(entry.path))
                else:
                    raise BenchmarkError(f"输出含非常规文件或链接: {relative}")

    visit(destination)
    expected_files = scenario["files"]
    if set(directories) != set(scenario["directories"]):
        raise BenchmarkError("解压目录相对路径集合与样本清单不一致")
    if set(files) != set(expected_files):
        raise BenchmarkError("解压文件相对路径集合与样本清单不一致")
    for name, expected in expected_files.items():
        if files[name] != expected["sha256"]:
            raise BenchmarkError(f"文件 SHA256 不一致: {name}")


def parse_stats(stderr):
    lines = [line for line in stderr.splitlines() if line.strip()]
    if not lines:
        raise BenchmarkError("stderr 中没有统计 JSON")
    try:
        stats = json.loads(lines[-1])
    except json.JSONDecodeError as exc:
        raise BenchmarkError(f"stderr 最后一行不是 JSON: {exc.msg}") from None
    if not isinstance(stats, dict):
        raise BenchmarkError("统计 JSON 不是对象")
    for field in ("work_us", "tasks", "total_us"):
        if type(stats.get(field)) is not int or stats[field] < 0:
            raise BenchmarkError(f"统计字段无效: {field}")
    if stats["total_us"] == 0 or not isinstance(stats.get("groups"), list) \
            or not stats["groups"]:
        raise BenchmarkError("total_us 必须大于零且 groups 必须非空")
    for group in stats["groups"]:
        if not isinstance(group, dict) or type(group.get("total_us")) is not int \
                or group["total_us"] < 0:
            raise BenchmarkError("groups 中存在无效 total_us")
    return stats


def execute(scenario, jobs, schedule, phase, trial, order, destination,
            records, redactor):
    before = sha256_file(scenario["path"])
    record = {
        "phase": phase, "trial": trial, "order": order,
        "scenario": scenario["name"], "jobs": jobs, "schedule": schedule,
        "status": "failed", "source_zip_sha256_before": before,
    }
    records.append(record)
    process = None
    try:
        if before != scenario["zip_sha256"]:
            raise BenchmarkError("运行前源 ZIP 已改变")
        started = time.perf_counter_ns()
        process = subprocess.run(
            [str(redactor.executable), "extract", str(scenario["path"]),
             str(destination), "--jobs", str(jobs), "--schedule", schedule,
             "--stats"],
            capture_output=True, text=True, encoding="utf-8", errors="replace",
            check=False)
        record["elapsed_us"] = (time.perf_counter_ns() - started) // 1000
        record["returncode"] = process.returncode
        after = sha256_file(scenario["path"])
        record["source_zip_sha256_after"] = after
        if after != before:
            raise BenchmarkError("运行后源 ZIP 已改变")
        if process.returncode != 0:
            raise BenchmarkError(f"newzip 返回非零状态 {process.returncode}")
        stats = parse_stats(process.stderr)
        record["stats"] = redactor.clean(stats)
        record["slowest_group_us"] = max(
            group["total_us"] for group in stats["groups"])
        verify_output(destination, scenario)
        record["status"] = "ok"
    except Exception as exc:
        record["error"] = redactor.text(str(exc) or type(exc).__name__)
        if process is not None:
            record["stdout_tail"] = redactor.text(process.stdout[-4000:])
            record["stderr_tail"] = redactor.text(process.stderr[-4000:])
        raise BenchmarkError(record["error"]) from None


def rotated(items, amount):
    amount %= len(items)
    return list(items[amount:]) + list(items[:amount])


def formal_order(scenarios, trial):
    pairs = []
    for scenario in rotated(scenarios, trial):
        scenario_index = scenarios.index(scenario)
        for plan in rotated(PLANS, trial + scenario_index):
            pairs.append((scenario, plan))
    return pairs


def run_round(output_root, pairs, phase, trial, records, redactor):
    with tempfile.TemporaryDirectory(prefix=f"{phase}-", dir=output_root) as temp:
        temp_path = Path(temp)
        for order, (scenario, (jobs, schedule)) in enumerate(pairs):
            destination = temp_path / (
                f"{order:02d}-{scenario['name']}-j{jobs}-{schedule}")
            execute(scenario, jobs, schedule, phase, trial, order, destination,
                    records, redactor)


def successful_report(scenarios, records, trials, large_mib):
    lines = [
        "# NewZip extract 调度基准", "", "状态：**通过**。",
        "", f"- 大文件参数：{large_mib} MiB；正式测量 {trials} 轮，另有 1 轮预热。",
        "- 每轮轮换场景及方案顺序；预热不计入中位数。",
        "- 所有解压结果的目录、文件相对路径及 SHA256 均匹配，源 ZIP 保持不变。",
        "- 相对收益 = `jobs=1, schedule=count` 的 total_us 中位数 / 当前方案中位数。",
        "- 最慢组为每次运行 `max(groups[].total_us)`，再取跨轮中位数。", "",
        "| 场景 | 文件数 | 目录数 | ZIP 字节 | ZIP SHA256 |",
        "|---|---:|---:|---:|---|",
    ]
    for scenario in scenarios:
        lines.append(f"| {scenario['name']} | {len(scenario['files'])} | "
                     f"{len(scenario['directories'])} | {scenario['zip_size']} | "
                     f"`{scenario['zip_sha256']}` |")
    for scenario in scenarios:
        lines.extend([
            "", f"## {scenario['name']}", "",
            "| jobs | schedule | total_us 中位耗时 (ms) | 外部 wall 中位 (ms) | "
            "最慢组中位 (ms) | 相对收益 | 节省时间 |",
            "|---:|---|---:|---:|---:|---:|---:|",
        ])
        by_plan = {}
        for plan in PLANS:
            selected = [r for r in records if r["phase"] == "formal"
                        and r["status"] == "ok"
                        and r["scenario"] == scenario["name"]
                        and (r["jobs"], r["schedule"]) == plan]
            if len(selected) != trials:
                raise BenchmarkError("正式结果数量不完整，无法生成汇总")
            by_plan[plan] = selected
        baseline = median(r["stats"]["total_us"] for r in by_plan[(1, "count")])
        for jobs, schedule in PLANS:
            selected = by_plan[(jobs, schedule)]
            total = median(r["stats"]["total_us"] for r in selected)
            wall = median(r["elapsed_us"] for r in selected)
            slowest = median(r["slowest_group_us"] for r in selected)
            speedup = baseline / total
            saved = (1 - total / baseline) * 100
            lines.append(f"| {jobs} | {schedule} | {total / 1000:.3f} | "
                         f"{wall / 1000:.3f} | {slowest / 1000:.3f} | "
                         f"{speedup:.3f}x | {saved:.2f}% |")
    lines.extend(["", "原始逐轮统计见 `raw-results.json`；样本及预期清单保留在 `samples/`。", ""])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--newzip", required=True, help="newzip 可执行文件")
    parser.add_argument("--work-root", required=True, help="必须尚不存在的工作目录")
    parser.add_argument("--trials", type=positive_int, default=3)
    parser.add_argument("--large-mib", type=positive_int, default=32)
    args = parser.parse_args()
    executable = Path(args.newzip)
    requested_root = Path(args.work_root)
    if not executable.is_file():
        parser.error("--newzip 必须指向现有文件")
    if requested_root.exists() or requested_root.is_symlink():
        parser.error("--work-root 必须不存在")
    executable = executable.resolve()
    root = requested_root.resolve()
    redactor = Redactor(root, executable)
    scenarios, records = [], []
    status, error = "failed", None
    try:
        root.mkdir(parents=True, exist_ok=False)
        sample_dir = root / "samples"
        output_dir = root / "outputs"
        sample_dir.mkdir()
        output_dir.mkdir()
        scenarios = build_samples(sample_dir, args.large_mib)
        warmup = [(scenario, plan) for scenario in scenarios for plan in PLANS]
        run_round(output_dir, warmup, "warmup", 0, records, redactor)
        for trial in range(args.trials):
            run_round(output_dir, formal_order(scenarios, trial), "formal",
                      trial + 1, records, redactor)
        report = successful_report(scenarios, records, args.trials, args.large_mib)
        status = "passed"
    except Exception as exc:
        error = redactor.text(str(exc) or type(exc).__name__)
        report = ("# NewZip extract 调度基准\n\n状态：**失败**。\n\n"
                  f"错误：{error}\n\n未生成耗时收益汇总；逐轮诊断见 "
                  "`raw-results.json`。\n")
    payload = redactor.clean({
        "schema_version": 1,
        "status": status,
        "error": error,
        "configuration": {
            "trials": args.trials, "large_mib": args.large_mib,
            "warmup_rounds": 1,
            "plans": [{"jobs": jobs, "schedule": schedule}
                      for jobs, schedule in PLANS],
        },
        "samples": [{key: value for key, value in scenario.items()
                     if key not in ("path", "files", "directories")}
                    for scenario in scenarios],
        "runs": records,
    })
    try:
        (root / "raw-results.json").write_text(
            json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8", newline="\n")
        (root / "benchmark.md").write_text(report, encoding="utf-8", newline="\n")
    except Exception as exc:
        print(f"无法写入结果：{redactor.text(exc)}", file=sys.stderr)
        return 1
    if error is not None:
        print(f"基准失败：{error}", file=sys.stderr)
        return 1
    print("基准通过；结果见 work-root 下的 raw-results.json 和 benchmark.md。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
