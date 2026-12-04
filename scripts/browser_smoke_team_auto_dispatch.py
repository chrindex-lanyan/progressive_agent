"""Default browser smoke checks for the Team auto-dispatch journey."""

from __future__ import annotations

import json
import time
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any
from uuid import uuid4

import browser_smoke as base

if TYPE_CHECKING:
    from browser_smoke_webui import Browser
    from browser_smoke_workbench import Api


def exercise_auto_terminal_member(api, scope, report, fixture, expected_requests, read_fixture_team_member):
    report['stage'] = 'seed the idle auto terminal member in the isolated Core fixture'
    before_auto_member = api.rpc('team.get', scope)
    auto_member_spec = {'name': base.AUTO_MEMBER_NAME, 'context': base.AUTO_MEMBER_CONTEXT}
    auto_member = api.rpc('team.member.create', {**scope, **auto_member_spec})
    auto_member_id = auto_member['id']
    auto_member_view = read_fixture_team_member('auto terminal fixture member is active and idle',
                                                scope['session_id'], auto_member_id, auto_member_spec, idle=True)
    durable_members = api.rpc('team.member.list', scope)
    base.require(auto_member in durable_members and auto_member_view['members'] == durable_members
                 and [m for m in durable_members if m['id'] != auto_member_id] == before_auto_member['members']
                 and auto_member_view['tasks'] == before_auto_member['tasks']
                 and all(auto_member_view['activity'][k] == before_auto_member['activity'][k] == []
                         for k in ('active_dispatches', 'active_runs', 'recent_completions'))
                 and api.rpc('team.completion.list', {**scope, 'limit': 50}) == [],
                 'auto member preparation changed more than the isolated idle member')
    with fixture.lock:
        base.require(fixture.count == fixture.attempts == expected_requests,
                     'auto member preparation unexpectedly called the model provider')
    return auto_member, auto_member_id, auto_member_view


def save_ready_auto_task(ui, api, scope, check_team_queue_task, auto_member, label, subject, description,
                         before_tasks, *, terminal_status, terminal_label):
    task_spec = {'subject': subject, 'description': description, 'assignment_mode': 'auto', 'blocked_by': []}
    task_save = {'jsonrpc': '2.0', 'id': uuid4().hex, 'method': 'team.task.save',
                 'params': {**scope, 'task': task_spec}}
    read_mark = ui.js('return window.smokeObservations.rpc.length;')
    http, reply = api.post('/rpc', task_save)
    base.require(http == 200 and isinstance(reply, dict) and reply.get('jsonrpc') == '2.0'
                 and reply.get('id') == task_save['id'] and 'error' not in reply
                 and isinstance(reply.get('result'), dict),
                 label + ': save did not return a correlated success')
    task = reply['result']
    task_id, revision = task['id'], task['revision']
    expected = dict(task_spec, status='pending', owner_member_id=None, revision=0, tools=False,
                    team_id=auto_member['team_id'])
    # The coordinator may claim or settle the task before a browser read returns.
    view = check_team_queue_task(label, scope['session_id'], task, expected, '待处理', later=(
        ({'status': 'in_progress', 'owner_member_id': auto_member['id'], 'revision': revision + 1}, '进行中'),
        ({'status': terminal_status, 'revision': revision + 2}, terminal_label),
    ))
    base.require([t for t in view['tasks'] if t['id'] != task_id] == before_tasks
                 and ui.js("return window.smokeObservations.rpc.slice(arguments[0])"
                           ".filter(c=>c.method.startsWith('team.')).every(c=>c.params?.session_id===arguments[1]"
                           "&&['team.get','team.message.list'].includes(c.method));", read_mark, scope['session_id']),
                 label + ': changed another task or the browser wrote to the Team queue')
    return {
        'task_save_rpc': {**task_save, **reply, 'http': http, 'source': 'isolated_fixture'},
        'observed_task': next(t for t in view['tasks'] if t['id'] == task_id),
    }


