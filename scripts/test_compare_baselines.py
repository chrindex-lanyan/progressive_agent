#!/usr/bin/env python3
"""Focused tests for the loopback baseline comparator. No network or credentials."""
from __future__ import annotations

import copy
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "compare_baselines.py"
sys.path.insert(0, str(ROOT / "scripts"))
import compare_baselines as comparer  # noqa: E402


def make_task(task_id: str, *, status: str = "passed", final_ok: bool = True,
              elapsed: int = 100, requests: int = 2, approvals: int = 1,
              unexpected: list[str] | None = None, test_ok: bool = True,
              rework_count=None, rework_minutes=None, prompt: int = 10,
              completion: int = 2) -> dict:
    return {
        "schema_version": "harness-baseline/1",
        "mode": "loopback-functional",
        "suite_id": "baseline-v1",
        "task_id": task_id,
        "exit_code": 0,
        "total_elapsed_ms": elapsed,
        "environment": {"head": "head-" + task_id, "dirty": False},
        "claims": {
            "functional": True,
            "real_model_quality": False,
            "actual_cost": False,
            "real_account_used": False,
        },
        "quality": {
            "status": status,
            "final_files_ok": final_ok,
            "functional_tests": [
                {"command": ["python3", "-m", "unittest"], "exit_code": 0, "ok": test_ok}
            ],
            "unexpected_files": list(unexpected or []),
            "human_review": {
                "status": "not_measured" if rework_count is None else "measured",
                "reviewer": None,
                "rework_count": rework_count,
                "rework_minutes": rework_minutes,
            },
        },
        "usage": {
            "source": "loopback_fixture",
            "synthetic": True,
            "requests": requests,
            "totals": {
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": prompt + completion,
            },
        },
        "cost": {
            "currency": "USD",
            "price_version": None,
            "estimated": None,
            "actual": None,
            "unknown": True,
            "success_cost_per_pass": None,
            "reason": "loopback fixture has no provider bill or price table",
        },
        "loopback": {"requests": requests, "tool_calls": 1, "writes": 1, "final_sent": True},
        "approvals": approvals,
    }


def make_report(tasks: list[dict], *, head: str = "abc123", dirty: bool = False,
                elapsed: int | None = None) -> dict:
    return {
        "schema_version": "harness-baseline/1",
        "suite_id": "baseline-v1",
        "mode": "loopback-functional",
        "started_at": "2026-01-01T00:00:00Z",
        "finished_at": "2026-01-01T00:00:01Z",
        "total_elapsed_ms": elapsed if elapsed is not None else sum(t["total_elapsed_ms"] for t in tasks),
        "manifest_sha256": "a" * 64,
        "model": {"provider_id": "deep_seek", "model_id": "deepseek-flash"},
        "environment": {
            "head": head,
            "dirty": dirty,
            "core": "progressive-agent",
            "webui": "webui",
        },
        "claims": {
            "functional": True,
            "real_model_quality": False,
            "actual_cost": False,
            "real_account_used": False,
        },
        "task_counts": {
            "total": len(tasks),
            "success": sum(1 for task in tasks if task.get("exit_code") == 0),
            "failed": sum(1 for task in tasks if task.get("exit_code") != 0),
        },
        "tasks": tasks,
        "cost": {
            "currency": "USD",
            "price_version": None,
            "estimated": None,
            "actual": None,
            "unknown": True,
            "success_cost_per_pass": None,
            "reason": "loopback fixture has no provider bill or price table",
        },
        "exit_code": 0 if all(task.get("exit_code") == 0 for task in tasks) else 4,
    }


class CompareTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="compare-baseline-")
        self.root = Path(self.temp.name)
        self.before = make_report(
            [make_task("single-file-fix", elapsed=100), make_task("cross-file-edit", elapsed=200)],
            head="before-head", dirty=True,
        )
        self.after = make_report(
            [
                make_task("single-file-fix", elapsed=150, requests=4, approvals=2, unexpected=["extra.txt"]),
                make_task("cross-file-edit", elapsed=200),
            ],
            head="after-head", dirty=False,
        )

    def tearDown(self) -> None:
        self.temp.cleanup()

    def write(self, name: str, value: dict) -> Path:
        path = self.root / name
        path.write_text(json.dumps(value), encoding="utf-8")
        return path

    def run_cli(self, before: dict | None = None, after: dict | None = None,
                output: Path | None = None) -> subprocess.CompletedProcess:
        before_path = self.write("before.json", before if before is not None else self.before)
        after_path = self.write("after.json", after if after is not None else self.after)
        out = output or (self.root / "comparison" / "report.json")
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPT), "--before", str(before_path),
             "--after", str(after_path), "--output", str(out)],
            cwd=self.root,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_normal_comparison_preserves_unknowns_and_writes_private_report(self) -> None:
        output = self.root / "comparison" / "report.json"
        result = self.run_cli(output=output)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(output.is_file())
        self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(output.parent.stat().st_mode), 0o700)
        report = json.loads(output.read_text())
        self.assertEqual(report["schema_version"], "harness-comparison/1")
        self.assertEqual(report["mode"], "loopback-functional")
        self.assertEqual(report["real_model"], comparer.REAL_MODEL)
        self.assertEqual(report["real_model"]["quality"], "not_measured")
        self.assertEqual(report["real_model"]["actual_cost"], "not_measured")
        self.assertEqual(report["before"]["environment"], {"head": "before-head", "dirty": True})
        self.assertEqual(report["after"]["environment"], {"head": "after-head", "dirty": False})
        self.assertEqual(report["suite"]["elapsed_ms"]["delta"], 50)
        self.assertAlmostEqual(report["suite"]["elapsed_ms"]["percent_change"], 16.67)
        task = next(item for item in report["tasks"] if item["task_id"] == "single-file-fix")
        self.assertEqual(task["elapsed_ms"]["delta"], 50)
        self.assertEqual(task["elapsed_ms"]["percent_change"], 50.0)
        self.assertEqual(task["requests"], {"before": 2, "after": 4, "delta": 2})
        self.assertEqual(task["approvals"], {"before": 1, "after": 2, "delta": 1})
        self.assertEqual(task["unexpected_files"]["delta_count"], 1)
        self.assertEqual(task["usage"]["totals"]["total_tokens"]["before"], 12)
        self.assertEqual(task["usage"]["totals"]["total_tokens"]["after"], 12)
        self.assertEqual(task["usage"]["totals"]["total_tokens"]["delta"], 0)
        self.assertEqual(task["human_review"]["status"], {
            "before": "not_measured", "after": "not_measured"
        })
        self.assertIsNone(task["human_review"]["rework_count"]["before"])
        self.assertIsNone(task["human_review"]["rework_count"]["after"])
        self.assertIsNone(task["human_review"]["rework_count"]["delta"])
        self.assertIsNone(task["human_review"]["rework_minutes"]["delta"])
        self.assertIsNone(task["cost"]["actual"]["before"])
        self.assertIsNone(task["cost"]["estimated"]["after"])
        self.assertIsNone(task["cost"]["success_cost_per_pass"]["delta"])
        self.assertTrue(task["cost"]["unknown"])

    def test_functional_regression_exits_four_but_still_writes_report(self) -> None:
        self.after["tasks"][0]["quality"]["status"] = "failed"
        self.after["tasks"][0]["quality"]["final_files_ok"] = False
        self.after["tasks"][0]["quality"]["functional_tests"][0].update(
            {"ok": False, "exit_code": 1}
        )
        self.after["tasks"][0]["exit_code"] = 1
        self.after["task_counts"] = {"total": 2, "success": 1, "failed": 1}
        self.after["exit_code"] = 4
        output = self.root / "comparison" / "report.json"
        result = self.run_cli(output=output)
        self.assertEqual(result.returncode, 4, result.stdout + result.stderr)
        report = json.loads(output.read_text())
        self.assertFalse(report["summary"]["all_after_passed"])
        self.assertTrue(report["summary"]["functional_regression"])
        failed = next(item for item in report["tasks"] if item["task_id"] == "single-file-fix")
        self.assertEqual(failed["quality"]["status"]["after"], "failed")
        self.assertFalse(failed["quality"]["final_files_ok"]["after"])

    def test_not_run_fixture_is_not_reported_as_passed(self) -> None:
        task = self.after["tasks"][0]
        task["quality"].update(status="failed", final_files_ok=False, functional_tests=[])
        task["exit_code"] = 4
        self.after["task_counts"] = {"total": 2, "success": 1, "failed": 1}
        self.after["exit_code"] = 4
        output = self.root / "comparison" / "report.json"
        result = self.run_cli(output=output)
        self.assertEqual(result.returncode, 4, result.stdout + result.stderr)
        compared = json.loads(output.read_text())
        failed = next(item for item in compared["tasks"] if item["task_id"] == task["task_id"])
        self.assertEqual(failed["quality"]["functional_tests"]["after"], {"count": 0, "all_ok": False})

    def test_missing_fields_and_task_set_mismatch_are_input_errors(self) -> None:
        cases = []
        missing = copy.deepcopy(self.after)
        missing.pop("mode")
        cases.append(("missing mode", missing))
        mismatch = copy.deepcopy(self.after)
        mismatch["tasks"] = [make_task("other")]
        cases.append(("task set", mismatch))
        wrong_suite = copy.deepcopy(self.after)
        wrong_suite["suite_id"] = "other-suite"
        cases.append(("suite", wrong_suite))
        wrong_mode = copy.deepcopy(self.after)
        wrong_mode["mode"] = "real-provider"
        cases.append(("mode", wrong_mode))
        wrong_schema = copy.deepcopy(self.after)
        wrong_schema["schema_version"] = "other-schema/1"
        cases.append(("schema", wrong_schema))
        missing_quality = copy.deepcopy(self.after)
        missing_quality["tasks"][0].pop("quality")
        cases.append(("quality", missing_quality))
        for label, after in cases:
            with self.subTest(label=label):
                result = self.run_cli(after=after, output=self.root / (label.replace(" ", "-") + ".json"))
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertFalse((self.root / (label.replace(" ", "-") + ".json")).exists())

    def test_direct_comparison_rejects_incompatible_evidence(self) -> None:
        cases = (
            {"mode": "real-provider"},
            {"mode": "simulated-real-path"},
            {"claims": {**self.after["claims"], "real_account_used": True}},
            {"manifest_sha256": "b" * 64},
            {"manifest_sha256": None},
        )
        for change in cases:
            with self.subTest(change=change):
                with self.assertRaises(comparer.InputError):
                    comparer.compare(self.before, {**self.after, **change})

    def test_real_claims_are_rejected(self) -> None:
        for field in ("real_model_quality", "actual_cost", "real_account_used"):
            with self.subTest(field=field):
                after = copy.deepcopy(self.after)
                after["claims"][field] = True
                result = self.run_cli(after=after, output=self.root / (field + ".json"))
                self.assertEqual(result.returncode, 2)
                self.assertFalse((self.root / (field + ".json")).exists())
        per_task = copy.deepcopy(self.after)
        per_task["tasks"][0]["claims"]["actual_cost"] = True
        result = self.run_cli(after=per_task, output=self.root / "task-claim.json")
        self.assertEqual(result.returncode, 2)
        self.assertFalse((self.root / "task-claim.json").exists())

    def test_output_cannot_overwrite_or_use_unsafe_parent(self) -> None:
        output = self.root / "existing.json"
        output.write_text("keep", encoding="utf-8")
        result = self.run_cli(output=output)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(output.read_text(), "keep")

        unsafe = self.root / "unsafe"
        unsafe.mkdir(mode=0o755)
        os.chmod(unsafe, 0o755)
        result = self.run_cli(output=unsafe / "report.json")
        self.assertEqual(result.returncode, 2)
        self.assertFalse((unsafe / "report.json").exists())

    def test_measured_rework_and_unknown_cost_values_are_not_coerced(self) -> None:
        before = copy.deepcopy(self.before)
        after = copy.deepcopy(self.after)
        before["tasks"][0]["quality"]["human_review"].update(
            {"status": "measured", "reviewer": "reviewer-a", "rework_count": 2, "rework_minutes": 15}
        )
        after["tasks"][0]["quality"]["human_review"].update(
            {"status": "measured", "reviewer": "reviewer-b", "rework_count": 1, "rework_minutes": 7}
        )
        report = comparer.compare(before, after)
        item = next(item for item in report["tasks"] if item["task_id"] == "single-file-fix")
        human = item["human_review"]
        self.assertEqual(human["rework_count"], {"before": 2, "after": 1, "delta": -1})
        self.assertEqual(human["rework_minutes"], {"before": 15, "after": 7, "delta": -8})
        self.assertTrue(item["cost"]["unknown"])
        self.assertIsNone(item["cost"]["actual"]["before"])



    def test_p1_negative_inputs_are_rejected(self) -> None:
        def assert_rejected(label: str, mutate) -> None:
            after = copy.deepcopy(self.after)
            mutate(after)
            output = self.root / ("reject-" + label.replace(" ", "-") + ".json")
            result = self.run_cli(after=after, output=output)
            self.assertEqual(result.returncode, 2, f"{label}: {result.stdout}{result.stderr}")
            self.assertFalse(output.exists(), label)

        human = lambda task: task["quality"]["human_review"]
        assert_rejected("not-measured rework count", lambda r: human(r["tasks"][0]).update({"rework_count": 0}))
        assert_rejected("not-measured rework minutes", lambda r: human(r["tasks"][0]).update({"rework_minutes": 0}))
        assert_rejected("not-measured reviewer", lambda r: human(r["tasks"][0]).update({"reviewer": "someone"}))
        assert_rejected("measured no reviewer", lambda r: human(r["tasks"][0]).update(
            {"status": "measured", "rework_count": 1, "rework_minutes": 1}
        ))
        assert_rejected("measured empty reviewer", lambda r: human(r["tasks"][0]).update(
            {"status": "measured", "reviewer": "", "rework_count": 1, "rework_minutes": 1}
        ))
        assert_rejected("measured negative count", lambda r: human(r["tasks"][0]).update(
            {"status": "measured", "reviewer": "r", "rework_count": -1, "rework_minutes": 1}
        ))
        assert_rejected("measured bool count", lambda r: human(r["tasks"][0]).update(
            {"status": "measured", "reviewer": "r", "rework_count": True, "rework_minutes": 1}
        ))
        assert_rejected("top cost actual", lambda r: r["cost"].update({"actual": 0}))
        assert_rejected("top cost unknown", lambda r: r["cost"].update({"unknown": False}))
        assert_rejected("task cost estimated", lambda r: r["tasks"][0]["cost"].update({"estimated": 0}))
        assert_rejected("task cost unknown", lambda r: r["tasks"][0]["cost"].update({"unknown": False}))
        assert_rejected("task success cost", lambda r: r["tasks"][0]["cost"].update(
            {"success_cost_per_pass": 1}
        ))
        assert_rejected("top exit missing", lambda r: r.pop("exit_code"))
        assert_rejected("top exit bool", lambda r: r.update({"exit_code": True}))
        assert_rejected("top exit string", lambda r: r.update({"exit_code": "0"}))
        assert_rejected("task exit missing", lambda r: r["tasks"][0].pop("exit_code"))
        assert_rejected("task exit bool", lambda r: r["tasks"][0].update({"exit_code": False}))
        assert_rejected("task exit string", lambda r: r["tasks"][0].update({"exit_code": "0"}))
        assert_rejected("functional test ok non-bool", lambda r: r["tasks"][0]["quality"]["functional_tests"][0].update(
            {"ok": 1}
        ))
        assert_rejected("functional test exit bool", lambda r: r["tasks"][0]["quality"]["functional_tests"][0].update(
            {"exit_code": False}
        ))
        assert_rejected("counts missing", lambda r: r.pop("task_counts"))
        assert_rejected("counts mismatch", lambda r: r["task_counts"].update({"success": 0}))
        assert_rejected("top exit all-pass mismatch", lambda r: r.update({"exit_code": 4}))
        assert_rejected("usage non-synthetic", lambda r: r["tasks"][0]["usage"].update(
            {"synthetic": False}
        ))
        assert_rejected("top exit zero on failure", lambda r: (
            r["tasks"][0].update({"exit_code": 1}),
            r["tasks"][0]["quality"].update({"status": "failed", "final_files_ok": False}),
            r["task_counts"].update({"success": 1, "failed": 1}),
        ))

if __name__ == "__main__":
    unittest.main(verbosity=2)
