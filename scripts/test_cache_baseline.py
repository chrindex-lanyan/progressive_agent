import json
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

from cache_baseline import BaselineError, make_report, read_export, session_measurements, usage_tokens
from harness_baseline import sha256_bytes

PRIVATE = "secret-fixture-text https://fixture.invalid/private"


def fixture():
    events, bodies = [], {}
    config = {"base_url": "https://fixture.invalid/provider", "model": "fixture-model"}
    selection = {"provider_id": "fixture", "model_id": "fixture-model"}
    inputs = [{"content": PRIVATE}]

    def add(kind, event_id, **payload):
        events.append(dict(type=kind, event_id=event_id, payload=payload))

    for i, (prompt, hit) in enumerate([(100, 0), (200, 160), (200, 180), (100, 50), (100, None), (None, None)]):
        if i == 2:
            add("clock.notice", "clock")
        messages = [dict(role="system", content="fixed"),
                    dict(role="user", content="summary" if i == 3 else PRIVATE)]
        if i in (1, 2):
            messages.append(dict(role="assistant", content="more"))
        if i == 2:
            messages.append(dict(role="user", content="fixture clock notice at 00:10 UTC"))
        raw = json.dumps(dict(model="fixture-model", messages=messages, tools=[])).encode()
        sha = sha256_bytes(raw)
        bodies[sha] = raw
        snap, rid = f"snapshot-{i}", f"attempt-{i}"
        add("request.snapshot", snap, purpose="main", selection=selection.copy(), provider_config=config.copy(),
            context_event_ids=["clock"] if i >= 2 else [], run_id="run", step_id=snap,
            request_sha256=sha, request_body_asset=dict(sha256=sha, bytes=len(raw)),
            context_plan_summary={"l1": {"transforms": 1}} if i == 3 else None)
        add("budget.admitted", f"admit-{i}", request_id=rid, purpose="main", run_id="run", selection=selection)
        add("model.request.started", f"start-{i}", attempt_id=rid, snapshot_event_id=snap, run_id="run", step_id=snap)
        usage = {"prompt_tokens": prompt} if prompt is not None else None
        if hit is not None:
            usage.update(prompt_tokens_details={"cached_tokens": hit})
        add("budget.settled", f"settled-{i}", request_id=rid, status="not_sent" if usage is None else "completed", usage=usage)
    return events, inputs, bodies


def measure(data):
    events, inputs, bodies = data
    return session_measurements(events, inputs, lambda snapshot: json.loads(bodies[snapshot["request_sha256"]]))


