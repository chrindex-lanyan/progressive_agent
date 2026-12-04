"""Deep smoke must observe the same pending approval across both readings."""

import unittest
from unittest.mock import Mock, call, patch

import browser_smoke_approval_recovery as recovery


class ApprovalCountdownTests(unittest.TestCase):
    def setUp(self) -> None:
        self.before = dict(key='pending:one', deadline='1800000000000', text='剩余 10 秒')
        self.after = dict(self.before, text='剩余 8 秒')

    def test_default_neither_reads_clock_nor_waits(self) -> None:
        ui = Mock()
        with patch.object(recovery.time, 'sleep') as sleep:
            self.assertEqual(recovery._sample_countdown(ui, False, 'session-two'), (None, None))
        ui.js.assert_not_called()
        sleep.assert_not_called()

    def test_deep_reads_expected_session_on_either_side_of_wait(self) -> None:
        events = Mock()
        events.read.side_effect = [self.before, self.after]
        ui = Mock(js=events.read)
        with patch.object(recovery.time, 'sleep', events.wait):
            samples = recovery._sample_countdown(ui, True, 'session-two')
        self.assertEqual(samples, (self.before, self.after))
        script = events.read.call_args.args[0]
        self.assertEqual(events.mock_calls, [call.read(script, 'session-two'), call.wait(2.2),
                                             call.read(script, 'session-two')])

    def test_decrease_records_existing_check_and_only_raw_text(self) -> None:
        ui = Mock(report={'checks': []})
        result = recovery.check_approval_countdown(ui, self.before, self.after)
        self.assertEqual(result, {'before': '剩余 10 秒', 'after': '剩余 8 秒'})
        self.assertEqual(ui.report['checks'], ['approval countdown advances while pending'])

    def test_invalid_samples_never_record_a_pass(self) -> None:
        cases = [
            ('changed approval', self.before, dict(self.after, key='pending:two')),
            ('changed deadline', self.before, dict(self.after, deadline='1800000001000')),
            ('missing first sample', None, self.after),
            ('missing second sample', self.before, None),
            ('spurious prefix', dict(self.before, text='旧记录：剩余 10 秒'), self.after),
            ('spurious suffix', self.before, dict(self.after, text='剩余 8 秒（估算）')),
            ('unrelated digits', self.before, dict(self.after, text='审批编号 8')),
            ('unchanged', self.before, dict(self.after, text='剩余 10 秒')),
            ('increased', self.before, dict(self.after, text='剩余 11 秒')),
        ]
        for label, before, after in cases:
            with self.subTest(label=label):
                ui = Mock(report={'checks': []})
                with self.assertRaises(recovery.base.Failure):
                    recovery.check_approval_countdown(ui, before, after)
                self.assertEqual(ui.report['checks'], [])


