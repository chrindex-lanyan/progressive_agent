"""Default Team activity checks against the isolated browser fixture."""

import json

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport


def exercise_idle_team_stop(ui, report, api, scope, fixture, team_model_before,
                            member_id, owned_task, edited_task, *, from_queue_claim):
    ui.navigate_panel('#settings-team-completion-refresh')
    base.require(ui.js('return window.smokeObservations.teamActivityHook===true'),
                 'team.activity JSON observer is unavailable')
    report['stage'] = 'check the idle member and its owned task before stopping'
    stop_scope = {**scope, 'member_id': member_id}
    completion_scope = {**scope, 'limit': 100}
    before_stop = api.rpc('team.get', scope)
    before_member = next(m for m in before_stop['members'] if m['id'] == member_id)
    activity_keys = ('active_dispatches', 'active_runs', 'recent_completions')
    base.require(before_member['status'] == 'active'
                 and any(m['member_id'] == member_id and m['state'] == 'idle' for m in before_stop['activity']['members'])
                 and all(before_stop['activity'][k] == [] for k in activity_keys)
                 and owned_task in before_stop['tasks'] and edited_task in before_stop['tasks']
                 and api.rpc('team.completion.list', completion_scope) == [],
                 'the fixture member must own a manual task without a run or completion')
    rpc_mark, event_mark = ui.js('const o=window.smokeObservations;return [o.rpc.length,o.teamActivity.length];')
    report['stage'] = 'stop the idle Team member once in the isolated Core fixture'
    stopped = api.rpc('team.member.stop', stop_scope)
    base.require(stopped['id'] == member_id and stopped['team_id'] == before_member['team_id']
                 and stopped['status'] == 'stopped' and stopped['revision'] == before_member['revision'] + 1,
                 'idle stop did not stop the same member at the next revision')
    # Idle Stop returns an unexecuted queue claim, not an explicit assignment.
    expected_task = (dict(owned_task, status='pending', owner_member_id=None, revision=owned_task['revision'] + 1)
                     if from_queue_claim else owned_task)
    after_stop = ui.check('idle Team stop invalidates and reads back the scoped activity', """(() => {
              const expected=""" + json.dumps({**stop_scope, 'member_revision': stopped['revision'],
                                           'task_id': expected_task['id'], 'task_revision': expected_task['revision'],
                                           'task_status_label': '待处理' if from_queue_claim else '进行中',
                                           'task_owner_label': '未指定' if from_queue_claim else before_member['name'],
                                           'blocked_id': edited_task['id'], 'blocked_revision': edited_task['revision']}) + """;
              const observations=window.smokeObservations;
              const events=observations.teamActivity.slice(""" + str(event_mark) + """).filter(e=>
                e.session_id===expected.session_id&&e.member_id===expected.member_id&&e.kind==='completion');
              const event=events[0];
              const calls=observations.rpc.slice(""" + str(rpc_mark) + """);
              const get=calls.findLast(c=>c.method==='team.get'&&c.result), data=get?.result, activity=data?.activity;
              const member=data?.members?.find(m=>m.id===expected.member_id);
              const memberRow=[...document.querySelectorAll('#settings-team-members > .settings-team-member')].find(row=>
                [...row.querySelectorAll('p.hint')].some(h=>h.textContent==='id：'+expected.member_id+' · revision：'+expected.member_revision));
              const panel=document.querySelector('#settings-team-activity-details'), note=panel.querySelector('#settings-team-activity-event');
              const tasks=[...document.querySelectorAll('#settings-team-tasks > [data-task-id]')];
              const taskRead=(id,revision,status,owner)=>{
                const row=tasks.find(e=>e.dataset.taskId===id);
                return row?.getClientRects().length>0 && row.querySelector('.settings-team-task-head > .badge')?.textContent===status
                  && row.querySelector('p.hint')?.textContent==='id：'+id+' · revision：'+revision+' · owner：'+owner;
              };
              return (events.length===1 && event.status==='stopped' && event.run_id===null && event.task_id===null && event.dispatch_id===null
                && get?.http===200 && get.params.session_id===expected.session_id && data?.session_id===expected.session_id
                && member?.status==='stopped' && member.revision===expected.member_revision && memberRow?.getClientRects().length>0
                && memberRow.querySelector('.settings-team-member-activity')?.textContent==='活动：已停止'
                && panel.open && !note.hidden && note.textContent.includes('kind=completion，status=stopped')
                && note.textContent.includes('仅作失效通知') && note.textContent.includes('不把事件内容当业务真源')
                && ['active_dispatches','active_runs','recent_completions'].every(k=>Array.isArray(activity?.[k])&&activity[k].length===0)
                && taskRead(expected.task_id,expected.task_revision,expected.task_status_label,expected.task_owner_label)
                && taskRead(expected.blocked_id,expected.blocked_revision,'阻塞','未指定')) ? data : false;
            })()""")
    durable_tasks = api.rpc('team.task.list', scope)
    task_id = owned_task['id']
    task_after_stop = next((t for t in durable_tasks if t['id'] == task_id), None)
    base.require(task_after_stop is not None and task_after_stop == (
                     dict(expected_task, updated_at=task_after_stop['updated_at']) if from_queue_claim else expected_task)
                 and [t for t in durable_tasks if t['id'] != task_id]
                 == [t for t in before_stop['tasks'] if t['id'] != task_id]
                 and after_stop['tasks'] == durable_tasks
                 and stopped in after_stop['members'] and stopped in api.rpc('team.member.list', scope),
                 'idle stop must return only a queue claim, preserve an explicit assignment and match browser read-back')
    messages = api.rpc('team.message.list', {**scope, 'limit': 1000})
    release_messages = [m for m in messages if m['member_id'] == member_id and m['role'] == 'system'
                        and task_id in m['content'] and 'returned to pending by member stop' in m['content']]
    base.require(len(release_messages) == int(from_queue_claim)
                 and all(message['status'] == 'delivered' for message in release_messages),
                 'a claim-return reason must exist only for a queue claim')
    ui.click('#settings-team-completion-refresh')
    ui.check('idle Team stop has no durable completion and the browser only reads', """(() => {
              const session=""" + json.dumps(scope['session_id']) + """;
              const calls=window.smokeObservations.rpc.slice(""" + str(rpc_mark) + """);
              const reads=calls.filter(c=>c.method==='team.completion.list');
              const call=reads[0];
              return reads.length===1 && call.http===200 && call.params.limit===100
                && Array.isArray(call.result) && call.result.length===0
                && document.querySelector('#settings-team-completion-status').classList.contains('is-ok')
                && document.querySelector('#settings-team-completion-list').textContent.includes('当前没有持久 completion')
                && calls.filter(c=>c.method.startsWith('team.')).every(c=>c.params.session_id===session
                  && ['team.get','team.message.list','team.completion.list'].includes(c.method));
            })()""")
    base.require(api.rpc('team.completion.list', completion_scope) == [], 'idle stop persisted a completion without a run')
    with fixture.lock:
        base.require(fixture.count == fixture.attempts == team_model_before, 'idle stop called the model provider')
    return task_after_stop, durable_tasks, after_stop


