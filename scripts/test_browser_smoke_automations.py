"""Offline regressions for the opt-in automation journey."""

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
    def test_only_the_measured_periodic_frame_is_reported_and_viewport_is_always_restored(self):
        for fail in (False, True):
            with self.subTest(fail=fail):
                ui, fixture, report = Mock(), SimpleNamespace(count=1, rejected=0, errors=0), {}
                size = [438, 611]
                ui.js.return_value = 'periodic-id'
                def check(label, expression):
                    if label == 'resume coalesces missed periods':
                        fixture.count = 2
                    if label == 'automation panel narrow layout':
                        self.assertIn(json.dumps('#automations-list [data-automation-id="periodic-id"]'), expression)
                        return size
                    return 'one-shot-id'
                ui.check.side_effect = check
                ui.snapshot.side_effect = [None, RuntimeError('bad PNG') if fail else None]
                with patch.object(automations, 'reload_selected_session'):
                    def exercise():
                        automations.exercise_automations(ui, '', '', fixture, None, report, Mock())
                    if fail:
                        with self.assertRaisesRegex(RuntimeError, 'bad PNG'):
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
