"""The upload smoke binds exact originals and keeps the legacy path fixture."""
import base64
import hashlib
import json
import os
import threading
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import ANY, Mock, call, patch

import browser_smoke_images as images
from browser_smoke import Failure
from browser_smoke_images import (PRIMARY_IMAGE_PATH, PRIMARY_IMAGE_PROMPT, PRIMARY_IMAGE_RESULT,
                                  exercise_images, image_preview_frames, image_reply, png_bytes, primary_image_reply,
                                  replace_draft_text, upload_jpeg, upload_png)


def message(parts):
    return {"messages": [{"role": "user", "content": [
        {"type": "text", "text": "describe originals"},
        *({"type": "image_url", "image_url": {
            "url": "data:" + mime + ";base64," + base64.b64encode(raw).decode()
        }} for mime, raw in parts),
    ]}]}


class BrowserImageFixtureTests(unittest.TestCase):
    def fixture(self):
        return SimpleNamespace(lock=threading.Lock(), image_verified=False)

    def test_only_snapshots_the_selected_preview_at_both_measured_sizes(self):
        ui = Mock()
        ui.set_narrow_viewport.return_value = True
        sizes = [[1440, 914], [438, 686]]
        ui.check.side_effect = sizes
        preview = '[data-smoke-upload-original="png"] .image-preview'
        with image_preview_frames(ui, None, preview, uploaded=True) as files:
            self.assertEqual(ui.mock_calls[-1], call.snapshot(None, 'image-upload-narrow', 438, 1000,
                                                             preserve_scroll=True, expected_size=sizes[1]))
        names = ['image-upload-desktop', 'image-upload-narrow']
        self.assertEqual(files, [name + '.png' for name in names])
        label = ' shows the complete original and both controls inside the conversation viewport'
        self.assertEqual(ui.mock_calls, [
            call.driver.set_window_rect(width=1440, height=1000), call.check(names[0] + label, ANY),
            call.snapshot(None, names[0], 1440, 1000, preserve_scroll=True, expected_size=sizes[0]),
            call.set_narrow_viewport(438), call.driver.set_window_rect(height=1000),
            call.check(names[1] + label, ANY),
            call.snapshot(None, names[1], 438, 1000, preserve_scroll=True, expected_size=sizes[1]),
            call.set_page_zoom(1), call.driver.set_window_rect(width=1440, height=1000),
        ])
        for check, (width, _) in zip(ui.check.call_args_list, sizes):
            expression = check.args[1]
            self.assertIn('innerWidth!==width', expression)
            self.assertIn("matchMedia('(width: '+width+'px)').matches", expression)
            self.assertTrue(expression.endswith(f'({json.dumps(preview)},{width})'))

    def test_path_preview_stays_narrow_through_close_and_restores_on_history_failure(self):
        ui = Mock()
        event_id = 'path-event'
        original = png_bytes()
        filename = 'image-' + hashlib.sha256(original).hexdigest()[:12] + '.png'
        def check(label, expression):
            if label == 'image original metadata displayed without automatic fetch':
                return event_id
            if label == 'image preview closes without changing history':
                raise Failure('history failed')
            return [438, 686] if label == 'image narrow fits without overflow' else [1440, 914]
        ui.check.side_effect = check
        with TemporaryDirectory() as root, patch('browser_smoke_images.base.ROOT', Path(root)), \
                patch.dict(os.environ, {'PA_SMOKE_IMAGE_UPLOADS': '0'}):
            workspace = Path(root) / 'tmp' / 'workspace'
            workspace.mkdir(parents=True)
            (Path(root) / filename).write_bytes(original)
            with self.assertRaisesRegex(Failure, 'history failed'):
                exercise_images(ui, '', '', workspace, root, None, {}, Mock(), SimpleNamespace(lock=threading.Lock(), count=0))
        close = ui.click.call_args.args[0]
        self.assertTrue(close.endswith(' button'))
        self.assertIn(event_id, close)
        self.assertIn(filename, close)
        self.assertIn('images/original.png', close)
        preview = json.dumps(close.removesuffix(' button'))
        for label, width in [('desktop', 1440), ('narrow', 438)]:
            check, = [c for c in ui.check.call_args_list if c.args[0] == f'image {label} fits without overflow']
            self.assertTrue(check.args[1].endswith(f'({preview},{width})'))
        self.assertEqual(ui.mock_calls[-9:], [
            call.snapshot(None, 'image-input-desktop', 1440, 1000, preserve_scroll=True, expected_size=[1440, 914]),
            call.set_narrow_viewport(438), call.driver.set_window_rect(height=1000),
            call.check('image narrow fits without overflow', ANY),
            call.snapshot(None, 'image-input-narrow', 438, 1000, preserve_scroll=True, expected_size=[438, 686]),
            call.click(close), call.check('image preview closes without changing history', ANY),
            call.set_page_zoom(1), call.driver.set_window_rect(width=1440, height=1000),
        ])

    def test_replace_draft_text_clears_the_restored_value_before_typing(self):
        ui = Mock()
        selector = "#composer-images"
        draft = ["images/original.png"]
        ui.type.side_effect = lambda _, text: draft.append(text)
        ui.driver.find_element.return_value.clear.side_effect = draft.clear
        ui.type(selector, draft[0])
        self.assertEqual("".join(draft), "images/original.pngimages/original.png")
        replace_draft_text(ui, selector, "images/original.png")
        ui.driver.find_element.assert_called_once_with("css selector", selector)
        ui.driver.find_element.return_value.clear.assert_called_once_with()
        self.assertEqual("".join(draft), "images/original.png")

    def test_legacy_image_loopback_keeps_workspace_original_only(self):
        fixture = self.fixture()
        with patch.dict(os.environ, {"PA_SMOKE_IMAGE_UPLOADS": "0"}):
            _, reply, kind = image_reply(fixture, 1, message([("image/png", png_bytes())]))
        self.assertEqual((reply["content"], kind), ("IMAGE ORIGINAL RECEIVED", "stop"))
        self.assertTrue(fixture.image_verified)

    def test_upload_loopback_binds_order_and_exact_bytes_without_runtime_dependencies(self):
        png, jpeg = upload_png(), upload_jpeg()
        self.assertGreater(len(png), 49152)
        self.assertLessEqual(len(png), 2 * 49152)
        self.assertTrue(jpeg.startswith(b"\xff\xd8\xff") and jpeg.endswith(b"\xff\xd9"))
        originals = [("image/png", png_bytes()), ("image/png", png), ("image/jpeg", jpeg)]
        fixture = self.fixture()
        with patch.dict(os.environ, {"PA_SMOKE_IMAGE_UPLOADS": "1"}):
            _, reply, kind = image_reply(fixture, 1, message(originals))
            for invalid in [list(reversed(originals)), originals[:-1],
                            [*originals[:-1], ("image/jpeg", jpeg[:-1])]]:
                with self.assertRaises(Failure):
                    image_reply(self.fixture(), 1, message(invalid))
            with self.assertRaises(Failure):
                image_reply(self.fixture(), 2, message(originals))
        self.assertEqual((reply["content"], kind), ("IMAGE UPLOAD ORIGINALS RECEIVED", "stop"))
        self.assertTrue(fixture.image_verified)

    def test_primary_read_uses_path_only_and_requires_png_from_the_tool_turn(self):
        fixture = self.fixture()
        request = {'messages': [{'role': 'user', 'content': 'prefix\n' + PRIMARY_IMAGE_PROMPT}],
                   'tools': [{'function': {'name': 'root_image_read', 'parameters': {
                       'required': ['path'], 'properties': {'path': {}, 'root_id': {}}}}}]}
        _, reply, kind = primary_image_reply(fixture, 1, request)
        self.assertEqual(kind, 'tool_calls')
        call = reply['tool_calls'][0]
        self.assertEqual(json.loads(call['function']['arguments']), {'path': PRIMARY_IMAGE_PATH})
        followup = message([('image/png', png_bytes())])
        with self.assertRaises(Failure):
            primary_image_reply(fixture, 2, followup)
        digest = hashlib.sha256(png_bytes()).hexdigest()
        tool = {'role': 'tool', 'tool_call_id': call['id'], 'content': json.dumps({
            'status': 'completed', 'result': {'root_image': {'path': PRIMARY_IMAGE_PATH,
            'source_sha256': digest, 'normalized_sha256': digest}}})}
        followup['messages'].insert(0, tool)
        # Same PNG signature and dimensions but different bytes must not pass.
        changed = message([('image/png', png_bytes() + b'different')])
        changed['messages'].insert(0, tool)
        with self.assertRaises(Failure):
            primary_image_reply(fixture, 2, changed)
        _, reply, kind = primary_image_reply(fixture, 2, followup)
        self.assertEqual((reply['content'], kind), (PRIMARY_IMAGE_RESULT, 'stop'))
        self.assertTrue(fixture.image_verified)


