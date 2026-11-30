#!/usr/bin/env python3
"""Offline cache measurement over verified Progressive Agent session exports."""
from __future__ import annotations

import argparse
import io
import json
import re
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

from harness_baseline import (BaselineError, _read_bounded_file, _real_usage_report,
                              canonical_hash, sha256_bytes)
from offline_backup import _journal_json

MAX_BUNDLE_BYTES = 16 * 1024 * 1024
GROUPS = ("cold_start", "stable", "clock_boundary", "post_compaction")


def require(condition, reason):
    if not condition:
        raise BaselineError(reason)


def read_export(path, verifier):
    raw = _read_bounded_file(path, MAX_BUNDLE_BYTES, "session export")
    # Verify exactly the bytes we inspect, even if the original file is replaced.
    with tempfile.TemporaryDirectory(prefix="pa-cache-") as directory:
        copy = Path(directory) / "session.zip"
        copy.write_bytes(raw)
        checked = subprocess.run([str(verifier.resolve()), "--verify-export", str(copy)],
                                 stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                 stdin=subprocess.DEVNULL, env={}, timeout=120, check=True)
    verdict = json.loads(checked.stdout)
    require(verdict.get("verified") is True and verdict.get("redacted") is False
            and verdict.get("replay", {}).get("replayable") is True,
            "a full, replayable session export is required")
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        state = _journal_json(archive.read("state.json"))
        events = [_journal_json(line) for line in archive.read("events.jsonl").split(b"\n") if line]

        def read_body(snapshot):
            reference = snapshot.get("request_body_asset") or {}
            sha = reference.get("sha256")
            require(isinstance(sha, str) and re.fullmatch(r"[0-9a-f]{64}", sha)
                    and sha == snapshot.get("request_sha256"), "main request body reference is unavailable")
            raw_body = archive.read(f"assets/{sha}")
            require(len(raw_body) == reference.get("bytes") and sha256_bytes(raw_body) == sha,
                    "main request body failed integrity check")
            return _journal_json(raw_body)

        return verdict["session_id"], session_measurements(events, state["inputs"], read_body)


def usage_tokens(usage):
    if not isinstance(usage, dict):
        return None, None, None
    def count(value):
        return value if type(value) is int and 0 <= value < 2**64 else None
    prompt = count(usage.get("prompt_tokens"))
    if prompt is None:
        return None, None, None
    details = usage.get("prompt_tokens_details")
    candidates = [usage[key] for key in ("prompt_cache_hit_tokens", "cache_hit_tokens", "cached_tokens")
                  if key in usage and usage[key] is not None]
    if isinstance(details, dict) and details.get("cached_tokens") is not None:
        candidates.append(details["cached_tokens"])
    hits = count(candidates[0]) if candidates else None
    if hits is None or hits > prompt or any(count(value) != hits for value in candidates):
        return prompt, None, None
    misses = prompt - hits
    explicit = usage.get("prompt_cache_miss_tokens")
    if explicit is not None and count(explicit) != misses:
        return prompt, None, None
    return prompt, hits, misses


def common_prefix(left, right):
    for index, (a, b) in enumerate(zip(left, right)):
        if a != b:
            return index
    return min(len(left), len(right))


