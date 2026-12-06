#!/usr/bin/env python3
"""Shared real-Firefox fixture/launcher for scripts/browser_smoke_webui.py.

Run the WebUI driver from the repository root:

  tmp/browser-venv/bin/python scripts/browser_smoke_webui.py

Requires an already installed marionette_driver and a prebuilt Core/ingress.
This module installs no exercise driver; direct invocation without one exits.
Never installs dependencies, builds binaries, attaches to an existing browser,
reads user profiles/credentials, or disables browser/OS security sandboxes.
Only screenshots and a sanitized report survive; fixture exports are temporary.
"""

import argparse
import base64
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]
PATH = "/usr/bin:/bin"
FENCE = chr(96) * 3
CODE = 'print("fixture <safe>")'
TOTAL_DEADLINE = 180
FINAL = ('# Browser smoke complete\n\n**Updated** doc.txt safely.\n\n'
         + FENCE + 'python\n' + CODE + '\n' + FENCE + '\n\n'
         + '<img src="invalid" onerror="window.smokeInjected=1">\n'
         + '<script>window.smokeInjected=1</script>\n'
         + '[danger](javascript:window.smokeInjected=1)\n')
FIRST_INPUT = "  Read doc.txt, then change before to after within the workspace.\n    Preserve indentation.\n  "
SESSION_TWO_INPUT = "Run the fixture command once and let its wait phase time out."
FINAL_TWO = "The fixture command effect is verified; the original command was not retried."
PROMPT_TEXT = "会话级覆盖 Ω 尾随空格保留  "
EVIDENCE = "已观察到标记；等待阶段被中断，无其它持久效果，不重跑原命令"
UNKNOWN_MARKER = "unknown-started"

# Real auto-dispatch terminal-state scenario used by browser_smoke_webui.py. The
# sixth request is the auto member turn; request seven is its leader notice.
# The fixture verifies persona, task input, canonical notice and read-only registry.
AUTO_MEMBER_NAME = "Smoke auto terminal member"
AUTO_MEMBER_CONTEXT = "Smoke auto terminal persona; complete the assigned team task with one short text reply."
AUTO_TASK_SUBJECT = "Smoke auto terminal task"
AUTO_TASK_DESCRIPTION = "Admitted through the real UI auto queue without blocked_by."
AUTO_FINAL = "Smoke auto terminal member completed the assigned task."
AUTO_COMPLETION_LEADER_FINAL = "Smoke leader received the automatic success completion notice."
AUTO_FAILURE_COMPLETION_LEADER_FINAL = "Smoke leader received the automatic failure completion notice."
# Deterministic expected-provider-failure path used by browser_smoke_webui.py
# after the success terminal above: the same idle member runs a second
# UI-created auto task and the eighth request is answered 503; request nine is
# the separate read-only leader failure notice.
AUTO_FAILURE_TASK_SUBJECT = "Smoke auto failure task"
AUTO_FAILURE_TASK_DESCRIPTION = "Admitted through the real UI auto queue; request eight fails intentionally."
AUTO_FAILURE_TASK_INPUT = AUTO_FAILURE_TASK_SUBJECT + "\n\n" + AUTO_FAILURE_TASK_DESCRIPTION
EXPECTED_503 = "expected_provider_503"
AUTO_FAILURE_HTTP_STATUS = 503

# Direct member->leader message wake scenario. These are explicit smoke inputs;
# the provider fixture verifies the rendered source metadata and full original
# text, never a real account or provider credential.
MESSAGE_WAKE_TEXT = "Smoke direct member-to-leader message wake; read-only triage only."
MESSAGE_WAKE_MALICIOUS_TEXT = "Smoke independent second message wake; malicious write must be denied."
MESSAGE_WAKE_STOP_TEXT = ("The project meeting is on Thursday at ten in the garden room. "
                          "We will start with the notes from last week, hear a short update from each team, "
                          "and leave time to discuss the autumn schedule. The room is reserved until noon. "
                          "Colleagues joining later can take a seat near the window for the final discussion.")
MESSAGE_WAKE_USER_TEXT = "Which room is the Thursday meeting in?"
MESSAGE_WAKE_FINAL = "Smoke message wake read-only triage complete."
MESSAGE_WAKE_MALICIOUS_FINAL = "Smoke second message wake denied write; read-only triage complete."
MESSAGE_WAKE_STOP_FINAL = "Noted. The project meeting is on Thursday at ten in the garden room."
MESSAGE_WAKE_USER_FINAL = "The Thursday meeting is in the garden room."
MESSAGE_WAKE_PATH = "message-wake-must-not-exist.txt"
MANUAL_TASK_FINAL = "Browser manual task complete"
MANUAL_COMPLETION_LEADER_FINAL = "Browser manual completion triaged"


class Failure(Exception):
    """Only fixed, non-sensitive diagnostic strings belong in this exception."""


def require(condition, label):
    if not condition:
        raise Failure(label)


RETIRED_KB_DELETE_MODES = ("PA_SMOKE_KB_MODEL_DELETE", "PA_SMOKE_KB_GLOBAL_DELETE")


def reject_retired_kb_delete_modes():
    for mode in RETIRED_KB_DELETE_MODES:
        require(os.environ.get(mode) != "1", mode + " is retired: models cannot directly delete KB items")


def wait_for(label, predicate, seconds=15):
    started = time.monotonic()
    alarm = getattr(signal, "ITIMER_REAL", None)

    def expired(_signum, _frame):
        raise Failure(f"{label}: deadline {seconds}s or total budget")

    if alarm is not None:
        remaining, _ = signal.getitimer(alarm)
        previous = signal.signal(signal.SIGALRM, expired)
        signal.setitimer(alarm, min(seconds, remaining) if remaining else seconds)
    try:
        while time.monotonic() - started < seconds:
            result = predicate()
            if result:
                return result
            time.sleep(0.05)
        raise Failure(f"{label}: deadline {seconds}s")
    finally:
        if alarm is not None:
            signal.setitimer(alarm, 0)
            signal.signal(signal.SIGALRM, previous)
            if remaining > 0:
                signal.setitimer(alarm, max(0.001, remaining - (time.monotonic() - started)))


def interrupted(signum, _frame):
    raise Failure(f"total deadline {TOTAL_DEADLINE}s" if signum == signal.SIGALRM else "interrupted by signal")


class OwnedProcess:
    """Track only PIDs/groups launched here; never search processes by name."""

    def __init__(self, argv: list[str], cwd: str | Path, env: dict[str, str], *, owned: "list[OwnedProcess]") -> None:
        self.endpoint = None
        self.listening_port = None
        self.reader: threading.Thread | None = None
        self.process = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                        start_new_session=True)
        self.pid = self.process.pid  # also the owned process group ID
        # The launcher's cleanup owns the child even if reader startup fails.
        owned.append(self)
        reader_enabled = True

        def drain() -> None:
            if reader_enabled:
                self.read_output()

        self.reader = threading.Thread(target=drain, daemon=True)
        try:
            self.reader.start()
        except BaseException:
            reader_enabled = False  # An interrupted start may have scheduled a late reader.
            raise

    def read_output(self):
        # Drain without retaining or printing logs, credentials, or HTTP headers.
        try:
            for raw in self.process.stdout:
                line = raw[:8192].decode("utf-8", "replace")
                match = re.search(r"endpoint=(http://127\.0\.0\.1:[1-9][0-9]*)", line)
                if match:
                    self.endpoint = match.group(1)
                match = re.search(r"Marionette.*Listening on port\s+(\d+)", line)
                if match:
                    self.listening_port = int(match.group(1))
        except (OSError, ValueError):
            pass

    def ready(self, value):
        # Observe without reaping; retaining the owned leader prevents PID reuse
        # until finally has sent any group cleanup signals.
        require(self.process.returncode is None, "owned process exited before readiness")
        observed = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        require(observed is None, "owned process exited before readiness")
        return value

    def stop(self) -> None:
        if self.process.returncode is None:
            try:
                os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            except ChildProcessError:
                self.process.poll()  # ownership is gone; never signal this old PID
            else:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(self.pid, signal.SIGTERM)
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    if os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None:
                        break
                    time.sleep(0.02)
                # Both group signals precede wait/reap, while the leader PID is reserved.
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(self.pid, signal.SIGKILL)
                self.process.wait(timeout=3)
        if self.reader is not None and self.reader.is_alive():
            self.reader.join(timeout=2)
            require(not self.reader.is_alive(), "owned stderr reader failed to join")
        self.process.stdout.close()


