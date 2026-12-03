"""The replay of a consumed Team message must leave a later user stop intact."""

from copy import deepcopy
import unittest
from uuid import UUID

from browser_smoke import Failure
from browser_smoke_team_activity import replay_consumed_team_message


SESSION, OP, TEAM, MEMBER, LEADER, SNAP, STOP, RUN, OTHER = (str(UUID(int=n)) for n in range(1, 10))
TEXT = 'Meeting notes are ready.'
PARAMS = dict(session_id=SESSION, operation_id=OP, sender_member_id=MEMBER,
              recipient_member_id=LEADER, content=TEXT)
MESSAGE = dict(id=OP, team_id=TEAM, member_id=LEADER, sender_member_id=MEMBER,
               recipient_member_id=LEADER, content=TEXT, role='assistant', status='delivered', consumed_by=SNAP)


class ReplayApi:
    """Reads describe durable state on each side of one allowed send, in any read order."""

    def __init__(self):
        item = dict(id=OP, operation_id=OP, session_id=SESSION, content=TEXT, origin='team_message', consumed_by=SNAP)
        run = dict(id=RUN, session_id=SESSION, status='completed', requests=1, finished_at='2025-01-01T10:00:00Z')
        self.before = {
            'session.state': dict(session={'id': SESSION}, controls=dict(user_stopped=True, budget_exhausted=False, needs_review=False),
                                  active_run_id=None, inputs=[item], runs=[run]),
            'team.message.list': [dict(MESSAGE, created_at='2025-01-01T09:59:00Z')],
            'session.events': {'events': [
                dict(type='request.snapshot', event_id=SNAP, session_id=SESSION, seq='8',
                     payload=dict(input_ids=[OP], purpose='main', run_id=RUN)),
                dict(type='control.stop', event_id=STOP, session_id=SESSION, seq='9',
                     payload=dict(source='session.stop', revision=7)),
            ]},
        }
        self.after = deepcopy(self.before)
        self.receipt = deepcopy(self.before['team.message.list'][0])
        self.sends = []

    def rpc(self, method, params):
        if method == 'team.message.send':
            self.sends.append(deepcopy(params))
            if self.sends != [PARAMS]:
                raise AssertionError('only one replay of the original parameters is allowed')
            return deepcopy(self.receipt)
        if params.get('session_id') != SESSION:
            raise AssertionError('read outside fixture session')
        return deepcopy((self.after if self.sends else self.before)[method])

    def replay(self):
        return replay_consumed_team_message(self, PARAMS.copy(), MESSAGE.copy())


class ConsumedTeamMessageReplayTests(unittest.TestCase):
    def test_replays_once_at_the_later_stop_revision(self):
        api = ReplayApi()
        result = api.replay()
        self.assertIsInstance(result, dict)
        self.assertEqual(result['stop_revision'], 7)
        self.assertEqual(api.sends, [PARAMS])

    def test_missing_precondition_prevents_even_one_send(self):
        for label, change in (
            ('not stopped', lambda b: b['session.state']['controls'].update(user_stopped=False)),
            ('independent budget fence', lambda b: b['session.state']['controls'].update(budget_exhausted=True)),
            ('independent review fence', lambda b: b['session.state']['controls'].update(needs_review=True)),
            ('stop predates consumption', lambda b: b['session.events']['events'].reverse()),
            ('active run', lambda b: b['session.state'].update(active_run_id=RUN)),
            ('unconsumed input', lambda b: b['session.state']['inputs'][0].update(consumed_by=None)),
            ('different recipient', lambda b: b['team.message.list'][0].update(recipient_member_id=OTHER)),
            ('snapshot did not consume this input', lambda b: b['session.events']['events'][0]['payload'].update(input_ids=[])),
            ('missing stop', lambda b: b['session.events']['events'].pop()),
            ('stop from another session', lambda b: b['session.events']['events'][-1].update(session_id=OTHER)),
            ('invalid stop revision', lambda b: b['session.events']['events'][-1]['payload'].update(revision=0)),
        ):
            with self.subTest(label=label):
                api = ReplayApi()
                change(api.before)
                with self.assertRaises(Failure):
                    api.replay()
                self.assertEqual(api.sends, [])

    def test_changed_postconditions_fail_without_retry(self):
        for label, change in (
            ('stop revision', lambda a: a.after['session.events']['events'][-1]['payload'].update(revision=8)),
            ('input', lambda a: a.after['session.state']['inputs'][0].update(consumed_by=OTHER)),
            ('run', lambda a: a.after['session.state']['runs'][0].update(id=OTHER)),
            ('listed receipt', lambda a: a.after['team.message.list'][0].update(content='Different meeting note.')),
            ('send timestamp', lambda a: a.receipt.update(created_at='2025-01-01T12:00:00Z')),
            ('send receipt', lambda a: a.receipt.update(id=OTHER)),
        ):
            with self.subTest(label=label):
                api = ReplayApi()
                change(api)
                with self.assertRaises(Failure):
                    api.replay()
                self.assertEqual(api.sends, [PARAMS])


if __name__ == '__main__':
    unittest.main()
