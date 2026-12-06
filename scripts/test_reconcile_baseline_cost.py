from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import reconcile_baseline_cost as reconciliation  # noqa: E402
from harness_baseline import _real_usage_report  # noqa: E402


def encode(value: dict) -> bytes:
    return json.dumps(value, sort_keys=True).encode()


class ReconciliationTests(unittest.TestCase):
    """Inputs are constructed data, never a real provider bill or live result."""

    def setUp(self) -> None:
        self.report = {
            "schema_version": "harness-baseline/1", "suite_id": "baseline-v1", "mode": "real-provider",
            "endpoint": "https://api.deepseek.com", "model": {"provider_id": "deep_seek", "model_id": "deepseek-flash"},
            "started_at": "2026-11-21T00:30:00Z", "finished_at": "2026-11-21T00:30:10Z", "plan_sha256": "a" * 64,
            "claims": {"real_account_used": True, "real_model_quality": False, "actual_cost": False},
            "usage": self.usage_from_journal("completed"),
            "cost": {"currency": "USD", "unknown": True, "actual": None, "estimated": None},
            "exit_code": 4,
        }
        self.receipt = {
            "schema_version": "harness-billing-receipt/1", "plan_sha256": "a" * 64, "billing_evidence_sha256": "b" * 64,
            "report_sha256": reconciliation.sha256_bytes(encode(self.report)), "currency": "USD", "billed_micros": 29,
            "window_start": "2026-11-21T00:30:00Z", "window_end": "2026-11-21T00:30:11Z", "exclusive_to_run": True,
        }

    @staticmethod
    def usage_from_journal(*outcomes):
        events = []
        for index, outcome in enumerate(outcomes):
            request_id = str(index)
            events.append({"type": "budget.admitted", "payload": {"request_id": request_id, "purpose": "main"}})
            if outcome is not None:
                events.append({"type": "budget.settled", "payload": {"request_id": request_id, "status": outcome}})
        return _real_usage_report(events)

    def reconcile(self, report=None, receipt=None):
        report_raw = encode(self.report if report is None else report)
        if receipt is None:
            receipt = {**self.receipt, "report_sha256": reconciliation.sha256_bytes(report_raw)}
        receipt_raw = encode(receipt)
        return reconciliation.reconcile(report_raw, receipt_raw, reconciliation.sha256_bytes(receipt_raw))

    def test_bill_not_inferred_from_success_or_estimate(self) -> None:
        for amount in (0, 29):
            with self.subTest(amount=amount):
                result = self.reconcile(receipt={**self.receipt, "billed_micros": amount})
                self.assertEqual(result["billed_micros"], amount)
                self.assertEqual(result["source"], "operator_reviewed_provider_bill")
                self.assertIs(result["provider_bill_verified_by_tool"], False)
                self.assertIs(result["quality_or_acceptance_changed"], False)
                self.assertEqual(result["report_sha256"], self.receipt["report_sha256"])
                self.assertNotIn("estimated", result)
        self.assertIsNone(self.report["cost"]["actual"])
        self.assertEqual(self.report["exit_code"], 4)

    def report_with_limit(self):
        return {
            **self.report,
            "account_limit_verified_by_runner": False,
            "account_limit_attestation": {"kind": "provider_hard_spend", "scope": "dedicated_run",
                                          "currency": "USD", "limit_micros": 30, "evidence_sha256": "d" * 64},
            "cost": {**self.report["cost"], "max_estimated_micros": 40, "planned_upper_micros": 25},
        }

    def test_reported_bill_is_compared_to_the_attested_limit_not_the_estimate(self) -> None:
        for billed, status, delta in ((0, "below_limit", -30), (29, "below_limit", -1),
                                      (30, "at_limit", 0), (31, "above_limit", 1)):
            with self.subTest(billed=billed):
                report = self.report_with_limit()
                raw = encode(report)
                receipt = {**self.receipt, "billed_micros": billed,
                           "report_sha256": reconciliation.sha256_bytes(raw)}
                sidecar = self.reconcile(report=report, receipt=receipt)
                self.assertEqual(sidecar["billed_micros"], billed)
                self.assertEqual(sidecar["account_limit_comparison"], {
                    "status": status, "limit_micros": 30, "delta_micros": delta,
                    "account_limit_evidence_sha256": "d" * 64, "account_limit_verified_by_runner": False,
                })
                self.assertEqual(encode(report), raw)
                self.assertFalse(sidecar["quality_or_acceptance_changed"])

    def test_legacy_report_keeps_unknown_comparison(self) -> None:
        self.assertEqual(self.reconcile()["account_limit_comparison"], {
            "status": "not_attested", "limit_micros": None, "delta_micros": None,
            "account_limit_evidence_sha256": None, "account_limit_verified_by_runner": False,
        })

    def test_invalid_attestation_or_cost_bounds_cannot_yield_comparison(self) -> None:
        report = self.report_with_limit()
        attestation, cost = report["account_limit_attestation"], report["cost"]
        bad = [{"account_limit_attestation": {**attestation, k: v}} for k, v in (
            ("kind", "soft_warning"), ("scope", "shared_account"), ("currency", "CNY"), ("limit_micros", True),
            ("limit_micros", 24), ("limit_micros", 41), ("evidence_sha256", "not a digest"), ("extra", 0),
        )]
        bad += [{"cost": {**cost, k: v}} for k, v in (
            ("planned_upper_micros", None), ("planned_upper_micros", -1), ("max_estimated_micros", 10**15+1),
        )]
        bad += [{"account_limit_verified_by_runner": True}, {"account_limit_attestation": []}]
        for change in bad:
            with self.subTest(change=change), self.assertRaises(reconciliation.BaselineError):
                self.reconcile(report={**report, **change})

    def test_failed_or_unsettled_requests_allow_attributed_bill_without_quality_claim(self) -> None:
        for outcome in ("failed", None):
            with self.subTest(outcome=outcome):
                usage = self.usage_from_journal("not_sent", outcome)
                report = {**self.report, "usage": usage,
                          "claims": {**self.report["claims"], "real_account_used": False}}
                result = self.reconcile(report=report)
                self.assertEqual(result["request_evidence"]["status"], "possibly_sent")
                self.assertEqual(result["request_evidence"]["not_sent_requests"], 1)
                self.assertEqual(result["request_evidence"]["failed_attempts" if outcome else "unsettled_requests"], 1)
                self.assertFalse(result["quality_or_acceptance_changed"])
                self.assertFalse(report["claims"]["real_account_used"])
                self.assertEqual(report["exit_code"], 4)

    def test_definitely_not_sent_or_invalid_partition_does_not_qualify(self) -> None:
        not_sent = self.usage_from_journal("not_sent")
        failed = self.usage_from_journal("failed")
        for usage in (not_sent, _real_usage_report(None), self.usage_from_journal(),
                      {**failed, "requests": 2}, {**failed, "failed_attempts": True},
                      {**failed, "unsettled_requests": None}, {**failed, "synthetic": True}):
            with self.subTest(usage=usage), self.assertRaises(reconciliation.BaselineError):
                self.reconcile(report={**self.report, "usage": usage,
                                       "claims": {**self.report["claims"], "real_account_used": False}})

    def partial_without_confirmed_response(self, *outcomes):
        report = {**self.report, "usage": _real_usage_report(None), "exit_code": 5,
                  "claims": {**self.report["claims"], "real_account_used": False},
                  "suite_execution": {"selected_task_ids": ["single-file-fix", "cross-file-edit"],
                                      "not_started_task_ids": [], "stop_reason": "task_report_unavailable",
                                      "unreported_attempt": {"task_id": "cross-file-edit", "error_type": "OSError"}}}
        task = {key: report[key] for key in ("schema_version", "mode", "suite_id", "plan_sha256", "endpoint", "claims")}
        task.update(task_id="single-file-fix", usage=self.usage_from_journal(*outcomes))
        return {**report, "tasks": [task]}

    def test_unreported_attempt_does_not_hide_positive_task_journal(self) -> None:
        for outcome in ("failed", None):
            with self.subTest(outcome=outcome):
                report = self.partial_without_confirmed_response("not_sent", outcome)
                raw = encode(report)
                sidecar = self.reconcile(report=report)
                self.assertEqual(sidecar["request_evidence"], {
                    "status": "possibly_sent_journal_partial", "requests": None, "completed_requests": None,
                    "failed_attempts": None, "not_sent_requests": None, "unsettled_requests": None,
                    "possibly_sent_task_ids": ["single-file-fix"],
                })
                self.assertEqual(sidecar["billed_micros"], 29)
                self.assertFalse(sidecar["quality_or_acceptance_changed"])
                self.assertEqual(encode(report), raw)

    def test_partial_report_rejects_aborted_only_or_unbound_task_evidence(self) -> None:
        report = self.partial_without_confirmed_response("failed")
        task = report["tasks"][0]
        cases = [self.partial_without_confirmed_response("not_sent"), {**report, "tasks": []},
                 {**report, "tasks": [task, task]}, self.partial_without_confirmed_response("completed"),
                 {**report, "suite_execution": {**report["suite_execution"], "not_started_task_ids": [task["task_id"]]}}]
        cases += [{**report, "tasks": [{**task, k: v}]} for k, v in (
            ("task_id", "cross-file-edit"), ("plan_sha256", "f" * 64), ("mode", "simulated-real-path"),
            ("usage", {**task["usage"], "synthetic": True}), ("usage", {**task["usage"], "requests": 0}),
            ("usage", {**task["usage"], "evidence_status": "invalid"}),
        )]
        for candidate in cases:
            with self.subTest(candidate=candidate), self.assertRaises(reconciliation.BaselineError):
                self.reconcile(report=candidate)

    def test_confirmed_response_with_partial_journal_is_not_presented_as_complete(self) -> None:
        usage = _real_usage_report(None)
        result = self.reconcile(report={**self.report, "usage": usage})
        self.assertEqual(result["request_evidence"]["status"], "response_confirmed_journal_partial")
        self.assertIsNone(result["request_evidence"]["requests"])

    def test_rejects_real_path_fixture_and_wrong_report_source(self) -> None:
        for change in ({"mode": "simulated-real-path"}, {"mode": "loopback-functional"},
                       {"endpoint": "http://127.0.0.1:1234"}, {"model": {"provider_id": "elsewhere"}},
                       {"claims": {**self.report["claims"], "real_account_used": False}},
                       {"claims": {**self.report["claims"], "actual_cost": True}},
                       {"usage": {**self.report["usage"], "synthetic": True}},
                       {"cost": {**self.report["cost"], "actual": 0}}):
            with self.subTest(change=change), self.assertRaises(reconciliation.BaselineError):
                self.reconcile(report={**self.report, **change})

    def test_rejects_ambiguous_or_mismatched_receipt(self) -> None:
        for change in ({"currency": "CNY"}, {"billed_micros": True}, {"billed_micros": -1}, {"billed_micros": 1.0},
                       {"billed_micros": None}, {"billed_micros": 10**15 + 1}, {"actual": 0},
                       {"exclusive_to_run": False}, {"plan_sha256": "c" * 64}, {"billing_evidence_sha256": "bad"},
                       {"window_start": "2026-11-21T00:30:01Z"}, {"window_end": "2026-11-21T00:30:10Z"},
                       {"window_end": "2026-11-31T00:30:11Z"}, {"report_sha256": "e" * 64}):
            with self.subTest(change=change), self.assertRaises(reconciliation.BaselineError):
                self.reconcile(receipt={**self.receipt, **change})
        with self.assertRaisesRegex(reconciliation.BaselineError, "operator-reviewed digest"):
            reconciliation.reconcile(encode(self.report), encode(self.receipt), "1" * 64)
        receipt_raw = encode(self.receipt).replace(b'"billed_micros": 29', b'"billed_micros": 0, "billed_micros": 29')
        with self.assertRaisesRegex(reconciliation.BaselineError, "duplicate field"):
            reconciliation.reconcile(encode(self.report), receipt_raw, reconciliation.sha256_bytes(receipt_raw))

    @unittest.skipUnless(hasattr(os, "O_NOFOLLOW") and os.name == "posix", "publication requires POSIX no-follow reads")
    def test_cli_preserves_inputs_and_refuses_replacements(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="baseline-billing-"))
        self.addCleanup(shutil.rmtree, root)
        report, receipt, output = [root / name for name in ("report.json", "receipt.json", "cost.json")]
        report_raw = encode(self.report_with_limit())
        receipt_raw = encode({**self.receipt, "report_sha256": reconciliation.sha256_bytes(report_raw), "billed_micros": 31})
        report.write_bytes(report_raw)
        receipt.write_bytes(receipt_raw)
        args = ["--report", str(report), "--receipt", str(receipt), "--output", str(output),
                "--reviewed-receipt-sha256", reconciliation.sha256_bytes(receipt_raw)]
        with (mock.patch("subprocess.Popen", side_effect=AssertionError("started a process")),
              mock.patch("socket.socket", side_effect=AssertionError("called network")),
              contextlib.redirect_stderr(io.StringIO())):
            self.assertEqual(reconciliation.main(args), 0)
            published = output.read_bytes()
            self.assertEqual(json.loads(published)["account_limit_comparison"]["status"], "above_limit")
            self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
            self.assertEqual(reconciliation.main(args), 2)
            self.assertEqual(output.read_bytes(), published)
            self.assertEqual(report.read_bytes(), report_raw)
            self.assertEqual(receipt.read_bytes(), receipt_raw)
            alias = root / "alias.json"
            alias.symlink_to(receipt.name)
            args[3] = str(alias)
            args[5] = str(root / "must-not-exist.json")
            self.assertEqual(reconciliation.main(args), 2)
            self.assertFalse((root / "must-not-exist.json").exists())


if __name__ == "__main__":
    unittest.main()
