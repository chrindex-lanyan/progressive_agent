"""Team queue task admission checks for the browser smoke fixture."""

import browser_smoke as base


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
