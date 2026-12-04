"""Offline regressions for the opt-in automation journey."""

from copy import deepcopy
import json
import unittest
from types import SimpleNamespace
from unittest.mock import ANY, Mock, call, patch

import browser_smoke_automations as automations


class AutomationReloadTests(unittest.TestCase):
    def test_reexecution_during_reload_fails_before_starting_periodic_case(self):
        ui, fixture, report = Mock(), SimpleNamespace(count=1), {}
        observe = Mock()
        url = 'http://fixture.invalid/#session=s1'
        ui.js.side_effect = lambda script, *_: url if script == 'return location.href;' else 0
        ui.click_with_rpc_cursor.return_value = (0, None)
        ui.check.side_effect = lambda label, _: {
            'automation session created': 's1', 'one-shot saved through real RPC': 'a1',
            'one-shot result is completed': 'r1',
        }.get(label, True)
        with (patch.object(automations, 'reload_selected_session', side_effect=lambda *_: setattr(fixture, 'count', 2)) as reload,
              self.assertRaisesRegex(automations.base.Failure, 'one-shot executed again after reload')):
            automations.exercise_automations(ui, 'http://fixture.invalid/', '', fixture, None, report, observe)
        reload.assert_called_once_with(ui, url, 's1', observe)
        self.assertNotIn(call('#automation-new'), ui.click.call_args_list)
        self.assertNotIn('automations', report)


class AutomationFrameTests(unittest.TestCase):
    def test_only_measured_frame_and_stable_delete_receipt_are_reported(self):
        for failure in (None, 'PNG', 'duplicate'):
            with self.subTest(failure=failure):
                ui, fixture, report = Mock(), SimpleNamespace(count=1, rejected=0, errors=0), {}
                size = [438, 611]
                ui.js.return_value = 'periodic-id'
                ui.click_with_rpc_cursor.return_value = (0, None)
                def check(label, expression):
                    if label == 'resume coalesces missed periods':
                        fixture.count = 2
                    if label == 'automation panel narrow layout':
                        self.assertIn(json.dumps('#automations-list [data-automation-id="periodic-id"]'), expression)
                        return size
                    return 'one-shot-id'
                ui.check.side_effect = check
                ui.snapshot.side_effect = [None, RuntimeError('bad PNG') if failure == 'PNG' else None]
                receipt = {'rpc_index': 11, 'id': 'rpc-1'}
                calls = [receipt, {'rpc_index': 22, 'id': 'late'}] if failure == 'duplicate' else [receipt]
                with (patch.object(automations, 'reload_selected_session'), patch.object(automations, 'Api'),
                      patch.object(automations, '_delete_completed_automation',
                                   return_value={'rpc_index': 11, 'rpc_id': 'rpc-1'}),
                      patch.object(automations, 'archive_calls', return_value=calls)):
                    def exercise():
                        automations.exercise_automations(ui, '', '', fixture, None, report, Mock())
                    if failure:
                        error, detail = (RuntimeError, 'bad PNG') if failure == 'PNG' else (
                            automations.base.Failure, 'automation.delete changed after the periodic readback')
                        with self.assertRaisesRegex(error, detail):
                            exercise()
                        self.assertNotIn('automations', report)
                    else:
                        exercise()
                        self.assertEqual(report['automations']['narrow_size'], size)
                self.assertEqual(ui.mock_calls[-6:], [
                    call.snapshot(None, 'automations-desktop', 1440, 1000, follow_bottom=False),
                    call.set_narrow_viewport(438), call.check('automation panel narrow layout', ANY),
                    call.snapshot(None, 'automations-narrow', 438, 900, verify=False, preserve_scroll=True, expected_size=size),
                    call.set_page_zoom(1), call.driver.set_window_rect(width=1440, height=1000)])


