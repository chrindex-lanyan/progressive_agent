#!/usr/bin/env python3
"""Tests for the deterministic loopback baseline runner."""
from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import harness_baseline as baseline  # noqa: E402

MANIFEST = ROOT / "scripts" / "baseline_tasks.json"
CORE = ROOT / "target" / "x86_64-unknown-linux-musl" / "debug" / "progressive-agent"
WEBUI = ROOT / "target" / "x86_64-unknown-linux-musl" / "debug" / "webui"


def _new_output() -> Path:
    return baseline.create_output(str(baseline.ROOT / "tmp" / (baseline.OUTPUT_PREFIX + uuid.uuid4().hex[:8])))


def _env() -> dict[str, str]:
    return {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "PYTHONDONTWRITEBYTECODE": "1",
        "LANG": "C.UTF-8",
    }


def _real_plan() -> dict:
    manifest = baseline.load_manifest(MANIFEST)
    return {
        "version": 1,
        "endpoint": "https://api.deepseek.com",
        "model": {**manifest["model"], "wire_model": "deepseek-flash"},
        "account_ref": "test-account",
        "manifest_sha256": manifest["manifest_sha256"],
        "budgets": {
            "single-file-fix": {"max_requests": 3, "max_tokens": 45_000},
            "cross-file-edit": {"max_requests": 4, "max_tokens": 70_000},
        },
    }


def _priced_plan() -> dict:
    return {**_real_plan(), "version": 2, "pricing": {
        "version": "fixture-price-v2", "currency": "USD", "input_micros_per_million": 1_000_000,
        "output_micros_per_million": 2_500_000, "cached_input_micros_per_million": None,
        "max_estimated_micros": 287_500,
    }}


def _artifact_plan(core: Path, webui: Path) -> dict:
    return {**_priced_plan(), "version": 3, "artifacts": {
        "core_sha256": baseline.sha256_file(core), "webui_sha256": baseline.sha256_file(webui),
    }}


def _executable_plan(core: Path, webui: Path) -> dict:
    return {**_artifact_plan(core, webui), "version": 4, "account_limit": {
        "kind": "provider_hard_spend", "scope": "dedicated_run", "currency": "USD",
        "limit_micros": 287_500, "evidence_sha256": "d" * 64,
    }}


def _approved_plan(path: Path, *, single_task: bool = False):
    manifest = baseline.load_manifest(MANIFEST)
    tasks = manifest["tasks"][:1] if single_task else manifest["tasks"]
    plan = _real_plan()
    plan["endpoint"] = baseline.REAL_ENDPOINT
    plan["budgets"] = {task["id"]: plan["budgets"][task["id"]] for task in tasks}
    raw = json.dumps(plan).encode()
    path.write_bytes(raw)
    return baseline._load_approved_real_plan(path, baseline.sha256_bytes(raw), manifest, tasks)


