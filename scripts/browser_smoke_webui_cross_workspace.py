#!/usr/bin/env python3
"""Two real workspaces, explicit per-read Grants and a local model fixture."""
from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import sys
import traceback

import browser_smoke as base
import browser_smoke_webui as webui

SOURCE_INPUT = "Preserve CROSS-WORKSPACE-SECRET and read doc.txt once."
SOURCE_TEXT = "CROSS-WORKSPACE-SECRET 工具产物\n" * 3000
OWNED_CORES = []


class Fixture(base.Fixture):
    def reply(self, body):
        with self.lock:
            self.count += 1
            n = self.count
        base.require(n <= 14 and body.get("model") == "browser-fixture"
                     and body.get("stream") is True, "unexpected cross-workspace model request")
        results = {
            m.get("tool_call_id"): json.loads(m["content"])
            for m in body.get("messages", []) if m.get("role") == "tool"
        }
        if n % 2 == 0:
            result = results.get("cross-" + str(n - 1), {})
            expected = "failed" if n in (6, 12) else "completed"
            base.require(result.get("status") == expected, "cross-workspace read admission differs")
            if n == 2:
                base.require(bool(result.get("artifacts")), "source file.read produced no artifact")
            elif n in (4, 8, 14):
                base.require("CROSS-WORKSPACE-SECRET" in json.dumps(result), "foreign content missing")
            elif n == 10:
                self.artifact = result["result"]["artifacts"][0]
            elif n in (6, 12):
                base.require("CROSS-WORKSPACE-SECRET" not in json.dumps(result), "denied read leaked content")
            return n, {"role": "assistant", "content": "CROSS STAGE " + str(n) + " COMPLETE"}, "stop"
        names = {v["function"]["name"] for v in body.get("tools", [])}
        if n == 1:
            base.require(any(str(m.get("content", "")).endswith(SOURCE_INPUT)
                             for m in body["messages"]), "source input missing")
            name, args = "file_read", {"path": "doc.txt"}
        elif n in (3, 5, 7):
            name, args = "history_search", {
                "session_id": self.source_session, "query": "CROSS-WORKSPACE-SECRET", "limit": 1
            }
        elif n == 9:
            name, args = "history_artifact_list", {"session_id": self.source_session}
        else:
            name, args = "history_artifact_get", {
                "session_id": self.source_session, "event_id": self.artifact["event_id"],
                "artifact_index": self.artifact["artifact_index"],
                "expected_sha256": self.artifact["sha256"], "max_bytes": 256,
            }
        base.require(name in names, "explicitly granted history tool schema missing")
        return n, {"role": "assistant", "content": None, "tool_calls": [{
            "index": 0, "id": "cross-" + str(n), "type": "function",
            "function": {"name": name, "arguments": json.dumps(args)}
        }]}, "tool_calls"


def login(ui, endpoint, token):
    ui.driver.navigate(endpoint)
    ui.check("cross-workspace login form", "!!document.querySelector('#token-input')")
    webui.observe(ui)
    ui.type("#token-input", token)
    ui.click("#login-btn")
    ui.check("cross-workspace login ready",
             "!document.querySelector('#app-view').hidden&&document.querySelector('#sessions-status').textContent.includes('已加载')")


def create(ui, title):
    ui.type("#session-title", title)
    ui.click("#create-session-btn")
    ui.check("created " + title, "document.querySelector('#chat-title').textContent===" + json.dumps(title)
             + "&&!document.querySelector('#composer-input').disabled")
    return ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")


def submit(ui, text, stage):
    ui.close_inspector()
    ui.type("#composer-input", text)
    ui.click("#send-btn")
    ui.check("cross-workspace model stage " + str(stage),
             "document.querySelector('#transcript-list').textContent.includes("
             + json.dumps("CROSS STAGE " + str(stage) + " COMPLETE")
             + ")&&document.querySelector('#run-active').textContent==='—'")
    ui.panel("#authorization-panel")
    ui.js("document.querySelector('#history-grants').open=true;return true;")
    ui.click("#history-grant-refresh")
    ui.check("cross-workspace Grant snapshot after " + str(stage),
             "!document.querySelector('#history-grant-refresh').disabled")


def confirm_read(ui, selector, source, workspace, accept=True):
    ui.schedule_click(selector)
    prompt = ui.take_alert(accept=accept)
    base.require(source in prompt and workspace in prompt and "一次" in prompt,
                 "manual confirmation did not bind the exact source")
    ui.report["checks"].append("native confirmation " + ("accepted" if accept else "cancelled"))