def session_measurements(events, inputs, read_body):
    require(_real_usage_report(events)["evidence_status"] == "observed", "invalid budget journal")
    # This deliberately supports fixed text-only, externally supplied input scripts.
    require(bool(inputs) and all(isinstance(item.get("content"), str) and not item.get("images")
                                and not item.get("documents") and item.get("origin", "user") == "user"
                                for item in inputs), "fixed text-only user input is required")
    input_hash = canonical_hash([item["content"] for item in inputs])
    config_hash = None
    snapshots, admissions, settlements = {}, {}, {}
    bound = set()
    clock_ids = set()
    records = []
    for event in events:
        kind, payload = event["type"], event["payload"]
        if kind == "clock.notice":
            clock_ids.add(event["event_id"])
        elif kind == "request.snapshot" and payload.get("purpose") == "main":
            selection, config = payload["selection"], payload["provider_config"]
            require(all(isinstance(field, str) and field for field in
                        (selection.get("provider_id"), selection.get("model_id"), config.get("base_url"),
                         config.get("model"))), "main model or endpoint is unavailable")
            fingerprint = canonical_hash([selection, config])
            require(config_hash in (None, fingerprint), "main model, endpoint or options changed")
            config_hash = fingerprint
            body = read_body(payload)
            messages = body.get("messages")
            require(body.get("model") == config["model"] and isinstance(messages, list) and bool(messages),
                    "main request wire model or messages are unavailable")
            options = canonical_hash({key: value for key, value in body.items() if key != "messages"})
            # Hash each whole message first. JSON key order is ignored, content and array order are not.
            current = [canonical_hash(message) for message in messages]
            ids = clock_ids.intersection(payload["context_event_ids"])
            plan = payload.get("context_plan_summary") or {}
            compaction = bool(plan.get("l2") or (plan.get("l1") or {}).get("transforms"))
            snapshots[event["event_id"]] = (payload, (current, options, ids, compaction))
        elif kind == "budget.admitted":
            admissions[payload["request_id"]] = payload
        elif kind == "budget.settled":
            settlements[payload["request_id"]] = payload
        elif kind == "model.request.started":
            request_id = payload["attempt_id"]
            admission = admissions.get(request_id)
            require(admission is not None and request_id not in bound, "invalid request admission binding")
            bound.add(request_id)
            if admission["purpose"] != "main":
                require(payload["snapshot_event_id"] not in snapshots, "main request purpose mismatch")
                continue
            snapshot = snapshots.get(payload["snapshot_event_id"])
            require(snapshot is not None and payload.get("step_id") == snapshot[0].get("step_id")
                    and payload.get("run_id") == snapshot[0].get("run_id") == admission.get("run_id")
                    and admission.get("selection") == snapshot[0].get("selection"),
                    "invalid main request snapshot binding")
            records.append((request_id, payload["snapshot_event_id"]))

    require(config_hash is not None and bool(records), "no main request attempts were found")
    unbound = [settlements.get(key, {}).get("status", "unsettled") for key in admissions if key not in bound
               and admissions[key]["purpose"] == "main"]
    require(all(status in ("unsettled", "not_sent") for status in unbound), "main settlement has no request binding")
    rows = []
    classified = {}
    cold = previous = None
    seen_clock_ids = set()
    post_compaction = False
    for request_id, snapshot_id in records:
        settlement = settlements.get(request_id, {})
        outcome = settlement.get("status", "unsettled")
        evidence = classified.get(snapshot_id)
        if evidence is None:
            current, options, ids, compaction = snapshots[snapshot_id][1]
            clock = bool(ids - seen_clock_ids)
            after = post_compaction or compaction
            group = ("cold_start" if previous is None else "clock_boundary" if clock else
                     "post_compaction" if after else "stable")
            anchor = cold if cold is not None else current
            evidence = {"group": group, "clock_boundary": clock, "compaction_applied": compaction,
                        "post_compaction": after, "options_sha256": options,
                        "prefix_sha256": canonical_hash([options, current[:len(anchor)]]),
                        "cold_common_messages": common_prefix(anchor, current),
                        "previous_common_messages": common_prefix(previous, current) if previous else None,
                        "message_count": len(current)}
            if outcome != "not_sent":
                classified[snapshot_id] = evidence
                cold, previous, post_compaction = anchor, current, after
                seen_clock_ids.update(ids)
        prompt, hit, miss = usage_tokens(settlement.get("usage"))
        rows.append(dict(evidence, outcome=outcome, prompt_tokens=prompt, hit_tokens=hit, miss_tokens=miss))
    return config_hash, input_hash, rows, unbound.count("unsettled"), unbound.count("not_sent")


