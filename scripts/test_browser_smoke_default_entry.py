"""Regression for the default browser entry handoff to first send."""

from collections.abc import Mapping
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import ANY, Mock, call, patch

from browser_smoke import Failure
from browser_smoke_default_entry import _dismiss_with_native_escape, exercise_default_entry


class DefaultBrowserEntryTests(unittest.TestCase):
    def test_returns_the_selected_session_after_the_existing_entry_checks(self) -> None:
        flow = Mock()
        ui = flow.ui
        endpoint = 'http://127.0.0.1:32100'
        token = 'entry-fixture-token'
        session_id = 'selected-fixture-session'
        ui.report = {}
        ui.js.side_effect = [True, session_id]
        menu = {'target': 'settings-btn', 'trusted': True, 'restored_focus': 'app-menu-btn'}
        search = {'target': 'session-search', 'trusted': True, 'restored_focus': 'session-search-toggle'}
        flow.dismiss.side_effect = [menu, search]

        with patch('browser_smoke_default_entry._dismiss_with_native_escape', flow.dismiss):
            self.assertEqual(exercise_default_entry(ui, endpoint, token, flow.observe, flow.count), session_id)
        self.assertEqual(ui.report, {'default_entry_escape': {'menu': menu, 'search': search}})
        search_dismissed = flow.dismiss.call_args.kwargs['dismissed']
        self.assertIn("document.querySelector('#create-session-form').hidden", search_dismissed)
        self.assertIn("document.querySelector('#session-title').value==='draft-to-clear'", search_dismissed)
        self.assertEqual(flow.mock_calls, [
            call.ui.driver.set_window_rect(width=1440, height=1000),
            call.ui.driver.navigate(endpoint),
            call.ui.check('login form', ANY),
            call.observe(ui),
            call.ui.type('#token-input', token),
            call.ui.click('#login-btn'),
            call.ui.check('login clears token', ANY),
            call.ui.check('capabilities loaded', ANY),
            call.ui.open_menu(),
            call.ui.check('sidebar footer workbench menu owns the single settings entry', ANY),
            call.dismiss(ui, surface='#app-menu', focus='button:not([hidden]):not([disabled])',
                         restore='app-menu-btn', label='sidebar footer workbench menu closes on Escape', dismissed=ANY),
            call.count(0, 'boot performs no provider calls', 0),
            call.ui.check('create and search start collapsed', ANY),
            call.ui.click('#create-session-toggle'),
            call.ui.check('plus expands create without opening search', ANY),
            call.ui.type('#session-title', 'draft-to-clear'),
            call.ui.click('#session-search-toggle'),
            call.ui.check('search expands while preserving the collapsed create draft', ANY),
            call.dismiss(ui, surface='#session-search-panel', focus='#session-search',
                         restore='session-search-toggle', label='Escape collapses search and restores icon focus',
                         dismissed=ANY),
            call.ui.js("document.querySelector('#session-title').value='';return true;"),
            call.ui.type('#session-title', 'Browser smoke fixture'),
            call.ui.click('#create-session-btn'),
            call.ui.check('first session created', ANY),
            call.ui.check('passive RPC observation active', ANY),
            call.ui.click('#session-list .session-item'),
            call.ui.check('first session selected and ready', ANY),
            call.ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;"),
            call.ui.check('activity details and composer run menu start folded with a compact normal state', ANY),
            call.ui.panel('#activity-details'),
            call.ui.check('expanded activity exposes real queue run state and composer exposes run actions', ANY),
            call.ui.check('activity input queue visible and empty', ANY),
        ])


class DefaultEntryNativeEscapeTests(unittest.TestCase):
    take = 'return window.__smokeTakeEntryEscape?.()??null;'
    valid = [True, True, 'menu-item']

    def setUp(self) -> None:
        self.ui = Mock()
        self.ui.report = {}
        self.key = self.ui.driver.actions.sequence.return_value
        self.key.key_down.return_value = self.key
        self.key.key_up.return_value = self.key
        self.ui.check.return_value = 'menu-toggle'
        keys = SimpleNamespace(Keys=SimpleNamespace(ESCAPE='fixture-escape'))
        self.enterContext(patch.dict(sys.modules, {'marionette_driver.keys': keys}))

    def dismiss(self) -> Mapping[str, object]:
        return _dismiss_with_native_escape(self.ui, surface='#menu', focus='button', restore='menu-toggle',
                                           label='close menu', dismissed='document.querySelector("#menu").hidden')

    def test_uses_current_focus_and_records_native_event_before_checking_close(self) -> None:
        self.ui.js.side_effect = ['menu-item', [self.valid]]
        self.assertEqual(self.dismiss(), {'target': 'menu-item', 'trusted': True, 'restored_focus': 'menu-toggle'})
        self.assertEqual(self.ui.mock_calls, [
            call.js(ANY, '#menu', 'button'),
            call.driver.actions.sequence('key', 'default-entry-escape'),
            call.driver.actions.sequence().key_down('fixture-escape'),
            call.driver.actions.sequence().key_up('fixture-escape'),
            call.driver.actions.sequence().perform(),
            call.js(self.take),
            call.check('close menu', '(document.querySelector("#menu").hidden)'
                       ' && document.activeElement?.id==="menu-toggle" ? document.activeElement.id : null'),
        ])

    def test_does_not_send_keys_if_expected_open_focus_is_absent(self) -> None:
        self.ui.js.return_value = None
        with self.assertRaisesRegex(Failure, 'open surface lacks expected focus'):
            self.dismiss()
        self.ui.driver.actions.sequence.assert_not_called()
        self.ui.check.assert_not_called()

    def test_rejects_missing_synthetic_misdirected_duplicate_or_non_boolean_events(self) -> None:
        for events in (None, [], [[False, True, 'menu-item']], [[True, False, 'menu-item']],
                       [[True, True, 'other-item']], [self.valid, self.valid], [[1, True, 'menu-item']]):
            with self.subTest(events=events):
                self.ui.js.side_effect = ['menu-item', events]
                with self.assertRaisesRegex(Failure, 'expected one trusted Escape'):
                    self.dismiss()
        self.ui.check.assert_not_called()

    def test_preserves_key_error_when_observer_cleanup_fails(self) -> None:
        self.ui.js.side_effect = ['menu-item', RuntimeError('observer unavailable')]
        self.key.perform.side_effect = RuntimeError('key action failed')
        with self.assertRaisesRegex(RuntimeError, 'key action failed'):
            self.dismiss()
        self.ui.js.assert_called_with(self.take)
        self.ui.check.assert_not_called()

    def test_retries_only_cleanup_if_observer_install_reply_fails(self) -> None:
        self.ui.js.side_effect = [RuntimeError('arm reply failed'), None]
        with self.assertRaisesRegex(RuntimeError, 'arm reply failed'):
            self.dismiss()
        self.assertEqual(self.ui.js.call_args_list, [call(ANY, '#menu', 'button'), call(self.take)])
        self.key.perform.assert_not_called()
        self.ui.check.assert_not_called()

    def test_retries_only_cleanup_if_observer_take_reply_fails(self) -> None:
        self.ui.js.side_effect = ['menu-item', RuntimeError('take reply failed'), None]
        with self.assertRaisesRegex(RuntimeError, 'take reply failed'):
            self.dismiss()
        self.assertEqual(self.ui.js.call_args_list, [call(ANY, '#menu', 'button'), call(self.take), call(self.take)])
        self.key.perform.assert_called_once_with()
        self.ui.check.assert_not_called()
