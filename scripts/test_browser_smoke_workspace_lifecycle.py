"""Offline regressions for the isolated workspace lifecycle journey."""

import unittest
from copy import deepcopy
from unittest.mock import Mock, call, patch

import browser_smoke_webui as webui
import browser_smoke_workspace_lifecycle as lifecycle


_OPERATION = '178f4e44-e593-4c52-b207-b06451eba838'
_ACTIVE = {'workspace_id': 'fixture-workspace', 'workspace_dir': '/fixture/project',
           'revision': 1, 'lifecycle': 'active', 'path_utf8': True, 'execution_available': True}
_ARCHIVED = {**_ACTIVE, 'revision': 2, 'lifecycle': 'archived', 'execution_available': False}


def readback(workspace, running=()):
    return {'workspace': workspace, 'running_session_ids': list(running)}


def receipt():
    return {'rpc_index': 8, 'method': 'workspace.archive', 'http': 200, 'params': {
        'workspace_id': _ACTIVE['workspace_id'], 'confirm': True, 'expected_revision': 1,
        'operation_id': _OPERATION,
    }, 'result': {'workspace': deepcopy(_ARCHIVED), 'operation_id': _OPERATION,
                  'changed': True, 'requires_resume': True}}


def immediate_wait(_label, predicate):
    value = predicate()
    if not value:
        raise AssertionError('fixture receipt never arrived')
    return value


class WorkspaceReceiptTests(unittest.TestCase):
    def verify(self, writes):
        return lifecycle.require_workspace_receipt(writes, 7, 'archive', _ACTIVE, _ARCHIVED)

    def test_one_receipt_matches_the_workspace_and_new_revision(self):
        self.assertEqual(self.verify([receipt()]), _OPERATION)

    def test_no_write_or_second_attempt_including_same_idempotent_receipt_is_rejected(self):
        for writes in ([], [receipt(), {**receipt(), 'rpc_index': 9}],
                       [receipt(), {'method': 'workspace.restore', 'rpc_index': 9}]):
            with self.subTest(writes=writes), self.assertRaisesRegex(lifecycle.base.Failure, 'exactly one'):
                self.verify(writes)

    def test_early_wrong_action_failed_or_unbound_receipts_are_rejected(self):
        cases = {'early': lambda row: row.update(rpc_index=6),
                 'other action': lambda row: row.update(method='workspace.restore'),
                 'http failure': lambda row: row.update(http=409),
                 'rpc failure': lambda row: row.update(error={'code': -1}),
                 'no result': lambda row: row.pop('result'),
                 'cancel': lambda row: row['params'].update(confirm=False),
                 'false boolean confirm': lambda row: row['params'].update(confirm=1),
                 'other identity': lambda row: row['params'].update(workspace_id='other'),
                 'stale request': lambda row: row['params'].update(expected_revision=2),
                 'noninteger revision': lambda row: row['params'].update(expected_revision=True),
                 'operation mismatch': lambda row: row['result'].update(operation_id='other'),
                 'unchanged': lambda row: row['result'].update(changed=False),
                 'resume not required': lambda row: row['result'].update(requires_resume=False),
                 'other directory': lambda row: row['result']['workspace'].update(workspace_dir='/other'),
                 'wrong execution flag': lambda row: row['result']['workspace'].update(execution_available=True),
                 'old revision': lambda row: row['result']['workspace'].update(revision=1)}
        for name, alter in cases.items():
            with self.subTest(name=name), self.assertRaisesRegex(lifecycle.base.Failure, 'successful CAS receipt'):
                row = receipt()
                alter(row)
                self.verify([row])