def exercise_auto_success_readback(ui, fixture, auto_member_id, auto_task_id, auto_task_revision,
                                   auto_success_task_save):
    base.wait_for('auto terminal member provider request',
                  lambda: fixture.count >= 6 and fixture.auto_body_verified)
    base.require(fixture.count >= 6, 'auto terminal task did not produce its member provider request')
    base.require(fixture.auto_body_verified, 'auto terminal member request did not match the persona/task contract')

    completed_query = ("return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result"
                       "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_task_id)
                       + "&&t.status==='completed'&&t.owner_member_id===null));")
    if not ui.js(completed_query):
        ui.click('#settings-team-refresh')
    base.wait_for('auto terminal task terminal state reloaded', lambda: ui.js(completed_query))
    base.wait_for('auto terminal additive task_status completion event', lambda: ui.js(
        "return window.smokeObservations.teamActivityHook===true"
        "&&window.smokeObservations.teamActivity.some(x=>x.kind==='completion'&&x.status==='completed'"
        "&&x.task_status==='completed'&&x.task_id===" + json.dumps(auto_task_id) + ");"))
    base.wait_for('auto success leader completion notice provider request', lambda: (
        fixture.count == 7 and fixture.auto_completion_body_verified))
    base.require(fixture.auto_completion_body_verified,
                 'auto success did not produce a verified read-only leader completion request')

    completion_reads_before = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
    ui.click('#settings-team-completion-refresh')
    base.wait_for('auto terminal completion list read', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length>"
        + str(completion_reads_before)
        + "&&window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result)"
        ".at(-1).result.some(r=>r.task_id===" + json.dumps(auto_task_id) + ");"))
    if not ui.js("return document.querySelector('#settings-team-messages').textContent.includes("
                 + json.dumps(base.AUTO_FINAL) + ");"):
        ui.click('#settings-team-refresh')
    base.wait_for('auto terminal non-empty member response visible', lambda: ui.js(
        "return document.querySelector('#settings-team-messages').textContent.includes("
        + json.dumps(base.AUTO_FINAL) + ");"))

    expected_revision = int(auto_task_revision) + 2
    ui.check('auto terminal task completed with owner cleared and one completion row', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result)?.result||[];
              const row=rows.find(r=>r.task_id===id);
              const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')].find(x=>x.dataset.taskId===id);
              return !!task && task.status==='completed' && task.owner_member_id===null
                && task.revision===""" + str(expected_revision) + """
                && !!row && row.status==='completed' && row.summary===""" + json.dumps(base.AUTO_FINAL) + """
                && row.notice_input_id===row.id
                && rows.filter(r=>r.task_id===id).length===1
                && !!card && card.textContent.includes('已完成') && card.textContent.includes('owner：未指定')
                && document.querySelector('#settings-team-completion-list').textContent.includes(""" + json.dumps(base.AUTO_FINAL) + """)
                && document.querySelector('#settings-team-completion-list').textContent.includes('通知入队登记')
                && document.querySelector('#settings-team-messages').textContent.includes(""" + json.dumps(base.AUTO_FINAL) + """)
                && document.querySelector('#settings-team-activity-event').textContent.includes('kind=completion')
                && document.querySelector('#settings-team-activity-event').textContent.includes('status=completed');
            })()""")
    ui.check('auto terminal activity has one dispatch and one additive task_status completion', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return window.smokeObservations.teamActivityHook===true
                && dispatch.length===1 && dispatch[0].status==='running' && dispatch[0].task_id===id
                && completion.length===1 && completion[0].status==='completed'
                && completion[0].task_status==='completed'
                && completion[0].task_id===id && completion[0].run_id===dispatch[0].run_id
                && completion[0].member_id===member
                && completion[0].dispatch_id===dispatch[0].dispatch_id;
            })()""")
    time.sleep(0.8)
    base.require(fixture.count == 7 and fixture.auto_body_verified
                 and fixture.auto_completion_body_verified,
                 'auto terminal task redispatched or its member/leader completion requests changed')
    ui.check('auto terminal task has no duplicate dispatch or completion', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result)?.result||[];
              return window.smokeObservations.teamActivityHook===true
                && events.filter(x=>x.kind==='dispatch').length===1
                && events.filter(x=>x.kind==='completion').length===1
                && rows.filter(r=>r.task_id===id).length===1
                && !window.smokeObservations.rpc.some(x=>x.method==='team.member.invoke');
            })()""")
    ui.check('auto terminal completion is bound in team.get activity and no run remains active', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const activity=get?.result?.activity||{};
              const recent=Array.isArray(activity.recent_completions)?activity.recent_completions:[];
              const row=recent.find(r=>r.task_id===id);
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return !!task && task.status==='completed' && task.owner_member_id===null
                && Array.isArray(activity.active_dispatches) && activity.active_dispatches.length===0
                && Array.isArray(activity.active_runs) && activity.active_runs.length===0
                && recent.length===1 && !!row && row.status==='completed'
                && row.member_id===member && row.task_id===id
                && dispatch.length===1 && completion.length===1
                && row.run_id===dispatch[0].run_id
                && completion[0].run_id===row.run_id
                && completion[0].dispatch_id===dispatch[0].dispatch_id
                && document.querySelector('#settings-team-activity-completions').textContent.includes(""" + json.dumps(base.AUTO_FINAL) + """);
            })()""")
    auto_success_counts = ui.js("""return (() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(
                x=>x.method==='team.completion.list'&&x.result)?.result||[];
              return {dispatch:events.filter(x=>x.kind==='dispatch').length,
                completion:events.filter(x=>x.kind==='completion').length,
                completion_rows:rows.filter(r=>r.task_id===id).length,
                total_rows:rows.length,
                claim_next:window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length,
                member_invoke:window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length};
            })()""")
    base.require(isinstance(auto_success_counts, dict)
                 and auto_success_counts.get('dispatch') == 1
                 and auto_success_counts.get('completion') == 1
                 and auto_success_counts.get('completion_rows') == 1
                 and auto_success_counts.get('total_rows') == 1
                 and auto_success_counts.get('member_invoke') == 0,
                 'auto terminal observed counters differ from one completion')
    auto_success_run_id = ui.js(
        "return window.smokeObservations.teamActivity.filter(x=>x.kind==='dispatch'"
        "&&x.task_id===" + json.dumps(auto_task_id) + ")[0]?.run_id;")
    base.require(isinstance(auto_success_run_id, str) and bool(auto_success_run_id),
                 'auto terminal dispatch run id missing')
    # Capture raw browser reads/activity now, alongside the fixture save
    # already recorded above, before a later observe() resets the browser log.
    auto_success_team_get = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result"
        "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_task_id) + "));")
    auto_success_completion_list = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find("
        "x=>x.method==='team.completion.list'&&x.result);")
    base.require(all(isinstance(item, dict) for item in
                     (auto_success_task_save, auto_success_team_get, auto_success_completion_list)),
                 'auto terminal raw RPC evidence capture missing')
    return (expected_revision, auto_success_counts, auto_success_run_id,
            auto_success_team_get, auto_success_completion_list)


