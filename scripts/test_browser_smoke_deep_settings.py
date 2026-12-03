"""Offline regressions for the opt-in Harness draft/discard journey."""

import json
import shutil
import subprocess
import sys
import unittest
from types import SimpleNamespace
from unittest.mock import ANY, Mock, call, patch

import browser_smoke_deep_settings as deep


RESTORED = 'discard restores saved runtime values on reopening'
ESCAPE = '\ue00c'


def harness_receipt(method: str = 'get', *, revision: int = 0, steps: int | None = 34) -> dict:
    return {'id': 1, 'method': 'harness.settings.' + method, 'http': 200,
            'result': {'revision': revision, 'effective': {'runtime': {'max_steps': steps}}}}


class BackdropTests(unittest.TestCase):
    def test_pointer_requires_a_hit_point_and_observed_click(self) -> None:
        for point, hit, error in ((None, False, 'no verified hit point'),
                                  ([80, 400], False, 'trusted settings backdrop click not observed'),
                                  ([80, 400], True, None)):
            with self.subTest(point=point, hit=hit):
                ui = Mock(report={})
                ui.js.side_effect = [point, hit]
                actions = Mock()
                pointer = actions.return_value.sequence.return_value
                pointer.pointer_move.return_value = pointer
                pointer.pointer_down.return_value = pointer
                pointer.pointer_up.return_value = pointer
                module = SimpleNamespace(Actions=actions)
                with patch.dict(sys.modules, {'marionette_driver.marionette': module}):
                    if error:
                        with self.assertRaisesRegex(deep.base.Failure, error):
                            deep.click_settings_backdrop(ui)
                    else:
                        deep.click_settings_backdrop(ui)
                if point is None:
                    actions.assert_not_called()
                else:
                    self.assertEqual(pointer.mock_calls, [call.pointer_move(*point, origin='viewport'),
                                                          call.pointer_down(), call.pointer_up(), call.perform()])
                    self.assertIn('__smokeTakeSettingsBackdrop', ui.js.call_args.args[0])