class ImageRecoveryTests(unittest.TestCase):
    binding = {'session_id': 'fixture-session', 'upload_id': 'fixture-upload'}
    receiving = {**binding, 'state': 'receiving', 'received': 49152, 'bytes': 73944, 'sha256': 'f' * 64}

    def setUp(self):
        self.list_ok = {'id': 31, 'method': 'session.image_upload.list', 'rpc_index': 10, 'params': {}, 'http': 200,
                        'result': {'uploads': [{**self.receiving, 'expires_in_ms': 580000}]}}
        self.cancel_ok = {'id': 32, 'method': 'session.image_upload.cancel', 'rpc_index': 10,
                          'params': self.binding, 'http': 200, 'result': {'cancelled': True, 'state': 'cancelled'}}

    def exercise(self, *, method='list', receiving=receiving, first=None, last=None, renders=True, error=None):
        ui = Mock()
        ui.report = {'checks': []}
        ui.click_with_rpc_cursor.return_value = (10, None)
        call = self.list_ok if method == 'list' else self.cancel_ok
        first = [call] if first is None else first
        last = first if last is None else last
        ui.js.side_effect = [(11, first), renders, (15, last)]

        def wait(label, read):
            result = read()
            images.base.require(result, label)
            return result

        def run():
            return images.exercise_image_recovery_action(
                ui, '#fixture-action', 'test image recovery', start=8, method=method,
                params={} if method == 'list' else self.binding, displayed='true', receiving=receiving)

        with patch.object(images.base, 'wait_for', side_effect=wait):
            if error:
                with self.assertRaisesRegex(Failure, error):
                    run()
                self.assertEqual(ui.report['checks'], [])
                return None
            result = run()
        ui.click_with_rpc_cursor.assert_called_once_with('#fixture-action')
        self.assertEqual(ui.report['checks'], ['test image recovery'])
        self.assertEqual(result['window'], [8, 10, 15])
        return result

    def test_list_discard_and_empty_have_distinct_observed_receipts(self):
        self.assertEqual(self.exercise()['uploads'], [self.receiving])
        self.assertEqual(self.exercise(method='cancel')['state'], 'cancelled')
        self.assertEqual(self.exercise(first=[{**self.list_ok, 'result': {'uploads': []}}], receiving=None)['uploads'], [])

    def test_before_click_pending_or_extra_calls_do_not_pass(self):
        self.exercise(first=[{**self.list_ok, 'rpc_index': 9}], error='preceded its trusted click')
        pending = {key: value for key, value in self.list_ok.items() if key not in ('http', 'result')}
        for first in ([], [pending]):
            with self.subTest(first=first):
                self.exercise(first=first, error='test image recovery receipt')
        for method in ('session.image_upload.list', 'session.image_upload.finish', 'session.submit', 'session.asset'):
            with self.subTest(method=method):
                self.exercise(last=[self.list_ok, {**pending, 'method': method, 'id': 40, 'rpc_index': 11}],
                              error='issued extra upload, submit or asset requests')
        self.exercise(last=[{**self.list_ok, 'id': 40}], error='receipt changed before it was painted')
        self.exercise(renders=False, error='test image recovery')

    def test_wrong_scope_or_failed_receipt_cannot_acknowledge_cancel(self):
        for binding in ({**self.binding, 'session_id': 'other'}, {**self.binding, 'upload_id': 'other'}):
            with self.subTest(binding=binding):
                self.exercise(method='cancel', first=[{**self.cancel_ok, 'params': binding}], error='wrong method or scope')
        for changes in ({'http': 502}, {'error': {}}, {'transportError': 'disconnected'},
                        {'result': {'cancelled': False, 'state': 'unavailable'}},
                        {'result': {'cancelled': 1, 'state': 'cancelled'}}):
            with self.subTest(changes=changes):
                self.exercise(method='cancel', first=[{**self.cancel_ok, **changes}], error='expected temporary upload state')

    def test_only_the_expected_unchanged_receiving_record_can_be_listed(self):
        row, = self.list_ok['result']['uploads']
        for change in ({'session_id': 'other'}, {'upload_id': 'other'}, {'state': 'ready'}, {'received': 0},
                       {'sha256': '0' * 64}, {'bytes': 33944}, {'expires_in_ms': 0}, {'data_base64': 'cHJpdmF0ZQ=='}):
            with self.subTest(change=change):
                self.exercise(first=[{**self.list_ok, 'result': {'uploads': [{**row, **change}]}}],
                              error='expected temporary upload state')
        self.exercise(first=[{**self.list_ok, 'result': {'uploads': [row, row]}}], error='expected temporary upload state')
        self.exercise(receiving=None, error='expected temporary upload state')

    def test_selecting_a_receiving_image_only_begins_and_sends_the_first_chunk(self):
        ref = {key: self.receiving[key] for key in ('bytes', 'sha256')}
        begin = {'id': 28, 'method': 'session.image_upload.begin', 'http': 200, 'params': {**self.binding, **ref},
                 'result': {**self.receiving, 'received': 0, 'expires_in_ms': 580000}}
        chunk = {'id': 29, 'method': 'session.image_upload.chunk', 'http': 200,
                 'params': {**self.binding, 'offset': 0, 'encoded_bytes': 65536},
                 'result': {**self.receiving, 'expires_in_ms': 579999}}

        def validate(calls):
            return images.require_receiving_setup(calls, self.binding, ref, 49152)

        self.assertEqual(validate([begin, chunk]), [28, 29])
        for bad in ([begin], [chunk, begin], [self.list_ok, begin, chunk],
                    [{**begin, 'result': {**begin['result'], 'received': False}}, chunk],
                    [begin, {**chunk, 'params': {**chunk['params'], 'offset': 49152}}],
                    [begin, {**chunk, 'result': {**chunk['result'], 'state': 'ready'}}],
                    [begin, {**chunk, 'http': 503}]):
            with self.subTest(bad=bad), self.assertRaisesRegex(Failure, 'only begin and receive the first scoped'):
                validate(bad)

    def test_direct_fixture_replies_must_be_successful_and_match_the_request(self):
        ui = Mock()
        params = self.binding
        changes = {}
        http = 200

        def exchange(_script, *, script_args, **_kwargs):
            request, = script_args
            self.assertTrue(request['id'].startswith('upload-fixture-'))
            self.assertEqual((request['method'], request['params']), ('session.image_upload.begin', params))
            return {'http': http, 'reply': {'jsonrpc': '2.0', 'id': request['id'], 'result': self.receiving, **changes}}

        ui.driver.execute_async_script.side_effect = exchange
        self.assertEqual(images.fixture_receipt(ui, 'session.image_upload.begin', params)[1], self.receiving)
        for http, changes in ((503, {}), (200, {'id': 'different'}), (200, {'error': {'code': -32602}}),
                              (200, {'result': None})):
            with self.subTest(http=http, changes=changes), self.assertRaisesRegex(Failure, 'fixture RPC failed'):
                images.fixture_receipt(ui, 'session.image_upload.begin', params)

    def test_temporary_upload_fails_on_run_state_or_rejected_probe_attempt(self):
        ui = Mock()
        state = {'session': {'id': self.binding['session_id']}, 'inputs': [], 'runs': [], 'active_run_id': None}
        fixture = SimpleNamespace(lock=threading.Lock(), count=0, attempts=0, probes=0, probe_rejected=0)
        with patch.object(images, 'fixture_rpc', return_value=state), patch.object(images, 'stored_image', return_value=[]):
            images.check_unsubmitted(ui, fixture, None, self.binding['session_id'], [])
            for field in ('attempts', 'probes', 'probe_rejected'):
                with self.subTest(field=field):
                    setattr(fixture, field, 1)
                    with self.assertRaisesRegex(Failure, 'attempted a model request or probe'):
                        images.check_unsubmitted(ui, fixture, None, self.binding['session_id'], [])
                    setattr(fixture, field, 0)
            state['runs'] = [{'id': 'unwanted-run'}]
            with self.assertRaisesRegex(Failure, 'changed the session input or run state'):
                images.check_unsubmitted(ui, fixture, None, self.binding['session_id'], [])