def check_narrow_team_terminal_cards(api, scope, capture_narrow_team_cards, name, team_read, completion_read,
                                     *, task_id, run_id, task_label):
    observed_team = team_read['result']
    completion_rows = completion_read['result']
    task = next(t for t in observed_team['tasks'] if t['id'] == task_id)
    completion = next(row for row in completion_rows if row['task_id'] == task_id)
    notice_id = completion['notice_input_id']
    base.require(team_read['http'] == completion_read['http'] == 200
                 and team_read['params']['session_id'] == completion_read['params']['session_id']
                 == observed_team['session_id'] == scope['session_id']
                 and task['owner_member_id'] is None and completion['run_id'] == run_id
                 and notice_id == completion['id']
                 and completion in observed_team['activity']['recent_completions'],
                 name + ': cards do not share the scoped task, run and durable completion')
    task_selector = '[data-task-id=' + json.dumps(task_id) + ']'
    completion_selector = '[data-notice-input-id=' + json.dumps(notice_id) + ']'
    task_text = {
        '.settings-team-task-head > strong': task['subject'],
        '.settings-team-task-head > .badge': task_label,
        '.settings-team-task-assignment': 'assignment auto',
        ':scope > .hint': f'id：{task_id} · revision：{task["revision"]} · owner：未指定',
    }
    completion_text = {
        '.settings-team-activity-head > .badge': completion['status'],
        ':scope > .hint': f' · run：{run_id} · task：{task_id} · created：',
        '.settings-team-activity-summary': completion['summary'],
        '.settings-team-completion-notice': f'通知入队登记 notice_input_id={notice_id}'
            '（仅证明通知已保存并排队；不代表已注入、已消费或服务商已执行',
    }
    if completion['error_kind'] or completion['error_code']:
        completion_text['.settings-team-completion-readonly + p.hint'] = (
            f'error kind：{completion["error_kind"] or "无"} · code：{completion["error_code"] or "无"}')
    checks = []
    for role, host, row, text in (
        ('task', '#settings-team-tasks', task_selector, task_text),
        ('activity', '#settings-team-activity-completions', completion_selector, completion_text),
        ('completion', '#settings-team-completion-list', completion_selector, completion_text),
    ):
        card_matches = """Object.entries(""" + json.dumps(text) + """).every(([selector,value])=>{
                      const e=card.querySelector(selector);
                      return e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible'
                        && e.textContent.includes(value);
                    })"""
        checks.append((f'{name}-{role}', f'438px {completion["status"]} Team {role} card is visible and contained',
                       host, row, card_matches))
    shots, team_reads = capture_narrow_team_cards(observed_team, checks)
    base.require(api.rpc('team.completion.list', {**scope, 'limit': 50}) == completion_rows,
                 name + ': layout changed the durable completion list')
    cards = {role: shots[f'{name}-{role}'] for role in ('task', 'activity', 'completion')}
    return task, completion, {'cards': cards, 'team_reads': team_reads}


