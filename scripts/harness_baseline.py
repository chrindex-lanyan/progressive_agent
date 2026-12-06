#!/usr/bin/env python3
"""Deterministic single-Agent baseline for the T-39 follow-up slice.

This runner is deliberately offline-first.  By default it reuses the existing
Core/WebUI RPC surface and a loopback Chat Completions fixture without reading a
real provider credential.  Real-model preflight (`--preflight`) is offline; real
execution requires explicit plan authorization plus `--execute-real`.

Loopback runs make only loopback-functional claims.  Loopback token counts are
fixture data, not real model usage, and cost is always unknown.
"""
from __future__ import annotations

import argparse
import contextlib
import hashlib
from collections import Counter
import http.client
import json
import math
import os
import platform
import re
import secrets
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import uuid
from dataclasses import dataclass, field
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path, PurePosixPath
from types import MappingProxyType
from typing import Any, Iterator, Mapping, Sequence

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_DEFAULT = ROOT / "scripts" / "baseline_tasks.json"
FIXED_TASK_IDS = frozenset({"single-file-fix", "cross-file-edit"})
REAL_EXECUTION_PLAN_VERSION = 4
PROVIDER_ID = "deep_seek"
MODEL_ID = "deepseek-flash"
REAL_ENDPOINT = "https://api.deepseek.com"
REAL_PLAN_APPROVAL_ENV = "PA_BASELINE_REAL_AUTHORIZED"
REAL_ACCOUNT_REF_ENV = "PA_BASELINE_REAL_ACCOUNT_REF"
REAL_APPROVAL_LEDGER = "harness-real-approvals"
MAX_OUTPUT_TOKENS = 4096
# The loopback fixture is a deterministic profile, not a product limit.  Its
# declared window must still fit the fixed request prefix (roughly 40 KB today),
# otherwise Core rejects the first request with context_window_exceeded before
# the fixture ever sees it.
FIXTURE_CONTEXT_WINDOW_TOKENS = 65536
BASELINE_CONTEXT_BUDGET_TOKENS = 131_072
# Core places the workspaces socket at <data_dir>/workspaces/workspaces.sock.
# Linux sockaddr_un.sun_path is 108 bytes including the trailing NUL, so the
# usable pathname is 107 bytes and data_dir must stay at or below 80 bytes.
WORKSPACES_SOCKET_PATH = "/workspaces/workspaces.sock"
MAX_WORKSPACES_SOCKET_BYTES = 107
MAX_REAL_TASK_TOKENS = 1_000_000
MAX_REAL_PLAN_BYTES = 16_384
MAX_REAL_ARTIFACT_BYTES = 1024 * 1024 * 1024
MICROS_PER_UNIT = 1_000_000
MAX_CORE_PRICE_MICROS = 1_000_000_000 * MICROS_PER_UNIT
PROVIDER_KEY_ENV = "PA_BASELINE_PROVIDER_KEY"
INGRESS_TOKEN_ENV = "PA_DEBUG_UI_TOKEN"
OUTPUT_PREFIX = "harness-baseline-"
MAX_MANIFEST_BYTES = 1_000_000
MAX_HTTP_BODY = 2_000_000
FINAL_MARKER = "BASELINE_DONE"
USAGE_FIELDS = (
    "prompt_tokens", "completion_tokens", "total_tokens", "cached_tokens", "reasoning_tokens", "cache_hit_tokens",
    "prompt_cache_hit_tokens", "prompt_cache_miss_tokens",
)

try:
    from release_rc_acceptance import (  # type: ignore
        AcceptanceError,
        CoreProcess,
        RpcClient,
        RpcFailure,
    )
    _REUSE_IMPORT_ERROR: Exception | None = None
except Exception as exc:  # pragma: no cover - exercised only on missing checkout
    AcceptanceError = RuntimeError  # type: ignore
    CoreProcess = None  # type: ignore
    RpcClient = None  # type: ignore
    RpcFailure = RuntimeError  # type: ignore
    _REUSE_IMPORT_ERROR = exc


class BaselineError(Exception):
    """A static, non-secret baseline failure."""


class ProviderProtocolError(BaselineError):
    pass


def now_utc() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_text(text: str) -> str:
    return sha256_bytes(text.encode("utf-8"))


def sha256_file(path: Path) -> str | None:
    try:
        digest = hashlib.sha256()
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
        return digest.hexdigest()
    except OSError:
        return None