def summarize(rows):
    possible = [row for row in rows if row["outcome"] != "not_sent"]
    known = [row for row in possible if row["hit_tokens"] is not None]
    prompt = sum(row["prompt_tokens"] for row in known)
    hits = sum(row["hit_tokens"] for row in known)
    misses = sum(row["miss_tokens"] for row in known)
    complete = bool(known) and len(known) == len(possible)
    return {
        "attempts": len(rows), "not_sent": len(rows) - len(possible),
        "measured": len(known), "unknown": len(possible) - len(known),
        "confirmed_hit_requests": sum(row["hit_tokens"] > 0 for row in known),
        "confirmed_full_miss_requests": sum(row["hit_tokens"] == 0 and row["miss_tokens"] > 0 for row in known),
        "confirmed_requests_with_misses": sum(row["miss_tokens"] > 0 for row in known),
        "prompt_tokens": (sum(row["prompt_tokens"] for row in possible) if possible
                          and all(row["prompt_tokens"] is not None for row in possible) else None),
        "hit_tokens": hits if complete else None, "miss_tokens": misses if complete else None,
        "hit_rate": hits / prompt if complete and prompt else None,
        "measured_subset": {"prompt_tokens": prompt, "hit_tokens": hits, "miss_tokens": misses,
                            "hit_rate": hits / prompt if prompt else None} if known else None,
    }


def make_report(exports, source):
    require(bool(exports), "at least one session export is required")
    seen = set()
    rows = []
    unbound_unknown = unbound_not_sent = 0
    config, inputs, *_ = exports[0][1]
    for index, (session_id, result) in enumerate(exports, 1):
        require(session_id not in seen, "duplicate session export")
        seen.add(session_id)
        model, fixed_input, observations, unknown, not_sent = result
        require(model == config and fixed_input == inputs, "model, endpoint, options or fixed user inputs differ")
        rows.extend(dict(row, session=index, attempt=i) for i, row in enumerate(observations, 1))
        unbound_unknown += unknown
        unbound_not_sent += not_sent
    groups = {name: summarize([row for row in rows if row["group"] == name]) for name in GROUPS}
    total = summarize(rows)
    total["attempts"] += unbound_unknown + unbound_not_sent
    total["not_sent"] += unbound_not_sent
    total["unknown"] += unbound_unknown
    if unbound_unknown:
        total.update(prompt_tokens=None, hit_tokens=None, miss_tokens=None, hit_rate=None)
    return {"schema_version": 1, "source_label": source, "provider_called": False, "session_count": len(seen),
            "model_endpoint_options_sha256": config, "fixed_user_input_sha256": inputs,
            "unbound_unsettled": unbound_unknown, "unbound_not_sent": unbound_not_sent,
            "coverage": {"hit_observed": total["confirmed_hit_requests"] > 0,
                         "full_miss_observed": total["confirmed_full_miss_requests"] > 0,
                         "all_groups_measured": all(group["measured"] > 0 for group in groups.values())},
            "total": total, "groups": groups, "attempts": rows}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True, help="trusted local Progressive Agent executable")
    parser.add_argument("--source", choices=("synthetic", "recorded"), required=True,
                        help="operator-supplied label, not transport attestation")
    parser.add_argument("export", type=Path, nargs="+", help="private full_record session ZIP(s)")
    args = parser.parse_args()
    try:
        report = make_report([read_export(path, args.binary) for path in args.export], args.source)
    except BaselineError as error:
        print(f"cache baseline: {error}", file=sys.stderr)
        return 2
    except (OSError, ValueError, TypeError, KeyError, AttributeError, RecursionError,
            OverflowError, RuntimeError, zipfile.BadZipFile, subprocess.SubprocessError):
        print("cache baseline: unable to verify or read the full session export", file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
