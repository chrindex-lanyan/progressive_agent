"""Default browser smoke checks for the Team auto-dispatch journey."""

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
