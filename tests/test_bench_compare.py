# -*- coding: utf-8 -*-
"""scripts/bench_compare.py 的离线单元测试；只创建独立临时目录。

覆盖本机 Bandizip 6.29 ``bc64.exe`` 实测的参数顺序契约：
创建必须 ``a -fmt:zip -r -y <archive> *``（缺 ``-r`` 会漏子目录），
解压必须 ``x -o:<dest> -y <archive>``（开关在归档之后会错误解到当前目录），
解压子进程使用独占临时 cwd 且不允许在 cwd 留下输出。
"""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock
import zipfile


ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "bench_compare.py"
SPEC = importlib.util.spec_from_file_location("bench_compare", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
bench = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = bench
SPEC.loader.exec_module(bench)


class SpeedupTests(unittest.TestCase):
    def test_speedup_and_strict_threshold(self) -> None:
        exact = bench.comparison(2.0, 6.0)
        self.assertAlmostEqual(exact["speedup"], 3.0)
        self.assertAlmostEqual(exact["improvement_percent"], 200.0)
        self.assertFalse(exact["exceeds_200_percent"])
        self.assertFalse(exact["target_met"])

        above = bench.comparison(2.0, 6.2)
        self.assertAlmostEqual(above["speedup"], 3.1)
        self.assertAlmostEqual(above["improvement_percent"], 210.0)
        self.assertTrue(above["exceeds_200_percent"])

    def test_speedup_rejects_zero(self) -> None:
        with self.assertRaises(ValueError):
            bench.speedup(0.0, 1.0)
        with self.assertRaises(ValueError):
            bench.speedup(1.0, 0.0)

    def test_tool_order_rotates(self) -> None:
        tools = [{"key": key} for key in ("newzip", "7zip", "bandizip")]
        self.assertEqual(
            [item["key"] for item in bench._rotated(tools, 1)],
            ["7zip", "bandizip", "newzip"],
        )
        self.assertEqual(
            [item["key"] for item in bench._rotated(tools, 3)],
            ["newzip", "7zip", "bandizip"],
        )


class ManifestTests(unittest.TestCase):
    def test_manifest_and_bytes_are_deterministic(self) -> None:
        with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
            root_a = Path(first) / "input"
            root_b = Path(second) / "input"
            kwargs = dict(
                files=12, directories=4, max_depth=3, max_file_bytes=96, seed=2026
            )
            manifest_a = bench.generate_input(root_a, **kwargs)
            manifest_b = bench.generate_input(root_b, **kwargs)
            self.assertEqual(manifest_a, manifest_b)
            self.assertEqual(manifest_a["file_count"], 12)
            self.assertEqual(
                {item["kind"] for item in manifest_a["files"].values()},
                {"text", "random"},
            )
            for relative in manifest_a["files"]:
                self.assertEqual(
                    (root_a / Path(relative)).read_bytes(),
                    (root_b / Path(relative)).read_bytes(),
                    relative,
                )
            integrity = bench.verify_extracted_tree(root_a, manifest_a)
            self.assertTrue(integrity["ok"], integrity["errors"])
            self.assertEqual(integrity["tree_sha256"], manifest_a["tree_sha256"])

    def test_different_seed_changes_data(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            kwargs = dict(
                files=6, directories=1, max_depth=2, max_file_bytes=64
            )
            first = bench.generate_input(base / "a", seed=1, **kwargs)
            second = bench.generate_input(base / "b", seed=2, **kwargs)
            self.assertNotEqual(first, second)
            self.assertTrue(any(
                (base / "a" / Path(name)).read_bytes()
                != (base / "b" / Path(name)).read_bytes()
                for name in first["files"]
            ))

    def test_zip_crc_and_source_byte_verification(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "input"
            manifest = bench.generate_input(
                root, files=8, directories=2, max_depth=2,
                max_file_bytes=128, seed=7,
            )
            archive = Path(temporary) / "fixture.zip"
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as bundle:
                for relative in manifest["files"]:
                    bundle.write(root / Path(relative), relative)
            result = bench.verify_archive(archive, root, manifest)
            self.assertTrue(result["ok"], result["errors"])
            self.assertEqual(result["file_count"], 8)

            changed = root / Path(next(iter(manifest["files"])))
            original = changed.read_bytes()
            changed.write_bytes(bytes([original[0] ^ 1]) + original[1:] if original else b"x")
            result = bench.verify_archive(archive, root, manifest)
            self.assertFalse(result["ok"])


class TimingTests(unittest.TestCase):
    def test_real_process_timing_and_resource_fields(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = bench.run_timed(
                [sys.executable, "-c", "import time; print('timed'); time.sleep(0.04)"],
                cwd=Path(temporary),
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("timed", result.stdout)
        self.assertGreaterEqual(result.elapsed_seconds, 0.02)
        self.assertGreaterEqual(result.cpu["total_seconds"], 0.0)
        if result.memory_peak_bytes is not None:
            self.assertIn("Windows Job Object", result.cpu["method"])
        else:
            self.assertIn("os.times children delta", result.cpu["method"])
        if result.memory_peak_bytes is not None:
            self.assertGreater(result.memory_peak_bytes, 0)
            self.assertIn("PeakJobMemoryUsed", result.memory_method)
        else:
            self.assertIsNone(result.memory_method)

    @unittest.skipUnless(os.name == "nt", "Windows Job Object accounting")
    def test_windows_job_reports_nonzero_busy_cpu(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = bench.run_timed(
                [sys.executable, "-c", "import time; end=time.perf_counter()+0.15\nwhile time.perf_counter()<end: pass"],
                cwd=Path(temporary),
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertGreater(result.cpu["total_seconds"], 0.05)
        self.assertIn("BasicAccountingInformation", result.cpu["method"])

    def test_commands_preserve_root_layout_and_job_count(self) -> None:
        executable = Path("tool.exe")
        archive = Path("archive.zip")
        source = Path("input")
        destination = Path("output")
        command, cwd = bench.build_create_command("7zip", executable, archive, source)
        self.assertEqual(command[-1], "*")
        self.assertEqual(cwd, source)
        self.assertIn("-mmt=1", command)
        command, _ = bench.build_create_command("newzip", executable, archive, source)
        self.assertEqual(command[1:], ["create", os.fspath(archive), os.fspath(source)])
        command = bench.build_extract_command("newzip", executable, archive, destination, 7)
        self.assertEqual(command[-2:], ["--jobs", "7"])
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            absolute_archive = root / "archive.zip"
            absolute_destination = root / "output"
            command = bench.build_extract_command(
                "bandizip", executable, absolute_archive, absolute_destination, 4
            )
        self.assertIn(f"-o:{absolute_destination}", command)
        self.assertEqual(command[-1], os.fspath(absolute_archive))


class BandizipCommandTests(unittest.TestCase):
    """Bandizip 6.29 实测的参数顺序；顺序错误会让完整性检查静默失真。"""

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.executable = self.root / "bc64.exe"
        self.archive = self.root / "archives" / "archive.zip"
        self.source = self.root / "input"
        self.destination = self.root / "outputs"

    def test_create_command_recurses_into_subdirectories(self) -> None:
        command, cwd = bench.build_create_command(
            "bandizip", self.executable, self.archive, self.source
        )
        # 缺 -r 时 Bandizip 只归档 * 命中的当层条目，子目录内容会漏掉。
        self.assertEqual(command, [
            os.fspath(self.executable), "a", "-fmt:zip", "-r", "-y",
            os.fspath(self.archive), "*",
        ])
        self.assertEqual(cwd, self.source)
        self.assertEqual(command[-1], "*")
        self.assertLess(command.index("-fmt:zip"), command.index(os.fspath(self.archive)))
        self.assertLess(command.index("-r"), command.index("-y"))
        self.assertLess(command.index("-y"), command.index(os.fspath(self.archive)))
        self.assertNotIn(os.fspath(self.source), command)

    def test_extract_command_puts_every_switch_before_archive(self) -> None:
        command = bench.build_extract_command(
            "bandizip", self.executable, self.archive, self.destination, 4
        )
        self.assertEqual(command, [
            os.fspath(self.executable), "x", f"-o:{self.destination}", "-y",
            os.fspath(self.archive),
        ])
        # 归档必须是最后一个参数：写成 x <archive> -o:... 会解到当前目录。
        self.assertEqual(command[-1], os.fspath(self.archive))
        self.assertEqual(command[1], "x")
        self.assertEqual(command[2], f"-o:{self.destination}")
        self.assertEqual(command[3], "-y")
        self.assertLess(command.index(f"-o:{self.destination}"), command.index(os.fspath(self.archive)))
        self.assertLess(command.index("-y"), command.index(os.fspath(self.archive)))
        self.assertEqual(len(command), 5)

    def test_extract_command_requires_absolute_paths(self) -> None:
        with self.assertRaises(ValueError):
            bench.build_extract_command(
                "bandizip", self.executable, Path("archive.zip"), self.destination, 4
            )
        with self.assertRaises(ValueError):
            bench.build_extract_command(
                "bandizip", self.executable, self.archive, Path("output"), 4
            )

    def test_isolated_cwd_is_unique_empty_and_inside_stage(self) -> None:
        first = bench.create_isolated_cwd(self.root, "extract-warmup-1")
        second = bench.create_isolated_cwd(self.root, "extract-warmup-1")
        self.assertNotEqual(first, second)
        for cwd in (first, second):
            self.assertEqual(cwd.parent, self.root)
            self.assertTrue(cwd.is_dir())
            self.assertEqual(bench.verify_isolated_cwd(cwd), [])
        (first / "leak.txt").write_text("leaked", encoding="utf-8")
        errors = bench.verify_isolated_cwd(first)
        self.assertTrue(errors)
        self.assertIn("leak.txt", errors[0])
        missing = bench.verify_isolated_cwd(first / "missing")
        self.assertTrue(missing)
        self.assertIn("无法读取", missing[0])

    def test_console_names_cover_bc64_and_bz(self) -> None:
        self.assertIn("bc64.exe", bench.BANDIZIP_NAMES)
        self.assertIn("bz.exe", bench.BANDIZIP_NAMES)


class BandizipIsolationTests(unittest.TestCase):
    """Bandizip 解压必须只写临时数据：独立 cwd + 绝对路径 + 空 cwd 门槛。"""

    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.stage = Path(self.temporary.name).resolve()
        self.input_root = self.stage / "input"
        self.manifest = bench.generate_input(
            self.input_root, files=3, directories=0, max_depth=1,
            max_file_bytes=64, seed=11,
        )
        self.reference = self.stage / "reference.zip"
        with zipfile.ZipFile(self.reference, "w", zipfile.ZIP_DEFLATED) as bundle:
            for relative in self.manifest["files"]:
                bundle.write(self.input_root / Path(relative), relative)
        self.seen: list[Path] = []

    @staticmethod
    def _fake_result() -> bench.TimedResult:
        return bench.TimedResult(
            elapsed_seconds=0.01, returncode=0, stdout="", stderr="",
            cpu={"total_seconds": 0.0, "method": "fake"},
            memory_peak_bytes=None, memory_method=None, memory_error="fake",
        )

    def _run_extract(self, *, leak_into_cwd: bool) -> dict:
        def fake_run_timed(command, *, cwd):
            self.seen.append(Path(cwd))
            self.assertEqual(command[-1], os.fspath(self.reference))
            self.assertEqual(command[1], "x")
            destination = Path(next(
                item[len("-o:"):] for item in command if item.startswith("-o:")
            ))
            self.assertTrue(destination.is_absolute(), destination)
            with zipfile.ZipFile(self.reference) as bundle:
                bundle.extractall(destination)
            if leak_into_cwd:
                (Path(cwd) / "stray.txt").write_text("stray", encoding="utf-8")
            return self._fake_result()

        tools = [{
            "key": "bandizip", "label": "Bandizip",
            "path": os.fspath(Path(sys.executable)), "status": "available",
            "reason": None, "version": "fake",
        }]
        with mock.patch.object(bench, "run_timed", fake_run_timed):
            return bench.run_scenario(
                "extract", tools, stage=self.stage, input_root=self.input_root,
                manifest=self.manifest, reference_archive=self.reference,
                trials=1, jobs=4,
            )

    def test_extract_uses_per_run_isolated_cwd(self) -> None:
        results = self._run_extract(leak_into_cwd=False)
        item = results["bandizip"]
        self.assertEqual(item["status"], "ok")
        self.assertTrue(item["statistics"]["integrity_ok"])
        self.assertEqual(item["statistics"]["trial_count"], 1)
        # warmup + 1 个正式轮次，各用不同的临时 cwd，且都在本次运行临时根内。
        self.assertEqual(len(self.seen), 2)
        self.assertEqual(len(set(self.seen)), 2)
        for cwd in self.seen:
            self.assertNotEqual(cwd, self.stage)
            self.assertEqual(cwd.parent, self.stage)
            self.assertEqual(bench.verify_isolated_cwd(cwd), [])
        for run in item["runs"]:
            recorded = Path(run["cwd"])
            self.assertEqual(recorded.parent, self.stage)
            self.assertIn(recorded, self.seen)
        # 归档与解压目标都留在临时根内，未波及工作区。
        for run in item["runs"]:
            self.assertTrue(run["integrity"]["ok"])
            self.assertEqual(run["integrity"]["tree_sha256"], self.manifest["tree_sha256"])

    def test_cwd_output_fails_integrity_gate(self) -> None:
        with self.assertRaises(bench.BenchmarkError) as caught:
            self._run_extract(leak_into_cwd=True)
        message = str(caught.exception)
        self.assertIn("完整性失败", message)
        self.assertIn("临时 cwd", message)
        self.assertIn("stray.txt", message)


class ReportTests(unittest.TestCase):
    @staticmethod
    def _item(seconds: float, archive_size: int = 50) -> dict:
        runs = []
        for phase, trial, elapsed in (("warmup", 0, 99.0), ("trial", 1, seconds)):
            runs.append({
                "phase": phase,
                "trial": trial,
                "order": 1,
                "elapsed_seconds": elapsed,
                "returncode": 0,
                "cpu": {
                    "user_seconds": 0.1,
                    "system_seconds": 0.05,
                    "total_seconds": 0.15,
                    "method": "os.times children delta",
                },
                "memory_peak_bytes": None,
                "memory_method": None,
                "memory_error": "test platform",
                "archive_size_bytes": archive_size,
                "integrity": {"ok": True, "tree_sha256": "abc", "errors": []},
            })
        return {
            "status": "ok",
            "reason": None,
            "runs": runs,
            "statistics": bench.summarize_runs(runs, 100),
        }

    def test_json_and_markdown_key_fields(self) -> None:
        unavailable = {
            "status": "unavailable", "reason": "bz.exe not found",
            "runs": [], "statistics": None,
        }
        scenarios = {
            "create": {
                "newzip": self._item(1.0),
                "7zip": self._item(3.5),
                "bandizip": unavailable,
            },
            "extract": {
                "newzip": self._item(2.0),
                "7zip": self._item(3.0),
                "bandizip": unavailable,
            },
        }
        manifest = {
            "file_count": 2, "directory_count": 1, "total_bytes": 100,
            "directories": [], "files": {}, "tree_sha256": "abc",
        }
        report = {
            "schema_version": 1,
            "generated_at": "2026-01-01T00:00:00+00:00",
            "environment": {
                "platform": "test", "python_version": "3.11", "cpu_count": 4,
            },
            "parameters": {
                "seed": 7, "trials": 1, "jobs": 4,
                "max_depth": 2, "max_file_bytes": 64,
            },
            "input": {"manifest": manifest},
            "reference_archive": {
                "size_bytes": 50, "sha256": "ref", "integrity": {"ok": True},
            },
            "tools": [
                {"label": "NewZip", "status": "available", "version": "newzip test", "path": "newzip.exe"},
                {"label": "7-Zip", "status": "available", "version": "7z test", "path": "7z.exe"},
                {"label": "Bandizip", "status": "unavailable", "version": None, "path": None, "reason": "bz.exe not found"},
            ],
            "scenarios": scenarios,
            "comparisons": bench.build_comparisons(scenarios),
        }
        with tempfile.TemporaryDirectory() as temporary:
            out = Path(temporary) / "report.md"
            json_out = Path(temporary) / "report.json"
            bench.write_reports(report, out, json_out)
            loaded = json.loads(json_out.read_text(encoding="utf-8"))
            markdown = out.read_text(encoding="utf-8")

        self.assertEqual(loaded["schema_version"], 1)
        self.assertIn("environment", loaded)
        self.assertIn("parameters", loaded)
        self.assertEqual(loaded["scenarios"]["create"]["newzip"]["statistics"]["trial_count"], 1)
        run = loaded["scenarios"]["create"]["newzip"]["runs"][1]
        for key in (
            "elapsed_seconds", "cpu", "memory_peak_bytes", "archive_size_bytes", "integrity"
        ):
            self.assertIn(key, run)
        self.assertIsNone(run["memory_peak_bytes"])
        comparison = loaded["comparisons"]["create"]["7zip"]
        self.assertAlmostEqual(comparison["speedup"], 3.5)
        self.assertTrue(comparison["exceeds_200_percent"])
        self.assertEqual(loaded["comparisons"]["create"]["bandizip"]["status"], "unavailable")
        self.assertIn("3.500000x", markdown)
        self.assertIn("250.00%", markdown)
        self.assertIn("unavailable", markdown)
        self.assertIn("是否 >3.0（提升超过200%）", markdown)
        # 报告必须写明 Bandizip 参数顺序契约，避免以后有人改回错误顺序。
        self.assertIn("a -fmt:zip -r -y <archive> *", markdown)
        self.assertIn("x -o:<dest> -y <archive>", markdown)
        # warmup=99 不得进入正式统计。
        self.assertNotIn("| 99.000000 |", markdown)

    def test_cli_defaults_and_sibling_json_default(self) -> None:
        parser = bench.build_parser()
        args = parser.parse_args(["--out", "custom/result.md"])
        self.assertEqual(args.trials, 5)
        self.assertEqual(args.jobs, 4)
        self.assertEqual(args.newzip, "target/release/newzip.exe")
        self.assertEqual(args.sevenzip, "vendor/7zip/7z.exe")
        bench._validate(args)
        self.assertEqual(Path(args.json_out).name, "report.json")
        self.assertEqual(Path(args.json_out).parent, bench.resolve_path("custom"))


if __name__ == "__main__":
    unittest.main()
