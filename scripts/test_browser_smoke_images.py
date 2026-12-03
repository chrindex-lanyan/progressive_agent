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
