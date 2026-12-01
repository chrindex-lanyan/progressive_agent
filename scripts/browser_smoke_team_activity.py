"""Default Team activity checks against the isolated browser fixture."""

import json

import browser_smoke as base


def exercise_idle_team_stop(ui, report, api, scope, fixture, team_model_before,
                            member_id, claimed_task, edited_task):
    ui.navigate_panel('#settings-team-completion-refresh')
    base.require(ui.js('return window.smokeObservations.teamActivityHook===true'),
                 'team.activity JSON observer is unavailable')
    report['stage'] = 'check the idle member and its claim before stopping'
    stop_scope = {**scope, 'member_id': member_id}
    completion_scope = {**scope, 'limit': 50}
    before_stop = api.rpc('team.get', scope)
    before_member = next(m for m in before_stop['members'] if m['id'] == member_id)
    activity_keys = ('active_dispatches', 'active_runs', 'recent_completions')
    base.require(before_member['status'] == 'active'
                 and any(m['member_id'] == member_id and m['state'] == 'idle' for m in before_stop['activity']['members'])
                 and all(before_stop['activity'][k] == [] for k in activity_keys)
                 and claimed_task in before_stop['tasks'] and edited_task in before_stop['tasks']
                 and api.rpc('team.completion.list', completion_scope) == [],
                 'the fixture member must have only a manual claim and no run or completion')
    rpc_mark, event_mark = ui.js('const o=window.smokeObservations;return [o.rpc.length,o.teamActivity.length];')
    report['stage'] = 'stop the idle Team member once in the isolated Core fixture'
    stopped = api.rpc('team.member.stop', stop_scope)
    base.require(stopped['id'] == member_id and stopped['team_id'] == before_member['team_id']
                 and stopped['status'] == 'stopped' and stopped['revision'] == before_member['revision'] + 1,
                 'idle stop did not stop the same member at the next revision')
    released_task = dict(claimed_task, status='pending', owner_member_id=None, revision=claimed_task['revision'] + 1)
    after_stop = ui.check('idle Team stop invalidates and reads back the scoped activity', """(() => {
              const expected=""" + json.dumps({**stop_scope, 'member_revision': stopped['revision'],
                                           'released_id': released_task['id'], 'released_revision': released_task['revision'],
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
              const taskRead=(id,revision,status)=>{
                const row=tasks.find(e=>e.dataset.taskId===id);
                return row?.getClientRects().length>0 && row.querySelector('.settings-team-task-head > .badge')?.textContent===status
                  && row.querySelector('p.hint')?.textContent==='id：'+id+' · revision：'+revision+' · owner：未指定';
              };
              return (events.length===1 && event.status==='stopped' && event.run_id===null && event.task_id===null && event.dispatch_id===null
                && get?.http===200 && get.params.session_id===expected.session_id && data?.session_id===expected.session_id
                && member?.status==='stopped' && member.revision===expected.member_revision && memberRow?.getClientRects().length>0
                && memberRow.querySelector('.settings-team-member-activity')?.textContent==='活动：已停止'
                && panel.open && !note.hidden && note.textContent.includes('kind=completion，status=stopped')
                && note.textContent.includes('仅作失效通知') && note.textContent.includes('不把事件内容当业务真源')
                && ['active_dispatches','active_runs','recent_completions'].every(k=>Array.isArray(activity?.[k])&&activity[k].length===0)
                && taskRead(expected.released_id,expected.released_revision,'待处理')
                && taskRead(expected.blocked_id,expected.blocked_revision,'阻塞')) ? data : false;
            })()""")
    durable_tasks = api.rpc('team.task.list', scope)
    released = next((t for t in durable_tasks if t['id'] == claimed_task['id']), None)
    base.require(released is not None and released == dict(released_task, updated_at=released['updated_at'])
                 and [t for t in durable_tasks if t['id'] != claimed_task['id']]
                 == [t for t in before_stop['tasks'] if t['id'] != claimed_task['id']]
                 and after_stop['tasks'] == durable_tasks
                 and stopped in after_stop['members'] and stopped in api.rpc('team.member.list', scope),
                 'idle stop did not release just the manual claim or the read-back disagreed')
    messages = api.rpc('team.message.list', {**scope, 'limit': 100})
    release_messages = [m for m in messages if m['member_id'] == member_id and m['role'] == 'system'
                        and claimed_task['id'] in m['content'] and 'returned to pending by member stop' in m['content']]
    base.require(len(release_messages) == 1 and release_messages[0]['status'] == 'delivered',
                 'idle stop did not persist its claim-return reason')
    ui.click('#settings-team-completion-refresh')
    ui.check('idle Team stop has no durable completion and the browser only reads', """(() => {
              const session=""" + json.dumps(scope['session_id']) + """;
              const calls=window.smokeObservations.rpc.slice(""" + str(rpc_mark) + """);
              const reads=calls.filter(c=>c.method==='team.completion.list');
              const call=reads[0];
              return reads.length===1 && call.http===200 && call.params.limit===50
                && Array.isArray(call.result) && call.result.length===0
                && document.querySelector('#settings-team-completion-status').classList.contains('is-ok')
                && document.querySelector('#settings-team-completion-list').textContent.includes('当前没有持久 completion')
                && calls.filter(c=>c.method.startsWith('team.')).every(c=>c.params.session_id===session
                  && ['team.get','team.message.list','team.completion.list'].includes(c.method));
            })()""")
    base.require(api.rpc('team.completion.list', completion_scope) == [], 'idle stop persisted a completion without a run')
    with fixture.lock:
        base.require(fixture.count == fixture.attempts == team_model_before, 'idle stop called the model provider')
    return released, durable_tasks, after_stop


def exercise_narrow_team_activity(ui, output, api, scope, fixture, team_model_before,
                                  released, edited_task, durable_tasks, after_stop,
                                  set_narrow_team_viewport) -> None:
    layout_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.navigate_panel('#settings-team-completion-list')
    ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-dialog-team-activity', 1440, 1000, verify=False)
    zoomed = set_narrow_team_viewport()
    ui.navigate_panel('#settings-team-tasks')
    assignments = {task['id']: task['assignment_mode'] for task in (released, edited_task)}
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
    if zoomed:
        ui.set_page_zoom(1)
    ui.driver.set_window_rect(width=1440, height=1000)
    layout_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));", layout_mark)
    base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                     and c['params']['session_id'] == scope['session_id'] for c in layout_calls),
                 'Team layout emitted a write or an unscoped read')
    after_layout = api.rpc('team.get', scope)
    base.require(after_layout['tasks'] == durable_tasks and after_layout['activity'] == after_stop['activity'],
                 'Team layout changed its durable queue or activity')
    with fixture.lock:
        base.require(fixture.count == fixture.attempts == team_model_before, 'Team layout called the model provider')
