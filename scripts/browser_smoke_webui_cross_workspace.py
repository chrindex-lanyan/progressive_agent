#!/usr/bin/env python3
"""Two real workspaces, explicit per-read Grants and a local model fixture."""
from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import sys
import tomllib
import traceback

import browser_smoke as base
import browser_smoke_session_history as history
from browser_smoke_api import Api
from browser_smoke_browser import Browser, observe

SOURCE_INPUT = "Preserve CROSS-WORKSPACE-SECRET and read doc.txt once."
SOURCE_TEXT = "CROSS-WORKSPACE-SECRET 工具产物\n" * 3000
SEARCH_QUERY = "Preserve CROSS-WORKSPACE-SECRET"
EMPTY_SEARCH_STATUS = "本页找到 0 处 · 已扫描到本次搜索边界"
OWNED_CORES: list[tuple[base.OwnedProcess, list[base.OwnedProcess]]] = []
_SEARCH_SIDE_EFFECTS = ("grant.grant", "grant.revoke", "session.submit", "session.resume",
                        "session.command", "provider.test", "provider.models.discover")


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
    observe(ui)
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


def workspace_journal(endpoint, token, path, session_id):
    """Read the fixture identity and cutoff independently of the search response."""
    api = Api(endpoint, token)
    workspace = api.rpc("workspace.get")["workspace"]
    state = api.rpc("session.state", {"session_id": session_id, "window": True})
    base.require(workspace["workspace_dir"] == str(Path(path).resolve())
                 and workspace["workspace_id"] == state["session"]["workspace_id"]
                 and state["session"]["id"] == session_id and state["active_run_id"] is None,
                 "fixture session is not idle in the expected workspace")
    journal = api.rpc("session.events", {"session_id": session_id, "limit": 100, "window": True})
    events = journal["events"]
    base.require(journal["has_more"] is False and events and journal["next_seq"] == events[-1]["seq"]
                 and all(e["session_id"] == session_id for e in events), "fixture journal was not read to its cutoff")
    return workspace["workspace_id"], events


def click_workspace_search(ui):
    ui.panel("#history-panel")
    ui.select("#history-scope", "workspace")
    ui.type("#history-query", SEARCH_QUERY)
    mark, _ = ui.click_with_rpc_cursor("#history-search")
    return mark


def search_observation(ui, begin):
    return ui.js("""
      const [begin,methods]=arguments;
      const element=name=>document.getElementById('history-'+name);
      return {
        rpc:window.smokeObservations.rpc.slice(begin).map(c=>methods.includes(c.method)?c:null),
        view:{result_nodes:element('results').childNodes.length, result_text:element('results').textContent,
          reader:['read-text','read-reference','read-status'].map(name=>element(name).textContent),
          visible_actions:['more','read-start','read-more'].filter(name=>!element(name).hidden)}
      };
    """, begin, [*history._HISTORY_RPCS, *_SEARCH_SIDE_EFFECTS])


def require_workspace_page(rpc, click_at, *, workspace_id, session_id, cutoff, read_at=None):
    end = len(rpc) if read_at is None else read_at
    base.require(0 <= click_at <= end <= len(rpc), "workspace search click window is out of order")
    base.require(not any(c and c.get("method") in _SEARCH_SIDE_EFFECTS for c in rpc),
                 "pre-Grant history search issued a model, probe or Grant request")
    history_calls = [c if c and c.get("method") in history._HISTORY_RPCS else None for c in rpc]
    base.require(not any(history_calls[:click_at]), "workspace history request preceded the native search click")
    calls = [c for c in history_calls[click_at:end] if c is not None]
    base.require(len(calls) == 1, "native workspace search must issue exactly one history request before any read")
    call = calls[0]
    params, page = history._history_reply(call, "session.search.page")
    base.require(params == {"lifecycle": "all", "query": SEARCH_QUERY, "case_mode": "ascii_insensitive",
                            "limit": 20, "snippet_bytes": 512}, "workspace search did not send the requested first page")
    base.require(page.get("workspace_id") == workspace_id and page.get("source_cutoffs") == {session_id: cutoff}
                 and page.get("scanned_sessions") == 1 and page.get("scanned_events") == int(cutoff),
                 "workspace search page did not scan only the local fixture journal to its cutoff")
    base.require(page.get("text_version") == "visible_text_v1" and page.get("historical_evidence") is True
                 and page.get("instruction_authority") == "none" and page.get("has_more") is False
                 and "next_cursor" in page and page["next_cursor"] is None
                 and "limit_reason" in page and page["limit_reason"] is None,
                 "workspace search did not return a complete historical evidence page")
    matches = page.get("matches")
    base.require(isinstance(matches, list) and len(matches) == (0 if read_at is None else 1),
                 "workspace search returned an unexpected number of matches")
    return {"request_id": call["id"], "workspace_id": workspace_id, "source_cutoffs": page["source_cutoffs"],
            "scanned_events": page["scanned_events"], "matches": len(matches), "has_more": False}, history_calls