def exercise_auto_failure_readback(ui, fixture, auto_failure_task_id, auto_failure_task_revision,
                                   auto_task_id, auto_member_id, failure_claim_next_before,
                                   failure_member_invoke_before):
    base.wait_for('auto failure member provider request', lambda: fixture.count >= 8
                  and fixture.auto_failure_body_verified and fixture.auto_failure_sent == 1)
    base.require(fixture.count >= 8, 'auto failure task did not produce its member provider request')
    base.require(fixture.auto_failure_body_verified and fixture.auto_failure_sent == 1,
                 'eighth request did not match the failure contract or 503 count')
    failure_expected_revision = int(auto_failure_task_revision) + 2
    blocked_query = ("return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result"
                     "&&x.result.tasks.some(t=>t.id==" + json.dumps(auto_failure_task_id)
                     + "&&t.status==='blocked'&&t.owner_member_id===null));")
    if not ui.js(blocked_query):
        ui.click('#settings-team-refresh')
    base.wait_for('auto failure task blocked state reloaded', lambda: ui.js(blocked_query))
    base.wait_for('auto failure failed completion activity event', lambda: ui.js(
        "return window.smokeObservations.teamActivityHook===true"
        "&&window.smokeObservations.teamActivity.some(x=>x.kind==='completion'&&x.status==='failed'"
        "&&x.task_status==='blocked'&&x.task_id===" + json.dumps(auto_failure_task_id) + ");"))
    base.wait_for('auto failure leader completion notice provider request', lambda: (
        fixture.count == 9 and fixture.auto_failure_completion_body_verified))
    base.require(fixture.auto_failure_completion_body_verified,
                 'auto failure did not produce a verified read-only leader completion request')
    completion_reads_before_failure = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
    ui.click('#settings-team-completion-refresh')
    base.wait_for('auto failure completion list read', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length>"
        + str(completion_reads_before_failure)
        + "&&window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result)"
        ".at(-1).result.some(r=>r.task_id===" + json.dumps(auto_failure_task_id) + ");"))
    failure_team_get_before_settle = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result"
        "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_failure_task_id) + "));")
    failure_completion_before_settle = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find("
        "x=>x.method==='team.completion.list'&&x.result);")
    failure_completion_row_before_settle = ui.js(
        "return ([...window.smokeObservations.rpc].reverse().find("
        "x=>x.method==='team.completion.list'&&x.result)?.result||[])"
        ".find(r=>r.task_id===" + json.dumps(auto_failure_task_id) + ");")
    failure_run_id = ui.js(
        "return window.smokeObservations.teamActivity.filter(x=>x.kind==='dispatch'"
        "&&x.task_id===" + json.dumps(auto_failure_task_id) + ")[0]?.run_id;")
    failure_dispatch_id = ui.js(
        "return window.smokeObservations.teamActivity.filter(x=>x.kind==='dispatch'"
        "&&x.task_id===" + json.dumps(auto_failure_task_id) + ")[0]?.dispatch_id;")
    base.require(isinstance(failure_team_get_before_settle, dict)
                 and isinstance(failure_completion_before_settle, dict)
                 and isinstance(failure_completion_row_before_settle, dict)
                 and isinstance(failure_completion_row_before_settle.get('id'), str)
                 and isinstance(failure_run_id, str) and bool(failure_run_id)
                 and isinstance(failure_dispatch_id, str) and bool(failure_dispatch_id),
                 'auto failure raw RPC/activity evidence capture missing')
    ui.check('auto failure task is blocked, unowned and has one failed completion row', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const success=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result)?.result||[];
              const row=rows.find(r=>r.task_id===id);
              const failed=rows.filter(r=>r.task_id===id);
              const earlier=rows.find(r=>r.task_id===success);
              const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')].find(x=>x.dataset.taskId===id);
              const list=document.querySelector('#settings-team-completion-list').textContent;
              const event=document.querySelector('#settings-team-activity-event').textContent;
              return !!task && task.status==='blocked' && task.owner_member_id===null
                && task.revision===""" + str(failure_expected_revision) + """
                && !!row && row.status==='failed' && row.member_id===member
                && row.notice_input_id===row.id
                && row.summary==='member run failed'
                && row.error_kind==='http' && row.error_code==='http_status'
                && failed.length===1
                && !!earlier && earlier.status==='completed' && earlier.summary===""" + json.dumps(base.AUTO_FINAL) + """
                && !!card && card.textContent.includes('阻塞') && card.textContent.includes('owner：未指定')
                && list.includes('失败') && list.includes('member run failed')
                && list.includes('通知入队登记') && list.includes('仅证明通知已保存并排队')
                && list.includes('error kind：http') && list.includes('code：http_status')
                && event.includes('kind=completion') && event.includes('status=failed');
            })()""")
    ui.check('auto failure activity has one dispatch and one failed completion', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return window.smokeObservations.teamActivityHook===true
                && dispatch.length===1 && dispatch[0].status==='running'
                && dispatch[0].task_id===id && dispatch[0].member_id===member
                && completion.length===1 && completion[0].status==='failed'
                && completion[0].task_status==='blocked'
                && completion[0].task_id===id && completion[0].run_id===dispatch[0].run_id
                && completion[0].member_id===member
                && completion[0].dispatch_id===dispatch[0].dispatch_id;
            })()""")
    ui.check('auto failure completion is bound in team.get activity with no active run', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const success=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const run=""" + json.dumps(failure_run_id) + """;
              const dispatchId=""" + json.dumps(failure_dispatch_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const activity=get?.result?.activity||{};
              const recent=Array.isArray(activity.recent_completions)?activity.recent_completions:[];
              const row=recent.find(r=>r.task_id===id);
              const earlier=recent.find(r=>r.task_id===success);
              const rows=[...window.smokeObservations.rpc].reverse().find(
                x=>x.method==='team.completion.list'&&x.result)?.result||[];
              const completionRow=rows.find(r=>r.task_id===id);
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return !!task && task.status==='blocked' && task.owner_member_id===null
                && Array.isArray(activity.active_dispatches) && activity.active_dispatches.length===0
                && Array.isArray(activity.active_runs) && activity.active_runs.length===0
                && recent.length===2 && !!row && row.status==='failed'
                && row.member_id===member && row.task_id===id && row.run_id===run
                && !!earlier && earlier.status==='completed'
                && !!completionRow && completionRow.run_id===run && completionRow.member_id===member
                && completionRow.task_id===id
                && dispatch.length===1 && dispatch[0].run_id===run
                && row.run_id===dispatch[0].run_id
                && dispatch[0].dispatch_id===dispatchId
                && completion.length===1 && completion[0].run_id===run
                && completion[0].dispatch_id===dispatchId
                && completion[0].task_status==='blocked'
                && document.querySelector('#settings-team-activity-completions').textContent.includes('member run failed');
            })()""")
    time.sleep(0.9)
    with fixture.lock:
        base.require(fixture.count == 9 and fixture.auto_failure_body_verified
                     and fixture.auto_failure_sent == 1
                     and fixture.auto_failure_completion_body_verified,
                     'auto failure task redispatched or its member/leader completion requests changed')
    team_reads_before_settle = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result).length;")
    ui.click('#settings-team-refresh')
    base.wait_for('auto failure task remains blocked after settle', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result).length>"
        + str(team_reads_before_settle)
        + "&&window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result)"
        ".at(-1).result.tasks.some(t=>t.id===" + json.dumps(auto_failure_task_id)
        + "&&t.status==='blocked'&&t.owner_member_id===null&&t.revision==="
        + str(failure_expected_revision) + ");"))
    failure_team_get_after_settle = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result"
        "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_failure_task_id) + "));")
    # Explicitly refresh completion.list once more after settle: a
    # duplicate persisted finalize would surface as a second row or a
    # changed completion id here.
    completion_reads_before_settle = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
    ui.click('#settings-team-completion-refresh')
    base.wait_for('auto failure completion list refreshed after settle', lambda: ui.js(
        "const calls=window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result);"
        "return calls.length>" + str(completion_reads_before_settle)
        + "&&calls.at(-1).result.filter(r=>r.task_id===" + json.dumps(auto_failure_task_id) + ").length===1;"))
    failure_completion_after_settle = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find("
        "x=>x.method==='team.completion.list'&&x.result);")
    failure_claim_next_after = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length;")
    failure_member_invoke_after = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length;")
    base.require(isinstance(failure_team_get_after_settle, dict)
                 and isinstance(failure_completion_after_settle, dict),
                 'auto failure settle raw evidence capture missing')
    base.require(failure_claim_next_after == failure_claim_next_before,
                 'auto failure scenario triggered a new team.task.claim_next call')
    base.require(failure_member_invoke_after == failure_member_invoke_before,
                 'auto failure scenario triggered a team.member.invoke call')
    with fixture.lock:
        base.require(fixture.count == 9 and fixture.auto_failure_sent == 1
                     and fixture.auto_failure_completion_body_verified,
                     'auto failure settle refresh caused a new provider request')
    ui.check('auto failure has exactly one persisted failed completion after settle', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const success=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const run=""" + json.dumps(failure_run_id) + """;
              const dispatchId=""" + json.dumps(failure_dispatch_id) + """;
              const rowId=""" + json.dumps(failure_completion_row_before_settle['id']) + """;
              const claimBefore=""" + str(failure_claim_next_before) + """;
              const calls=window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result);
              const rows=calls.at(-1).result;
              const failed=rows.filter(r=>r.task_id===id);
              const earlier=rows.filter(r=>r.task_id===success);
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const activity=get?.result?.activity||{};
              const recent=Array.isArray(activity.recent_completions)?activity.recent_completions:[];
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              const claims=window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length;
              return window.smokeObservations.teamActivityHook===true
                && rows.length===2 && failed.length===1 && earlier.length===1
                && failed[0].id===rowId && failed[0].run_id===run
                && failed[0].member_id===member && failed[0].task_id===id
                && failed[0].status==='failed' && failed[0].summary==='member run failed'
                && failed[0].error_kind==='http' && failed[0].error_code==='http_status'
                && earlier[0].status==='completed'
                && recent.length===2 && recent.filter(r=>r.task_id===id).length===1
                && recent.some(r=>r.task_id===id&&r.run_id===run)
                && !!task && task.status==='blocked' && task.owner_member_id===null
                && task.revision===""" + str(failure_expected_revision) + """
                && Array.isArray(activity.active_dispatches) && activity.active_dispatches.length===0
                && Array.isArray(activity.active_runs) && activity.active_runs.length===0
                && dispatch.length===1 && completion.length===1
                && dispatch[0].run_id===run && dispatch[0].dispatch_id===dispatchId
                && failed[0].run_id===dispatch[0].run_id
                && completion[0].run_id===run && completion[0].dispatch_id===dispatchId
                && claims===claimBefore;
            })()""")
    return (failure_expected_revision, failure_run_id, failure_dispatch_id,
            failure_team_get_before_settle, failure_completion_before_settle, failure_completion_row_before_settle,
            failure_team_get_after_settle, failure_completion_after_settle)


def exercise_auto_terminal_journey(
    ui: Browser,
    output: Path,
    api: Api,
    scope: dict[str, str],
    fixture: base.Fixture,
    expected_requests: int,
    *,
    read_fixture_team_member: Callable[..., dict[str, Any]],
    check_team_queue_task: Callable[..., dict[str, Any]],
    capture_narrow_team_cards: Callable[
        [dict[str, Any], list[tuple[str, str, str, str, str]]], tuple[dict[str, Any], list[str]]
    ],
    count: Callable[[int, str, int], None],
) -> tuple[dict[str, Any], str, int]:
    """Read both automatic terminals, persist evidence, and hand off the shared member and POST baseline."""
    report = ui.report
    boundaries = report['boundaries']
    auto_evidence_ref = str((output / 'team-auto-evidence.json').relative_to(base.ROOT))
    base.require(ui.js("return window.smokeObservations.teamActivityHook===true"),
                 'team.activity JSON observer is unavailable')
    # Real auto-dispatch terminal loop: the coordinator must admit this
    # unblocked auto task, issue the sixth (member) Provider request with
    # member persona + task input and no tool data, followed by the seventh
    # (leader completion notice), then atomically move
    # the task to completed/owner NULL and publish one additive
    # task_status=completed activity frame.
    auto_member, auto_member_id, auto_member_view = exercise_auto_terminal_member(
        api, scope, report, fixture, expected_requests, read_fixture_team_member)

    with fixture.lock:
        fixture.auto_member_context = base.AUTO_MEMBER_CONTEXT
        fixture.auto_task_input = base.AUTO_TASK_SUBJECT + "\n\n" + base.AUTO_TASK_DESCRIPTION
    report['stage'] = 'save the first ready auto task in the isolated Core fixture'
    success_admission = save_ready_auto_task(
        ui, api, scope, check_team_queue_task, auto_member,
        'ready auto task saves unowned and reads back by id in the Team queue',
        base.AUTO_TASK_SUBJECT, base.AUTO_TASK_DESCRIPTION, auto_member_view['tasks'],
        terminal_status='completed', terminal_label='已完成')
    auto_success_task_save = success_admission['task_save_rpc']
    auto_task = auto_success_task_save['result']
    auto_task_id, auto_task_revision = auto_task['id'], auto_task['revision']
    report['auto_terminal_admission'] = success_admission

    (expected_revision, auto_success_counts, auto_success_run_id,
     auto_success_team_get, auto_success_completion_list) = exercise_auto_success_readback(
        ui, fixture, auto_member_id, auto_task_id, auto_task_revision, auto_success_task_save)
    ui.navigate_panel('#settings-team-tasks-details')
    ui.js("document.querySelector('#settings-team-tasks-details').open=true;"
          "document.querySelector('#settings-team-activity-details').open=true;"
          "document.querySelector('#settings-team-tasks-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-team-auto-terminal-task', 1440, 1000, verify=False)
    ui.navigate_panel('#settings-team-activity-details')
    ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-team-auto-terminal', 1440, 1000, verify=False)

    (auto_success_task_after, auto_success_completion_row,
     report['auto_terminal_narrow']) = check_narrow_team_terminal_cards(
        api, scope, capture_narrow_team_cards,
        'narrow-dialog-team-auto-terminal', auto_success_team_get, auto_success_completion_list,
        task_id=auto_task_id, run_id=auto_success_run_id, task_label='已完成')
    time.sleep(0.2)
    expected_requests = 7
    count(7, 'auto terminal member and leader completion exactly seven POST and one GET', 1)
    auto_events = ui.js(
        "return window.smokeObservations.teamActivity.filter(x=>x.task_id==="
        + json.dumps(auto_task_id) + ");")
    with fixture.lock:
        auto_success_model_requests = fixture.count
        auto_success_probes = fixture.probes
    base.require(auto_success_model_requests == 7 and auto_success_probes == 1,
                 'auto terminal fixture counters changed')
    auto_success_completion_event = next(
        event for event in auto_events if event['kind'] == 'completion')
    report['auto_terminal'] = {
        'member': base.AUTO_MEMBER_NAME, 'member_id': auto_member_id,
        'task_id': auto_task_id,
        'task_status': auto_success_task_after['status'],
        'owner_member_id': auto_success_task_after['owner_member_id'],
        'task_revision_initial': auto_task_revision,
        'task_revision_final': auto_success_task_after['revision'],
        'revision_delta': int(auto_success_task_after['revision']) - int(auto_task_revision),
        'completion_status': auto_success_completion_row['status'],
        'completion_id': auto_success_completion_row['id'],
        'notice_input_id': auto_success_completion_row.get('notice_input_id'),
        'completion_notice': {
          'provider_request': 7,
          'status': 'completed',
          'summary': base.AUTO_FINAL,
          'read_only_registry': fixture.auto_completion_body_verified,
          'leader_response': base.AUTO_COMPLETION_LEADER_FINAL,
        },
        'activity_task_status': auto_success_completion_event['task_status'],
        'events': auto_events,
        'model_requests': auto_success_model_requests,
        'probes': auto_success_probes,
        'dispatch_events': auto_success_counts['dispatch'],
        'completion_events': auto_success_counts['completion'],
        'completion_rows': auto_success_counts['completion_rows'],
        'completion_list_rows_total': auto_success_counts['total_rows'],
        'claim_next_calls_before_failure': auto_success_counts['claim_next'],
        'member_invoke_calls': auto_success_counts['member_invoke'],
        'duplicate_dispatch': not (auto_success_counts['dispatch'] == 1
                                   and auto_success_counts['completion'] == 1
                                   and auto_success_counts['completion_rows'] == 1),
        'evidence': auto_evidence_ref,
        'boundaries': boundaries,
    }
    # Arm the same member's second task before saving; request eight gets one 503.
    with fixture.lock:
        fixture.auto_failure_task_input = base.AUTO_FAILURE_TASK_INPUT
    # Keep the before/after counters for the existing failure terminal evidence.
    failure_claim_next_before = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length;")
    failure_member_invoke_before = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length;")
    base.require(isinstance(failure_claim_next_before, int)
                 and isinstance(failure_member_invoke_before, int),
                 'auto failure RPC baseline counters missing')
    report['stage'] = 'save the second ready auto task in the isolated 503 fixture'
    failure_admission = save_ready_auto_task(
        ui, api, scope, check_team_queue_task, auto_member,
        '503 auto task saves unowned and reads back by id in the Team queue',
        base.AUTO_FAILURE_TASK_SUBJECT, base.AUTO_FAILURE_TASK_DESCRIPTION,
        auto_success_team_get['result']['tasks'], terminal_status='blocked', terminal_label='阻塞')
    auto_failure_task_save = failure_admission['task_save_rpc']
    auto_failure_task = auto_failure_task_save['result']
    auto_failure_task_id, auto_failure_task_revision = auto_failure_task['id'], auto_failure_task['revision']
    report['auto_failure_admission'] = failure_admission
    (failure_expected_revision, failure_run_id, failure_dispatch_id,
     failure_team_get_before_settle, failure_completion_before_settle, failure_completion_row_before_settle,
     failure_team_get_after_settle, failure_completion_after_settle) = exercise_auto_failure_readback(
        ui, fixture, auto_failure_task_id, auto_failure_task_revision, auto_task_id, auto_member_id,
        failure_claim_next_before, failure_member_invoke_before)
    ui.navigate_panel('#settings-team-tasks-details')
    ui.js("document.querySelector('#settings-team-tasks-details').open=true;"
          "document.querySelector('#settings-team-activity-details').open=true;"
          "document.querySelector('#settings-team-tasks-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.check('desktop auto failure task completion and activity have no horizontal overflow', """(() => {
              const details=document.querySelector('#settings-team-activity-details');
              const tasks=document.querySelector('#settings-team-tasks-details');
              return details.scrollWidth<=details.clientWidth+1 && tasks.scrollWidth<=tasks.clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1
                && tasks.textContent.includes(""" + json.dumps(base.AUTO_FAILURE_TASK_SUBJECT) + """)
                && document.querySelector('#settings-team-completion-list').textContent.includes('error kind：http')
                && document.querySelector('#settings-team-activity-event').textContent.includes('status=failed');
            })()""")
    ui.snapshot(output, 'desktop-dialog-team-auto-failure-task', 1440, 1000, verify=False)
    ui.navigate_panel('#settings-team-activity-details')
    ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-team-auto-failure', 1440, 1000, verify=False)
    ui.navigate_panel('#settings-team-completion-list')
    ui.js("document.querySelector('#settings-team-completion-list').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-team-auto-failure-completion', 1440, 1000, verify=False)
    _, _, report['auto_failure_narrow'] = check_narrow_team_terminal_cards(
        api, scope, capture_narrow_team_cards,
        'narrow-dialog-team-auto-failure', failure_team_get_after_settle, failure_completion_after_settle,
        task_id=auto_failure_task_id, run_id=failure_run_id, task_label='阻塞')
    time.sleep(0.2)
    expected_requests = 9
    count(9, 'auto failure member and both completion notices exactly nine POST and one GET', 1)
    with fixture.lock:
        base.require(fixture.auto_failure_sent == 1 and fixture.auto_failure_body_verified
                     and fixture.rejected == 0 and fixture.errors == 0
                     and fixture.probe_rejected == 0,
                     'auto failure fixture counters or expected 503 changed')
    auto_failure_events = ui.js(
        "return window.smokeObservations.teamActivity.filter(x=>x.task_id==="
        + json.dumps(auto_failure_task_id) + ");")
    auto_failure_counts = ui.js("""return (() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(
                x=>x.method==='team.completion.list'&&x.result)?.result||[];
              return {dispatch:events.filter(x=>x.kind==='dispatch').length,
                completion:events.filter(x=>x.kind==='completion').length,
                completion_rows:rows.filter(r=>r.task_id===id).length,
                total_rows:rows.length,
                claim_next:window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length,
                member_invoke:window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length};
            })()""")
    with fixture.lock:
        auto_failure_model_requests = fixture.count
        auto_failure_probes = fixture.probes
        auto_failure_sent = fixture.auto_failure_sent
        auto_failure_body_verified = fixture.auto_failure_body_verified
        auto_failure_completion_body_verified = fixture.auto_failure_completion_body_verified
    base.require(isinstance(auto_failure_counts, dict)
                 and auto_failure_counts.get('dispatch') == 1
                 and auto_failure_counts.get('completion') == 1
                 and auto_failure_counts.get('completion_rows') == 1
                 and auto_failure_counts.get('total_rows') == 2
                 and auto_failure_counts.get('claim_next') == failure_claim_next_before
                 and auto_failure_counts.get('member_invoke') == failure_member_invoke_before
                 and auto_failure_model_requests == 9
                 and auto_failure_probes == 1
                 and auto_failure_sent == 1 and auto_failure_body_verified is True
                 and auto_failure_completion_body_verified is True,
                 'auto failure observed counters differ from one failed completion')
    completion_rows_before_settle = len(failure_completion_before_settle['result'])
    auto_rpc_summary = ui.js("""return {
              member_invoke:window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length,
              claim_next:window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length,
              task_save:window.smokeObservations.rpc.filter(x=>x.method==='team.task.save').length,
              completion_list:window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length,
              member_create:window.smokeObservations.rpc.filter(x=>x.method==='team.member.create'&&x.result).length
            };""")
    base.require(isinstance(auto_rpc_summary, dict)
                 and auto_rpc_summary.get('member_invoke') == failure_member_invoke_before
                 and auto_rpc_summary.get('member_invoke') == auto_failure_counts['member_invoke']
                 and auto_rpc_summary.get('claim_next') == failure_claim_next_before
                 and auto_rpc_summary.get('claim_next') == auto_failure_counts['claim_next'],
                 'auto raw RPC summary counters changed')
    auto_evidence = {
        'format': 'team-auto-evidence-v1',
        'scope': 'auto success terminal + expected-provider-503 failure terminal',
        'captured_before': ('plugin restart / observe() reset; this artifact, not the '
                            'final report summary, is the raw early-scenario evidence'),
        'boundaries': boundaries,
        'rpc_summary': auto_rpc_summary,
        'success': {
            'member_name': base.AUTO_MEMBER_NAME,
            'member_id': auto_member_id,
            'task_subject': base.AUTO_TASK_SUBJECT,
            'task_id': auto_task_id,
            'task_revision_initial': auto_task_revision,
            'task_revision_final': expected_revision,
            'completion_status': 'completed',
            'task_save_rpc': auto_success_task_save,
            'team_get_rpc': auto_success_team_get,
            'completion_list_rpc': auto_success_completion_list,
            'completion_notice': {
                'provider_request': 7,
                'notice_input_id': auto_success_completion_row.get('notice_input_id'),
                'read_only_registry': fixture.auto_completion_body_verified,
                'leader_response': base.AUTO_COMPLETION_LEADER_FINAL,
            },
            'team_activity': auto_events,
        },
        'failure': {
            'member_name': base.AUTO_MEMBER_NAME,
            'member_id': auto_member_id,
            'task_subject': base.AUTO_FAILURE_TASK_SUBJECT,
            'task_id': auto_failure_task_id,
            'task_revision_initial': auto_failure_task_revision,
            'task_revision_final': failure_expected_revision,
            'expected_http_status': 503,
            'auto_failure_sent': auto_failure_sent,
            'auto_failure_body_verified': auto_failure_body_verified,
            'completion_id': failure_completion_row_before_settle['id'],
            'notice_input_id': failure_completion_row_before_settle.get('notice_input_id'),
            'completion_notice': {
                'provider_request': 9,
                'read_only_registry': auto_failure_completion_body_verified,
                'leader_response': base.AUTO_FAILURE_COMPLETION_LEADER_FINAL,
            },
            'completion_run_id': failure_run_id,
            'dispatch_id': failure_dispatch_id,
            'task_save_rpc': auto_failure_task_save,
            'team_get_before_settle_rpc': failure_team_get_before_settle,
            'team_get_after_settle_rpc': failure_team_get_after_settle,
            'completion_list_before_settle_rpc': failure_completion_before_settle,
            'completion_list_after_settle_rpc': failure_completion_after_settle,
            'team_activity': auto_failure_events,
        },
    }
    evidence_path = output / 'team-auto-evidence.json'
    evidence_path.write_text(
        json.dumps(auto_evidence, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    base.require(evidence_path.is_file() and evidence_path.stat().st_size > 0,
                 'auto evidence artifact was not persisted before plugin restart')
    persisted = json.loads(evidence_path.read_text(encoding='utf-8'))
    persisted_failure_rows = persisted['failure']['completion_list_after_settle_rpc']['result']
    persisted_failure_activity = persisted['failure']['team_get_after_settle_rpc']['result']['activity']
    persisted_success_row = next(
        row for row in persisted['success']['completion_list_rpc']['result']
        if row['task_id'] == auto_task_id)
    persisted_failure_before_row = next(
        row for row in persisted['failure']['completion_list_before_settle_rpc']['result']
        if row['task_id'] == auto_failure_task_id)
    persisted_failure_after_row = next(
        row for row in persisted_failure_rows if row['task_id'] == auto_failure_task_id)
    persisted_failure_task = next(
        task for task in persisted['failure']['team_get_after_settle_rpc']['result']['tasks']
        if task['id'] == auto_failure_task_id)
    persisted_failure_completion_event = next(
        event for event in persisted['failure']['team_activity']
        if event['kind'] == 'completion')
    persisted_success_task = next(
        task for task in persisted['success']['team_get_rpc']['result']['tasks']
        if task['id'] == auto_task_id)
    base.require(persisted.get('format') == 'team-auto-evidence-v1'
                 and persisted['success']['task_save_rpc']['result']['id'] == auto_task_id
                 and any(t.get('id') == auto_task_id
                         for t in persisted['success']['team_get_rpc']['result']['tasks'])
                 and persisted['failure']['task_save_rpc']['result']['id'] == auto_failure_task_id
                 and persisted['failure']['task_save_rpc']['result']['status'] == 'pending'
                 and persisted['failure']['task_save_rpc']['result']['owner_member_id'] is None
                 and persisted_success_task['status'] == 'completed'
                 and persisted_success_task['owner_member_id'] is None
                 and persisted_success_task['revision'] == expected_revision
                 and persisted_success_row['member_id'] == auto_member_id
                 and persisted_success_row['run_id'] == auto_success_run_id
                 and persisted_success_row['status'] == 'completed'
                 and persisted_success_row['notice_input_id'] == persisted_success_row['id']
                 and persisted['success']['completion_notice']['notice_input_id'] == persisted_success_row['id']
                 and persisted_failure_before_row['id'] == persisted_failure_after_row['id']
                 and persisted_failure_before_row['run_id'] == persisted_failure_after_row['run_id']
                 and persisted_failure_after_row['member_id'] == auto_member_id
                 and persisted_failure_after_row['run_id'] == failure_run_id
                 and persisted_failure_after_row['status'] == 'failed'
                 and persisted_failure_after_row['notice_input_id'] == persisted_failure_after_row['id']
                 and persisted['failure']['notice_input_id'] == persisted_failure_after_row['id']
                 and persisted_failure_task['status'] == 'blocked'
                 and persisted_failure_task['owner_member_id'] is None
                 and persisted_failure_task['revision'] == failure_expected_revision
                 and persisted_failure_completion_event['dispatch_id'] == failure_dispatch_id
                 and persisted_failure_completion_event['run_id'] == failure_run_id
                 and persisted_failure_completion_event['task_id'] == auto_failure_task_id
                 and persisted_failure_completion_event['member_id'] == auto_member_id
                 and persisted_failure_completion_event['task_status'] == 'blocked'
                 and persisted['rpc_summary']['member_invoke'] == failure_member_invoke_before
                 and persisted['rpc_summary']['member_invoke'] == auto_failure_counts['member_invoke']
                 and persisted['rpc_summary']['claim_next'] == failure_claim_next_before
                 and persisted['rpc_summary']['claim_next'] == auto_failure_counts['claim_next']
                 and persisted_failure_activity['active_dispatches'] == []
                 and persisted_failure_activity['active_runs'] == []
                 and len(persisted_failure_activity['recent_completions']) == 2,
                 'auto evidence artifact does not contain the raw success/failure observations')
    report['auto_evidence'] = auto_evidence_ref
    report['auto_evidence_bytes'] = evidence_path.stat().st_size
    report['auto_failure'] = {
        'member': base.AUTO_MEMBER_NAME, 'member_id': auto_member_id,
        'task_id': auto_failure_task_id,
        'task_status': persisted_failure_task['status'],
        'owner_member_id': persisted_failure_task['owner_member_id'],
        'task_revision_initial': auto_failure_task_revision,
        'task_revision_final': persisted_failure_task['revision'],
        'revision_delta': int(persisted_failure_task['revision']) - int(auto_failure_task_revision),
        'completion_status': persisted_failure_after_row['status'],
        'activity_task_status': persisted_failure_completion_event['task_status'],
        'completion_id': persisted_failure_after_row['id'],
        'notice_input_id': persisted_failure_after_row.get('notice_input_id'),
        'completion_notice': {
          'provider_request': 9,
          'status': 'failed',
          'summary': persisted_failure_after_row['summary'],
          'read_only_registry': auto_failure_completion_body_verified,
          'leader_response': base.AUTO_FAILURE_COMPLETION_LEADER_FINAL,
        },
        'completion_run_id': failure_run_id,
        'completion_dispatch_id': failure_dispatch_id,
        'completion_summary': persisted_failure_after_row['summary'],
        'completion_error_kind': persisted_failure_after_row['error_kind'],
        'completion_error_code': persisted_failure_after_row['error_code'],
        'expected_http_status': base.AUTO_FAILURE_HTTP_STATUS,
        'auto_failure_sent': auto_failure_sent,
        'auto_failure_body_verified': auto_failure_body_verified,
        'events': auto_failure_events,
        'dispatch_events': auto_failure_counts['dispatch'],
        'completion_events': auto_failure_counts['completion'],
        'completion_rows': auto_failure_counts['completion_rows'],
        'completion_list_rows_before_settle': completion_rows_before_settle,
        'completion_list_rows_after_settle': auto_failure_counts['total_rows'],
        'no_duplicate_persisted_completion': (auto_failure_counts['completion_rows'] == 1
                                              and completion_rows_before_settle == 2),
        'claim_next_calls_before': failure_claim_next_before,
        'claim_next_calls_after': auto_failure_counts['claim_next'],
        'claim_next_delta': auto_failure_counts['claim_next'] - failure_claim_next_before,
        'member_invoke_calls_before': failure_member_invoke_before,
        'member_invoke_calls_after': auto_failure_counts['member_invoke'],
        'member_invoke_delta': auto_failure_counts['member_invoke'] - failure_member_invoke_before,
        'provider_requests_after_settle': auto_failure_model_requests,
        'model_requests': auto_failure_model_requests,
        'probes': auto_failure_probes,
        'duplicate_dispatch': not (auto_failure_counts['dispatch'] == 1
                                   and auto_failure_counts['completion'] == 1
                                   and auto_failure_counts['completion_rows'] == 1),
        'evidence': auto_evidence_ref,
        'boundaries': boundaries,
    }
    base.require(
        report['auto_terminal']['completion_id'] == report['auto_terminal']['notice_input_id']
        and report['auto_terminal']['completion_notice']['provider_request'] == 7
        and report['auto_failure']['completion_id'] == report['auto_failure']['notice_input_id']
        and report['auto_failure']['completion_notice']['provider_request'] == 9
        and report['auto_failure']['completion_notice']['read_only_registry'] is True,
        'main report does not bind both completion IDs, notice inputs and request stages')
    return auto_member, auto_member_id, expected_requests
