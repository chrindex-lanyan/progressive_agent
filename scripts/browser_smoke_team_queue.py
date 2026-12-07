"""Team queue task admission checks for the browser smoke fixture."""

import json
from uuid import uuid4

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport


def create_basic_team_task(api, scope, report, check_team_queue_task, fixture, expected_requests):
    # Omit dispatch/owner fields so the real Core applies its manual queue defaults.
    report['stage'] = 'seed a basic Team queue task in the isolated Core fixture'
    queue_task_spec = {'subject': 'Smoke team task', 'description': 'Smoke durable queue task; no automatic claim.'}
    queued_task = api.rpc('team.task.save', {**scope, 'task': queue_task_spec})
    expected_queue_task = dict(queue_task_spec, status='pending', assignment_mode='manual', priority=0, owner_member_id=None)
    check_team_queue_task('fixture task stays pending and manual in the read-only Team queue',
                          scope['session_id'], queued_task, expected_queue_task, '待处理')
    base.require(fixture.count == expected_requests, 'basic Team queue task unexpectedly called the model provider')
    return queued_task, expected_queue_task


def exercise_blocked_team_task(api, scope, report, check_idle_team_queue_task):
    report['stage'] = 'seed an already blocked auto Team task in the isolated Core fixture'
    blocked_task_spec = {
        'subject': 'Smoke auto blocked task',
        'description': 'Explicit auto eligibility only; blocked prevents admission and real provider use.',
        'status': 'blocked', 'assignment_mode': 'auto',
    }
    blocked_task = api.rpc('team.task.save', {**scope, 'task': blocked_task_spec})
    expected_blocked_task = dict(blocked_task_spec, owner_member_id=None)
    check_idle_team_queue_task('explicit auto eligibility stays blocked in the read-only Team queue',
                               blocked_task, expected_blocked_task, '阻塞')

    # Update the same task without replaying its stored assignment_mode.
    report['stage'] = 'edit the blocked Team task without an assignment field'
    edited_task = api.rpc('team.task.save', {
        **scope, 'expected_revision': blocked_task['revision'],
        'task': {'id': blocked_task['id'], 'subject': blocked_task_spec['subject'],
                 'description': blocked_task_spec['description'], 'status': 'blocked'},
    })
    expected_edited_task = dict(expected_blocked_task, id=blocked_task['id'], team_id=blocked_task['team_id'],
                               revision=blocked_task['revision'] + 1)
    check_idle_team_queue_task('auto edit omits assignment and preserves blocked eligibility',
                               edited_task, expected_edited_task, '阻塞')
    return edited_task


def exercise_team_queue_claim(api, scope, report, check_idle_team_queue_task,
                              member_id, queued_task, expected_queue_task, edited_task):
    report['stage'] = 'claim the manual Team queue task once in the isolated Core fixture'
    claim_params = {**scope, 'member_id': member_id}
    claimed_task = api.rpc('team.task.claim_next', claim_params)
    expected_claim = dict(expected_queue_task, id=queued_task['id'], team_id=queued_task['team_id'],
                          revision=queued_task['revision'] + 1, status='in_progress', owner_member_id=member_id)
    claim_snapshot = check_idle_team_queue_task('queue claim is explicit and never starts a member or tool loop',
                                                claimed_task, expected_claim, '进行中')
    if edited_task is not None:
        base.require(edited_task in claim_snapshot['tasks'], 'manual queue claim changed the blocked auto task')
    report['stage'] = 'reject a second Team queue claim for the same member'
    busy_id = uuid4().hex
    busy_http, busy_reply = api.post('/rpc', {
        'jsonrpc': '2.0', 'id': busy_id, 'method': 'team.task.claim_next', 'params': claim_params,
    })
    busy_error = busy_reply.get('error') if isinstance(busy_reply, dict) else None
    # Wire CONFLICT (-32020) also covers other refusals; require the in-progress-task reason.
    base.require(busy_http == 200 and isinstance(busy_error, dict)
                 and busy_reply.get('jsonrpc') == '2.0' and busy_reply.get('id') == busy_id
                 and 'result' not in busy_reply and busy_error.get('code') == -32020
                 and busy_error.get('message') == 'team member already has an in-progress task',
                 'second Team queue claim did not return the in-progress-task conflict')
    busy_snapshot = check_idle_team_queue_task('second queue claim is rejected and the read-only queue stays unchanged',
                                               claimed_task, expected_claim, '进行中')
    base.require(busy_snapshot['tasks'] == claim_snapshot['tasks'], 'rejected Team queue claim changed tasks')
    return claimed_task, expected_claim


