"""Evidence checks for native confirmation of a sensitive KB archive."""

import sys
import unittest
from types import ModuleType
from unittest.mock import ANY, Mock, call, patch

import browser_smoke as base
import browser_smoke_kb_export as export
from browser_smoke_browser import Browser
from browser_smoke_export_assets import verify_asset_pages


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


class KbExportDownloadTests(unittest.TestCase):
    @staticmethod
    def page(index=10, offset=0, length=4, total=6):
        end = offset + length
        return {'rpc_index': index, 'http': 200,
                'params': {'scope': 'workspace', 'export_id': 'first', 'reference': {'bytes': total, 'sha256': 'a' * 64},
                           'offset': offset, 'limit': 65_536},
                'result': {'bytes': total, 'decoded_bytes': length, 'next_offset': end, 'eof': end == total}}

    @staticmethod
    def check(pages, total=6):
        return verify_asset_pages(pages, 10, {'scope': 'workspace', 'export_id': 'first'},
                                  {'bytes': total, 'sha256': 'a' * 64}, 'KB export')

    def test_download_accepts_contiguous_single_and_multiple_pages(self):
        self.assertEqual(self.check([self.page(length=6)]), [6])
        self.assertEqual(self.check([self.page(), self.page(index=13, offset=4, length=2)]), [4, 2])

    def test_implicit_or_duplicate_requests_fail_even_when_the_zip_matches(self):
        correct = self.page(length=6)
        with self.assertRaisesRegex(base.Failure, 'no asset request'):
            self.check([])
        for pages in ([{**correct, 'rpc_index': 9}], [correct, correct],
                      [{'rpc_index': 8, 'http': 503}, correct]):
            with self.subTest(pages=pages), self.assertRaisesRegex(base.Failure, 'before|preceded|out of order'):
                self.check(pages)

    def test_failed_pending_or_wrong_archive_pages_are_not_confirmation(self):
        correct = self.page(length=6)
        changes = ({'http': None}, {'http': 503}, {'error': {'code': -32602}}, {'transportError': 'fixture failed'},
                   {'params': {**correct['params'], 'scope': 'global'}},
                   {'params': {**correct['params'], 'export_id': 'second'}},
                   {'params': {**correct['params'], 'reference': {'bytes': 6, 'sha256': 'b' * 64}}})
        for change in changes:
            with (self.subTest(change=change),
                  self.assertRaisesRegex(base.Failure, 'successful receipt for the confirmed archive')):
                self.check([{**correct, **change}])

    def test_ranges_byte_counts_and_eof_cannot_be_inferred_from_the_local_file(self):
        front = self.page()
        tail = self.page(index=13, offset=4, length=2)
        changes = ({'params': {**tail['params'], 'offset': 3}}, {'params': {**tail['params'], 'limit': 1}},
                   {'result': {**tail['result'], 'bytes': 7}}, {'result': {**tail['result'], 'decoded_bytes': None}},
                   {'result': {**tail['result'], 'next_offset': 5}}, {'result': {**tail['result'], 'eof': False}})
        for change in changes:
            with self.subTest(change=change), self.assertRaisesRegex(base.Failure, 'contiguous bounded download'):
                self.check([front, {**tail, **change}])
        with self.assertRaisesRegex(base.Failure, 'contiguous bounded download'):
            self.check([{**front, 'result': {**front['result'], 'eof': True}}, tail])
        with self.assertRaisesRegex(base.Failure, 'do not cover the archive'):
            self.check([front])


if __name__ == '__main__':
    unittest.main()