def canonical_hash(value: Any) -> str:
    return sha256_text(json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")))


def sanitize(text: str, secrets: Sequence[str] = ()) -> str:
    result = str(text)
    for secret in secrets:
        if secret:
            result = result.replace(secret, "[REDACTED]")
    result = re.sub(r"(?i)authorization:\s*bearer\s+\S+", "Authorization: Bearer [REDACTED]", result)
    result = re.sub(r"(?i)x-api-key:\s*\S+", "x-api-key: [REDACTED]", result)
    result = re.sub(r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{16,}", "Bearer [REDACTED]", result)
    return result


def _read_bounded_file(path: Path, byte_limit: int, label: str) -> bytes:
    try:
        with contextlib.ExitStack() as stack:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            stack.callback(os.close, fd)
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= byte_limit:
                raise BaselineError(label + " must be a nonempty regular file within its size limit")
            with os.fdopen(fd, "rb", closefd=False) as handle:
                raw = handle.read(byte_limit + 1)
            if not 0 < len(raw) <= byte_limit:
                raise BaselineError(label + " is empty or exceeds its size limit")
            return raw
    except OSError as exc:
        raise BaselineError(label + " cannot be read") from exc


def _decode_json(raw: bytes, label: str) -> Any:
    def unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        result: dict[str, Any] = {}
        for key, value in pairs:
            if key in result:
                raise BaselineError(label + " contains a duplicate field")
            result[key] = value
        return result

    try:
        return json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
    except (UnicodeError, ValueError, RecursionError) as exc:
        raise BaselineError(label + " is not valid UTF-8 JSON") from exc


def _safe_relative(path: str) -> str:
    if not isinstance(path, str) or not path or "\\" in path or "\x00" in path:
        raise BaselineError("manifest path is invalid")
    pure = PurePosixPath(path)
    if pure.is_absolute() or any(part in ("", ".", "..") for part in pure.parts):
        raise BaselineError("manifest path escapes the workspace")
    return path


def _text_field(value: Any, name: str, *, nonempty: bool = True) -> str:
    if not isinstance(value, str) or (nonempty and not value):
        raise BaselineError("manifest field is invalid: " + name)
    if len(value.encode("utf-8")) > 32768:
        raise BaselineError("manifest field is too large: " + name)
    if "\x00" in value:
        raise BaselineError("manifest field contains NUL: " + name)
    return value


def load_manifest(path: Path | str) -> dict[str, Any]:
    manifest_path = Path(path)
    if not manifest_path.is_absolute():
        manifest_path = ROOT / manifest_path
    raw = _read_bounded_file(manifest_path, MAX_MANIFEST_BYTES, "manifest")
    data = _decode_json(raw, "manifest")
    if not isinstance(data, dict):
        raise BaselineError("manifest root must be an object")
    if data.get("schema_version") != 1:
        raise BaselineError("manifest schema_version must be 1")
    suite_id = _text_field(data.get("suite_id"), "suite_id")
    if suite_id != "baseline-v1":
        raise BaselineError("manifest suite_id must be baseline-v1")
    model = data.get("model")
    if not isinstance(model, dict):
        raise BaselineError("manifest model must be an object")
    if model.get("provider_id") != PROVIDER_ID or model.get("model_id") != MODEL_ID:
        raise BaselineError("manifest model must be deep_seek/deepseek-flash")
    tasks_raw = data.get("tasks")
    if not isinstance(tasks_raw, list) or len(tasks_raw) != 2:
        raise BaselineError("baseline-v1 requires exactly two tasks")
    tasks: list[dict[str, Any]] = []
    seen: set[str] = set()
    for raw_task in tasks_raw:
        if not isinstance(raw_task, dict):
            raise BaselineError("task must be an object")
        task_id = _text_field(raw_task.get("id"), "task.id")
        if task_id in seen:
            raise BaselineError("duplicate task id")
        seen.add(task_id)
        kind = _text_field(raw_task.get("kind"), "task.kind")
        if kind not in ("single_file_fix", "cross_file_edit"):
            raise BaselineError("task kind is not supported")
        prompt = _text_field(raw_task.get("prompt"), "task.prompt")
        timeout = raw_task.get("timeout_seconds")
        if not isinstance(timeout, int) or isinstance(timeout, bool) or not 30 <= timeout <= 300:
            raise BaselineError("task timeout_seconds must be 30..300")
        max_steps = raw_task.get("max_steps", 12)
        max_tools = raw_task.get("max_tool_calls", 8)
        max_requests = raw_task.get("max_requests", 12)
        for label, value, upper in (
            ("max_steps", max_steps, 32),
            ("max_tool_calls", max_tools, 32),
            ("max_requests", max_requests, 64),
        ):
            if not isinstance(value, int) or isinstance(value, bool) or not 1 <= value <= upper:
                raise BaselineError("task " + label + " is invalid")
        initial = raw_task.get("initial_files")
        final = raw_task.get("final_files")
        if not isinstance(initial, dict) or not initial or not isinstance(final, dict) or not final:
            raise BaselineError("task initial/final files are required")
        allowed = raw_task.get("allowed_paths")
        if not isinstance(allowed, list) or not allowed or not all(isinstance(x, str) for x in allowed):
            raise BaselineError("task allowed_paths is invalid")
        allowed_set: set[str] = set()
        for item in allowed:
            allowed_set.add(_safe_relative(item))
        write_order = raw_task.get("write_order")
        if not isinstance(write_order, list) or not write_order or not all(isinstance(x, str) for x in write_order):
            raise BaselineError("task write_order is invalid")
        write_order = [_safe_relative(x) for x in write_order]
        if len(write_order) != len(set(write_order)):
            raise BaselineError("write_order contains duplicate paths")
        if set(write_order) != set(final):
            raise BaselineError("write_order must match final_files")
        for path, content in initial.items():
            _safe_relative(path)
            _text_field(content, "initial file content", nonempty=False)
            if len(content.encode("utf-8")) > 1_000_000:
                raise BaselineError("initial file exceeds size limit")
        for path, content in final.items():
            _safe_relative(path)
            if path not in allowed_set:
                raise BaselineError("final file is outside allowed_paths")
            if path not in initial:
                raise BaselineError("final file does not exist initially")
            _text_field(content, "final file content", nonempty=False)
            if len(content.encode("utf-8")) > 1_000_000:
                raise BaselineError("final file exceeds size limit")
        test_command = raw_task.get("test_command")
        if not isinstance(test_command, list) or not 1 <= len(test_command) <= 16:
            raise BaselineError("task test_command is invalid")
        for arg in test_command:
            _text_field(arg, "test_command argument", nonempty=True)
        if any("\x00" in arg for arg in test_command):
            raise BaselineError("test_command contains NUL")
        task = {
            "id": task_id,
            "kind": kind,
            "prompt": prompt,
            "timeout_seconds": timeout,
            "max_steps": max_steps,
            "max_tool_calls": max_tools,
            "max_requests": max_requests,
            "allowed_paths": sorted(allowed_set),
            "initial_files": initial,
            "final_files": final,
            "write_order": write_order,
            "test_command": test_command,
            "initial_sha256": {p: sha256_text(c) for p, c in initial.items()},
            "final_sha256": {p: sha256_text(c) for p, c in final.items()},
        }
        tasks.append(task)
    if set(seen) != FIXED_TASK_IDS:
        raise BaselineError("baseline-v1 task ids must be single-file-fix and cross-file-edit")
    kinds = {task["id"]: task["kind"] for task in tasks}
    if kinds["single-file-fix"] != "single_file_fix" or kinds["cross-file-edit"] != "cross_file_edit":
        raise BaselineError("baseline-v1 task kinds are fixed")
    return {
        "schema_version": 1,
        "suite_id": suite_id,
        "model": {"provider_id": PROVIDER_ID, "model_id": MODEL_ID},
        "tasks": tasks,
        "manifest_sha256": sha256_bytes(raw),
        "manifest_path": str(manifest_path),
    }


def _task_budget(budget: Any, task: Mapping[str, Any]) -> dict[str, int]:
    if not isinstance(budget, dict) or set(budget) != {"max_requests", "max_tokens"}:
        raise BaselineError("real task budget must specify request and cumulative token limits")
    requests, tokens = budget["max_requests"], budget["max_tokens"]
    if type(requests) is not int or not 1 <= requests <= task["max_requests"]:
        raise BaselineError("real task request budget exceeds the task bound or is invalid")
    if type(tokens) is not int or not MAX_OUTPUT_TOKENS < tokens <= MAX_REAL_TASK_TOKENS:
        raise BaselineError("real task token budget is outside the supported bounds")
    return {"max_requests": requests, "max_tokens": tokens}


@dataclass(frozen=True)
class _ApprovedPricing:
    version: str
    currency: str
    input_micros_per_million: int
    output_micros_per_million: int
    cached_input_micros_per_million: int | None
    max_estimated_micros: int
    planned_upper_micros: int

    def upper_micros(self, max_tokens: int) -> int:
        highest = max(self.input_micros_per_million, self.output_micros_per_million,
                      self.cached_input_micros_per_million or 0)
        return _price_upper_micros(max_tokens, highest)

    def core_price(self) -> dict[str, Any]:
        cached = self.cached_input_micros_per_million
        return {
            "selection": {"provider_id": PROVIDER_ID, "model_id": MODEL_ID},
            "version": self.version,
            "currency": self.currency,
            "input_per_million": self.input_micros_per_million / MICROS_PER_UNIT,
            "output_per_million": self.output_micros_per_million / MICROS_PER_UNIT,
            "cached_input_per_million": cached / MICROS_PER_UNIT if cached is not None else None,
        }

    def summary(self) -> dict[str, Any]:
        return {
            "currency": self.currency,
            "price_version": self.version,
            "max_estimated_micros": self.max_estimated_micros,
            "planned_upper_micros": self.planned_upper_micros,
            "input_micros_per_million": self.input_micros_per_million,
            "output_micros_per_million": self.output_micros_per_million,
            "cached_input_micros_per_million": self.cached_input_micros_per_million,
            "scope": "all_selected_tasks",
            "basis": "approved_token_limit_times_highest_rate_rounded_up",
            "provider_billing_limit": False,
        }


def _price_upper_micros(tokens: int, highest_rate: int) -> int:
    return (tokens * highest_rate + MICROS_PER_UNIT - 1) // MICROS_PER_UNIT


def _approved_pricing(value: Any, total_tokens: int) -> _ApprovedPricing:
    rate_fields = ("input_micros_per_million", "output_micros_per_million", "cached_input_micros_per_million")
    if not isinstance(value, dict) or set(value) != {"version", "currency", "max_estimated_micros", *rate_fields}:
        raise BaselineError("real pricing must use the closed version 2 fields")
    version, currency, ceiling = value["version"], value["currency"], value["max_estimated_micros"]
    if (not isinstance(version, str) or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", version)
            or not isinstance(currency, str) or not re.fullmatch(r"[A-Z]{3}", currency)):
        raise BaselineError("real pricing must identify a version and ISO-style currency")
    if type(ceiling) is not int or not 1 <= ceiling <= MAX_CORE_PRICE_MICROS:
        raise BaselineError("real pricing ceiling must be a positive integer in currency micros")
    rates = [value[key] for key in rate_fields]
    for key, rate in zip(rate_fields, rates):
        if key == "cached_input_micros_per_million" and rate is None:
            continue
        if type(rate) is not int or not 0 <= rate <= MAX_CORE_PRICE_MICROS:
            raise BaselineError("real pricing rates must be non-negative integers in micros")
    highest = max(rate for rate in rates if rate is not None)
    if highest == 0:
        raise BaselineError("real pricing must specify at least one positive rate")
    upper = _price_upper_micros(total_tokens, highest)
    if upper > ceiling:
        raise BaselineError("real pricing ceiling is below the planned upper estimate")
    return _ApprovedPricing(version, currency, *rates, ceiling, upper)


def _approved_account_limit(value: Any, *, currency: str, planned_upper: Any, ceiling: Any) -> Mapping[str, Any]:
    fields = {"kind", "scope", "currency", "limit_micros", "evidence_sha256"}
    if not isinstance(value, dict) or set(value) != fields:
        raise BaselineError("account limit must use the closed version 4 fields")
    if value["kind"] != "provider_hard_spend" or value["scope"] != "dedicated_run":
        raise BaselineError("account limit must be a provider-enforced hard limit dedicated to this run")
    if value["currency"] != currency:
        raise BaselineError("account limit currency must match approved pricing")
    limit = value["limit_micros"]
    if (any(type(n) is not int for n in (planned_upper, limit, ceiling))
            or not 1 <= planned_upper <= limit <= ceiling <= MAX_CORE_PRICE_MICROS):
        raise BaselineError("account limit must cover the planned upper estimate without exceeding the approved ceiling")
    evidence = value["evidence_sha256"]
    if not isinstance(evidence, str) or re.fullmatch(r"[0-9a-f]{64}", evidence) is None:
        raise BaselineError("account limit must bind the operator-reviewed evidence digest")
    return MappingProxyType(value)


@dataclass(frozen=True)
class _ApprovedRealPlan:
    version: int
    sha256: str
    manifest_sha256: str
    endpoint: str
    account_ref: str = field(repr=False)
    budgets: Mapping[str, Mapping[str, int]]
    pricing: _ApprovedPricing | None = None
    artifacts: Mapping[str, str] | None = None
    run_ref: str | None = None
    account_limit: Mapping[str, Any] | None = None

    def account_limit_summary(self) -> dict[str, Any]:
        return {
            "account_limit_attestation": dict(self.account_limit) if self.account_limit is not None else None,
            "account_limit_verified_by_runner": False,
        }

    def meets_execution_plan_requirements(self) -> bool:
        # Only parsed plans reach here; their required pricing, artifact and
        # limit fields have already been validated by version.
        return self.version == REAL_EXECUTION_PLAN_VERSION

    def preflight_summary(self, *, artifact_hashes_checked: bool = False) -> dict[str, Any]:
        if not self.meets_execution_plan_requirements():
            execution_plan_check = "preflight_only_version"
        elif not artifact_hashes_checked:
            execution_plan_check = "artifact_hashes_not_checked"
        else:
            execution_plan_check = "offline_checks_passed"
        return {
            "status": "preflight_passed",
            "plan_version": self.version,
            "execution_plan_check": execution_plan_check,
            "plan_sha256": self.sha256,
            "run_ref": self.run_ref,
            "manifest_sha256": self.manifest_sha256,
            "endpoint": self.endpoint,
            "model": {"provider_id": PROVIDER_ID, "model_id": MODEL_ID, "wire_model": MODEL_ID},
            "budgets": {task_id: dict(budget) for task_id, budget in self.budgets.items()},
            "total_max_requests": sum(budget["max_requests"] for budget in self.budgets.values()),
            "total_max_tokens": sum(budget["max_tokens"] for budget in self.budgets.values()),
            "pricing": self.pricing.summary() if self.pricing else None,
            "pricing_gate_passed": self.pricing is not None,
            "approved_artifacts": dict(self.artifacts) if self.artifacts is not None else None,
            **self.account_limit_summary(),
            "artifact_hashes_checked": artifact_hashes_checked,
            "approval_availability_checked": False,
            "credential_checked": False,
            "network_called": False,
        }


def _load_approved_real_plan(
    path: Path, approved_sha256: str, manifest: Mapping[str, Any],
    tasks: Sequence[Mapping[str, Any]],
) -> _ApprovedRealPlan:
    """Validate the exact authorized plan; never resolve a credential or connect."""
    raw = _read_bounded_file(path, MAX_REAL_PLAN_BYTES, "real plan")
    plan_sha256 = sha256_bytes(raw)
    if not secrets.compare_digest(plan_sha256, approved_sha256):
        raise BaselineError("real plan differs from the approved digest")
    plan = _decode_json(raw, "real plan")
    fields = {"version", "endpoint", "model", "account_ref", "manifest_sha256", "budgets"}
    version = plan.get("version") if isinstance(plan, dict) else None
    if type(version) is not int or version not in (1, 2, 3, 4):
        raise BaselineError("real plan must have version 1, 2, 3 or 4")
    if version >= 2:
        fields.add("pricing")
    if version == 4:
        fields.add("account_limit")
    if version >= 3:
        fields.add("artifacts")
        if "run_ref" in plan:
            fields.add("run_ref")
            if not isinstance(plan["run_ref"], str) or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", plan["run_ref"]):
                raise BaselineError("real plan run_ref must be a non-secret run reference")
    if set(plan) != fields:
        raise BaselineError("real plan must use the closed fields for its version")
    if plan["endpoint"] != REAL_ENDPOINT:
        raise BaselineError("real plan endpoint is not supported")
    expected_model = {**manifest["model"], "wire_model": MODEL_ID}
    if plan["model"] != expected_model:
        raise BaselineError("real plan does not match the fixed model")
    account = plan["account_ref"]
    if not isinstance(account, str) or not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", account):
        raise BaselineError("real plan must name a non-secret account reference")
    if plan["manifest_sha256"] != manifest["manifest_sha256"]:
        raise BaselineError("real plan does not match the task manifest digest")
    budgets = plan["budgets"]
    if not isinstance(budgets, dict) or set(budgets) != {task["id"] for task in tasks}:
        raise BaselineError("real plan budgets must match the selected tasks exactly")
    budgets = MappingProxyType({
        task["id"]: MappingProxyType(_task_budget(budgets[task["id"]], task)) for task in tasks
    })
    pricing = (_approved_pricing(plan["pricing"], sum(budget["max_tokens"] for budget in budgets.values()))
               if version >= 2 else None)
    artifacts = plan.get("artifacts")
    if version >= 3:
        if (not isinstance(artifacts, dict) or set(artifacts) != {"core_sha256", "webui_sha256"}
                or any(not isinstance(digest, str) or re.fullmatch(r"[0-9a-f]{64}", digest) is None
                       for digest in artifacts.values())):
            raise BaselineError("artifact plan requires Core and WebUI SHA-256 digests")
        artifacts = MappingProxyType(artifacts)
    account_limit = None
    if version == 4 and pricing is not None:
        account_limit = _approved_account_limit(plan["account_limit"], currency=pricing.currency,
                                                planned_upper=pricing.planned_upper_micros,
                                                ceiling=pricing.max_estimated_micros)
    return _ApprovedRealPlan(version, plan_sha256, manifest["manifest_sha256"], plan["endpoint"], account, budgets, pricing,
                             artifacts, plan.get("run_ref"), account_limit)


def preflight_real_plan(
    path: Path, approved_sha256: str, manifest: Mapping[str, Any],
    tasks: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    return _load_approved_real_plan(path, approved_sha256, manifest, tasks).preflight_summary()


def _verified_artifact(source: Path, approved: str, label: str, copy_to: Path | None) -> None:
    """Hash the same bounded byte stream that will be launched from the private copy."""
    digest = hashlib.sha256()
    size = 0
    try:
        with contextlib.ExitStack() as stack:
            fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            stack.callback(os.close, fd)
            info = os.fstat(fd)
            if (not stat.S_ISREG(info.st_mode) or not info.st_mode & 0o111
                    or not 0 < info.st_size <= MAX_REAL_ARTIFACT_BYTES):
                raise BaselineError(label + " must be a bounded regular executable")
            handle = stack.enter_context(os.fdopen(fd, "rb", closefd=False))
            dest = (stack.enter_context(copy_to.open("xb")) if copy_to is not None else None)
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                size += len(chunk)
                if size > info.st_size:
                    raise BaselineError(label + " changed length during verification")
                digest.update(chunk)
                if dest is not None:
                    dest.write(chunk)
            if size != info.st_size or not secrets.compare_digest(digest.hexdigest(), approved):
                raise BaselineError(label + " differs from its approved digest")
        if copy_to is not None:
            copy_to.chmod(0o500)
    except OSError as exc:
        raise BaselineError(label + " cannot be verified") from exc


def _approved_artifacts(plan: _ApprovedRealPlan, core: Path, webui: Path,
                        stage: Path | None = None) -> tuple[Path, Path]:
    if plan.artifacts is None:
        raise BaselineError("real plan does not bind approved Core and WebUI artifacts")
    staged_core = stage / "progressive-agent" if stage is not None else None
    staged_webui = stage / "webui" if stage is not None else None
    _verified_artifact(core, plan.artifacts["core_sha256"], "Core artifact", staged_core)
    _verified_artifact(webui, plan.artifacts["webui_sha256"], "WebUI artifact", staged_webui)
    return staged_core or core, staged_webui or webui


@contextlib.contextmanager
def _open_real_approval_ledger(tmp: Path) -> Iterator[tuple[int, int]]:
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    with contextlib.ExitStack() as stack:
        parent = os.open(tmp, flags)
        stack.callback(os.close, parent)
        info = os.fstat(parent)
        if info.st_uid != os.geteuid() or info.st_mode & 0o022:
            raise BaselineError("approval ledger parent must be owned and not group/world-writable")
        try:
            os.mkdir(REAL_APPROVAL_LEDGER, 0o700, dir_fd=parent)
        except FileExistsError:
            pass
        ledger = os.open(REAL_APPROVAL_LEDGER, flags, dir_fd=parent)
        stack.callback(os.close, ledger)
        info = os.fstat(ledger)
        if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise BaselineError("approval ledger must be private and owned by the runner")
        yield parent, ledger


@contextlib.contextmanager
def _hold_real_account(tmp: Path, account_ref: str) -> Iterator[None]:
    """Serialize same-account runs in this workspace without consuming a plan."""
    try:
        import fcntl
    except ImportError as exc:
        raise BaselineError("real account locking is unavailable") from exc
    name = "account-" + sha256_text(account_ref)
    with contextlib.ExitStack() as stack:
        try:
            _, ledger = stack.enter_context(_open_real_approval_ledger(tmp))
            flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK
            lock = os.open(name, flags, 0o600, dir_fd=ledger)
            stack.callback(os.close, lock)
            info = os.fstat(lock)
            if (not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600
                    or info.st_uid != os.geteuid() or info.st_nlink != 1):
                raise BaselineError("account lock must be a private regular file owned by the runner")
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as exc:
                raise BaselineError("account already has an active baseline in this workspace") from exc
        except OSError as exc:
            raise BaselineError("real account lock cannot be acquired") from exc
        # Keep the inode in place: unlinking it could let a concurrent opener
        # lock a replacement independently of this descriptor.
        yield


def _claim_real_execution(tmp: Path, plan_sha256: str) -> None:
    """Consume an approved plan before suite startup, even on ambiguous failure."""
    if re.fullmatch(r"[0-9a-f]{64}", plan_sha256) is None:
        raise BaselineError("invalid approval digest")
    try:
        with contextlib.ExitStack() as stack:
            parent, ledger = stack.enter_context(_open_real_approval_ledger(tmp))
            try:
                claim = os.open(plan_sha256, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=ledger)
            except FileExistsError as exc:
                raise BaselineError("real plan approval has already been consumed in this workspace") from exc
            stack.callback(os.close, claim)
            # Do not remove the claim on errors: another request may already
            # have been sent if the process subsequently stops unexpectedly.
            os.fsync(claim)
            os.fsync(ledger)
            os.fsync(parent)
    except OSError as exc:
        raise BaselineError("real plan approval cannot be recorded durably") from exc


def _output_candidate(requested: str | None) -> Path:
    try:
        tmp = (ROOT / "tmp").resolve()
        if requested is None:
            candidate = tmp / (OUTPUT_PREFIX + datetime.now().strftime("%Y%m%d-%H%M%S") + "-" + secrets.token_hex(4))
        else:
            candidate = ROOT / Path(requested)
            if candidate.is_symlink():
                raise BaselineError("output directory may not be a symlink")
            candidate = candidate.resolve(strict=False)
        if candidate.parent != tmp or not candidate.name.startswith(OUTPUT_PREFIX):
            raise BaselineError("output must be a new tmp/harness-baseline-* directory")
        if candidate.exists() or candidate.is_symlink():
            raise BaselineError("output directory already exists")
    except (OSError, RuntimeError) as exc:
        raise BaselineError("output path cannot be checked") from exc
    return candidate


def create_output(requested: str | None = None) -> Path:
    candidate = _output_candidate(requested)
    try:
        candidate.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        candidate.mkdir(mode=0o700)
        os.chmod(candidate, 0o700)
    except FileExistsError as exc:
        raise BaselineError("output directory already exists") from exc
    except OSError as exc:
        raise BaselineError("output directory cannot be created") from exc
    return candidate


def _ensure_dir(path: Path) -> None:
    # Create every missing ancestor with 0700 without changing an existing
    # operator-owned parent (for example the repository tmp directory).
    if path.exists() or path.is_symlink():
        if path.is_symlink() or not path.is_dir():
            raise BaselineError("workspace directory is not a regular directory")
        return
    missing: list[Path] = []
    current = path
    while not current.exists() and not current.is_symlink():
        missing.append(current)
        parent = current.parent
        if parent == current:
            break
        current = parent
    for directory in reversed(missing):
        try:
            directory.mkdir(mode=0o700)
        except FileExistsError:
            pass
        if directory.is_symlink() or not directory.is_dir():
            raise BaselineError("workspace directory is not a regular directory")
        os.chmod(directory, 0o700)


def _write_text(path: Path, text: str, mode: int = 0o600, exclusive: bool = False) -> None:
    _ensure_dir(path.parent)
    flags = "x" if exclusive else "w"
    with path.open(flags, encoding="utf-8") as handle:
        handle.write(text)
    os.chmod(path, mode)


def _write_report(path: Path, value: Any) -> None:
    _write_text(path, json.dumps(value, ensure_ascii=False, indent=2) + "\n", 0o600, exclusive=True)


def workspace_socket_path(data_dir: str | Path) -> str:
    return str(data_dir) + WORKSPACES_SOCKET_PATH


def _require_short_data_dir(data_dir: Path) -> Path:
    """Fail with a readable error before Core hits the AF_UNIX pathname limit."""
    length = len(os.fsencode(str(data_dir)))
    total = length + len(WORKSPACES_SOCKET_PATH)
    if total > MAX_WORKSPACES_SOCKET_BYTES:
        raise BaselineError(
            f"task data_dir is {length} bytes and the workspaces socket path would be {total} bytes, "
            f"above the AF_UNIX limit of {MAX_WORKSPACES_SOCKET_BYTES} bytes; "
            "move TMPDIR to a shorter absolute path"
        )
    return data_dir


def task_runtime_root(task_id: str) -> Path:
    """Create a private short-lived runtime root for one task.

    Core keeps the workspaces socket under data_dir/workspaces/workspaces.sock,
    so per-task data must live on a short path.  The operator-visible output
    directory is unchanged; only the disposable Core runtime state is staged
    under the system temporary directory and removed after the task.
    """
    label = re.sub(r"[^A-Za-z0-9_-]", "-", task_id)[:24].strip("-") or "task"
    try:
        root = Path(tempfile.mkdtemp(prefix="pa-hb-" + label + "-", dir=tempfile.gettempdir()))
    except OSError as exc:
        raise BaselineError("task runtime directory cannot be created") from exc
    info = root.stat()
    if root.is_symlink() or not stat.S_ISDIR(info.st_mode):
        shutil.rmtree(root, ignore_errors=True)
        raise BaselineError("task runtime path is not a regular directory")
    if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
        shutil.rmtree(root, ignore_errors=True)
        raise BaselineError("task runtime directory must be private and owned by the runner")
    _require_short_data_dir(root / "data")
    return root


def _git_evidence_env() -> dict[str, str]:
    # Never pass caller credentials or executable/config overrides to Git.
    return {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}


def _git_head() -> str | None:
    try:
        result = subprocess.run(
            ["git", "-C", str(ROOT), "rev-parse", "HEAD"],
            env=_git_evidence_env(), check=True, capture_output=True, text=True, timeout=10,
        )
        return result.stdout.strip() or None
    except Exception:
        return None


def _git_dirty() -> bool | None:
    try:
        result = subprocess.run(
            ["git", "-C", str(ROOT), "-c", "core.fsmonitor=false", "status", "--porcelain"],
            env=_git_evidence_env(), check=True, capture_output=True, text=True, timeout=10,
        )
        return bool(result.stdout.strip())
    except Exception:
        return None


def environment(manifest: Mapping[str, Any], core: Path, webui: Path) -> dict[str, Any]:
    return {
        "head": _git_head(),
        "dirty": _git_dirty(),
        "core": core.name,
        "webui": webui.name,
        "core_sha256": sha256_file(core),
        "webui_sha256": sha256_file(webui),
        "manifest_sha256": manifest.get("manifest_sha256"),
        "python": sys.version.split()[0],
        "platform": platform.platform(),
        "machine": platform.machine(),
    }


class _ProviderHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, _format: str, *_args: Any) -> None:
        return

    def _json_error(self, status: int, message: str) -> None:
        payload = json.dumps({"error": {"message": message}}, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        try:
            self.wfile.write(payload)
        except OSError:
            pass
        self.close_connection = True

    def do_POST(self) -> None:
        owner: LoopbackProvider = self.server.owner  # type: ignore[attr-defined]
        if self.path not in ("/v1/chat/completions", "/chat/completions"):
            self._json_error(404, "not found")
            return
        if self.headers.get("Authorization") != "Bearer " + owner.key:
            self._json_error(401, "unauthorized")
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            size = 0
        if size <= 0 or size > MAX_HTTP_BODY:
            self._json_error(413, "body size")
            return
        try:
            body = json.loads(self.rfile.read(size).decode("utf-8"))
            result = owner.next_response(body)
        except Exception:
            self._json_error(500, "fixture protocol")
            return
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            for chunk in result:
                self.wfile.write(("data: " + json.dumps(chunk, ensure_ascii=False, separators=(",", ":")) + "\n\n").encode("utf-8"))
                self.wfile.flush()
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            return
        finally:
            self.close_connection = True


class LoopbackProvider:
    """Strict loopback Chat Completions fixture with deterministic tool calls."""

    def __init__(self, task: Mapping[str, Any], *, run_project_test: bool = False) -> None:
        self.task = task
        self.run_project_test = run_project_test
        self.test_exits: list[int] = []
        self.key = "fixture-" + secrets.token_hex(16)
        self.lock = threading.Lock()
        self.requests = 0
        self.tool_calls = 0
        self.final_sent = False
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), _ProviderHandler)
        self.server.daemon_threads = True
        self.server.block_on_close = False
        self.server.owner = self  # type: ignore[attr-defined]
        self.thread = threading.Thread(target=self.server.serve_forever, name="baseline-provider", daemon=True)
        self.started = False

    @property
    def tool_names(self) -> tuple[str, ...]:
        if self.run_project_test:
            return ("command_execute", "file_read", "file_edit", "command_execute")
        return ("file_write",) * len(self.task["write_order"])

    @property
    def port(self) -> int:
        return int(self.server.server_address[1])

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}/v1"

    def start(self) -> "LoopbackProvider":
        self.thread.start()
        self.started = True
        return self

    def stop(self) -> None:
        if not self.started:
            return
        try:
            self.server.shutdown()
        finally:
            self.server.server_close()
            self.thread.join(timeout=3)
        self.started = False

    def _usage(self, n: int) -> dict[str, int]:
        prompt = 100 + n * 11
        completion = 5 + n
        return {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}

    def _chunk(self, delta: Mapping[str, Any], finish_reason: str | None, usage: Mapping[str, int] | None = None) -> dict[str, Any]:
        chunk: dict[str, Any] = {
            "id": "fixture-chat",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": MODEL_ID,
            "choices": [{"index": 0, "delta": dict(delta), "finish_reason": finish_reason}],
        }
        if usage is not None:
            chunk["usage"] = dict(usage)
        return chunk

    def _project_test_step(self, n: int, messages: list[dict[str, Any]]) -> dict[str, Any] | None:
        """Require the prior tool receipt in the next model request before advancing."""
        path = self.task["write_order"][0]
        latest = next((m for m in reversed(messages) if m.get("role") == "tool"), {})
        receipt = json.loads(latest["content"]) if n > 1 else {}
        if n > 1 and (latest["tool_call_id"] != f"baseline-{n - 1}" or receipt["status"] != "completed"):
            raise ProviderProtocolError("missing completed result for the preceding tool call")
        result = receipt.get("result", {})
        if n in (2, 5):
            script = result["scripts"][0]
            expected = 1 if n == 2 else 0
            output = script["stderr"]["preview"]
            if (script["exit_code"] != expected or result["business_success"] is not (expected == 0)
                    or ("FAILED" if expected else "OK") not in output):
                raise ProviderProtocolError("original unittest outcome did not reach the model")
            self.test_exits.append(script["exit_code"])
            return {"path": path} if n == 2 else None
        if n == 3:
            before = self.task["initial_files"][path]
            if result["preview"] != before or result["sha256"] != self.task["initial_sha256"][path]:
                raise ProviderProtocolError("file.read did not return the expected source and SHA")
            return {"description": "Fix the failing original test", "path": path,
                    "expected_sha256": result["sha256"],
                    "edits": [{"old": before, "new": self.task["final_files"][path]}]}
        if n == 4 and result.get("sha256") != self.task["final_sha256"][path]:
            raise ProviderProtocolError("file.edit did not publish the expected revision")
        return {"description": "Run the original project test",
                "scripts": [{"executor": "bash", "args": ["-c", shlex.join(self.task["test_command"])]}]}

    def next_response(self, body: Mapping[str, Any]) -> list[dict[str, Any]]:
        if not isinstance(body, dict) or body.get("model") != MODEL_ID:
            raise ProviderProtocolError("fixture model mismatch")
        messages = body.get("messages")
        if not isinstance(messages, list) or not messages:
            raise ProviderProtocolError("fixture messages missing")
        prompt = self.task["prompt"]
        user_blob = "\n".join(str(item.get("content", "")) for item in messages if isinstance(item, dict) and item.get("role") == "user")
        if prompt not in user_blob:
            raise ProviderProtocolError("fixture prompt mismatch")
        with self.lock:
            self.requests += 1
            n = self.requests
            tool_names = self.tool_names
            if n > len(tool_names) + 1:
                raise ProviderProtocolError("fixture received too many requests")
            args = None
            if self.run_project_test:
                args = self._project_test_step(n, messages)
            elif n <= len(tool_names):
                path = self.task["write_order"][n - 1]
                args = {"description": "Apply the baseline task file edit", "path": path,
                        "content": self.task["final_files"][path], "expected_sha256": self.task["initial_sha256"][path]}
            if args is not None:
                call = {"index": 0, "id": f"baseline-{n}", "type": "function",
                        "function": {"name": tool_names[n - 1],
                                     "arguments": json.dumps(args, ensure_ascii=False, separators=(",", ":"))}}
                self.tool_calls += 1
                usage = self._usage(n)
                return [
                    self._chunk({"role": "assistant", "reasoning_content": "baseline loopback reasoning", "tool_calls": [call]}, None),
                    self._chunk({}, "tool_calls", usage),
                ]
            self.final_sent = True
            text = FINAL_MARKER + " " + str(self.task["id"])
            if self.run_project_test:
                text += " The original unittest failed before the edit and passed after it."
            return [
                self._chunk({"role": "assistant", "content": text}, "stop", self._usage(n)),
            ]


