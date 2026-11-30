#!/usr/bin/env python3
"""Bind an operator-reviewed provider billing receipt to one baseline report, offline."""
from __future__ import annotations

import argparse
import re
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Sequence

from compare_baselines import OutputError, publish
from harness_baseline import (
    BaselineError, FIXED_TASK_IDS, MODEL_ID, PROVIDER_ID, REAL_ENDPOINT, _approved_account_limit, _decode_json, _read_bounded_file,
    sha256_bytes,
)

RECEIPT_FIELDS = {
    "schema_version", "report_sha256", "plan_sha256", "billing_evidence_sha256",
    "currency", "billed_micros", "window_start", "window_end", "exclusive_to_run",
}
DIGEST = re.compile(r"[a-f0-9]{64}")
MAX_BILLED_MICROS = 10**15


def require(condition: bool, why: str) -> None:
    if not condition:
        raise BaselineError(why)


def digest(value: Any) -> bool:
    return isinstance(value, str) and DIGEST.fullmatch(value) is not None


def utc(value: Any) -> datetime:
    require(isinstance(value, str) and re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z", value) is not None,
            "timestamps must be UTC seconds (YYYY-MM-DDTHH:MM:SSZ)")
    try:
        return datetime.fromisoformat(value[:-1]).replace(tzinfo=timezone.utc)
    except ValueError as exc:
        raise BaselineError("invalid UTC timestamp") from exc


def _request_counts(usage: Any) -> dict[str, Any]:
    require(isinstance(usage, dict) and usage.get("source") == "core_budget_journal"
            and usage.get("synthetic") is False, "report lacks real-path budget evidence")
    fields = ("completed_requests", "failed_attempts", "not_sent_requests", "unsettled_requests")
    counts = {key: usage.get(key) for key in ("requests", *fields)}
    if counts["requests"] is None:
        require(all(n is None for n in counts.values()), "inconsistent partial journal")
    else:
        require(all(type(n) is int and n >= 0 for n in counts.values()), "invalid request outcome counts")
        require(counts["requests"] == sum(counts[key] for key in fields),
                "request outcomes do not account for all admissions")
    return counts


def _possibly_sent_tasks(report: dict[str, Any]) -> list[str]:
    tasks, execution = report.get("tasks"), report.get("suite_execution")
    require(isinstance(tasks, list) and isinstance(execution, dict), "partial suite has no bound task journal")
    selected = execution.get("selected_task_ids")
    require(isinstance(selected, list) and selected and all(isinstance(k, str) and k in FIXED_TASK_IDS for k in selected)
            and len(set(selected)) == len(selected) and len(tasks) <= len(selected), "invalid selected task list")
    index = len(tasks)
    unreported = execution.get("unreported_attempt")
    if unreported is not None:
        require(isinstance(unreported, dict) and index < len(selected) and unreported.get("task_id") == selected[index],
                "unreported task conflicts with recorded tasks")
        index += 1
    require(execution.get("not_started_task_ids") == selected[index:], "unstarted tasks conflict with recorded tasks")
    possibly_sent = []
    for task_id, task in zip(selected, tasks):
        require(isinstance(task, dict) and task.get("task_id") == task_id
                and all(task.get(k) == report[k] for k in ("schema_version", "mode", "suite_id", "plan_sha256", "endpoint")),
                "task journal does not bind to this report and plan")
        claims = task.get("claims")
        require(isinstance(claims, dict) and claims.get("real_account_used") is False,
                "task real-account claim conflicts with the suite")
        usage = task.get("usage")
        counts = _request_counts(usage)
        if counts["requests"] is None:
            continue
        require(usage.get("evidence_status") == "observed" and counts["completed_requests"] == 0,
                "task journal lacks consistent request evidence")
        if counts["failed_attempts"] + counts["unsettled_requests"] > 0:
            possibly_sent.append(task_id)
    return possibly_sent


def request_evidence(used: Any, usage: Any, report: dict[str, Any]) -> dict[str, Any]:
    require(type(used) is bool, "missing real-account claim")
    counts = _request_counts(usage)
    if counts["requests"] is None:
        # Keep suite totals unknown even if some task journals are readable.
        if used:
            return {"status": "response_confirmed_journal_partial", **counts}
        task_ids = _possibly_sent_tasks(report)
        require(bool(task_ids), "partial journal has no confirmed or possibly sent request")
        return {"status": "possibly_sent_journal_partial", **counts, "possibly_sent_task_ids": task_ids}
    require(used == (counts["completed_requests"] > 0), "real-account claim conflicts with response evidence")
    require(used or counts["failed_attempts"] + counts["unsettled_requests"] > 0, "no confirmed or possibly sent request")
    return {"status": "response_confirmed" if used else "possibly_sent", **counts}


