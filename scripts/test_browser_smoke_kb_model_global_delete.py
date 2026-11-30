import unittest
from unittest.mock import patch

import browser_smoke as base
import browser_smoke_webui as webui
from browser_smoke_kb_model_global_delete import delete_reply, exercise_kb_model_global_delete


class RetiredDeleteTests(unittest.TestCase):
    def test_specialized_paths_reject_without_using_inputs(self):
        with self.assertRaisesRegex(base.Failure, 'retired'):
            delete_reply(None, 1, None)
        with self.assertRaisesRegex(base.Failure, 'retired'):
            exercise_kb_model_global_delete(*([None] * 8))

    def test_old_env_rejected_before_config_or_startup(self):
        mode = 'PA_SMOKE_KB_GLOBAL_DELETE'
        with patch.dict('os.environ', {mode: '1'}):
            for entry in (base.main, webui.main, lambda: base.write_config(None, None, None),
                          lambda: base.Fixture.reply(None, None), lambda: webui.exercise(*([None] * 10))):
                with self.subTest(entry=entry), self.assertRaisesRegex(base.Failure, mode + ' is retired'):
                    entry()
