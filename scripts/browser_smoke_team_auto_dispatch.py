"""Default browser smoke checks for the Team auto-dispatch journey."""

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