class UnitTests(unittest.TestCase):
    def test_real_measurements_preserve_failed_pending_and_missing_usage(self) -> None:
        def admitted(key, purpose="main"):
            return {"type": "budget.admitted", "payload": {"request_id": key, "purpose": purpose}}

        def settled(key, status, usage=None):
            return {"type": "budget.settled", "payload": {"request_id": key, "status": status, "usage": usage}}

        complete = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120, "cached_tokens": 10}
        failed_usage = {"prompt_tokens": 4, "completion_tokens": 0, "total_tokens": 4}
        history = [admitted("a"), settled("a", "completed", complete), admitted("b"),
                   settled("b", "failed", failed_usage), admitted("c", "other"), settled("c", "not_sent")]
        measured = baseline._real_measurements(history, 107)
        usage = measured["usage"]
        self.assertFalse(usage["synthetic"])
        self.assertEqual(usage["requests"], 3)
        self.assertEqual(usage["completed_requests"], 1)
        self.assertEqual(usage["failed_attempts"], 1)
        self.assertEqual(usage["not_sent_requests"], 1)
        self.assertEqual(usage["by_purpose"], {"main": 2, "other": 1})
        self.assertEqual(usage["totals"], {"prompt_tokens": 104, "completion_tokens": 20, "total_tokens": 124})
        self.assertEqual(usage["reported_subtotals"]["cached_tokens"], 10)
        self.assertEqual(measured["timing"]["total_elapsed_ms"], 107)
        self.assertIsNone(measured["timing"]["model_wait_ms"])
        self.assertTrue(measured["cost"]["unknown"])
        for key in ("currency", "price_version", "estimated", "actual", "success_cost_per_pass"):
            self.assertIsNone(measured["cost"][key])

        partial = baseline._real_usage_report(history + [admitted("d"), settled("d", "failed"),
                                                        admitted("e"), admitted("f"),
                                                        settled("f", "completed", {"prompt_tokens": 3})])
        self.assertEqual(partial["requests"], 6)
        self.assertEqual(partial["unsettled_requests"], 1)
        self.assertEqual(partial["failed_without_usage"], 1)
        self.assertEqual(partial["missing_usage"], 3)
        self.assertIsNone(partial["totals"])
        self.assertEqual(partial["reported_subtotals"]["prompt_tokens"], 107)
        self.assertIsNone(baseline._real_usage_report([])["totals"])
        self.assertIsNone(baseline._real_usage_report(None)["requests"])
        for impossible in ([settled("a", "completed", complete)], [admitted("a"), admitted("a")],
                           history + [settled("a", "completed", complete)],
                           [admitted("a"), settled("a", "not_sent", complete)]):
            with self.subTest(impossible=impossible):
                invalid = baseline._real_usage_report(impossible)
                self.assertEqual(invalid["evidence_status"], "invalid")
                self.assertIsNone(invalid["requests"])
                self.assertIsNone(invalid["totals"])

    def test_real_core_config_uses_only_approved_endpoint_budget_and_key(self) -> None:
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        plan = _approved_plan(output / "plan.json")
        key = "synthetic-plan-token"
        env = {baseline.REAL_ACCOUNT_REF_ENV: "test-account", baseline.PROVIDER_KEY_ENV: key,
               "DEEPSEEK_API_KEY": "ambient-secret", "HTTPS_PROXY": "http://127.0.0.1:1"}
        for task_id, limits in plan.budgets.items():
            config, base, core_env = baseline._prepare_real_core(output / task_id, WEBUI, plan, task_id, env)
            text = config.read_text()
            parsed = tomllib.loads(text)
            self.assertEqual(parsed["runtime"]["cumulative"], dict(limits))
            self.assertEqual(parsed["runtime"]["model_retry_limit"], 0)
            self.assertNotIn("ai_approval", parsed["runtime"])
            providers = parsed["catalog"]["providers"]
            self.assertEqual(set(providers), {"deep_seek"})
            provider = providers["deep_seek"]
            self.assertEqual(provider["base_url"], "https://api.deepseek.com")
            self.assertEqual(provider["api_key_env"], baseline.PROVIDER_KEY_ENV)
            self.assertNotIn("plugin", provider)
            self.assertNotIn("proxy", provider)
            self.assertEqual(set(provider["models"]), {"deepseek-flash"})
            self.assertEqual(provider["models"]["deepseek-flash"]["wire_model"], "deepseek-flash")
            self.assertNotIn(baseline.PROVIDER_KEY_ENV, parsed["ingress"]["env_allowlist"])
            self.assertEqual(core_env, {**base, baseline.PROVIDER_KEY_ENV: key})
            for value in (key, "ambient-secret", "test-account"):
                self.assertNotIn(value, text)
        summary = plan.preflight_summary()
        summary["budgets"]["single-file-fix"]["max_requests"] = 99
        self.assertEqual(plan.budgets["single-file-fix"]["max_requests"], 3)

    def test_real_core_config_rejects_out_of_scope_before_creating_files(self) -> None:
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        plan = _approved_plan(output / "plan.json", single_task=True)
        dest = output / "should-not-exist"
        env = mock.Mock(spec=dict)
        env.get.return_value = "wrong-account"
        with self.assertRaisesRegex(baseline.BaselineError, "task is not authorized"):
            baseline._prepare_real_core(dest, WEBUI, plan, "cross-file-edit", env)
        env.get.assert_not_called()
        with self.assertRaisesRegex(baseline.BaselineError, "account reference"):
            baseline._prepare_real_core(dest, WEBUI, plan, "single-file-fix", env)
        env.get.assert_called_once_with(baseline.REAL_ACCOUNT_REF_ENV)
        for key in ("", " padded ", "\0", "\r\nabc", "x" * 1025):
            with self.subTest(key_length=len(key)), self.assertRaisesRegex(baseline.BaselineError, "valid bearer value"):
                baseline._prepare_real_core(dest, WEBUI, plan, "single-file-fix", {
                    baseline.REAL_ACCOUNT_REF_ENV: "test-account", baseline.PROVIDER_KEY_ENV: key,
                    "DEEPSEEK_API_KEY": "not-a-fallback",
                })
        with self.assertRaisesRegex(baseline.BaselineError, "frozen budget"):
            baseline.write_core_config(dest, WEBUI, real_plan=plan, task_id="single-file-fix",
                                       provider_port=80)
        with self.assertRaisesRegex(baseline.BaselineError, "frozen budget"):
            baseline.write_core_config(dest, WEBUI, real_plan=plan, task_id="single-file-fix",
                                       cumulative_budget={"max_requests": 4, "max_tokens": 100_000})
        self.assertFalse(dest.exists())
    def test_manifest_is_fixed_and_tasks_are_complete(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        self.assertEqual(manifest["suite_id"], "baseline-v1")
        self.assertEqual(manifest["model"], {"provider_id": "deep_seek", "model_id": "deepseek-flash"})
        self.assertEqual([task["id"] for task in manifest["tasks"]], ["single-file-fix", "cross-file-edit"])
        for task in manifest["tasks"]:
            self.assertEqual(set(task["write_order"]), set(task["final_files"]))
            for path, content in task["final_files"].items():
                self.assertIn(path, task["allowed_paths"])
                self.assertIn(path, task["initial_files"])
                self.assertRegex(task["initial_sha256"][path], r"^[0-9a-f]{64}$")
                self.assertRegex(task["final_sha256"][path], r"^[0-9a-f]{64}$")
                self.assertEqual(hashlib_sha(content), task["final_sha256"][path])
                self.assertNotEqual(task["initial_sha256"][path], task["final_sha256"][path])

    def test_manifest_rejects_path_traversal(self) -> None:
        data = json.loads(MANIFEST.read_text(encoding="utf-8"))
        data["tasks"][0]["allowed_paths"] = ["../calc.py"]
        path = ROOT / "tmp" / ("harness-baseline-bad-manifest-" + uuid.uuid4().hex + ".json")
        try:
            path.write_text(json.dumps(data), encoding="utf-8")
            with self.assertRaises(baseline.BaselineError):
                baseline.load_manifest(path)
        finally:
            path.unlink(missing_ok=True)

    def test_output_directory_is_exclusive_and_private(self) -> None:
        output = _new_output()
        try:
            self.assertEqual(output.stat().st_mode & 0o777, 0o700)
            with self.assertRaises(baseline.BaselineError):
                baseline.create_output(str(output))
        finally:
            shutil.rmtree(output, ignore_errors=True)

    def test_task_runtime_root_is_private_and_keeps_socket_short(self) -> None:
        root = baseline.task_runtime_root("single-file-fix")
        try:
            self.assertEqual(root.stat().st_mode & 0o777, 0o700)
            socket_path = baseline.workspace_socket_path(root / "data")
            self.assertLessEqual(len(socket_path.encode("utf-8")), baseline.MAX_WORKSPACES_SOCKET_BYTES)
        finally:
            shutil.rmtree(root, ignore_errors=True)
        self.assertFalse(root.exists())

    def test_short_data_dir_guard_matches_af_unix_limit(self) -> None:
        temp = Path(tempfile.gettempdir()).resolve()
        max_data_bytes = baseline.MAX_WORKSPACES_SOCKET_BYTES - len(baseline.WORKSPACES_SOCKET_PATH)
        padding = max_data_bytes - len(str(temp).encode("utf-8")) - 1
        if padding < 1:
            self.skipTest("temporary directory leaves no room for the boundary fixture")
        allowed = temp / ("a" * padding)
        self.assertEqual(len(str(allowed).encode("utf-8")), max_data_bytes)
        self.assertEqual(baseline._require_short_data_dir(allowed), allowed)
        self.assertEqual(len(baseline.workspace_socket_path(allowed).encode("utf-8")),
                         baseline.MAX_WORKSPACES_SOCKET_BYTES)
        rejected = allowed.with_name(allowed.name + "a")
        with self.assertRaisesRegex(baseline.BaselineError, "AF_UNIX"):
            baseline._require_short_data_dir(rejected)

    def test_core_config_can_keep_workspace_inside_the_output_directory(self) -> None:
        scratch = Path(tempfile.mkdtemp(prefix="h", dir=tempfile.gettempdir()))
        self.addCleanup(shutil.rmtree, scratch, ignore_errors=True)
        runtime = scratch / "runtime"
        workspace = scratch / "output" / "workspace"
        config, dirs, _env = baseline.write_core_config(
            runtime, WEBUI, provider_port=1, workspace_dir=workspace,
        )
        self.assertEqual(dirs["workspace"], workspace.resolve())
        parsed = tomllib.loads(config.read_text(encoding="utf-8"))
        self.assertEqual(parsed["workspace_dir"], str(workspace.resolve()))
        self.assertEqual(
            parsed["catalog"]["providers"]["deep_seek"]["models"]["deepseek-flash"]["context_window"],
            baseline.FIXTURE_CONTEXT_WINDOW_TOKENS,
        )

    def test_real_mode_is_refused_before_output_process_or_provider(self) -> None:
        output = ROOT / "tmp" / ("harness-baseline-real-gate-" + uuid.uuid4().hex)
        with mock.patch.object(baseline, "CoreProcess", side_effect=AssertionError("Core started")), \
             mock.patch.object(baseline, "LoopbackProvider", side_effect=AssertionError("provider started")):
            code = baseline.main(["--mode", "real", "--output", str(output)])
        self.assertEqual(code, 3)
        self.assertFalse(output.exists())


    def test_authorized_real_preflight_is_offline_and_does_not_resolve_credentials(self) -> None:
        plan = _real_plan()
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        path = output / "plan.json"
        raw = json.dumps(plan).encode()
        path.write_bytes(raw)
        digest = baseline.sha256_bytes(raw)
        args = ["--mode", "real", "--authorize-real", "--real-plan", str(path)]
        env = mock.MagicMock(spec=dict)
        env.__getitem__.side_effect = KeyError
        approval = [digest]
        env.get.side_effect = lambda key, default=None: approval[0] if key == baseline.REAL_PLAN_APPROVAL_ENV else default
        with (
            mock.patch.object(baseline.os, "environ", env),
            mock.patch.object(baseline, "create_output", side_effect=AssertionError("output created")),
            mock.patch.object(baseline, "CoreProcess", side_effect=AssertionError("Core started")),
            mock.patch.object(baseline, "LoopbackProvider", side_effect=AssertionError("provider started")),
            mock.patch("socket.socket", side_effect=AssertionError("network started")),
            mock.patch("builtins.print") as printed,
        ):
            self.assertEqual(baseline.main([*args, "--preflight"]), 0)
            report = json.loads(printed.call_args.args[0])
            self.assertEqual(report["status"], "preflight_passed")
            self.assertEqual(report["plan_version"], 1)
            self.assertEqual(report["execution_plan_check"], "preflight_only_version")
            self.assertFalse(report["approval_availability_checked"])
            self.assertEqual(report["plan_sha256"], digest)
            self.assertEqual(report["total_max_requests"], 7)
            self.assertEqual(report["total_max_tokens"], 115_000)
            self.assertFalse(report["credential_checked"])
            self.assertFalse(report["network_called"])
            self.assertNotIn(plan["account_ref"], printed.call_args.args[0])
            self.assertIn(mock.call(baseline.REAL_PLAN_APPROVAL_ENV, ""), env.get.call_args_list)
            for probe in (*env.get.call_args_list, *env.__getitem__.call_args_list):
                self.assertNotEqual(probe.args[0], baseline.PROVIDER_KEY_ENV)
            self.assertEqual(baseline.main(args), 3)
            self.assertEqual(baseline.main([*args, "--preflight", "--task", "single-file-fix"]), 3)
            path.write_bytes(raw + b"\n")
            self.assertEqual(baseline.main([*args, "--preflight"]), 3)
            approval[0] = "1"
            self.assertEqual(baseline.main([*args, "--preflight"]), 3)
            plan["budgets"].pop("cross-file-edit")
            raw = json.dumps(plan).encode()
            path.write_bytes(raw)
            approval[0] = baseline.sha256_bytes(raw)
            self.assertEqual(baseline.main([*args, "--preflight", "--task", "single-file-fix"]), 0)
            self.assertEqual(json.loads(printed.call_args.args[0])["total_max_requests"], 3)

    def test_git_evidence_never_inherits_baseline_credential(self) -> None:
        with (mock.patch.dict(os.environ, {baseline.PROVIDER_KEY_ENV: "fixture-secret", "GIT_CONFIG_PARAMETERS": "ambient"}),
              mock.patch.object(baseline.subprocess, "run", return_value=mock.Mock(stdout="example")) as run):
            self.assertEqual(baseline._git_head(), "example")
            self.assertTrue(baseline._git_dirty())
        for invocation in run.call_args_list:
            self.assertNotIn(baseline.PROVIDER_KEY_ENV, invocation.kwargs["env"])
            self.assertNotIn("GIT_CONFIG_PARAMETERS", invocation.kwargs["env"])

    def test_version_two_pricing_ceiling_is_exact_and_binds_cost_inputs(self) -> None:
        temp = _new_output()
        self.addCleanup(shutil.rmtree, temp, ignore_errors=True)
        path = temp / "plan.json"
        manifest = baseline.load_manifest(MANIFEST)

        def inspect(plan):
            raw = json.dumps(plan).encode()
            path.write_bytes(raw)
            return baseline.preflight_real_plan(path, baseline.sha256_bytes(raw), manifest, manifest["tasks"])

        summary = inspect(_priced_plan())
        self.assertTrue(summary["pricing_gate_passed"])
        self.assertEqual(summary["plan_version"], 2)
        self.assertEqual(summary["execution_plan_check"], "preflight_only_version")
        self.assertEqual(summary["pricing"]["planned_upper_micros"], 287_500)
        self.assertFalse(summary["pricing"]["provider_billing_limit"])
        self.assertFalse(inspect(_real_plan())["pricing_gate_passed"])
        artifact_fields = {"core_sha256": "a" * 64, "webui_sha256": "b" * 64}
        for artifacts in (None, {}, {**artifact_fields, "path": "target/debug/webui"},
                          {**artifact_fields, "webui_sha256": "B" * 64}):
            with self.subTest(artifacts=artifacts), self.assertRaises(baseline.BaselineError):
                inspect({**_priced_plan(), "version": 3, "artifacts": artifacts})
        v3 = inspect({**_priced_plan(), "version": 3, "artifacts": artifact_fields})
        self.assertEqual(v3["approved_artifacts"], artifact_fields)
        self.assertIs(v3["artifact_hashes_checked"], False)  # parse-only helper
        with_ref = {**_priced_plan(), "version": 3, "artifacts": artifact_fields, "run_ref": "approved-rerun-2"}
        self.assertEqual(inspect(with_ref)["run_ref"], "approved-rerun-2")
        for reference in (None, "", "name/path", "a" * 65):
            with self.subTest(reference=reference), self.assertRaises(baseline.BaselineError):
                inspect({**with_ref, "run_ref": reference})
        for changes in (
            {"max_estimated_micros": 287_499}, {"max_estimated_micros": True}, {"max_estimated_micros": 0},
            {"output_micros_per_million": 2_500_001}, {"input_micros_per_million": 1.0},
            {"cached_input_micros_per_million": 3_000_000}, {"input_micros_per_million": -1},
            {"currency": "usd"}, {"version": "invalid/version"}, {"extra": "field"},
            {"input_micros_per_million": 0, "output_micros_per_million": 0},
        ):
            with self.subTest(changes=changes):
                plan = _priced_plan()
                plan["pricing"].update(changes)
                with self.assertRaises(baseline.BaselineError):
                    inspect(plan)

    def test_suite_estimate_exact_headroom_and_missing_subtotal(self) -> None:
        temp = _new_output()
        self.addCleanup(shutil.rmtree, temp, ignore_errors=True)
        path = temp / "plan.json"
        data = json.dumps(_priced_plan()).encode()
        path.write_bytes(data)
        manifest = baseline.load_manifest(MANIFEST)
        plan = baseline._load_approved_real_plan(path, baseline.sha256_bytes(data), manifest, manifest["tasks"])

        def item(value):
            return {"cost": {"estimated": value}, "exit_code": 0}

        cost, stop = baseline._real_suite_cost(plan, [item(0.1125)], ["cross-file-edit"])
        self.assertIsNone(stop)
        self.assertEqual(cost["remaining_plan_upper_micros"], 175_000)
        _, stop = baseline._real_suite_cost(plan, [item(0.112501)], ["cross-file-edit"])
        self.assertEqual(stop, "remaining_plan_exceeds_ceiling")
        cost, stop = baseline._real_suite_cost(plan, [item(0.1125), item(None)], [])
        self.assertEqual(stop, "settled_cost_unavailable")
        self.assertIsNone(cost["estimated"])
        self.assertAlmostEqual(cost["reported_estimated_subtotal"], 0.1125)
        self.assertIsNone(cost["actual"])

    def test_suite_gate_uses_stricter_attested_account_limit(self) -> None:
        temp = _new_output()
        self.addCleanup(shutil.rmtree, temp, ignore_errors=True)
        path = temp / "plan.json"
        artifact = temp / "fixture"
        artifact.write_bytes(b"fixture digest")
        candidate = _executable_plan(artifact, artifact)
        candidate["pricing"]["max_estimated_micros"] = 400_000
        data = json.dumps(candidate).encode()
        path.write_bytes(data)
        manifest = baseline.load_manifest(MANIFEST)
        plan = baseline._load_approved_real_plan(path, baseline.sha256_bytes(data), manifest, manifest["tasks"])

        for value, remaining, status, within in (
            (0.1125, ["cross-file-edit"], None, True),
            (0.112501, ["cross-file-edit"], "remaining_estimate_exceeds_account_limit", True),
            (0.2875, [], None, True),
            (0.287501, [], "settled_estimate_over_account_limit", False),
            (None, ["cross-file-edit"], "settled_cost_unavailable", None),
        ):
            with self.subTest(value=value, remaining=remaining):
                cost, stop = baseline._real_suite_cost(plan, [{"cost": {"estimated": value}, "exit_code": 0}], remaining)
                self.assertEqual(stop, status)
                self.assertIs(cost["estimate_within_attested_account_limit"], within)
                self.assertEqual(cost["estimate_gate_ceiling_micros"], 287_500)
                self.assertIs(cost["estimate_within_ceiling"], True if value is not None else None)
                self.assertIsNone(cost["actual"])

    def test_account_limit_requires_closed_bound_attestation_before_credentials(self) -> None:
        root = _new_output()
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        artifact_dir = root / "target" / "x86_64-unknown-linux-musl" / "debug"
        artifact_dir.mkdir(parents=True)
        core, webui = artifact_dir / "progressive-agent", artifact_dir / "webui"
        for binary in (core, webui):
            binary.write_bytes(b"executable fixture")
            binary.chmod(0o700)
        path = root / "plan.json"
        args = ["--mode", "real", "--authorize-real", "--real-plan", str(path)]
        executable = _executable_plan(core, webui)
        limit = executable["account_limit"]
        cases = [_artifact_plan(core, webui), {**executable, "account_limit": None}]
        for field, value in (("kind", "notification"), ("scope", "shared_account"), ("currency", "CNY"),
                             ("limit_micros", True), ("limit_micros", 287_499), ("limit_micros", 287_501),
                             ("evidence_sha256", "u" * 64), ("secret", "unexpected")):
            cases.append({**executable, "account_limit": {**limit, field: value}})
        with (mock.patch.object(baseline, "ROOT", root), mock.patch.dict(os.environ, clear=True),
              mock.patch.object(baseline, "_resolve_real_key", side_effect=AssertionError("credential read")),
              mock.patch.object(baseline, "_run_suite", side_effect=AssertionError("suite started")),
              mock.patch("socket.socket", side_effect=AssertionError("network called")),
              contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()) as output):
            for plan in cases:
                with self.subTest(plan=plan):
                    raw = json.dumps(plan).encode()
                    path.write_bytes(raw)
                    os.environ[baseline.REAL_PLAN_APPROVAL_ENV] = baseline.sha256_bytes(raw)
                    self.assertEqual(baseline.main([*args, "--execute-real"]), 3)
                    self.assertFalse((root / "tmp").exists())
            for candidate, expected in ((_artifact_plan(core, webui), "preflight_only_version"),
                                        (executable, "offline_checks_passed")):
                raw = json.dumps(candidate).encode()
                path.write_bytes(raw)
                digest = baseline.sha256_bytes(raw)
                os.environ[baseline.REAL_PLAN_APPROVAL_ENV] = digest
                output.seek(0)
                output.truncate(0)
                self.assertEqual(baseline.main([*args, "--preflight"]), 0)
                report = json.loads(output.getvalue())
                self.assertEqual(report["plan_version"], candidate["version"])
                self.assertEqual(report["execution_plan_check"], expected)
                self.assertTrue(report["artifact_hashes_checked"])
                self.assertFalse(report["credential_checked"])
                self.assertFalse(report["network_called"])
                self.assertFalse(report["approval_availability_checked"])
                self.assertFalse(report["account_limit_verified_by_runner"])
                self.assertNotIn(candidate["account_ref"], output.getvalue())
            parsed_only = baseline.preflight_real_plan(path, digest, baseline.load_manifest(MANIFEST),
                                                       baseline.load_manifest(MANIFEST)["tasks"])
            self.assertEqual(parsed_only["execution_plan_check"], "artifact_hashes_not_checked")
            self.assertEqual(report["account_limit_attestation"], limit)
            self.assertIs(report["account_limit_verified_by_runner"], False)
            self.assertFalse((root / "tmp").exists())

    def test_same_account_different_plan_is_busy_without_consuming_approval(self) -> None:
        root = _new_output()
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        artifact_dir = root / "target" / "x86_64-unknown-linux-musl" / "debug"
        artifact_dir.mkdir(parents=True)
        core, webui = artifact_dir / "progressive-agent", artifact_dir / "webui"
        for binary in (core, webui):
            binary.write_bytes(b"executable fixture")
            binary.chmod(0o700)
        plan = _executable_plan(core, webui)
        paths, hashes = {}, {}
        for name in ("first", "second", "other"):
            candidate = {**plan, "run_ref": name, "account_ref": "other-account" if name == "other" else plan["account_ref"]}
            raw = json.dumps(candidate).encode()
            paths[name] = root / (name + ".json")
            paths[name].write_bytes(raw)
            hashes[name] = baseline.sha256_bytes(raw)

        def execute(name, flag="--execute-real"):
            env = {baseline.REAL_PLAN_APPROVAL_ENV: hashes[name],
                   baseline.REAL_ACCOUNT_REF_ENV: "other-account" if name == "other" else plan["account_ref"],
                   baseline.PROVIDER_KEY_ENV: "fixture-key"}
            with mock.patch.dict(os.environ, env, clear=True):
                return baseline.main(["--mode", "real", "--authorize-real", "--real-plan", str(paths[name]), flag])

        def suite(*args):
            if args[5].run_ref == "first":
                self.assertEqual(execute("second", "--preflight"), 0)
                with mock.patch.object(baseline, "_resolve_real_key", side_effect=AssertionError("read busy account key")):
                    self.assertEqual(execute("second"), 3)
                self.assertFalse((root / "tmp" / baseline.REAL_APPROVAL_LEDGER / hashes["second"]).exists())
                self.assertEqual(execute("other"), 5)
            return 5

        with (mock.patch.object(baseline, "ROOT", root), mock.patch.object(baseline, "_run_suite", side_effect=suite),
              contextlib.redirect_stderr(io.StringIO()) as stderr, contextlib.redirect_stdout(io.StringIO())):
            self.assertEqual(execute("first"), 5)
            self.assertIn("account already has an active baseline", stderr.getvalue())
            self.assertNotIn(plan["account_ref"], stderr.getvalue())
            self.assertEqual(execute("second"), 5)
            self.assertEqual(execute("first"), 3)

    def test_account_lock_excludes_another_process_and_reuses_the_inode(self) -> None:
        tmp = _new_output()
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        account = "fixture-account"
        script = ("from pathlib import Path\nimport sys\nimport harness_baseline as b\n"
                  "try:\n    with b._hold_real_account(Path(sys.argv[1]), sys.argv[2]):\n        pass\n"
                  "except b.BaselineError as e:\n    print(e, file=sys.stderr)\n    sys.exit(3)\n")

        def attempt():
            return subprocess.run([sys.executable, "-B", "-c", script, str(tmp), account],
                                  cwd=ROOT / "scripts", text=True, capture_output=True, timeout=10)

        lock = tmp / baseline.REAL_APPROVAL_LEDGER / ("account-" + baseline.sha256_text(account))
        with baseline._hold_real_account(tmp, account):
            before = lock.stat()
            denied = attempt()
            self.assertEqual(denied.returncode, 3, denied.stderr)
            self.assertIn("account already has an active baseline", denied.stderr)
        accepted = attempt()
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(lock.stat().st_ino, before.st_ino)
        self.assertEqual(stat_mode(lock), 0o600)
        self.assertEqual(lock.read_bytes(), b"")
        lock.chmod(0o644)
        with self.assertRaisesRegex(baseline.BaselineError, "private regular file"):
            with baseline._hold_real_account(tmp, account):
                self.fail("unsafe file accepted")

    def test_plan_approval_claim_is_exclusive_and_fails_closed(self) -> None:
        tmp = _new_output()
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        marker = "a" * 64
        start = threading.Barrier(6, timeout=5)

        def claim(index):
            start.wait()
            try:
                baseline._claim_real_execution(tmp, marker)
                return index
            except baseline.BaselineError as exc:
                self.assertIn("already been consumed", str(exc))
                return None

        with ThreadPoolExecutor(max_workers=6) as pool:
            successes = [result for result in pool.map(claim, range(6)) if result is not None]
        self.assertEqual(len(successes), 1)
        ledger = tmp / baseline.REAL_APPROVAL_LEDGER
        self.assertEqual(stat_mode(ledger), 0o700)
        self.assertEqual(stat_mode(ledger / marker), 0o600)
        self.assertEqual((ledger / marker).read_bytes(), b"")

        ambiguous = "b" * 64
        with mock.patch.object(os, "fsync", side_effect=OSError):
            with self.assertRaisesRegex(baseline.BaselineError, "recorded durably"):
                baseline._claim_real_execution(tmp, ambiguous)
        with self.assertRaisesRegex(baseline.BaselineError, "already been consumed"):
            baseline._claim_real_execution(tmp, ambiguous)
        baseline._claim_real_execution(tmp, "c" * 64)
        ledger.chmod(0o755)
        with self.assertRaisesRegex(baseline.BaselineError, "must be private"):
            baseline._claim_real_execution(tmp, "d" * 64)
        ledger.rename(ledger.with_name("renamed"))
        ledger.symlink_to("renamed")
        with self.assertRaisesRegex(baseline.BaselineError, "recorded durably"):
            baseline._claim_real_execution(tmp, "e" * 64)

    def test_v3_preflight_and_execution_bind_default_artifact_bytes(self) -> None:
        root = _new_output()
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        core = root / "target/x86_64-unknown-linux-musl/debug/progressive-agent"
        core.parent.mkdir(parents=True)
        webui = core.with_name("webui")
        for artifact in (core, webui):
            artifact.write_bytes(artifact.name.encode())
            artifact.chmod(0o700)
        plan = _executable_plan(core, webui)
        path = root / "plan.json"
        raw = json.dumps(plan).encode()
        path.write_bytes(raw)
        env = {baseline.REAL_PLAN_APPROVAL_ENV: baseline.sha256_bytes(raw),
               baseline.REAL_ACCOUNT_REF_ENV: "test-account", baseline.PROVIDER_KEY_ENV: "fixture-key"}
        args = ["--mode", "real", "--authorize-real", "--real-plan", str(path)]
        with (mock.patch.object(baseline, "ROOT", root), mock.patch.dict(os.environ, env, clear=True),
              contextlib.redirect_stderr(io.StringIO())):
            with (mock.patch.object(baseline, "_resolve_real_key", side_effect=AssertionError("read key")),
                  mock.patch.object(baseline, "_run_suite", side_effect=AssertionError("executed")),
                  contextlib.redirect_stdout(io.StringIO()) as captured):
                self.assertEqual(baseline.main([*args, "--preflight"]), 0)
                summary = json.loads(captured.getvalue())
                self.assertIs(summary["artifact_hashes_checked"], True)
                self.assertIs(summary["credential_checked"], False)
                self.assertIs(summary["network_called"], False)
                self.assertEqual(summary["approved_artifacts"], plan["artifacts"])
                self.assertFalse((root / "tmp").exists())
                webui.write_bytes(b"same path, different artifact")
                self.assertEqual(baseline.main([*args, "--preflight"]), 3)
                self.assertEqual(baseline.main([*args, "--execute-real"]), 3)
                original = webui.with_name("expected-webui")
                webui.rename(original)
                original.write_bytes(b"webui")
                webui.symlink_to(original.name)
                self.assertEqual(baseline.main([*args, "--execute-real"]), 3)
                webui.unlink()
                original.rename(webui)
                self.assertEqual(list((root / "tmp").iterdir()), [])

            with mock.patch.object(baseline, "_run_suite", side_effect=AssertionError("executed")):
                with mock.patch.dict(os.environ, {baseline.REAL_ACCOUNT_REF_ENV: "wrong-label"}):
                    self.assertEqual(baseline.main([*args, "--execute-real"]), 3)
                with mock.patch.dict(os.environ, {**env, baseline.PROVIDER_KEY_ENV: "", "DEEPSEEK_API_KEY": "not-a-fallback"}):
                    self.assertEqual(baseline.main([*args, "--execute-real"]), 3)
                self.assertEqual([entry.name for entry in (root / "tmp").iterdir()], [baseline.REAL_APPROVAL_LEDGER])
                self.assertFalse((root / "tmp" / baseline.REAL_APPROVAL_LEDGER / env[baseline.REAL_PLAN_APPROVAL_ENV]).exists())

            def run_suite(_output, _manifest, _tasks, staged_core, staged_webui, _plan, _env):
                self.assertEqual(staged_core.parent, staged_webui.parent)
                self.assertEqual(staged_core.parent.stat().st_mode & 0o777, 0o700)
                webui.write_bytes(b"mutated original after staging")
                for staged, field in ((staged_core, "core_sha256"), (staged_webui, "webui_sha256")):
                    self.assertEqual(staged.stat().st_mode & 0o777, 0o500)
                    self.assertEqual(baseline.sha256_file(staged), plan["artifacts"][field])
                return 5

            # A run that fails after it has been admitted still consumed the approval.
            with mock.patch.object(baseline, "_run_suite", side_effect=run_suite) as call:
                self.assertEqual(baseline.main([*args, "--execute-real"]), 5)
                webui.write_bytes(b"webui")
                self.assertEqual(baseline.main([*args, "--execute-real"]), 3)
                call.assert_called_once()
            self.assertEqual([entry.name for entry in (root / "tmp").iterdir()], ["harness-real-approvals"])
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(baseline.main([*args, "--preflight"]), 0)

    def test_invalid_real_output_does_not_consume_plan_approval(self) -> None:
        root = _new_output()
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        artifact_dir = root / "target" / "x86_64-unknown-linux-musl" / "debug"
        artifact_dir.mkdir(parents=True)
        core, webui = artifact_dir / "progressive-agent", artifact_dir / "webui"
        for binary in (core, webui):
            binary.write_bytes(b"fixture binary")
            binary.chmod(0o700)
        plan = _executable_plan(core, webui)
        raw = json.dumps(plan).encode()
        digest = baseline.sha256_bytes(raw)
        path = root / "plan.json"
        path.write_bytes(raw)
        args = ["--mode", "real", "--execute-real", "--authorize-real", "--real-plan", str(path), "--output"]
        env = {baseline.REAL_PLAN_APPROVAL_ENV: digest, baseline.REAL_ACCOUNT_REF_ENV: plan["account_ref"],
               baseline.PROVIDER_KEY_ENV: "fixture-key"}
        tmp = root / "tmp"
        # The approval ledger rejects group/world-writable parents; create the
        # fixture tmp explicitly instead of inheriting an operator umask of 0002.
        baseline._ensure_dir(tmp)
        existing = tmp / "harness-baseline-existing"
        existing.mkdir(parents=True)
        dangling = tmp / "harness-baseline-link"
        dangling.symlink_to(tmp / "harness-baseline-absent")
        claim = tmp / baseline.REAL_APPROVAL_LEDGER / digest
        with (mock.patch.object(baseline, "ROOT", root), mock.patch.dict(os.environ, env, clear=True),
              mock.patch.object(baseline, "run_task", side_effect=AssertionError("task started")),
              mock.patch("socket.socket", side_effect=AssertionError("network called")),
              contextlib.redirect_stderr(io.StringIO())):
            with mock.patch.object(baseline, "_resolve_real_key", wraps=baseline._resolve_real_key) as credential:
                for output in (str(existing), str(dangling), "tmp/wrong-name", "harness-baseline-wrong-parent"):
                    with self.subTest(output=output):
                        self.assertEqual(baseline.main([*args, output]), 2)
                        self.assertFalse(claim.exists())
                credential.assert_not_called()
                self.assertFalse((tmp / baseline.REAL_APPROVAL_LEDGER).exists())
                self.assertFalse((tmp / "harness-baseline-absent").exists())
            with mock.patch.object(baseline, "_run_suite", return_value=5) as suite:
                self.assertEqual(baseline.main([*args, "tmp/harness-baseline-corrected"]), 5)
                self.assertTrue(claim.is_file())
                suite.assert_called_once()

            # A competing creator can still win after the advisory check.
            # The ledger is irreversible once execution was admitted.
            raced = tmp / "harness-baseline-concurrent"
            race_plan = json.dumps({**plan, "run_ref": "concurrent-output-fixture"}).encode()
            path.write_bytes(race_plan)
            race_digest = baseline.sha256_bytes(race_plan)
            os.environ[baseline.REAL_PLAN_APPROVAL_ENV] = race_digest
            original_claim = baseline._claim_real_execution

            def claim_and_create(tmp_path, approval):
                original_claim(tmp_path, approval)
                raced.mkdir()

            with mock.patch.object(baseline, "_claim_real_execution", side_effect=claim_and_create):
                self.assertEqual(baseline.main([*args, str(raced)]), 2)
            self.assertTrue((claim.parent / race_digest).is_file())
            self.assertFalse((raced / "report.json").exists())

    def test_real_execution_refuses_before_creating_output(self) -> None:
        temp = _new_output()
        self.addCleanup(shutil.rmtree, temp, ignore_errors=True)
        plan = _priced_plan()
        raw = json.dumps(plan).encode()
        path = temp / "plan.json"
        path.write_bytes(raw)
        args = ["--mode", "real", "--execute-real", "--authorize-real", "--real-plan", str(path)]
        with (mock.patch.object(baseline, "create_output", side_effect=AssertionError("created output")),
              mock.patch.object(baseline, "CoreProcess", side_effect=AssertionError("started Core")),
              contextlib.redirect_stderr(io.StringIO())):
            for env in (
                {},
                {baseline.REAL_PLAN_APPROVAL_ENV: "0" * 64},
                {baseline.REAL_PLAN_APPROVAL_ENV: baseline.sha256_bytes(raw),
                 baseline.REAL_ACCOUNT_REF_ENV: "wrong-account", baseline.PROVIDER_KEY_ENV: "fixture-secret"},
                {baseline.REAL_PLAN_APPROVAL_ENV: baseline.sha256_bytes(raw),
                 baseline.REAL_ACCOUNT_REF_ENV: "test-account", "DEEPSEEK_API_KEY": "not-a-fallback"},
            ):
                with self.subTest(keys=list(env)), mock.patch.dict(os.environ, env, clear=True):
                    self.assertEqual(baseline.main(args), 3)
            with mock.patch.dict(os.environ, {baseline.REAL_PLAN_APPROVAL_ENV: baseline.sha256_bytes(raw)}, clear=True):
                for extra in (["--preflight"], ["--core", "/tmp/other-core"], ["--webui", "/tmp/other-webui"]):
                    with self.subTest(extra=extra), self.assertRaises(SystemExit) as caught:
                        baseline.main([*args, *extra])
                    self.assertEqual(caught.exception.code, 2)
            legacy = json.dumps(_real_plan()).encode()
            path.write_bytes(legacy)
            with (mock.patch.dict(os.environ, {baseline.REAL_PLAN_APPROVAL_ENV: baseline.sha256_bytes(legacy)}, clear=True),
                  mock.patch.object(baseline, "_resolve_real_key", side_effect=AssertionError("read key"))):
                self.assertEqual(baseline.main(args), 3)

    def test_real_plan_rejects_unsupported_scope_and_invalid_budget(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        path = output / "plan.json"
        edits = {
            "version": lambda p: p.update(version=True),
            "endpoint": lambda p: p.update(endpoint="https://example.invalid"),
            "wire model": lambda p: p["model"].update(wire_model="another-model"),
            "account ref": lambda p: p.update(account_ref="account@other"),
            "unknown field": lambda p: p.update(extra=True),
            "manifest mismatch": lambda p: p.update(manifest_sha256="0" * 64),
            "unbounded requests": lambda p: p["budgets"]["single-file-fix"].update(max_requests=13),
            "bool request count": lambda p: p["budgets"]["single-file-fix"].update(max_requests=True),
            "token budget too small": lambda p: p["budgets"]["single-file-fix"].update(max_tokens=4096),
            "excess token budget": lambda p: p["budgets"]["single-file-fix"].update(max_tokens=1_000_001),
            "missing task": lambda p: p["budgets"].pop("cross-file-edit"),
        }
        for title, mutate in edits.items():
            with self.subTest(title=title):
                plan = _real_plan()
                mutate(plan)
                raw = json.dumps(plan).encode()
                path.write_bytes(raw)
                with self.assertRaises(baseline.BaselineError):
                    baseline.preflight_real_plan(path, baseline.sha256_bytes(raw), manifest, manifest["tasks"])
        for raw in (b'{"version":1,"version":1}', b"x" * (baseline.MAX_REAL_PLAN_BYTES + 1)):
            path.write_bytes(raw)
            with self.assertRaises(baseline.BaselineError):
                baseline.preflight_real_plan(path, baseline.sha256_bytes(raw), manifest, manifest["tasks"])
        link = output / "plan-link.json"
        link.symlink_to(path)
        with self.assertRaisesRegex(baseline.BaselineError, "cannot be read"):
            baseline.preflight_real_plan(link, "0" * 64, manifest, manifest["tasks"])

    def test_policy_approval_evidence_excludes_ai_human_and_duplicate_calls(self) -> None:
        payload = {"action": "approval_evaluation", "source": "policy", "decision": "allow",
                   "category": "workspace_builtin_policy", "call_id": "call", "plan_hash": "a" * 64}
        rows = baseline.approval_records([
            {"type": "audit.note", "payload": {**payload, "arguments": {"private": "omitted"}}},
            {"type": "audit.note", "payload": {"action": "other"}},
        ])
        self.assertEqual(rows, [{key: value for key, value in payload.items() if key != "action"}])
        expected = ["workspace_builtin_policy"]
        self.assertTrue(baseline.approval_validation(rows, [], expected)[0])
        self.assertFalse(baseline.approval_validation([], [], expected)[0])
        self.assertFalse(baseline.approval_validation(rows * 2, [], expected * 2)[0])
        self.assertFalse(baseline.approval_validation(rows, [{"approval_id": "human"}], expected)[0])
        for changes in ({"source": "ai"}, {"source": "human"}, {"decision": "deny"},
                        {"category": "workspace_sandbox_policy"}, {"plan_hash": "invalid"}):
            with self.subTest(changes=changes):
                self.assertFalse(baseline.approval_validation([{**rows[0], **changes}], [], expected)[0])

    def test_wait_task_denies_unexpected_human_approval(self) -> None:
        task = baseline.load_manifest(MANIFEST)["tasks"][0]
        client = mock.Mock()
        client.rpc.side_effect = [
            {"pending_approval_id": "review-1", "active_run_id": "run"},
            {"effective": True},
            {"messages": []},
            {"active_run_id": None},
            {"messages": [{"display_content": baseline.FINAL_MARKER}]},
        ]
        with mock.patch.object(baseline.time, "sleep"):
            state, _messages, denials = baseline._wait_task(client, "session", task)
        self.assertIsNone(state["active_run_id"])
        self.assertEqual(denials, [{"approval_id": "review-1", "effective": True}])
        self.assertEqual(client.rpc.call_args_list[1], mock.call("approval.decide", {
            "session_id": "session", "approval_id": "review-1", "approved": False,
            "reason": "unexpected human approval in the noninteractive baseline",
        }))

    def test_extra_workspace_file_fails_quality(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        task = manifest["tasks"][0]
        output = _new_output()
        workspace = output / "workspace"
        try:
            baseline._ensure_dir(workspace)
            for path, content in task["initial_files"].items():
                baseline._write_text(workspace / path, content, 0o600, exclusive=True)
            for path, content in task["final_files"].items():
                baseline._write_text(workspace / path, content, 0o600)
            baseline._write_text(workspace / "extra.txt", "not allowed", 0o600)
            with mock.patch.object(baseline.subprocess, "run") as run:
                quality, changed = baseline._run_quality(task, workspace, _env())
            run.assert_not_called()
            self.assertEqual(quality["functional_tests"], [])
            self.assertEqual(quality["functional_tests_not_run_reason"], "candidate_files_mismatch")
            self.assertEqual(quality["status"], "failed")
            self.assertIn("extra.txt", quality["unexpected_files"])
            self.assertIn("extra.txt", quality["files_changed"])
            self.assertIn("extra.txt", changed)
            self.assertFalse(quality["final_files_ok"])
        finally:
            shutil.rmtree(output, ignore_errors=True)

    def test_trusted_fixture_is_separate_and_tampering_fails_quality(self) -> None:
        task = baseline.load_manifest(MANIFEST)["tasks"][0]
        output = _new_output()
        workspace = output / "workspace"
        try:
            for path, content in {**task["initial_files"], **task["final_files"]}.items():
                baseline._write_text(workspace / path, content, 0o600, exclusive=True)

            def run(command, *, cwd, env, **_kwargs):
                self.assertEqual(command, task["test_command"])
                self.assertNotEqual(cwd, workspace)
                self.assertEqual((cwd / "calc.py").read_text(), task["final_files"]["calc.py"])
                self.assertEqual((cwd / "test_calc.py").read_text(), task["initial_files"]["test_calc.py"])
                self.assertNotIn("PA_BASELINE_PROVIDER_KEY", env)
                self.assertNotIn("PYTHONPATH", env)
                self.assertNotEqual(env["HOME"], str(workspace))
                (cwd / "test_calc.py").unlink()
                return baseline.subprocess.CompletedProcess(command, 0, "", "")

            with mock.patch.object(baseline.subprocess, "run", side_effect=run):
                quality, changed = baseline._run_quality(task, workspace, {
                    **_env(), "HOME": str(workspace), "PYTHONPATH": str(workspace),
                    "PA_BASELINE_PROVIDER_KEY": "synthetic-private-value",
                })
            self.assertEqual(quality["status"], "failed")
            self.assertTrue(quality["final_files_ok"])
            self.assertFalse(quality["fixture_files_ok"])
            self.assertIn("test_calc.py", quality["fixture_file_checks"]["files_changed"])
            self.assertEqual(changed, ["calc.py"])
            self.assertTrue((workspace / "test_calc.py").exists())
        finally:
            shutil.rmtree(output, ignore_errors=True)

            shutil.rmtree(output, ignore_errors=True)

    def test_symlink_and_empty_directory_are_reported(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        task = manifest["tasks"][0]
        output = _new_output()
        workspace = output / "workspace"
        try:
            baseline._ensure_dir(workspace)
            for path, content in task["initial_files"].items():
                baseline._write_text(workspace / path, content, 0o600, exclusive=True)
            (workspace / "empty-dir").mkdir(mode=0o700)
            (workspace / "linkdir").symlink_to("/tmp")
            (workspace / "link.txt").symlink_to("/etc/passwd")
            quality, _changed = baseline._run_quality(task, workspace, _env())
            self.assertEqual(quality["status"], "failed")
            self.assertIn("empty-dir", quality["unexpected_directories"])
            self.assertIn("linkdir", quality["unexpected_symlinks"])
            self.assertIn("link.txt", quality["unexpected_symlinks"])
            self.assertFalse(quality["final_files_ok"])
        finally:
            shutil.rmtree(output, ignore_errors=True)

    def test_recursive_permissions_are_private_and_existing_dirs_are_not_chmodded(self) -> None:
        output = _new_output()
        try:
            existing = output / "existing"
            existing.mkdir(mode=0o755)
            os.chmod(existing, 0o755)
            nested = output / "tasks" / "one" / "workspace"
            baseline._ensure_dir(nested)
            for directory in (output / "tasks", output / "tasks" / "one", nested):
                self.assertEqual(stat_mode(directory), 0o700)
            self.assertEqual(stat_mode(existing), 0o755)
        finally:
            shutil.rmtree(output, ignore_errors=True)

    def test_exclusive_report_and_log_writes_do_not_overwrite(self) -> None:
        output = _new_output()
        try:
            report = output / "report.json"
            baseline._write_report(report, {"first": True})
            before = report.read_text(encoding="utf-8")
            with self.assertRaises(OSError):
                baseline._write_report(report, {"second": True})
            self.assertEqual(report.read_text(encoding="utf-8"), before)
            log = output / "core.log"
            baseline._write_text(log, "first\n", 0o600, exclusive=True)
            with self.assertRaises(OSError):
                baseline._write_text(log, "second\n", 0o600, exclusive=True)
            self.assertEqual(log.read_text(encoding="utf-8"), "first\n")
        finally:
            shutil.rmtree(output, ignore_errors=True)

    def test_early_task_failure_keeps_unobserved_phases_unknown(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        task = manifest["tasks"][0]
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        fake_time = mock.Mock()
        fake_time.monotonic.side_effect = [10.0, 10.125, 10.25, 10.375, 10.5]
        with (mock.patch.object(baseline, "time", fake_time),
              mock.patch.object(baseline, "CoreProcess", side_effect=OSError("startup failed")),
              mock.patch.object(baseline, "environment", return_value={})):
            report = baseline.run_task(task, output, manifest, core=CORE, webui=WEBUI,
                                       provider=mock.Mock(port=1234, key="fixture-key"))
        self.assertEqual(report["exit_code"], 5)
        self.assertEqual(report["total_elapsed_ms"], 125)
        self.assertEqual(report["timing"]["task_wall_elapsed_ms"], 500)
        self.assertEqual(report["timing"]["phases_ms"], {
            "fixture_setup": 125, "core_and_session_setup": None, "submit_and_wait": None,
            "collect_and_evaluate": None, "cleanup": 125,
        })

    def test_first_task_without_report_keeps_later_task_not_started(self) -> None:
        temp = _new_output()
        self.addCleanup(shutil.rmtree, temp, ignore_errors=True)
        artifact = temp / "fixture"
        artifact.write_bytes(b"fixture digest")
        candidate = _executable_plan(artifact, artifact)
        candidate["endpoint"] = "http://127.0.0.1:9"
        path = temp / "plan.json"
        data = json.dumps(candidate).encode()
        path.write_bytes(data)
        manifest = baseline.load_manifest(MANIFEST)
        with mock.patch.object(baseline, "REAL_ENDPOINT", candidate["endpoint"]):
            plan = baseline._load_approved_real_plan(path, baseline.sha256_bytes(data), manifest, manifest["tasks"])
        with (mock.patch.object(baseline, "create_output", return_value=temp),
              mock.patch.object(baseline, "run_task", side_effect=ValueError("private fixture detail")) as run,
              mock.patch("socket.socket", side_effect=AssertionError("network called")),
              contextlib.redirect_stdout(io.StringIO())):
            self.assertEqual(baseline._run_suite(None, manifest, manifest["tasks"], artifact, artifact, plan), 5)
            run.assert_called_once()
        raw = (temp / "report.json").read_text()
        report = json.loads(raw)
        self.assertEqual(report["suite_execution"], {
            "selected_task_ids": ["single-file-fix", "cross-file-edit"], "not_started_task_ids": ["cross-file-edit"],
            "stop_reason": "task_report_unavailable",
            "unreported_attempt": {"task_id": "single-file-fix", "error_type": "ValueError"},
        })
        self.assertEqual(report["task_counts"], {"total": 0, "success": 0, "failed": 0})
        self.assertEqual(report["tasks"], [])
        self.assertIsNone(report["usage"]["requests"])
        self.assertIsNone(report["usage"]["reported_subtotals"])
        self.assertIsNone(report["cost"]["reported_estimated_subtotal"])
        self.assertNotIn("private fixture detail", raw)

    def test_cleanup_error_fails_task_and_claim(self) -> None:
        report = {"exit_code": 0, "quality": {"status": "passed"}, "claims": {"functional": True}, "limitations": []}
        baseline._apply_cleanup_failure(report, "CoreProcess.stop timeout")
        self.assertEqual(report["exit_code"], 5)
        self.assertEqual(report["quality"]["status"], "failed")
        self.assertTrue(report["quality"]["cleanup_failed"])
        self.assertFalse(report["claims"]["functional"])
        self.assertTrue(any("cleanup failed" in item for item in report["limitations"]))

    def test_aggregate_preserves_first_nonzero_and_records_synthetic_unknown_cost(self) -> None:
        reports = [
            {"exit_code": 4, "total_elapsed_ms": 10, "usage": {
                "source": "loopback_fixture", "synthetic": True, "requests": 1, "missing_usage": 0,
                "failed_attempts": 0, "failed_without_usage": 0,
                "totals": {"total_tokens": 10},
                "by_purpose": {"main": {"requests": 1, "usage": {"total_tokens": 10}},
                               "auto_approval": {"requests": 0, "usage": None},
                               "context_summary": {"requests": 0, "usage": None},
                               "other": {"requests": 0, "usage": None}},
            }, "claims": {"functional": False}},
            {"exit_code": 5, "total_elapsed_ms": 20, "usage": {
                "source": "loopback_fixture", "synthetic": True, "requests": 2, "missing_usage": 1,
                "failed_attempts": 1, "failed_without_usage": 1,
                "totals": None,
                "by_purpose": {"main": {"requests": 2, "usage": None},
                               "auto_approval": {"requests": 0, "usage": None},
                               "context_summary": {"requests": 0, "usage": None},
                               "other": {"requests": 0, "usage": None}},
            }, "claims": {"functional": False}},
        ]
        aggregate = baseline._aggregate("2026-01-01T00:00:00Z", baseline.load_manifest(MANIFEST), reports, 77)
        self.assertEqual(aggregate["exit_code"], 4)
        self.assertEqual(aggregate["total_elapsed_ms"], 77)
        self.assertEqual(aggregate["timing"]["suite_wall_elapsed_ms"], 77)
        self.assertIsNone(aggregate["timing"]["task_wall_sum_ms"])
        legacy_fallback = baseline._aggregate("2026-01-01T00:00:00Z", baseline.load_manifest(MANIFEST), reports)
        self.assertEqual(legacy_fallback["total_elapsed_ms"], 30)
        self.assertIsNone(legacy_fallback["timing"]["suite_wall_elapsed_ms"])
        self.assertEqual(aggregate["task_counts"], {"total": 2, "success": 0, "failed": 2})
        self.assertTrue(aggregate["usage"]["synthetic"])
        self.assertIsNone(aggregate["usage"]["totals"])
        self.assertIn("usage.totals", aggregate["usage"]["unknown_fields"])
        self.assertTrue(aggregate["cost"]["unknown"])
        self.assertIsNone(aggregate["cost"]["estimated"])
        self.assertIsNone(aggregate["cost"]["actual"])
        self.assertIsNone(aggregate["cost"]["success_cost_per_pass"])
        empty = baseline._aggregate("2026-01-01T00:00:00Z", baseline.load_manifest(MANIFEST), [], 5)
        self.assertEqual(empty["exit_code"], 5)
        self.assertEqual(empty["task_counts"]["total"], 0)

    def test_model_validation_requires_provider_model_wire_and_snapshot(self) -> None:
        ok, details = baseline.model_validation({
            "provider_id": "deep_seek", "model_id": "deepseek-flash",
            "wire_model": "deepseek-flash", "selection_source": "request.snapshot",
        })
        self.assertTrue(ok)
        self.assertTrue(details["ok"])
        bad_wire = baseline.model_validation({
            "provider_id": "deep_seek", "model_id": "deepseek-flash",
            "wire_model": "other-wire-model", "selection_source": "request.snapshot",
        })
        self.assertFalse(bad_wire[0])
        unavailable = baseline.model_validation({
            "provider_id": None, "model_id": None, "wire_model": None,
            "selection_source": "unavailable",
        })
        self.assertFalse(unavailable[0])

    def test_sanitize_removes_known_secrets_and_auth_headers(self) -> None:
        text = baseline.sanitize("Authorization: Bearer super-secret\nkey=super-secret", ["super-secret"])
        self.assertNotIn("super-secret", text)
        self.assertIn("[REDACTED]", text)


@unittest.skipUnless(
    CORE.is_file() and WEBUI.is_file(),
    "requires target/x86_64-unknown-linux-musl/debug Core and WebUI",
)
class LoopbackTests(unittest.TestCase):
    def setUp(self) -> None:
        # Linux Unix-domain sockets have a small pathname limit. Keep the
        # throwaway Core data and approval ledger out of a deep checkout path.
        scratch = tempfile.TemporaryDirectory(prefix="h", dir="/tmp")
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        (root / "target").symlink_to(ROOT / "target", target_is_directory=True)
        root_patch = mock.patch.object(baseline, "ROOT", root)
        root_patch.start()
        self.addCleanup(root_patch.stop)

    def test_cli_executes_real_path_against_local_fixture_and_labels_report(self) -> None:
        temp = _new_output()
        self.addCleanup(shutil.rmtree, temp, ignore_errors=True)
        task, second_task = baseline.load_manifest(MANIFEST)["tasks"]

        class Provider(baseline.LoopbackProvider):
            def next_response(self, body):
                self.wire.append(body)
                if self.final_sent and self.next_task is not None:
                    self.task, self.next_task = self.next_task, None
                    self.requests = self.tool_calls = 0
                    self.final_sent = False
                chunks = super().next_response(body)
                if self.reject_response:
                    raise baseline.ProviderProtocolError("fixture rejected the request")
                if self.final_sent:
                    for chunk in chunks:
                        delta = chunk["choices"][0]["delta"]
                        if "content" in delta:
                            delta["content"] = "Finished the requested file edit."
                        if self.oversized_prompt is not None and "usage" in chunk:
                            prompt = self.oversized_prompt
                            chunk["usage"] = {"prompt_tokens": prompt, "completion_tokens": 5, "total_tokens": prompt + 5}
                if not self.missing_cache:
                    for chunk in chunks:
                        if "usage" in chunk:
                            usage = chunk["usage"]
                            usage["prompt_cache_hit_tokens"] = 5
                            usage["prompt_cache_miss_tokens"] = usage["prompt_tokens"] - 5
                return chunks

        for name, requests, expected_exit, sent in (("pass", 2, 0, 2), ("limit", 1, 4, 1), ("failed", 2, 4, 1),
                                                    ("overage", 2, 4, 2), ("missing-cache", 2, 4, 2),
                                                    ("group-overage", 2, 4, 2), ("group-headroom", 2, 4, 2),
                                                    ("group-missing-cache", 2, 4, 2), ("group-pass", 2, 0, 5),
                                                    ("group-cleanup", 2, 5, 2), ("group-account-headroom", 2, 4, 2),
                                                    ("group-task-error", 2, 5, 2)):
            limits = {"max_requests": requests, "max_tokens": 45_000}
            group = name.startswith("group-")
            missing_cache = name.endswith("missing-cache")
            overage = name.endswith("overage")
            cleanup_fault = name == "group-cleanup"
            task_fault = name == "group-task-error"
            with self.subTest(name=name):
                provider = Provider(task)
                provider.reject_response = name == "failed"
                provider.oversized_prompt = 350_000 if overage else 140_000 if name.endswith("headroom") else None
                provider.missing_cache = missing_cache
                provider.wire = []
                provider.next_task = second_task if name in ("group-pass", "group-account-headroom") or cleanup_fault else None
                provider.start()
                self.addCleanup(provider.stop)
                plan = _executable_plan(CORE, WEBUI)
                plan["pricing"]["cached_input_micros_per_million"] = 250_000
                if name == "group-account-headroom":
                    plan["pricing"]["max_estimated_micros"] = 400_000
                plan["endpoint"] = provider.base_url
                plan["budgets"][task["id"]] = limits
                if not group:
                    plan["budgets"] = {task["id"]: limits}
                raw = json.dumps(plan).encode()
                path = temp / "plan.json"
                path.write_bytes(raw)
                output = baseline.ROOT / "tmp" / (baseline.OUTPUT_PREFIX + uuid.uuid4().hex[:8])
                self.addCleanup(shutil.rmtree, output, ignore_errors=True)
                original = baseline._load_approved_real_plan
                original_stop = baseline.CoreProcess.stop
                original_ensure_dir = baseline._ensure_dir
                injected = False

                def stop_with_uncertain_result(core):
                    nonlocal injected
                    original_stop(core)  # keep the fixture process cleaned up even in the fault injection
                    if not injected:
                        injected = True
                        raise baseline.BaselineError("simulated cleanup verification failure")

                def fail_second_task_setup(path):
                    if path.name == second_task["id"] and path.parent.name == "tasks":
                        raise OSError("private fixture detail must not be exported")
                    return original_ensure_dir(path)

                def local_validation(*args):
                    with mock.patch.object(baseline, "REAL_ENDPOINT", provider.base_url):
                        return original(*args)

                env = {baseline.REAL_PLAN_APPROVAL_ENV: baseline.sha256_bytes(raw),
                       baseline.REAL_ACCOUNT_REF_ENV: plan["account_ref"], baseline.PROVIDER_KEY_ENV: provider.key}
                args = ["--mode", "real", "--authorize-real", "--execute-real", "--real-plan", str(path),
                        "--output", str(output)]
                if not group:
                    args.extend(["--task", task["id"]])
                stop_hook = (mock.patch.object(baseline.CoreProcess, "stop", new=stop_with_uncertain_result)
                             if cleanup_fault else contextlib.nullcontext())
                task_hook = (mock.patch.object(baseline, "_ensure_dir", side_effect=fail_second_task_setup)
                             if task_fault else contextlib.nullcontext())
                with (stop_hook, task_hook, mock.patch.dict(os.environ, env, clear=False),
                      mock.patch.object(baseline, "_load_approved_real_plan", side_effect=local_validation),
                      mock.patch.object(baseline, "REAL_APPROVAL_LEDGER", temp.name),
                      contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
                    self.assertEqual(baseline.main(args), expected_exit)
                    if name == "failed":
                        other = output.with_name(output.name + "-replay")
                        replay = [str(other) if arg == str(output) else arg for arg in args]
                        self.assertEqual(baseline.main(replay), 3)
                        self.assertFalse(other.exists())
                self.assertEqual(provider.requests, 3 if name == "group-pass" else sent)
                self.assertEqual(len(provider.wire), sent)
                for body in provider.wire:
                    self.assertEqual(body["model"], "deepseek-flash")
                    self.assertEqual(body["thinking"], {"type": "disabled"})
                    self.assertEqual(body["max_tokens"], 4096)
                    self.assertTrue(body["stream"])
                    self.assertIs(body["stream_options"]["include_usage"], True)
                    self.assertTrue(body["tools"])
                    self.assertTrue(all(tool["type"] == "function" for tool in body["tools"]))
                report_text = (output / "report.json").read_text()
                self.assertEqual(json.loads(report_text)["approved_artifacts"], plan["artifacts"])
                self.assertNotIn(provider.key, report_text)
                self.assertNotIn(plan["account_ref"], report_text)
                self.assertEqual(stat_mode(output / "report.json"), 0o600)
                report = json.loads(report_text)
                self.assertEqual(report["mode"], "simulated-real-path")
                self.assertEqual(report["plan_sha256"], baseline.sha256_bytes(raw))
                if task_fault:
                    self.assertEqual(report["task_counts"], {"total": 1, "success": 1, "failed": 0})
                    self.assertEqual(report["tasks"][0]["usage"]["requests"], 2)
                    self.assertEqual(report["tasks"][0]["quality"]["status"], "passed")
                    self.assertFalse((output / "tasks" / second_task["id"]).exists())
                    self.assertEqual(report["suite_execution"], {
                        "selected_task_ids": [task["id"], second_task["id"]],
                        "not_started_task_ids": [],
                        "stop_reason": "task_report_unavailable",
                        "unreported_attempt": {"task_id": second_task["id"], "error_type": "OSError"},
                    })
                    self.assertIsNone(report["usage"]["requests"])
                    self.assertIsNone(report["usage"]["totals"])
                    self.assertGreater(report["usage"]["reported_subtotals"]["total_tokens"], 0)
                    self.assertIsNone(report["timing"]["task_wall_sum_ms"])
                    self.assertIsNone(report["cost"]["estimated"])
                    self.assertIsNone(report["cost"]["actual"])
                    self.assertGreater(report["cost"]["reported_estimated_subtotal"], 0)
                    self.assertFalse(report["claims"]["functional"])
                    self.assertFalse(report["claims"]["real_account_used"])
                    self.assertNotIn("private fixture detail", report_text)
                    continue
                self.assertEqual(report["account_limit_attestation"], plan["account_limit"])
                self.assertFalse(report["account_limit_verified_by_runner"])
                timing = report["timing"]
                self.assertEqual(timing["suite_wall_elapsed_ms"], report["total_elapsed_ms"])
                self.assertLessEqual(timing["task_wall_sum_ms"], timing["suite_wall_elapsed_ms"])
                self.assertEqual(timing["task_wall_sum_ms"], sum(
                    item["timing"]["task_wall_elapsed_ms"] for item in report["tasks"]
                ))
                for item in report["tasks"]:
                    self.assertIsNone(item["timing"]["model_wait_ms"])
                    self.assertIsNone(item["timing"]["tool_wait_ms"])
                    self.assertIsNone(item["timing"]["manual_wait_ms"])
                self.assertEqual(report["usage"]["requests"], sent)
                self.assertTrue(report["usage"]["synthetic"])
                self.assertTrue(report["cost"]["unknown"])
                self.assertFalse(report["claims"]["real_model_quality"])
                self.assertFalse(report["claims"]["real_account_used"])
                completed = report["tasks"][0]
                self.assertEqual(completed["quality"]["status"],
                                 "failed" if cleanup_fault or name in ("failed", "limit") else "passed")
                if cleanup_fault:
                    self.assertTrue(injected)
                    self.assertTrue(completed["quality"]["cleanup_failed"])
                    self.assertTrue(report["cost"]["estimate_within_ceiling"])
                    self.assertIsNone(report["cost"]["estimated_cost_per_pass"])
                if name == "group-pass":
                    self.assertTrue(report["claims"]["functional"])
                    self.assertEqual(report["task_counts"], {"total": 2, "success": 2, "failed": 0})
                    self.assertEqual(report["suite_execution"]["not_started_task_ids"], [])
                    self.assertIsNone(report["suite_execution"]["stop_reason"])
                elif group:
                    self.assertFalse((output / "tasks" / "cross-file-edit").exists())
                    self.assertEqual(report["suite_execution"], {
                        "selected_task_ids": ["single-file-fix", "cross-file-edit"],
                        "not_started_task_ids": ["cross-file-edit"],
                        "stop_reason": {"group-overage": "settled_cost_over_ceiling",
                                        "group-headroom": "remaining_plan_exceeds_ceiling",
                                        "group-missing-cache": "settled_cost_unavailable",
                                        "group-cleanup": "task_cleanup_failed",
                                        "group-account-headroom": "remaining_estimate_exceeds_account_limit"}[name],
                    })
                    self.assertEqual(report["task_counts"],
                                     {"total": 1, "success": int(not cleanup_fault), "failed": int(cleanup_fault)})
                    self.assertFalse(report["claims"]["functional"])
                self.assertEqual(completed["budget"], {"limits": limits, "exhausted": name == "limit"})
                if name == "failed":
                    self.assertEqual(report["usage"]["failed_attempts"], 1)
                    self.assertEqual(report["usage"]["failed_without_usage"], 1)
                    self.assertIsNone(report["usage"]["totals"])
                if name == "failed" or missing_cache:
                    self.assertIsNone(report["cost"]["estimated"])
                    self.assertEqual(report["cost"]["estimated_status"], "unavailable")
                    self.assertIsNone(report["cost"]["estimate_within_ceiling"])
                else:
                    usage = report["usage"]["totals"]
                    self.assertEqual(usage["prompt_cache_hit_tokens"], sent * 5)
                    self.assertEqual(usage["prompt_cache_miss_tokens"], usage["prompt_tokens"] - sent * 5)
                    expected = (usage["prompt_cache_miss_tokens"] + usage["prompt_cache_hit_tokens"] * 0.25
                                + usage["completion_tokens"] * 2.5) / 1_000_000
                    self.assertAlmostEqual(report["cost"]["estimated"], expected)
                    self.assertEqual(report["cost"]["estimated_status"], "complete")
                    self.assertEqual(report["cost"]["estimate_within_ceiling"], not overage)
                self.assertEqual(report["cost"]["planned_upper_micros"], 287_500 if group else 112_500)
                if name == "group-account-headroom":
                    self.assertTrue(report["cost"]["estimate_within_attested_account_limit"])
                    self.assertEqual(report["cost"]["estimate_gate_ceiling_micros"], 287_500)
                    self.assertEqual(report["cost"]["remaining_plan_upper_micros"], 175_000)
                self.assertEqual(report["cost"]["price_version"], "fixture-price-v2")
                self.assertIsNone(report["cost"]["actual"])
                self.assertNotIn("loopback", completed)
                self.assertFalse((output / "tasks" / task["id"] / "core.log").exists())
                self.assertNotIn("usage_fixture_validation", completed["quality"])
                self.assertEqual(completed["timing"]["basis"], "runner_monotonic_wall_time")

    def test_native_real_config_path_sends_only_to_fake_provider(self) -> None:
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        task = baseline.load_manifest(MANIFEST)["tasks"][0]
        provider = baseline.LoopbackProvider(task).start()
        self.addCleanup(provider.stop)
        dest = output / "real-config-test"
        # Only this test replaces the approved endpoint, before validation and before
        # any subprocess is created. Production has no network endpoint override.
        with mock.patch.object(baseline, "REAL_ENDPOINT", provider.base_url):
            plan = _approved_plan(output / "plan.json", single_task=True)
        config, base, core_env = baseline._prepare_real_core(dest, WEBUI, plan, task["id"], {
            baseline.REAL_ACCOUNT_REF_ENV: "test-account", baseline.PROVIDER_KEY_ENV: provider.key,
            "HTTPS_PROXY": "http://127.0.0.1:1",
        })
        self.assertNotIn(baseline.PROVIDER_KEY_ENV, base)
        core_env[baseline.INGRESS_TOKEN_ENV] = "local-ui-" + uuid.uuid4().hex
        for name, text in task["initial_files"].items():
            (dest / "workspace" / name).write_text(text)
        process = baseline.CoreProcess(CORE, config, ROOT, core_env)
        self.addCleanup(process.stop)
        client = process.wait_ready(30)
        created = client.rpc("session.create", {
            "title": "native transport fixture", "operation_id": str(uuid.uuid4()),
            "interactive": False,
            "selection": {"provider_id": "deep_seek", "model_id": "deepseek-flash"},
        })
        session = created.get("session", created)["id"]
        self.assertEqual(provider.requests, 0)
        client.rpc("session.submit", {"session_id": session, "operation_id": str(uuid.uuid4()), "text": task["prompt"]})
        baseline._wait_task(client, session, task)
        self.assertEqual(provider.requests, 2)
        events = baseline._read_events(client, session)
        usage = baseline._real_measurements(events, 1000)["usage"]
        self.assertEqual(usage["totals"], baseline.fixture_usage(1))
        self.assertEqual(usage["requests"], 2)
        self.assertEqual(usage["missing_usage"], 0)
        validate = baseline._real_execution_validation
        evidence = validate(events, plan, task["id"], usage)
        self.assertTrue(evidence["ok"], evidence)
        first_snapshot = next(e for e in events if (e.get("kind") or e.get("type")) == "request.snapshot")
        snapshot = first_snapshot["payload"]["provider_config"]
        for kind, key, value, check in (
            ("run.finished", "status", "failed", "terminal"),
            ("budget.admitted", "max_requests", 99, "budget"),
            ("model.request.started", "attempt_id", "not-admitted", "requests_bound"),
            ("model.request.started", "snapshot_event_id", first_snapshot["event_id"], "requests_bound"),
            ("model.request.started", "step_id", "wrong-step", "requests_bound"),
            ("model.response", "snapshot_event_id", first_snapshot["event_id"], "settlements"),
            ("model.response", "step_id", "wrong-step", "settlements"),
            ("budget.settled", "usage", {"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105}, "settlements"),
            ("budget.admitted", "reserved_tokens", 1, "budget"),
            ("budget.admitted", "request_bytes", 0, "budget"),
            ("budget.admitted", "output_tokens", 8192, "budget"),
            ("request.snapshot", "provider_config", {**snapshot, "base_url": "https://wrong.invalid"}, "model"),
            ("request.snapshot", "provider_config", {**snapshot, "thinking": None}, "model"),
            ("request.snapshot", "provider_config", {**snapshot, "max_output_tokens": 8192}, "model"),
            ("model.response", "finish_reason", "length", "settlements"),
        ):
            modified = [{**e, "payload": {**e["payload"], key: value}} if (e.get("kind") or e.get("type")) == kind else e
                        for e in events]
            with self.subTest(kind=kind, field=key):
                changed_usage = baseline._real_measurements(modified, 1000)["usage"]
                evidence = validate(modified, plan, task["id"], changed_usage)
                self.assertFalse(evidence["ok"], evidence)
                self.assertFalse(evidence[check], evidence)

    def test_read_only_fixture_mutation_is_denied_without_writing(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        task = manifest["tasks"][0]
        output = _new_output()
        self.addCleanup(shutil.rmtree, output, ignore_errors=True)
        filename = "test_calc.py"
        original = task["initial_files"][filename]
        provider = baseline.LoopbackProvider({
            **task,
            "write_order": [filename],
            "final_files": {filename: "# Synthetic out-of-scope rewrite"},
        }).start()
        self.addCleanup(provider.stop)
        create_session = baseline._create_task_session

        def create_read_only_session(client, task):
            session_id = create_session(client, task)
            configuration = client.rpc("session.configuration", {"session_id": session_id})
            self.assertEqual(configuration["permission_mode"], "workspace-write")
            updated = client.rpc("session.permission.set", {
                "session_id": session_id, "operation_id": str(uuid.uuid4()),
                "expected_revision": configuration["revision"], "mode": "read-only",
            })
            self.assertEqual(updated["permission_mode"], "read-only")
            return session_id

        with mock.patch.object(baseline, "_create_task_session", side_effect=create_read_only_session):
            report = baseline.run_task(task, output, manifest, core=CORE, webui=WEBUI, provider=provider)
        self.assertEqual(report["exit_code"], 4, report.get("quality"))
        self.assertEqual(report["quality"]["approval_validation"]["policy_allows"], 0)
        self.assertEqual(report["quality"]["approval_validation"]["human_denials"], 1)
        self.assertTrue(report["unexpected_human_denials"][0]["effective"])
        self.assertEqual(report["evidence"]["event_types"].get("tool.started", 0), 0)
        self.assertEqual((output / "tasks" / task["id"] / "workspace" / filename).read_text(), original)
        self.assertEqual(report["loopback"]["requests"], 2)

    def test_preflight_budget_is_enforced_before_loopback_transport(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        task = manifest["tasks"][0]
        cases = (
            ("within budget", {"max_requests": 5, "max_tokens": 100_000}, 5, False),
            ("request limit", {"max_requests": 1, "max_tokens": 100_000}, 1, True),
            ("token reservation limit", {"max_requests": 2, "max_tokens": 4097}, 0, True),
        )
        for name, limits, sent, exhausted in cases:
            with self.subTest(case=name):
                output = _new_output()
                self.addCleanup(shutil.rmtree, output, ignore_errors=True)
                path = output / "plan.json"
                plan = _real_plan()
                plan["budgets"] = {task["id"]: limits}
                raw = json.dumps(plan).encode()
                path.write_bytes(raw)
                preflight = baseline.preflight_real_plan(path, baseline.sha256_bytes(raw), manifest, [task])
                recorded_events = []

                def read_events(client, session_id):
                    events = original_read_events(client, session_id)
                    recorded_events.extend(events)
                    return events

                original_read_events = baseline._read_events
                with mock.patch.object(baseline, "_read_events", side_effect=read_events):
                    report = baseline.run_task(
                        task, output, manifest, core=CORE, webui=WEBUI,
                        cumulative_budget=preflight["budgets"][task["id"]],
                    )
                self.assertEqual(report["exit_code"], 4 if exhausted else 0, report.get("quality"))
                self.assertEqual(report["budget"], {"limits": limits, "exhausted": exhausted})
                self.assertEqual(report["loopback"]["requests"], sent)
                self.assertEqual(report["loopback"]["final_sent"], not exhausted)
                self.assertFalse(report["claims"]["real_account_used"])
                event_types = report["evidence"]["event_types"]
                for kind in ("budget.admitted", "budget.settled", "model.request.started", "model.response"):
                    self.assertEqual(event_types.get(kind, 0), sent, event_types)
                for event in recorded_events:
                    if (event.get("kind") or event.get("type")) == "budget.admitted":
                        payload = event["payload"]
                        self.assertEqual({key: payload[key] for key in limits}, limits)
                        self.assertEqual(payload["reserved_tokens"], payload["request_bytes"] + 4096)

    def test_two_tasks_run_real_core_loopback_and_emit_private_reports(self) -> None:
        manifest = baseline.load_manifest(MANIFEST)
        for task in manifest["tasks"]:
            with self.subTest(task=task["id"]):
                output = _new_output()
                runtime_roots = []
                original_runtime_root = baseline.task_runtime_root

                def record_runtime_root(task_id):
                    root = original_runtime_root(task_id)
                    runtime_roots.append(root)
                    return root

                try:
                    with mock.patch.object(baseline, "task_runtime_root", side_effect=record_runtime_root):
                        task_report = baseline.run_task(
                            task, output, manifest, core=CORE.resolve(), webui=WEBUI.resolve()
                        )
                    self.assertEqual(len(runtime_roots), 1)
                    runtime_root = runtime_roots[0]
                    self.assertLessEqual(
                        len(baseline.workspace_socket_path(runtime_root / "data").encode("utf-8")),
                        baseline.MAX_WORKSPACES_SOCKET_BYTES,
                    )
                    self.assertFalse(runtime_root.exists())
                    self.assertFalse((output / "tasks" / task["id"] / "data").exists())
                    self.assertEqual(task_report["exit_code"], 0, task_report.get("quality"))
                    self.assertEqual(task_report["quality"]["status"], "passed")
                    self.assertEqual(task_report["quality"]["unexpected_files"], [])
                    self.assertTrue(task_report["quality"]["model_validation"]["ok"])
                    self.assertEqual(task_report["model"]["provider_id"], "deep_seek")
                    self.assertEqual(task_report["model"]["model_id"], "deepseek-flash")
                    self.assertEqual(task_report["model"]["wire_model"], "deepseek-flash")
                    self.assertEqual(task_report["model"]["selection_source"], "request.snapshot")
                    self.assertTrue(task_report["claims"]["functional"])
                    self.assertFalse(task_report["claims"]["real_model_quality"])
                    self.assertFalse(task_report["claims"]["actual_cost"])
                    self.assertFalse(task_report["claims"]["real_account_used"])
                    self.assertTrue(task_report["usage"]["synthetic"])
                    writes = len(task["write_order"])
                    if task["id"] == "single-file-fix":
                        calls, approvals = 4, 3
                        self.assertEqual(task_report["loopback"]["original_test"], {
                            "command": task["test_command"], "model_observed_exit_codes": [1, 0]})
                    else:
                        calls = approvals = writes
                    expected_usage = {
                        "single-file-fix": {"prompt_tokens": 665, "completion_tokens": 40, "total_tokens": 705},
                        "cross-file-edit": {"prompt_tokens": 366, "completion_tokens": 21, "total_tokens": 387},
                    }[task["id"]]
                    self.assertEqual(task_report["usage"]["requests"], calls + 1)
                    self.assertEqual(task_report["usage"]["totals"], expected_usage)
                    self.assertEqual(task_report["usage"]["by_purpose"]["main"], {
                        "requests": calls + 1, "usage": expected_usage,
                    })
                    self.assertTrue(task_report["quality"]["usage_fixture_validation"]["ok"])
                    self.assertTrue(task_report["quality"]["event_validation"]["ok"])
                    self.assertTrue(task_report["quality"]["approval_validation"]["ok"])
                    self.assertEqual(task_report["approvals"], approvals)
                    self.assertEqual(len(task_report["approval_records"]), approvals)
                    self.assertTrue(all(record["source"] == "policy" and record["decision"] == "allow"
                                        for record in task_report["approval_records"]))
                    self.assertEqual(task_report["unexpected_human_denials"], [])
                    self.assertEqual(task_report["usage"]["by_purpose"]["auto_approval"]["requests"], 0)
                    self.assertEqual(task_report["evidence"]["event_types"].get("approval.requested", 0), 0)
                    self.assertEqual(task_report["evidence"]["event_types"].get("approval.decided", 0), 0)
                    self.assertEqual(task_report["evidence"]["event_types"]["request.snapshot"], calls + 1)
                    self.assertEqual(task_report["evidence"]["event_types"]["model.response"], calls + 1)
                    self.assertEqual(task_report["evidence"]["event_types"]["tool.result"], calls)
                    timing = task_report["timing"]
                    phases = timing["phases_ms"]
                    self.assertGreater(phases["submit_and_wait"], 0)
                    self.assertGreaterEqual(timing["task_wall_elapsed_ms"], task_report["total_elapsed_ms"])
                    self.assertIn(timing["task_wall_elapsed_ms"] - sum(phases.values()), range(len(phases)))
                    self.assertGreater(task_report["evidence"]["webui"]["static_html"]["bytes"], 0)
                    self.assertRegex(task_report["evidence"]["webui"]["static_html"]["sha256"], r"^[0-9a-f]{64}$")
                    self.assertTrue(task_report["evidence"]["webui"]["health"]["ready"])
                    self.assertFalse(task_report["evidence"]["webui"]["browser_ui_acceptance"])
                    self.assertIsNone(task_report["evidence"]["webui"]["screenshot"])
                    self.assertEqual(stat_mode(output / "tasks"), 0o700)
                    self.assertEqual(task_report["loopback"]["writes"], writes)
                    self.assertTrue(task_report["loopback"]["final_sent"])
                    self.assertTrue(task_report["cost"]["unknown"])
                    self.assertIsNone(task_report["cost"]["estimated"])
                    self.assertIsNone(task_report["cost"]["actual"])
                    self.assertIsNone(task_report["cost"]["success_cost_per_pass"])
                    for key in ("events_sha256", "transcript_sha256"):
                        self.assertRegex(task_report["evidence"][key], r"^[0-9a-f]{64}$")
                    aggregate = baseline._aggregate(
                        task_report["started_at"], manifest, [task_report],
                        task_report["total_elapsed_ms"],
                    )
                    baseline._write_report(output / "report.json", aggregate)
                    self.assertEqual(stat_mode(output / "report.json"), 0o600)
                    self.assertEqual(stat_mode(output), 0o700)
                    if (output / "tasks" / task["id"] / "core.log").exists():
                        self.assertEqual(stat_mode(output / "tasks" / task["id"] / "core.log"), 0o600)
                    text = (output / "report.json").read_text(encoding="utf-8")
                    self.assertNotIn("Bearer ", text)
                    self.assertNotIn("super-secret", text)
                    self.assertIn("\"synthetic\": true", text)
                    self.assertIn("\"real_model_quality\": false", text)
                finally:
                    shutil.rmtree(output, ignore_errors=True)


def stat_mode(path: Path) -> int:
    return path.stat().st_mode & 0o777


def hashlib_sha(content: str) -> str:
    import hashlib
    return hashlib.sha256(content.encode("utf-8")).hexdigest()


if __name__ == "__main__":
    unittest.main(verbosity=2)