class WorkspaceTransitionTests(unittest.TestCase):
    def setUp(self):
        self.ui, self.api = Mock(), Mock()
        self.ui.click_with_native_confirmation.side_effect = [5, 7]

    def test_cancel_wrong_persistent_state_or_lifecycle_write_prevents_acceptance(self):
        for state, writes in ((readback(_ARCHIVED), []), (readback(_ACTIVE), [receipt()]),
                              (readback(_ACTIVE, ('active-run',)), [])):
            with self.subTest(state=state, writes=writes), patch.object(
                    lifecycle, 'archive_calls', side_effect=[[], writes]):
                self.ui.reset_mock()
                self.ui.click_with_native_confirmation.side_effect = [5, 7]
                self.api.rpc.return_value = state
                with self.assertRaisesRegex(lifecycle.base.Failure, 'cancellation changed stored state'):
                    lifecycle.confirm_workspace_transition(self.ui, self.api, 'archive', _ACTIVE, [])
                self.assertEqual(self.ui.click_with_native_confirmation.call_args_list, [
                    call('#workspace-lifecycle-archive', accept=False, expected_text=lifecycle._WARNINGS['archive'],
                         trusted_cursor=True)])

    def test_receipt_without_independent_idle_readback_cannot_pass(self):
        self.api.rpc.side_effect = [readback(_ACTIVE), readback(_ARCHIVED, ('active-run',))]
        with (patch.object(lifecycle, 'archive_calls', side_effect=[[], [], [], [receipt()], [receipt()]]),
              patch.object(lifecycle.base, 'wait_for', side_effect=immediate_wait),
              self.assertRaisesRegex(lifecycle.base.Failure, 'independent workspace readback')):
            lifecycle.confirm_workspace_transition(self.ui, self.api, 'archive', _ACTIVE, [])

    def test_write_between_cancellation_and_accepted_dialog_is_rejected(self):
        self.api.rpc.side_effect = [readback(_ACTIVE), readback(_ARCHIVED)]
        early = {**receipt(), 'rpc_index': 6}
        with (patch.object(lifecycle, 'archive_calls', side_effect=[[], [], [early]]),
              patch.object(lifecycle.base, 'wait_for') as wait,
              self.assertRaisesRegex(lifecycle.base.Failure, 'before its trusted confirmation click')):
            lifecycle.confirm_workspace_transition(self.ui, self.api, 'archive', _ACTIVE, [])
        wait.assert_not_called()

    def test_peer_requires_successful_same_workspace_readback_after_its_cursor(self):
        rows = [{'rpc_index': 11, 'http': 503, 'result': readback(_ARCHIVED)},
                {'rpc_index': 12, 'http': 200, 'result': readback(_ACTIVE)},
                {'rpc_index': 13, 'http': 200, 'result': readback({**_ARCHIVED, 'workspace_id': 'other'})},
                {'rpc_index': 14, 'http': 200, 'result': readback(_ARCHIVED)}]
        with (patch.object(lifecycle, 'archive_calls', return_value=rows) as observed,
              patch.object(lifecycle.base, 'wait_for', side_effect=immediate_wait)):
            self.assertEqual(lifecycle.wait_for_peer_workspace(self.ui, 10, _ARCHIVED), 14)
        observed.assert_called_once_with(self.ui, 'workspace.get', cursor=10)


class NativeConfirmationCursorTests(unittest.TestCase):
    selector = '#workspace-lifecycle-restore'
    warning = lifecycle._WARNINGS['restore']

    def test_validated_modal_closes_before_returning_trusted_cursor(self):
        ui = webui.Browser(Mock(), {})
        trace = []

        def inspect(script, *_):
            if 'return o.rpc.length' in script:
                trace.append('preflight')
                return 7
            if 'event.isTrusted' in script:
                trace.append('arm')
            if script.startswith('return window.__smokeTakeClickCursor'):
                trace.append('sample')
                return [9, None]
            if 'delete o.previousSmokeConfirm' in script:
                trace.append('restore confirm')

        with (patch.object(ui, 'js', side_effect=inspect),
              patch.object(ui, 'click', side_effect=lambda _: trace.append('click')),
              patch.object(ui, 'take_alert', side_effect=lambda **_: trace.append('modal')) as modal):
            self.assertEqual(ui.click_with_native_confirmation(self.selector, accept=False,
                         expected_text=self.warning, trusted_cursor=True), 9)
        modal.assert_called_once_with(accept=False, expected_text=self.warning)
        self.assertEqual(trace, ['preflight', 'arm', 'click', 'modal', 'sample', 'restore confirm'])

    def test_without_opt_in_the_native_helper_preserves_existing_cursor(self):
        ui = webui.Browser(Mock(), {})
        with (patch.object(ui, 'js', side_effect=[8, None]) as js, patch.object(ui, 'click') as click,
              patch.object(ui, 'take_alert') as modal, patch.object(ui, 'click_with_rpc_cursor') as trusted):
            self.assertEqual(ui.click_with_native_confirmation(self.selector, accept=True, expected_text=self.warning), 8)
        click.assert_called_once_with(self.selector)
        modal.assert_called_once_with(accept=True, expected_text=self.warning)
        trusted.assert_not_called()
        self.assertIn('delete o.previousSmokeConfirm', js.call_args.args[0])

    def test_dialog_error_disarms_trusted_capture_and_restores_confirm(self):
        ui = webui.Browser(Mock(), {})
        with (patch.object(ui, 'js', side_effect=[8, None, None, None]) as js, patch.object(ui, 'click'),
              patch.object(ui, 'take_alert', side_effect=webui.base.Failure('wrong dialog')),
              self.assertRaisesRegex(webui.base.Failure, 'wrong dialog')):
            ui.click_with_native_confirmation(self.selector, accept=True, expected_text=self.warning, trusted_cursor=True)
        self.assertIn('__smokeTakeClickCursor?.()', js.call_args_list[-2].args[0])
        self.assertIn('delete o.previousSmokeConfirm', js.call_args_list[-1].args[0])


if __name__ == '__main__':
    unittest.main()