def exercise(driver, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    ui = webui.Browser(driver, report)
    next_core = None
    report["boundaries"] = {"provider": "local loopback mock", "real_s1": False,
                            "grants": "canonical foreign workspace, each fresh read manually confirmed"}
    try:
        driver.set_window_rect(width=1440, height=1000)
        Path(workspace, "doc.txt").write_text(SOURCE_TEXT, encoding="utf-8")
        login(ui, endpoint, token)
        source = create(ui, "Cross workspace source")
        fixture.source_session = source
        submit(ui, SOURCE_INPUT, 2)
        ui.close_inspector()
        ui.open_workspace_management()
        ui.check("source canonical workspace identity",
                 "/^[a-f0-9-]{36}$/.test(document.querySelector('#workspace-lifecycle-id').textContent)")
        foreign = ui.text("#workspace-lifecycle-id")
        ui.close_workspace_management()
        (output / "source-browser-evidence.json").write_text(
            json.dumps(ui.js("return window.smokeObservations;"), ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8")
        base.require(len(OWNED_CORES) == 1, "unexpected initial owned Core")
        OWNED_CORES[0].stop()
        (output / "core-backend.log").rename(output / "source-core-backend.log")
        consumer_path = Path(temp, "consumer-workspace")
        consumer_path.mkdir(mode=0o700)
        original = Path(temp, "core.toml").read_text(encoding="utf-8")
        base.require(original.count('workspace_dir = "workspace"') == 1, "fixture workspace configuration changed")
        config = Path(temp, "consumer-core.toml")
        config.write_text(original.replace('workspace_dir = "workspace"',
                                            'workspace_dir = "consumer-workspace"'), encoding="utf-8")
        next_core = base.OwnedProcess([str(core), "--legacy-single-workspace", "--config", str(config)], temp,
                                     {"PATH": base.PATH, "PA_DEBUG_UI_TOKEN": token,
                                      "PA_PROVIDER_API_KEY": fixture.api_key})
        endpoint = base.wait_for("consumer Core endpoint", lambda: next_core.ready(next_core.endpoint))
        login(ui, endpoint, token)
        consumer = create(ui, "Cross workspace reader")
        ui.check("current catalog excludes foreign source",
                 "!document.querySelector('#session-list').textContent.includes('Cross workspace source')")
        ui.panel("#history-panel")
        ui.select("#history-scope", "workspace")
        ui.type("#history-query", "CROSS-WORKSPACE-SECRET")
        ui.click("#history-search")
        ui.check("manual workspace search excludes foreign source",
                 "window.smokeObservations.rpc.some(c=>c.method==='session.search.page'&&c.result?.matches?.length===0)")
        ui.panel("#authorization-panel")
        ui.js("document.querySelector('#history-grants').open=true;return true;")
        ui.check("cross-workspace capability enables explicit source input",
                 "!document.querySelector('#history-grant-workspace').disabled")
        ui.type("#history-grant-workspace", foreign)
        ui.type("#history-grant-source", source)
        confirm_read(ui, "#history-grant-create", source, foreign, accept=False)
        ui.check("cancelled confirmation sends no Grant",
                 "!window.smokeObservations.rpc.some(c=>c.method==='grant.grant')")
        confirm_read(ui, "#history-grant-create", source, foreign)
        ui.check("foreign history Grant has one pending read",
                 "document.querySelectorAll('#history-grant-list li').length===1&&document.querySelector('#history-grant-list').textContent.includes('一次新内容读取待使用')")
        first_operation = ui.js("return window.smokeObservations.rpc.find(c=>c.method==='grant.grant').params.operation_id;")
        submit(ui, "Read the authorized source once.", 4)
        ui.check("history read consumes credit and preserves context authorization",
                 "document.querySelector('#history-grant-list').textContent.includes('需再次手动确认')&&!document.querySelector('[data-history-renew]').disabled")
        submit(ui, "Attempt another source read without a new confirmation.", 6)
        confirm_read(ui, "[data-history-renew]", source, foreign)
        ui.check("history renewal creates a different operation",
                 "(()=>{const r=window.smokeObservations.rpc.filter(c=>c.method==='grant.grant').at(-1);return r?.params.confirm===true&&r.params.operation_id!=="
                 + json.dumps(first_operation) + "&&document.querySelector('[data-history-renew]').disabled;})()")
        submit(ui, "Read again after manual confirmation.", 8)
        ui.select("#history-grant-target", "session_artifacts")
        ui.click("#history-grant-refresh")
        ui.check("artifact authorization starts separately empty",
                 "!document.querySelector('#history-grant-refresh').disabled&&document.querySelectorAll('#history-grant-list li').length===0")
        confirm_read(ui, "#history-grant-create", source, foreign)
        ui.check("foreign artifact Grant pending",
                 "document.querySelectorAll('#history-grant-list li').length===1&&document.querySelector('[data-history-renew]').disabled")
        submit(ui, "List authorized source artifacts.", 10)
        submit(ui, "Attempt artifact bytes without a new confirmation.", 12)
        confirm_read(ui, "[data-history-renew]", source, foreign)
        ui.check("artifact renewed pending",
                 "document.querySelector('[data-history-renew]').disabled&&!document.querySelector('#history-grant-refresh').disabled")
        submit(ui, "Read artifact bytes after manual confirmation.", 14)
        ui.js("document.querySelector('#history-grant-records').parentElement.open=true;return true;")
        ui.check("authorization records distinguish consumption and renewal",
                 "document.querySelector('#history-grant-records').textContent.includes('确认下一次')&&document.querySelector('#history-grant-records').textContent.includes('使用一次授权')")
        ui.js("document.querySelector('#history-grants').scrollIntoView({block:'start'});return true;")
        ui.snapshot(output, "cross-workspace-grants-desktop", 1440, 1000, follow_bottom=False)
        driver.set_window_rect(width=438, height=1000)
        ui.js("document.querySelector('#history-grants').scrollIntoView({block:'start'});return true;")
        ui.snapshot(output, "cross-workspace-grants-narrow", 438, 1000, follow_bottom=False)
        ui.check("cross-workspace narrow layout", "document.documentElement.scrollWidth<=window.innerWidth+1")
        driver.set_window_rect(width=1440, height=1000)
        ui.select("#history-grant-target", "session_history")
        ui.click("#history-grant-refresh")
        ui.check("spent history context Grant remains revocable",
                 "document.querySelectorAll('[data-history-grant]').length===1&&!document.querySelector('[data-history-grant]').disabled")
        ui.js_click("[data-history-grant]")
        ui.check("foreign history authority revoked",
                 "document.querySelectorAll('#history-grant-list li').length===0&&!document.querySelector('#history-grant-refresh').disabled")
        ui.close_inspector()
        ui.type("#composer-input", "Try to reuse the revoked source context.")
        ui.click("#send-btn")
        ui.check("revoked imported context is blocked before model transport",
                 """(() => {
                   const calls=window.smokeObservations.rpc;
                   const submitted=calls.find(c=>c.method==='session.submit'&&c.params.text==='Try to reuse the revoked source context.');
                   const created=submitted?.result?.input?.created_at;
                   const events=calls.filter(c=>c.method==='session.events').flatMap(c=>c.result?.events??[]);
                   return created&&document.querySelector('#run-active').textContent==='—'
                     &&calls.some(c=>c.method==='session.state'&&c.result?.active_run_id===null
                       &&c.result.usage.cumulative.not_sent_requests===1&&c.result.usage.cumulative.pending_requests===0
                       &&c.result.runs.some(r=>r.created_at>=created&&r.status==='failed'
                         &&events.some(e=>e.type==='audit.note'&&e.payload.action==='model_not_sent'
                           &&e.payload.reason==='transport_admission_refused'
                           &&events.some(s=>s.type==='request.snapshot'&&s.event_id===e.payload.snapshot_event_id
                             &&s.payload.run_id===r.id))));
                 })()""")
        with fixture.lock:
            base.require(fixture.count == 14 and fixture.rejected == 0 and fixture.errors == 0,
                         "cross-workspace model requests or errors differ")
        ui.menu_click_js("#logout-btn")
        ui.check("logout clears foreign drafts and authorization records",
                 "!document.querySelector('#login-view').hidden&&document.querySelector('#history-grant-workspace').value===''&&document.querySelectorAll('#history-grant-records li').length===0")
        report["cross_workspace_grants"] = {
            "source_workspace": foreign, "source_session": source, "consumer_session": consumer,
            "same_data_directory": True, "model_requests": 14, "native_confirmations": 5,
            "history_reads": 2, "artifact_lists": 1, "artifact_reads": 1,
            "unconfirmed_reads_denied": 2, "revoked_context_post_count": 0, "not_sent_attempts": 1,
            "real_provider_calls": 0,
        }
    except Exception:
        report["traceback"] = traceback.format_exc()[-12000:]
        with contextlib.suppress(Exception):
            ui.snapshot(output, "cross-workspace-failure", 1440, 1000, follow_bottom=False)
        raise
    finally:
        with contextlib.suppress(Exception):
            (output / "browser-evidence.json").write_text(
                json.dumps(ui.js("return window.smokeObservations;"), ensure_ascii=False, indent=2) + "\n",
                encoding="utf-8")
        if next_core is not None:
            next_core.stop()


def main():
    original_process = base.OwnedProcess

    class TrackedProcess(original_process):
        def __init__(self, argv, cwd, env):
            super().__init__(argv, cwd, env)
            if "--config" in argv:
                OWNED_CORES.append(self)

    base.OwnedProcess = TrackedProcess
    base.Fixture = Fixture
    webui.exercise = exercise
    os.environ["PA_SMOKE_CROSS_WORKSPACE"] = "1"
    return webui.main()


if __name__ == "__main__":
    sys.exit(main())
