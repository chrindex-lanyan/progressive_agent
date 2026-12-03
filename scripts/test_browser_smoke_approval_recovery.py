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
