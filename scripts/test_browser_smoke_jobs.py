"""Loopback fixture contract for autonomous job-completion turns (no server)."""
import json
import unittest
from types import SimpleNamespace

from scripts import browser_smoke as base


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
