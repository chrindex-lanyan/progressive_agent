"""Regressions for binding session exports to this download and this replay."""

import hashlib
from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch
from zipfile import ZipFile

import browser_smoke_session_export as exports


def archive_bytes(content):
    buffer = BytesIO()
    with ZipFile(buffer, 'w') as bundle:
        bundle.writestr('fixture.txt', content)
    return buffer.getvalue()


class SessionExportTests(unittest.TestCase):
    def test_other_valid_zip_of_same_size_and_name_is_not_verified(self):
        expected, other = archive_bytes('A'), archive_bytes('B')
        self.assertEqual(len(expected), len(other))
        with TemporaryDirectory() as directory:
            downloads = Path(directory)
            ui = Mock(report={'checks': []})
            ui.js.side_effect = [1, [], []]
            ui.check.side_effect = [True, {'filename': 's.zip', 'bytes': len(expected),
                                           'sha256': hashlib.sha256(expected).hexdigest()}]

            def start(button):
                self.assertEqual(button, '#export-start-btn')
                (downloads / 's.zip').write_bytes(other)
                return 2, None

            ui.click_with_rpc_cursor.side_effect = start
            with patch.object(exports.base, 'verify_archive') as verify:
                with self.assertRaisesRegex(exports.base.Failure, 'differs from export receipt'):
                    exports.exercise_full_export(ui, 's', downloads, None, None, [])
            verify.assert_not_called()
            self.assertNotIn('offline', ui.report)
            self.assertEqual(ui.report['checks'], [])

    @staticmethod
    def transfer(size=6):
        reference = {'bytes': size, 'sha256': 'a' * 64}
        receipt = {**reference, 'rpc_id': 7, 'session_id': 's', 'operation_id': 'first', 'filename': 's.zip'}
        build = {'method': 'session.export', 'rpc_index': 3, 'id': 7}
        page = {'method': 'session.asset', 'rpc_index': 4, 'http': 200,
                'params': {'session_id': 's', 'export_id': 'first', 'reference': reference, 'offset': 0, 'limit': 49152},
                'result': {'bytes': size, 'decoded_bytes': size, 'next_offset': size, 'eof': True}}
        return receipt, build, page

    def test_pages_bind_to_the_current_build_and_granted_export(self):
        receipt, build, page = self.transfer()
        self.assertEqual(exports._download_pages([build, page], 3, receipt), [6])
        for calls in ([build, build, page], [{**build, 'id': 8}, page], [{**build, 'rpc_index': 2}, page]):
            with self.subTest(calls=calls), self.assertRaisesRegex(exports.base.Failure, 'exactly one build'):
                exports._download_pages(calls, 3, receipt)
        with self.assertRaisesRegex(exports.base.Failure, 'preceded its download boundary'):
            exports._download_pages([{**page, 'rpc_index': 2}, build], 3, receipt)
        for params in ({'session_id': 'other'}, {'export_id': 'other'}, {'export_id': None}):
            wrong = {**page, 'params': {**page['params'], **params}}
            with self.subTest(params=params), self.assertRaisesRegex(exports.base.Failure, 'confirmed archive'):
                exports._download_pages([build, wrong], 3, receipt)

    def test_opening_export_panel_cannot_start_a_read_or_download(self):
        for early in ('asset', 'zip'):
            with self.subTest(early=early), TemporaryDirectory() as directory:
                downloads = Path(directory)
                ui, calls = Mock(report={'checks': []}), []

                def open_panel(_selector):
                    if early == 'asset':
                        calls.append({'method': 'session.asset', 'rpc_index': 0})
                    else:
                        (downloads / 'unrequested.zip').write_bytes(archive_bytes('A'))

                def rpc(_script, *args):
                    return calls[args[0]:] if args else len(calls)

                ui.panel.side_effect = open_panel
                ui.js.side_effect = rpc
                with self.assertRaisesRegex(exports.base.Failure, 'while opening or choosing options'):
                    exports._download(ui, 's', 'metadata_only', downloads, None, None)
                ui.click_with_rpc_cursor.assert_not_called()

    def test_early_build_or_read_stops_before_accepting_a_receipt(self):
        for method in ('session.export', 'session.asset'):
            with self.subTest(method=method), TemporaryDirectory() as directory:
                ui = Mock(report={'checks': []})
                ui.js.side_effect = [1, [], [{'method': method, 'rpc_index': 2}]]
                ui.click_with_rpc_cursor.return_value = 3, None
                with self.assertRaisesRegex(exports.base.Failure, 'preceded the trusted click'):
                    exports._download(ui, 's', 'full', Path(directory), None, None)
                # Only the initial read-only options check ran.
                self.assertEqual(ui.check.call_count, 1)
                self.assertNotIn('offline', ui.report)

    def test_requests_or_new_zip_during_offline_verification_fail(self):
        raw = archive_bytes('A')
        for extra in ('pending build', 'pending asset', 'extra ZIP', 'replaced ZIP'):
            with self.subTest(extra=extra), TemporaryDirectory() as directory:
                downloads = Path(directory)
                receipt, build, page = self.transfer(len(raw))
                receipt['sha256'] = hashlib.sha256(raw).hexdigest()
                page['params']['reference']['sha256'] = receipt['sha256']
                trace = [build, page]
                ui = Mock(report={'checks': []})
                ui.check.side_effect = [True, receipt]

                def start(_button):
                    (downloads / 's.zip').write_bytes(raw)
                    return 3, None

                def verify(*_args):
                    if extra == 'extra ZIP':
                        (downloads / 'unrequested.zip').write_bytes(raw)
                    elif extra == 'replaced ZIP':
                        (downloads / 's.zip').write_bytes(archive_bytes('B'))
                    return {'verified': True, 'execution_authority': False, 'session_id': 's',
                            'bytes': len(raw), 'redacted': False}

                after = trace if extra.endswith('ZIP') else [*trace, {'method': 'session.' +
                        ('export' if extra == 'pending build' else 'asset'), 'rpc_index': 5}]
                ui.click_with_rpc_cursor.side_effect = start
                ui.js.side_effect = [1, [], trace, trace, after]
                error = 'ZIP changed' if extra == 'replaced ZIP' else 'extra requests or downloads'
                with (patch.object(exports.base, 'verify_archive', side_effect=verify),
                      self.assertRaisesRegex(exports.base.Failure, error)):
                    exports._download(ui, 's', 'full', downloads, None, None)
                self.assertNotIn('offline', ui.report)

    def test_matching_flags_alone_do_not_prove_online_snapshot_order(self):
        snapshots = [{'event_id': i, 'sha256': i * 64} for i in 'abc']
        rows = [{'snapshot_event_id': r['event_id'], 'rebuilt_sha256': r['sha256'], 'matches': True} for r in snapshots]
        for wrong in (rows[::-1], [rows[0]] * 3, [*rows[:2], dict(rows[2], rebuilt_sha256='d' * 64)]):
            ui = Mock(report={'checks': []})
            result = {'replay': {'session_id': 's', 'replayable': True, 'network_called': False,
                                 'tools_called': False, 'requests': wrong}}
            with self.subTest(wrong=wrong), patch.object(exports, '_download', return_value=(None, result, {})):
                with self.assertRaisesRegex(exports.base.Failure, 'full offline replay mismatch'):
                    exports.exercise_full_export(ui, 's', None, None, None, snapshots)
            self.assertEqual(ui.report, {'checks': []})

    def test_metadata_export_cannot_replace_the_original_full_download(self):
        with TemporaryDirectory() as directory:
            full = Path(directory) / 's.zip'
            full.write_bytes(archive_bytes('A'))
            original = {'operation_id': 'first', 'sha256': exports._sha256(full)}
            full.write_bytes(archive_bytes('B'))
            ui = Mock(report={'checks': []})
            result = {'network_called': False, 'tools_called': False,
                      'replay': {'redacted': True, 'replayable': False, 'requests': [], 'network_called': False,
                                 'tools_called': False, 'execution_authority': False}}
            downloaded = (Path(directory) / 's-redacted.zip', result, {'operation_id': 'second'})
            with (patch.object(exports, '_download', return_value=downloaded), patch.object(exports.base, 'assert_metadata_layout'),
                  self.assertRaisesRegex(exports.base.Failure, 'changed full archive')):
                exports.exercise_metadata_export(ui, 's', None, None, None, (full, original))
            self.assertEqual(ui.report, {'checks': []})