class UnknownAcknowledgementTests(unittest.TestCase):
    scope = {'session_id': 'fixture-session'}
    keys = {'call_id': 'command-call', 'primary_event_id': 'unknown-event'}
    unresolved = {**keys, 'primary_seq': '17', 'tool': 'command.execute', 'status': 'unknown', 'effect': 'unknown',
                  'arguments_preview': 'fixture unknown-started'}
    pending = {**scope, 'unresolved': [unresolved], 'unresolved_total': 1, 'verifications': [], 'verifications_total': 0}
    read = {'id': 51, 'method': 'tool.verification.list', 'params': scope, 'http': 200, 'result': pending}
    params = {**scope, **keys, 'operation_id': 'native-operation'}
    record = {**params, 'resolution': 'acknowledged_unknown', 'event_id': 'verification-event', 'input_id': 'input'}
    stop = {'user_stopped': True, 'needs_review': False, 'budget_exhausted': False}
    reply = {'id': 53, 'method': 'tool.verification.acknowledge', 'params': params, 'http': 200,
             'result': {**scope, 'operation_id': params['operation_id'], 'verification': record,
                        'already_recorded': False, 'controls': stop}}
    stored = dict(record)
    del stored['session_id']
    reviewed = {**pending, 'unresolved': [], 'unresolved_total': 0, 'verifications': [stored], 'verifications_total': 1}
    needs_review = {'user_stopped': False, 'needs_review': True}
    operator_input = {'id': record['input_id'], **scope, 'operation_id': record['operation_id'],
                      'origin': 'operator_verification', 'consumed_by': None}
    state = {'session': {'id': scope['session_id']}, 'inputs': [operator_input], 'controls': stop,
             'effective_controls': stop, 'active_run_id': None}
    before = {**state, 'inputs': [], 'controls': needs_review, 'effective_controls': needs_review}

    def fixture(self, *, early=(), cancel=None, between=(), accepted=None, during_state=(), cancel_readback=None,
                cancelled_state=None, readback=None, state=None) -> tuple[Mock, Mock]:
        ui = Mock(report={'checks': []})
        observed = [self.reply]  # A receipt before the new workflow is never evidence for it.

        def js(_script, *args):
            if not args:
                return len(observed)
            first, end = args
            return [row for row in observed[first:end] if row['method'].startswith('tool.verification.')
                    or row['method'] in ('session.stop', 'session.resume', 'session.submit', 'session.command')]

        def confirm(_selector, *, accept, expected_text):
            self.assertIn('command.execute #17', expected_text)
            self.assertIn('既不认定成功，也不认定未执行', expected_text)
            self.assertIn('记录不会启动模型或重跑命令。', expected_text)
            observed.extend(between if accept else early)
            cursor = len(observed)
            if accept:
                observed.extend(({**self.read, 'id': 52}, self.reply) if accepted is None else accepted)
            else:
                observed.extend((self.read,) if cancel is None else cancel)
            return cursor

        def session_state():
            observed.extend(during_state)
            return self.state if state is None else state

        responses = iter((lambda: self.pending, lambda: self.before,
                          lambda: self.pending if cancel_readback is None else cancel_readback,
                          lambda: self.before if cancelled_state is None else cancelled_state,
                          lambda: self.reviewed if readback is None else readback, session_state))
        ui.js.side_effect = js
        ui.click_with_native_confirmation.side_effect = confirm
        api = Mock()
        api.rpc.side_effect = lambda *args: next(responses)()
        return ui, api

    def exercise(self, ui, api) -> None:
        with patch.object(recovery.base, 'wait_for', side_effect=lambda label, f: recovery.base.require(f(), label)):
            recovery._confirm_unknown(ui, api, self.scope)

    def test_same_native_warning_and_fresh_scoped_ack_are_verified(self) -> None:
        ui, api = self.fixture()
        self.exercise(ui, api)
        first, second = ui.click_with_native_confirmation.call_args_list
        self.assertEqual(first.args, ('#tool-outcome-acknowledge-btn',))
        self.assertEqual(first.args, second.args)
        self.assertIs(first.kwargs['accept'], False)
        self.assertIs(second.kwargs['accept'], True)
        self.assertEqual(first.kwargs['expected_text'], second.kwargs['expected_text'])
        ui.schedule_click.assert_not_called()
        self.assertEqual(api.rpc.call_args_list,
                         [call('tool.verification.list', self.scope), call('session.state', self.scope)] * 3)
        proof = ui.report['unknown_acknowledgement']
        self.assertEqual((proof['cancelled_writes'], proof['accepted_writes'], proof['http'], proof['rpc_id']), (0, 1, 200, 53))
        self.assertEqual((proof['operation_id'], proof['event_id'], proof['input_id']),
                         (self.record['operation_id'], self.record['event_id'], self.record['input_id']))
        self.assertTrue(proof['cancelled_state_unchanged'])
        self.assertEqual(proof['receipt_shape'], 'modern')
        self.assertTrue(proof['user_stopped'])
        self.assertIsNone(proof['active_run_id'])

    def test_cancel_is_read_only_and_late_writes_are_not_attributed_to_acceptance(self) -> None:
        pending_submit = {'method': 'tool.verification.submit'}
        for variant in ({'early': (self.read,)}, {'cancel': (self.read, pending_submit)},
                        {'cancel': ({**self.read, 'params': {'session_id': 'other'}},)},
                        {'cancel_readback': self.reviewed}, {'between': (pending_submit,)},
                        {'cancel': (self.read, {'method': 'session.stop'})},
                        {'cancelled_state': {**self.before, 'effective_controls': self.stop}},
                        {'cancelled_state': {**self.before, 'inputs': [self.operator_input]}}):
            with self.subTest(variant=variant):
                ui, api = self.fixture(**variant)
                with self.assertRaises(recovery.base.Failure):
                    self.exercise(ui, api)
                self.assertNotIn('unknown_acknowledgement', ui.report)
                if 'between' not in variant:
                    self.assertEqual(ui.click_with_native_confirmation.call_count, 1)

    def test_accept_requires_one_completed_fresh_ack_not_any_verification_write(self) -> None:
        result = self.reply['result']
        for changes in ({'method': 'tool.verification.submit'}, {'http': 500}, {'http': None},
                        {'error': {'code': -32602}}, {'transportError': 'lost'},
                        {'params': {**self.params, 'call_id': 'other'}},
                        {'result': {**result, 'session_id': 'other'}}, {'result': {**result, 'already_recorded': True}},
                        *({'result': {k: v for k, v in result.items() if k != missing}}
                          for missing in ('session_id', 'operation_id', 'already_recorded', 'controls')),
                        {'result': {**result, 'controls': {**self.stop, 'user_stopped': False}}},
                        {'result': {**result, 'controls': {'user_stopped': True, 'needs_review': False}}},
                        {'result': {**result, 'verification': {**self.record, 'operation_id': 'other'}}},
                        {'result': {**result, 'verification': {**self.record, 'primary_event_id': 'other'}}}):
            with self.subTest(changes=changes):
                ui, api = self.fixture(accepted=(self.read, {**self.reply, **changes}))
                with self.assertRaises(recovery.base.Failure):
                    self.exercise(ui, api)
                self.assertNotIn('unknown_acknowledgement', ui.report)

    def test_complete_legacy_receipt_is_accepted_but_a_mixed_envelope_is_not(self) -> None:
        receipt = {'verification': self.record, 'state': self.state, 'requires_resume': True}
        ui, api = self.fixture(accepted=(self.read, {**self.reply, 'result': receipt}))
        self.exercise(ui, api)
        self.assertEqual(ui.report['unknown_acknowledgement']['receipt_shape'], 'legacy')
        for mixed in ({**receipt, 'operation_id': self.params['operation_id']}, {**receipt, 'already_recorded': True},
                      {**receipt, 'requires_resume': False}):
            with self.subTest(mixed=mixed):
                ui, api = self.fixture(accepted=(self.read, {**self.reply, 'result': mixed}))
                with self.assertRaises(recovery.base.Failure):
                    self.exercise(ui, api)
                self.assertNotIn('unknown_acknowledgement', ui.report)

    def test_independent_readbacks_must_match_and_remain_idle(self) -> None:
        for variant in ({'readback': {**self.reviewed, 'verifications': [{**self.stored, 'event_id': 'other'}]}},
                        {'readback': {**self.reviewed, 'session_id': 'other'}},
                        {'state': {**self.state, 'active_run_id': 'unexpected-run'}},
                        {'state': {**self.state, 'effective_controls': {**self.stop, 'user_stopped': False}}},
                        {'state': {**self.state, 'inputs': [{**self.operator_input, 'consumed_by': 'other'}]}},
                        {'during_state': ({'method': 'session.resume'},)},
                        {'during_state': ({'method': 'tool.verification.acknowledge'},)}):
            with self.subTest(variant=variant):
                ui, api = self.fixture(**variant)
                with self.assertRaises(recovery.base.Failure):
                    self.exercise(ui, api)
                self.assertNotIn('unknown_acknowledgement', ui.report)
