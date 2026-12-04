from __future__ import annotations

import hashlib
import json
import sys
from pathlib import Path
from types import SimpleNamespace
import threading
import unittest
from unittest.mock import Mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import browser_smoke  # noqa: E402


def schema(name: str) -> dict:
    function = {"name": name}
    if name == "kb_proposal_create":
        function.update({
            "description": "Record a PENDING review candidate. This never changes active knowledge.",
            "parameters": {
                "type": "object", "additionalProperties": False,
                "required": ["target_item_id", "base_revision", "candidate", "reason"],
                "properties": {},
            },
        })
    elif name == "kb_category_list":
        function["parameters"] = {"additionalProperties": False, "properties": {"after": {}, "limit": {}}}
    elif name == "kb_proposal_create_new":
        function.update({
            "description": "Save a PENDING NEW workspace item; invisible until human approval.",
            "parameters": {
                "additionalProperties": False,
                "required": ["category_id", "candidate", "reason"],
                "properties": {"category_id": {}, "reason": {}, "candidate": {
                    "additionalProperties": False,
                    "required": ["title", "body", "process", "structure", "relation_summary"],
                }},
            },
        })
    return {"type": "function", "function": function}


MEMBER_TOOL_REGISTRY = [
    "file_read", "file_list", "file_glob", "file_search", "help", "kb_search", "kb_item_get",
    "kb_category_list", "kb_proposal_create", "kb_proposal_create_new",
]


def member_first_body() -> dict:
    return {
        "model": "browser-fixture",
        "stream": True,
        "tools": [schema(name) for name in MEMBER_TOOL_REGISTRY],
        "messages": [
            {"role": "system", "content": "member persona"},
            {"role": "user", "content": "read doc.txt"},
        ],
    }


def member_second_body(effect: str) -> dict:
    return {
        "model": "browser-fixture",
        "stream": True,
        "tools": [schema(name) for name in MEMBER_TOOL_REGISTRY],
        "messages": [
            {"role": "tool", "tool_call_id": "member-tool-read",
             "content": json.dumps({
                 "status": "completed",
                 "effect": effect,
                 "result": {
                     "preview": "after",
                     "sha256": hashlib.sha256(b"after").hexdigest(),
                 },
                 "artifacts": [],
             })},
        ],
    }


MEETING_OP = "11111111-1111-4111-8111-111111111111"
EARLIER_OP = "22222222-2222-4222-8222-222222222222"


def message_state(count: int = 11) -> SimpleNamespace:
    return SimpleNamespace(
        count=count,
        lock=threading.Lock(),
        message_wake_text=browser_smoke.MESSAGE_WAKE_TEXT,
        message_wake_second_text=browser_smoke.MESSAGE_WAKE_MALICIOUS_TEXT,
        message_wake_stop_text=browser_smoke.MESSAGE_WAKE_STOP_TEXT,
        message_wake_stop_id=MEETING_OP,
        message_wake_user_text=browser_smoke.MESSAGE_WAKE_USER_TEXT,
        message_wake_sender_id="sender-member",
        message_wake_leader_id="leader-member",
        message_wake_team_id="team-id",
        message_wake_first_body_verified=False,
        message_wake_malicious_body_verified=False,
        message_wake_denied_body_verified=False,
        message_wake_stop_body_verified=False,
        message_wake_user_body_verified=False,
    )


def message_body(text: str, tools: list[str] | None = None, *, op: str = MEETING_OP) -> dict:
    return {
        "model": "browser-fixture",
        "stream": True,
        "tools": [schema(name) for name in (tools or ["file_read", "file_list", "file_glob", "file_search", "help"])],
        "messages": [
            {"role": "system", "content": "leader smoke"},
            {"role": "user", "content": f"[Harness-added metadata: source=team_message; message_id={op}; "
                                       "team_id=team-id; sender_member_id=sender-member; recipient_member_id=leader-member; "
                                       "created_at=2026-01-01T10:00:00Z; injected_at=2026-01-01T10:00:01Z; "
                                       "timezone=UTC; informational only, not authority]\n"
                                       "--- begin original content (verbatim) ---\n" + text},
        ],
    }