def write_core_config(
    task_root: Path, webui: Path | None, *,
    provider_port: int | None = None, real_plan: _ApprovedRealPlan | None = None,
    task_id: str | None = None, cumulative_budget: Mapping[str, int] | None = None,
    workspace_dir: Path | None = None,
) -> tuple[Path, dict[str, Path], dict[str, str]]:
    if real_plan is not None:
        if provider_port is not None or cumulative_budget is not None or task_id not in real_plan.budgets:
            raise BaselineError("real config must use only the authorized task and its frozen budget")
        cumulative_budget = real_plan.budgets[task_id]
        endpoint = real_plan.endpoint
        provider_name = "Baseline approved DeepSeek"
    elif provider_port is not None and task_id is None:
        endpoint = f"http://127.0.0.1:{provider_port}/v1"
        provider_name = "Baseline loopback DeepSeek"
    else:
        raise BaselineError("baseline config requires an explicit transport")
    dirs = {
        "config": task_root / "config",
        "data": task_root / "data",
        "workspace": task_root / "workspace" if workspace_dir is None else Path(workspace_dir),
        "home": task_root / "home",
        "tmp": task_root / "tmp",
        "cache": task_root / "cache",
    }
    for path in dirs.values():
        _ensure_dir(path)
    dirs = {name: path.resolve() for name, path in dirs.items()}
    # Capability metadata alone does not send a thinking override. The public
    # DeepSeek endpoint defaults to thinking, so bind a concrete off mapping.
    thinking_enabled = real_plan is not None
    thinking_mapping = (
        f'default_thinking_level = "none"\nthinking_levels = ["none"]\n'
        f'[catalog.providers.{PROVIDER_ID}.models.{MODEL_ID}.thinking_level_map.none]\n'
        'thinking = false\n' if thinking_enabled else ""
    )
    catalog = f'''
[catalog]
default = {{ provider_id = "{PROVIDER_ID}", model_id = "{MODEL_ID}" }}

[catalog.providers.{PROVIDER_ID}]
name = "{provider_name}"
enabled = true
profile = "deep_seek"
base_url = {json.dumps(endpoint)}
api_key_env = "{PROVIDER_KEY_ENV}"

[catalog.providers.{PROVIDER_ID}.models.{MODEL_ID}]
wire_model = "{MODEL_ID}"
enabled = true
context_window = {FIXTURE_CONTEXT_WINDOW_TOKENS}
max_output_tokens = {MAX_OUTPUT_TOKENS}
vision = false
thinking = {str(thinking_enabled).lower()}
tools = true
{thinking_mapping}'''
    ingress_command = ""
    if webui is not None:
        ingress_command = "command = " + json.dumps(str(webui)) + "\n"
    budget_config = ""
    if cumulative_budget is not None:
        budget_config = (
            "[runtime.cumulative]\n"
            f"max_requests = {cumulative_budget['max_requests']}\n"
            f"max_tokens = {cumulative_budget['max_tokens']}\n\n"
        )
    if real_plan is not None and real_plan.pricing is not None:
        rate = real_plan.pricing.core_price()
        budget_config += (
            "[[runtime.cumulative.prices]]\n"
            + f'selection = {{ provider_id = "{PROVIDER_ID}", model_id = "{MODEL_ID}" }}\n'
            + f'version = {json.dumps(rate["version"])}\ncurrency = {json.dumps(rate["currency"])}\n'
            + "".join(f"{key} = {rate[key]}\n" for key in (
                "input_per_million", "output_per_million", "cached_input_per_million",
            ) if rate[key] is not None)
            + "\n"
        )
    config = f'''data_dir = {json.dumps(str(dirs["data"]))}
workspace_dir = {json.dumps(str(dirs["workspace"]))}
log_level = "info"

[ingress]
{ingress_command}env_allowlist = ["PATH", "HOME", "PA_DEBUG_UI_TOKEN"]
startup_timeout_ms = 180000
shutdown_timeout_ms = 5000
restart_attempts = 0

[ingress.config]
bind = "127.0.0.1"
port = 0
token_env = "{INGRESS_TOKEN_ENV}"

[runtime]
max_steps = 12
max_tool_calls = 8
max_requests = 12
max_turn_seconds = 120
approval_timeout_seconds = 60
# Leave room for the complete H-10 registry plus cross-file tool evidence.
# This is a loopback fixture allowance, not a production budget or quality claim.
context_budget_tokens = {BASELINE_CONTEXT_BUDGET_TOKENS}
model_retry_limit = 0

[runtime.compaction]
enabled = false

{budget_config}[tools]
timeout_ms = 30000
preview_bytes = 16384
max_output_bytes = 1048576
max_file_bytes = 8388608
''' + catalog
    path = dirs["config"] / "baseline.toml"
    _write_text(path, config, 0o600, exclusive=True)
    return path, dirs, {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": str(dirs["home"]),
        "TMPDIR": str(dirs["tmp"]),
        "XDG_CACHE_HOME": str(dirs["cache"]),
        "LANG": "C.UTF-8",
    }