def exercise_team_queue_assignment(api, scope, report, check_idle_team_queue_task,
                                   member_id, queued_task, expected_queue_task, edited_task):
    report['stage'] = 'assign the existing manual Team task by ID in the isolated Core fixture'
    assigned_task = api.rpc('team.task.save', {
        **scope, 'expected_revision': queued_task['revision'],
        'task': {'id': queued_task['id'], 'subject': queued_task['subject'],
                 'status': 'in_progress', 'owner_member_id': member_id},
    })
    expected_assignment = dict(expected_queue_task, id=queued_task['id'], team_id=queued_task['team_id'],
                               revision=queued_task['revision'] + 1, status='in_progress', owner_member_id=member_id)
    snapshot = check_idle_team_queue_task('manual Team task is assigned by ID without starting a member',
                                          assigned_task, expected_assignment, '进行中')
    base.require(edited_task in snapshot['tasks'], 'explicit assignment changed the blocked auto task')
    return assigned_task, expected_assignment


def exercise_team_queue_redispatch(api, scope, report, check_idle_team_queue_task):
    report['stage'] = 'seed a fresh blocked manual Team task for admission'
    redispatch_task_spec = {
        'subject': 'Smoke redispatch blocked',
        'description': 'Manual queue admission without execution history.',
        'status': 'blocked',
    }
    redispatch_task = api.rpc('team.task.save', {**scope, 'task': redispatch_task_spec})
    expected_redispatch = dict(redispatch_task_spec, assignment_mode='manual', owner_member_id=None)
    check_idle_team_queue_task('fresh manual redispatch task starts blocked and unowned',
                               redispatch_task, expected_redispatch, '阻塞')

    # Request admission, not execution; there is no confirm proof or force field.
    report['stage'] = 'admit the same blocked manual Team task back to pending'
    pending_task = api.rpc('team.task.save', {
        **scope, 'expected_revision': redispatch_task['revision'],
        'task': {'id': redispatch_task['id'], 'subject': redispatch_task_spec['subject'], 'status': 'pending'},
    })
    expected_pending = dict(expected_redispatch, id=redispatch_task['id'], team_id=redispatch_task['team_id'],
                            revision=redispatch_task['revision'] + 1, status='pending')
    check_idle_team_queue_task('blocked manual task returns to pending without starting execution',
                               pending_task, expected_pending, '待处理')
    report['task_redispatch'] = 'blocked→pending via revision-checked team.task.save; read-only refresh without execution'