class DirtyGuardsTests(unittest.TestCase):
    def browser(self, reads: list[dict], *, dom: tuple[str, str] = ('0', '34'),
                write: dict | None = None, write_on_final_close: bool = False) -> tuple[Mock, Mock]:
        ui = Mock(report={'checks': []})
        # Earlier deep work has already reset Harness; the old get must not count as the discard read.
        rpc = [harness_receipt(), {'method': 'harness.settings.save'}, harness_receipt('reset')]
        ui.take_alert.return_value = 'native confirmation'
        marks = []

        def check(label: str, _expression: str) -> list[int] | None:
            ui.report['checks'].append(label)
            if label == 'runtime draft starts from saved Harness settings':
                return [0, 34]
            return None

        def js(script: str, *args: int | str) -> object:
            if script == 'return window.smokeObservations.rpc.length;':
                marks.append(len(rpc))
                return len(rpc)
            if "c.method==='harness.settings.get'" in script:
                self.assertEqual(args, (marks[1],))
                self.assertGreater(marks[1], 0)
                fresh = [row for row in rpc[marks[1]:] if row['method'] == 'harness.settings.get']
                if len(fresh) != 1 or fresh[0].get('http') != 200 or fresh[0].get('error'):
                    return None
                result = fresh[0]['result']
                return [result['revision'], result['effective']['runtime']['max_steps'], *dom]
            if '.map(c=>c.method)' in script:
                self.assertEqual(args, (marks[0],))
                return [row['method'] for row in rpc[marks[0]:]]
            if 'if(d.open)d.close()' in script and write_on_final_close and write is not None:
                rpc.append(write)
            return None

        def tab(name: str) -> None:
            self.assertEqual(name, 'runtime')
            if ui.open_workspace_settings.call_count == 4:
                self.assertEqual(len(marks), 2)
                rpc.extend(reads)

        def reopen(*, js: bool) -> None:
            self.assertTrue(js)
            if ui.open_workspace_settings.call_count == 4:
                # Reopening can load Provider before activation of Runtime starts its own read.
                self.assertEqual(len(marks), 2)
                self.assertEqual(ui.take_alert.call_args_list, [call(accept=False), call(accept=False), call(accept=True)])
                rpc.append({'method': 'provider.settings.get'})
            elif ui.open_workspace_settings.call_count == 1 and write is not None and not write_on_final_close:
                rpc.append(write)

        ui.check.side_effect = check
        ui.js.side_effect = js
        ui.open_workspace_settings.side_effect = reopen
        return ui, Mock(side_effect=tab)

    def exercise(self, ui: Mock, tab: Mock) -> dict[str, bool | str]:
        def wait_once(label, predicate):
            deep.base.require(predicate(), label)

        keys = SimpleNamespace(Keys=SimpleNamespace(ESCAPE=ESCAPE))
        with (patch.dict(sys.modules, {'marionette_driver.keys': keys}),
              patch.object(deep, 'click_settings_backdrop', autospec=True),
              patch.object(deep.base, 'wait_for', side_effect=wait_once)):
            return deep.exercise_deep_dirty_guards(ui, tab)

    def test_escape_uses_browser_keys_then_reopens_and_checks_the_draft(self) -> None:
        ui, tab = self.browser([harness_receipt()])
        self.exercise(ui, tab)
        ui.assert_has_calls([
            call.type('#settings-close', ESCAPE),
            call.check('native Escape closes settings', ANY),
            call.open_workspace_settings(js=True),
            call.check('reopening after Escape keeps the unsaved runtime draft', ANY),
        ])

    def test_fresh_runtime_read_matches_saved_harness_and_rendered_fields(self) -> None:
        ui, tab = self.browser([harness_receipt()])
        report = self.exercise(ui, tab)
        self.assertTrue(report['discard_cancel'] and report['discard_accept'])
        self.assertEqual(ui.schedule_click.call_args_list,
                         [call('#logout-btn'), call('#settings-discard'), call('#settings-discard')])
        self.assertEqual(ui.open_workspace_settings.call_count, 4)
        self.assertEqual(ui.report['checks'][-1], RESTORED)

    def test_zero_runtime_steps_pass_the_actual_baseline_and_readback(self) -> None:
        node = shutil.which('node')
        if node is None:
            self.skipTest('Node is needed to run the browser baseline predicate offline')

        zero = harness_receipt(steps=0)
        ui, tab = self.browser([zero], dom=('0', '0'))
        check_other = ui.check.side_effect

        def check(label: str, expression: str) -> list[int] | None:
            if label != 'runtime draft starts from saved Harness settings':
                return check_other(label, expression)
            program = 'const window={smokeObservations:{rpc:[' + json.dumps(zero) + ']}};\n' + """
              const nodes={
                '#settings-runtime-max-steps':{readOnly:false,disabled:false,value:'0'},
                '#settings-system-revision':{textContent:'0'}, '#settings-dirty':{textContent:''}};
              const document={querySelector:selector=>nodes[selector]};
            """ + 'process.stdout.write(JSON.stringify(' + expression + '));'
            result = subprocess.run([node, '-'], input=program, text=True, capture_output=True, check=True, timeout=5)
            baseline = json.loads(result.stdout)
            self.assertEqual(baseline, [0, 0])
            return baseline

        ui.check.side_effect = check
        self.exercise(ui, tab)
        self.assertEqual(ui.report['checks'][-1], RESTORED)

    def test_pre_discard_or_incomplete_read_is_not_fresh_evidence(self) -> None:
        for reads in ([], [{'id': 2, 'method': 'harness.settings.get'}],
                      [dict(harness_receipt(), http=500)],
                      [dict(harness_receipt(), error={'code': -32020})]):
            with self.subTest(reads=reads):
                ui, tab = self.browser(reads)
                with self.assertRaisesRegex(deep.base.Failure, RESTORED):
                    self.exercise(ui, tab)
                self.assertNotIn(RESTORED, ui.report['checks'])

    def test_wrong_or_empty_value_and_wrong_revision_reject_readback(self) -> None:
        for receipt, dom in ((harness_receipt(steps=36), ('0', '36')),
                             (harness_receipt(steps=None), ('0', '')),
                             (harness_receipt(revision=1), ('1', '34')),
                             (harness_receipt(), ('0', '36')),
                             (harness_receipt(), ('0', '')),
                             (harness_receipt(), ('1', '34'))):
            with self.subTest(receipt=receipt, dom=dom):
                ui, tab = self.browser([receipt], dom=dom)
                with self.assertRaisesRegex(deep.base.Failure, RESTORED):
                    self.exercise(ui, tab)
                self.assertNotIn(RESTORED, ui.report['checks'])

    def test_configuration_writes_fail_even_without_a_successful_response(self) -> None:
        cases = (
            ({'id': 2, 'method': 'harness.settings.save'}, False),
            ({'id': 2, 'method': 'provider.settings.reset', 'http': 200, 'error': {'code': -32020}}, False),
            ({'id': 2, 'method': 'harness.settings.reset', 'http': 200, 'result': {}}, True),
        )
        for write, on_close in cases:
            with self.subTest(write=write, on_close=on_close):
                ui, tab = self.browser([harness_receipt()], write=write, write_on_final_close=on_close)
                with self.assertRaisesRegex(deep.base.Failure, 'sent a configuration write'):
                    self.exercise(ui, tab)
                self.assertNotIn(RESTORED, ui.report['checks'])
