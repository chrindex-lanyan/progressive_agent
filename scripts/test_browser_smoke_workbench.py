"""Focused offline regressions for the owned Workbench reload checks."""
import contextlib
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, call, patch

import browser_smoke_workbench as workbench
from browser_smoke import Failure


class WorkbenchReloadTests(unittest.TestCase):
    scope = ('work-a', 'session-a')
    peer = ('work-b', 'session-b')
    stamps = ['序号 2 · 2026-12-04 08:20:30 UTC', '序号 8 · 2026-12-04 08:20:31 UTC']

    def setUp(self):
        self.session = {'workspace_id': self.scope[0], 'id': self.scope[1], 'title': 'the selected session'}
        self.state = {'session': self.session, 'active_run_id': None,
                      'inputs': [{'id': 'input-a'}], 'runs': [{'id': 'run-a', 'status': 'completed'}]}
        self.messages = [
            {'event_id': 'explicit-input', 'seq': 2, 'created_at': '2026-12-04T08:20:30Z',
             'message': {'role': 'user', 'content': 'encoded context'}, 'display_content': 'original plain text'},
            {'event_id': 'completed-output', 'seq': '8', 'created_at': '2026-12-04T08:20:31Z',
             'message': {'role': 'assistant', 'content': 'finished'}},
        ]
        self.page = {'session_id': self.scope[1], 'messages': self.messages, 'has_more': False,
                     'late_messages': [], 'late_messages_truncated': False}
        self.checkpoint = {'session': self.session, 'inputs': self.state['inputs'],
                           'runs': self.state['runs'], 'messages': self.messages}

    def test_checkpoints_read_the_complete_page_through_the_explicit_workspace(self):
        api = Mock()
        api.rpc.side_effect = [self.state, self.page]
        self.assertEqual(workbench.workspace_reload_checkpoint(api, self.scope), self.checkpoint)
        self.assertEqual(api.rpc.call_args_list, [
            call('session.state', {'session_id': self.scope[1]}, self.scope[0]),
            call('session.transcript', {'session_id': self.scope[1], 'after_seq': '0', 'limit': 128}, self.scope[0]),
        ])

    def test_wrong_session_or_unsettled_turn_cannot_be_a_reload_baseline(self):
        for change in ({'session': {**self.session, 'workspace_id': self.peer[0]}},
                       {'session': {**self.session, 'id': self.peer[1]}}, {'active_run_id': 'live'},
                       {'runs': [{'status': 'failed'}]}, {'inputs': []}):
            with self.subTest(change=change):
                api = Mock()
                api.rpc.return_value = {**self.state, **change}
                with self.assertRaisesRegex(Failure, 'original workspace and its one completed turn'):
                    workbench.workspace_reload_checkpoint(api, self.scope)
                api.rpc.assert_called_once()

    def test_wrong_or_partial_transcript_is_not_a_complete_readback(self):
        for change in ({'session_id': self.peer[1]}, {'has_more': True}, {'late_messages': self.messages[:1]},
                       {'late_messages_truncated': True}, {'messages': []}):
            with self.subTest(change=change):
                api = Mock()
                api.rpc.side_effect = [self.state, {**self.page, **change}]
                with self.assertRaisesRegex(Failure, 'complete original session transcript'):
                    workbench.workspace_reload_checkpoint(api, self.scope)

    def test_view_uses_original_visible_body_and_unformatted_event_identity(self):
        url = 'http://127.0.0.1/#workspace=work-a&session=session-a'
        ui = Mock()
        ui.js.return_value = self.stamps
        self.assertEqual(workbench.workspace_reload_view(ui, self.scope, url, self.checkpoint), self.stamps)
        self.assertEqual(ui.js.call_args.args[1:], (self.scope, url, self.session['title'], [
            ['user', 'explicit-input', '2', '2026-12-04T08:20:30Z', 'original plain text'],
            ['assistant', 'completed-output', '8', '2026-12-04T08:20:31Z', 'finished'],
        ]))

    def test_view_refuses_to_compare_truncated_body(self):
        for field in ('display_truncated', 'body_truncated', 'truncated'):
            with self.subTest(field=field):
                ui = Mock()
                checkpoint = {**self.checkpoint, 'messages': [{**self.messages[0], field: True}, self.messages[1]]}
                with self.assertRaisesRegex(Failure, 'cannot compare truncated text'):
                    workbench.workspace_reload_view(ui, self.scope, 'same URL', checkpoint)
                ui.js.assert_not_called()

    def test_real_reload_is_bracketed_by_both_checkpoints_and_no_model_attempt(self):
        peer_checkpoint = {**self.checkpoint, 'session': {'workspace_id': self.peer[0], 'id': self.peer[1]}}
        for failure in (None, 'scope', 'stamps', 'peer', 'model'):
            with self.subTest(failure=failure), contextlib.ExitStack() as stack:
                hooks = Mock()
                ui = Mock()
                ui.js.return_value = 'http://127.0.0.1/#workspace=work-a&session=session-a'
                api, model = Mock(), SimpleNamespace(requests=['POST'])
                hooks.checkpoint.side_effect = [self.checkpoint, peer_checkpoint, self.checkpoint,
                    {**peer_checkpoint, 'messages': []} if failure == 'peer' else peer_checkpoint]
                hooks.view.side_effect = [self.stamps, [] if failure == 'stamps' else self.stamps]
                if failure == 'model':
                    hooks.reload.side_effect = lambda _: model.requests.append('GET')
                stack.enter_context(patch.object(workbench, 'route', return_value=self.peer if failure == 'scope' else self.scope))
                stack.enter_context(patch.object(workbench, 'workspace_reload_checkpoint', hooks.checkpoint))
                stack.enter_context(patch.object(workbench, 'workspace_reload_view', hooks.view))
                stack.enter_context(patch.object(workbench, 'reload_session_document', hooks.reload))
                stack.enter_context(patch('builtins.print'))
                if failure:
                    message = {'scope': 'selected workspace/session URL', 'stamps': 'timestamp or sequence',
                               'peer': 'changed a workspace transcript', 'model': 'model request or probe'}[failure]
                    with self.assertRaisesRegex(Failure, message):
                        workbench.reload_workbench_session(ui, api, model, self.scope, self.peer)
                    if failure == 'scope':
                        hooks.reload.assert_not_called()
                    continue
                result = workbench.reload_workbench_session(ui, api, model, self.scope, self.peer)
                self.assertEqual(result, (self.messages, self.stamps, peer_checkpoint))
                view = call.view(ui, self.scope, ui.js.return_value, self.checkpoint)
                scoped_reads = [call.checkpoint(api, self.scope), call.checkpoint(api, self.peer)]
                self.assertEqual(hooks.mock_calls, [*scoped_reads, view, call.reload(ui), view, *scoped_reads])


if __name__ == '__main__':
    unittest.main()