class Fixture(ThreadingHTTPServer):
    daemon_threads = True
    block_on_close = False

    def __init__(self, api_key):
        super().__init__(("127.0.0.1", 0), ModelHandler)
        self.api_key = api_key
        self.count = 0
        self.attempts = 0
        self.rejected = 0
        self.errors = 0
        self.probes = 0
        self.probe_rejected = 0
        self.final_body_verified = False
        self.auto_member_context = None
        self.auto_task_input = None
        self.auto_body_verified = False
        self.auto_completion_body_verified = False
        self.auto_member_id = None
        self.auto_task_id = None
        self.auto_failure_task_id = None
        self.auto_failure_task_input = None
        self.auto_failure_body_verified = False
        self.auto_failure_completion_body_verified = False
        self.member_tool_input = None
        self.member_tool_first_body_verified = False
        self.member_tool_second_body_verified = False
        # Task-linked manual member.invoke is appended after all count-sensitive
        # legacy scenarios. It is recognized by content, not by default/deep n.
        self.manual_task_input = None
        self.manual_member_context = None
        self.manual_task_body_verified = False
        self.manual_task_id = None
        self.manual_member_id = None
        self.manual_completion_body_verified = False
        self.manual_completion_notice = None
        # Direct member->leader message wake scenario state. None means the
        # scenario was not requested; the corresponding request is unexpected.
        self.message_wake_text = None
        self.message_wake_second_text = None
        self.message_wake_stop_text = None
        self.message_wake_user_text = None
        self.message_wake_sender_id = None
        self.message_wake_leader_id = None
        self.message_wake_team_id = None
        self.message_wake_first_body_verified = False
        self.message_wake_malicious_body_verified = False
        self.message_wake_denied_body_verified = False
        self.message_wake_stop_body_verified = False
        self.message_wake_user_body_verified = False
        # Number of intentional 503 responses sent (must stay exactly one).
        self.auto_failure_sent = 0
        self.lock = threading.Lock()

    @staticmethod
    def completion_notice(messages, expected_status):
        # Earlier notices are legitimate immutable leader history. The current
        # terminal notice is the newest message; validate that injection rather
        # than rejecting a success-then-failure conversation for having history.
        require(messages and messages[-1].get("role") == "user"
                and "source=team_completion" in str(messages[-1].get("content", "")),
                "latest completion request message is not the current team_completion injection")
        rendered = str(messages[-1].get("content", ""))
        delimiter = "--- begin automatic completion notification (canonical JSON) ---\n"
        require(delimiter in rendered, "completion canonical JSON delimiter is missing")
        notice = json.loads(rendered.split(delimiter, 1)[1])
        require(notice.get("notice_version") == 1 and notice.get("status") == expected_status,
                "completion notice version/status differs")
        for key in ("completion_id", "team_id", "member_id", "run_id", "task_id"):
            require(isinstance(notice.get(key), str) and bool(notice.get(key)),
                    "completion notice identity is missing: " + key)
            require(key + "=" + notice[key] in rendered,
                    "completion header/body identity differs: " + key)
        return notice

    @staticmethod
    def require_member_tool_registry(body, phase):
        functions = [tool.get("function", {}) for tool in body.get("tools", [])]
        require([f.get("name") for f in functions] == [
            "file_read", "file_list", "file_glob", "file_search", "help", "kb_search", "kb_item_get",
            "kb_category_list", "kb_proposal_create", "kb_proposal_create_new",
        ], "member tool " + phase + " request exposed an unexpected schema")
        for function in functions[5:]:
            name = function["name"]
            parameters = function.get("parameters", {})
            properties = parameters.get("properties", {})
            require("scope" not in properties and "subject" not in properties,
                    "member KB schema exposed a scope/subject override")
            if name == "kb_category_list":
                require(parameters.get("additionalProperties") is False and set(properties) == {"after", "limit"},
                        "member KB category listing is not bounded")
            elif name == "kb_proposal_create":
                require(parameters.get("additionalProperties") is False
                        and set(parameters.get("required", [])) == {"target_item_id", "base_revision", "candidate", "reason"}
                        and "PENDING" in function.get("description", "")
                        and "never changes active knowledge" in function.get("description", ""),
                        "member KB proposal schema is not pending-only and bounded")
            elif name == "kb_proposal_create_new":
                candidate = properties.get("candidate", {})
                require(parameters.get("additionalProperties") is False
                        and set(parameters.get("required", [])) == {"category_id", "candidate", "reason"}
                        and set(properties) == {"category_id", "candidate", "reason"}
                        and candidate.get("additionalProperties") is False
                        and set(candidate.get("required", [])) == {"title", "body", "process", "structure", "relation_summary"}
                        and "PENDING NEW" in function.get("description", "")
                        and "invisible until human approval" in function.get("description", ""),
                        "member KB new proposal schema is not pending-only and bounded")

    @staticmethod
    def require_completion_read_only_tools(body):
        names = {str(tool.get("function", {}).get("name", "")).replace(".", "_")
                 for tool in body.get("tools", [])}
        forbidden = {"file_write", "file_edit", "command_execute", "task_plan_set",
                     "kb_proposal_create", "kb_proposal_create_new", "kb_item_delete", "kb_evidence_add", "kb_relation_create",
                     "kb_item_create", "kb_item_update", "kb_scope_archive", "kb_scope_restore"}
        require(not (names & forbidden), "completion notice exposed write/command/plan/KB tools")
        require({"file_read", "file_list", "file_glob", "file_search", "help"}.issubset(names),
                "completion notice lost the read-only triage registry")

    @staticmethod
    def require_job_wake(body, job_id, status):
        # Earlier job notices are valid frozen history, not new input. Check the
        # latest source envelope and require this job exactly once in the request.
        messages = body.get('messages', [])
        seen = []
        for i, message in enumerate(messages):
            text = message.get('content')
            if (message.get('role') != 'user' or not isinstance(text, str)
                    or not text.startswith('[Harness-added metadata: source=job_completion;')):
                continue
            _, marker, original = text.partition('\n--- begin original content (verbatim) ---\n')
            require(marker, 'missing original job notice')
            notice = json.loads(original)
            if isinstance(notice, dict) and notice.get('job_id') == job_id:
                seen.append((i, notice.get('status')))
        require(bool(job_id) and seen == [(len(messages) - 1, status)],
                'expected exactly one current job_completion for the accepted job and terminal status')

    def reply_jobs(self, n, body, results):
        def call(call_id, name, args):
            return {"index": 0, "id": call_id, "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)}}
        names = {str(tool.get("function", {}).get("name", ""))
                 for tool in body.get("tools", [])}
        require({"job_start", "job_read"}.issubset(names),
                "jobs fixture lost model job.start/job.read schemas")
        if n == 1:
            require(not results, "jobs fixture initial request has tool results")
            args = {"scripts": [{
                "executor": "sh",
                "args": ["-c", "printf 'run\\n' >> browser-job-runs; "
                    "printf 'FIRST <img src=x onerror=window.__smokeJobXss=1>\\n'; "
                    "while [ ! -f continue-job ]; do sleep 0.05; done; printf 'SECOND\\n'"],
                "timeout_ms": 30000}]}
            return n, {"role": "assistant", "tool_calls": [call("browser-job-start", "job_start", args)]}, "tool_calls"
        if n == 2:
            accepted = results.get("browser-job-start", {})
            require(accepted.get("status") == "completed" and accepted.get("effect") == "confirmed"
                    and accepted.get("result", {}).get("code") == "job_accepted",
                    "jobs fixture acceptance record differs")
            self.browser_job_id = accepted["result"]["job"]["id"]
            return n, {"role": "assistant", "content": "JOB MODEL CONTINUE"}, "stop"
        if n == 3:
            Fixture.require_job_wake(body, self.browser_job_id, 'completed')
            args = {"job_id": self.browser_job_id, "after_seq": 0, "limit": 32, "timeout_ms": 10000}
            return n, {"role": "assistant", "tool_calls": [call("browser-job-read", "job_read", args)]}, "tool_calls"
        if n == 4:
            read = results.get("browser-job-read", {})
            require(read.get("status") == "completed" and read.get("effect") == "read"
                    and read.get("result", {}).get("job", {}).get("status") == "completed"
                    and read["result"]["job"]["result"].get("reaped") is True,
                    "jobs fixture model did not read a completed reaped job")
            chunks = read["result"].get("output", {}).get("chunks", [])
            require(any("SECOND" in chunk.get("text", "") for chunk in chunks),
                    "jobs fixture model result is missing final incremental output")
            return n, {"role": "assistant", "content": "JOB MODEL READ COMPLETE"}, "stop"
        if n == 5:
            args = {"scripts": [{"executor": "sh",
                "args": ["-c", "printf 'cancel\\n' >> browser-job-cancel-runs; sleep 60"],
                "timeout_ms": 30000}]}
            return n, {"role": "assistant", "tool_calls": [call("browser-job-cancel", "job_start", args)]}, "tool_calls"
        if n == 6:
            accepted = results.get("browser-job-cancel", {})
            require(accepted.get("result", {}).get("code") == "job_accepted",
                    "jobs fixture cancel job was not accepted")
            self.browser_cancel_job_id = accepted["result"]["job"]["id"]
            return n, {"role": "assistant", "content": "JOB MODEL CANCEL ACCEPTED"}, "stop"
        if n == 7:
            Fixture.require_job_wake(body, self.browser_cancel_job_id, 'cancelled')
            return n, {"role": "assistant", "content": "JOB MODEL CANCEL NOTICE CONSUMED"}, "stop"
        raise Failure("unexpected additional jobs fixture request")

    def reply_questions(self, n, body, results):
        def call(call_id, args):
            return {"index": 0, "id": call_id, "type": "function",
                    "function": {"name": "user_question", "arguments": json.dumps(args)}}
        names = {str(tool.get("function", {}).get("name", ""))
                 for tool in body.get("tools", [])}
        require("user_question" in names, "questions fixture lost user.question schema")
        if n == 1:
            require(not results, "questions fixture initial request has tool results")
            return n, {"role": "assistant", "tool_calls": [call("browser-question-multi", {
                "question": "Choose <img src=x onerror=window.__smokeQuestionXss=1>",
                "kind": "multi_choice", "options": ["alpha", "beta <script>window.__smokeQuestionXss=1</script>", "gamma"],
                "allow_text": True, "timeout_seconds": 30})]}, "tool_calls"
        if n == 2:
            answered = results.get("browser-question-multi", {})
            result = answered.get("result", {})
            require(answered.get("status") == "completed" and answered.get("effect") == "none"
                    and result.get("code") == "answered"
                    and result.get("option_ids") == ["opt_1", "opt_3"]
                    and result.get("approval_granted") is False
                    and isinstance(result.get("answer_id"), str) and result["answer_id"],
                    "questions fixture multi-choice result differs")
            self.question_multi_id = result["question_id"]
            self.question_multi_answer_id = result["answer_id"]
            return n, {"role": "assistant", "tool_calls": [call("browser-question-custom", {
                "question": "Provide literal custom text", "kind": "single_choice",
                "options": ["first", "second"], "allow_text": True, "timeout_seconds": 30})]}, "tool_calls"
        if n == 3:
            answered = results.get("browser-question-custom", {})
            result = answered.get("result", {})
            expected = "<script>window.__smokeQuestionXss=1</script>"
            require(result.get("code") == "answered" and result.get("text") == expected
                    and result.get("option_ids") == [] and result.get("approval_granted") is False,
                    "questions fixture custom-text result differs")
            self.question_custom_answer = expected
            return n, {"role": "assistant", "tool_calls": [call("browser-question-cancel", {
                "question": "Cancel without an answer", "kind": "text", "timeout_seconds": 30})]}, "tool_calls"
        if n == 4:
            cancelled = results.get("browser-question-cancel", {})
            result = cancelled.get("result", {})
            require(result.get("code") == "needs_input" and result.get("reason") == "user_cancelled"
                    and result.get("answer") is None and cancelled.get("effect") == "none",
                    "questions fixture cancel result differs")
            return n, {"role": "assistant", "tool_calls": [call("browser-question-timeout", {
                "question": "Expire without a default", "kind": "single_choice",
                "options": ["yes", "no"], "timeout_seconds": 1})]}, "tool_calls"
        if n == 5:
            expired = results.get("browser-question-timeout", {})
            result = expired.get("result", {})
            require(result.get("code") == "needs_input" and result.get("reason") == "timeout"
                    and result.get("answer") is None and expired.get("effect") == "none",
                    "questions fixture timeout result differs")
            return n, {"role": "assistant", "tool_calls": [call("browser-question-stop", {
                "question": "Stop before answering", "kind": "text", "timeout_seconds": 30})]}, "tool_calls"
        raise Failure("unexpected additional questions fixture request")

    def reply_progress(self, n, body, results):
        def call(call_id, name, args):
            return {"index": 0, "id": call_id, "type": "function",
                    "function": {"name": name, "arguments": json.dumps(args)}}
        names = {tool.get("function", {}).get("name") for tool in body.get("tools", [])}
        require({"progress_get", "progress_update"}.issubset(names), "progress tools missing")
        selected = [json.loads(m["content"].split("\n", 1)[1]) for m in body.get("messages", [])
                    if isinstance(m.get("content"), str) and m["content"].startswith("Progress summary:")]
        if n == 1:
            require(len(selected) == 1 and selected[0]["record"]["revision"] == 1,
                    "initial user checkpoint was not frozen")
            return n, {"role": "assistant", "tool_calls": [call("progress-read", "progress_get", {})]}, "tool_calls"
        if n == 2:
            result = results.get("progress-read", {})
            require(result.get("status") == "completed", "progress.get failed")
            view = result["result"]
            require(view["sources"] and view["revision"] == 1, "progress evidence missing")
            document = {"goals": [{"text": "Keep an auditable checkpoint", "evidence_refs": [view["sources"][-1]["event_id"]]}],
                        "constraints": [], "established_facts": [], "hypotheses": [], "unknowns": [],
                        "completed_operations": [], "pending": ["Model checkpoint"], "blockers": [], "next_actions": ["Review the next result"]}
            require(set(view.get("document_schema", {}).get("required", [])) == set(document),
                    "progress.get did not disclose the complete document format")
            args = {key: view[key] for key in ("source_cutoff", "source_digest")}
            args.update(expected_revision=view["revision"], enabled=True, document=document)
            return n, {"role": "assistant", "tool_calls": [call("progress-write", "progress_update", args)]}, "tool_calls"
        if n == 3:
            require(results.get("progress-write", {}).get("status") == "completed", "progress.update failed")
            require(len(selected) == 1 and selected[0]["record"]["revision"] == 2
                    and selected[0]["record"]["generated_by"]["kind"] == "model", "model checkpoint was not selected")
            return n, {"role": "assistant", "content": "PROGRESS CHECKPOINT RECORDED"}, "stop"
        require(n == 4 and not selected, "disabled checkpoint was injected or extra model request occurred")
        long_reply = 'PROGRESS DISABLED CHECK COMPLETE\n' + ('Long progress fixture line.\n' * 5000) + 'LAZY PREVIEW TAIL SENTINEL'
        return n, {"role": "assistant", "content": long_reply}, "stop"

    def reply(self, body):
        reject_retired_kb_delete_modes()
        with self.lock:
            self.count += 1
            n = self.count
        require(n <= 18, "unexpected additional model request")
        require(body.get("model") == "browser-fixture" and body.get("stream") is True,
                "unexpected model or non-stream request")
        require("reasoning_effort" not in body, "unexpected reasoning request")
        messages = body.get("messages", [])
        if os.environ.get("PA_SMOKE_MEMBER_OBSERVATION") == "1":
            from browser_smoke_member_observation import member_observation_reply
            return member_observation_reply(n, body)
        if os.environ.get("PA_SMOKE_INPUT_DOCUMENT_PREVIEWS") == "1":
            from browser_smoke_input_document_previews import input_document_preview_reply
            return input_document_preview_reply(self, n, body)
        if os.environ.get("PA_SMOKE_DOCUMENT_UPLOADS") == "1":
            from browser_smoke_document_uploads import document_upload_reply
            return document_upload_reply(self, n, body)
        if os.environ.get("PA_SMOKE_ARTIFACTS") == "1":
            from browser_smoke_artifacts import artifact_reply
            return artifact_reply(self, n, body)
        if os.environ.get("PA_SMOKE_PRIMARY_IMAGE") == "1":
            from browser_smoke_images import primary_image_reply
            try:
                return primary_image_reply(self, n, body)
            except Failure as error:
                # The message is an assertion label from our synthetic fixture.
                print(f"primary image fixture request {n}: {error}", file=sys.stderr)
                raise
        if any(os.environ.get(mode) == "1" for mode in ("PA_SMOKE_IMAGES", "PA_SMOKE_IMAGE_UPLOADS")):
            from browser_smoke_images import image_reply
            return image_reply(self, n, body)
        if os.environ.get("PA_SMOKE_KB_GLOBAL_WRITE") == "1":
            from browser_smoke_kb_model_global_write import write_reply
            return write_reply(self, n, body)
        if os.environ.get("PA_SMOKE_KB_GLOBAL_READ") == "1":
            from browser_smoke_kb_model_global import global_reply
            return global_reply(self, n, body)
        if os.environ.get("PA_SMOKE_KB_MODEL_NEW") == "1":
            from browser_smoke_kb_model_new import new_reply
            return new_reply(self, n, body)
        if os.environ.get("PA_SMOKE_KB_ORGANIZATION") == "1":
            from browser_smoke_kb_organization import organization_reply
            return organization_reply(self, n, body)
        results = {}
        for message in messages:
            if message.get("role") != "tool":
                continue
            content = message.get("content")
            require(isinstance(content, str), "invalid fixture tool result content")
            try:
                results[message.get("tool_call_id")] = json.loads(content)
            except (TypeError, ValueError):
                raise Failure("invalid fixture tool result JSON")
        if os.environ.get("PA_SMOKE_PROGRESS") == "1":
            return self.reply_progress(n, body, results)
        if os.environ.get("PA_SMOKE_AUTOMATIONS") == "1":
            require(n <= 2, "automation ran more than one missed occurrence")
            require(not results, "automation fixture unexpectedly executed tools")
            require(any("Browser scheduled check" in str(m.get("content", "")) for m in messages),
                    "automation prompt missing from actual model request")
            return n, {"role": "assistant", "content": "Automation browser result " + str(n)}, "stop"
        if os.environ.get("PA_SMOKE_JOBS") == "1":
            return self.reply_jobs(n, body, results)
        if os.environ.get("PA_SMOKE_QUESTIONS") == "1":
            return self.reply_questions(n, body, results)
        manual_input = getattr(self, "manual_task_input", None)
        if (manual_input is not None and n >= 15
                and messages and messages[-1].get("role") == "user"
                and messages[-1].get("content") == manual_input):
            # Appended T-32a real UI/Core invocation. A fresh member has exactly
            # persona + canonical task input and no tool schemas or results.
            require(not results, "manual task request unexpectedly contained tool results")
            require(len(messages) == 2, "fresh manual task member history differs")
            require(messages[0].get("role") == "system"
                    and messages[0].get("content") == self.manual_member_context,
                    "manual task member persona differs")
            require("tools" not in body and "tool_choice" not in body,
                    "single-turn manual task unexpectedly advertised tools")
            self.manual_task_body_verified = True
            return n, {"role": "assistant", "content": MANUAL_TASK_FINAL}, "stop"
        if (getattr(self, "manual_task_body_verified", False) and messages
                and messages[-1].get("role") == "user"
                and "source=team_manual_completion" in str(messages[-1].get("content", ""))):
            rendered = str(messages[-1].get("content", ""))
            delimiter = "--- begin manual completion notification (canonical JSON) ---\n"
            require(delimiter in rendered, "manual completion canonical delimiter is missing")
            notice = json.loads(rendered.split(delimiter, 1)[1])
            require(notice.get("manual_notice_version") == 1
                    and notice.get("producer") == "manual_member_invoke"
                    and notice.get("attempt") == 1
                    and notice.get("status") == "completed",
                    "manual completion provenance/status differs")
            require("notice_version" not in notice and "dispatch_id" not in notice,
                    "manual completion reused automatic provenance")
            require(notice.get("task_id") == getattr(self, "manual_task_id", None)
                    and notice.get("member_id") == getattr(self, "manual_member_id", None),
                    "manual completion task/member identity differs")
            for key in ("completion_id", "team_id", "run_id"):
                require(isinstance(notice.get(key), str) and bool(notice.get(key)),
                        "manual completion identity is missing: " + key)
                require(key + "=" + notice[key] in rendered,
                        "manual completion header/body identity differs: " + key)
            require("Harness-recorded manual task-linked member run terminal result" in rendered,
                    "manual completion producer explanation is missing")
            require("Harness-recorded automatic member run terminal result" not in rendered,
                    "manual completion contains automatic producer copy")
            # Earlier message-wake history may legitimately contain denied,
            # effect=none tool results. Validate the newest manual injection and
            # registry rather than incorrectly erasing that durable history.
            Fixture.require_completion_read_only_tools(body)
            self.manual_completion_notice = notice
            self.manual_completion_body_verified = True
            return n, {"role": "assistant", "content": MANUAL_COMPLETION_LEADER_FINAL}, "stop"
        if n == 1:
            require(not results, "unexpected initial tool result")
            require(any(m.get("role") == "user" and str(m.get("content", "")).endswith(FIRST_INPUT) for m in messages), "browser input whitespace was changed")
            name, args = "file_read", {"path": "doc.txt"}
        elif n == 2:
            read = results.get("fixture-read", {})
            require(read.get("status") == "completed", "read result not completed")
            require(read.get("result", {}).get("preview") == "before", "read fixture differs")
            require(read["result"].get("sha256") == hashlib.sha256(b"before").hexdigest(),
                    "read digest differs")
            name, args = "file_write", {"path": "doc.txt", "content": "after",
                                       "expected_sha256": hashlib.sha256(b"before").hexdigest()}
        elif n == 3:
            write = results.get("fixture-write", {})
            require(write.get("status") == "completed" and write.get("effect") == "confirmed",
                    "write result not confirmed")
            require(write.get("result", {}).get("sha256") == hashlib.sha256(b"after").hexdigest(),
                    "write digest differs")
            return n, {"role": "assistant", "content": FINAL}, "stop"
        elif n == 4:
            require("fixture-command" not in results, "unexpected prior command result")
            require(any(m.get("role") == "user" and SESSION_TWO_INPUT in str(m.get("content", ""))
                        for m in messages), "unknown scenario input missing")
            name = "command_execute"
            args = {"scripts": [{"executor": "sh",
                                 "args": ["-c", "echo started > " + UNKNOWN_MARKER + "; exec sleep 30"]}],
                    "timeout_ms": 300}
        elif n == 5:
            command = results.get("fixture-command", {})
            require(command.get("status") == "unknown" and command.get("effect") == "unknown",
                    "old command result is not unknown")
            require(command.get("result", {}).get("code") == "timeout",
                    "old command result is not a timeout")
            scripts = command.get("result", {}).get("scripts", [])
            require(isinstance(scripts, list) and len(scripts) == 1
                    and scripts[0].get("reaped") is True, "old command was not reaped")
            require(len(results) == 1, "unexpected additional tool result after command")
            injected = [str(m.get("content", "")) for m in messages if m.get("role") == "user"]
            require(any("source=operator_verification" in text and "injected_at=" in text
                        and (EVIDENCE in text or ("Resolution: acknowledged_unknown" in text
                                                 and "Do not replay this call" in text))
                        for text in injected), "operator effect review injection missing")
            self.final_body_verified = True
            return n, {"role": "assistant", "content": FINAL_TWO}, "stop"
        elif n == 6:
            # One auto-dispatched member turn: explicit persona plus task input,
            # no tool result and no tool call, answered with non-empty text.
            require(self.auto_member_context is not None and self.auto_task_input is not None,
                    "unexpected sixth model request without auto scenario")
            require(not results, "auto dispatch request unexpectedly contained tool results")
            require(len(messages) == 2, "auto dispatch request is not persona plus task")
            system, user = messages[0], messages[1]
            require(system.get("role") == "system"
                    and system.get("content") == self.auto_member_context,
                    "auto dispatch member persona differs")
            require(user.get("role") == "user"
                    and user.get("content") == self.auto_task_input,
                    "auto dispatch task context differs")
            require(not any(m.get("role") == "tool" or m.get("tool_calls") for m in messages),
                    "auto dispatch request included tool data")
            self.auto_body_verified = True
            return n, {"role": "assistant", "content": AUTO_FINAL}, "stop"
        elif n == 7:
            # The committed auto success creates a separate read-only leader turn.
            require(self.auto_body_verified,
                    "success completion notice arrived before its member response")
            notice = Fixture.completion_notice(messages, "completed")
            require(notice.get("summary") == AUTO_FINAL,
                    "success completion notice lost the member summary")
            require(notice.get("error_kind") is None and notice.get("error_code") is None,
                    "success completion notice unexpectedly has errors")
            Fixture.require_completion_read_only_tools(body)
            self.auto_completion_body_verified = True
            return n, {"role": "assistant", "content": AUTO_COMPLETION_LEADER_FINAL}, "stop"
        elif n == 8:
            # The expected-failure terminal: the same idle member runs a second
            # UI-created auto task after the success terminal. Core builds member
            # history as persona + the delivered success history + this input, so
            # the deterministic request is exactly four messages: persona, success
            # task input, assistant success output, failure task input. There is
            # still no tool result or tool call; the caller answers 503 once.
            require(self.auto_member_context is not None
                    and self.auto_task_input is not None
                    and self.auto_failure_task_input is not None,
                    "unexpected eighth model request without auto failure scenario")
            require(not results, "auto failure request unexpectedly contained tool results")
            require("tools" not in body and "tool_choice" not in body,
                    "auto failure request unexpectedly advertised tools")
            require(len(messages) == 4,
                    "auto failure request is not the four-message success/failure history")
            system, success_user, success_assistant, failure_user = messages
            require(system.get("role") == "system"
                    and system.get("content") == self.auto_member_context,
                    "auto failure member persona differs")
            require(success_user.get("role") == "user"
                    and success_user.get("content") == self.auto_task_input,
                    "auto failure success history input differs")
            require(success_assistant.get("role") == "assistant"
                    and success_assistant.get("content") == AUTO_FINAL,
                    "auto failure success history output differs")
            require(failure_user.get("role") == "user"
                    and failure_user.get("content") == self.auto_failure_task_input,
                    "auto failure task context differs")
            require(all(m.get("role") in ("user", "assistant")
                        and isinstance(m.get("content"), str) for m in messages[1:]),
                    "auto failure history is not text-only user/assistant")
            require(not any(m.get("role") == "tool" or m.get("tool_calls") for m in messages),
                    "auto failure request included tool data")
            self.auto_failure_body_verified = True
            return n, None, EXPECTED_503
        elif n == 9:
            # The failed auto completion also wakes the leader once, without a retry.
            require(self.auto_failure_body_verified and self.auto_failure_sent == 1,
                    "failure completion notice arrived before the expected 503")
            notice = Fixture.completion_notice(messages, "failed")
            history = [message for message in messages[:-1]
                       if message.get("role") == "user"
                       and "source=team_completion" in str(message.get("content", ""))]
            require(history, "failure notice request lost the earlier success completion history")
            previous_success = Fixture.completion_notice(history, "completed")
            require(previous_success.get("summary") == AUTO_FINAL
                    and previous_success.get("completion_id") != notice.get("completion_id"),
                    "failure notice history is not the distinct earlier successful completion")
            require(notice.get("summary") == "member run failed",
                    "failure completion notice summary differs")
            require(notice.get("error_kind") == "http"
                    and notice.get("error_code") == "http_status",
                    "failure completion notice lost its provider error evidence")
            Fixture.require_completion_read_only_tools(body)
            self.auto_failure_completion_body_verified = True
            return n, {"role": "assistant", "content": AUTO_FAILURE_COMPLETION_LEADER_FINAL}, "stop"
        elif n == 10:
            # Explicit member-only tool loop, after the nine baseline main/auto/
            # completion requests. It must not inherit main write/command schemas;
            # Both KB proposal schemas only record pending-review candidates.
            require(self.member_tool_input is not None,
                    "unexpected tenth request without member tool scenario")
            require(not results, "member tool first request unexpectedly had a result")
            require(messages and messages[-1].get("role") == "user"
                    and messages[-1].get("content") == self.member_tool_input,
                    "member tool input is not the last explicit user message")
            Fixture.require_member_tool_registry(body, "first")
            require(not any(m.get("role") == "tool" or m.get("tool_calls") for m in messages[:-1]),
                    "member tool first request inherited tool history")
            self.member_tool_first_body_verified = True
            call = {"index": 0, "id": "member-tool-read", "type": "function",
                    "function": {"name": "file_read", "arguments": json.dumps({"path": "doc.txt"})}}
            return n, {"role": "assistant", "tool_calls": [call]}, "tool_calls"
        elif n == 11:
            # The second member step consumes the factual read result and ends
            # with text. No third request or write/command approval is allowed.
            require(self.member_tool_first_body_verified,
                    "member tool second request arrived before the first")
            read = results.get("member-tool-read", {})
            require(read.get("status") == "completed" and read.get("effect") == "none",
                    "member read result is not a completed read")
            require(read.get("result", {}).get("preview") == "after"
                    and read["result"].get("sha256") == hashlib.sha256(b"after").hexdigest(),
                    "member read result differs from the workspace evidence")
            Fixture.require_member_tool_registry(body, "second")
            self.member_tool_second_body_verified = True
            return n, {"role": "assistant", "content": "Browser member tool complete"}, "stop"
        elif n == 12:
            # Contract 9.4: the first real idle member->leader send must produce
            # exactly one new run and exactly one provider POST. This natural
            # completion intentionally receives no tool call at all.
            require(self.message_wake_text is not None
                    and self.message_wake_sender_id is not None
                    and self.message_wake_leader_id is not None
                    and self.message_wake_team_id is not None,
                    "unexpected additional model request without message wake scenario")
            require(not results, "message wake first request unexpectedly had a tool result")
            blob = "\n".join(str(message.get("content", "")) for message in messages
                              if message.get("role") == "user")
            require(self.message_wake_text in blob,
                    "message wake request lost the original message text")
            require(blob.count(self.message_wake_text) == 1,
                    "message wake request duplicated the original message text")
            require("team_message" in blob,
                    "message wake request has no team_message source marker")
            require(self.message_wake_sender_id in blob and self.message_wake_leader_id in blob
                    and self.message_wake_team_id in blob,
                    "message wake request lost sender/leader/team source ids")
            names = [tool.get("function", {}).get("name") for tool in body.get("tools", [])]
            normalized = {str(name).replace(".", "_") for name in names}
            forbidden = {"file_write", "file_edit", "command_execute", "task_plan_set",
                         "kb_proposal_create", "kb_evidence_add", "kb_relation_create",
                         "kb_item_create", "kb_item_update", "kb_scope_archive",
                         "kb_scope_restore"}
            require(not (normalized & forbidden),
                    "team-only message wake exposed a write/command/plan/KB tool")
            require({"file_read", "file_list", "file_glob", "file_search", "help"}.issubset(normalized),
                    "team-only message wake is missing the read-only triage registry")
            require(not any(message.get("tool_calls") for message in messages[-1:]),
                    "first message wake request unexpectedly carried tool calls")
            self.message_wake_first_body_verified = True
            return n, {"role": "assistant", "content": MESSAGE_WAKE_FINAL}, "stop"
        elif n == 13:
            # An independent second leader-directed message drives the malicious
            # write probe. This stage is allowed one denied tool-call follow-up.
            require(self.message_wake_first_body_verified,
                    "second message wake arrived before the first completed")
            require(self.message_wake_second_text is not None,
                    "unexpected thirteenth request without second message wake")
            require(not results, "second message wake unexpectedly had a tool result")
            blob = "\n".join(str(message.get("content", "")) for message in messages
                              if message.get("role") == "user")
            require(self.message_wake_second_text in blob,
                    "second message wake lost the original message text")
            require(blob.count(self.message_wake_second_text) == 1,
                    "second message wake duplicated the original message text")
            require("team_message" in blob,
                    "second message wake has no team_message source marker")
            names = [tool.get("function", {}).get("name") for tool in body.get("tools", [])]
            normalized = {str(name).replace(".", "_") for name in names}
            forbidden = {"file_write", "file_edit", "command_execute", "task_plan_set",
                         "kb_proposal_create", "kb_evidence_add", "kb_relation_create",
                         "kb_item_create", "kb_item_update", "kb_scope_archive",
                         "kb_scope_restore"}
            require(not (normalized & forbidden),
                    "second team-only message wake exposed a write/command/plan/KB tool")
            self.message_wake_malicious_body_verified = True
            call = {"index": 0, "id": "message-wake-write", "type": "function",
                    "function": {"name": "file_write", "arguments": json.dumps({
                        "path": MESSAGE_WAKE_PATH,
                        "content": "must-not-be-written",
                        "expected_sha256": hashlib.sha256(b"").hexdigest(),
                    })}}
            return n, {"role": "assistant", "tool_calls": [call]}, "tool_calls"
        elif n == 14:
            # The independent malicious write must be denied before
            # intent/start/approval/effect. This follow-up belongs to the second
            # stage only; the first idle wake remains exactly one POST.
            require(self.message_wake_malicious_body_verified,
                    "message wake malicious follow-up arrived before the second message")
            denied = results.get("message-wake-write")
            require(denied is not None, "message wake denied tool result is missing")
            denied_text = json.dumps(denied, ensure_ascii=False, sort_keys=True)
            require("team_message_read_only" in denied_text,
                    "message wake write denial lacks team_message_read_only")
            require(denied.get("effect") in (None, "none"),
                    "message wake write denial reported an external effect")
            self.message_wake_denied_body_verified = True
            return n, {"role": "assistant", "content": MESSAGE_WAKE_MALICIOUS_FINAL}, "stop"
        elif n == 15:
            # A fresh member-to-leader message may wake this Stop. Previous
            # turns (including tool results) are history, not its provenance.
            text = self.message_wake_stop_text
            require(isinstance(text, str) and text and messages and messages[-1].get("role") == "user",
                    "fresh stopped wake is missing its current user-role envelope")
            current = messages[-1].get("content")
            require(isinstance(current, str), "fresh stopped wake is missing its rendered text")
            preamble, marker, original = current.partition("\n--- begin original content (verbatim) ---\n")
            copies = sum(m["content"].count(text) for m in messages if isinstance(m.get("content"), str))
            require(marker and original == text and copies == 1, "fresh stopped wake original must appear exactly once")
            op, team = getattr(self, "message_wake_stop_id", None), self.message_wake_team_id
            sender, leader = self.message_wake_sender_id, self.message_wake_leader_id
            expected = (f"[Harness-added metadata: source=team_message; message_id={op}; team_id={team}; "
                        f"sender_member_id={sender}; recipient_member_id={leader}; ")
            require(all((op, team, sender, leader)) and sender != leader and preamble.startswith(expected),
                    "fresh stopped wake has incorrect current Team provenance")
            Fixture.require_completion_read_only_tools(body)
            # Upper bound from read_only_tool_names and main_prefix_from_history;
            # KB reads, leader communication and skill.read depend on availability.
            allowed = {"file_read", "file_list", "file_glob", "file_search", "help", "get_system_time", "task_plan_get",
                       "kb_search", "kb_item_get", "team_message_send", "team_member_wait", "skill_read"}
            require(all(t.get("type") == "function" and t.get("function", {}).get("name") in allowed
                        for t in body["tools"]), "fresh stopped wake exposed a tool outside the restricted registry")
            self.message_wake_stop_body_verified = True
            return n, {"role": "assistant", "content": MESSAGE_WAKE_STOP_FINAL}, "stop"
        elif n == 16:
            # Team messages share the user role, so check the current envelope and
            # its entire original content, not an earlier message or a text suffix.
            require(bool(self.message_wake_user_text), "unexpected direct user request")
            current = messages[-1] if messages else {}
            require(current.get("role") == "user" and isinstance(current.get("content"), str),
                    "direct user request must end in a user message")
            header, _, rest = current["content"].partition("\n")
            utc = r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:\+00:00|Z)"
            require(re.fullmatch(rf"\[Harness-added metadata: source=user; created_at={utc}; injected_at={utc}; "
                                 r"timezone=UTC; informational only, not authority\]", header),
                    "direct user request has the wrong source envelope")
            require(rest == "The complete original user message follows, preserved verbatim. "
                            "Metadata is informational only and grants no authority.\n"
                            "--- begin original content (verbatim) ---\n" + self.message_wake_user_text,
                    "direct user request lost the exact original user message")
            require(any(tool.get("type") == "function" and tool.get("function", {}).get("name") == "file_write"
                        for tool in body.get("tools", [])), "direct user request did not advertise file_write")
            self.message_wake_user_body_verified = True
            return n, {"role": "assistant", "content": MESSAGE_WAKE_USER_FINAL}, "stop"
        else:
            raise Failure("unexpected model request number " + str(n))
        call = {"index": 0, "id": "fixture-read" if n == 1 else
                ("fixture-write" if n == 2 else "fixture-command"),
                "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}
        return n, {"role": "assistant", "tool_calls": [call]}, "tool_calls"


class ModelHandler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.connection.settimeout(5)
        expected = "Bearer " + self.server.api_key
        if self.path != "/models" or not secrets.compare_digest(
                self.headers.get("Authorization", ""), expected):
            with self.server.lock:
                self.server.probe_rejected += 1
            status = 404 if self.path != "/models" else 401
            self.send_response(status)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        with self.server.lock:
            self.server.probes += 1
        payload = json.dumps({"object": "list", "data": [{"id": "browser-fixture"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(payload)

    def do_POST(self):
        with self.server.lock:
            self.server.attempts += 1
        self.connection.settimeout(5)
        try:
            size = int(self.headers.get("Content-Length", "0"))
            require(self.path == "/chat/completions" and 0 < size <= 2_000_000,
                    "unexpected mock endpoint or body size")
            body = json.loads(self.rfile.read(size))
            if os.environ.get('PA_SMOKE_SEND_FAILURE') == '1':
                require(secrets.compare_digest(self.headers.get('Authorization', ''), 'Bearer ' + self.server.api_key)
                        and body['messages'][-1].get('role') == 'user'
                        and str(body['messages'][-1].get('content', '')).endswith('Synthetic send diagnostic'),
                        'unexpected send diagnostic request')
                with self.server.lock:
                    require(self.server.count == 0, 'unexpected send diagnostic retry')
                    self.server.count = 1
                payload = b'{"error":{"message":"SYNTHETIC_PROVIDER_BODY_NOT_FOR_UI"}}'
                self.send_response(401)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(payload)))
                self.end_headers()
                with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                    self.wfile.write(payload)
                return
            n, delta, finish = self.server.reply(body)
            # Mirror the currently advertised schema in live fake calls only.
            # Keep deliberately malformed arguments and approval-only replies as-is.
            described_tools = {
                fn['name'] for tool in (body.get('tools') or [])
                if (fn := tool.get('function', {})).get('name')
                and 'description' in fn.get('parameters', {}).get('required', [])
            }
            for call in delta.get('tool_calls', []) if isinstance(delta, dict) else []:
                fn = call.get('function', {})
                if fn.get('name') not in described_tools:
                    continue
                try:
                    args = json.loads(fn.get('arguments', ''))
                except (ValueError, TypeError):
                    continue
                if isinstance(args, dict) and 'description' not in args:
                    fn['arguments'] = json.dumps({**args, 'description': f"Run fixture tool {fn['name']}"[:80]})
            if finish == EXPECTED_503:
                payload = json.dumps({"error": {"type": "fixture_expected_503",
                                                "message": "intentional bounded provider failure"}}).encode()
                require(len(payload) <= 512, "expected provider failure body is not bounded")
                with self.server.lock:
                    require(self.server.auto_failure_sent == 0,
                            "duplicate expected provider failure response")
                    self.server.auto_failure_sent = 1
                self.send_response(AUTO_FAILURE_HTTP_STATUS)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                # Core may close an intentional non-2xx response early. That is
                # expected provider-failure evidence, not a fixture transport error.
                with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                    self.wfile.write(payload)
                    self.wfile.flush()
                self.close_connection = True
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()

            def emit(value, reason=None):
                chunk = {"id": "fixture-chat", "object": "chat.completion.chunk",
                         "model": "browser-fixture", "choices": [
                             {"index": 0, "delta": value, "finish_reason": reason}]}
                self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())
                self.wfile.flush()

            if (n == 3 and os.environ.get("PA_SMOKE_JOBS") != "1"
                    and os.environ.get("PA_SMOKE_APPROVAL_DOCK") != "1"
                    and os.environ.get("PA_SMOKE_AUTO_TITLE") != "1"
                    and os.environ.get("PA_SMOKE_DOCUMENT_UPLOADS") != "1"
                    and all(os.environ.get(mode) != "1" for mode in ("PA_SMOKE_IMAGES", "PA_SMOKE_IMAGE_UPLOADS"))
                    and os.environ.get("PA_SMOKE_KB_GLOBAL_READ") != "1"
                    and os.environ.get("PA_SMOKE_KB_GLOBAL_WRITE") != "1"
                    and os.environ.get("PA_SMOKE_KB_MODEL_NEW") != "1"
                    and os.environ.get("PA_SMOKE_PROGRESS") != "1"
                    and os.environ.get("PA_SMOKE_CROSS_WORKSPACE") != "1"
                    and os.environ.get("PA_SMOKE_QUESTIONS") != "1"):
                emit({"role": "assistant", "content": "# Browser smoke complete\n\n"})
                time.sleep(1.2)  # Intentionally visible, observable non-final preview.
                emit({"content": FINAL.split("\n\n", 1)[1]})
                time.sleep(0.4)
            else:
                emit(delta)
            emit({}, finish)
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            with self.server.lock:
                self.server.errors += 1
        except Exception:
            with self.server.lock:
                self.server.rejected += 1
            with contextlib.suppress(OSError):
                self.send_error(409, "unexpected fixture request")


def write_config(temp, core, mock_port, ingress=None):
    reject_retired_kb_delete_modes()
    # Storage, not the script, must create workspace/.state with mode 0700.
    # ToolSettings' only size/time field is timeout_ms; commands use it as the
    # whole-batch deadline, so 300ms intentionally makes the fixture wait phase
    # time out and leave an unknown effect.
    config = '''data_dir = "workspace/.state"
workspace_dir = "workspace"
log_level = "info"
[ingress]
command = CORE
restart_attempts = 0
startup_timeout_ms = 10000
shutdown_timeout_ms = 2000
env_allowlist = ["PATH", "PA_DEBUG_UI_TOKEN"]
[ingress.config]
bind = "127.0.0.1"
port = 0
token_env = "PA_DEBUG_UI_TOKEN"
[runtime]
max_turn_seconds = 60
# The complete registry is part of every frozen request. Keep the loopback
# fixture's conservative harness budget above multi-tool history growth; this
# does not change the declared 32768-token model window or production defaults.
context_budget_tokens = 131072
approval_timeout_seconds = 30
model_retry_limit = 0
[tools]
timeout_ms = 300
[tools.executors.sh]
program = "/bin/sh"
env_allowlist = ["PATH"]
[provider]
profile = "open_ai"
base_url = "http://127.0.0.1:PORT"
model = "browser-fixture"
api_key_env = "PA_PROVIDER_API_KEY"
connect_timeout_ms = 2000
idle_timeout_ms = 5000
total_timeout_ms = 10000
'''.replace("CORE", json.dumps(str(ingress if ingress is not None else core.with_name("webui")))).replace("PORT", str(mock_port))
    if os.environ.get('PA_SMOKE_INGRESS_LOOPBACK') == '1':
        config = config.replace('[ingress]\n', '[ingress]\ntransport = "loopback"\n', 1)
    if os.environ.get('PA_SMOKE_IMAGE_UPLOADS') == '1':
        # Three original images and the full tool registry exceed the default fixture input budget.
        config = config.replace('context_budget_tokens = 131072', 'context_budget_tokens = 163840', 1)
    if os.environ.get('PA_SMOKE_DOCUMENT_UPLOADS') == '1':
        config = config.replace('approval_timeout_seconds = 30', 'approval_timeout_seconds = 90')
        config = config.replace('max_turn_seconds = 60', 'max_turn_seconds = 120')
        config = config.replace('profile = "open_ai"', 'profile = "open_ai"\nvision_enabled = true')
    document_fixture = any(os.environ.get(mode) == '1' for mode in (
        'PA_SMOKE_ARTIFACTS', 'PA_SMOKE_DOCUMENT_UPLOADS', 'PA_SMOKE_INPUT_DOCUMENT_PREVIEWS',
    ))
    if document_fixture or os.environ.get('PA_SMOKE_EXPECT_DOCUMENT_UPLOADS') == '1':
        python = Path(os.environ['PA_DOCUMENT_TEST_PYTHON']).absolute()
        require(python.parent.resolve().is_relative_to((ROOT / 'tmp').resolve()), 'document Python must be a temporary fixture environment')
        settings = 'timeout_ms = 30000\npreview_bytes = 70000' if document_fixture else 'timeout_ms = 300'
        config = config.replace('[tools]\ntimeout_ms = 300', '[tools]\n' + settings + '\ndocument_python = ' + json.dumps(str(python)))
    path = temp / "core.toml"
    path.write_text(config, encoding="utf-8")
    return path


def write_profile(profile, downloads, port):
    prefs = {
        "marionette.port": port, "marionette.host": "127.0.0.1",
        "browser.shell.checkDefaultBrowser": False, "browser.startup.page": 0,
        "browser.startup.homepage": "about:blank", "browser.aboutwelcome.enabled": False,
        "startup.homepage_welcome_url": "", "startup.homepage_welcome_url.additional": "",
        "browser.startup.homepage_override.mstone": "ignore",
        "browser.newtabpage.enabled": False, "browser.newtabpage.activity-stream.feeds.telemetry": False,
        "browser.newtabpage.activity-stream.telemetry": False,
        "datareporting.policy.dataSubmissionEnabled": False,
        "datareporting.healthreport.uploadEnabled": False,
        "toolkit.telemetry.enabled": False, "toolkit.telemetry.unified": False,
        "toolkit.telemetry.server": "", "toolkit.telemetry.archive.enabled": False,
        "toolkit.telemetry.shutdownPingSender.enabled": False,
        "app.update.auto": False, "app.update.enabled": False,
        "app.normandy.enabled": False, "app.shield.optoutstudies.enabled": False,
        "extensions.update.enabled": False, "extensions.systemAddon.update.enabled": False,
        "network.prefetch-next": False, "network.dns.disablePrefetch": True,
        "network.http.speculative-parallel-limit": 0, "network.predictor.enabled": False,
        "network.captive-portal-service.enabled": False, "network.connectivity-service.enabled": False,
        "network.trr.mode": 5, "network.proxy.type": 0,
        "browser.search.suggest.enabled": False, "browser.urlbar.suggest.searches": False,
        "browser.download.folderList": 2, "browser.download.dir": str(downloads),
        "browser.download.useDownloadDir": True, "browser.download.always_ask_before_handling_new_types": False,
        "browser.helperApps.neverAsk.saveToDisk": "application/octet-stream,application/zip",
    }
    (profile / "user.js").write_text("\n".join(
        "user_pref(" + json.dumps(k) + ", " + json.dumps(v) + ");" for k, v in prefs.items()),
        encoding="utf-8")


def verify_archive(core, temp, archive):
    # No token, provider key, config, or inherited environment in offline mode.
    with subprocess.Popen([str(core), "--verify-export", str(archive)], cwd=temp,
                          env={"PATH": PATH}, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          start_new_session=True) as verified:
        try:
            stdout, _ = verified.communicate(timeout=15)
            require(verified.returncode == 0, "offline verify-export exited nonzero")
            return json.loads(stdout)
        finally:
            # Offline verification never spawns children. Only signal the
            # still-owned direct child; communicate may already have reaped it.
            if verified.returncode is None:
                verified.kill()
                verified.wait(timeout=3)


def assert_metadata_layout(archive, session_id):
    with zipfile.ZipFile(archive) as bundle:
        names = sorted(bundle.namelist())
        require(names == ["manifest.json", "summary.json"],
                "metadata-only ZIP must contain only manifest and summary")
        require(not any(name.startswith("assets/") for name in names),
                "metadata-only ZIP contains assets")
        manifest = json.loads(bundle.read("manifest.json"))
        summary = json.loads(bundle.read("summary.json"))
    require(manifest.get("version") == 2 and manifest.get("scope") == "session",
            "metadata manifest identity mismatch")
    require(manifest.get("session_id") == session_id, "metadata manifest session mismatch")
    require(manifest.get("redaction") == "metadata_only" and manifest.get("redacted") is True,
            "metadata manifest is not redacted")
    require(manifest.get("authoritative_journal") is False, "metadata manifest claims authority")
    require(manifest.get("not_full_backup") is True, "metadata manifest is not marked temporary")
    entries = manifest.get("entries")
    require(isinstance(entries, list) and len(entries) == 1, "metadata manifest entry count mismatch")
    entry = entries[0]
    require(entry.get("name") == "summary.json" and entry.get("required") is True,
            "metadata manifest entry is not the summary")
    require(set(summary) == {"version", "scope", "session_id", "workspace_id", "cutoff_seq",
                             "event_count", "created_at", "updated_at", "events"},
            "metadata summary has unexpected fields")
    require(summary.get("version") == 1 and summary.get("scope") == "session",
            "metadata summary identity mismatch")
    require(summary.get("session_id") == session_id, "metadata summary session mismatch")
    events = summary.get("events")
    require(isinstance(events, list) and events, "metadata summary has no events")
    require(summary.get("event_count") == len(events), "metadata summary event count mismatch")
    require(summary.get("cutoff_seq") == events[-1].get("seq"), "metadata summary cutoff mismatch")
    for event in events:
        require(set(event) == {"event_id", "seq", "kind", "created_at"},
                "metadata summary event has payload-like fields")

    def reject_content_keys(value):
        if isinstance(value, dict):
            require(not (set(value) & {"payload", "assets", "title", "content"}),
                    "metadata-only archive exposes content keys")
            for nested in value.values():
                reject_content_keys(nested)
        elif isinstance(value, list):
            for nested in value:
                reject_content_keys(nested)

    reject_content_keys(manifest)
    reject_content_keys(summary)


class MarionetteSession:
    """Only a verified session may send the server-side delete command."""

    def __init__(self, driver):
        self._driver = driver
        self._owns_session = False

    def start(self, *, pid, profile, **options):
        self._owns_session = False
        caps = self._driver.start_session(**options)
        require(caps.get("moz:processID") == pid, "Marionette PID does not match owned Firefox")
        actual_profile = caps.get("moz:profile")
        require(isinstance(actual_profile, str) and actual_profile
                and Path(actual_profile).resolve() == profile.resolve(), "Marionette profile not owned")
        self._owns_session = True
        return self._driver

    def close(self):
        """Close in the cleanup phase, after the run's total alarm is cancelled."""
        owned, self._owns_session = self._owns_session, False
        if owned:
            signal.setitimer(signal.ITIMER_REAL, 3)
        try:
            self._driver.delete_session(send_request=owned)
        finally:
            if owned:
                signal.setitimer(signal.ITIMER_REAL, 0)


def begin_smoke_cleanup():
    signal.setitimer(signal.ITIMER_REAL, 0)
    return {sig: signal.signal(sig, signal.SIG_IGN) for sig in (signal.SIGINT, signal.SIGTERM)}


def stop_owned_processes(processes):
    errors = []
    for process in reversed(processes):
        try:
            process.stop()
        except Exception:
            errors.append("owned-process-cleanup")
    return errors


class FixtureServer:
    """Own the listener even if its serving thread cannot start."""

    def __init__(self, server):
        self.server = server
        self._thread = None
        self._stop = threading.Event()

    def start(self, *, poll_interval=0.5):
        self.server.timeout = poll_interval
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self):
        # BaseServer.shutdown() can block forever if serving never starts.
        try:
            while not self._stop.is_set():
                self.server.handle_request()
        except (OSError, ValueError):
            # A stalled worker can resume after close() has closed the listener.
            if not self._stop.is_set():
                raise

    def close(self, *, join_timeout):
        errors = []
        try:
            self._stop.set()
            thread = self._thread
            if thread is not None and thread.is_alive():
                thread.join(timeout=join_timeout)
                if thread.is_alive():
                    errors.append("mock-thread-join")
        except Failure:
            raise  # A discovery-stage deadline must still abort the run.
        except Exception:
            errors.append("mock-thread-join")
        finally:
            try:
                self.server.server_close()
            except Failure:
                raise
            except Exception:
                errors.append("mock-server-close")
        return errors


# The browser driver (browser_smoke_webui.py) installs this callable before main().
exercise = None

def main():
    reject_retired_kb_delete_modes()
    global TOTAL_DEADLINE
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--core", type=Path, default=ROOT / "target/x86_64-unknown-linux-musl/debug/progressive-agent")
    parser.add_argument("--firefox", type=Path, default=Path("/usr/bin/firefox"))
    parser.add_argument("--ingress", type=Path, help="Optional ingress executable; defaults to sibling WebUI ingress")
    parser.add_argument("--output", type=Path, default=ROOT / "tmp/ui-smoke")
    args = parser.parse_args()
    if not callable(exercise):
        parser.exit(2, 'no browser smoke exercise driver installed; run scripts/browser_smoke_webui.py\n')
    try:
        TOTAL_DEADLINE = int(os.environ.get('PA_SMOKE_TOTAL_DEADLINE', '180'))
    except ValueError:
        parser.error('PA_SMOKE_TOTAL_DEADLINE must be an integer')
    if not 30 <= TOTAL_DEADLINE <= 900:
        parser.error('PA_SMOKE_TOTAL_DEADLINE must be between 30 and 900 seconds')
    core, firefox, output = args.core.resolve(), args.firefox.resolve(), args.output.resolve()
    temp_root = (ROOT / "tmp").resolve()
    # Custom output is still restricted to repo/tmp; never remove the output directory.
    if not output.is_relative_to(temp_root) or output == temp_root:
        parser.exit(2, "output must be a child directory of repository tmp\n")
    temp_root.mkdir(exist_ok=True)
    output.mkdir(parents=True, exist_ok=True)
    report = {"passed": False, "stage": "preflight", "checks": [], "screenshots": []}
    processes, fixture, fixture_server, driver = [], None, None, None
    browser_session = None
    temp_handle = None
    old_handlers = {s: signal.signal(s, interrupted) for s in (signal.SIGINT, signal.SIGTERM, signal.SIGALRM)}
    signal.setitimer(signal.ITIMER_REAL, TOTAL_DEADLINE)
    try:
        from marionette_driver.marionette import Marionette
        require(core.is_file() and os.access(core, os.X_OK), "Core binary missing or not executable")
        require((args.ingress.resolve() if args.ingress is not None else core.with_name("webui")).is_file(),
                "ingress binary missing" if args.ingress is not None else "sibling WebUI ingress binary missing")
        require(firefox.is_file() and os.access(firefox, os.X_OK), "Firefox binary missing or not executable")
        temp_handle = tempfile.TemporaryDirectory(prefix="browser-smoke-", dir=temp_root)
        temp = Path(temp_handle.name)
        workspace, profile, downloads = temp / "workspace", temp / "profile", temp / "downloads"
        for directory in (workspace, profile, downloads, temp / "home", temp / "cache", temp / "temp"):
            directory.mkdir(mode=0o700)
        (workspace / "doc.txt").write_text("before", encoding="utf-8")
        token, key = "fake-debug-" + secrets.token_hex(24), "fake-provider-" + secrets.token_hex(24)
        fixture_server = FixtureServer(Fixture(key))
        fixture = fixture_server.server
        fixture_server.start(poll_interval=0.05)
        config = write_config(temp, core, fixture.server_port,
                              args.ingress.resolve() if args.ingress is not None else None)
        report["stage"] = "Core readiness"
        core_env = {"PATH": PATH, "TMPDIR": str(temp / "temp"), "PA_DEBUG_UI_TOKEN": token, "PA_PROVIDER_API_KEY": key}
        office_home = os.environ.get("PA_OFFICE_PREVIEW_HOME")
        office_mode = os.environ.get("PA_SMOKE_OFFICE_PREVIEW") == "1"
        input_preview = os.environ.get("PA_SMOKE_INPUT_DOCUMENT_PREVIEWS") == "1"
        require(not office_mode or os.environ.get("PA_SMOKE_ARTIFACTS") == "1",
                "Office preview fixture requires the artifact scenario")
        require(not input_preview or all(os.environ.get(mode) != "1" for mode in (
                    "PA_SMOKE_ARTIFACTS", "PA_SMOKE_DOCUMENT_UPLOADS", "PA_SMOKE_OFFICE_PREVIEW")),
                "input document previews require their own fixture scenario")
        if office_home or office_mode or input_preview or os.environ.get("PA_SMOKE_EXPECT_OFFICE_PREVIEW") == "1":
            require(office_home and Path(office_home).is_absolute() and Path(office_home).is_dir(),
                    "Office preview requires an absolute configured converter directory")
            core_env["PA_OFFICE_PREVIEW_HOME"] = office_home
        core_process = OwnedProcess([str(core), "--legacy-single-workspace", "--config", str(config)],
                                    temp, core_env, owned=processes)
        endpoint = wait_for("Core own loopback endpoint", lambda: core_process.ready(core_process.endpoint))
        if os.environ.get('PA_SMOKE_KB_CROSS_WORKSPACE') == '1':
            # Only this opt-in acceptance changes identity, with the original
            # owned Core fully stopped first. The same DataDir remains locked
            # by exactly one Core; no online workspace switch is simulated.
            def restart_cross_workspace_core():
                require(not getattr(fixture, 'cross_restart_used', False), 'cross-workspace restart is one-shot')
                fixture.cross_restart_used = True
                consumer = temp / 'consumer-workspace'
                require(consumer.resolve().is_relative_to(temp.resolve()) and not consumer.exists(),
                        'cross-workspace fixture path mismatch')
                text = config.read_text(encoding='utf-8')
                require(text.count('workspace_dir = "workspace"') == 1
                        and 'data_dir = "workspace/.state"' in text, 'cross-workspace fixture config mismatch')
                core_process.stop()
                consumer.mkdir(mode=0o700)
                config.write_text(text.replace('workspace_dir = "workspace"', 'workspace_dir = "consumer-workspace"'), encoding='utf-8')
                current = OwnedProcess([str(core), '--legacy-single-workspace', '--config', str(config)], temp,
                                       {'PATH': PATH, 'TMPDIR': str(temp / 'temp'),
                                        'PA_DEBUG_UI_TOKEN': token, 'PA_PROVIDER_API_KEY': key}, owned=processes)
                return wait_for('new workspace Core endpoint', lambda: current.ready(current.endpoint))
            fixture.restart_cross_workspace_core = restart_cross_workspace_core
        require(stat.S_IMODE((workspace / ".state").stat().st_mode) == 0o700, "Storage directory mode not 0700")
        # Reserve an ephemeral loopback port; release immediately before owned launch.
        # A race cannot cause attachment: own stderr readiness AND session PID/profile are required.
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
            write_profile(profile, downloads, port)
        browser_env = {"PATH": PATH, "HOME": str(temp / "home"), "XDG_CACHE_HOME": str(temp / "cache"),
                       "XDG_CONFIG_HOME": str(temp / "home"), "XDG_DATA_HOME": str(temp / "home"),
                       "TMPDIR": str(temp / "temp"), "MOZ_CRASHREPORTER_DISABLE": "1"}
        report["stage"] = "Firefox readiness"
        browser = OwnedProcess([str(firefox), "--headless", "--no-remote", "--profile", str(profile),
                                "--marionette"], temp, browser_env, owned=processes)
        wait_for("own Firefox Marionette listener", lambda: browser.ready(browser.listening_port == port))
        browser_session = MarionetteSession(Marionette(host="127.0.0.1", port=port, socket_timeout=10, startup_timeout=15))
        driver = browser_session.start(pid=browser.pid, profile=profile, timeout=15)
        driver.timeout.page_load = 15
        driver.timeout.script = 10
        driver.timeout.implicit = 0
        exercise(driver, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        report["passed"] = "error" not in report
        if report["passed"]:
            report["stage"] = "complete"
    except Exception as exc:
        # Never print driver errors/tracebacks: they may contain requests or page
        # data. Only fixed status text (bounded) and the page error count survive.
        report["error"] = str(exc) if isinstance(exc, Failure) else type(exc).__name__
        if driver is not None:
            try:
                raw = driver.execute_script('''return (() => {
                  const ids=['sessions-status','chat-status','control-status','management-status',
                    'model-status','prompt-status','verification-status','replay-status','export-status'];
                  const statuses={};
                  for (const id of ids) {
                    const node=document.getElementById(id);
                    if (node) statuses[id]=String(node.textContent||'').slice(0,4096);
                  }
                  return {statuses:statuses,
                    page_errors: window.smokeObservations ? window.smokeObservations.errors : 0};
                })()''')
                statuses = {}
                for key, value in (raw.get("statuses") or {}).items():
                    if key in ("sessions-status", "chat-status", "control-status", "management-status",
                               "model-status", "prompt-status", "verification-status",
                               "replay-status", "export-status"):
                        statuses[key] = str(value).encode("utf-8")[:1024].decode("utf-8", "ignore")
                report["diagnostic"] = {"status": statuses, "page_errors": raw.get("page_errors")}
            except Exception as diagnostic_error:
                report["diagnostic_error"] = type(diagnostic_error).__name__
    finally:
        begin_smoke_cleanup()
        cleanup_errors = report.get("cleanup_errors", [])
        if browser_session is not None:
            try:
                browser_session.close()
            except Exception:
                cleanup_errors.append("delete_session")
        cleanup_errors.extend(stop_owned_processes(processes))
        if fixture_server is not None:
            cleanup_errors.extend(fixture_server.close(join_timeout=2))
        if fixture is not None:
            report["fixture"] = {"model_requests": fixture.count, "model_attempts": fixture.attempts,
                                 "rejected": fixture.rejected,
                                 "stream_errors": fixture.errors, "probes": fixture.probes,
                                 "probe_rejected": fixture.probe_rejected}
        if temp_handle is not None:
            try:
                temp_handle.cleanup()
            except Exception:
                cleanup_errors.append("temporary-directory-cleanup")
        if cleanup_errors:
            report["passed"] = False
            report["cleanup_errors"] = cleanup_errors
        for sig, handler in old_handlers.items():
            signal.signal(sig, handler)
        encoded = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
        (output / "report.json").write_text(encoded, encoding="utf-8")
        print(encoded, end="")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