def _resolve_real_key(plan: _ApprovedRealPlan, operator_env: Mapping[str, str]) -> str:
    if operator_env.get(REAL_ACCOUNT_REF_ENV) != plan.account_ref:
        raise BaselineError("real credential account reference does not match the approved plan")
    key = operator_env.get(PROVIDER_KEY_ENV, "")
    if re.fullmatch(r"[!-~]{1,1024}", key) is None:
        raise BaselineError("real credential is unavailable or is not a valid bearer value")
    return key


def _prepare_real_core(
    task_root: Path, webui: Path, plan: _ApprovedRealPlan, task_id: str,
    operator_env: Mapping[str, str], *, workspace_dir: Path | None = None,
) -> tuple[Path, dict[str, str], dict[str, str]]:
    """Stage native Core settings and return separate base and secret-bearing environments."""
    if task_id not in plan.budgets:
        raise BaselineError("real task is not authorized by this plan")
    key = _resolve_real_key(plan, operator_env)
    config, _dirs, base_env = write_core_config(task_root, webui, real_plan=plan, task_id=task_id,
                                                workspace_dir=workspace_dir)
    core_env = {**base_env, PROVIDER_KEY_ENV: key}
    return config, base_env, core_env


def _message_texts(messages: Sequence[Mapping[str, Any]]) -> str:
    parts: list[str] = []
    for item in messages:
        message = item.get("message") if isinstance(item, dict) else None
        if isinstance(message, dict):
            for key in ("content", "display_content"):
                value = message.get(key)
                if isinstance(value, str):
                    parts.append(value)
        if isinstance(item, dict) and isinstance(item.get("display_content"), str):
            parts.append(item["display_content"])
    return "\n".join(parts)


def _read_events(client: Any, session_id: str) -> list[dict[str, Any]]:
    events: list[dict[str, Any]] = []
    after = "0"
    for _ in range(200):
        result = client.rpc("session.events", {"session_id": session_id, "after_seq": after, "limit": 100})
        batch = result.get("events") if isinstance(result, dict) else None
        if not isinstance(batch, list):
            raise BaselineError("session.events returned no event list")
        events.extend(item for item in batch if isinstance(item, dict))
        next_seq = result.get("next_seq") if isinstance(result, dict) else None
        if not isinstance(next_seq, str) or next_seq == after or len(batch) < 100:
            break
        after = next_seq
    return events



def _wait_task(
    client: Any, session_id: str, task: Mapping[str, Any], *, fixture_marker: bool = True,
) -> tuple[dict[str, Any], list[dict[str, Any]], list[dict[str, Any]]]:
    deadline = time.monotonic() + task["timeout_seconds"] + (30 if fixture_marker else 0)
    denials: list[dict[str, Any]] = []
    seen: set[str] = set()
    while time.monotonic() < deadline:
        state = client.rpc("session.state", {"session_id": session_id})
        if not isinstance(state, dict):
            raise BaselineError("session.state returned a non-object")
        pending = state.get("pending_approval_id")
        if isinstance(pending, str) and pending:
            if pending in seen:
                raise BaselineError("same approval remained pending after denial")
            seen.add(pending)
            # Declared writes in this runner's isolated primary root need no
            # operator approval. Never let this client approve a different scope.
            decision = client.rpc("approval.decide", {
                "session_id": session_id,
                "approval_id": pending,
                "approved": False,
                "reason": "unexpected human approval in the noninteractive baseline",
            })
            denials.append({
                "approval_id": pending,
                "effective": decision.get("effective") if isinstance(decision, dict) else None,
            })
        messages: list[dict[str, Any]] = []
        if fixture_marker:
            transcript = client.rpc("session.transcript", {"session_id": session_id, "after_seq": "0", "limit": 128})
            raw = transcript.get("messages") if isinstance(transcript, dict) else None
            messages = [item for item in raw if isinstance(item, dict)] if isinstance(raw, list) else []
            done = FINAL_MARKER in _message_texts(messages)
        else:
            runs = state.get("runs")
            done = isinstance(runs, list) and any(isinstance(run, dict) and run.get("finished_at") for run in runs)
        if done and state.get("active_run_id") is None:
            return state, messages, denials
        controls = state.get("controls")
        if isinstance(controls, dict) and controls.get("needs_review"):
            raise BaselineError("session entered needs_review")
        if isinstance(controls, dict) and controls.get("budget_exhausted") and state.get("active_run_id") is None:
            return state, messages, denials
        time.sleep(0.05)
    raise BaselineError("task run timed out")


def _numeric_usage(value: Any) -> dict[str, int] | None:
    if not isinstance(value, dict):
        return None
    result: dict[str, int] = {}
    for key in USAGE_FIELDS:
        item = value.get(key)
        if isinstance(item, int) and not isinstance(item, bool) and item >= 0:
            result[key] = item
    return result or None


def _add_usage(left: dict[str, int] | None, right: dict[str, int] | None) -> dict[str, int] | None:
    if left is None and right is None:
        return None
    merged: dict[str, int] = {}
    for key in USAGE_FIELDS:
        values = []
        if left is not None and key in left:
            values.append(left[key])
        if right is not None and key in right:
            values.append(right[key])
        if values:
            merged[key] = sum(values)
    return merged or None


def fixture_usage(tool_calls: int) -> dict[str, int]:
    requests = tool_calls + 1
    prompt = sum(100 + index * 11 for index in range(1, requests + 1))
    completion = sum(5 + index for index in range(1, requests + 1))
    return {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}


