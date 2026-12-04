"""Regression for the default browser entry handoff to first send."""

import unittest
from unittest.mock import ANY, Mock, call

from browser_smoke_default_entry import exercise_default_entry


class DefaultBrowserEntryTests(unittest.TestCase):
    def test_returns_the_selected_session_after_the_existing_entry_checks(self) -> None:
        flow = Mock()
        ui = flow.ui
        endpoint = 'http://127.0.0.1:32100'
        token = 'entry-fixture-token'
        session_id = 'selected-fixture-session'
        ui.js.side_effect = [True, True, True, session_id]

        self.assertEqual(exercise_default_entry(ui, endpoint, token, flow.observe, flow.count), session_id)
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
            call.ui.check('topbar workbench menu owns the single settings entry', ANY),
            call.ui.js(ANY),
            call.ui.check('topbar workbench menu closes on Escape', ANY),
            call.count(0, 'boot performs no provider calls', 0),
            call.ui.check('create and search start collapsed', ANY),
            call.ui.click('#create-session-toggle'),
            call.ui.check('plus expands create without opening search', ANY),
            call.ui.type('#session-title', 'draft-to-clear'),
            call.ui.click('#session-search-toggle'),
            call.ui.check('search expands while preserving the collapsed create draft', ANY),
            call.ui.js(ANY),
            call.ui.check('Escape collapses search and restores icon focus', ANY),
            call.ui.js(ANY),
            call.ui.type('#session-title', 'Browser smoke fixture'),
            call.ui.click('#create-session-btn'),
            call.ui.check('first session created', ANY),
            call.ui.check('passive RPC observation active', ANY),
            call.ui.click('#session-list .session-item'),
            call.ui.check('first session selected and ready', ANY),
            call.ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;"),
            call.ui.check('activity details and controls start folded with a compact normal state', ANY),
            call.ui.panel('#activity-details'),
            call.ui.check('expanded activity exposes real queue run and control state', ANY),
            call.ui.check('activity input queue visible and empty', ANY),
        ])