def exercise_narrow_team_activity(ui, output, api, scope, fixture, team_model_before,
                                  task_after_stop, edited_task, durable_tasks, after_stop) -> None:
    layout_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.navigate_panel('#settings-team-completion-list')
    ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-dialog-team-activity', 1440, 1000, verify=False)
    with narrow_viewport(ui, 438):
        ui.navigate_panel('#settings-team-tasks')
        assignments = {task['id']: task['assignment_mode'] for task in (task_after_stop, edited_task)}
        ui.check('438px Team activity, completion empty state and assignment badges fit', """(() => {
              const expected=""" + json.dumps({**scope, 'assignments': assignments}) + """;
              const calls=window.smokeObservations.rpc;
              const get=calls.findLast(c=>c.method==='team.get'&&c.result);
              const completion=calls.findLast(c=>c.method==='team.completion.list');
              const page=document.documentElement, drawer=document.querySelector('#inspector');
              const details=document.querySelector('#settings-team-activity-details');
              const tasks=document.querySelector('#settings-team-tasks-details');
              const empty=details?.querySelector('#settings-team-completion-list > .empty:only-child');
              const note=details?.querySelector('#settings-team-activity-note');
              const fits=e=>e?.clientWidth>0 && e.scrollWidth<=e.clientWidth+1;
              const readable=e=>{
                if (!fits(e) || getComputedStyle(e).visibility!=='visible') return false;
                e.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
                const r=e.getBoundingClientRect(), d=drawer.getBoundingClientRect();
                return r.width>0 && r.height>0 && r.left>=d.left+drawer.clientLeft-1
                  && r.right<=Math.min(d.left+drawer.clientLeft+drawer.clientWidth,page.clientWidth)+1
                  && r.top>=Math.max(0,d.top)-1 && r.bottom<=Math.min(innerHeight,d.bottom)+1;
              };
              return innerWidth===438 && matchMedia('(width: 438px)').matches && details?.open && tasks?.open
                && [page,drawer,details,tasks].every(fits)
                && get?.params.session_id===expected.session_id && get.result.session_id===expected.session_id
                && completion?.http===200 && completion.params.session_id===expected.session_id
                && Array.isArray(completion.result) && completion.result.length===0
                && details.querySelector('#settings-team-completion-status').classList.contains('is-ok')
                && note?.textContent.startsWith('只读：') && readable(note)
                && Object.entries(expected.assignments).every(([id,mode])=>{
                  const task=get.result.tasks.find(t=>t.id===id);
                  const row=[...tasks.querySelectorAll('[data-task-id]')].find(e=>e.dataset.taskId===id);
                  const badge=row?.querySelector('.settings-team-task-assignment');
                  return task?.assignment_mode===mode && fits(row) && !row.querySelector('button,input,select,textarea')
                    && badge?.textContent==='assignment '+mode && readable(badge);
                })
                && empty?.textContent.startsWith('当前没有持久 completion') && readable(empty);
            })()""")
        ui.snapshot(output, 'narrow-dialog-team-activity', 438, 900, preserve_scroll=True)
    layout_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));", layout_mark)
    base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                     and c['params']['session_id'] == scope['session_id'] for c in layout_calls),
                 'Team layout emitted a write or an unscoped read')
    after_layout = api.rpc('team.get', scope)
    base.require(after_layout['tasks'] == durable_tasks and after_layout['activity'] == after_stop['activity'],
                 'Team layout changed its durable queue or activity')
    with fixture.lock:
        base.require(fixture.count == fixture.attempts == team_model_before, 'Team layout called the model provider')


