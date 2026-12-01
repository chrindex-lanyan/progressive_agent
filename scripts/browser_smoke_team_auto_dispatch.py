"""Default browser smoke checks for the Team auto-dispatch journey."""

import json
import time
from uuid import uuid4

import browser_smoke as base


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
