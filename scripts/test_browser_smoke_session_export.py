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
            ui.js.side_effect = [1, 2]
            ui.check.side_effect = [True, {'filename': 's.zip', 'bytes': len(expected),
                                           'sha256': hashlib.sha256(expected).hexdigest()}]
            ui.click.side_effect = lambda button: (downloads / 's.zip').write_bytes(other) if button == '#export-start-btn' else None
            with patch.object(exports.base, 'verify_archive') as verify:
                with self.assertRaisesRegex(exports.base.Failure, 'differs from export receipt'):
                    exports.exercise_full_export(ui, 's', downloads, None, None, [])
            verify.assert_not_called()
            self.assertEqual(ui.report, {'checks': []})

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