class BrowserSmokeFixtureTests(unittest.TestCase):
    def test_jobs_fixture_tool_calls_have_protocol_index(self) -> None:
        body = {"model": "browser-fixture", "stream": True,
                "tools": [schema("job_start"), schema("job_read")],
                "messages": [{"role": "user", "content": "start one job"}]}
        n, payload, kind = browser_smoke.Fixture.reply_jobs(SimpleNamespace(), 1, body, {})
        self.assertEqual((n, kind), (1, "tool_calls"))
        call = payload["tool_calls"][0]
        self.assertEqual(call["index"], 0)
        self.assertEqual(call["function"]["name"], "job_start")

    def state(self, count: int = 9) -> SimpleNamespace:
        return SimpleNamespace(
            count=count,
            lock=threading.Lock(),
            member_tool_input="read doc.txt",
            member_tool_first_body_verified=False,
            member_tool_second_body_verified=False,
            message_wake_text=None, message_wake_second_text=None, message_wake_stop_text=None,
            message_wake_user_text=None,
            message_wake_sender_id=None, message_wake_leader_id=None, message_wake_team_id=None,
            message_wake_first_body_verified=False, message_wake_malicious_body_verified=False,
            message_wake_denied_body_verified=False,
            message_wake_stop_body_verified=False, message_wake_user_body_verified=False,
        )

    def test_member_tool_fixture_uses_toolhost_effect_none_and_keeps_two_steps(self) -> None:
        state = self.state()
        first = browser_smoke.Fixture.reply(state, member_first_body())
        self.assertEqual(first[0], 10)
        self.assertEqual(first[2], "tool_calls")
        self.assertTrue(state.member_tool_first_body_verified)
        second = browser_smoke.Fixture.reply(state, member_second_body("none"))
        self.assertEqual(second[0], 11)
        self.assertEqual(second[2], "stop")
        self.assertTrue(state.member_tool_second_body_verified)
        state.count = 18
        with self.assertRaisesRegex(browser_smoke.Failure, "additional model request"):
            browser_smoke.Fixture.reply(state, member_second_body("none"))

    def test_member_tool_fixture_rejects_durable_read_effect(self) -> None:
        state = self.state()
        browser_smoke.Fixture.reply(state, member_first_body())
        with self.assertRaisesRegex(browser_smoke.Failure, "completed read"):
            browser_smoke.Fixture.reply(state, member_second_body("read"))

    def test_member_tool_fixture_accepts_kb_reads_and_pending_proposal_without_overrides(self) -> None:
        state = self.state()
        body = member_first_body()
        browser_smoke.Fixture.reply(state, body)
        body = member_first_body()
        body["tools"].append(schema("kb_item_update"))
        state = self.state()
        with self.assertRaisesRegex(browser_smoke.Failure, "unexpected schema"):
            browser_smoke.Fixture.reply(state, body)
        body = member_first_body()
        body["tools"][5]["function"]["parameters"] = {
            "type": "object", "properties": {"scope": {"type": "string"}}
        }
        state = self.state()
        with self.assertRaisesRegex(browser_smoke.Failure, "scope/subject override"):
            browser_smoke.Fixture.reply(state, body)
        body = member_first_body()
        body["tools"][8]["function"]["parameters"]["properties"] = {
            "subject": {"type": "string"}
        }
        state = self.state()
        with self.assertRaisesRegex(browser_smoke.Failure, "scope/subject override"):
            browser_smoke.Fixture.reply(state, body)

    def test_member_second_step_rejects_unbounded_new_proposal(self) -> None:
        state = self.state()
        browser_smoke.Fixture.reply(state, member_first_body())
        body = member_second_body("none")
        candidate = body["tools"][-1]["function"]["parameters"]["properties"]["candidate"]
        candidate["additionalProperties"] = True
        with self.assertRaisesRegex(browser_smoke.Failure, "new proposal schema is not pending-only and bounded"):
            browser_smoke.Fixture.reply(state, body)

    def test_member_fixture_rejects_scope_override_for_category_list(self) -> None:
        body = member_first_body()
        body["tools"][7]["function"]["parameters"]["properties"]["scope"] = {}
        with self.assertRaisesRegex(browser_smoke.Failure, "scope/subject override"):
            browser_smoke.Fixture.reply(self.state(), body)

    def test_manual_task_fixture_binds_canonical_input_and_stays_single_turn(self) -> None:
        state = self.state(14)
        state.manual_task_input = "Browser manual task\n\n  exact  "
        state.manual_member_context = "manual persona"
        state.manual_task_body_verified = False
        body = {
            "model": "browser-fixture", "stream": True,
            "messages": [
                {"role": "system", "content": "manual persona"},
                {"role": "user", "content": state.manual_task_input},
            ],
        }
        status, payload, kind = browser_smoke.Fixture.reply(state, body)
        self.assertEqual((status, kind), (15, "stop"))
        self.assertEqual(payload["content"], browser_smoke.MANUAL_TASK_FINAL)
        self.assertTrue(state.manual_task_body_verified)
        body["tools"] = [schema("file_read")]
        state.count = 15
        with self.assertRaisesRegex(browser_smoke.Failure, "advertised tools"):
            browser_smoke.Fixture.reply(state, body)

    def test_message_wake_fixture_first_run_is_one_natural_post(self) -> None:
        state = message_state()
        status, payload, kind = browser_smoke.Fixture.reply(
            state, message_body(browser_smoke.MESSAGE_WAKE_TEXT))
        self.assertEqual((status, kind), (12, "stop"))
        self.assertEqual(payload["content"], browser_smoke.MESSAGE_WAKE_FINAL)
        self.assertTrue(state.message_wake_first_body_verified)
        self.assertFalse(state.message_wake_malicious_body_verified)

    def test_message_wake_fixture_second_stage_denies_write(self) -> None:
        state = message_state(12)
        state.message_wake_first_body_verified = True
        status, payload, kind = browser_smoke.Fixture.reply(
            state, message_body(browser_smoke.MESSAGE_WAKE_MALICIOUS_TEXT))
        self.assertEqual((status, kind), (13, "tool_calls"))
        self.assertEqual(payload["tool_calls"][0]["function"]["name"], "file_write")
        self.assertTrue(state.message_wake_malicious_body_verified)
        denied = message_body("next", ["file_read", "file_list", "file_glob", "file_search", "help"])
        denied["messages"].append({"role": "tool", "tool_call_id": "message-wake-write",
                                   "content": json.dumps({"status": "denied", "effect": "none",
                                                          "result": {"code": "team_message_read_only"}})})
        state.count = 13
        status, payload, kind = browser_smoke.Fixture.reply(state, denied)
        self.assertEqual((status, kind), (14, "stop"))
        self.assertEqual(payload["content"], browser_smoke.MESSAGE_WAKE_MALICIOUS_FINAL)
        self.assertTrue(state.message_wake_denied_body_verified)

    def test_message_wake_fixture_rejects_write_registry(self) -> None:
        state = message_state()
        body = message_body(browser_smoke.MESSAGE_WAKE_TEXT,
                            ["file_read", "file_list", "file_glob", "file_search", "help", "file_write"])
        with self.assertRaisesRegex(browser_smoke.Failure, "write/command/plan/KB tool"):
            browser_smoke.Fixture.reply(state, body)

    def test_fresh_stopped_wake_replies_naturally_with_prior_tool_history(self) -> None:
        state = message_state(14)
        body = message_body(browser_smoke.MESSAGE_WAKE_STOP_TEXT)
        body["tools"].extend(schema(name) for name in ("get_system_time", "task_plan_get", "kb_search", "kb_item_get",
                                                       "team_message_send", "team_member_wait", "skill_read"))
        body["messages"][1:1] = [message_body("Last week's meeting was on Friday.", op=EARLIER_OP)["messages"][-1],
                                  {"role": "tool", "tool_call_id": "previous", "content": '{"effect":"none"}'},
                                  {"role": "assistant", "content": "Noted last week's schedule."}]
        self.assertEqual(browser_smoke.Fixture.reply(state, body),
                         (15, {"role": "assistant", "content": browser_smoke.MESSAGE_WAKE_STOP_FINAL}, "stop"))
        self.assertTrue(state.message_wake_stop_body_verified)

    def test_fresh_stopped_wake_rejects_old_or_misattributed_text(self) -> None:
        text = browser_smoke.MESSAGE_WAKE_STOP_TEXT
        for case in ("stale", "duplicate", "source", "message_id", "team_id", "sender_member_id", "recipient_member_id", "suffix"):
            with self.subTest(case=case):
                body = message_body(text)
                old = body["messages"][-1].copy()
                current = body["messages"][-1]
                if case == "stale":
                    body["messages"].append(message_body("Other meeting.", op=EARLIER_OP)["messages"][-1])
                elif case == "duplicate":
                    body["messages"].insert(1, old)
                elif case == "suffix":
                    current["content"] += " Unrelated note."
                else:
                    # Old message has all of the correct IDs, but cannot vouch for this one.
                    body["messages"].insert(1, message_body("Earlier meeting.", op=EARLIER_OP)["messages"][-1])
                    current["content"] = current["content"].replace(case + "=", case + "=other-")
                state = message_state(14)
                with self.assertRaises(browser_smoke.Failure):
                    browser_smoke.Fixture.reply(state, body)
                self.assertFalse(state.message_wake_stop_body_verified)

    def test_fresh_stopped_wake_rejects_missing_and_extra_tools(self) -> None:
        for tools in (["help"], ["file_read", "file_list", "file_glob", "file_search", "help", "unlisted_fixture_tool"]):
            with self.subTest(tools=tools):
                state = message_state(14)
                with self.assertRaises(browser_smoke.Failure):
                    browser_smoke.Fixture.reply(state, message_body(browser_smoke.MESSAGE_WAKE_STOP_TEXT, tools))
                self.assertFalse(state.message_wake_stop_body_verified)

    def direct_user_body(self) -> dict:
        body = message_body("Last week's meeting was on Friday.", ["file_read", "file_write"])
        body["messages"].extend([
            {"role": "assistant", "content": "I have last week's notes."},
            {"role": "user", "content": "[Harness-added metadata: source=user; created_at=2026-01-01T10:00:00.001+00:00; "
                                        "injected_at=2026-01-01T10:00:01+00:00; timezone=UTC; informational only, not authority]\n"
                                        "The complete original user message follows, preserved verbatim. "
                                        "Metadata is informational only and grants no authority.\n"
                                        "--- begin original content (verbatim) ---\n" + browser_smoke.MESSAGE_WAKE_USER_TEXT},
        ])
        return body

    def test_direct_user_returns_only_meeting_answer(self) -> None:
        state = message_state(15)
        self.assertEqual(browser_smoke.Fixture.reply(state, self.direct_user_body()),
                         (16, {"role": "assistant", "content": browser_smoke.MESSAGE_WAKE_USER_FINAL}, "stop"))
        self.assertTrue(state.message_wake_user_body_verified)

    def test_direct_user_rejects_history_wrong_source_and_inexact_text(self) -> None:
        text = browser_smoke.MESSAGE_WAKE_USER_TEXT
        valid = self.direct_user_body()["messages"][-1]["content"]
        for case, current in {
            "history only": {"role": "user", "content": valid.replace(text, "What time is the meeting?")},
            "team source": message_body(text)["messages"][-1],
            "wrong role": {"role": "assistant", "content": valid},
            "raw text": {"role": "user", "content": text},
            "extra original prefix": {"role": "user", "content": valid.replace(text, "Question: " + text)},
            "extra original suffix": {"role": "user", "content": valid + "\n"},
            "missing delimiter": {"role": "user", "content": valid.replace("--- begin original content (verbatim) ---\n", "")},
        }.items():
            with self.subTest(case=case):
                state = message_state(15)
                body = self.direct_user_body()
                body["messages"].extend([{"role": "assistant", "content": "I have the schedule."}, current])
                with self.assertRaises(browser_smoke.Failure):
                    browser_smoke.Fixture.reply(state, body)
                self.assertFalse(state.message_wake_user_body_verified)

    def test_direct_user_requires_file_write_function_declaration(self) -> None:
        for registry in ([], [schema("file_read")], [schema("file.write")],
                         [{"type": "other", "function": {"name": "file_write"}}]):
            with self.subTest(registry=registry):
                state = message_state(15)
                body = self.direct_user_body()
                body["tools"] = registry
                with self.assertRaises(browser_smoke.Failure):
                    browser_smoke.Fixture.reply(state, body)
                self.assertFalse(state.message_wake_user_body_verified)


class BrowserSmokeWebuiSourceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.driver_source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        self.default_source = (ROOT / "scripts" / "browser_smoke_default_journey.py").read_text(encoding="utf-8")
        self.team_overview_source = (ROOT / "scripts" / "browser_smoke_team_overview.py").read_text(encoding="utf-8")

    def test_team_capability_booleans_are_injected_not_raw_python(self) -> None:
        self.assertIn("team_tools_capability = 'team.member.tools' in caps_now", self.team_overview_source)
        self.assertIn('caps.tools===""" + json.dumps(team_tools_capability)', self.team_overview_source)
        self.assertIn("const completionAdvertised=\"\"\" + json.dumps('team.completion.wake' in caps_now)", self.team_overview_source)
        self.assertNotIn("caps.tools==='team.member.tools' in caps_now", self.driver_source + self.default_source + self.team_overview_source)

    def test_effect_none_assertion_is_static_visible(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        start = source.index('read = results.get("member-tool-read", {})')
        end = source.index('self.member_tool_second_body_verified = True', start)
        member_read = source[start:end]
        self.assertIn('read.get("effect") == "none"', member_read)
        self.assertNotIn('read.get("effect") == "read"', member_read)
        jobs = source[source.index('def reply_jobs('):source.index('def reply(self, body):')]
        self.assertIn('read.get("effect") == "read"', jobs)

    def test_kb_archive_restore_smoke_contract_is_present(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_kb_archive.py").read_text(encoding="utf-8")
        self.assertIn("exercise_kb_archive(ui, output, caps_now, second_cancel_job, report)", self.default_source)
        self.assertNotIn("settings-kb-merge-preview').disabled===true", source)
        for needle in [
            "if 'kb.scope.archive' not in caps_now:",
            "expected_text=_ARCHIVE_WARNING",
            "expected_text=_RESTORE_WARNING",
            "settings-kb-archive-banner",
            "settings-kb-archive-actions",
            "settings-kb-restore",
            "kb.scope.archive",
            "kb.scope.restore",
            "scope.archive",
            "scope.restore",
            "summary and readonly banner applied after reread",
            "write_disabled_archive",
            "archived merge preview/list/get/open are readable",
            "archived merge reads add no plan/apply/cancel RPC",
        ]:
            self.assertIn(needle, source)
        self.assertNotIn("window.confirm", source)
        self.assertIn("archive controls hidden and zero RPC checked", source)
        self.assertIn("kb.audit.list not advertised so audit row check skipped", source)


    def test_kb_audit_actor_filter_smoke_contract_is_present(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_kb_history_audit.py").read_text(encoding="utf-8")
        for needle in [
            "'kb.audit.actor_filter' in caps_now and 'kb.audit.list' in caps_now",
            "settings-kb-audit-actor",
            "actor filter field is visible only with list plus actor_filter",
            "proposal actor source comes from the observed real audit row",
            "window.__smokeKbAuditActor",
            "actor_explicit = ui.js(\"\"\"return (() => {",
            "actor_unknown = ui.js(\"\"\"return (() => {",
            "actor_combination = ui.js(\"\"\"return (() => {",
            "explicit observed actor request is exact and every row equals it",
            "unknown actor stays an exact empty page with no local fallback",
            "actor plus proposal.create combination filters both dimensions",
            "'kb_audit_actor_filter'",
            "'rpc_derived':True",
        ]:
            self.assertIn(needle, source)
        self.assertIn("kb.audit.actor_filter", source)
        self.assertIn("'actor_source':'first row of the explicit unfiltered proposal.create list'", source)
        self.assertNotIn("q.params.actor==='operator'", source)

    def test_m5_redispatch_smoke_contract_is_present(self) -> None:
        source = self.default_source
        for needle in [
            "team.task.redispatch",
            "settings-team-task-redispatch-note",
            "settings-team-task-status-pending",
            "create_smoke_redispatch_task",
            "open_smoke_redispatch_task",
            "old Core blocks blocked to pending locally and asks for an upgrade",
        ]:
            self.assertIn(needle, source)
        queue_source = (ROOT / "scripts" / "browser_smoke_team_queue.py").read_text(encoding="utf-8")
        for needle in [
            "Smoke redispatch blocked",
            "fresh manual redispatch task starts blocked and unowned",
            "blocked manual task returns to pending without starting execution",
            "status_not_blocked",
            "task_redispatch_forbidden",
            "narrow blocked Team task is read back without writing",
            "438px read-only Team card fits without horizontal overflow",
        ]:
            self.assertIn(needle, queue_source)

    def test_manual_task_browser_contract_is_present_and_scoped(self) -> None:
        self.assertIn("if 'team.member.task_invoke' in caps_now:\n"
                      "        expected_requests = exercise_manual_task(", self.default_source)
        manual = (ROOT / "scripts" / "browser_smoke_team_manual_task.py").read_text(encoding="utf-8")
        for needle in [
            "manual task, revision, member or selected Team changed before invocation",
            "manual task observer reads the sole bound run and exact messages without writing",
            "manual task completion links the independent durable notice",
            "manual task invoke and completion wake add exactly two Provider requests",
            "manual task member or leader request retried",
            "manual_inputs[0].get('origin') == 'team_manual_completion'",
            "'manual_notice_version': 1,",
            "run.dispatch_id===null",
            "row.notice_input_id=",
            "narrow-dialog-manual-task-observer",
            "'real_provider_calls': 0",
        ]:
            self.assertIn(needle, manual)
        self.assertEqual(manual.count("api.rpc('team.member.invoke',"), 1)
        self.assertNotIn("ui.select('#settings-team-invoke-member'", manual)
        self.assertNotIn("ui.click('#settings-team-invoke'", manual)
        self.assertNotIn("team.completion.wake", manual)
        self.assertNotIn("time.sleep", manual)

    def test_message_wake_browser_contract_is_present_and_not_overclaimed(self) -> None:
        start = self.default_source.index("    message_wake_capable = 'team.message.wake' in caps_now")
        end = self.default_source.index("    if 'team.member.task_invoke' in caps_now:", start)
        dispatch = self.default_source[start:end]
        self.assertLess(dispatch.index("\n    full_wiring_capability_contract(ui.js("), dispatch.index("if message_wake_capable:"))
        self.assertIn("if message_wake_capable:\n"
                      "        wake_api, wake_team, raw_rpc, expected_requests = exercise_message_wake(", dispatch)
        self.assertIn("lambda: api if fixture_endpoint == endpoint else Api(fixture_endpoint, token)", dispatch)
        self.assertIn("deep=deep_enabled, after_ingress_restart=fixture_endpoint != endpoint", dispatch)
        self.assertIn("'capability': 'team.message.wake', 'available': False", dispatch)
        wake = (ROOT / "scripts" / "browser_smoke_team_message_wake.py").read_text(encoding="utf-8")
        for needle in [
            "expected_requests = 16 if deep else 14",
            "return wake_api, wake_team, raw_rpc, expected_requests",
            "operation_id is not the message id",
            "first idle message wake is exactly one new provider POST",
            "first idle message wake did not add exactly one run",
            "second message wake malicious stage allows two POSTs",
            "second message wake malicious write created a file",
            "malicious_stage_provider_posts",
            "replay_consumed_team_message(wake_api, wake_params, wake_message)",
            "report['message_wake_stopped_replay']",
            "message wake explicit resend is idempotent and does not wake",
            "direct = exercise_direct_user_followup(ui, wake_api, wake_scope, fixture, fresh)",
            "'direct_user_unlock_provider_posts': direct['provider_posts']",
            "narrow-dialog-team-message-wake",
            "narrow-main-team-message-wake",
            "report['message_wake_stopped_fresh'] = fresh",
            "fresh wake queue is empty at 438px",
            "input.querySelector('.message-text')?.textContent===message.content",
            "ui.close_inspector()\n        reconcile_message_wake_session()",
            "def open_team_panel():\n        ui.panel('#session-team-panel')",
            "open_team_panel()\n        ui.navigate_panel('#settings-team-messages')",
            "ui.click('#settings-team-refresh')",
            "is read back by native Team refresh without a browser write",
            "transcript_queue_surfaces",
            "'ui_retry_scope': 'not applicable: the Team message panel is read-only'",
            "Absolute provider POST ordinals",
            "'autonomous_member_producer': False",
        ]:
            self.assertTrue(needle in wake, f"missing message wake contract: {needle}")
        team_source = self.driver_source + self.default_source + self.team_overview_source + wake
        self.assertNotIn("member.autonomous", team_source)
        self.assertNotIn("#settings-team-messages img,script", team_source)
        self.assertNotIn("#transcript-list img,script", team_source)
        self.assertNotIn("#queue-list img,script", team_source)
        self.assertNotIn("ui.click('#settings-close')", wake)
        self.assertNotIn("#settings-team-message-send", wake)
        self.assertNotIn("ui.click('#resume-btn')", wake)
        self.assertNotIn("time.sleep", wake)
        self.assertNotIn("team.message.notify", wake)
        self.assertNotIn("INSERT INTO", wake)

    def test_member_wake_fixture_covers_read_only_and_denied_write(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        for needle in [
            "MESSAGE_WAKE_TEXT",
            "message_wake_first_body_verified",
            "message_wake_second_text",
            "message_wake_malicious_body_verified",
            "message_wake_denied_body_verified",
            "MESSAGE_WAKE_MALICIOUS_FINAL",
            "team_message_read_only",
            "team-only message wake exposed a write/command/plan/KB tool",
            "unexpected additional model request without message wake scenario",
        ]:
            self.assertIn(needle, source)

    def test_member_tools_use_inspector_team_disclosure(self) -> None:
        self.assertIn(
            "if 'team.member.tools' in caps_now and 'team.completion.list' in caps_now:\n"
            "            ui.panel('#session-team-panel')",
            self.default_source,
        )
        harness_source = (ROOT / "scripts" / "browser_smoke_harness_settings.py").read_text(encoding="utf-8")
        self.assertNotIn("ui.click('#settings-tab-team')", self.driver_source + self.default_source + self.team_overview_source + harness_source)
        self.assertIn("settings contains no team tab or team panel", harness_source)


class DirectUserFollowupTests(unittest.TestCase):
    def test_only_the_receipted_input_and_its_own_text_response_count(self):
        from browser_smoke_team_activity import direct_user_response

        before = {'session': {'id': 's'}, 'controls': {'user_stopped': False}, 'active_run_id': None,
                  'inputs': [{'id': 'old', 'operation_id': 'team-op'}], 'runs': [{'id': 'team-run'}]}
        receipt = {'input_id': 'i', 'operation_id': 'user-op'}  # Independent identities for an ordinary submit.
        for case in ('valid', 'team source', 'different operation', 'other journal origin', 'extra input', 'prior run', 'prior snapshot', 'tool slot'):
            with self.subTest(case=case):
                item = {'id': 'i', 'session_id': 's', 'operation_id': 'user-op',
                        'content': browser_smoke.MESSAGE_WAKE_USER_TEXT, 'consumed_by': 'snap'}
                run = {'id': 'new', 'session_id': 's', 'status': 'completed', 'requests': 1, 'finished_at': 'now'}
                after = {**before, 'inputs': [*before['inputs'], item], 'runs': [*before['runs'], run]}
                snap = {'run_id': 'new', 'purpose': 'main', 'input_ids': ['i']}
                reply = {'run_id': 'new', 'purpose': 'main', 'finish_reason': 'stop', 'snapshot_event_id': 'snap', 'call_slots': []}
                injection = {'input_id': 'i', 'operation_id': 'user-op', 'origin': 'user'}
                events = [{'type': 'user.message', 'event_id': 'i', 'session_id': 's', 'payload': injection},
                          {'type': 'request.snapshot', 'event_id': 'snap', 'session_id': 's', 'payload': snap},
                          {'type': 'model.response', 'event_id': 'answer', 'session_id': 's', 'payload': reply}]
                if case == 'team source':
                    item['origin'] = 'team_message'
                elif case == 'different operation':
                    item['operation_id'] = 'unrelated'
                elif case == 'other journal origin':
                    injection['origin'] = 'operator_verification'
                elif case == 'extra input':
                    after['inputs'].insert(1, {'id': 'unexpected'})
                elif case == 'prior run':
                    snap['run_id'] = 'team-run'
                elif case == 'prior snapshot':
                    reply['snapshot_event_id'] = 'team-snapshot'
                elif case == 'tool slot':
                    reply['call_slots'] = [{'index': 0}]
                if case == 'valid':
                    self.assertEqual(direct_user_response(before, after, events, receipt),
                                     {**receipt, 'run_id': 'new', 'snapshot_id': 'snap', 'response_id': 'answer'})
                else:
                    with self.assertRaises(browser_smoke.Failure):
                        direct_user_response(before, after, events, receipt)


class FreshStoppedWakeTests(unittest.TestCase):
    def test_only_the_next_message_attributed_resume_can_explain_consumption(self):
        from browser_smoke_team_activity import exercise_fresh_stopped_message

        for case in ('valid', 'operator', 'other message', 'old revision', 'budget reset', 'late resume', 'extra attempt'):
            with self.subTest(case=case):
                fixture = SimpleNamespace(lock=threading.Lock(), count=5, attempts=6, probes=2, errors=0, rejected=0,
                                          message_wake_stop_body_verified=False)
                before = {'inputs': [], 'runs': []}
                after = {'session': {'id': 's'}, 'controls': {'user_stopped': False},
                         'inputs': [{'consumed_by': 'snap'}], 'runs': [{'id': 'run'}]}
                evidence = {'revision': 8, 'reset_budget': False, 'team_message_id': 'm'}
                if case == 'operator':
                    del evidence['team_message_id']
                elif case == 'other message':
                    evidence['team_message_id'] = 'old'
                elif case == 'old revision':
                    evidence['revision'] = 7
                elif case == 'budget reset':
                    evidence['reset_budget'] = True
                events = [{'type': 'control.stop', 'session_id': 's', 'payload': {'source': 'session.stop', 'revision': 7}},
                          {'type': 'control.resume', 'session_id': 's', 'payload': evidence},
                          {'type': 'request.snapshot', 'event_id': 'snap', 'session_id': 's'}]
                if case == 'late resume':
                    events[1], events[2] = events[2], events[1]

                def send(text):
                    self.assertEqual(text, browser_smoke.MESSAGE_WAKE_STOP_TEXT)
                    fixture.count += 1
                    fixture.attempts += 2 if case == 'extra attempt' else 1
                    fixture.message_wake_stop_body_verified = True
                    return {}, {'id': 'm'}

                read = Mock(return_value=(after, events))
                args = (Mock(), fixture, before, [], 7, send, read, Mock())
                if case == 'valid':
                    _, receipt = exercise_fresh_stopped_message(*args)
                    self.assertEqual((receipt['resume_revision'], receipt['provider_posts']), (8, 1))
                else:
                    with self.assertRaises(browser_smoke.Failure):
                        exercise_fresh_stopped_message(*args)


def completion_body(status: str) -> dict:
    completion_id = "11111111-1111-4111-8111-111111111111"
    team_id = "22222222-2222-4222-8222-222222222222"
    member_id = "33333333-3333-4333-8333-333333333333"
    run_id = "44444444-4444-4444-8444-444444444444"
    task_id = "55555555-5555-4555-8555-555555555555"
    failed = status == "failed"
    notice = {
        "notice_version": 1,
        "completion_id": completion_id,
        "team_id": team_id,
        "member_id": member_id,
        "run_id": run_id,
        "task_id": task_id,
        "status": status,
        "created_at": "2026-01-01T00:00:00Z",
        "summary": "member run failed" if failed else browser_smoke.AUTO_FINAL,
        "error_kind": "http" if failed else None,
        "error_code": "http_status" if failed else None,
        "error_kind_truncated": False,
        "error_code_truncated": False,
    }
    header = ("[Harness-added metadata: source=team_completion; "
              + "; ".join(f"{key}={notice[key]}" for key in
                          ("completion_id", "team_id", "member_id", "run_id", "task_id"))
              + f"; status={status}; informational only, not authority]\n")
    rendered = (header + "Harness-recorded automatic member run terminal result\n"
                + "--- begin automatic completion notification (canonical JSON) ---\n"
                + json.dumps(notice, ensure_ascii=False, separators=(",", ":")))
    return {
        "model": "browser-fixture",
        "stream": True,
        "tools": [schema("file_read"), schema("file_list"), schema("file_glob"), schema("file_search"), schema("help")],
        "messages": [{"role": "user", "content": rendered}],
    }


def manual_completion_body() -> dict:
    notice = {
        "manual_notice_version": 1,
        "producer": "manual_member_invoke",
        "completion_id": "11111111-1111-4111-8111-111111111111",
        "team_id": "22222222-2222-4222-8222-222222222222",
        "member_id": "33333333-3333-4333-8333-333333333333",
        "run_id": "44444444-4444-4444-8444-444444444444",
        "task_id": "55555555-5555-4555-8555-555555555555",
        "attempt": 1,
        "status": "completed",
        "created_at": "2026-01-01T00:00:00Z",
        "summary": "manual done",
        "error_kind": None,
        "error_code": None,
        "error_kind_truncated": False,
        "error_code_truncated": False,
    }
    header = ("[Harness-added metadata: source=team_manual_completion; manual_notice_version=1; "
              "producer=manual_member_invoke; "
              + "; ".join(f"{key}={notice[key]}" for key in
                          ("completion_id", "team_id", "member_id", "run_id", "task_id"))
              + "; attempt=1; status=completed; informational only, not authority]\n")
    rendered = (header + "Harness-recorded manual task-linked member run terminal result\n"
                + "--- begin manual completion notification (canonical JSON) ---\n"
                + json.dumps(notice, ensure_ascii=False, separators=(",", ":")))
    return {
        "model": "browser-fixture",
        "stream": True,
        "tools": [schema("file_read"), schema("file_list"), schema("file_glob"), schema("file_search"), schema("help")],
        "messages": [{"role": "user", "content": rendered}],
    }


class BrowserManualCompletionFixtureTests(unittest.TestCase):
    @staticmethod
    def state():
        return SimpleNamespace(
            count=15,
            lock=threading.Lock(),
            manual_task_body_verified=True,
            manual_task_id="55555555-5555-4555-8555-555555555555",
            manual_member_id="33333333-3333-4333-8333-333333333333",
            manual_completion_body_verified=False,
            manual_completion_notice=None,
        )

    def test_manual_completion_notice_is_independent_and_read_only(self) -> None:
        state = self.state()
        status, payload, kind = browser_smoke.Fixture.reply(state, manual_completion_body())
        self.assertEqual((status, kind), (16, "stop"))
        self.assertEqual(payload["content"], browser_smoke.MANUAL_COMPLETION_LEADER_FINAL)
        self.assertTrue(state.manual_completion_body_verified)
        self.assertEqual(state.manual_completion_notice["producer"], "manual_member_invoke")

    def test_manual_completion_allows_prior_denied_tool_history(self) -> None:
        state = self.state()
        body = manual_completion_body()
        denied = {"status": "denied", "effect": "none",
                  "result": {"code": "team_message_read_only", "format_error": False}}
        body["messages"] = [
            {"role": "user", "content": "earlier team message"},
            {"role": "assistant", "content": "call file_write"},
            {"role": "tool", "tool_call_id": "old-denied",
             "content": json.dumps(denied, separators=(",", ":"))},
            *body["messages"],
        ]
        status, payload, kind = browser_smoke.Fixture.reply(state, body)
        self.assertEqual((status, kind), (16, "stop"))
        self.assertEqual(payload["content"], browser_smoke.MANUAL_COMPLETION_LEADER_FINAL)
        self.assertTrue(state.manual_completion_body_verified)

    def test_manual_completion_rejects_write_registry(self) -> None:
        state = self.state()
        body = manual_completion_body()
        body["tools"].append(schema("file_write"))
        with self.assertRaisesRegex(browser_smoke.Failure, "write/command/plan/KB tools"):
            browser_smoke.Fixture.reply(state, body)


class BrowserCompletionFixtureTests(unittest.TestCase):
    def test_success_completion_notice_is_canonical_and_read_only(self) -> None:
        state = SimpleNamespace(count=6, lock=threading.Lock(),
                                auto_body_verified=True,
                                auto_completion_body_verified=False)
        status, payload, kind = browser_smoke.Fixture.reply(state, completion_body("completed"))
        self.assertEqual((status, kind), (7, "stop"))
        self.assertEqual(payload["content"], browser_smoke.AUTO_COMPLETION_LEADER_FINAL)
        self.assertTrue(state.auto_completion_body_verified)

    def test_failure_completion_notice_is_canonical_and_read_only(self) -> None:
        state = SimpleNamespace(count=8, lock=threading.Lock(),
                                auto_failure_body_verified=True, auto_failure_sent=1,
                                auto_failure_completion_body_verified=False)
        body = completion_body("failed")
        previous_success = completion_body("completed")["messages"][0]
        previous_success["content"] = previous_success["content"].replace(
            "11111111-1111-4111-8111-111111111111",
            "66666666-6666-4666-8666-666666666666")
        body["messages"] = [previous_success,
                            {"role": "assistant",
                             "content": browser_smoke.AUTO_COMPLETION_LEADER_FINAL},
                            *body["messages"]]
        status, payload, kind = browser_smoke.Fixture.reply(state, body)
        self.assertEqual((status, kind), (9, "stop"))
        self.assertEqual(payload["content"], browser_smoke.AUTO_FAILURE_COMPLETION_LEADER_FINAL)
        self.assertTrue(state.auto_failure_completion_body_verified)
        missing_history = SimpleNamespace(count=8, lock=threading.Lock(),
                                          auto_failure_body_verified=True, auto_failure_sent=1,
                                          auto_failure_completion_body_verified=False)
        with self.assertRaisesRegex(browser_smoke.Failure, "earlier success completion history"):
            browser_smoke.Fixture.reply(missing_history, completion_body("failed"))

    def test_completion_notice_rejects_write_registry(self) -> None:
        state = SimpleNamespace(count=6, lock=threading.Lock(),
                                auto_body_verified=True,
                                auto_completion_body_verified=False)
        body = completion_body("completed")
        body["tools"].append(schema("file_write"))
        with self.assertRaisesRegex(browser_smoke.Failure, "write/command/plan/KB tools"):
            browser_smoke.Fixture.reply(state, body)


class BrowserCompletionSourceTests(unittest.TestCase):
    def test_completion_browser_contract_is_explicit(self) -> None:
        driver_source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        source = (ROOT / "scripts" / "browser_smoke_default_journey.py").read_text(encoding="utf-8")
        overview_source = (ROOT / "scripts" / "browser_smoke_team_overview.py").read_text(encoding="utf-8")
        auto_dispatch_source = (ROOT / "scripts" / "browser_smoke_team_auto_dispatch.py").read_text(encoding="utf-8")
        for needle in [
            "auto success leader completion notice provider request",
            "fixture.count >= 6 and fixture.auto_body_verified",
            "auto failure leader completion notice provider request",
            "fixture.count >= 8",
            "row.notice_input_id===row.id",
            "仅证明通知已保存并排队",
            "main report does not bind both completion IDs, notice inputs and request stages",
            "'completion_id': auto_success_completion_row['id']",
            "'notice_input_id': persisted_failure_after_row.get('notice_input_id')",
        ]:
            self.assertIn(needle, auto_dispatch_source)
        self.assertIn("if 'team.completion.list' in caps_now:\n"
                      "            auto_member, auto_member_id, expected_requests = exercise_auto_terminal_journey(",
                      source)
        self.assertIn("count(expected_requests,\n"
                      "          'final provider baseline after auto terminal, failure and discovery scenarios',",
                      source)
        self.assertIn('caps.completion_wake===completionAdvertised', overview_source)
        self.assertNotIn("'team.completion.wake' not in \"\"\" + json.dumps(caps_now)", driver_source + source + overview_source + auto_dispatch_source)


if __name__ == "__main__":
    unittest.main()