def account_limit_comparison(report: dict[str, Any], cost: dict[str, Any], currency: str, billed: int) -> dict[str, Any]:
    value = report.get("account_limit_attestation")
    require(report.get("account_limit_verified_by_runner", False) is False,
            "runner cannot verify a provider-side limit")
    if value is None:
        return {"status": "not_attested", "limit_micros": None, "delta_micros": None,
                "account_limit_evidence_sha256": None, "account_limit_verified_by_runner": False}
    limit = _approved_account_limit(value, currency=currency, planned_upper=cost.get("planned_upper_micros"),
                                    ceiling=cost.get("max_estimated_micros"))
    delta = billed - limit["limit_micros"]
    return {
        "status": "above_limit" if delta > 0 else "below_limit" if delta < 0 else "at_limit",
        "limit_micros": limit["limit_micros"],
        "delta_micros": delta,
        "account_limit_evidence_sha256": limit["evidence_sha256"],
        "account_limit_verified_by_runner": False,
    }


def reconcile(report_raw: bytes, receipt_raw: bytes, reviewed_receipt_sha256: str) -> dict[str, Any]:
    receipt_sha256 = sha256_bytes(receipt_raw)
    require(digest(reviewed_receipt_sha256) and reviewed_receipt_sha256 == receipt_sha256,
            "billing receipt differs from the operator-reviewed digest")
    receipt = _decode_json(receipt_raw, "billing receipt")
    require(isinstance(receipt, dict) and set(receipt) == RECEIPT_FIELDS
            and receipt["schema_version"] == "harness-billing-receipt/1", "invalid billing receipt schema")
    report_sha256 = sha256_bytes(report_raw)
    require(receipt["report_sha256"] == report_sha256, "billing receipt does not bind this report")
    require(digest(receipt["billing_evidence_sha256"]), "billing evidence needs a SHA-256 digest")
    report = _decode_json(report_raw, "baseline report")
    require(isinstance(report, dict) and report.get("schema_version") == "harness-baseline/1"
            and report.get("suite_id") == "baseline-v1" and report.get("mode") == "real-provider"
            and report.get("endpoint") == REAL_ENDPOINT
            and report.get("model") == {"provider_id": PROVIDER_ID, "model_id": MODEL_ID},
            "billing receipts require a fixed-suite real-provider report")
    require(digest(report.get("plan_sha256")) and receipt["plan_sha256"] == report["plan_sha256"],
            "billing receipt does not bind the approved plan")
    claims, usage, cost = (report.get(key) for key in ("claims", "usage", "cost"))
    require(isinstance(claims, dict) and claims.get("actual_cost") is False and isinstance(cost, dict)
            and "actual" in cost and cost["actual"] is None and cost.get("unknown") is True,
            "report already claims actual cost or has no explicit unknown cost")
    evidence = request_evidence(claims.get("real_account_used"), usage, report)
    currency = receipt["currency"]
    require(isinstance(currency, str) and re.fullmatch(r"[A-Z]{3}", currency) is not None
            and currency == cost.get("currency"), "billing receipt currency must match approved estimate currency")
    billed = receipt["billed_micros"]
    require(type(billed) is int and 0 <= billed <= MAX_BILLED_MICROS, "billed_micros must be a bounded non-negative integer")
    require(receipt["exclusive_to_run"] is True, "billing window must cover only the bound run")
    start, end = utc(receipt["window_start"]), utc(receipt["window_end"])
    require(start <= utc(report.get("started_at")) <= utc(report.get("finished_at")) < end,
            "billing window does not cover the complete run")
    return {
        "schema_version": "harness-cost-reconciliation/1",
        "source": "operator_reviewed_provider_bill",
        "report_sha256": report_sha256,
        "plan_sha256": report["plan_sha256"],
        "receipt_sha256": receipt_sha256,
        "billing_evidence_sha256": receipt["billing_evidence_sha256"],
        "currency": currency,
        "billed_micros": billed,
        "window_start": receipt["window_start"],
        "window_end": receipt["window_end"],
        "request_evidence": evidence,
        "account_limit_comparison": account_limit_comparison(report, cost, currency, billed),
        "provider_bill_verified_by_tool": False,
        "quality_or_acceptance_changed": False,
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--receipt", type=Path, required=True)
    parser.add_argument("--reviewed-receipt-sha256", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        report = _read_bounded_file(args.report, 4 * 1024 * 1024, "baseline report")
        receipt = _read_bounded_file(args.receipt, 16 * 1024, "billing receipt")
        result = reconcile(report, receipt, args.reviewed_receipt_sha256)
        publish(args.output, result)
    except (BaselineError, OutputError, OSError) as exc:
        print(f"reconcile_baseline_cost: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