def exercise_member_tools(ui, output, report, api, scope, caps_now, fixture, expected_requests,
                          count, team_help, auto_member, auto_member_id, capture_narrow_team_cards):
    if ui.js('return document.querySelector(arguments[0])?.open===false;', team_help):
        ui.click(team_help + ' > summary')
    tools_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-team-refresh')
    member_tool_scope = {**scope, 'member_id': auto_member_id, 'team_id': auto_member['team_id']}
    before_tools = ui.check('Team has a scoped tool-capable member and the panel only observes', """(() => {
              const expected=""" + json.dumps(member_tool_scope) + """;
              const proposal=""" + json.dumps('team.member.kb_proposal' in caps_now) + """;
              const get=window.smokeObservations.rpc.slice(""" + str(tools_mark) + """).findLast(c=>c.method==='team.get'&&c.result);
              const team=get?.result, caps=team?.capabilities, panel=document.querySelector('#session-team-panel');
              const note=panel?.querySelector('#settings-team-capabilities');
              const member=team?.members?.find(m=>m.id===expected.member_id);
              const activity=team?.activity?.members?.find(m=>m.member_id===expected.member_id);
              return get?.http===200 && get.params?.session_id===expected.session_id && team?.session_id===expected.session_id
                && team.team?.id===expected.team_id && team.team.root_session_id===expected.session_id
                && member?.team_id===expected.team_id && member.role==='member' && member.status==='active' && activity?.state==='idle'
                && caps?.tools===true && note?.getClientRects().length>0 && getComputedStyle(note).visibility==='visible'
                && note.textContent.includes('工具 是（仅展示运行记录）') && note.textContent.endsWith('本页仅供观察。')
                && (!proposal || (caps.kb_proposal===true && note.textContent.includes(
                    'KB 待审核提案 是（仅 pending_review；active 知识不变；无成员审批工具）')))
                && !panel.querySelector('#settings-team-invoke,#settings-team-invoke-tools,#settings-team-invoke-summary') ? team : false;
            })()""")
    # Explicitly drive the existing Core RPC from the isolated fixture, not the observer UI.
    member_tool_input = 'Browser member read-only tool request'
    tool_requests_before = expected_requests
    with fixture.lock:
        base.require(fixture.count == tool_requests_before, 'member tool fixture started at the wrong Provider stage')
        tool_attempts_before = fixture.attempts
        fixture.member_tool_input = member_tool_input
    report['stage'] = 'explicitly invoke the isolated Team member with tools'
    tool_params = {**scope, 'member_id': auto_member_id, 'input': member_tool_input, 'tools': True}
    invocation = api.rpc('team.member.invoke', tool_params)
    run = invocation['run']
    run_id, completion_id = run['id'], invocation['completion_id']
    base.require(isinstance(run_id, str) and bool(run_id) and invocation['invocation_id'] == run_id
                 and isinstance(completion_id, str) and bool(completion_id)
                 and invocation['member_id'] == run['member_id'] == auto_member_id
                 and run['team_id'] == member_tool_scope['team_id'] and run['input'] == member_tool_input
                 and run['task_id'] is None and run['dispatch_id'] is None
                 and run['status'] == invocation['outcome'] == 'completed' and invocation['mode'] == 'tool_loop'
                 and invocation['content'] == 'Browser member tool complete'
                 and invocation['tools'] is run['tools'] is True
                 and (run['steps_used'], run['requests_used'], run['tools_used']) == (2, 2, 1),
                 'member tool invocation did not return the scoped, completed 2/2/1 run')
    expected_requests += 2
    count(expected_requests, 'member read-only tools add exactly two provider requests', 1)
    with fixture.lock:
        base.require(fixture.attempts == tool_attempts_before + 2 and fixture.member_tool_first_body_verified
                     and fixture.member_tool_second_body_verified and fixture.rejected == fixture.errors == 0,
                     'member tool request evidence or fixture errors differ')

    tool_card_matches = """(card, memberName, tool) => {
              const head=card?.querySelector('.settings-team-activity-head');
              const title=head?.querySelector('strong'), badge=head?.querySelector('.badge');
              const meta=card?.querySelector(':scope > p.hint');
              const visible=e=>e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible';
              return [card,head,title,badge,meta].every(visible) && title.textContent==='工具 '+tool.tool_name
                && badge.textContent===tool.status
                && meta.textContent==='member：'+memberName+' · run：'+tool.run_id+' · step：'+tool.step_index+' · effect：'+tool.effect
                && !/doc[.]txt|after/.test(card.textContent) && !card.querySelector('button,input,select,textarea');
            }"""
    ui.navigate_panel('#settings-team-activity-tools-section')
    activity_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-team-activity-refresh')
    tool_get = ui.check('fresh Team tool activity shows only metadata for the same read-only run', """(() => {
              const expected=""" + json.dumps({**member_tool_scope, 'run_id': run_id}) + """;
              const get=window.smokeObservations.rpc.slice(""" + str(activity_mark) + """)
                .findLast(c=>c.method==='team.get'&&c.result);
              const team=get?.result, rows=team?.activity?.recent_tools, tool=rows?.[0];
              const member=team?.members?.find(m=>m.id===expected.member_id);
              const section=document.querySelector('#settings-team-activity-tools-section');
              const cards=section?.querySelectorAll('#settings-team-activity-tools > .settings-team-tool-row');
              const matchesToolCard=""" + tool_card_matches + """;
              const metadataKeys=['id','team_id','member_id','run_id','step_index','provider_tool_id','tool_name',
                'status','risk','effect','format_error','created_at','started_at','finished_at'];
              return get?.http===200 && get.params?.session_id===expected.session_id && team?.session_id===expected.session_id
                && team.team?.id===expected.team_id && team.team.root_session_id===expected.session_id && member?.team_id===expected.team_id
                && rows?.length===1 && tool.team_id===expected.team_id && tool.member_id===expected.member_id
                && tool.run_id===expected.run_id && tool.tool_name==='file.read' && tool.status==='result' && tool.effect==='none'
                && Number.isSafeInteger(tool.step_index) && Object.keys(tool).every(k=>metadataKeys.includes(k))
                && !/doc[.]txt|after/.test(JSON.stringify(rows)) && section?.closest('details')?.open===true
                && cards?.length===1 && matchesToolCard(cards[0], member.name, tool) ? get : false;
            })()""")
    browser_tool_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));",
                               tools_mark)
    after_tools = tool_get['result']
    tool = after_tools['activity']['recent_tools'][0]
    completions = after_tools['activity']['recent_completions']
    own_completion = [row for row in completions if row['id'] == completion_id]
    expected_completion = dict(run_id=run_id, member_id=auto_member_id, task_id=None, notice_input_id=None,
                               status='completed', summary=invocation['content'])
    base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                     and c['params']['session_id'] == scope['session_id'] for c in browser_tool_calls)
                 and after_tools['tasks'] == before_tools['tasks']
                 and all(after_tools['activity'][key] == before_tools['activity'][key]
                         for key in ('active_dispatches', 'active_runs'))
                 and len(own_completion) == 1 and all(own_completion[0].get(k) == v for k, v in expected_completion.items())
                 and [row for row in completions if row['id'] != completion_id] == before_tools['activity']['recent_completions'],
                 'member tool observation changed other task activity, wrote Team state, or lost the scoped completion')
    report['member_tools'] = {
        'capability': 'team.member.tools', 'explicit_tools': tool_params['tools'],
        'invocation_source': 'isolated_fixture', 'session_id': scope['session_id'], 'member_id': auto_member_id,
        'provider_requests': expected_requests - tool_requests_before, 'run_id': run_id, 'completion_id': completion_id,
        'steps_used': run['steps_used'], 'requests_used': run['requests_used'], 'tools_used': run['tools_used'],
        'kb_registry_only_in_firefox': True,
        'kb_execution_evidence': 'Rust team_tools integration; no browser-only execution claim',
        'proposal_registry': 'pending_review only; active unchanged; no member approve/reject',
        'activity_content_free': True, 'activity_tool': tool,
        'browser_team_reads': [c['method'] for c in browser_tool_calls], 'real_provider_calls': 0,
    }
    ui.js("document.querySelector('#settings-team-activity-tools-section').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-dialog-team-member-tools', 1440, 1000, verify=False)
    image = 'narrow-dialog-team-member-tools'
    tool_member_name = next(m['name'] for m in after_tools['members'] if m['id'] == tool['member_id'])
    tool_matches = f'({tool_card_matches})(card, {json.dumps(tool_member_name)}, {json.dumps(tool)})'
    shots, team_reads = capture_narrow_team_cards(after_tools, [
        (image, '438px Team member tool card is visible and contained', '#settings-team-activity-tools',
         '.settings-team-tool-row', tool_matches),
    ])
    report['member_tools']['narrow_activity'] = {**shots[image], 'team_reads': team_reads}
    return expected_requests


def replay_consumed_team_message(api, params, message):
    """Replay only an already-consumed fixture operation after a later explicit Stop."""
    scope = {'session_id': params['session_id']}
    op = params['operation_id']
    receipt = {'id': op, 'team_id': message['team_id'], 'member_id': params['recipient_member_id'],
               'sender_member_id': params['sender_member_id'], 'recipient_member_id': params['recipient_member_id'],
               'content': params['content'], 'status': 'delivered', 'role': 'assistant'}
    consumed = message['consumed_by']
    base.require(op and receipt['sender_member_id'] and receipt['recipient_member_id']
                 and receipt['sender_member_id'] != receipt['recipient_member_id']
                 and all(message.get(k) == v for k, v in receipt.items()) and isinstance(consumed, str) and consumed,
                 'expected an identified, consumed member-to-leader message')

    def observe():
        state = api.rpc('session.state', scope)
        rows = api.rpc('team.message.list', {**scope, 'limit': 1000})
        events = api.rpc('session.events', {**scope, 'limit': 100})['events']
        base.require(state['session']['id'] == scope['session_id'] and state['controls']['user_stopped'] is True
                     and state['controls']['budget_exhausted'] is False and state['controls']['needs_review'] is False
                     and state['active_run_id'] is None and len(events) < 100 and len(rows) < 1000,
                     'replay requires a stopped, ownerless session and complete fixture history')
        return rows, state['inputs'], state['runs'], state['controls'], events

    before = observe()
    rows, inputs, runs, _, events = before
    same = [row for row in rows if row['id'] == op]
    items = [item for item in inputs if item['operation_id'] == op]
    base.require(len(same) == len(items) == 1 and all(same[0].get(k) == v for k, v in message.items())
                 and all(items[0].get(k) == v for k, v in {**scope, 'id': op, 'content': params['content'],
                         'origin': 'team_message', 'consumed_by': consumed}.items()),
                 'replay must match the existing message, input and consumption receipt')
    snapshots = [i for i, e in enumerate(events) if e['event_id'] == consumed and e['type'] == 'request.snapshot'
                 and e['session_id'] == scope['session_id'] and e['payload']['purpose'] == 'main'
                 and op in e['payload']['input_ids']]
    controls = [(i, e) for i, e in enumerate(events) if e['type'].startswith('control.')]
    base.require(len(snapshots) == 1 and controls and controls[-1][0] > snapshots[0],
                 'no later control event after the consumption snapshot')
    stop = controls[-1][1]
    revision = stop['payload'].get('revision')
    base.require(stop['type'] == 'control.stop' and stop['session_id'] == scope['session_id']
                 and stop['payload'].get('source') == 'session.stop' and type(revision) is int and revision > 0,
                 'last control event is not an explicit, revisioned Stop')

    receipt['created_at'] = same[0]['created_at']
    result = api.rpc('team.message.send', params)
    base.require(all(result.get(k) == v for k, v in receipt.items()), 'replay changed the message receipt')
    base.require(observe() == before, 'replay changed messages, inputs, runs, controls or session journal')
    return {'stop_revision': revision, 'messages': len(rows), 'inputs': len(inputs), 'runs': len(runs)}


def exercise_fresh_stopped_message(ui, fixture, previous, messages, stop_revision,
                                   send_wake_message, read_completed_wake, check_completed_wake_surfaces):
    """One fresh directed message, not an operator resume, must account for the new run."""
    mark = ui.js('return window.smokeObservations.rpc.length;')
    with fixture.lock:
        posts, attempts, probes = fixture.count, fixture.attempts, fixture.probes
    _, message = send_wake_message(base.MESSAGE_WAKE_STOP_TEXT)
    state, events = read_completed_wake('fresh stopped wake', len(previous['runs']) + 1, message, requests=1)
    base.require(state['runs'][:-1] == previous['runs'] and state['inputs'][:-1] == previous['inputs']
                 and state['controls']['user_stopped'] is False and message['id'] not in [m['id'] for m in messages],
                 'fresh wake did not clear Stop and append just its own run and input')
    message['consumed_by'] = state['inputs'][-1]['consumed_by']
    # session.state exposes control flags, not their revision or the reason for resume.
    controls = [e for e in events if e['type'].startswith('control.')][-2:]
    base.require([e['type'] for e in controls] == ['control.stop', 'control.resume']
                 and all(e['session_id'] == state['session']['id'] for e in controls),
                 'missing scoped Stop and message-driven resume')
    stop, resume = (e['payload'] for e in controls)
    base.require(stop.get('source') == 'session.stop' and stop['revision'] == stop_revision
                 and resume.get('team_message_id') == message['id'] and resume['revision'] == stop_revision + 1
                 and resume['reset_budget'] is False
                 and any(e['event_id'] == message['consumed_by'] for e in events[events.index(controls[-1]) + 1:]),
                 'the fresh input did not cause the next resume revision before consumption')
    check_completed_wake_surfaces('fresh stopped wake', [*messages, message], state['runs'], base.MESSAGE_WAKE_STOP_FINAL, mark)
    ui.check('fresh stopped wake clears the user Stop without a resume click',
             "document.querySelector('#control-chips').textContent.includes('用户停止：否')")
    with fixture.lock:
        delta = fixture.count - posts
        base.require(delta == fixture.attempts - attempts == 1 and fixture.probes == probes
                     and fixture.message_wake_stop_body_verified and fixture.errors == fixture.rejected == 0,
                     'expected exactly one fresh read-only model request and no probe')
    return message, {'stop_revision': stop_revision, 'resume_revision': resume['revision'], 'message_id': message['id'],
                     'run_id': state['runs'][-1]['id'], 'snapshot_id': message['consumed_by'], 'provider_posts': delta}


def direct_user_response(before, after, events, receipt):
    """Tie the browser's submit receipt to the one new, tool-free main response."""
    session = before['session']['id']
    base.require(after['session']['id'] == session and after['active_run_id'] is None
                 and after['controls'] == before['controls'] and after['inputs'][:-1] == before['inputs']
                 and after['runs'][:-1] == before['runs'], 'direct submit changed earlier inputs, runs or controls')
    item, run = after['inputs'][-1], after['runs'][-1]
    base.require(item['session_id'] == run['session_id'] == session and item['id'] == receipt['input_id']
                 and item['operation_id'] == receipt['operation_id'] and item['content'] == base.MESSAGE_WAKE_USER_TEXT
                 and item.get('origin', 'user') == 'user' and item['consumed_by']
                 and all(i['id'] != item['id'] and i['operation_id'] != item['operation_id'] for i in before['inputs'])
                 and run['status'] == 'completed' and run['requests'] == 1 and run['finished_at'] is not None
                 and all(r['id'] != run['id'] for r in before['runs']), 'direct submit did not add its own user input and run')
    # InputRecord omits the default user origin on the wire. Require the explicit journal provenance.
    injected = [e for e in events if e['event_id'] == item['id'] and e['type'] == 'user.message']
    base.require(len(injected) == 1 and injected[0]['session_id'] == session
                 and all(injected[0]['payload'].get(k) == v for k, v in {
                     'input_id': item['id'], 'operation_id': item['operation_id'], 'origin': 'user'}.items()),
                 'direct input lacks an explicit user-origin journal event')
    current = [e for e in events if e['payload'].get('run_id') == run['id']]
    snapshots = [e for e in current if e['type'] == 'request.snapshot']
    responses = [e for e in current if e['type'] == 'model.response']
    base.require(len(snapshots) == len(responses) == 1, 'direct user run needs its own single snapshot and response')
    snap, response = snapshots[0], responses[0]
    base.require(snap['session_id'] == response['session_id'] == session and snap['event_id'] == item['consumed_by']
                 and snap['payload']['input_ids'] == [item['id']] and snap['payload']['purpose'] == 'main'
                 and response['payload']['purpose'] == 'main' and response['payload']['snapshot_event_id'] == snap['event_id']
                 and response['payload']['finish_reason'] == 'stop' and response['payload']['call_slots'] == [],
                 'direct user snapshot or final response is not attributable to the text-only submit')
    return {**receipt, 'run_id': run['id'], 'snapshot_id': snap['event_id'], 'response_id': response['event_id']}


def exercise_direct_user_followup(ui, api, scope, fixture, previous):
    before = api.rpc('session.state', scope)
    base.require(before['session']['id'] == scope['session_id'] and before['active_run_id'] is None
                 and not any(before['controls'].values()) and before['runs'][-1]['id'] == previous['run_id']
                 and before['inputs'][-1]['id'] == previous['message_id'] and before['inputs'][-1]['origin'] == 'team_message'
                 and before['inputs'][-1]['consumed_by'] == previous['snapshot_id'], 'expected a settled team-message turn')
    with fixture.lock:
        posts, attempts, probes = fixture.count, fixture.attempts, fixture.probes
        base.require(not fixture.message_wake_user_body_verified, 'direct user evidence predates the browser submit')
    ui.type('#composer-input', base.MESSAGE_WAKE_USER_TEXT)
    mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#send-btn')
    calls = 'window.smokeObservations.rpc.slice(' + str(mark) + ')'
    receipt = ui.check('composer sends exactly one scoped direct user input', """(() => {
      const calls=""" + calls + """.filter(c=>c.method==='session.submit'), c=calls[0], input=c?.result?.input;
      const session=""" + json.dumps(scope['session_id']) + """, text=""" + json.dumps(base.MESSAGE_WAKE_USER_TEXT) + """;
      return calls.length===1 && c.http===200 && c.params.session_id===session && c.params.text===text
        && c.result?.session_id===session && input?.session_id===session && (input.origin===undefined || input.origin==='user') && input.content===text
        && c.params.operation_id && input.operation_id===c.params.operation_id && input.id
        ? {operation_id:input.operation_id,input_id:input.id} : false;
    })()""")

    def settled():
        state = api.rpc('session.state', scope)
        return state if (len(state['runs']) > len(before['runs']) and state['active_run_id'] is None
                         and state['runs'][-1]['finished_at'] is not None) else None

    after = base.wait_for('direct user run settled', settled)
    events = api.rpc('session.events', {**scope, 'limit': 200})['events']
    evidence = direct_user_response(before, after, events, receipt)
    ui.check('transcript identifies this user input and its text-only answer', """(() => {
      const expected=""" + json.dumps(evidence) + """, calls=""" + calls + """;
      const rows=[...document.querySelectorAll('#transcript-list [data-event-id]')];
      const input=rows.find(e=>e.dataset.eventId===expected.input_id), answer=rows.find(e=>e.dataset.eventId===expected.response_id);
      return input?.getClientRects().length>0 && input.dataset.inputOrigin==='user'
        && input.querySelector('.badge.source')?.textContent==='来源：用户输入'
        && input.querySelector('.message-text')?.textContent===""" + json.dumps(base.MESSAGE_WAKE_USER_TEXT) + """
        && answer?.getClientRects().length>0 && answer.matches('.msg-assistant') && rows.indexOf(input)<rows.indexOf(answer)
        && answer.querySelector('.markdown')?.textContent===""" + json.dumps(base.MESSAGE_WAKE_USER_FINAL) + """
        && calls.filter(c=>c.method==='session.submit').length===1
        && !calls.some(c=>['team.message.send','session.command','session.resume'].includes(c.method));
    })()""")
    with fixture.lock:
        delta = fixture.count - posts
        base.require(delta == fixture.attempts - attempts == 1 and fixture.probes == probes
                     and fixture.message_wake_user_body_verified and fixture.errors == fixture.rejected == 0,
                     'expected one verified direct user request, no retry or probe')
    return {**evidence, 'provider_posts': delta}