class AutomationDeleteTests(unittest.TestCase):
    SID, ONCE, PERIODIC = 's1', 'a1', 'a2'
    ONCE_RUN, PERIODIC_RUN = 'once-run', 'periodic-run'

    def setUp(self):
        self.once = {'session_id': self.SID, 'id': self.ONCE, 'revision': 2, 'title': '<img src=x> once',
                     'deleted': False, 'enabled': False, 'next_due_at': None, 'interval_seconds': None}
        self.periodic = {**self.once, 'id': self.PERIODIC, 'revision': 5, 'title': 'periodic edited',
                         'interval_seconds': 60, 'next_due_at': '2026-01-01T00:01:00Z'}
        self.receipt = {'rpc_index': 11, 'id': 'rpc-1', 'method': 'automation.delete', 'http': 200,
                        'params': {'session_id': self.SID, 'id': self.ONCE, 'expected_revision': 2, 'confirm': True},
                        'result': {**self.once, 'deleted': True, 'revision': 3}}

    def arrange(self, *, cancel_call=False, cancel_rows=None, after_rows=None, history=None, late=False):
        ui, api = Mock(), Mock()
        ui.click_with_rpc_cursor.return_value = (20, None)
        observed = []

        def confirm(_selector, *, accept, **_kwargs):
            if accept:
                observed.append(self.receipt)
            elif cancel_call:
                observed.append({**self.receipt, 'rpc_index': 8, 'http': 200, 'error': {'code': -32009}})
            return 11 if accept else 7

        def result(label, _expression):
            if late and label == 'periodic has exactly one catch-up receipt':
                observed.append({**self.receipt, 'rpc_index': 21, 'id': 'rpc-2'})
            return True

        ui.click_with_native_confirmation.side_effect = confirm
        ui.check.side_effect = result
        before = [self.once, self.periodic]

        def listing(rows):
            return {'session_id': self.SID, 'automations': rows}

        def completed(automation_id, run_id):
            binding = {'session_id': self.SID, 'automation_id': automation_id}
            return {**binding, 'offset': 0, 'has_more': False,
                    'runs': [{**binding, 'run_id': run_id, 'status': 'completed'}]}

        api.rpc.side_effect = [listing(before), completed(self.PERIODIC, self.PERIODIC_RUN),
                               listing(before if cancel_rows is None else cancel_rows),
                               listing([self.periodic] if after_rows is None else after_rows),
                               completed(self.ONCE, self.ONCE_RUN if history is None else history)]
        patcher = patch.object(automations, 'archive_calls', side_effect=lambda *_: deepcopy(observed))
        return ui, api, patcher

    def delete(self, ui, api, patcher):
        with patcher:
            return automations._delete_completed_automation(ui, api, self.SID, self.ONCE, self.PERIODIC, self.ONCE_RUN)

    def test_cancel_then_confirm_uses_scoped_readbacks_and_same_periodic_run(self):
        ui, api, patcher = self.arrange()
        result = self.delete(ui, api, patcher)
        selector = '#automations-list [data-automation-id="a1"] button:nth-child(4)'
        warning = '删除此自动化？已入队或运行中的任务保留，可用会话停止控制。'
        self.assertEqual(ui.click_with_native_confirmation.call_args_list, [
            call(selector, accept=accept, expected_text=warning, trusted_cursor=True) for accept in (False, True)])
        self.assertEqual(api.rpc.call_args_list, [
            call('automation.list', {'session_id': self.SID}),
            call('automation.runs', {'session_id': self.SID, 'id': self.PERIODIC, 'offset': 0, 'limit': 20}),
            call('automation.list', {'session_id': self.SID}),
            call('automation.list', {'session_id': self.SID}),
            call('automation.runs', {'session_id': self.SID, 'id': self.ONCE, 'offset': 0, 'limit': 20})])
        ui.click_with_rpc_cursor.assert_called_once_with('#automations-list [data-automation-id="a2"] button:nth-child(3)')
        self.assertEqual(ui.check.call_args.args[0], 'periodic has exactly one catch-up receipt')
        self.assertIn('"s1","a2","periodic-run"', ui.check.call_args.args[1])
        self.assertIn('completed.length===1', ui.check.call_args.args[1])
        self.assertEqual(result, {'cancel_rpc_cursor': 7, 'cancel_delete_requests': 0, 'rpc_cursor': 11, 'rpc_index': 11,
                                  'rpc_id': 'rpc-1', 'delete_requests': 1, 'revision_before': 2, 'revision_after': 3,
                                  'deleted_history_run_id': self.ONCE_RUN, 'periodic_run_id': self.PERIODIC_RUN})

    def test_cancel_rejects_even_a_failed_request_or_unobserved_stored_change(self):
        for args in ({'cancel_call': True}, {'cancel_rows': [self.periodic]}):
            with self.subTest(args=args):
                ui, api, patcher = self.arrange(**args)
                with self.assertRaisesRegex(automations.base.Failure, 'cancellation changed stored definitions or issued'):
                    self.delete(ui, api, patcher)
                self.assertEqual(ui.click_with_native_confirmation.call_count, 1)
                self.assertFalse(ui.click_with_native_confirmation.call_args.kwargs['accept'])

    def test_confirmation_rejects_early_duplicate_or_mismatched_receipts(self):
        early = {**self.receipt, 'rpc_index': 10}
        with self.assertRaisesRegex(automations.base.Failure, 'before its trusted confirmation click'):
            automations._require_delete_receipt([early], 11, self.once)
        with self.assertRaisesRegex(automations.base.Failure, 'exactly one delete request'):
            automations._require_delete_receipt([self.receipt, {**self.receipt, 'rpc_index': 12}], 11, self.once)
        for field, key, value in [('params', 'session_id', 'another'), ('params', 'id', self.PERIODIC),
                                  ('params', 'expected_revision', 1), ('params', 'confirm', 1),
                                  ('result', 'revision', 2), ('result', 'deleted', False),
                                  ('result', 'enabled', True), ('result', 'id', self.PERIODIC)]:
            with self.subTest(field=field, key=key, value=value):
                bad = {**self.receipt, field: {**self.receipt[field], key: value}}
                with self.assertRaisesRegex(automations.base.Failure, 'successful CAS tombstone'):
                    automations._require_delete_receipt([bad], 11, self.once)

    def test_readback_rejects_changed_survivor_or_replaced_one_shot_history(self):
        for args, message in [({'after_rows': [{**self.periodic, 'revision': 6}]}, 'unchanged periodic definition'),
                              ({'history': 'another-run'}, 'lost its original completed run')]:
            with self.subTest(args=args), self.assertRaisesRegex(automations.base.Failure, message):
                self.delete(*self.arrange(**args))

    def test_late_duplicate_after_periodic_read_is_rejected(self):
        with self.assertRaisesRegex(automations.base.Failure, 'additional request after confirmation'):
            self.delete(*self.arrange(late=True))
