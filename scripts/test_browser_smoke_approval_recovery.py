"""Only deep smoke should wait on the pending command's approval countdown."""

import unittest
from unittest.mock import Mock, call, patch

import browser_smoke_approval_recovery as recovery


class ApprovalCountdownTests(unittest.TestCase):
    def test_default_neither_reads_clock_nor_waits(self):
        ui = Mock()
        with patch.object(recovery.time, 'sleep') as sleep:
            self.assertEqual(recovery._sample_countdown(ui, False), (None, None))
        ui.js.assert_not_called()
        sleep.assert_not_called()

    def test_deep_returns_actual_readings_on_either_side_of_wait(self):
        events = Mock()
        events.read.side_effect = ['剩余 10 秒', '剩余 8 秒']
        ui = Mock(js=events.read)
        with patch.object(recovery.time, 'sleep', events.wait):
            self.assertEqual(recovery._sample_countdown(ui, True), ('剩余 10 秒', '剩余 8 秒'))
        selector, = events.read.call_args.args
        self.assertIn('.approval-item .approval-remaining', selector)
        self.assertEqual(events.mock_calls, [call.read(selector), call.wait(2.2), call.read(selector)])
