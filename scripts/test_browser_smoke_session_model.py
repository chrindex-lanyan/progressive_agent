"""Fail-closed checks for the native prompt clear and reconnect evidence."""

import unittest
from copy import deepcopy
from typing import Any

import browser_smoke as base
import browser_smoke_session_model as model


class PromptClearEvidenceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.before: dict[str, Any] = {'session_id': 'current', 'revision': 7, 'lifecycle': 'active',
                                       'prompt_mode': 'append', 'system_prompt': 'fixture suffix'}
        self.cleared = {**self.before, 'revision': 8, 'system_prompt': None, 'prompt_mode': 'override'}
        self.write: dict[str, Any] = {
            'method': 'session.prompt.set', 'http': 200,
            'params': {'session_id': 'current', 'operation_id': 'clear-op', 'prompt': None},
            'result': {'session_id': 'current', 'metadata': self.cleared, 'operation': {
                'session_id': 'current', 'operation_id': 'clear-op', 'metadata': self.cleared,
                'action': {'type': 'set_prompt', 'prompt': None, 'mode': 'override'},
            }},
        }
        self.read: dict[str, Any] = {
            'method': 'session.state', 'http': 200, 'params': {'session_id': 'current', 'window': True},
            'result': {'session': {'id': 'current'}, 'metadata': self.cleared,
                       'configuration': {'prompt_source': 'workspace'}, 'active_run_id': None,
                       'controls': {'user_stopped': True}, 'effective_controls': {'user_stopped': True}},
        }

    def test_one_fresh_null_receipt_and_independent_read_match(self) -> None:
        metadata = model._require_prompt_clear([self.write], 'current', self.before)
        self.assertEqual(metadata, self.cleared)
        self.assertEqual(model._require_reconnected_prompt(self.read, 'current', metadata, 'workspace'),
                         self.read['result'])

    def test_missing_or_duplicate_writes_do_not_certify_clear(self) -> None:
        for writes in ([], [self.write, {'method': 'session.prompt.set'}]):
            with self.subTest(count=len(writes)), self.assertRaisesRegex(base.Failure, 'exactly one'):
                model._require_prompt_clear(writes, 'current', self.before)

    def test_null_request_and_same_fresh_operation_are_required(self) -> None:
        params, result = self.write['params'], self.write['result']
        variants = {
            'missing prompt': {'params': {key: value for key, value in params.items() if key != 'prompt'}},
            'empty override': {'params': {**params, 'prompt': ''}},
            'append mode': {'params': {**params, 'mode': 'append'}},
            'wrong scope': {'params': {**params, 'session_id': 'peer'}},
            'wrong operation': {'result': {**result, 'operation': {**result['operation'], 'operation_id': 'old'}}},
            'replayed receipt': {'result': {**result, 'already_recorded': True}},
            'wrong resulting revision': {'result': {**result, 'metadata': self.before,
                                                    'operation': {**result['operation'], 'metadata': self.before}}},
            'transport failure': {'http': 503},
        }
        for case, changed in variants.items():
            with self.subTest(case=case), self.assertRaisesRegex(base.Failure, 'fresh scoped null receipt'):
                model._require_prompt_clear([{**self.write, **changed}], 'current', self.before)

    def test_ack_or_another_sessions_read_cannot_supply_state(self) -> None:
        for read in (self.write, {**self.read, 'error': {'code': -32000}},
                     {**self.read, 'params': {'session_id': 'peer'}},
                     {**self.read, 'result': {**self.read['result'], 'session': {'id': 'peer'}}}):
            with self.subTest(method=read['method'], params=read['params']), self.assertRaises(base.Failure):
                model._require_reconnected_prompt(read, 'current', self.cleared, 'workspace')

    def test_stale_or_unstopped_state_does_not_certify_inheritance(self) -> None:
        state = self.read['result']
        variants = {
            'old revision': {'metadata': {**self.cleared, 'revision': self.before['revision']}},
            'empty override': {'metadata': {**self.cleared, 'system_prompt': ''}},
            'missing prompt': {'metadata': {key: value for key, value in self.cleared.items() if key != 'system_prompt'}},
            'old mode': {'metadata': {**self.cleared, 'prompt_mode': 'append'}},
            'old source': {'configuration': {'prompt_source': 'session_append'}},
            'wrong inherited source': {'configuration': {'prompt_source': 'builtin'}},
            'running': {'active_run_id': 'run'},
            'durable stop lost': {'controls': {'user_stopped': False}},
            'live stop lost': {'effective_controls': {'user_stopped': False}},
        }
        for case, changed in variants.items():
            with self.subTest(case=case), self.assertRaisesRegex(base.Failure, 'reconnected session state'):
                model._require_reconnected_prompt({**self.read, 'result': {**state, **changed}},
                                                  'current', self.cleared, 'workspace')
        missing_run_state = deepcopy(state)
        del missing_run_state['active_run_id']
        with self.assertRaisesRegex(base.Failure, 'reconnected session state'):
            model._require_reconnected_prompt({**self.read, 'result': missing_run_state},
                                              'current', self.cleared, 'workspace')


if __name__ == '__main__':
    unittest.main()