def require_source_original(rpc, click_at, read_at, clicked, *, workspace_id, event, cutoff):
    page, calls = require_workspace_page(rpc, click_at, workspace_id=workspace_id,
                                         session_id=event["session_id"], cutoff=cutoff, read_at=read_at)
    base.require(clicked == event["event_id"], "clicked result did not identify the source journal event")
    original = history.require_history_read(calls, (click_at, read_at, len(calls)), session_id=event["session_id"],
                                            query=SEARCH_QUERY, role="user", event_id=clicked, text=SOURCE_INPUT,
                                            workspace_lifecycle=("all", "active"))
    base.require(original["seq"] == event["seq"], "original receipt did not match the source journal sequence")
    return {"page": page, "original": {key: original[key] for key in ("event_id", "seq", "text_sha256", "next_offset")}}


def require_empty_history(view):
    base.require(view == {"result_nodes": 0, "result_text": "", "reader": ["", "", ""], "visible_actions": []},
                 "consumer history left search results, original text/reference/status or continuation controls")


def exercise(driver, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    ui = Browser(driver, report)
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
        foreign, source_events = workspace_journal(endpoint, token, workspace, source)
        base.require(ui.text("#workspace-lifecycle-id") == foreign, "source UI and Core workspace identities differ")
        originals = [e for e in source_events if e["type"] == "user.message"
                     and e["payload"].get("original_content") == SOURCE_INPUT]
        base.require(len(originals) == 1, "expected exactly one durable fixture user event")
        ui.close_workspace_management()
        begin = ui.js("return window.smokeObservations.rpc.length;")
        click_at = click_workspace_search(ui)
        ui.check("source workspace search displays one user result",
                 "document.querySelectorAll('#history-results li').length===1"
                 "&&document.querySelector('#history-results strong')?.textContent.startsWith('用户 · 序号 ')"
                 "&&document.querySelector('#history-results pre')?.textContent.includes(" + json.dumps(SEARCH_QUERY) + ")")
        read_at, clicked = history._read_history_match(ui, "source workspace displays the exact original", SOURCE_INPUT)
        ui.report["stage"] = "bind source search and read to its journal event"
        source_proof = require_source_original(search_observation(ui, begin)["rpc"], click_at - begin, read_at - begin,
                                               clicked, workspace_id=foreign, event=originals[0],
                                               cutoff=source_events[-1]["seq"])
        ui.report["checks"].append(ui.report["stage"])
        (output / "source-browser-evidence.json").write_text(
            json.dumps(ui.js("return window.smokeObservations;"), ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8")
        base.require(len(OWNED_CORES) == 1, "unexpected initial owned Core")
        source_core, owned = OWNED_CORES[0]
        source_core.stop()
        (output / "core-backend.log").rename(output / "source-core-backend.log")
        consumer_path = Path(temp, "consumer-workspace")
        consumer_path.mkdir(mode=0o700)
        original = Path(temp, "core.toml").read_text(encoding="utf-8")
        base.require(original.count('workspace_dir = "workspace"') == 1, "fixture workspace configuration changed")
        config = Path(temp, "consumer-core.toml")
        consumer_config = original.replace('workspace_dir = "workspace"', 'workspace_dir = "consumer-workspace"')
        shared_data_dir = Path(temp, tomllib.loads(original)["data_dir"]).resolve()
        base.require(shared_data_dir == Path(temp, tomllib.loads(consumer_config)["data_dir"]).resolve()
                     == Path(workspace, ".state").resolve() and shared_data_dir.is_dir(),
                     "the two temporary Cores must share the source fixture DataDir")
        config.write_text(consumer_config, encoding="utf-8")
        next_core = base.OwnedProcess([str(core), "--legacy-single-workspace", "--config", str(config)], temp,
                                     {"PATH": base.PATH, "PA_DEBUG_UI_TOKEN": token,
                                      "PA_PROVIDER_API_KEY": fixture.api_key}, owned=owned)
        consumer_endpoint = base.wait_for("consumer Core endpoint", lambda: next_core.ready(next_core.endpoint))
        base.require(consumer_endpoint != endpoint, "consumer did not start at a distinct endpoint")
        login(ui, consumer_endpoint, token)
        consumer = create(ui, "Cross workspace reader")
        local, consumer_events = workspace_journal(consumer_endpoint, token, consumer_path, consumer)
        base.require(local and local != foreign and consumer != source
                     and [e["type"] for e in consumer_events] == ["session.created"],
                     "expected a different canonical workspace with a newly created consumer session")
        ui.check("current catalog excludes foreign source",
                 "!document.querySelector('#session-list').textContent.includes('Cross workspace source')")
        click_at = click_workspace_search(ui)
        ui.check("consumer workspace search paints the completed empty page",
                 "document.querySelector('#history-status').textContent===" + json.dumps(EMPTY_SEARCH_STATUS)
                 + "&&document.querySelector('#history-status').checkVisibility({checkVisibilityCSS:true,checkOpacity:true})"
                 "&&!document.querySelector('#history-search').disabled")
        ui.report["stage"] = "bind the empty consumer page to its native click and local cutoff"
        # B has a fresh observation stream; include everything from login through the empty paint.
        observed = search_observation(ui, 0)
        consumer_page, _ = require_workspace_page(observed["rpc"], click_at, workspace_id=local,
                                                  session_id=consumer, cutoff=consumer_events[-1]["seq"])
        require_empty_history(observed["view"])
        with fixture.lock:
            base.require(fixture.count == fixture.attempts == 2
                         and fixture.probes == fixture.probe_rejected == fixture.rejected == fixture.errors == 0,
                         "pre-Grant search added work beyond the two source fixture requests")
        ui.report["checks"].append(ui.report["stage"])
        report["cross_workspace_user_search"] = {"query": SEARCH_QUERY, "source": source_proof,
                                                  "consumer": consumer_page, "consumer_reader_empty": True,
                                                  "same_data_directory": True, "source_model_requests": 2,
                                                  "added_model_attempts": 0, "probes": 0}
        ui.panel("#authorization-panel")
        ui.click("#history-grants > summary")
        ui.check("history panel distinguishes default originals and explicit ranges",
                 """(() => {
                   const summary=document.querySelector('#history-grants .authorization-summary');
                   return summary.checkVisibility()
                     &&summary.textContent.includes('其他活动会话的经核验原文无需在此授权')
                     &&summary.textContent.includes('可见正文和工具文本产物需分别授权');
                 })()""")
        ui.click('[aria-controls="history-grant-help"]')
        ui.check("history help explains fresh cross-workspace reads and revocation",
                 """(() => {
                   const help=document.querySelector('#history-grant-help');
                   return help.checkVisibility()
                     &&help.textContent.includes('须逐次人工确认')
                     &&help.textContent.includes('不会擦除先前结果')
                     &&help.textContent.includes('不会让已选显式正文的旧步骤自动改读默认原文')
                     &&!window.smokeObservations.rpc.some(c=>c.method==='grant.grant'
                       ||c.method==='grant.revoke'||c.method==='session.submit');
                 })()""")
        ui.click('[aria-controls="history-grant-help"]')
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
        revoke_at, revoked_id = ui.click_with_rpc_cursor("[data-history-grant]", data_key="historyGrant")
        ui.check("foreign history authority revoked",
                 "document.querySelectorAll('#history-grant-list li').length===0&&!document.querySelector('#history-grant-refresh').disabled")
        revocations = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method==='grant.revoke');",
                            revoke_at)
        base.require(bool(revoked_id) and len(revocations) == 1
                     and revocations[0].get("params") == {"grant_id": revoked_id},
                     "native revoke did not send the displayed Grant ID exactly once")
        revocation = revocations[0].get("result", {})
        base.require(revocation.get("revoked") is True and revocation.get("target") == "session_history"
                     and revocation.get("grant", {}).get("grant_id") == revoked_id,
                     "Core did not acknowledge revocation of the displayed history Grant")
        ui.report["checks"].append("native revoke confirmed by the authenticated Core RPC")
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
            base.require(fixture.count == fixture.attempts == 14
                         and fixture.rejected == fixture.errors == fixture.probes == fixture.probe_rejected == 0,
                         "cross-workspace model requests, probes or errors differ")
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
            cleanup_errors = base.stop_owned_processes([next_core])
            if cleanup_errors:
                report.setdefault('cleanup_errors', []).extend(cleanup_errors)
            else:
                owned.remove(next_core)


def main():
    import browser_smoke_webui as webui

    original_process = base.OwnedProcess

    class TrackedProcess(original_process):
        def __init__(self, argv: list[str], cwd: str | Path, env: dict[str, str], *, owned: list[base.OwnedProcess]) -> None:
            super().__init__(argv, cwd, env, owned=owned)
            if "--config" in argv:
                OWNED_CORES.append((self, owned))

    base.OwnedProcess = TrackedProcess
    base.Fixture = Fixture
    webui.exercise = exercise
    os.environ["PA_SMOKE_CROSS_WORKSPACE"] = "1"
    return webui.main()


if __name__ == "__main__":
    sys.exit(main())
