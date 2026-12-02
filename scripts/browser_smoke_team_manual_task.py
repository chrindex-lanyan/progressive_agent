"""Default browser journey for an explicitly invoked manual Team task."""

import json

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_settings_438


def exercise_manual_task(ui, output, fixture, api, prepared_team, raw_rpc, read_fixture_team_member,
                         check_team_queue_task, count, expected_requests, expected_probes, *, after_ingress_restart):
    """Prepare, invoke and observe one task in the Team established by message wake."""
    report = ui.report
    session_id = prepared_team['session_id']
    scope = {'session_id': session_id}
    team_id = prepared_team['team']['id']
    leader_id = prepared_team['leader']['id']
    report['stage'] = 'manual task: prepare a dedicated member in the isolated Core fixture'
    base.require(ui.js("return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;")
                 == session_id, 'manual task member preparation lost the wake session')
    with fixture.lock:
        manual_counts = (fixture.count, fixture.attempts, fixture.probes)
    manual_before = api.rpc('team.get', scope)
    base.require(manual_before['session_id'] == session_id and manual_before['team']
                 and manual_before['team']['id'] == team_id
                 and manual_before['leader']['id'] == leader_id
                 and manual_before['capabilities']['task_invoke'] is True,
                 'manual task member must stay in the prepared team with task invoke available')

    def read_manual_work():
        state = api.rpc('session.state', scope)
        base.require(state['session']['id'] == session_id and state['active_run_id'] is None,
                     'manual task member preparation requires the settled wake session')
        return (state['inputs'], state['runs'], api.rpc('team.message.list', {**scope, 'limit': 100}),
                api.rpc('team.completion.list', {**scope, 'limit': 50}))

    manual_work_before = read_manual_work()
    manual_member_context = 'Smoke task-linked manual member; one canonical single-turn reply.'
    manual_spec = {'name': 'Browser manual task member', 'context': manual_member_context}
    manual_member = api.rpc('team.member.create', {**scope, **manual_spec})
    manual_member_id = manual_member['id']
    manual_team = read_fixture_team_member('manual task fixture member is active and idle in the read-only Team panel',
                                           session_id, manual_member_id, manual_spec, idle=True)
    manual_members = api.rpc('team.member.list', scope)
    manual_activity = manual_team['activity']
    other_activity = [row for row in manual_activity['members'] if row['member_id'] != manual_member_id]
    base.require(manual_member['revision'] == 0 and manual_team['members'] == manual_members
                 and [m for m in manual_members if m['id'] == manual_member_id] == [manual_member]
                 and [m for m in manual_members if m['id'] != manual_member_id] == manual_before['members']
                 and manual_team['team'] == dict(manual_before['team'], revision=manual_before['team']['revision'] + 1)
                 and manual_team['leader'] == manual_before['leader'] and manual_team['tasks'] == manual_before['tasks']
                 and dict(manual_activity, members=other_activity) == manual_before['activity'],
                 'manual task member preparation changed more than the single idle member and Team revision')
    base.require(read_manual_work() == manual_work_before,
                 'manual task member preparation changed messages, inputs, runs or completions')
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.probes) == manual_counts,
                     'manual task member preparation contacted the model or probe')
    count(expected_requests, 'manual task member creation performs no Provider request', expected_probes)
    report['manual_task_member'] = {**scope, 'team_id': team_id, 'leader_id': leader_id,
                                    'member_id': manual_member_id, 'member_revision': manual_member['revision'],
                                    'team_revision': manual_team['team']['revision'],
                                    'after_ingress_restart': after_ingress_restart}

    report['stage'] = 'manual task: save one owned task in the isolated Core fixture'
    manual_subject = 'Browser manual task'
    manual_description = '  Keep canonical whitespace  '
    manual_input = manual_subject + '\n\n' + manual_description
    # Admission alone reserves the task; Core defaults to manual and tools off.
    manual_task_spec = {'subject': manual_subject, 'description': manual_description,
                        'status': 'in_progress', 'owner_member_id': manual_member_id}
    manual_task = api.rpc('team.task.save', {**scope, 'task': manual_task_spec})
    manual_task_id, manual_task_revision = manual_task['id'], manual_task['revision']
    admitted_team = check_team_queue_task('manual owned task is in progress in the read-only Team queue',
                                         session_id, manual_task,
                                         dict(manual_task_spec, team_id=team_id, assignment_mode='manual',
                                              tools=False, blocked_by=[], write_scopes=[], priority=0, revision=0),
                                         '进行中')
    admitted_tasks = api.rpc('team.task.list', scope)
    base.require([task for task in admitted_tasks if task['id'] == manual_task_id] == [manual_task]
                 and [task for task in admitted_tasks if task['id'] != manual_task_id] == manual_team['tasks']
                 and admitted_team == dict(manual_team, tasks=admitted_tasks,
                                           team=dict(manual_team['team'], revision=manual_team['team']['revision'] + 1)),
                 'manual task admission changed more than the single task and Team revision')
    base.require(read_manual_work() == manual_work_before,
                 'manual task admission changed messages, inputs, runs or completions')
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.probes) == manual_counts,
                     'manual task admission contacted the model or probe')
    count(expected_requests, 'manual task admission performs no Provider request', expected_probes)
    report['manual_task_admission'] = {**scope, 'team_id': team_id, 'member_id': manual_member_id,
                                       'task_id': manual_task_id, 'task_revision': manual_task_revision,
                                       'team_revision': admitted_team['team']['revision'],
                                       'assignment_mode': manual_task['assignment_mode'], 'status': manual_task['status'],
                                       'canonical_input': manual_input, 'tools': manual_task['tools'],
                                       'after_ingress_restart': after_ingress_restart}

    report['stage'] = 'invoke the admitted manual task once in the isolated Core fixture'
    base.require(ui.js("return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;")
                 == session_id and api.rpc('team.get', scope) == admitted_team,
                 'manual task, revision, member or selected Team changed before invocation')
    manual_call_mark = ui.js('return window.smokeObservations.rpc.length;')
    with fixture.lock:
        fixture.manual_task_input = manual_input
        fixture.manual_member_context = manual_member_context
        fixture.manual_task_id = manual_task_id
        fixture.manual_member_id = manual_member_id
    manual_call = api.rpc('team.member.invoke', {**scope, 'member_id': manual_member_id,
                                                     'task_id': manual_task_id, 'input': manual_input, 'tools': False})
    manual_run = manual_call['run']
    manual_run_id = manual_run['id']
    base.require(isinstance(manual_run_id, str) and bool(manual_run_id) and manual_call['invocation_id'] == manual_run_id
                 and manual_call['member_id'] == manual_run['member_id'] == manual_member_id
                 and manual_run['team_id'] == team_id and manual_run['task_id'] == manual_task_id
                 and manual_run['attempt'] == 1 and manual_run['dispatch_id'] is None
                 and manual_run['input'] == manual_input and manual_call['tools'] is manual_run['tools'] is False
                 and manual_call['mode'] == 'single_turn' and manual_call['outcome'] == manual_run['status'] == 'completed'
                 and manual_call['content'] == manual_run['output'] == base.MANUAL_TASK_FINAL,
                 'manual invocation did not return the scoped single-turn task run')
    with fixture.lock:
        base.require(fixture.manual_task_body_verified and fixture.rejected == fixture.errors == 0,
                     'manual task Provider body or fixture errors differ')

    ui.click(f'.team-member-observe[data-member-id="{manual_member_id}"]')
    ui.check('manual task observer reads the sole bound run and exact messages without writing', """(() => {
      const expected=""" + json.dumps({**scope, 'member_id': manual_member_id, 'task_id': manual_task_id,
                                          'run_id': manual_run_id, 'input': manual_input, 'output': base.MANUAL_TASK_FINAL}) + """;
      const calls=window.smokeObservations.rpc.slice(""" + str(manual_call_mark) + """).filter(c=>c.method.startsWith('team.'));
      const read=calls.findLast(c=>c.method==='team.member.observe'&&c.result), view=read?.result, run=view?.runs?.[0];
      const dialog=document.querySelector('#team-member-observer');
      const history=view?.history?.messages;
      const bodies=dialog?.querySelectorAll('#team-observer-history .team-observer-message');
      const cards=dialog?.querySelectorAll('#team-observer-runs > .card'), card=cards?.[0];
      const meta=card?.querySelector(':scope > p.hint');
      const visible=e=>e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible';
      return read?.http===200 && view.session_id===expected.session_id && view.member?.id===expected.member_id
        && read.params.limit===64 && !Object.hasOwn(read.params,'before_message_id') && view.history?.before_message_id===null
        && view.runs?.length===1 && run.run_id===expected.run_id && run.task_id===expected.task_id
        && run.status==='completed' && run.dispatch_id===null && view.tools?.length===0
        && dialog?.open && dialog.querySelector('#team-observer-member').value===expected.member_id
        && cards.length===1 && visible(meta) && card.querySelector('strong')?.textContent==='已完成'
        && meta.textContent==='运行：'+run.run_id+' · 任务：'+run.task_id+' · 派发：不可得'
        && history?.length===2 && bodies.length===2 && ['user','assistant'].every(role=>history.some((m,i)=>
          m.role===role && m.truncated===false && m.content===(role==='user'?expected.input:expected.output)
          && visible(bodies[i]) && bodies[i].textContent===m.content))
        && !dialog.querySelector('input,textarea,[contenteditable=true]')
        && !document.querySelector('#settings-team-invoke,#settings-team-invoke-member,#settings-team-task-invoke-select')
        && calls.every(c=>c.params?.session_id===expected.session_id && (['team.get','team.message.list'].includes(c.method)
          || (c.method==='team.member.observe' && c.params.member_id===expected.member_id)));
    })()""")
    ui.snapshot(output, 'desktop-dialog-manual-task-observer', 1440, 1000, verify=False)
    observer_size = snapshot_settings_438(
        ui, output, 'narrow-dialog-manual-task-observer', '438px manual task observer remains contained',
        '#team-member-observer[open] #team-observer-runs > .card', '#team-observer-runs',
        "target.scrollWidth<=target.clientWidth+1 && target.querySelector(':scope > p.hint')?.textContent==="
        + json.dumps('运行：' + manual_run_id + ' · 任务：' + manual_task_id + ' · 派发：不可得'))
    base.wait_for('manual task desktop viewport restored', lambda: ui.js("return window.innerWidth>1000;"))
    ui.click('#team-observer-close')
    ui.click('#settings-team-refresh')
    report['manual_task_call'] = {**scope, 'team_id': team_id, 'member_id': manual_member_id,
                                  'task_id': manual_task_id, 'task_revision_at_invoke': manual_task_revision,
                                  'run_id': manual_run_id, 'attempt': manual_run['attempt'], 'dispatch_id': None,
                                  'invocation_source': 'isolated_fixture', 'tools': manual_run['tools'],
                                  'observer_width': observer_size[0], 'observer_viewport_css_px': observer_size,
                                  'after_ingress_restart': after_ingress_restart}
    def manual_notice_ready():
        with fixture.lock:
            return fixture.manual_completion_body_verified and isinstance(
                fixture.manual_completion_notice, dict)
    base.wait_for('manual task completion produces one read-only leader request', manual_notice_ready)
    count(expected_requests + 2,
          'manual task invoke and completion wake add exactly two Provider requests',
          expected_probes)
    with fixture.lock:
        base.require(fixture.attempts == manual_counts[1] + 2, 'manual task member or leader request retried')
    expected_requests += 2
    base.wait_for('manual completion leader response rendered', lambda: ui.js(
        "return document.querySelector('#transcript-list').textContent.includes("
        + json.dumps(base.MANUAL_COMPLETION_LEADER_FINAL) + ");"))
    with fixture.lock:
        manual_notice = dict(fixture.manual_completion_notice)
    manual_completion_id = manual_notice['completion_id']
    manual_state = raw_rpc('session.state', {'session_id': session_id},
                           'smoke-manual-completion-state')
    manual_inputs = [row for row in manual_state.get('result', {}).get('inputs', [])
                     if row.get('id') == manual_completion_id]
    base.require(len(manual_inputs) == 1
                 and manual_inputs[0].get('origin') == 'team_manual_completion'
                 and isinstance(manual_inputs[0].get('consumed_by'), str),
                 'manual completion input was not consumed exactly once')
    completed_query = (
        "return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result"
        "&&x.result.tasks.some(t=>t.id===" + json.dumps(manual_task_id)
        + "&&t.status==='completed'&&t.owner_member_id===null));")
    base.wait_for('manual task completed and owner cleared in refreshed team.get', lambda: ui.js(completed_query))
    completion_reads = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
    ui.js("const details=document.querySelector('#settings-team-activity-details');details.open=true;"
          "const button=document.querySelector('#settings-team-completion-refresh');"
          "button.scrollIntoView({block:'center'});return true;")
    ui.click('#settings-team-completion-refresh')
    base.wait_for('manual task completion row loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length>"
        + str(completion_reads)
        + "&&window.smokeObservations.rpc.some(x=>x.method==='team.completion.list'&&x.result"
        "&&x.result.some(c=>c.task_id===" + json.dumps(manual_task_id) + "));"))
    ui.check('manual task completion links the independent durable notice', """(() => {
      const lists=window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result);
      const row=lists.at(-1).result.find(c=>c.task_id===""" + json.dumps(manual_task_id) + """);
      return !!row && row.status==='completed' && row.notice_input_id===""" + json.dumps(manual_completion_id) + """;
    })()""")
    ui.check('manual task revision increments once and does not retry', """(() => {
      const gets=window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result);
      const task=gets.at(-1).result.tasks.find(t=>t.id===""" + json.dumps(manual_task_id) + """);
      return !!task && task.revision===""" + str(manual_task_revision + 1) + """
        && !window.smokeObservations.rpc.slice(""" + str(manual_call_mark) + """)
          .some(x=>['team.member.invoke','team.task.save','team.task.claim_next'].includes(x.method));
    })()""")
    report['manual_task_invoke'] = {
        'capability': 'team.member.task_invoke',
        'session_id': session_id,
        'member_id': manual_member_id,
        'task_id': manual_task_id,
        'task_revision_initial': manual_task_revision,
        'task_revision_final': manual_task_revision + 1,
        'task_status': 'completed',
        'dispatch_id': None,
        'notice_input_id': manual_completion_id,
        'manual_completion_capability': 'team.manual_completion.wake',
        'manual_notice_version': 1,
        'manual_notice_origin': 'team_manual_completion',
        'provider_requests': 2,
        'member_provider_requests': 1,
        'leader_provider_requests': 1,
        'leader_read_only': True,
        'leader_input_consumed': True,
        'fresh_team_get': True,
        'canonical_input_verified': True,
        'tools': False,
        'narrow_438': observer_size[0] == 438,
        'real_provider_calls': 0,
    }
    return expected_requests