def exercise_team_queue_forbidden_transitions(api, scope, report, check_idle_team_queue_task,
                                              member_id, existing_owned) -> None:
    for forbidden_status, status_label in (('completed', '已完成'), ('cancelled', '取消'), ('in_progress', '进行中')):
        report['stage'] = f'prepare isolated {forbidden_status} Team task'
        if forbidden_status == 'in_progress' and existing_owned is not None:
            # Reuse the owned task: a member cannot hold two in-progress tasks.
            source_task, expected_source = existing_owned
        else:
            source_spec = {
                'subject': 'Smoke forbidden ' + forbidden_status,
                'description': 'Manual queue fixture for the status transition guard.',
                'status': forbidden_status,
                'owner_member_id': member_id if forbidden_status == 'in_progress' else None,
            }
            source_task = api.rpc('team.task.save', {**scope, 'task': source_spec})
            expected_source = dict(source_spec, assignment_mode='manual')
        before_forbidden = api.rpc('team.task.list', scope)
        for forbidden_target in ('pending', 'blocked'):
            transition = f'{forbidden_status} to {forbidden_target}'
            report['stage'] = f'reject Team task transition {transition}'
            request_id = uuid4().hex
            http, reply = api.post('/rpc', {
                'jsonrpc': '2.0', 'id': request_id, 'method': 'team.task.save',
                'params': {**scope, 'expected_revision': source_task['revision'],
                           'task': {'id': source_task['id'], 'subject': source_task['subject'],
                                    'status': forbidden_target}},
            })
            error = reply.get('error') if isinstance(reply, dict) else None
            data = error.get('data') if isinstance(error, dict) else None
            base.require(http == 200 and isinstance(data, dict)
                         and reply.get('jsonrpc') == '2.0' and reply.get('id') == request_id and 'result' not in reply
                         and error.get('code') == -32020 and data.get('code') == 'team_task_redispatch_denied'
                         and data.get('reasons') == ['status_not_blocked'],
                         f'{transition} did not return the Team task status conflict')
        snapshot = check_idle_team_queue_task(f'{forbidden_status} stays unchanged after both forbidden transitions',
                                              source_task, expected_source, status_label)
        base.require(snapshot['tasks'] == before_forbidden, f'rejected {forbidden_status} transitions changed the queue')
    report['task_redispatch_forbidden'] = 'six Core status_not_blocked refusals; read-only queue unchanged'


def exercise_narrow_team_queue(ui, output, report, api, scope,
                               check_idle_team_queue_task) -> None:
    # Render an existing blocked row, not the retired task editor.
    report['stage'] = 'read the existing Team queue for the 438px view'
    before_narrow = api.rpc('team.task.list', scope)
    narrow_task = next((task for task in before_narrow if task['status'] == 'blocked'), None)
    base.require(narrow_task is not None, 'no existing blocked Team task for the narrow view')
    with narrow_viewport(ui, 438):
        after_narrow = check_idle_team_queue_task('narrow blocked Team task is read back without writing',
                                                  narrow_task, {'status': 'blocked'}, '阻塞')
        base.require(after_narrow['tasks'] == before_narrow, 'narrow Team refresh changed the queue')
        row_selector = '#settings-team-tasks > [data-task-id=' + json.dumps(narrow_task['id']) + ']'
        ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'center',inline:'nearest'});", row_selector)
        identity = f'id：{narrow_task["id"]} · revision：{narrow_task["revision"]} · owner：'
        ui.check('438px read-only Team card fits without horizontal overflow', """(() => {
          const row=document.querySelector(""" + json.dumps(row_selector) + """);
          const drawer=row?.closest('#inspector'), bounds=drawer?.getBoundingClientRect();
          const rect=row?.getBoundingClientRect(), page=document.documentElement;
          const hint=row?.querySelector(':scope > .hint');
          return innerWidth===438 && bounds && rect?.width>0 && rect.height>0
            && rect.left>=bounds.left-1 && rect.right<=Math.min(bounds.right,page.clientWidth)+1
            && rect.top>=Math.max(0,bounds.top)-1 && rect.bottom<=Math.min(innerHeight,bounds.bottom)+1
            && row.scrollWidth<=row.clientWidth+1 && drawer.scrollWidth<=drawer.clientWidth+1
            && page.scrollWidth<=page.clientWidth+1
            && hint?.getClientRects().length>0 && getComputedStyle(hint).visibility==='visible'
            && hint.textContent.startsWith(""" + json.dumps(identity) + """)
            && !row.querySelector('button,input,select,textarea');
        })()""")
        ui.snapshot(output, 'narrow-dialog-team-redispatch', 438, 900, preserve_scroll=True)
