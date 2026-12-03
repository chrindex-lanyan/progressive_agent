"""Evidence checks for native confirmation of a sensitive KB archive."""

import sys
import unittest
from types import ModuleType
from unittest.mock import ANY, Mock, call, patch

import browser_smoke as base
import browser_smoke_kb_export as export
from browser_smoke_webui import Browser


class KbExportConfirmationTests(unittest.TestCase):
    def test_mismatched_native_alert_is_dismissed_even_if_accept_was_requested(self):
        alert = Mock(text='unrelated confirmation')
        driver = Mock()
        driver.switch_to_alert.return_value = alert
        errors = ModuleType('marionette_driver.errors')
        errors.NoAlertPresentException = type('NoAlertPresentException', (Exception,), {})
        with (patch.dict(sys.modules, {'marionette_driver.errors': errors}),
              self.assertRaisesRegex(base.Failure, '^unexpected native confirmation text$')):
            Browser(driver, {}).take_alert(accept=True, expected_text=export._EXPORT_WARNING)
        alert.dismiss.assert_called_once_with()
        alert.accept.assert_not_called()

    @staticmethod
    def browser_with_calls():
        calls = Mock()
        browser = Browser(Mock(), {})
        browser.js, browser.click, browser.take_alert = calls.js, calls.click, calls.take_alert
        return browser, calls

    def test_export_uses_workspace_warning_and_scoped_capture(self):
        for accept in (False, True):
            with self.subTest(accept=accept):
                browser, calls = self.browser_with_calls()
                calls.js.side_effect = [7, None]
                self.assertEqual(export._confirm_export(browser, accept=accept), 7)
                self.assertEqual(calls.mock_calls, [
                    call.js(ANY), call.click('#settings-kb-export-start'),
                    call.take_alert(accept=accept, expected_text=export._EXPORT_WARNING), call.js(ANY),
                ])

    def test_failed_click_or_missing_prompt_restores_surrounding_confirm(self):
        for method in ('click', 'take_alert'):
            with self.subTest(method=method):
                browser, calls = self.browser_with_calls()
                calls.js.side_effect = [0, None]
                getattr(calls, method).side_effect = RuntimeError(method + ' failed')
                with self.assertRaisesRegex(RuntimeError, method + ' failed'):
                    browser.click_with_native_confirmation('#settings-kb-archive', accept=True,
                                                           expected_text='synthetic warning')
                self.assertEqual(calls.mock_calls[-1], call.js(ANY))
                self.assertIn('window.confirm=o.previousSmokeConfirm', calls.js.call_args.args[0])
                self.assertEqual(calls.js.call_count, 2)

    def test_no_native_reference_stops_before_any_click(self):
        browser, calls = self.browser_with_calls()
        calls.js.return_value = None
        with self.assertRaisesRegex(base.Failure, 'native confirmation unavailable'):
            export._confirm_export(browser, accept=True)
        calls.click.assert_not_called()
        calls.take_alert.assert_not_called()


class KbExportReceiptTests(unittest.TestCase):
    def setUp(self):
        self.receipt = {'method': 'kb.export', 'http': 200,
                        'params': {'scope': 'workspace', 'confirm': True, 'operation_id': 'operation'},
                        'result': {'scope': 'workspace', 'export_id': 'archive', 'operation_id': 'operation'}}

    def test_late_response_must_belong_to_a_request_after_the_cursor(self):
        ui = Mock()
        ui.js.side_effect = [[], [{'method': 'kb.export'}], [self.receipt]]
        self.assertEqual(export._read_export_start(ui, 9), self.receipt['result'])
        self.assertEqual(ui.js.call_args_list, [call(ANY, 9)] * 3)

    def test_extra_start_is_rejected_even_without_a_response(self):
        ui = Mock()
        ui.js.return_value = [self.receipt, {'method': 'kb.export'}]
        with self.assertRaisesRegex(base.Failure, 'multiple starts'):
            export._read_export_start(ui, 0)

    def test_cannot_count_wrong_scope_or_operation_as_confirmed(self):
        for variant in (
            {'http': 503},
            {'params': {**self.receipt['params'], 'confirm': False}},
            {'result': {**self.receipt['result'], 'scope': 'global'}},
            {'result': {**self.receipt['result'], 'operation_id': 'other'}},
            {'result': {**self.receipt['result'], 'export_id': ''}},
        ):
            with self.subTest(variant=variant):
                ui = Mock()
                ui.js.return_value = [{**self.receipt, **variant}]
                with self.assertRaisesRegex(base.Failure, 'fresh scoped receipt'):
                    export._read_export_start(ui, 0)


if __name__ == '__main__':
    unittest.main()