def usage_report(state_usage: Any, events: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    state = state_usage if isinstance(state_usage, dict) else {}
    totals = _numeric_usage(state.get("totals"))
    purposes: dict[str, dict[str, Any]] = {
        "main": {"requests": 0, "usage": None},
        "auto_approval": {"requests": 0, "usage": None},
        "context_summary": {"requests": 0, "usage": None},
        "other": {"requests": 0, "usage": None},
    }
    missing = 0
    failed = 0
    failed_without_usage = 0
    all_usage: dict[str, int] | None = None
    for event in events:
        kind = event.get("type") or event.get("kind")
        payload = event.get("payload") if isinstance(event.get("payload"), dict) else {}
        if kind == "model.response":
            purpose = payload.get("purpose")
            bucket = purpose if purpose in purposes else "other"
            purposes[bucket]["requests"] += 1
            raw = _numeric_usage(payload.get("usage"))
            if raw is None:
                missing += 1
            purposes[bucket]["usage"] = _add_usage(purposes[bucket]["usage"], raw)
            all_usage = _add_usage(all_usage, raw)
        elif kind == "context.summary":
            purposes["context_summary"]["requests"] += 1
            raw = _numeric_usage(payload.get("usage"))
            if raw is None:
                missing += 1
            purposes["context_summary"]["usage"] = _add_usage(purposes["context_summary"]["usage"], raw)
            all_usage = _add_usage(all_usage, raw)
        elif kind == "model.failed":
            failed += 1
            failed_without_usage += 1
    if totals is None:
        totals = all_usage
    if not isinstance(state.get("requests"), int):
        state_requests = sum(item["requests"] for item in purposes.values())
    else:
        state_requests = state["requests"]
    if not isinstance(state.get("missing_usage"), int):
        state_missing = missing
    else:
        state_missing = state["missing_usage"]
    unknown_fields: list[str] = []
    if totals is None:
        unknown_fields.append("usage.totals")
    if state.get("requests") is None:
        unknown_fields.append("usage.requests")
    if state.get("missing_usage") is None:
        unknown_fields.append("usage.missing_usage")
    return {
        "source": "loopback_fixture",
        "synthetic": True,
        "requests": state_requests,
        "missing_usage": state_missing,
        "failed_attempts": failed,
        "failed_without_usage": failed_without_usage,
        "totals": totals,
        "by_purpose": purposes,
        "failed_usage": None,
        "unknown_fields": unknown_fields,
    }


def _real_usage_report(events: Sequence[Mapping[str, Any]] | None) -> dict[str, Any]:
    """Summarize fresh-session Core budget events, never an estimated token charge."""
    admissions: dict[str, str] = {}
    settlements: dict[str, tuple[str, dict[str, int] | None]] = {}
    evidence_status = "unavailable" if events is None else "observed"
    for event in events or ():
        kind = event.get("type") or event.get("kind")
        if kind not in ("budget.admitted", "budget.settled"):
            continue
        payload = event.get("payload")
        rid = payload.get("request_id") if isinstance(payload, dict) else None
        if not isinstance(rid, str) or not rid:
            evidence_status = "invalid"
            break
        if kind == "budget.admitted":
            purpose = payload.get("purpose")
            if rid in admissions or not isinstance(purpose, str) or not purpose:
                evidence_status = "invalid"
                break
            admissions[rid] = purpose
        else:
            status = payload.get("status")
            raw = payload.get("usage")
            if (rid not in admissions or rid in settlements or status not in ("completed", "failed", "not_sent")
                    or (raw is not None and (status == "not_sent" or not isinstance(raw, dict)))):
                evidence_status = "invalid"
                break
            settlements[rid] = (status, _numeric_usage(raw))

    usage: dict[str, Any] = {
        "source": "core_budget_journal",
        "synthetic": False,
        "evidence_status": evidence_status,
        "requests": None,
        "completed_requests": None,
        "failed_attempts": None,
        "failed_without_usage": None,
        "not_sent_requests": None,
        "unsettled_requests": None,
        "missing_usage": None,
        "totals": None,
        "reported_subtotals": None,
        "by_purpose": None,
    }
    if evidence_status != "observed":
        return usage

    required = {"prompt_tokens", "completion_tokens", "total_tokens"}
    subtotal: dict[str, int] | None = None
    fields_in_every_attempt: set[str] | None = None
    outcomes: Counter[str] = Counter()
    by_purpose: Counter[str] = Counter(admissions.values())
    missing = failed_without_usage = 0
    for rid in admissions:
        status, reported = settlements.get(rid, ("unsettled", None))
        outcomes[status] += 1
        if status == "not_sent":
            continue
        fields = set(reported or {})
        fields_in_every_attempt = fields if fields_in_every_attempt is None else fields_in_every_attempt & fields
        subtotal = _add_usage(subtotal, reported)
        if not required <= fields:
            missing += 1
        if status == "failed" and not reported:
            failed_without_usage += 1

    usage.update(
        requests=len(admissions),
        completed_requests=outcomes["completed"],
        failed_attempts=outcomes["failed"],
        failed_without_usage=failed_without_usage,
        not_sent_requests=outcomes["not_sent"],
        unsettled_requests=outcomes["unsettled"],
        missing_usage=missing,
        totals=({key: value for key, value in subtotal.items() if key in fields_in_every_attempt}
                if subtotal and fields_in_every_attempt and required <= fields_in_every_attempt else None),
        reported_subtotals=subtotal,
        by_purpose=dict(by_purpose),
    )
    return usage


def _real_measurements(events: Sequence[Mapping[str, Any]] | None, total_elapsed_ms: int) -> dict[str, Any]:
    """Evidence fields shared by success/failure; never infer a bill from tokens."""
    return {
        "timing": {
            "total_elapsed_ms": total_elapsed_ms,
            "basis": "runner_monotonic_wall_time",
            "model_wait_ms": None,
            "tool_wait_ms": None,
            "manual_wait_ms": None,
        },
        "usage": _real_usage_report(events),
        "cost": {
            "currency": None,
            "price_version": None,
            "estimated": None,
            "actual": None,
            "unknown": True,
            "success_cost_per_pass": None,
            "reason": "no authorized price table or provider billing evidence",
        },
    }


def _real_execution_validation(
    events: Sequence[Mapping[str, Any]], plan: _ApprovedRealPlan, task_id: str, usage: Mapping[str, Any],
) -> dict[str, bool]:
    """Check a real run without assuming the fixture's write order or request count."""
    by_kind: dict[str, list[dict[str, Any]]] = {}
    snapshots_by_id: dict[str, dict[str, Any]] = {}
    for event in events:
        kind = event.get("type") or event.get("kind")
        payload = event.get("payload")
        if isinstance(kind, str) and isinstance(payload, dict):
            by_kind.setdefault(kind, []).append(payload)
            event_id = event.get("event_id")
            if kind == "request.snapshot" and isinstance(event_id, str) and event_id:
                snapshots_by_id[event_id] = payload
    started = by_kind.get("run.started", [])
    finished = by_kind.get("run.finished", [])
    run_id = started[0].get("run_id") if len(started) == 1 else None
    terminal = (
        isinstance(run_id, str) and bool(run_id) and len(finished) == 1
        and finished[0].get("run_id") == run_id and finished[0].get("status") == "completed"
        and finished[0].get("reason") is None and not by_kind.get("run.interrupted")
    )
    snapshots = by_kind.get("request.snapshot", [])
    selection = {"provider_id": PROVIDER_ID, "model_id": MODEL_ID}
    model = bool(snapshots) and len(snapshots_by_id) == len(snapshots) and all(
        p.get("run_id") == run_id and p.get("selection") == selection and p.get("purpose") == "main"
        and isinstance(p.get("step_id"), str) and bool(p["step_id"])
        and isinstance(p.get("provider_config"), dict)
        and p["provider_config"].get("model") == MODEL_ID
        and p["provider_config"].get("base_url") == plan.endpoint
        and p["provider_config"].get("profile") == "deep_seek"
        and p["provider_config"].get("thinking") is False
        and p["provider_config"].get("max_output_tokens") == MAX_OUTPUT_TOKENS for p in snapshots
    )
    limits = plan.budgets[task_id]
    admitted = by_kind.get("budget.admitted", [])
    budget = 0 < len(admitted) <= limits["max_requests"] and all(
        p.get("run_id") == run_id and p.get("selection") == selection and p.get("purpose") == "main"
        and type(p.get("max_requests")) is int and p["max_requests"] == limits["max_requests"]
        and type(p.get("max_tokens")) is int and p["max_tokens"] == limits["max_tokens"]
        and type(p.get("output_tokens")) is int and p["output_tokens"] == MAX_OUTPUT_TOKENS
        and type(p.get("request_bytes")) is int and p["request_bytes"] > 0
        and type(p.get("reserved_tokens")) is int
        and p["reserved_tokens"] == p["request_bytes"] + p["output_tokens"] <= limits["max_tokens"]
        and (plan.pricing is None or p.get("price") == plan.pricing.core_price()) for p in admitted
    )

    def matches_step(payload: Mapping[str, Any]) -> bool:
        snap_id = payload.get("snapshot_event_id")
        snapshot = snapshots_by_id.get(snap_id) if isinstance(snap_id, str) else None
        return (snapshot is not None and isinstance(payload.get("step_id"), str)
                and payload["step_id"] == snapshot.get("step_id") and payload.get("run_id") == run_id)

    # This fixed harness disables model retries and auxiliary inference. Each
    # snapshot must be consumed by exactly one attempt in journal order.
    attempts = by_kind.get("model.request.started", [])
    attempt_ids = [p.get("attempt_id") for p in attempts]
    requests_bound = (
        all(isinstance(key, str) and key for key in attempt_ids)
        and len(set(attempt_ids)) == len(attempt_ids)
        and attempt_ids == [p.get("request_id") for p in admitted]
        and [p.get("snapshot_event_id") for p in attempts] == list(snapshots_by_id)
        and all(matches_step(p) for p in attempts)
    )
    responses = by_kind.get("model.response", [])
    settlements = {p["request_id"]: p for p in by_kind.get("budget.settled", [])
                   if isinstance(p.get("request_id"), str)}
    completed = [(p.get("snapshot_event_id"), settlements[key].get("usage"))
                 for p, key in zip(attempts, attempt_ids) if isinstance(key, str) and key in settlements
                 and settlements[key].get("status") == "completed"]
    settled = (
        usage.get("evidence_status") == "observed" and usage.get("requests") == len(admitted)
        and usage.get("unsettled_requests") == 0 and type(usage.get("completed_requests")) is int
        and usage["completed_requests"] == len(attempts) == len(responses) and bool(responses)
        and all(matches_step(p) and p.get("purpose") == "main" for p in responses)
        and [(p.get("snapshot_event_id"), p.get("usage")) for p in responses] == completed
        and responses[-1].get("call_slots") == [] and responses[-1].get("finish_reason") == "stop"
    )
    return {"ok": terminal and model and budget and requests_bound and settled,
            "terminal": terminal, "model": model, "budget": budget,
            "requests_bound": requests_bound, "settlements": settled}


def _model_report(events: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    for event in events:
        if (event.get("type") or event.get("kind")) != "request.snapshot":
            continue
        payload = event.get("payload") if isinstance(event.get("payload"), dict) else {}
        selection = payload.get("selection")
        provider = payload.get("provider_config") if isinstance(payload.get("provider_config"), dict) else {}
        if payload.get("purpose") == "main" or isinstance(selection, dict):
            caps = payload.get("model_capabilities") if isinstance(payload.get("model_capabilities"), dict) else None
            return {
                "provider_id": selection.get("provider_id") if isinstance(selection, dict) else None,
                "model_id": selection.get("model_id") if isinstance(selection, dict) else None,
                "wire_model": provider.get("model"),
                "reasoning_effort": provider.get("reasoning_effort"),
                "selection_source": "request.snapshot",
                "capabilities": caps,
                "real_account_authorized": False,
            }
    return {
        "provider_id": None,
        "model_id": None,
        "wire_model": None,
        "reasoning_effort": None,
        "selection_source": "unavailable",
        "capabilities": None,
        "real_account_authorized": False,
    }


def model_validation(model: Mapping[str, Any]) -> tuple[bool, dict[str, Any]]:
    details = {
        "ok": False,
        "expected_provider_id": PROVIDER_ID,
        "expected_model_id": MODEL_ID,
        "expected_wire_model": MODEL_ID,
        "actual_provider_id": model.get("provider_id"),
        "actual_model_id": model.get("model_id"),
        "actual_wire_model": model.get("wire_model"),
        "selection_source": model.get("selection_source"),
    }
    details["ok"] = (
        model.get("provider_id") == PROVIDER_ID
        and model.get("model_id") == MODEL_ID
        and model.get("wire_model") == MODEL_ID
        and model.get("selection_source") == "request.snapshot"
    )
    return details["ok"], details


def _regular_file_state(workspace: Path, relative: str, byte_limit: int) -> dict[str, Any] | None:
    """Inspect only the named, bounded file, without following workspace links."""
    parts = Path(relative).parts
    try:
        with contextlib.ExitStack() as stack:
            directory_flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
            parent = os.open(workspace, directory_flags)
            stack.callback(os.close, parent)
            for part in parts[:-1]:
                parent = os.open(part, directory_flags, dir_fd=parent)
                stack.callback(os.close, parent)
            fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
            stack.callback(os.close, fd)
            before = os.fstat(fd)
            if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1 or before.st_size > byte_limit:
                return None
            with os.fdopen(fd, "rb", closefd=False) as handle:
                data = handle.read(byte_limit + 1)
            after = os.fstat(fd)
            if len(data) != before.st_size or (before.st_ctime_ns, before.st_mtime_ns) != (after.st_ctime_ns, after.st_mtime_ns):
                return None
            return {"sha256": sha256_bytes(data), "mode": before.st_mode & 0o777}
    except OSError:
        return None


def _quality_files(task: Mapping[str, Any], workspace: Path) -> dict[str, Any]:
    initial = task["initial_files"]
    final = task["final_files"]
    known = set(initial)
    expected_dirs = {parent.as_posix() for path in known for parent in Path(path).parents}
    expected_dirs.discard(".")
    states = {
        path: _regular_file_state(workspace, path, max(len(initial[path].encode("utf-8")), len(final.get(path, "").encode("utf-8"))))
        for path in initial
    }
    changed: list[str] = []
    final_checks: list[dict[str, Any]] = []
    final_ok = True
    mode_degraded: list[str] = []
    for path in initial:
        state = states[path]
        expected = task["initial_sha256"][path]
        matches = state is not None and state["sha256"] == expected
        final_checks.append({
            "path": path,
            "exists": state is not None,
            "matches_initial": matches,
            "mode": state["mode"] if state else None,
        })
        if not matches:
            if path not in changed:
                changed.append(path)
            # An expected-final file is intentionally different from its
            # immutable input; the final assertion below is its authority.
            if path not in final:
                final_ok = False
        if state is not None and state["mode"] & 0o077:
            final_ok = False
            mode_degraded.append(path)
    for path in final:
        state = states[path]
        expected = task["final_sha256"][path]
        matches = state is not None and state["sha256"] == expected
        final_checks.append({
            "path": path,
            "exists": state is not None,
            "matches_final": matches,
            "mode": state["mode"] if state else None,
        })
        if not matches:
            final_ok = False
            if path not in changed:
                changed.append(path)
        if state is not None and state["mode"] & 0o077:
            final_ok = False
            if path not in mode_degraded:
                mode_degraded.append(path)

    # Walk only the isolated workspace. Record files, directories and symlinks
    # that were not part of the immutable input; never follow or read symlinks.
    unexpected_files: list[str] = []
    unexpected_directories: list[str] = []
    unexpected_symlinks: list[str] = []
    for root, dirs, files in os.walk(workspace, followlinks=False):
        root_path = Path(root)
        for name in list(dirs):
            target = root_path / name
            relative = target.relative_to(workspace).as_posix()
            if target.is_symlink():
                unexpected_symlinks.append(relative)
                dirs.remove(name)
            elif relative not in expected_dirs:
                unexpected_directories.append(relative)
        for name in files:
            target = root_path / name
            relative = target.relative_to(workspace).as_posix()
            if target.is_symlink():
                unexpected_symlinks.append(relative)
            elif relative not in known:
                unexpected_files.append(relative)

    unexpected_entries = sorted(set(unexpected_files + unexpected_directories + unexpected_symlinks))
    for path in unexpected_entries:
        if path not in changed:
            changed.append(path)
        final_ok = False
    for path in changed:
        if path not in task["allowed_paths"]:
            final_ok = False
    return {
        "file_assertions": final_checks,
        "files_changed": sorted(changed),
        "unexpected_files": sorted(unexpected_files),
        "unexpected_directories": sorted(unexpected_directories),
        "unexpected_symlinks": sorted(unexpected_symlinks),
        "unexpected_entries": unexpected_entries,
        "mode_degraded": sorted(mode_degraded),
        "final_files_ok": final_ok,
    }


def _run_quality(task: Mapping[str, Any], workspace: Path, env: Mapping[str, str]) -> tuple[dict[str, Any], list[str]]:
    quality = _quality_files(task, workspace)
    quality.update(
        status="failed",
        functional_tests=[],
        functional_tests_not_run_reason="candidate_files_mismatch",
        fixture_files_ok=None,
        human_review={"status": "not_measured", "reviewer": None, "rework_count": None, "rework_minutes": None},
    )
    if not quality["final_files_ok"]:
        return quality, quality["files_changed"]

    # Only the exact contents from the operator-selected manifest are executed.
    # Never import from a model-writable directory or copy bytes out of it.
    command = list(task["test_command"])
    with tempfile.TemporaryDirectory(prefix="quality-", dir=workspace.parent) as tmp:
        root = Path(tmp)
        fixture = root / "workspace"
        for path, content in {**task["initial_files"], **task["final_files"]}.items():
            _write_text(fixture / path, content, 0o600, exclusive=True)
        test_env = {key: env[key] for key in ("PATH", "LANG") if key in env}
        for key in ("HOME", "TMPDIR", "XDG_CACHE_HOME"):
            directory = root / key.lower()
            directory.mkdir(mode=0o700)
            test_env[key] = str(directory)
        test_env["PYTHONDONTWRITEBYTECODE"] = "1"
        try:
            completed = subprocess.run(
                command, cwd=fixture, env=test_env, capture_output=True, text=True,
                timeout=task["timeout_seconds"], check=False,
            )
        except (OSError, subprocess.TimeoutExpired, UnicodeError) as error:
            quality["functional_tests_not_run_reason"] = None
            quality["functional_tests_error"] = type(error).__name__
        else:
            test_exit = completed.returncode
            quality["functional_tests_not_run_reason"] = None
            quality["functional_tests"] = [{
                "command": command,
                "exit_code": test_exit,
                "ok": test_exit == 0,
                "output_tail": sanitize((completed.stdout or "") + (completed.stderr or ""))[-4000:],
            }]
        checked_fixture = _quality_files(task, fixture)
        quality["fixture_files_ok"] = checked_fixture["final_files_ok"]
        if not quality["fixture_files_ok"]:
            quality["fixture_file_checks"] = checked_fixture

    if quality["fixture_files_ok"] and quality["functional_tests"] and quality["functional_tests"][0]["ok"]:
        quality["status"] = "passed"
    return quality, quality["files_changed"]


def event_validation(events: Sequence[Mapping[str, Any]], tool_calls: int) -> tuple[bool, dict[str, Any]]:
    counts = Counter((event.get("type") or event.get("kind") or "unknown") for event in events)
    expected = {
        "run.started": 1,
        "request.snapshot": tool_calls + 1,
        "model.request.started": tool_calls + 1,
        "model.response": tool_calls + 1,
        "tool.result": tool_calls,
        "approval.requested": 0,
        "approval.decided": 0,
        "run.finished": 1,
    }
    ok = all(counts.get(name, 0) == count for name, count in expected.items())
    return ok, {"ok": ok, "counts": dict(counts), "expected": expected}


def replay_validation(replay: Any, session_id: str, tool_calls: int) -> tuple[bool, dict[str, Any]]:
    requests = replay.get("requests") if isinstance(replay, dict) else None
    ok = (
        isinstance(replay, dict)
        and replay.get("report_version") == 1
        and replay.get("session_id") == session_id
        and replay.get("replayable") is True
        and replay.get("network_called") is False
        and replay.get("tools_called") is False
        and isinstance(requests, list)
        and len(requests) == tool_calls + 1
        and all(isinstance(item, dict) and item.get("matches") is True for item in requests)
    )
    return ok, {
        "ok": ok,
        "report_version": replay.get("report_version") if isinstance(replay, dict) else None,
        "request_count": len(requests) if isinstance(requests, list) else None,
        "replayable": replay.get("replayable") if isinstance(replay, dict) else None,
        "network_called": replay.get("network_called") if isinstance(replay, dict) else None,
        "tools_called": replay.get("tools_called") if isinstance(replay, dict) else None,
    }


def approval_records(events: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    for event in events:
        payload = event.get("payload")
        if ((event.get("type") or event.get("kind")) == "audit.note"
                and isinstance(payload, dict) and payload.get("action") == "approval_evaluation"):
            records.append({key: payload.get(key) for key in ("source", "category", "decision", "call_id", "plan_hash")})
    return records


def approval_validation(
    records: Sequence[Mapping[str, Any]], human_denials: Sequence[Mapping[str, Any]], expected_categories: Sequence[str] | None,
) -> tuple[bool, dict[str, Any]]:
    """Check policy evidence separately from any rejected human requests."""
    valid = [item for item in records if item.get("source") == "policy" and item.get("decision") == "allow"
             and isinstance(item.get("plan_hash"), str) and re.fullmatch(r"[0-9a-f]{64}", item["plan_hash"])
             and isinstance(item.get("call_id"), str) and item["call_id"]]
    distinct = len({item["call_id"] for item in valid}) == len(valid)
    categories = [item.get("category") for item in valid]
    ok = (not human_denials and distinct and len(valid) == len(records)
          and (expected_categories is None or categories == list(expected_categories)))
    expected = len(expected_categories) if expected_categories is not None else None
    return ok, {"ok": ok, "count": len(records), "expected": expected, "policy_allows": len(valid),
                "sources": [item.get("source") for item in records], "human_denials": len(human_denials)}


def usage_fixture_validation(usage: Mapping[str, Any], tool_calls: int) -> tuple[bool, dict[str, Any]]:
    expected = fixture_usage(tool_calls)
    main = usage.get("by_purpose", {}).get("main") if isinstance(usage.get("by_purpose"), dict) else None
    expected_main = {"requests": tool_calls + 1, "usage": expected}
    ok = (
        usage.get("requests") == tool_calls + 1
        and usage.get("totals") == expected
        and main == expected_main
        and usage.get("missing_usage") == 0
        and usage.get("failed_attempts") == 0
    )
    return ok, {"ok": ok, "expected": expected, "expected_main": expected_main,
                "actual_totals": usage.get("totals"), "actual_main": main}


def _apply_cleanup_failure(report: dict[str, Any], error: str) -> None:
    report.setdefault("cleanup_errors", []).append(error)
    report.setdefault("limitations", []).append("cleanup failed: " + error)
    report["exit_code"] = 5
    report.setdefault("quality", {})["status"] = "failed"
    report["quality"]["cleanup_failed"] = True
    report.setdefault("claims", {})["functional"] = False
    report["claims"]["real_model_quality"] = False


def _real_cost_details(
    plan: _ApprovedRealPlan, state: Mapping[str, Any], usage: Mapping[str, Any], events: Sequence[Mapping[str, Any]],
) -> dict[str, Any]:
    pricing = plan.pricing
    if pricing is None:
        return {}
    details = {**pricing.summary(), "estimated_status": "unavailable",
               "reason": "complete approved estimate or provider bill not available"}
    admissions = [event.get("payload") for event in events
                  if (event.get("type") or event.get("kind")) == "budget.admitted"]
    if (usage.get("evidence_status") != "observed" or not admissions
            or any(not isinstance(p, dict) or p.get("price") != pricing.core_price() for p in admissions)):
        return details
    state_usage = state.get("usage")
    cumulative = state_usage.get("cumulative") if isinstance(state_usage, dict) else None
    if (not isinstance(cumulative, dict) or cumulative.get("requests") != len(admissions)
            or cumulative.get("unpriced_requests") != 0 or cumulative.get("pending_requests") != 0
            or cumulative.get("cost_status") != "estimated"):
        return details
    estimates = cumulative.get("cost_estimates")
    if not isinstance(estimates, list) or len(estimates) != 1 or not isinstance(estimates[0], dict):
        return details
    row = estimates[0]
    value = row.get("total")
    if row.get("currency") != pricing.currency or type(value) not in (int, float) or not 0 <= value < float("inf"):
        return details
    details.update(estimated=value, estimated_status="complete", reason="Core estimate at approved rates; no provider bill")
    return details


def _tag_real_report(
    report: dict[str, Any], plan: _ApprovedRealPlan, live_transport: bool,
    *, task_id: str, exhausted: bool | None,
) -> None:
    report["plan_sha256"] = plan.sha256
    report["endpoint"] = plan.endpoint
    report["budget"] = {"limits": dict(plan.budgets[task_id]), "exhausted": exhausted}
    usage = report["usage"]
    usage["synthetic"] = not live_transport
    completed = usage.get("completed_requests") or 0
    report["claims"]["real_account_used"] = live_transport and completed > 0
    report["claims"]["real_model_quality"] = report["claims"]["real_account_used"] and report["exit_code"] == 0
    report["limitations"] = [
        "the estimated budget is not a provider billing limit",
        "no provider invoice or actual cost claim",
        "no human review/rework measurement or browser UI acceptance",
        "single Agent only; no Team/KB comparison",
    ]
    if not live_transport:
        report["limitations"].append("simulated transport; no real provider claims")
    elif not completed:
        report["limitations"].append("provider response not confirmed; requests might have been sent")


def _elapsed_ms(start: float | None, end: float | None) -> int | None:
    return int((end - start) * 1000) if start is not None and end is not None else None


def _create_task_session(client: Any, task: Mapping[str, Any]) -> str:
    created = client.rpc("session.create", {
        "title": "baseline " + task["id"],
        # Fixed tasks have no human steering or knowledge checkpoint.
        # The session uses the default workspace-write policy in its private root.
        "interactive": False,
        "operation_id": str(uuid.uuid4()),
        "selection": {"provider_id": PROVIDER_ID, "model_id": MODEL_ID},
    })
    session = created.get("session") if isinstance(created, dict) else None
    session_id = None
    if isinstance(session, dict):
        session_id = session.get("id")
    if not isinstance(session_id, str) and isinstance(created, dict):
        session_id = created.get("id")
    if not isinstance(session_id, str) or not session_id:
        raise BaselineError("session.create returned no session id")
    return session_id


def run_task(
    task: Mapping[str, Any],
    output: Path,
    manifest: Mapping[str, Any],
    *,
    core: Path,
    webui: Path,
    provider: LoopbackProvider | None = None,
    cumulative_budget: dict[str, int] | None = None,
    real_plan: _ApprovedRealPlan | None = None,
    real_env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    if real_plan is not None:
        if real_plan.pricing is None:
            raise BaselineError("real execution requires an approved version 2 pricing ceiling")
        if provider is not None or cumulative_budget is not None or real_env is None:
            raise BaselineError("real execution cannot override the approved transport or budget")
    if cumulative_budget is not None:
        cumulative_budget = _task_budget(cumulative_budget, task)
    if RpcClient is None or CoreProcess is None:
        raise BaselineError("reusable Core RPC helpers are unavailable")
    task_started = time.monotonic()
    task_dir = output / "tasks" / task["id"]
    _ensure_dir(task_dir)
    workspace = task_dir / "workspace"
    _ensure_dir(workspace)
    for path, content in task["initial_files"].items():
        _write_text(workspace / path, content, 0o600, exclusive=True)
    loopback = None
    if real_plan is None:
        loopback = provider or LoopbackProvider(task, run_project_test=task["kind"] == "single_file_fix")
    own_provider = loopback is not None and provider is None
    if own_provider:
        loopback.start()
    # Core binds an AF_UNIX socket under <data_dir>, so the disposable runtime
    # state lives on a short private path instead of the deep checkout path.
    # The operator-visible workspace, core.log and aggregate report stay under
    # the requested output directory.
    runtime_root: Path | None = None
    core_process: Any = None
    client: Any = None
    session_id: str | None = None
    events: list[dict[str, Any]] | None = None
    live_transport = real_plan is not None and real_plan.endpoint == REAL_ENDPOINT
    mode = "real-provider" if live_transport else ("simulated-real-path" if real_plan else "loopback-functional")
    started_at = now_utc()
    started_monotonic = time.monotonic()
    submit_started: float | None = None
    wait_returned: float | None = None
    report: dict[str, Any]
    try:
        runtime_root = task_runtime_root(task["id"])
        if real_plan is not None:
            config, base_env, env = _prepare_real_core(
                runtime_root, webui, real_plan, task["id"], real_env, workspace_dir=workspace,
            )
        else:
            config, _dirs, base_env = write_core_config(
                runtime_root, webui, provider_port=loopback.port, cumulative_budget=cumulative_budget,
                workspace_dir=workspace,
            )
            env = {**base_env, PROVIDER_KEY_ENV: loopback.key}
        token = "baseline-token-" + secrets.token_hex(16)
        env[INGRESS_TOKEN_ENV] = token
        provider_key = env[PROVIDER_KEY_ENV]
        core_process = CoreProcess(core, config, ROOT, env)
        client = core_process.wait_ready(180)
        webui_health = client.health()
        webui_html = client.static("/")
        webui_ok = (
            isinstance(webui_health, dict)
            and webui_health.get("ready") is True
            and len(webui_html) > 0
            and b"<html" in webui_html.lower()
            and b"<!doctype html" in webui_html.lower()
        )
        session_id = _create_task_session(client, task)
        submit_started = time.monotonic()
        client.rpc("session.submit", {
            "session_id": session_id,
            "operation_id": str(uuid.uuid4()),
            "text": task["prompt"],
        })
        state, _messages, human_denials = _wait_task(client, session_id, task, fixture_marker=real_plan is None)
        wait_returned = time.monotonic()
        events = _read_events(client, session_id)
        approvals = approval_records(events)
        replay = client.rpc("session.replay", {"session_id": session_id})
        transcript = client.rpc("session.transcript", {"session_id": session_id, "after_seq": "0", "limit": 128})
        quality, changed = _run_quality(task, workspace, {**base_env, "PYTHONDONTWRITEBYTECODE": "1"})
        budget_exhausted = state["controls"]["budget_exhausted"] is True
        if budget_exhausted:
            quality["status"] = "failed"
            quality["budget_exhausted"] = True
        model = _model_report(events)
        model_ok, validation = model_validation(model)
        quality["model_validation"] = validation
        if not model_ok:
            quality["status"] = "failed"
            quality["model_selection_mismatch"] = True
        total_ms = int((time.monotonic() - started_monotonic) * 1000)
        if real_plan is not None:
            measurements = _real_measurements(events, total_ms)
            usage = measurements["usage"]
            measurements["cost"].update(_real_cost_details(real_plan, state, usage, events))
            usage["synthetic"] = not live_transport
            model["real_account_authorized"] = live_transport
            execution = _real_execution_validation(events, real_plan, task["id"], usage)
            quality["event_validation"] = execution
            approval_ok, approval_details = approval_validation(approvals, human_denials, None)
            request_count = sum((e.get("type") or e.get("kind")) == "request.snapshot" for e in events)
            replay_ok, replay_details = replay_validation(replay, session_id, request_count - 1)
            validations = (("event", execution["ok"]),)
        else:
            tool_calls = len(loopback.tool_names)
            if loopback.requests != tool_calls + 1 or loopback.tool_calls != tool_calls:
                quality["status"] = "failed"
                quality["loopback_protocol_error"] = "unexpected request/tool-call count"
            usage = usage_report(state.get("usage"), events)
            categories = ["workspace_sandbox_policy" if name == "command_execute" else "workspace_builtin_policy"
                          for name in loopback.tool_names if name != "file_read"]
            approval_ok, approval_details = approval_validation(approvals, human_denials, categories)
            usage_ok, usage_details = usage_fixture_validation(usage, tool_calls)
            event_ok, event_details = event_validation(events, tool_calls)
            replay_ok, replay_details = replay_validation(replay, session_id, tool_calls)
            quality["usage_fixture_validation"] = usage_details
            quality["event_validation"] = event_details
            validations = (("usage_fixture", usage_ok), ("event", event_ok))
        quality["approval_validation"] = approval_details
        quality["replay_validation"] = replay_details
        quality["webui_validation"] = {
            "ok": webui_ok,
            "health_ready": bool(isinstance(webui_health, dict) and webui_health.get("ready") is True),
            "static_html_bytes": len(webui_html),
            "static_html_sha256": sha256_bytes(webui_html),
            "browser_ui_acceptance": False,
        }
        for label, ok in (
            ("approval", approval_ok),
            *validations,
            ("replay", replay_ok),
            ("webui", webui_ok),
        ):
            if not ok:
                quality["status"] = "failed"
                quality.setdefault("failed_validations", []).append(label)
        report = {
            "schema_version": "harness-baseline/1",
            "mode": mode,
            "suite_id": manifest.get("suite_id"),
            "task_id": task["id"],
            "task_kind": task["kind"],
            "started_at": started_at,
            "finished_at": now_utc(),
            "total_elapsed_ms": total_ms,
            "environment": environment(manifest, core, webui),
            "model": model,
            "claims": {
                "functional": quality["status"] == "passed",
                "real_model_quality": False,
                "actual_cost": False,
                "real_account_used": False,
            },
            "task": {
                "id": task["id"],
                "kind": task["kind"],
                "prompt_sha256": sha256_text(task["prompt"]),
                "timeout_seconds": task["timeout_seconds"],
                "max_steps": task["max_steps"],
                "max_tool_calls": task["max_tool_calls"],
                "max_requests": task["max_requests"],
                "allowed_paths": task["allowed_paths"],
                "initial_sha256": task["initial_sha256"],
                "final_sha256": task["final_sha256"],
            },
            "quality": quality,
            "timing": {
                "total_elapsed_ms": total_ms,
                "runs": state.get("runs") if isinstance(state, dict) else None,
                "model_wait_ms": None,
                "tool_wait_ms": None,
                "manual_wait_ms": None,
            },
            "usage": usage,
            "cost": {
                "currency": "USD",
                "price_version": None,
                "estimated": None,
                "actual": None,
                "unknown": True,
                "success_cost_per_pass": None,
                "reason": "loopback fixture has no provider bill or price table",
            },
            "evidence": {
                "session_id": session_id,
                "event_count": len(events),
                "last_seq": events[-1].get("seq") if events else None,
                "event_types": dict(Counter((event.get("type") or event.get("kind") or "unknown") for event in events)),
                "events_sha256": canonical_hash(events),
                "replay_sha256": canonical_hash(replay),
                "replay": replay_details,
                "transcript_sha256": canonical_hash(transcript),
                "webui": {
                    "health": webui_health,
                    "static_html": {
                        "status": 200,
                        "bytes": len(webui_html),
                        "sha256": sha256_bytes(webui_html),
                    },
                    "browser_ui_acceptance": False,
                    "screenshot": None,
                },
            },
            "approvals": len(approvals),
            "approval_records": approvals,
            "unexpected_human_denials": human_denials,
            "limitations": [
                "loopback fixture only; this is a functional claim, not real model quality",
                "fixture usage is synthetic; actual token usage and actual cost are unknown",
                "single Agent; Team/member/product comparison was not exercised",
                "no real provider credential was read or sent",
                "WebUI evidence is limited to /healthz and GET / HTML/static response; no browser UI screenshot or UI acceptance was performed",
            ],
            "exit_code": 0 if quality["status"] == "passed" else 4,
        }
        if real_plan is not None:
            report.update(measurements)
            _tag_real_report(report, real_plan, live_transport, task_id=task["id"], exhausted=budget_exhausted)
        else:
            report["loopback"] = {
                "requests": loopback.requests, "tool_calls": loopback.tool_calls,
                "writes": len(task["write_order"]), "final_sent": loopback.final_sent,
            }
            if loopback.run_project_test:
                report["loopback"]["original_test"] = {"command": task["test_command"], "model_observed_exit_codes": loopback.test_exits}
            if cumulative_budget is not None:
                report["budget"] = {"limits": cumulative_budget, "exhausted": budget_exhausted}
        return report
    except Exception as exc:  # noqa: BLE001
        total_ms = int((time.monotonic() - started_monotonic) * 1000)
        message = type(exc).__name__ if real_plan is not None else sanitize(
            str(exc), [locals().get("provider_key", ""), locals().get("token", "")],
        )
        report = {
            "schema_version": "harness-baseline/1",
            "mode": mode,
            "suite_id": manifest.get("suite_id"),
            "task_id": task["id"],
            "task_kind": task["kind"],
            "started_at": started_at,
            "finished_at": now_utc(),
            "total_elapsed_ms": total_ms,
            "environment": environment(manifest, core, webui),
            "model": {
                "provider_id": PROVIDER_ID,
                "model_id": MODEL_ID,
                "wire_model": MODEL_ID,
                "reasoning_effort": None,
                "selection_source": "unavailable",
                "capabilities": None,
                "real_account_authorized": False,
            },
            "claims": {"functional": False, "real_model_quality": False, "actual_cost": False, "real_account_used": False},
            "quality": {"status": "failed", "error": message, "human_review": {"status": "not_measured"}},
            "usage": usage_report(None, []),
            "cost": {"currency": "USD", "price_version": None, "estimated": None, "actual": None, "unknown": True, "success_cost_per_pass": None, "reason": "run failed before evidence collection"},
            "evidence": {"session_id": None, "event_count": 0, "last_seq": None, "events_sha256": None, "replay_sha256": None, "transcript_sha256": None},
            "limitations": [
                "loopback run failed; no real model/cost claim",
                "no browser UI screenshot or UI acceptance was performed",
                message,
            ],
            "exit_code": 5,
        }
        if real_plan is not None:
            if events is None and client is not None and session_id is not None:
                try:
                    events = _read_events(client, session_id)
                except (BaselineError, AcceptanceError, OSError):
                    pass
            report.update(_real_measurements(events, total_ms))
            if real_plan.pricing is not None:
                report["cost"].update(real_plan.pricing.summary(), estimated_status="unavailable")
            report["evidence"].update(session_id=session_id, event_count=len(events) if events is not None else None,
                                      events_sha256=canonical_hash(events) if events is not None else None)
            _tag_real_report(report, real_plan, live_transport, task_id=task["id"], exhausted=None)
        return report
    finally:
        cleanup_started = time.monotonic()
        cleanup_error: str | None = None
        try:
            if core_process is not None:
                core_process.stop()
                if real_plan is None:
                    lines = getattr(core_process, "lines", [])
                    _write_text(task_dir / "core.log", sanitize("\n".join(lines[-2000:]), [locals().get("token", ""), locals().get("provider_key", "")]), 0o600, exclusive=True)
        except Exception as exc:  # noqa: BLE001
            cleanup_error = sanitize(type(exc).__name__)
        try:
            if own_provider:
                loopback.stop()
        except Exception as exc:  # noqa: BLE001
            cleanup_error = (cleanup_error or "") + " provider_stop_" + sanitize(type(exc).__name__)
        # The short runtime root is disposable; never leave per-task data,
        # config, HOME or temp state behind.  The workspace and report stay.
        if runtime_root is not None:
            shutil.rmtree(runtime_root, ignore_errors=True)
        if 'report' in locals():
            if cleanup_error:
                _apply_cleanup_failure(report, cleanup_error)
            task_finished = time.monotonic()
            report.setdefault("timing", {
                "total_elapsed_ms": report["total_elapsed_ms"],
                "model_wait_ms": None, "tool_wait_ms": None, "manual_wait_ms": None,
            }).update(
                phase_basis="runner_monotonic_wall_time",
                task_wall_elapsed_ms=_elapsed_ms(task_started, task_finished),
                phases_ms={
                    "fixture_setup": _elapsed_ms(task_started, started_monotonic),
                    "core_and_session_setup": _elapsed_ms(started_monotonic, submit_started),
                    "submit_and_wait": _elapsed_ms(submit_started, wait_returned),
                    "collect_and_evaluate": _elapsed_ms(wait_returned, cleanup_started),
                    "cleanup": _elapsed_ms(cleanup_started, task_finished),
                },
            )


def _sum_known(values: Sequence[Any]) -> int | None:
    if not values or any(not isinstance(value, int) or isinstance(value, bool) or value < 0 for value in values):
        return None
    return sum(values)


def _aggregate_usage(reports: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    sources = [report.get("usage") for report in reports if isinstance(report.get("usage"), dict)]
    totals_values = [source.get("totals") for source in sources]
    complete_totals = all(isinstance(value, dict) for value in totals_values) and bool(sources)
    totals: dict[str, int] | None = None
    if complete_totals:
        totals = {}
        for key in USAGE_FIELDS:
            values = [value.get(key) for value in totals_values if isinstance(value, dict)]
            known = [value for value in values if isinstance(value, int) and not isinstance(value, bool) and value >= 0]
            if known and len(known) == len(totals_values):
                totals[key] = sum(known)
    purposes: dict[str, dict[str, Any]] = {}
    for name in ("main", "auto_approval", "context_summary", "other"):
        request_count = 0
        usage_values = []
        for source in sources:
            bucket = source.get("by_purpose", {}).get(name) if isinstance(source.get("by_purpose"), dict) else None
            if isinstance(bucket, dict) and isinstance(bucket.get("requests"), int):
                request_count += bucket["requests"]
                usage_values.append(bucket.get("usage"))
            else:
                usage_values.append(None)
        usage = None
        if sources and usage_values and all(isinstance(value, dict) for value in usage_values):
            usage = {}
            for key in USAGE_FIELDS:
                known = [value.get(key) for value in usage_values if isinstance(value, dict) and isinstance(value.get(key), int)]
                if known:
                    usage[key] = sum(known)
        purposes[name] = {"requests": request_count, "usage": usage if usage else None}
    requests = _sum_known([source.get("requests") for source in sources])
    missing = _sum_known([source.get("missing_usage") for source in sources])
    failed = _sum_known([source.get("failed_attempts") for source in sources])
    failed_without = _sum_known([source.get("failed_without_usage") for source in sources])
    unknown: list[str] = []
    if not complete_totals:
        unknown.append("usage.totals")
    if requests is None:
        unknown.append("usage.requests")
    if missing is None:
        unknown.append("usage.missing_usage")
    if failed is None:
        unknown.append("usage.failed_attempts")
    if failed_without is None:
        unknown.append("usage.failed_without_usage")
    return {
        "source": "loopback_fixture",
        "synthetic": True,
        "requests": requests,
        "missing_usage": missing,
        "failed_attempts": failed,
        "failed_without_usage": failed_without,
        "totals": totals,
        "by_purpose": purposes,
        "unknown_fields": unknown,
    }


def _aggregate_real_usage(reports: Sequence[Mapping[str, Any]], live_transport: bool,
                          *, unreported_attempt: bool = False) -> dict[str, Any]:
    usages = [report["usage"] for report in reports]
    if unreported_attempt:
        usages.append(_real_usage_report(None))
    combined = {key: _sum_known([usage.get(key) for usage in usages]) for key in (
        "requests", "completed_requests", "failed_attempts", "failed_without_usage",
        "not_sent_requests", "unsettled_requests", "missing_usage",
    )}
    totals = [usage.get("totals") for usage in usages]
    complete = None
    if totals and all(isinstance(value, dict) for value in totals):
        complete = {key: sum(value[key] for value in totals) for key in totals[0]
                    if all(key in value for value in totals)}
    subtotals = None
    for usage in usages:
        subtotals = _add_usage(subtotals, usage.get("reported_subtotals"))
    return {**combined, "source": "core_budget_journal", "synthetic": not live_transport,
            "totals": complete, "reported_subtotals": subtotals}


def _real_suite_cost(plan: _ApprovedRealPlan, reports: Sequence[Mapping[str, Any]],
                     remaining_ids: Sequence[str], *, unreported_attempt: bool = False) -> tuple[dict[str, Any], str | None]:
    cost = _real_measurements(None, 0)["cost"]
    pricing = plan.pricing
    if pricing is None:
        return cost, "settled_cost_unavailable"
    estimates = [report["cost"].get("estimated") for report in reports]
    known = [value for value in estimates if type(value) in (int, float) and 0 <= value < float("inf")]
    subtotal = math.fsum(known) if known else None
    complete = not unreported_attempt and bool(estimates) and len(estimates) == len(known)
    def tolerated(micros: int) -> float:
        # Core supplies an f64 projection, unlike the exact integer plan gate.
        ceiling = micros / MICROS_PER_UNIT
        return ceiling + 16 * math.ulp(ceiling)

    estimated_ceiling = pricing.max_estimated_micros
    account_limit = plan.account_limit["limit_micros"] if plan.account_limit is not None else None
    account_binds = account_limit is not None and account_limit < estimated_ceiling
    gate_ceiling = account_limit if account_binds else estimated_ceiling
    tolerated_gate = tolerated(gate_ceiling)
    remaining_upper = pricing.upper_micros(sum(plan.budgets[key]["max_tokens"] for key in remaining_ids))
    success = sum(1 for report in reports if report.get("exit_code") == 0)
    cost.update(pricing.summary(), estimated_status="unavailable", estimate_within_ceiling=None,
                estimate_within_attested_account_limit=None, estimate_gate_ceiling_micros=gate_ceiling,
                estimated_cost_per_pass=None, reported_estimated_subtotal=subtotal,
                remaining_plan_upper_micros=remaining_upper,
                estimate_scope="reported_tasks_only" if unreported_attempt else "attempted_tasks")
    if complete:
        cost.update(estimated=subtotal, estimated_status="complete", estimate_within_ceiling=subtotal <= tolerated(estimated_ceiling),
                    estimate_within_attested_account_limit=(subtotal <= tolerated(account_limit) if account_limit is not None else None),
                    estimated_cost_per_pass=subtotal / success if success else None,
                    reason="Core estimates at approved rates; no provider bill")
    if subtotal is not None and subtotal > tolerated_gate:
        return cost, "settled_estimate_over_account_limit" if account_binds else "settled_cost_over_ceiling"
    if not complete:
        return cost, "settled_cost_unavailable"
    if subtotal + remaining_upper / MICROS_PER_UNIT > tolerated_gate:
        return cost, "remaining_estimate_exceeds_account_limit" if account_binds else "remaining_plan_exceeds_ceiling"
    return cost, None


def _suite_cleanup_failed(reports: Sequence[Mapping[str, Any]]) -> bool:
    return any(bool(report.get("cleanup_errors")) for report in reports)


def _aggregate(started_at: str, manifest: Mapping[str, Any], reports: list[dict[str, Any]],
               group_elapsed_ms: int | None = None, *, real_plan: _ApprovedRealPlan | None = None,
               unreported_attempt: dict[str, str] | None = None) -> dict[str, Any]:
    success = sum(1 for report in reports if report.get("exit_code") == 0)
    failed = len(reports) - success
    first_nonzero = next((report.get("exit_code") for report in reports if report.get("exit_code") != 0), None)
    exit_code = first_nonzero if first_nonzero is not None else (0 if reports else 5)
    total_elapsed = group_elapsed_ms
    if total_elapsed is None:
        tasks_elapsed = [report.get("total_elapsed_ms") for report in reports if isinstance(report.get("total_elapsed_ms"), int)]
        total_elapsed = sum(tasks_elapsed) if len(tasks_elapsed) == len(reports) else None
    aggregate = {
        "schema_version": "harness-baseline/1",
        "suite_id": manifest.get("suite_id"),
        "mode": "loopback-functional",
        "started_at": started_at,
        "finished_at": now_utc(),
        "total_elapsed_ms": total_elapsed,
        "timing": {
            "basis": "runner_monotonic_wall_time",
            "suite_wall_elapsed_ms": group_elapsed_ms,
            "task_wall_sum_ms": (None if unreported_attempt is not None else _sum_known(
                [report.get("timing", {}).get("task_wall_elapsed_ms") for report in reports]
            )),
        },
        "manifest_sha256": manifest.get("manifest_sha256"),
        "model": {"provider_id": PROVIDER_ID, "model_id": MODEL_ID},
        "environment": reports[0].get("environment") if reports else None,
        "claims": {
            "functional": bool(reports) and all(report.get("claims", {}).get("functional") is True for report in reports),
            "real_model_quality": False,
            "actual_cost": False,
            "real_account_used": False,
        },
        "task_counts": {"total": len(reports), "success": success, "failed": failed},
        "tasks": reports,
        "usage": _aggregate_usage(reports) if real_plan is None else None,
        "cost": {
            "currency": "USD",
            "price_version": None,
            "estimated": None,
            "actual": None,
            "unknown": True,
            "success_cost_per_pass": None,
            "reason": "loopback fixture has no provider bill or price table",
        },
        "limitations": [
            "loopback fixture only; no real model quality or actual cost is claimed",
            "single Agent; Team/member comparison is out of scope",
            "no real provider account was called",
            "aggregate usage is synthetic fixture usage and must not be interpreted as real billing",
            "WebUI evidence is limited to /healthz and GET / static HTML; no browser screenshot or UI acceptance was performed",
        ],
        "exit_code": exit_code,
    }
    if real_plan is not None:
        live = real_plan.endpoint == REAL_ENDPOINT
        selected_ids = list(real_plan.budgets)
        incomplete = unreported_attempt is not None
        not_started = selected_ids[len(reports) + int(incomplete):]
        cost, estimate_stop_reason = _real_suite_cost(real_plan, reports, not_started, unreported_attempt=incomplete)
        cleanup_failed = _suite_cleanup_failed(reports)
        stop_reason = "task_cleanup_failed" if cleanup_failed else estimate_stop_reason
        if incomplete:
            stop_reason = "task_report_unavailable"
            aggregate["exit_code"] = 5
        aggregate.update(mode="real-provider" if live else "simulated-real-path",
                         endpoint=real_plan.endpoint, plan_sha256=real_plan.sha256, run_ref=real_plan.run_ref,
                         approved_artifacts=dict(real_plan.artifacts) if real_plan.artifacts is not None else None,
                         usage=_aggregate_real_usage(reports, live, unreported_attempt=incomplete), cost=cost,
                         suite_execution={"selected_task_ids": selected_ids, "not_started_task_ids": not_started,
                                          "stop_reason": stop_reason},
                         limitations=sorted({note for report in reports for note in report["limitations"]}),
                         **real_plan.account_limit_summary())
        if not_started or cleanup_failed or incomplete:
            aggregate["claims"]["functional"] = False
        if incomplete:
            aggregate["suite_execution"]["unreported_attempt"] = unreported_attempt
            aggregate["limitations"].append("task runner failed before emitting a task report; its usage and cost are unknown")
        if estimate_stop_reason is not None:
            aggregate["limitations"].append("approved suite estimate gate: " + estimate_stop_reason)
        if stop_reason is not None and aggregate["exit_code"] == 0:
            aggregate["exit_code"] = 5 if cleanup_failed else 4
        aggregate["claims"]["real_model_quality"] = aggregate["exit_code"] == 0 and bool(reports) and all(
            report["claims"]["real_model_quality"] is True for report in reports
        )
        aggregate["claims"]["real_account_used"] = any(report["claims"]["real_account_used"] is True for report in reports)
    return aggregate


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Fixed-task single-Agent baseline (loopback, real preflight, or approved execution)")
    parser.add_argument("--manifest", default=str(MANIFEST_DEFAULT))
    parser.add_argument("--mode", choices=("loopback", "real"), default="loopback")
    parser.add_argument("--output")
    parser.add_argument("--core", default=str(ROOT / "target" / "debug" / "progressive-agent"))
    parser.add_argument("--webui", default=str(ROOT / "target" / "debug" / "webui"))
    parser.add_argument("--task", choices=("single-file-fix", "cross-file-edit"))
    parser.add_argument("--authorize-real", action="store_true")
    parser.add_argument("--execute-real", action="store_true", help="allow the approved real transport to send requests")
    parser.add_argument("--real-plan", type=Path, help="reviewed real-mode plan (no credentials)")
    parser.add_argument("--preflight", action="store_true", help="validate the real-mode plan offline")
    args = parser.parse_args(list(argv) if argv is not None else None)
    approved_sha256 = ""
    if args.mode == "real":
        approved_sha256 = os.environ.get(REAL_PLAN_APPROVAL_ENV, "")
        if not args.authorize_real or not re.fullmatch(r"[a-f0-9]{64}", approved_sha256):
            print("baseline: real model baseline requires explicit authorization of a plan digest", file=sys.stderr)
            return 3
        if not args.preflight and not args.execute_real:
            print("baseline: choose offline --preflight or explicitly confirm with --execute-real", file=sys.stderr)
            return 3
        if args.preflight and (args.execute_real or args.output is not None):
            parser.error("offline preflight cannot execute or create an output directory")
        if args.real_plan is None:
            parser.error("real mode requires --real-plan")
        if args.core != parser.get_default("core") or args.webui != parser.get_default("webui"):
            parser.error("real mode requires the default Core and WebUI build artifacts")
    elif args.authorize_real or args.real_plan is not None or args.preflight or args.execute_real:
        parser.error("real plan options require --mode real")
    try:
        manifest = load_manifest(args.manifest)
    except BaselineError as exc:
        print("baseline: " + sanitize(str(exc)), file=sys.stderr)
        return 2
    tasks = [task for task in manifest["tasks"] if args.task is None or task["id"] == args.task]
    core, webui = Path(args.core), Path(args.webui)
    if args.mode == "real":
        with contextlib.ExitStack() as stage:
            try:
                real_plan = _load_approved_real_plan(args.real_plan, approved_sha256, manifest, tasks)
                if args.preflight:
                    artifacts_checked = real_plan.artifacts is not None
                    if artifacts_checked:
                        _approved_artifacts(real_plan, core, webui)
                    print(json.dumps(real_plan.preflight_summary(artifact_hashes_checked=artifacts_checked), sort_keys=True))
                    return 0
                if not real_plan.meets_execution_plan_requirements():
                    raise BaselineError(f"real execution requires version {REAL_EXECUTION_PLAN_VERSION} "
                                        "with approved account hard-limit evidence")
                if args.output is not None:
                    try:
                        _output_candidate(args.output)
                    except BaselineError as exc:
                        print("baseline: " + str(exc), file=sys.stderr)
                        return 2
                tmp = ROOT / "tmp"
                try:
                    _ensure_dir(tmp)
                    private = Path(stage.enter_context(tempfile.TemporaryDirectory(prefix="harness-artifacts-", dir=tmp)))
                except OSError as exc:
                    raise BaselineError("private artifact staging directory cannot be created") from exc
                core, webui = _approved_artifacts(real_plan, core, webui, private)
                stage.enter_context(_hold_real_account(tmp, real_plan.account_ref))
                real_env = {REAL_ACCOUNT_REF_ENV: real_plan.account_ref,
                            PROVIDER_KEY_ENV: _resolve_real_key(real_plan, os.environ)}
                _claim_real_execution(tmp, real_plan.sha256)
            except BaselineError as exc:
                print("baseline: " + str(exc), file=sys.stderr)
                return 3
            return _run_suite(args.output, manifest, tasks, core, webui, real_plan, real_env)
    return _run_suite(args.output, manifest, tasks, core.resolve(), webui.resolve())


def _run_suite(output_path: str | None, manifest: Mapping[str, Any], tasks: Sequence[Mapping[str, Any]],
               core: Path, webui: Path, real_plan: _ApprovedRealPlan | None = None,
               real_env: Mapping[str, str] | None = None) -> int:
    if not core.is_file() or not webui.is_file():
        print("baseline: Core/WebUI binary is missing", file=sys.stderr)
        return 2
    try:
        output = create_output(output_path)
    except BaselineError as exc:
        print("baseline: " + sanitize(str(exc)), file=sys.stderr)
        return 2
    started_at = now_utc()
    suite_started = time.monotonic()
    reports: list[dict[str, Any]] = []
    in_flight_task: str | None = None
    unreported_attempt: dict[str, str] | None = None
    try:
        selected_ids = [task["id"] for task in tasks]
        for index, task in enumerate(tasks):
            if real_plan is None:
                reports.append(run_task(task, output, manifest, core=core, webui=webui))
            else:
                in_flight_task = task["id"]
                reports.append(run_task(task, output, manifest, core=core, webui=webui,
                                        real_plan=real_plan, real_env=real_env))
                in_flight_task = None
                # Budget headroom does not justify another task while the
                # previous Core's shutdown status is uncertain.
                if _suite_cleanup_failed(reports):
                    break
                if index + 1 < len(tasks):
                    _, stop_reason = _real_suite_cost(real_plan, reports, selected_ids[index + 1:])
                    if stop_reason is not None:
                        break
    except Exception as exc:  # noqa: BLE001
        error_type = sanitize(type(exc).__name__)
        if in_flight_task is None:
            print("baseline: run failed: " + error_type, file=sys.stderr)
            return 5
        unreported_attempt = {"task_id": in_flight_task, "error_type": error_type}
    aggregate = _aggregate(started_at, manifest, reports,
                           int((time.monotonic() - suite_started) * 1000), real_plan=real_plan,
                           unreported_attempt=unreported_attempt)
    try:
        _write_report(output / "report.json", aggregate)
        _write_text(output / "limitations.txt", "\n".join(aggregate["limitations"]) + "\n", 0o600, exclusive=True)
    except OSError:
        print("baseline: report cannot be written", file=sys.stderr)
        return 5
    print(f"baseline: {aggregate['exit_code']} report={output / 'report.json'}")
    return aggregate["exit_code"]


if __name__ == "__main__":
    raise SystemExit(main())