class CacheBaselineTest(unittest.TestCase):
    def test_four_groups_weighted_totals_and_unknown(self):
        report = make_report([("session", measure(fixture()))], "synthetic")
        self.assertEqual([row["group"] for row in report["attempts"]],
                         ["cold_start", "stable", "clock_boundary", *["post_compaction"] * 3])
        self.assertTrue(all(report["coverage"].values()))
        for group, rate in (("cold_start", 0), ("stable", .8), ("clock_boundary", .9)):
            self.assertEqual(report["groups"][group]["hit_rate"], rate)
        self.assertEqual(report["groups"]["post_compaction"]["measured_subset"]["hit_rate"], .5)
        self.assertEqual(report["total"]["measured_subset"]["hit_rate"], 390 / 600)
        self.assertEqual(report["total"]["prompt_tokens"], 700)
        self.assertIsNone(report["total"]["hit_tokens"])
        self.assertIsNone(report["total"]["hit_rate"])
        self.assertEqual(report["total"]["unknown"], 1)
        self.assertEqual(report["total"]["not_sent"], 1)
        cold, stable, clock, compact, *_ = report["attempts"]
        self.assertEqual(cold["prefix_sha256"], stable["prefix_sha256"])
        self.assertEqual(cold["prefix_sha256"], clock["prefix_sha256"])
        self.assertNotEqual(cold["prefix_sha256"], compact["prefix_sha256"])
        self.assertEqual(compact["cold_common_messages"], 1)
        self.assertNotIn("fixture", json.dumps(report))
        self.assertNotIn("https://", json.dumps(report))

    def test_invalid_conflicting_and_zero_tokens(self):
        for fields in ({}, {"cached_tokens": False}, {"cached_tokens": 11},
                       {"cached_tokens": 1, "prompt_cache_hit_tokens": 2},
                       {"cached_tokens": 2, "prompt_cache_miss_tokens": 7}, {"prompt_cache_miss_tokens": 10}):
            self.assertEqual(usage_tokens(dict(prompt_tokens=10, **fields)), (10, None, None))
        self.assertEqual(usage_tokens(dict(prompt_tokens=10, cached_tokens=3, prompt_cache_hit_tokens=3)), (10, 3, 7))
        self.assertEqual(usage_tokens(dict(prompt_tokens=0, cached_tokens=0)), (0, 0, 0))
        self.assertEqual(usage_tokens({"prompt_tokens": True}), (None, None, None))

    def test_only_unknown_has_no_zero_totals_or_coverage(self):
        data = fixture()
        for event in data[0]:
            if event["type"] == "budget.settled":
                event["payload"]["usage"] = None
        report = make_report([("one", measure(data))], "synthetic")
        self.assertFalse(any(report["coverage"].values()))
        for group in [report["total"], *report["groups"].values()]:
            for key in ("prompt_tokens", "hit_tokens", "miss_tokens", "hit_rate", "measured_subset"):
                self.assertIsNone(group[key])

    def test_fixed_controls_bindings_and_duplicate_sessions(self):
        data = fixture()
        original = measure(data)
        data[1][0]["content"] = "different input"
        with self.assertRaisesRegex(BaselineError, "fixed user inputs differ"):
            make_report([("one", original), ("two", measure(data))], "synthetic")
        with self.assertRaisesRegex(BaselineError, "duplicate session"):
            make_report([("one", original), ("one", original)], "synthetic")
        data[0][0]["payload"]["provider_config"]["base_url"] = PRIVATE
        with self.assertRaisesRegex(BaselineError, "endpoint or options changed"):
            measure(data)
        data = fixture()
        data[0][2]["payload"]["step_id"] = "mismatch"
        with self.assertRaisesRegex(BaselineError, "snapshot binding"):
            measure(data)

    def test_unsent_does_not_claim_cold_and_unbound_unknown_is_retained(self):
        data = fixture()
        data[0][3]["payload"].update(status="not_sent", usage=None)
        data[0].append(dict(type="budget.admitted", event_id="unbound", payload=dict(request_id="unbound", purpose="main")))
        report = make_report([("one", measure(data))], "synthetic")
        self.assertEqual(report["attempts"][1]["group"], "cold_start")
        self.assertEqual(report["unbound_unsettled"], 1)
        self.assertEqual(report["total"]["unknown"], 2)
        self.assertIsNone(report["total"]["prompt_tokens"])

    def test_verified_reader_and_cli_do_not_print_private_data(self):
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "session.zip"
            verifier = Path(tmp) / "verify"
            verdict = {"verified": True, "redacted": False, "session_id": "test-fixture", "replay": {"replayable": True}}
            verifier.write_text(f"#!{sys.executable}\nimport sys\nassert sys.argv[1] == '--verify-export'\n"
                                f"print({json.dumps(verdict)!r})\n", encoding="utf-8")
            verifier.chmod(0o700)
            events, inputs, assets = fixture()
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr("state.json", json.dumps({"inputs": inputs}))
                output.writestr("events.jsonl", "\n".join(map(json.dumps, events)))
                for digest, body in assets.items():
                    output.writestr(f"assets/{digest}", body)
            self.assertEqual(read_export(archive, verifier)[1], measure((events, inputs, assets)))
            command = [sys.executable, "-B", str(Path(__file__).with_name("cache_baseline.py")), "--binary", str(verifier),
                       "--source", "synthetic", str(archive)]
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn(PRIVATE, result.stdout)
            verifier.write_text(f"#!{sys.executable}\nimport sys\nprint({PRIVATE!r}, file=sys.stderr)\nsys.exit(1)\n",
                                encoding="utf-8")
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 2)
            self.assertFalse(result.stdout)
            self.assertNotIn(PRIVATE, result.stderr)
            self.assertNotIn(str(archive), result.stderr)
