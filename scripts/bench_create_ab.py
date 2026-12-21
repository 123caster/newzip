from __future__ import annotations
import argparse
import hashlib
import importlib.util
import json
import random
import statistics
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("bench_compare", ROOT / "scripts/bench_compare.py")
bench = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
sys.modules[SPEC.name] = bench
SPEC.loader.exec_module(bench)

parser = argparse.ArgumentParser()
parser.add_argument("--baseline", default=str(ROOT / ".work/benchmarks/newzip-before-zlib-ng.exe"))
parser.add_argument("--candidate", default=str(ROOT / "target/release/newzip.exe"))
parser.add_argument("--out", default=str(ROOT / ".work/benchmarks/create-ab"))
parser.add_argument("--content", choices=["mixed", "incompressible", "text"], default="mixed")
parser.add_argument("--files", type=int, choices=range(20, 100001), default=2000, metavar="20..100000")
parser.add_argument("--max-file-bytes", type=int, choices=range(0, 512 * 1024 * 1024 + 1), default=4096, metavar="0..512MiB")
parser.add_argument("--formal-trials", type=int, choices=range(2, 102, 2), default=20, help="even number so each binary leads equally")
parser.add_argument("--expect-identical-archives", action="store_true", help="require byte-identical archives across both binaries")
args = parser.parse_args()
baseline = Path(args.baseline).resolve()
candidate = Path(args.candidate).resolve()
out_dir = Path(args.out).resolve()
out_dir.mkdir(parents=True, exist_ok=True)
work = out_dir / "work"
work.mkdir(exist_ok=True)
input_root = work / "input"
manifest = bench.generate_input(input_root, files=args.files, directories=20, max_depth=3, max_file_bytes=args.max_file_bytes, seed=20261220)
if args.content != "mixed":
    rng = random.Random(20261221)
    for relative, expected in manifest["files"].items():
        size = expected["size"]
        if args.content == "incompressible":
            data = rng.randbytes(size)
        else:
            line = b"NewZip deterministic text compression control\n"
            data = (line * ((size + len(line) - 1) // len(line)))[:size]
        (input_root / Path(relative)).write_bytes(data)
        expected["sha256"] = hashlib.sha256(data).hexdigest()
        expected["kind"] = args.content
    manifest["tree_sha256"] = bench._tree_digest(manifest["directories"], manifest["files"])
manifest["content_scenario"] = args.content
executables = {"baseline": baseline, "candidate": candidate}
runs = []
for index in range(args.formal_trials + 1):
    order = ["baseline", "candidate"] if index % 2 == 0 else ["candidate", "baseline"]
    for name in order:
        archive = work / f"{name}-{index}.zip"
        command, cwd = bench.build_create_command("newzip", executables[name], archive, input_root)
        timed = bench.run_timed(command, cwd=cwd)
        if timed.returncode != 0:
            raise RuntimeError((name, index, timed.stderr))
        integrity = bench.verify_archive(archive, input_root, manifest)
        if not integrity["ok"]:
            raise RuntimeError(integrity)
        with zipfile.ZipFile(archive) as bundle:
            methods = sorted({info.compress_type for info in bundle.infolist() if not info.is_dir()})
        runs.append({"phase": "warmup" if index == 0 else "trial", "round": index, "order": order, "tool": name, "elapsed_seconds": timed.elapsed_seconds, "cpu": timed.cpu, "memory_peak_bytes": timed.memory_peak_bytes, "archive_size_bytes": archive.stat().st_size, "sha256": integrity["sha256"], "compression_methods": methods, "integrity": integrity})
trials = [run for run in runs if run["phase"] == "trial"]
summary = {}
for name in executables:
    values = [run["elapsed_seconds"] for run in trials if run["tool"] == name]
    hashes = {run["sha256"] for run in runs if run["tool"] == name}
    summary[name] = {"median_seconds": statistics.median(values), "median_cpu_total_seconds": statistics.median([run["cpu"]["total_seconds"] for run in trials if run["tool"] == name]), "median_memory_peak_bytes": statistics.median([run["memory_peak_bytes"] for run in trials if run["tool"] == name]), "min_seconds": min(values), "max_seconds": max(values), "archive_sha256_values": sorted(hashes), "archive_size_values": sorted({run["archive_size_bytes"] for run in runs if run["tool"] == name}), "compression_method_values": sorted({tuple(run["compression_methods"]) for run in runs if run["tool"] == name})}
summary["speedup_baseline_over_candidate"] = summary["baseline"]["median_seconds"] / summary["candidate"]["median_seconds"]
summary["all_archives_byte_identical"] = len({run["sha256"] for run in runs}) == 1
result = {"scenario": {"files": args.files, "directories": 20, "max_depth": 3, "max_file_bytes": args.max_file_bytes, "seed": 20261220, "content": args.content, "content_seed": 20261221 if args.content != "mixed" else None, "warmups_per_tool": 1, "formal_trials_per_tool": args.formal_trials, "order": "alternating"}, "executables": {name: str(path) for name, path in executables.items()}, "executable_sha256": {name: hashlib.sha256(path.read_bytes()).hexdigest() for name, path in executables.items()}, "summary": summary, "runs": runs}
result["scenario"]["source_bytes"] = sum(item["size"] for item in manifest["files"].values())
result["scenario"]["source_tree_sha256"] = manifest["tree_sha256"]
if args.expect_identical_archives and not summary["all_archives_byte_identical"]:
    raise RuntimeError("Expected byte-identical archives but methods or bytes differ.")
(out_dir / "report.json").write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
print(json.dumps(summary, ensure_ascii=False, indent=2))
