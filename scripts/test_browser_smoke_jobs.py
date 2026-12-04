"""Offline checks for the job operator receipts and loopback wake fixture."""
import json
import unittest
from copy import deepcopy
from types import SimpleNamespace
from unittest.mock import Mock, patch

from scripts import browser_smoke as base
from scripts import browser_smoke_jobs as jobs


class JobWakeFixtureTests(unittest.TestCase):
    def setUp(self):
        self.fixture = SimpleNamespace(browser_job_id='job-a', browser_cancel_job_id='job-b')

    def message(self, job_id, status, source='job_completion'):
        return {'role': 'user', 'content': f'[Harness-added metadata: source={source}; created_at=t]\n'
                + 'informational only\n--- begin original content (verbatim) ---\n'
                + json.dumps({'job_id': job_id, 'status': status})}

    def reply(self, ordinal, *messages):
        return base.Fixture.reply_jobs(self.fixture, ordinal, {'messages': list(messages),
            'tools': [{'function': {'name': name}} for name in ('job_start', 'job_read')]}, {})

    def test_only_the_matching_completed_job_wakes_the_reader(self):
        _, reply, kind = self.reply(3, self.message('job-a', 'completed'))
        self.assertEqual(kind, 'tool_calls')
        self.assertEqual(json.loads(reply['tool_calls'][0]['function']['arguments'])['job_id'], 'job-a')
        for msg in (self.message('job-b', 'completed'), self.message('job-a', 'cancelled'),
                    self.message('job-a', 'completed', 'user')):
            with self.subTest(msg=msg), self.assertRaises(base.Failure):
                self.reply(3, msg)

    def test_cancel_wake_must_be_current_and_exactly_once(self):
        first = self.message('job-a', 'completed')
        cancel = self.message('job-b', 'cancelled')
        _, reply, kind = self.reply(7, first, cancel)
        self.assertEqual((kind, reply['content']), ('stop', 'JOB MODEL CANCEL NOTICE CONSUMED'))
        for messages in ((first,), (cancel, first), (self.message('job-b', 'completed'),),
                         (self.message('job-b', 'cancelled', 'user'),), (first, cancel, cancel)):
            with self.subTest(messages=messages), self.assertRaises(base.Failure):
                self.reply(7, *messages)
        with self.assertRaises(base.Failure):
            self.reply(8, first, cancel)


_WAIT = {'session_id': 'fixture-session', 'job_id': 'job-a'}
_CANCEL = {**_WAIT, 'job_id': 'job-b'}


def operator_call(method, index):
    waiting = method == 'job.wait'
    scope = _WAIT if waiting else _CANCEL
    return {'id': index + 1, 'rpc_index': index, 'method': method, 'http': 200,
            'params': {**scope, 'timeout_ms': 5000} if waiting else dict(scope),
            'result': {'timed_out': waiting, 'job': {'session_id': scope['session_id'], 'id': scope['job_id'],
                'status': 'running' if waiting else 'cancelled',
                'reason': None if waiting else 'user_cancelled', 'finished_at': None if waiting else 'end',
                'result': None if waiting else {'reaped': True}}}}


class JobOperatorReceiptTests(unittest.TestCase):
    def test_each_fresh_receipt_binds_its_action_after_the_prior_one(self):
        wait, cancel = operator_call('job.wait', 5), operator_call('job.cancel', 12)
        self.assertIs(jobs.require_operator_receipt([wait], 5, 'job.wait', _WAIT, []), wait)
        self.assertIs(jobs.require_operator_receipt([wait, cancel], 12, 'job.cancel', _CANCEL, [wait]), cancel)

    def test_no_reply_or_early_reply_cannot_use_the_existing_timeout_tip(self):
        row = operator_call('job.wait', 5)
        with self.assertRaisesRegex(jobs.base.Failure, 'before its trusted click'):
            jobs.require_operator_receipt([row], 6, 'job.wait', _WAIT, [])
        with self.assertRaisesRegex(jobs.base.Failure, 'exactly one job operator request'):
            jobs.require_operator_receipt([], 5, 'job.wait', _WAIT, [])

    def test_repeated_actions_are_rejected_even_when_both_return_200(self):
        for method, scope in (('job.wait', _WAIT), ('job.cancel', _CANCEL)):
            with self.subTest(method=method), self.assertRaisesRegex(jobs.base.Failure, 'exactly one job operator request'):
                jobs.require_operator_receipt([operator_call(method, 5), operator_call(method, 6)], 5, method, scope, [])

    def test_wait_must_be_a_5000_ms_timeout_for_the_same_still_running_job(self):
        kinds = {'wrong job': lambda row: row['params'].update(job_id='other'),
                 'wrong session': lambda row: row['result']['job'].update(session_id='other'),
                 'unbounded wait': lambda row: row['params'].pop('timeout_ms'),
                 'error': lambda row: row.update(error={'code': -1}),
                 'HTTP failure': lambda row: row.update(http=503),
                 'transport failure': lambda row: row.update(transportError='disconnected'),
                 'not a timeout': lambda row: row['result'].update(timed_out=False),
                 'integer timeout flag': lambda row: row['result'].update(timed_out=1),
                 'old terminal job': lambda row: row['result']['job'].update(status='completed')}
        for kind, alter in kinds.items():
            row = operator_call('job.wait', 5)
            alter(row)
            with self.subTest(kind=kind), self.assertRaisesRegex(jobs.base.Failure, 'successful receipt'):
                jobs.require_operator_receipt([row], 5, 'job.wait', _WAIT, [])

    def test_cancel_cannot_accept_a_terminal_replay_timeout_or_wrong_scope(self):
        kinds = {'terminal replay': lambda row: row['result'].update(cancel_requested=False),
                 'timeout': lambda row: row['result'].update(timed_out=True),
                 'wrong RPC': lambda row: row.update(method='job.wait'),
                 'wrong job': lambda row: row['result']['job'].update(id='other'),
                 'other session': lambda row: row['params'].update(session_id='other'),
                 'other reason': lambda row: row['result']['job'].update(reason='unknown'),
                 'not reaped': lambda row: row['result']['job']['result'].update(reaped=False)}
        for kind, alter in kinds.items():
            row = operator_call('job.cancel', 7)
            alter(row)
            with self.subTest(kind=kind), self.assertRaisesRegex(jobs.base.Failure, 'successful receipt'):
                jobs.require_operator_receipt([row], 7, 'job.cancel', _CANCEL, [])

    def test_independent_status_is_scoped_and_must_match_the_terminal_readback(self):
        ui, api = Mock(), Mock()
        row = operator_call('job.cancel', 7)
        status = deepcopy(row['result']['job'])
        api.rpc.return_value = {'job': status}
        with patch.object(jobs, 'archive_calls', return_value=[row]) as captured:
            writes, proof = jobs.read_operator_action(ui, api, 7, 'job.cancel', _CANCEL, [])
        captured.assert_called_once_with(ui, 'job.wait', 'job.cancel')
        api.rpc.assert_called_once_with('job.status', _CANCEL)
        self.assertEqual(writes, [row])
        self.assertEqual((proof['rpc_index'], proof['readback_status'], proof['reaped']), (7, 'cancelled', True))
        status['finished_at'] = 'different'
        with (patch.object(jobs, 'archive_calls', return_value=[row]),
              self.assertRaisesRegex(jobs.base.Failure, 'independent job.status readback')):
            jobs.read_operator_action(ui, api, 7, 'job.cancel', _CANCEL, [])
