#!/usr/bin/env python3
"""Compare two loopback-functional harness baseline reports.

This tool is deliberately a *functional* comparison.  It never claims real
model quality, real account usage, token billing, or actual cost; both input
reports must explicitly carry those claims as false.  The only timing figure is
loopback wall time from the two frozen reports.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import stat
import sys
from pathlib import Path
from typing import Any

SCHEMA = "harness-baseline/1"
COMPARISON_SCHEMA = "harness-comparison/1"
MODE = "loopback-functional"
EXIT_OK = 0
EXIT_INPUT = 2
EXIT_REGRESSION = 4
REAL_MODEL = {
    "quality": "not_measured",
    "actual_cost": "not_measured",
    "reason": "loopback inputs; explicit authorization and credentials are required",
}


class InputError(Exception):
    """The input report is missing required evidence or is not comparable."""


class OutputError(Exception):
    """The output path is unsafe, already occupied, or cannot be published."""


def _require(condition: bool, message: str) -> None:
    if not condition:
        raise InputError(message)


def _schema(report: dict[str, Any]) -> str:
    declared = report.get("schema_version")
    if declared is None:
        declared = report.get("schema")
    _require(declared == SCHEMA, f"expected schema {SCHEMA!r}, got {declared!r}")
    if "schema" in report and report["schema"] != declared:
        raise InputError("conflicting schema and schema_version fields")
    return str(declared)


def _false_claims(report: dict[str, Any], label: str) -> None:
    claims = report.get("claims")
    _require(isinstance(claims, dict), f"{label}: missing claims object")
    for name in ("real_model_quality", "actual_cost", "real_account_used"):
        _require(
            claims.get(name) is False,
            f"{label}: claims.{name} must be false for loopback comparison",
        )


def _task_ids(report: dict[str, Any], label: str) -> list[str]:
    tasks = report.get("tasks")
    _require(isinstance(tasks, list) and tasks, f"{label}: missing non-empty tasks")
    ids: list[str] = []
    for index, task in enumerate(tasks):
        _require(isinstance(task, dict), f"{label}: task {index} is not an object")
        task_id = task.get("task_id")
        _require(isinstance(task_id, str) and task_id, f"{label}: task {index} has no task_id")
        if task_id in ids:
            raise InputError(f"{label}: duplicate task_id {task_id!r}")
        ids.append(task_id)
    return ids


def _int_field(value: Any, label: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise InputError(f"{label} must be a non-negative integer")
    return value


def _number(value: Any) -> int | float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return value


def _delta(before: Any, after: Any) -> int | float | None:
    b = _number(before)
    a = _number(after)
    if b is None or a is None:
        return None
    return a - b


def _percent(before: Any, after: Any) -> float | None:
    b = _number(before)
    a = _number(after)
    if b is None or a is None or b == 0:
        return None
    return round(((a - b) / b) * 100.0, 2)


def _nonnegative_number(value: Any, label: str) -> int | float:
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value < 0:
        raise InputError(f"{label} must be a non-negative number")
    return value


def _human_review_shape(human: dict[str, Any], label: str) -> None:
    status = human.get("status")
    _require(status in {"not_measured", "measured"}, f"{label}.status must be not_measured or measured")
    if status == "not_measured":
        _require(human.get("reviewer") is None, f"{label}.reviewer must be null when not_measured")
        _require(human.get("rework_count") is None, f"{label}.rework_count must be null when not_measured")
        _require(human.get("rework_minutes") is None, f"{label}.rework_minutes must be null when not_measured")
    else:
        reviewer = human.get("reviewer")
        _require(isinstance(reviewer, str) and reviewer.strip() != "", f"{label}.reviewer must be non-empty when measured")
        _nonnegative_number(human.get("rework_count"), f"{label}.rework_count")
        _nonnegative_number(human.get("rework_minutes"), f"{label}.rework_minutes")


def _cost_shape(cost: Any, label: str) -> dict[str, Any]:
    _require(isinstance(cost, dict), f"{label}: missing cost")
    _require(cost.get("unknown") is True, f"{label}.unknown must be true for loopback")
    for field in ("actual", "estimated", "success_cost_per_pass"):
        _require(field in cost, f"{label}.{field} is missing")
        _require(cost[field] is None, f"{label}.{field} must be null for loopback")
    return cost


def _quality(task: dict[str, Any], label: str) -> dict[str, Any]:
    quality = task.get("quality")
    _require(isinstance(quality, dict), f"{label}: missing quality")
    status = quality.get("status")
    _require(isinstance(status, str) and status, f"{label}: quality.status is missing")
    final_ok = quality.get("final_files_ok")
    _require(isinstance(final_ok, bool), f"{label}: quality.final_files_ok is missing")
    tests = quality.get("functional_tests")
    _require(isinstance(tests, list), f"{label}: quality.functional_tests is missing")
    for index, test in enumerate(tests):
        _require(isinstance(test, dict), f"{label}: functional test {index} is not an object")
        _require(isinstance(test.get("ok"), bool), f"{label}: functional test {index}.ok must be boolean")
        _require(
            isinstance(test.get("exit_code"), int) and not isinstance(test.get("exit_code"), bool),
            f"{label}: functional test {index}.exit_code must be an integer",
        )
    human = quality.get("human_review")
    _require(isinstance(human, dict), f"{label}: quality.human_review is missing")
    _human_review_shape(human, f"{label}: quality.human_review")
    unexpected = quality.get("unexpected_files")
    _require(isinstance(unexpected, list), f"{label}: quality.unexpected_files is missing")
    return quality


def _task(task: dict[str, Any], label: str) -> dict[str, Any]:
    _require(task.get("task_id") is not None, f"{label}: missing task_id")
    _quality(task, label)
    _int_field(task.get("exit_code"), f"{label}: exit_code")
    _require("total_elapsed_ms" in task, f"{label}: missing total_elapsed_ms")
    _int_field(task["total_elapsed_ms"], f"{label}: total_elapsed_ms")
    usage = task.get("usage")
    _require(isinstance(usage, dict), f"{label}: missing usage")
    _require(usage.get("synthetic") is True, f"{label}: usage.synthetic must be true")
    totals = usage.get("totals")
    _require(isinstance(totals, (dict, type(None))), f"{label}: usage.totals is invalid")
    _cost_shape(task.get("cost"), f"{label}: cost")
    loopback = task.get("loopback")
    _require(isinstance(loopback, dict), f"{label}: missing loopback object")
    _int_field(loopback.get("requests"), f"{label}: loopback.requests")
    _int_field(task.get("approvals"), f"{label}: approvals")
    if "claims" in task:
        _false_claims(task, label)
    return task


def _tests_passed(tests: list[dict[str, Any]]) -> bool:
    return bool(tests) and all(test["ok"] is True and test["exit_code"] == 0 for test in tests)


def _passed(task: dict[str, Any]) -> bool:
    quality = task["quality"]
    return (
        task["exit_code"] == 0
        and quality["status"] == "passed"
        and quality["final_files_ok"] is True
        and _tests_passed(quality["functional_tests"])
    )


def _validate_consistency(report: dict[str, Any], label: str) -> None:
    tasks = report["tasks"]
    counts = report.get("task_counts")
    _require(isinstance(counts, dict), f"{label}: missing task_counts")
    success = sum(1 for task in tasks if _passed(task))
    failed = len(tasks) - success
    expected = {"total": len(tasks), "success": success, "failed": failed}
    for field in ("total", "success", "failed"):
        _require(field in counts, f"{label}: task_counts.{field} is missing")
        _int_field(counts[field], f"{label}: task_counts.{field}")
        _require(counts[field] == expected[field], f"{label}: task_counts.{field} mismatch")
    top_exit = _int_field(report.get("exit_code"), f"{label}: exit_code")
    if expected["failed"] == 0:
        _require(top_exit == 0, f"{label}: top-level exit_code must be 0 when all tasks pass")
    else:
        _require(top_exit != 0, f"{label}: top-level exit_code must be non-zero when a task fails")


def _read_report(path: Path, label: str) -> Any:
    try:
        with path.open("r", encoding="utf-8") as handle:
            return json.load(handle)
    except FileNotFoundError as exc:
        raise InputError(f"{label}: input does not exist: {path}") from exc
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise InputError(f"{label}: cannot read JSON: {exc}") from exc


def _validate_report(report: Any, label: str) -> list[str]:
    _require(isinstance(report, dict), f"{label}: report root must be an object")
    _schema(report)
    _require(report.get("mode") == MODE, f"{label}: expected mode {MODE!r}")
    _require(isinstance(report.get("suite_id"), str) and report["suite_id"], f"{label}: missing suite_id")
    digest = report.get("manifest_sha256")
    _require(isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest) is not None,
             f"{label}: manifest_sha256 must be a lowercase SHA-256 digest")
    _false_claims(report, label)
    _cost_shape(report.get("cost"), f"{label}: cost")
    _int_field(report.get("total_elapsed_ms"), f"{label}: total_elapsed_ms")
    _require(isinstance(report.get("environment"), dict), f"{label}: missing environment")
    ids = _task_ids(report, label)
    for index, task in enumerate(report["tasks"]):
        if "schema_version" in task and task["schema_version"] != SCHEMA:
            raise InputError(f"{label}: task {index} schema_version mismatch")
        if "schema" in task and task["schema"] != SCHEMA:
            raise InputError(f"{label}: task {index} schema mismatch")
        if "mode" in task and task["mode"] != MODE:
            raise InputError(f"{label}: task {index} mode mismatch")
        if "suite_id" in task and task["suite_id"] != report["suite_id"]:
            raise InputError(f"{label}: task {index} suite_id mismatch")
        _task(task, f"{label}: task {index}")
    _validate_consistency(report, label)
    return ids


def _before_after(before: Any, after: Any, delta: bool = True) -> dict[str, Any]:
    value = {"before": before, "after": after}
    if delta:
        value["delta"] = _delta(before, after)
    return value


def _usage_values(task: dict[str, Any]) -> dict[str, Any]:
    usage = task["usage"]
    totals = usage.get("totals") or {}
    return {
        "synthetic": usage.get("synthetic"),
        "totals": {
            field: totals.get(field)
            for field in ("prompt_tokens", "completion_tokens", "total_tokens")
        },
    }


def _usage(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    b = _usage_values(before)
    a = _usage_values(after)
    return {
        "synthetic": {"before": b["synthetic"], "after": a["synthetic"]},
        "totals": {
            field: _before_after(b["totals"][field], a["totals"][field])
            for field in ("prompt_tokens", "completion_tokens", "total_tokens")
        },
        "billing": "not_measured",
    }


def _human_review(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    bh = before["quality"]["human_review"]
    ah = after["quality"]["human_review"]
    return {
        "status": {"before": bh.get("status"), "after": ah.get("status")},
        "reviewer": {"before": bh.get("reviewer"), "after": ah.get("reviewer")},
        "rework_count": _before_after(bh.get("rework_count"), ah.get("rework_count")),
        "rework_minutes": _before_after(bh.get("rework_minutes"), ah.get("rework_minutes")),
        "note": "null/not_measured is preserved; zero rework is never inferred",
    }


def _cost(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    bc = before["cost"]
    ac = after["cost"]
    fields = ("actual", "estimated", "success_cost_per_pass")
    result: dict[str, Any] = {
        "currency": bc.get("currency") if bc.get("currency") == ac.get("currency") else None,
        "unknown": True,
        "reason": "loopback fixtures have no price table or account bill",
    }
    for field in fields:
        result[field] = _before_after(bc.get(field), ac.get(field))
    return result


def _task_comparison(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    bq = before["quality"]
    aq = after["quality"]
    b_requests = before["loopback"]["requests"]
    a_requests = after["loopback"]["requests"]
    b_unexpected = bq["unexpected_files"]
    a_unexpected = aq["unexpected_files"]
    b_elapsed = before["total_elapsed_ms"]
    a_elapsed = after["total_elapsed_ms"]
    return {
        "task_id": before["task_id"],
        "quality": {
            "status": {"before": bq["status"], "after": aq["status"]},
            "final_files_ok": {"before": bq["final_files_ok"], "after": aq["final_files_ok"]},
            "functional_tests": {
                "before": {
                    "count": len(bq["functional_tests"]),
                    "all_ok": _tests_passed(bq["functional_tests"]),
                },
                "after": {
                    "count": len(aq["functional_tests"]),
                    "all_ok": _tests_passed(aq["functional_tests"]),
                },
                "delta_count": len(aq["functional_tests"]) - len(bq["functional_tests"]),
            },
        },
        "elapsed_ms": {
            "before": b_elapsed,
            "after": a_elapsed,
            "delta": a_elapsed - b_elapsed,
            "percent_change": _percent(b_elapsed, a_elapsed),
            "basis": "loopback wall time; not real-model latency",
        },
        "requests": {
            "before": b_requests,
            "after": a_requests,
            "delta": a_requests - b_requests,
        },
        "approvals": {
            "before": before["approvals"],
            "after": after["approvals"],
            "delta": after["approvals"] - before["approvals"],
        },
        "unexpected_files": {
            "before": b_unexpected,
            "after": a_unexpected,
            "delta_count": len(a_unexpected) - len(b_unexpected),
        },
        "usage": _usage(before, after),
        "human_review": _human_review(before, after),
        "cost": _cost(before, after),
    }


def _environment(report: dict[str, Any]) -> dict[str, Any]:
    environment = report["environment"]
    return {
        "head": environment.get("head"),
        "dirty": environment.get("dirty"),
    }


def compare(before: dict[str, Any], after: dict[str, Any]) -> dict[str, Any]:
    before_ids = _validate_report(before, "before")
    after_ids = _validate_report(after, "after")
    _require(before["suite_id"] == after["suite_id"], "suite_id mismatch")
    _require(before["manifest_sha256"] == after["manifest_sha256"], "manifest_sha256 mismatch")
    _require(set(before_ids) == set(after_ids), "task id sets differ")
    before_tasks = {task["task_id"]: task for task in before["tasks"]}
    after_tasks = {task["task_id"]: task for task in after["tasks"]}
    ids = sorted(before_tasks)
    tasks = [
        _task_comparison(before_tasks[task_id], after_tasks[task_id])
        for task_id in ids
    ]
    all_before = before.get("exit_code", 0) == 0 and all(
        _passed(task) for task in before["tasks"]
    )
    all_after = after.get("exit_code", 0) == 0 and all(
        _passed(task) for task in after["tasks"]
    )
    suite = {
        "suite_id": before["suite_id"],
        "task_ids": ids,
        "elapsed_ms": {
            "before": before["total_elapsed_ms"],
            "after": after["total_elapsed_ms"],
            "delta": after["total_elapsed_ms"] - before["total_elapsed_ms"],
            "percent_change": _percent(before["total_elapsed_ms"], after["total_elapsed_ms"]),
            "basis": "loopback wall time; not real-model latency",
        },
    }
    return {
        "schema_version": COMPARISON_SCHEMA,
        "mode": MODE,
        "suite_id": before["suite_id"],
        "real_model": dict(REAL_MODEL),
        "before": {
            "path": None,
            "environment": _environment(before),
            "total_elapsed_ms": before["total_elapsed_ms"],
            "task_counts": before.get("task_counts"),
        },
        "after": {
            "path": None,
            "environment": _environment(after),
            "total_elapsed_ms": after["total_elapsed_ms"],
            "task_counts": after.get("task_counts"),
        },
        "suite": suite,
        "tasks": tasks,
        "summary": {
            "all_before_passed": all_before,
            "all_after_passed": all_after,
            "functional_regression": not (all_before and all_after),
        },
        "limitations": [
            "loopback fixtures only; this is not real model quality",
            "usage is synthetic and is not billing",
            "actual and estimated cost are unknown; no price table or account was used",
        ],
    }


def _check_parent(path: Path) -> None:
    parent = path.parent
    if parent.exists() or parent.is_symlink():
        if parent.is_symlink() or not parent.is_dir():
            raise OutputError("output parent must be a real directory")
        mode = stat.S_IMODE(parent.stat().st_mode)
        if mode & 0o077:
            raise OutputError("existing output parent must not be group/world-accessible")
    else:
        parent.mkdir(parents=True, mode=0o700)
        os.chmod(parent, 0o700)


def publish(output: Path, report: dict[str, Any]) -> None:
    _check_parent(output)
    if os.path.lexists(output):
        raise OutputError("output already exists; refusing to overwrite")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    flags |= getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor = os.open(output, flags, 0o600)
    except FileExistsError as exc:
        raise OutputError("output already exists; refusing to overwrite") from exc
    except OSError as exc:
        raise OutputError(f"cannot create output: {exc}") from exc
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            json.dump(report, handle, ensure_ascii=False, indent=2)
            handle.write("\n")
        os.chmod(output, 0o600)
    except Exception:
        try:
            output.unlink()
        except OSError:
            pass
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args(argv)
    try:
        before = _read_report(args.before, "before")
        after = _read_report(args.after, "after")
        report = compare(before, after)
        report["before"]["path"] = str(args.before)
        report["after"]["path"] = str(args.after)
        publish(args.output, report)
    except (InputError, OutputError) as exc:
        print(f"compare_baselines: {exc}", file=sys.stderr)
        return EXIT_INPUT
    return EXIT_OK if report["summary"]["all_before_passed"] and report["summary"]["all_after_passed"] else EXIT_REGRESSION


if __name__ == "__main__":
    raise SystemExit(main())
