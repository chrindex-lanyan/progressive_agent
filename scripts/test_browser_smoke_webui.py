from __future__ import annotations

import ast
import hashlib
import json
import os
import shlex
import subprocess
import sys
import tempfile
import tomllib
import uuid
import unittest
import warnings
from collections.abc import Callable
from contextlib import nullcontext, redirect_stderr
from io import StringIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import ANY, Mock, call, patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import browser_smoke_artifacts as artifacts  # noqa: E402
import browser_smoke_capabilities as capability_checks  # noqa: E402
import browser_smoke_catalog_settings as catalog_settings  # noqa: E402
import browser_smoke_conversation_layout as conversation_layout  # noqa: E402
import browser_smoke_deep_settings as deep_settings  # noqa: E402
import browser_smoke_default_journey as default_journey  # noqa: E402
import browser_smoke_harness_settings as harness_settings  # noqa: E402
import browser_smoke_input_document_previews as input_previews  # noqa: E402
import browser_smoke_kb_journey as kb_journey  # noqa: E402
import browser_smoke_kb_workspace as kb_workspace  # noqa: E402
import browser_smoke_session_controls as session_controls  # noqa: E402
import browser_smoke_session_grants as session_grants  # noqa: E402
import browser_smoke_session_history as session_history  # noqa: E402
import browser_smoke_session_lifecycle as session_lifecycle  # noqa: E402
import browser_smoke_session_model as session_model  # noqa: E402
import browser_smoke_settings_layout as settings_layout  # noqa: E402
import browser_smoke_skill_selection as skill_selection  # noqa: E402
import browser_smoke_webui as webui  # noqa: E402
from browser_smoke_kb_layout import snapshot_kb_438, snapshot_settings_438  # noqa: E402
from browser_smoke_team_activity import exercise_narrow_team_activity  # noqa: E402
from browser_smoke_team_queue import exercise_narrow_team_queue  # noqa: E402
from browser_smoke_usage import capture_history_body  # noqa: E402
from browser_smoke_viewport import narrow_viewport  # noqa: E402


class FocusedJourneyModeTests(unittest.TestCase):
    def test_opt_in_dispatch_does_not_load_default_workflow(self):
        # The other tests import the workflow to mock its steps; start a clean
        # interpreter to exercise the driver's actual lazy import boundary.
        program = """
import os
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock, patch
import browser_smoke_webui as webui

def assert_isolated():
    for module in ('browser_smoke_default_journey', 'browser_smoke_default_entry',
                   'browser_smoke_approval_recovery', 'browser_smoke_team_auto_dispatch',
                   'browser_smoke_kb_archive', 'browser_smoke_workbench',
                   'browser_smoke_capabilities', 'browser_smoke_model_discovery'):
        assert module not in sys.modules, module

assert_isolated()
with (TemporaryDirectory() as temporary,
      patch.dict(os.environ, {'PA_SMOKE_AUTOMATIONS': '1', 'PA_SMOKE_DEEP': '1'}, clear=True),
      patch.object(webui, 'Browser', return_value=Mock()) as browser,
      patch('browser_smoke_automations.exercise_automations') as automation):
    browser.return_value.js.return_value = {}
    output, report, fixture = Path(temporary), {}, Mock()
    webui.exercise('driver', 'endpoint', 'token', None, None, None, None, fixture, output, report)
    automation.assert_called_once_with(browser.return_value, 'endpoint', 'token', fixture, output, report, webui.observe)
assert_isolated()
"""
        process = subprocess.run([sys.executable, '-B', '-c', program], cwd=ROOT / 'scripts',
                                 capture_output=True, text=True, timeout=15)
        self.assertEqual(process.returncode, 0, process.stderr)

    def test_shared_clients_do_not_load_entrypoints(self):
        program = """
import sys
import browser_smoke_automations as automation
from browser_smoke_api import Api

for module in ('browser_smoke_workbench', 'browser_smoke_webui', 'browser_smoke_browser'):
    assert module not in sys.modules, module
assert automation.Api is Api

import browser_smoke_webui_cross_workspace as cross_workspace
from browser_smoke_browser import Browser, observe

for module in ('browser_smoke_workbench', 'browser_smoke_webui'):
    assert module not in sys.modules, module
assert cross_workspace.Api is Api and cross_workspace.Browser is Browser and cross_workspace.observe is observe

import browser_smoke_workbench as workbench
assert 'browser_smoke_webui' not in sys.modules
assert workbench.Api is Api and workbench.Browser is Browser and workbench.observe is observe
"""
        process = subprocess.run([sys.executable, '-B', '-c', program], cwd=ROOT / 'scripts',
                                 capture_output=True, text=True, timeout=15)
        self.assertEqual(process.returncode, 0, process.stderr)

    def test_default_driver_passes_its_existing_boundaries_to_the_workflow(self):
        args = tuple(object() for _ in range(10))
        with (patch.dict(os.environ, {'PA_SMOKE_DEEP': '1'}, clear=True),
              patch.object(default_journey, 'exercise_default_journey') as workflow):
            self.assertIs(webui.exercise_ui(*args), workflow.return_value)
        workflow.assert_called_once_with(*args, deep_enabled=True, core_only=False, observe=webui.observe)

    def test_incompatible_scenarios_fail_before_launch(self):
        for mode in (webui.CORE_JOURNEY_MODE, webui.KB_JOURNEY_MODE):
            for flag, value in (
                ('PA_SMOKE_DEEP', '1'), ('PA_SMOKE_DISCOVERY_STRESS', '1'),
                ('PA_SMOKE_JOBS', '1'), ('PA_SMOKE_KB_HISTORY', '1'),
                ('PA_SMOKE_EXPECT_OFFICE_PREVIEW', '1'), ('PA_OFFICE_PREVIEW_HOME', '/configured/office'),
                *([(webui.KB_JOURNEY_MODE, '1')] if mode == webui.CORE_JOURNEY_MODE else []),
            ):
                errors = StringIO()
                with (self.subTest(mode=mode, flag=flag), patch.dict(os.environ, {mode: '1', flag: value}, clear=True),
                      patch.object(sys, 'argv', ['browser_smoke_webui.py']), patch.object(webui.base, 'main') as launch,
                      redirect_stderr(errors), self.assertRaises(SystemExit) as exited):
                    webui.main()
                self.assertEqual(exited.exception.code, 2)
                self.assertIn(mode + ' must run separately from: ' + flag, errors.getvalue())
                launch.assert_not_called()

    def test_focused_modes_reuse_default_fixture_and_allow_transport_options(self):
        for mode in (webui.CORE_JOURNEY_MODE, webui.KB_JOURNEY_MODE):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                config = Path(directory) / 'fixture.toml'
                config.write_text('', encoding='utf-8')
                spawn = Mock()

                class FakeOwnedProcess:
                    def __init__(self, *args, **kwargs):
                        spawn(*args, **kwargs)

                owned = []

                def fake_launch():
                    webui.base.OwnedProcess(['firefox', '--marionette'], directory, {}, owned=owned)
                    self.assertEqual(webui.base.write_config(directory, 'core', 1), config)
                    return 0

                env = {mode: '1', 'PA_SMOKE_INGRESS_LOOPBACK': '1', 'PA_SMOKE_TOTAL_DEADLINE': '60'}
                with (patch.dict(os.environ, env, clear=True), patch.object(sys, 'argv', ['browser_smoke_webui.py']),
                      patch.object(webui.base, 'OwnedProcess', FakeOwnedProcess), patch.object(webui.base, 'tempfile'),
                      patch.object(webui.base, 'write_config', return_value=config), patch.object(webui.base, 'exercise'),
                      patch.object(webui.base, 'main', side_effect=fake_launch)):
                    self.assertEqual(webui.main(), 0)
                spawn.assert_called_once_with(['firefox', '--marionette', '--remote-allow-system-access'],
                                              directory, {}, owned=owned)
                self.assertEqual(tomllib.loads(config.read_text(encoding='utf-8')), {
                    'runtime': {'cumulative': {'max_requests': 1000000}},
                })

    def test_only_core_mode_stops_after_the_shared_conversation_layout(self):
        reached_settings = RuntimeError('reached next journey')
        for env, extra_post in (
            ({webui.CORE_JOURNEY_MODE: '1'}, False), ({webui.CORE_JOURNEY_MODE: '1'}, True),
            ({}, False), ({'PA_SMOKE_DEEP': '1'}, False),
        ):
            core_only = webui.CORE_JOURNEY_MODE in env
            events = []
            fixture = SimpleNamespace(lock=nullcontext(), count=0, probes=0, rejected=0, errors=0, probe_rejected=0)

            def recover(*args, deep):
                fixture.count, fixture.probes = 5, 1
                return None, None

            def layout(*args):
                events.append('layout')
                if extra_post:
                    fixture.count += 1

            def page_check(label, _script):
                if label == 'page and observed RPC errors zero':
                    events.append('no errors')

            fixtures = {name: Mock() for name in (
                'exercise_current_session_history', 'capture_history_body', 'exercise_session_replay',
                'exercise_full_export', 'exercise_metadata_export', 'exercise_default_slash_stop',
                'exercise_default_session_lifecycle', 'exercise_session_model',
            )}
            fixtures.update(exercise_default_entry=Mock(return_value='first'),
                            exercise_default_first_send=Mock(side_effect=lambda *args: setattr(fixture, 'count', 3)),
                            enter_default_approval_session=Mock(return_value={'session_id': 'second'}),
                            exercise_approval_recovery=Mock(side_effect=recover),
                            exercise_conversation_layout=Mock(side_effect=layout),
                            exercise_settings_entry=Mock(side_effect=reached_settings))
            with (self.subTest(env=env, extra_post=extra_post), tempfile.TemporaryDirectory() as directory,
                  patch.dict(os.environ, env, clear=True), patch.multiple(default_journey, **fixtures),
                  patch('browser_smoke_api.Api')):
                workspace, report = Path(directory), {'checks': []}
                (workspace / 'doc.txt').write_text('before', encoding='utf-8')
                ui = Mock()
                ui.check.side_effect = page_check
                args = (ui, 'http://127.0.0.1', 'fixture', workspace, None, None, None, fixture, workspace, report)
                if core_only:
                    if extra_post:
                        with self.assertRaisesRegex(webui.base.Failure, 'unexpected model POST count'):
                            webui.exercise_ui(*args)
                        self.assertEqual(events, ['layout'])
                    else:
                        webui.exercise_ui(*args)
                        self.assertIn('final exactly five POST and one GET', report['checks'])
                        self.assertEqual(events, ['layout', 'no errors'])
                    self.assertEqual(report['journey'], 'core-conversation')
                    self.assertIs(report['boundaries']['full_wiring'], False)
                    fixtures['exercise_settings_entry'].assert_not_called()
                else:
                    with self.assertRaises(RuntimeError) as caught:
                        webui.exercise_ui(*args)
                    self.assertIs(caught.exception, reached_settings)
                    self.assertNotIn('journey', report)
                    self.assertEqual(events, ['no errors', 'layout'])
                    fixtures['exercise_settings_entry'].assert_called_once()
                fixtures['exercise_conversation_layout'].assert_called_once_with(args[0], workspace)
                self.assertEqual(fixtures['exercise_approval_recovery'].call_args.kwargs, {'deep': 'PA_SMOKE_DEEP' in env})


class WorkspaceKbJourneyModeTests(unittest.TestCase):
    def test_dispatch_uses_workspace_kb_instead_of_default_workflow(self):
        with (tempfile.TemporaryDirectory() as temp,
              patch.dict(os.environ, {webui.KB_JOURNEY_MODE: '1'}, clear=True),
              patch.object(webui, 'Browser') as browser,
              patch.object(webui, 'exercise_focused_workspace_kb') as run_kb,
              patch.object(webui, 'exercise_ui') as run_default):
            browser.return_value.js.return_value = {}
            output, report, fixture = Path(temp), {}, Mock()
            webui.exercise('driver', 'endpoint', 'token', None, None, None, None, fixture, output, report)
        browser.assert_called_once_with('driver', report)
        run_kb.assert_called_once_with(browser.return_value, 'endpoint', 'token', fixture, output, report)
        run_default.assert_not_called()

    def test_shared_journey_finishes_before_zero_provider_validation(self):
        counters = ('count', 'attempts', 'rejected', 'errors', 'probes', 'probe_rejected')
        for unexpected in (None, *counters):
            ui, report = Mock(), {'checks': []}
            caps = ['kb.proposals']
            fixture = SimpleNamespace(lock=nullcontext(), **dict.fromkeys(counters, 0))
            output = ROOT / 'tmp'

            def run_workspace(*_):
                if unexpected:
                    setattr(fixture, unexpected, 1)

            with (self.subTest(unexpected=unexpected), patch.object(webui, 'login_and_create') as login,
                  patch.object(catalog_settings, 'observed_capabilities', return_value=caps) as capabilities,
                  patch.object(kb_journey, 'exercise_kb_workspace_journey', side_effect=run_workspace) as journey):
                args = (ui, 'endpoint', 'token', fixture, output, report)
                if unexpected:
                    with self.assertRaisesRegex(webui.base.Failure, 'zero model requests or probes'):
                        webui.exercise_focused_workspace_kb(*args)
                    ui.check.assert_not_called()
                else:
                    webui.exercise_focused_workspace_kb(*args)
                    ui.check.assert_called_once_with('workspace KB main tab has no page errors',
                                                    'window.smokeObservations.errors===0')
                login.assert_called_once_with(ui, 'endpoint', 'token', webui.observe, 'Workspace KB smoke fixture')
                capabilities.assert_called_once_with(ui)
                journey.assert_called_once_with(ui, output, 'endpoint', caps, report, webui.observe)
            self.assertEqual(report['journey'], 'workspace-kb')
            self.assertIs(report['boundaries']['full_wiring'], False)
            self.assertIs(report['boundaries']['merge_archive_export'], False)
            self.assertEqual(bool(report['checks']), not unexpected)


class BrowserTypingTests(unittest.TestCase):
    def test_type_waits_for_enabled_control_before_sending_exact_keys(self):
        selector, text = '#prompt-override', ' 原文\n保留尾空格  '
        ready, events = iter((False, True)), []

        def inspect(_script, current_selector):
            self.assertEqual(current_selector, selector)
            enabled = next(ready)
            events.append(('enabled', enabled))
            return enabled

        field = SimpleNamespace(send_keys=lambda value: events.append(('keys', value)))
        driver = SimpleNamespace(find_element=lambda *_: field)
        ui = webui.Browser(driver, {})
        by = SimpleNamespace(By=SimpleNamespace(CSS_SELECTOR='css selector'))
        with (
            patch.dict(sys.modules, {'marionette_driver.by': by}),
            patch.object(ui, 'navigate_panel'),
            patch.object(ui, 'js', side_effect=inspect),
        ):
            ui.type(selector, text)
        self.assertEqual(events, [('enabled', False), ('enabled', True), ('keys', text)])


class BrowserRpcClickTests(unittest.TestCase):
    def test_native_click_can_capture_rpc_index_zero_and_target_data(self) -> None:
        ui = webui.Browser(Mock(), {})
        with patch.object(ui, 'js', side_effect=[None, [0, 'event']]) as js, patch.object(ui, 'click') as click:
            self.assertEqual(ui.click_with_rpc_cursor('button[data-history-event]', data_key='historyEvent'), (0, 'event'))
        click.assert_called_once_with('button[data-history-event]')
        self.assertEqual(js.call_args_list[0].args[1:], ('button[data-history-event]', 'historyEvent'))
        self.assertEqual(js.call_count, 2)

    def test_missing_click_fails_and_click_error_still_cleans_up(self) -> None:
        for error in (None, RuntimeError('native driver failure')):
            ui = webui.Browser(Mock(), {})
            expected = webui.base.Failure if error is None else RuntimeError
            with (self.subTest(error=error), patch.object(ui, 'js', return_value=None) as js,
                  patch.object(ui, 'click', side_effect=error), self.assertRaises(expected)):
                ui.click_with_rpc_cursor('#delete-confirm-btn')
            self.assertEqual(js.call_count, 2)
            self.assertIn('__smokeTakeClickCursor?.()', js.call_args.args[0])


# Valid 500×814 monochrome PNG: the size formerly accepted as 438 CSS pixels.
CLAMPED_PNG = (
    'iVBORw0KGgoAAAANSUhEUgAAAfQAAAMuAQAAAADHl8xHAAAASElEQVR42u3BAQEAAACCIP+vbkhAAQAA'
    'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADwZMuAAAGwsFwwAAAAAElFTkSuQmCC'
)


class BrowserSettingsCaptureTests(unittest.TestCase):
    def test_standalone_dialog_captures_the_measured_viewport_without_tab_navigation(self):
        ui = Mock()
        ui.set_narrow_viewport.return_value = False  # Native 438px, no zoom to undo.
        ui.check.return_value = [438, 707]
        size = snapshot_settings_438(ui, None, 'narrow', 'layout', '#row', '#list', 'true')
        self.assertEqual(size, [438, 707])
        ui.set_narrow_viewport.assert_called_once_with(438)
        ui.navigate_panel.assert_not_called()
        ui.js.assert_not_called()  # Do not scroll a tab behind the modal.
        ui.snapshot.assert_called_once_with(None, 'narrow', 438, 900, verify=False, preserve_scroll=True, expected_size=size)
        ui.set_page_zoom.assert_not_called()
        ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)

    def test_kb_capture_can_keep_generic_viewport_checks_on_the_measured_frame(self):
        ui = Mock()
        ui.check.return_value = [438, 611]
        size = snapshot_kb_438(ui, None, 'narrow', 'layout', '#download', 'details', 'true', verify=True)
        ui.snapshot.assert_called_once_with(None, 'narrow', 438, 900, verify=True,
                                            preserve_scroll=True, expected_size=size)
        self.assertEqual(size, [438, 611])

    def test_viewport_setup_failure_restores_zoom_and_desktop(self) -> None:
        ui = Mock()
        ui.set_narrow_viewport.side_effect = RuntimeError('setup failed')
        with self.assertRaisesRegex(RuntimeError, 'setup failed'):
            snapshot_kb_438(ui, None, 'narrow', 'layout', '#info', 'section', 'true')
        ui.set_page_zoom.assert_called_once_with(1)
        ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)
        ui.snapshot.assert_not_called()

    def test_mismatched_png_is_not_recorded_and_restores_desktop(self) -> None:
        driver = Mock()
        driver.screenshot.return_value = CLAMPED_PNG
        ui = webui.Browser(driver, {'screenshots': []})
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(ui, 'set_narrow_viewport', return_value=True),
            patch.object(ui, 'navigate_panel'), patch.object(ui, 'js'),
            patch.object(ui, 'check', return_value=[438, 610]),
            patch.object(ui, 'set_page_zoom') as zoom,
        ):
            output = Path(directory)
            with self.assertRaisesRegex(webui.base.Failure, 'PNG dimensions differ'):
                snapshot_kb_438(ui, output, 'narrow', 'layout', '#info', 'section', 'true')
            self.assertFalse((output / 'narrow.png').exists())
        self.assertEqual(ui.report['screenshots'], [])
        driver.screenshot.assert_called_once_with(format='base64', full=False)
        zoom.assert_called_once_with(1)
        driver.set_window_rect.assert_called_once_with(width=1440, height=1000)


class BrowserTaskLayoutTests(unittest.TestCase):
    def test_activity_actions_and_personal_plan_use_session_tool_tabs(self):
        names = ('browser_smoke_default_entry.py', 'browser_smoke_session_controls.py', 'browser_smoke_webui.py')
        sources = [(ROOT / 'scripts' / name).read_text(encoding='utf-8') for name in names]
        entry_calls, control_calls, driver_calls = (
            [(call.func.attr, call.args[0].value) for call in ast.walk(ast.parse(source))
             if isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute)
             and call.args and isinstance(call.args[0], ast.Constant)]
            for source in sources
        )
        self.assertIn(('panel', '#activity-details'), entry_calls)
        self.assertIn(('panel', '#task-panel'), control_calls)
        self.assertNotIn(('click', '#queue-heading'), entry_calls + control_calls + driver_calls)
        for source in sources:
            self.assertNotIn('.run-dock details', source)
            self.assertNotIn('#settings-team-plan-reminder-save', source)


class BrowserFullWiringTests(unittest.TestCase):
    def setUp(self) -> None:
        self.info = {
            'schema_version': capability_checks.FULL_WIRING_STORAGE_SCHEMA,
            'capabilities': [*capability_checks.FULL_WIRING_REQUIRED_CAPABILITIES, *capability_checks.SSH_HUMAN_CAPABILITIES],
        }
        self.check = capability_checks.full_wiring_capability_contract

    def test_additive_capability_passes_but_missing_and_duplicate_do_not(self) -> None:
        caps = self.info['capabilities']
        caps.append('new.operator.capability')
        self.check(self.info, env={})
        caps.remove('team.manual_completion.wake')
        with self.assertRaisesRegex(webui.base.Failure, 'missing.*team.manual_completion.wake'):
            self.check(self.info, env={})
        caps.extend(['team.manual_completion.wake', 'new.operator.capability'])
        with self.assertRaisesRegex(webui.base.Failure, 'duplicate'):
            self.check(self.info, env={})

    def test_full_wiring_allows_no_claim_next_but_requires_task_save(self) -> None:
        caps = [cap for cap in self.info['capabilities'] if cap != 'team.task.claim_next']
        info = {**self.info, 'capabilities': caps}
        self.check(info, env={})
        self.check({**info, 'capabilities': [*caps, 'team.task.claim_next']}, env={})
        caps.remove('team.task.save')
        with self.assertRaisesRegex(webui.base.Failure, 'missing.*team.task.save'):
            self.check(info, env={})

    def test_optional_ssh_caps_must_match_explicit_expectations(self) -> None:
        for cap, flag in (('ssh.exec', 'PA_SMOKE_EXPECT_SSH_EXEC'), ('ssh.write', 'PA_SMOKE_EXPECT_SSH_WRITE')):
            with self.subTest(cap=cap):
                expected_env = {flag: '1'}
                with self.assertRaisesRegex(webui.base.Failure, 'missing.*' + cap):
                    self.check(self.info, env=expected_env)
                caps = [*self.info['capabilities'], cap]
                info = {**self.info, 'capabilities': caps}
                for disabled in ({}, {flag: '0'}):
                    with self.assertRaisesRegex(webui.base.Failure, 'unexpected.*' + cap):
                        self.check(info, env=disabled)
                self.check(info, env=expected_env)

    def test_partial_or_missing_requested_upload_groups_fail(self) -> None:
        for stem, marker, flag in (
            ('session.image_upload', 'session.input.image_uploads', 'PA_SMOKE_EXPECT_IMAGE_UPLOADS'),
            ('session.document_upload', 'session.input.document_uploads', 'PA_SMOKE_EXPECT_DOCUMENT_UPLOADS'),
        ):
            with self.subTest(stem=stem):
                with self.assertRaisesRegex(webui.base.Failure, 'missing.*' + marker):
                    self.check(self.info, env={flag: '1'})
                caps = [*self.info['capabilities'], stem + '.chunk']
                with self.assertRaisesRegex(webui.base.Failure, 'missing.*' + stem + '.finish'):
                    self.check({**self.info, 'capabilities': caps}, env={})
                caps.extend([marker, *(stem + '.' + name for name in ('begin', 'finish', 'status', 'cancel', 'list'))])
                if stem == 'session.document_upload':
                    with self.assertRaisesRegex(webui.base.Failure, 'missing.*session.input.documents.page'):
                        self.check({**self.info, 'capabilities': caps}, env={})
                    caps.append('session.input.documents.page')
                self.check({**self.info, 'capabilities': caps}, env={flag: '1'})

    def test_input_preview_requires_pdf_pair_and_negotiated_formats(self) -> None:
        caps = [*self.info['capabilities'], input_previews.PREVIEW]
        info = {**self.info, 'capabilities': caps, 'input_document_preview': {'version': 1, 'formats': ['pdf']}}
        with self.assertRaisesRegex(webui.base.Failure, 'require the PDF renderer'):
            self.check(info, env={})
        caps.append('session.artifact.preview')
        with self.assertRaisesRegex(webui.base.Failure, 'missing.*session.artifact.preview.cancel'):
            self.check(info, env={})
        caps.append('session.artifact.preview.cancel')
        self.check(info, env={'PA_SMOKE_EXPECT_PDF_PREVIEW': '1'})
        caps.append('session.artifact.office_preview')
        with self.assertRaisesRegex(webui.base.Failure, 'preview capability payload differs'):
            self.check(info, env={})
        info['input_document_preview']['formats'].extend(['docx', 'xlsx', 'pptx'])
        self.check(info, env={'PA_SMOKE_EXPECT_OFFICE_PREVIEW': '1'})


class BrowserSshGrantsTests(unittest.TestCase):
    def test_full_wiring_requires_current_supported_schema_and_r08_contract(self):
        pair = list(capability_checks.SSH_HUMAN_CAPABILITIES)
        current = capability_checks.FULL_WIRING_STORAGE_SCHEMA
        self.assertEqual(pair, ['grant.remote_ssh', 'ssh.connections.list'])
        self.assertEqual(
            capability_checks.full_wiring_storage_contract(
                {'schema_version': current, 'capabilities': ['session.create', *pair]}),
            (current, tuple(pair)))
        for invalid in [
            {'schema_version': version, 'capabilities': pair}
            for version in (None, True, str(current), current - 7, current - 6,
                            current - 1, current + 1, current * 10)
        ] + [
            {'schema_version': current, 'capabilities': caps}
            for caps in ([], pair[:1], pair[1:], [*pair, pair[0]], [*pair, pair[1]], ['ssh.sources'], None, [1, *pair])
        ]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                capability_checks.full_wiring_storage_contract(invalid)
        with self.assertRaisesRegex(ValueError, f'actual {current + 1}, expected {current}'):
            capability_checks.full_wiring_storage_contract(
                {'schema_version': current + 1, 'capabilities': pair})

    def test_ssh_fixture_is_public_metadata_and_no_run_sentinel(self):
        import base64
        import hashlib
        import tomllib
        with tempfile.TemporaryDirectory(dir=ROOT / "tmp") as temp:
            config = Path(temp) / 'config.toml'
            config.write_text('', encoding='utf-8')
            fingerprint = webui.install_ssh_grants_fixture(temp, config)
            value = tomllib.loads(config.read_text(encoding='utf-8'))['ssh']
            connection = value['connections']['smoke_reader']
            blob = base64.b64decode(connection['host_key_base64'])
            self.assertEqual(fingerprint, 'SHA256:' + base64.b64encode(hashlib.sha256(blob).digest()).decode().rstrip('='))
            self.assertEqual(connection['authorization_scope'], 'account_readonly')
            self.assertEqual(connection['host'], 'ssh.invalid')
            self.assertTrue(Path(value['ssh_program']).is_absolute())
            self.assertFalse(Path(connection['identity_file']).exists())
            self.assertFalse((Path(temp) / 'unexpected-ssh-launch').exists())

    def test_ssh_browser_contract_only_explicit_grant_and_revoke(self):
        import threading
        checks, clicks, snapshots, panels = [], [], [], []
        ui = SimpleNamespace(
            driver=SimpleNamespace(set_window_rect=lambda **kw: None, navigate=lambda _: None),
            type=lambda *a: None, click=clicks.append, panel=panels.append,
            js=lambda *a: {'schema_version': capability_checks.FULL_WIRING_STORAGE_SCHEMA,
                          'capabilities': list(capability_checks.SSH_HUMAN_CAPABILITIES)},
            check=lambda *a: checks.append(a),
            snapshot=lambda *a, **kw: snapshots.append((a, kw)))
        fixture = SimpleNamespace(lock=threading.Lock(), count=0, probes=0)
        report = {}
        with tempfile.TemporaryDirectory(dir=ROOT / "tmp") as temp, patch.object(webui, 'observe'):
            webui.exercise_ssh_grants(ui, 'http://loopback', 'token', None, None, None,
                                     temp, fixture, Path(temp), report)
        self.assertEqual(panels, ['#authorization-panel'])
        self.assertEqual(clicks.count('[data-ssh-grant]'), 1)
        self.assertEqual(clicks.count('[data-ssh-revoke]'), 1)
        self.assertEqual([a[1] for a, kw in snapshots], ['ssh-grant-narrow', 'ssh-revoke-narrow'])
        self.assertTrue(all(a[2:4] == (450, 900) and kw['preserve_scroll'] for a, kw in snapshots))
        self.assertEqual(report['ssh_grants']['model_requests'], 0)
        self.assertEqual(report['ssh_grants']['ssh_launches'], 0)
        scripts = '\n'.join(script for label, script in checks)
        for required in ['expected_configuration_sha256', 'params.confirm===true', 'host_key_sha256',
                         'elementFromPoint', '该远端账号全部可读路径', 'session.submit', 'ssh.read']:
            self.assertIn(required, scripts)


class BrowserSkillsFixtureTests(unittest.TestCase):
    def test_root_image_grant_browser_contract_keeps_explicit_scopes_and_narrow_evidence(self) -> None:
        observations = {"checks": [], "clicks": [], "snapshots": [], "viewports": []}
        image = str(uuid.UUID(int=19))
        document = str(uuid.UUID(int=20))

        def check(label, script):
            observations["checks"].append((label, script))
            if label == "root image grant is explicit and does not grant document parsing":
                return image
            if label == "root image and document permissions coexist as independent grants":
                return document
            return True

        ui = SimpleNamespace(
            check=check,
            click=lambda selector: observations["clicks"].append(selector),
            js=lambda *args: {"innerWidth": 450, "innerHeight": 814, "outerHeight": 900},
            snapshot=lambda *args, **kwargs: observations["snapshots"].append((args, kwargs)),
            driver=SimpleNamespace(
                set_window_rect=lambda **kwargs: observations["viewports"].append(kwargs)
            ),
        )
        png = b'\x89PNG\r\n\x1a\n' + bytes(4) + b'IHDR' + (450).to_bytes(4, 'big') + (814).to_bytes(4, 'big')
        with patch.object(Path, "read_bytes", return_value=png):
            result = session_grants.exercise_root_image_grant(
                ui, Path("unused-screenshot-fixture"), str(uuid.UUID(int=4)), Path("/attached")
            )
        self.assertEqual((result["window_width"], result["window_height"]), (450, 900))
        for filename in ("root-image-grant-narrow.png", "root-image-grant-revoke-narrow.png"):
            self.assertEqual(result["screenshot_geometry"][filename], {
                "innerWidth": 450, "innerHeight": 814, "outerHeight": 900,
                "png_width": 450, "png_height": 814,
            })
        labels = [label for label, _ in observations["checks"]]
        self.assertIn("root image grant controls remain reachable after screenshot", labels)
        self.assertIn("root image revoke remains reachable after screenshot", labels)
        self.assertEqual(result["version"], 4)
        self.assertEqual(result["explicit_revocations"], 2)
        self.assertEqual(
            [(args[1:4], kwargs) for args, kwargs in observations["snapshots"]],
            [
                (("root-image-grant-narrow", 450, 900), {"preserve_scroll": True}),
                (("root-image-grant-revoke-narrow", 450, 900), {"preserve_scroll": True}),
            ],
        )
        for target in (image, document):
            self.assertIn(
                '#root-grant-list [data-root-grant=' + json.dumps(target) + ']',
                observations["clicks"],
            )
        scripts = "\n".join(script for _, script in observations["checks"])
        for required in (
            "list?.version===4", "image_read===false", "row.document_read===false",
            "request.params.image_read===true", "!Object.hasOwn(request.params,'document_read')",
            "request.params.document_read===true", "!Object.hasOwn(request.params,'image_read')",
            "document.elementFromPoint", "parent.clientHeight", "outerHeight===900",
            "elements.push(elements[0]?.closest('li'))",
        ):
            self.assertIn(required, scripts)
        self.assertEqual(observations["viewports"][0], {"width": 450, "height": 900})
        self.assertEqual(observations["viewports"][-1], {"width": 1440, "height": 1000})

    def test_install_skills_fixture_uses_only_temporary_roots(self) -> None:
        with tempfile.TemporaryDirectory(prefix="skill's space ") as directory:
            roots = webui.install_skills_fixture(directory)
            self.assertEqual(roots["project"], Path(directory) / "workspace/.agents/skills")
            self.assertEqual(roots["user"], Path(directory) / "home/.agents/skills")
            self.assertEqual(roots["extra"], Path(directory) / "extra-skills")
            for source, body in (
                ("project", webui.SKILLS_PROJECT_BODY_V1),
                ("user", webui.SKILLS_USER_BODY),
                ("extra", webui.SKILLS_EXTRA_BODY),
            ):
                manifest = (roots[source] / "demo/SKILL.md").read_text(encoding="utf-8")
                self.assertIn("name: demo", manifest)
                self.assertIn(body, manifest)
            self.assertTrue((roots["extra"] / "hidden/SKILL.md").is_file())
            self.assertTrue((roots["project"] / "demo/references/example.md").is_file())
            marker_command = (roots['project'] / 'demo/scripts/run.sh').read_text().splitlines()[1]
            self.assertEqual(shlex.split(marker_command), ['printf', 'executed', '>', str(Path(directory).resolve() / 'workspace/skill-executed')])

    def test_append_skills_config_is_bounded_and_source_qualified(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "core.toml"
            path.write_text("[runtime]\nmax_turn_seconds = 60\n", encoding="utf-8")
            roots = webui.install_skills_fixture(directory)
            webui.append_skills_config(path, roots)
            text = path.read_text(encoding="utf-8")
            self.assertEqual(tomllib.loads(text)["runtime"]["max_turn_seconds"], 60)
            self.assertIn("[runtime.skills]", text)
            self.assertIn('disabled = ["extra.team:hidden"]', text)
            self.assertIn("[runtime.skills.extra_dirs]", text)
            self.assertIn('team = "' + str(roots["extra"]) + '"', text)

    def test_skills_journey_dispatch_requires_explicit_opt_in(self) -> None:
        for value in (None, '0', '1'):
            env = {} if value is None else {'PA_SMOKE_SKILLS': value}
            with (self.subTest(value=value), tempfile.TemporaryDirectory() as directory,
                  patch.dict(os.environ, env, clear=True),
                  patch.object(webui, 'exercise_skills', autospec=True) as skills,
                  patch.object(webui, 'exercise_ui', autospec=True) as default):
                root, driver, fixture, report = Path(directory), Mock(), object(), {'stage': 'dispatch'}
                driver.execute_script.return_value = {}
                workspace, downloads = root / 'workspace', root / 'downloads'
                webui.exercise(driver, 'endpoint', 'token', workspace, downloads, 'core', root, fixture, root, report)
                if value == '1':
                    default.assert_not_called()
                    skills.assert_called_once_with(ANY, 'endpoint', 'token', workspace, fixture, root, report, webui.observe)
                else:
                    skills.assert_not_called()
                    default.assert_called_once_with(ANY, 'endpoint', 'token', workspace, downloads, 'core', root, fixture, root, report)

    def test_skill_settings_windows_count_requests_at_emission(self) -> None:
        before = ['session.command', 'session.submit', 'session.skills.read']
        receipt = dict(id=25, http=200, params={'session_id': 'sid'}, result={
            'source': 'live_catalog', 'selected_id': 'project:demo', 'selection_event_id': 'last',
        })

        def visit(methods, *, cached=False, call=None):
            ui = Mock(report={'skills': {'session_id': 'sid', 'snapshot_v1': {'selection_event_id': 'last'}}, 'checks': []})
            ui.js.side_effect = [before + methods, receipt if call is None else call]
            harness_settings.check_skill_settings_reads(ui, len(before), cached=cached)
            if cached:
                self.assertEqual(ui.js.call_count, 1)
            else:
                self.assertEqual(ui.js.call_args.args[1], len(before) + methods.index('session.skills'))
            return ui.report['skills']['panel_visits']['reopened' if cached else 'first']['catalog_rpc_ids']

        reads = ['harness.settings.get', 'session.skills', 'session.state']
        self.assertEqual(visit(reads), [25])
        self.assertEqual(visit(['session.state'], cached=True), [])
        for bad, cached in (([], False), (reads + ['session.skills'], False), (reads, True)):
            with self.subTest(bad=bad, cached=cached), self.assertRaises(webui.base.Failure):
                visit(bad, cached=cached)
        for method in ('session.skills.read', 'session.command', 'session.submit', 'harness.settings.save', 'harness.settings.reset'):
            for cached in (False, True):
                with self.subTest(method=method, cached=cached), self.assertRaises(webui.base.Failure):
                    visit(([] if cached else reads) + [method], cached=cached)
        for override in ({'http': None}, {'error': {'code': -1}}, {'params': {'session_id': 'other'}},
                         {'result': dict(receipt['result'], selection_event_id='old')}):
            with self.subTest(override=override), self.assertRaises(webui.base.Failure):
                visit(reads, call={**receipt, **override})

    def test_skill_clear_requires_an_explicit_null(self) -> None:
        result = dict(command='/skill', queued=True, selection_only=True, selected_id=None,
                      applies='next_step', effect='none', selection_event_id='clear-event')
        self.assertEqual(skill_selection._selection_event({'result': result}, None), 'clear-event')
        del result['selected_id']
        with self.assertRaises(KeyError):
            skill_selection._selection_event({'result': result}, None)

    def test_frozen_skill_requires_reselection_event_and_only_its_body(self) -> None:
        rendered = 'project:demo\n' + skill_selection.SKILLS_PROJECT_BODY_V1
        frozen = dict(available=True, source='last_main_request_snapshot', snapshot_event_id='snapshot',
                      selection_event_id='second', catalog={'selection': {'id': 'project:demo'}},
                      rendered=rendered, rendered_sha256=hashlib.sha256(rendered.encode()).hexdigest())
        skill_selection._check_frozen(frozen, 'second')
        for wrong in ('first', 'clear', 'snapshot'):
            with self.subTest(wrong=wrong), self.assertRaises(webui.base.Failure):
                skill_selection._check_frozen(frozen, wrong)
        for body in (skill_selection.SKILLS_USER_BODY, skill_selection.SKILLS_EXTRA_BODY, skill_selection.SKILLS_PROJECT_BODY_V2):
            mixed = rendered + '\n' + body
            with self.subTest(body=body), self.assertRaises(webui.base.Failure):
                skill_selection._check_frozen(dict(frozen, rendered=mixed, rendered_sha256=hashlib.sha256(mixed.encode()).hexdigest()), 'second')

    def test_default_smoke_stays_unchanged_unless_opted_in(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        self.assertIn("if skills_fixture_enabled():", source)
        self.assertIn("else:\n            exercise_ui", source)
        self.assertIn("if skills_fixture_enabled() and '--config' in argv:", source)

    def test_skills_driver_does_not_reference_local_provider_key_file(self) -> None:
        for module in (webui, skill_selection):
            with self.subTest(module=module.__name__):
                self.assertNotIn("tmp/deepseek.test-api-key.txt", Path(module.__file__).read_text(encoding="utf-8"))

    def test_debug_ui_asset_rendering_test_migrated_to_webui(self) -> None:
        source = (ROOT / "scripts" / "test_ui_rendering.js").read_text(encoding="utf-8")
        self.assertIn("plugins/webui/static/renderers/safe.mjs", source)
        self.assertIn("plugins/webui/static/state.mjs", source)
        self.assertIn("safe.highlight", source)
        self.assertIn("state.submission", source)
        self.assertNotIn("plugins/debug-ui", source)

    def test_shared_browser_fixture_no_longer_installs_a_debug_ui_driver(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        self.assertIn("exercise = None", source)
        self.assertIn("no browser smoke exercise driver installed", source)
        self.assertNotIn("def exercise(driver", source)
        self.assertNotIn("debug-ui", source)



class BrowserOfficeArtifactFixtureTests(unittest.TestCase):
    def test_office_artifacts_add_exact_copies_only_in_opt_in_mode(self) -> None:
        fixture = SimpleNamespace(artifact_expected={
            fmt: {"sha256": str(index) * 64, "bytes": index}
            for index, fmt in enumerate(artifacts.FORMATS, 1)
        })
        body = {"tools": [
            {"function": {"name": name}}
            for name in ("document_inspect", "document_write", "file_read", "command_execute")
        ]}
        for enabled, count in (("0", 8), ("1", 10)):
            with self.subTest(enabled=enabled), patch.dict(os.environ, {
                "PA_SMOKE_ARTIFACTS": "1",
                "PA_SMOKE_EXPECT_OFFICE_PREVIEW": "1",
                "PA_OFFICE_PREVIEW_HOME": "/trusted/converter-fixture",
                "PA_SMOKE_OFFICE_PREVIEW": enabled,
            }):
                _, reply, finish = artifacts.artifact_reply(fixture, 1, body)
                calls = {
                    call["id"]: json.loads(call["function"]["arguments"])
                    for call in reply["tool_calls"]
                }
                self.assertEqual(finish, "tool_calls")
                self.assertEqual(len(calls), count)
                self.assertEqual(calls["artifact-generated-pdf"]["expected_sha256"],
                                 fixture.artifact_expected["pdf"]["sha256"])
                if enabled == "1":
                    for fmt in ("docx", "xlsx", "pptx"):
                        request = calls["artifact-generated-" + fmt]
                        self.assertEqual(request["source"], "sample." + fmt)
                        self.assertEqual(request["expected_sha256"], fixture.artifact_expected[fmt]["sha256"])
                        self.assertEqual(request["operations"], [artifacts.OFFICE_OPERATIONS[fmt]])
                else:
                    self.assertNotIn("source", calls["artifact-generated-docx"])
                    self.assertNotIn("artifact-generated-xlsx", calls)
                    self.assertNotIn("artifact-generated-pptx", calls)


class BrowserInputDocumentPreviewFixtureTests(unittest.TestCase):
    def test_input_preview_capability_accepts_only_closed_negotiated_formats(self):
        method = input_previews.PREVIEW
        for office, formats in ((False, ["pdf"]), (True, ["pdf", "docx", "xlsx", "pptx"])):
            with self.subTest(office=office):
                caps = {"capabilities": [method], "input_document_preview": {"version": 1, "formats": formats}}
                self.assertTrue(input_previews.preview_capability(caps, True, office))
                self.assertFalse(input_previews.preview_capability(caps, True, not office))
                self.assertFalse(input_previews.preview_capability(caps, False, office))
                for extra in ({"format": formats[0]}, {"version": True}, {"formats": list(reversed(formats)) + ["pdf"]}):
                    self.assertFalse(input_previews.preview_capability(
                        {**caps, "input_document_preview": {**caps["input_document_preview"], **extra}}, True, office,
                    ))
        self.assertTrue(input_previews.preview_capability({"capabilities": []}, False, False))
        self.assertFalse(input_previews.preview_capability(
            {"capabilities": [], "input_document_preview": None}, False, False,
        ))

    def test_input_preview_reply_is_bound_to_accepted_document_and_png_geometry(self):
        session, document, preview = (str(uuid.uuid4()) for _ in range(3))
        item = {"document_id": document, "asset": {"sha256": "a" * 64, "bytes": 17}}
        params = {"session_id": session, "document_id": document, "preview_id": preview,
                  "expected_sha256": item["asset"]["sha256"], "page": 1}
        reply = {"session_id": session, "document_id": document, "preview_id": preview,
                 "source_sha256": item["asset"]["sha256"], "page": 1, "pages": 2,
                 "width": 600, "height": 800, "bytes": 200, "sha256": "b" * 64, "mime": "image/png"}
        self.assertTrue(input_previews.closed_preview_metadata(params, reply, session, item, 1))
        for change in ({"document_id": str(uuid.uuid4())}, {"source_sha256": "c" * 64},
                       {"page": True}, {"width": 1600, "height": 1600}, {"event_id": str(uuid.uuid4())}):
            self.assertFalse(input_previews.closed_preview_metadata(params, {**reply, **change}, session, item, 1))
        self.assertFalse(input_previews.closed_preview_metadata(
            {**params, "format": "pdf"}, reply, session, item, 1,
        ))

    def test_preview_mode_is_independent_and_only_consumption_has_a_model_reply(self):
        fixture = SimpleNamespace(input_preview_documents=[
            {"document_id": str(uuid.uuid4()), "format": fmt, "asset": {"sha256": "a" * 64}}
            for fmt in input_previews.FORMATS
        ])
        content = "\n".join([
            *(f"- document_id={row['document_id']} format={row['format']}" for row in fixture.input_preview_documents),
            input_previews.PROMPT,
        ])
        body = {"messages": [{"role": "user", "content": content}]}
        self.assertEqual(input_previews.input_document_preview_reply(fixture, 1, body), (
            1, {"role": "assistant", "content": input_previews.FINAL}, "stop",
        ))
        with self.assertRaises(input_previews.base.Failure):
            input_previews.input_document_preview_reply(fixture, 2, body)
        with self.assertRaises(input_previews.base.Failure):
            input_previews.input_document_preview_reply(fixture, 1, {
                "messages": [{"role": "user", "content": "a" * 64 + "\n" + content}],
            })
        runner = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        dispatch = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        self.assertIn("input document previews require their own fixture scenario", runner)
        self.assertIn("elif os.environ.get('PA_SMOKE_INPUT_DOCUMENT_PREVIEWS') == '1':", dispatch)
        contract = (ROOT / "scripts" / "browser_smoke_capabilities.py").read_text(encoding="utf-8")
        self.assertIn("settings.get('PA_SMOKE_EXPECT_INPUT_DOCUMENT_PREVIEWS')", contract)


class BrowserQuestionsFixtureTests(unittest.TestCase):
    def test_questions_firefox_path_is_opt_in_and_covers_real_boundaries(self) -> None:
        journey = (ROOT / "scripts" / "browser_smoke_questions.py").read_text(encoding="utf-8")
        fixture = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        for needle in (
            "def exercise_questions",
            "b.click();b.click()",
            "if(!card)return false;",
            "reload_selected_session(ui, ui.js('return location.href;'), sid, observe)",
            '![""" + json.dumps(multi_id) + """,""" + json.dumps(custom_id) + """].includes',
            "refresh restores session and stable answered question",
            "refreshed custom answer is actionable",
            "timeout becomes needs_input and stop question arrives",
            "immediate stop closes question and disables late answer",
            "question card at measured narrow viewport has no horizontal overflow",
            "narrow_actual_px",
            "follow_bottom=False",
        ):
            self.assertIn(needle, journey)
        self.assertIn("context_budget_tokens = 131072", fixture)
        self.assertIn('if os.environ.get("PA_SMOKE_QUESTIONS") == "1":', fixture)
        self.assertIn("def reply_questions", fixture)
        self.assertIn("return self.reply_questions(n, body, results)", fixture)
        self.assertIn('and os.environ.get("PA_SMOKE_QUESTIONS") != "1"):', fixture)
        self.assertIn("unexpected additional questions fixture request", fixture)

    def test_question_smoke_python_sources_parse(self) -> None:
        for name in ("browser_smoke.py", "browser_smoke_webui.py", "browser_smoke_questions.py", "test_browser_smoke_webui.py"):
            path = ROOT / "scripts" / name
            source = path.read_text(encoding="utf-8")
            with warnings.catch_warnings():
                warnings.simplefilter("error", SyntaxWarning)
                ast.parse(source, filename=str(path))
                compile(source, str(path), "exec")

    def test_questions_opt_in_does_not_replace_default_smoke(self) -> None:
        endpoint, token, fixture = 'http://fixture.invalid', 'token', object()
        with tempfile.TemporaryDirectory() as directory, patch.object(webui.Browser, 'js', return_value={}):
            root = Path(directory)
            for enabled in (False, True):
                env = {'PA_SMOKE_QUESTIONS': '1'} if enabled else {}
                with (self.subTest(enabled=enabled), patch.dict(os.environ, env, clear=True),
                      patch.object(webui, 'exercise_ui', autospec=True) as default,
                      patch.object(webui, 'exercise_questions', autospec=True) as questions):
                    report = {'stage': 'dispatch'}
                    webui.exercise(Mock(), endpoint, token, root, root, None, root, fixture, root, report)
                    if enabled:
                        questions.assert_called_once_with(ANY, endpoint, token, fixture, root, report, webui.observe)
                        default.assert_not_called()
                    else:
                        default.assert_called_once()
                        questions.assert_not_called()


class DirectSettingsEntryTests(unittest.TestCase):
    menu_check = 'narrow app menu does not cover the composer'

    def test_routes_layout_and_catalog_from_one_observed_snapshot(self):
        provider = ['provider.settings.' + op for op in ('get', 'save', 'reset')]
        harness = ['harness.settings.' + op for op in ('get', 'save', 'reset')]
        runtime = ['runtime', 'prompts', 'tools', 'system']
        archive = ['workspace.' + op for op in ('get', 'list', 'archive', 'restore')]
        kb = ['kb.' + op for op in ('observe', 'categories', 'tags', 'items', 'evidence',
                                    'relations', 'revisions', 'search')] + ['grant.manage']
        for advertised, expected, visits in (
            ([], [], []),
            (provider[:-1] + harness[:-1] + archive[:-1] + kb[:-1] + ['workbench.settings.get'], [], []),
            (harness + ['team.member.tools'], runtime, ['runtime']),
            (provider, ['provider'], ['provider']),
            (['plugin.status'], ['ingress'], ['ingress']),
            (['ingress.settings.get'], ['ingress'], ['ingress']),
            (archive, ['archive'], ['archive']), (kb, ['kb'], ['kb']),
            (provider + harness + ['plugin.status'] + kb + archive,
             ['provider', 'ingress', 'runtime', 'prompts', 'tools', 'archive', 'kb', 'system'],
             ['provider', 'runtime', 'kb', 'ingress']),
        ):
            with self.subTest(advertised=advertised):
                ui, report, output, fixture, count = Mock(), {}, Path('.'), Mock(), Mock()
                ui.report = report
                ui.set_narrow_viewport.return_value = True
                ui.check.side_effect = lambda label, _: [420, 607] if label == self.menu_check else True
                click_tops = [None] * (2 * len(visits)) if len(expected) > 1 else []
                if click_tops:
                    click_tops[0] = 73.5  # Reopen a scrolled active page.
                    if len(visits) == 1:
                        click_tops[1] = 0  # Still the active page, now at the top.
                route_calls = iter([advertised] + click_tops)
                dimensions = [[420, 590 + i] for i in range(1 + len(visits))] if visits else []
                sizes = iter(dimensions)
                ui.js.side_effect = lambda script: (next(sizes) if 'matchMedia' in script else next(route_calls))
                with patch.object(settings_layout.time, 'sleep'), patch.object(
                        catalog_settings, 'exercise_catalog_settings') as catalog:
                    caps, tabs = catalog_settings.exercise_settings_entry(ui, output, fixture, report, count)
                self.assertEqual(caps, advertised)  # Includes non-settings capabilities for later checks.
                self.assertEqual(tabs, expected)
                self.assertEqual(ui.js.call_count, 1 + len(click_tops) + len(dimensions))
                scroll_checks = [c.args for c in ui.check.call_args_list if c.args[0].startswith('settings body ')]
                self.assertEqual(len(scroll_checks), len(click_tops))
                for (label, expr), top in zip(scroll_checks, click_tops):
                    self.assertEqual(label.split(' (')[0], 'settings body scroll resets to top on tab switch'
                                     if top is None else 'settings body retains scroll on active tab')
                    self.assertIn(f'body.scrollTop==={0 if top is None else top}', expr)
                names = [c.args[1] for c in ui.snapshot.call_args_list]
                views = ('desktop-dialog', 'narrow-dialog') if visits else ()
                self.assertEqual(names, [shot for view in views for shot in [view, *(view+'-'+tab for tab in visits)]])
                self.assertEqual([c.kwargs['expected_size'] for c in ui.snapshot.call_args_list],
                                 [None] * len(dimensions) + dimensions)
                self.assertEqual([f['viewport'] for f in report.get('settings_layout_frames', {}).values()], dimensions)
                self.assertEqual(ui.open_workspace_settings.call_count, 2 if visits else 0)
                self.assertEqual(report['settings_menu_viewport'], [420, 607])
                ui.set_narrow_viewport.assert_called_once_with(420)
                ui.set_page_zoom.assert_called_once_with(1)
                # No second uncalibrated resize between closing settings and checking the menu.
                self.assertEqual(ui.driver.set_window_rect.call_args_list,
                                 [call(width=1440, height=1000)] * (2 if visits else 1))
                gate, = [i for i, c in enumerate(ui.mock_calls) if c[0] == 'check' and c.args[0] == self.menu_check]
                self.assertEqual(ui.mock_calls[gate-1], call.click('#settings-close') if visits else call.set_narrow_viewport(420))
                self.assertEqual(ui.mock_calls[gate+1], call.set_page_zoom(1))
                labels = [c.args[0] for c in ui.check.call_args_list]
                self.assertEqual(sum(label.startswith('single settings panel') for label in labels),
                                 2 if len(tabs) == 1 else 0)
                self.assertEqual(sum(label.startswith('status-only plugin panel') for label in labels),
                                 2 if 'ingress' in tabs and 'ingress.settings.get' not in caps else 0)
                if 'provider' in tabs:
                    catalog.assert_called_once_with(ui, fixture, report, count, caps, tabs)
                else:
                    catalog.assert_not_called()
                    self.assertEqual(report['provider_settings'], 'capabilities not advertised; skipped')
                    self.assertIn('shared settings entry available without Provider catalog' if tabs else
                                  'settings entry hidden without any settings capability', labels)

    def test_failed_menu_measurement_restores_desktop_without_a_receipt_or_catalog(self):
        for caps in ([], ['provider.settings.' + op for op in ('get', 'save', 'reset')]):
            with self.subTest(caps=caps):
                ui, report = Mock(), {}
                ui.report = report
                ui.set_narrow_viewport.return_value = True
                ui.js.side_effect = lambda script: [420, 611] if 'matchMedia' in script else caps

                def check(label, _):
                    if label == self.menu_check:
                        raise catalog_settings.base.Failure('menu measurement failed')
                    return 'provider'

                ui.check.side_effect = check
                with (patch.object(settings_layout.time, 'sleep'), patch.object(catalog_settings, 'exercise_catalog_settings') as catalog,
                      self.assertRaisesRegex(catalog_settings.base.Failure, 'menu measurement failed')):
                    catalog_settings.exercise_settings_entry(ui, None, None, report, None)
                self.assertNotIn('settings_menu_viewport', report)
                self.assertNotIn('provider_settings', report)
                ui.set_page_zoom.assert_called_once_with(1)
                self.assertEqual(ui.driver.set_window_rect.call_args, call(width=1440, height=1000))
                catalog.assert_not_called()

    def test_missing_or_malformed_snapshot_is_not_an_empty_announcement(self):
        for malformed in (None, 'plugin.status', ['plugin.status', None]):
            with self.subTest(malformed=malformed):
                ui = Mock()
                ui.js.return_value = malformed
                with self.assertRaisesRegex(catalog_settings.base.Failure, 'system.info capabilities'):
                    catalog_settings.exercise_settings_entry(ui, Path('.'), None, {}, None)
                ui.open_workspace_settings.assert_not_called()


class BrowserPluginStatusReadTests(unittest.TestCase):
    """The Ingress read journey enters on either read capability and never writes."""

    STATUS = {'state': 'running', 'plugins': [{'instance_id': 'smoke-plugin'}]}

    def exercise(self, caps, methods):
        ui = Mock()
        ui.check.return_value = {'result': dict(self.STATUS)}
        ui.js.side_effect = lambda *call: list(methods) if len(call) > 1 else 0
        report = {}
        with patch.object(catalog_settings.base, 'wait_for') as wait:
            catalog_settings.exercise_plugin_status_read(ui, list(caps), report)
        return ui, report, wait

    def test_capability_combinations_enter_skip_and_report_a_read(self):
        table = (
            ([], [], None, 0),
            (['ingress.settings.get'], ['ingress.settings.get'], 'unsupported', 0),
            (['plugin.status'], ['plugin.status', 'plugin.status'], 'running', 1),
            (['ingress.settings.get', 'plugin.status'],
             ['ingress.settings.get', 'plugin.status', 'plugin.status'], 'running', 1),
        )
        for caps, methods, state, refreshes in table:
            with self.subTest(caps=caps):
                ui, report, wait = self.exercise(caps, methods)
                if state is None:
                    self.assertEqual((report, ui.click.call_args_list, ui.js.call_args_list), ({}, [], []))
                    wait.assert_not_called()
                    continue
                self.assertEqual(ui.click.call_args_list[0].args, ('#settings-tab-ingress',))
                self.assertEqual(sum(call.args == ('#settings-plugin-status-refresh',)
                                     for call in ui.click.call_args_list), refreshes)
                self.assertEqual(report['plugin_status_read'], {
                    'state': state, 'instance_ids': ['smoke-plugin'] if refreshes else [],
                    'explicit_refresh_reads': refreshes, 'methods': methods})
                self.assertEqual(wait.call_count, refreshes)

    def test_read_only_allowlist_rejects_mixed_or_lifecycle_observations(self):
        for caps, methods in (
            (['plugin.status'], ['plugin.status', 'ingress.settings.get']),
            (['ingress.settings.get', 'plugin.status'], ['plugin.status', 'plugin.restart']),
        ):
            with self.subTest(methods=methods), self.assertRaisesRegex(
                    catalog_settings.base.Failure, 'lifecycle action'):
                self.exercise(caps, methods)


class ModelDiscoveryEntryTests(unittest.TestCase):
    provider = ['provider.settings.' + op for op in ('get', 'save', 'reset')]
    discover = 'provider.models.discover'

    def test_skip_is_reported_without_touching_the_ui(self):
        missing = 'provider.models.discover not advertised'
        no_tab = 'provider settings tab unavailable'
        for caps, message in (([], missing), (self.provider, missing), ([self.discover], no_tab),
                              ([self.discover, 'plugin.status'], no_tab),
                              ([self.discover, *self.provider[:-1], 'workbench.provider.settings.reset'], no_tab)):
            with self.subTest(caps=caps):
                ui, report = Mock(), {'checks': []}
                self.assertFalse(catalog_settings.enter_model_discovery(ui, caps, report))
                self.assertEqual(ui.mock_calls, [])
                self.assertEqual(report['provider_model_discovery']['skipped'], message)
                self.assertEqual(report['checks'], ['provider model discovery skipped (' + message + ')'])

    def test_only_clicks_the_provider_tab_when_there_is_a_strip(self):
        for extra, already_open in (([], False), (['plugin.status'], False), (['plugin.status'], True)):
            with self.subTest(extra=extra, already_open=already_open):
                ui, report = Mock(), {'checks': []}
                ui.js.side_effect = [already_open, True]  # Dialog state, then loaded Provider panel.
                self.assertTrue(catalog_settings.enter_model_discovery(ui, [*self.provider, self.discover, *extra], report))
                if already_open:
                    ui.open_workspace_settings.assert_not_called()
                else:
                    ui.open_workspace_settings.assert_called_once_with()
                if extra:
                    ui.click.assert_called_once_with('#settings-tab-provider')
                else:
                    ui.click.assert_not_called()
                self.assertNotIn('provider_model_discovery', report)

    def test_unreachable_advertised_entry_fails_instead_of_recording_a_skip(self):
        ui, report = Mock(), {'checks': []}
        ui.js.return_value = False  # A closed dialog must be reachable via the menu.
        ui.open_workspace_settings.side_effect = RuntimeError('entry hidden')
        with self.assertRaisesRegex(RuntimeError, 'entry hidden'):
            catalog_settings.enter_model_discovery(ui, [*self.provider, self.discover], report)
        self.assertNotIn('provider_model_discovery', report)


class BrowserCurrentHistoryTests(unittest.TestCase):
    @staticmethod
    def receipts(query: str, role: str, event_id: str, text: str) -> tuple[dict, dict]:
        sha = hashlib.sha256(text.encode('utf-8')).hexdigest()
        hit = {'session_id': 'current', 'event_id': event_id, 'role': role, 'text_sha256': sha}
        search = {'method': 'session.search', 'http': 200, 'params': {'session_id': 'current', 'query': query},
                  'result': {'session_id': 'current', 'matches': [hit]}}
        read = {'method': 'session.event.get', 'http': 200,
                'params': {'session_id': 'current', 'event_id': event_id, 'expected_text_sha256': sha},
                'result': {**hit, 'text': text, 'end_of_event': True}}
        return search, read

    def test_default_history_pairs_both_native_clicks_with_the_visible_original(self) -> None:
        assistant = self.receipts('Browser smoke complete', 'assistant', 'assistant-event', webui.base.FINAL)
        user = self.receipts('Read doc.txt', 'user', 'user-event', webui.base.FIRST_INPUT)
        ui = Mock(report={'checks': []})
        ui.click_with_rpc_cursor.side_effect = [(2, None), (4, 'assistant-event'), (5, None), (6, 'user-event')]
        ui.js.side_effect = [True, [*assistant, assistant[0], None, assistant[1], *user]]

        session_history.exercise_current_session_history(ui, 'current')

        ui.panel.assert_called_once_with('#history-panel')
        self.assertEqual(ui.type.call_args_list, [call('#history-query', 'Browser smoke complete'),
                                                  call('#history-query', 'Read doc.txt')])
        self.assertEqual(ui.click_with_rpc_cursor.call_args_list, [call('#history-search'),
                         call('#history-results button[data-history-event]', data_key='historyEvent')] * 2)
        for check_call, text in zip(ui.check.call_args_list[1::2], (webui.base.FINAL, webui.base.FIRST_INPUT), strict=True):
            self.assertIn('.checkVisibility({checkVisibilityCSS:true,checkOpacity:true})', check_call.args[1])
            self.assertIn(json.dumps(text), check_call.args[1])
        self.assertIn("!document.querySelector('#history-panel img,#history-panel script')", ui.check.call_args_list[1].args[1])
        self.assertEqual(ui.report['checks'], ['history read RPC binds the search source fingerprint'])

    def test_history_rejects_matching_request_emitted_while_waiting_for_native_click(self) -> None:
        assistant = self.receipts('Browser smoke complete', 'assistant', 'assistant-event', webui.base.FINAL)
        user = self.receipts('Read doc.txt', 'user', 'user-event', webui.base.FIRST_INPUT)
        for search_cursor, read_cursor in ((1, 1), (0, 2)):
            # The same query or event already has a successful receipt, but its request
            # was emitted before the respective target click, not by that click.
            ui = Mock(report={'checks': []})
            ui.click_with_rpc_cursor.side_effect = [(search_cursor, None), (read_cursor, 'assistant-event'),
                                                    (2, None), (3, 'user-event')]
            ui.js.side_effect = [True, [*assistant, *user]]
            with (self.subTest(search_cursor=search_cursor, read_cursor=read_cursor),
                  self.assertRaisesRegex(webui.base.Failure, 'history click windows')):
                session_history.exercise_current_session_history(ui, 'current')
            self.assertEqual(ui.report['checks'], [])

    def test_history_rejects_stale_wrong_or_extra_observations(self) -> None:
        text = '  中文原文\n '
        search, read = self.receipts('原文', 'user', 'event', text)
        pending = {k: read[k] for k in ('method', 'params')}
        hit = search['result']['matches'][0]
        search_without_sha = {**search, 'result': {**search['result'], 'matches': [
            {k: v for k, v in hit.items() if k != 'text_sha256'}]}}
        read_without_sha = {**read, 'params': {'session_id': 'current', 'event_id': 'event'}}
        cases = {
            'only old replies': ([search, read], (2, 2, 2), 'event'),
            'read emitted before its click': ([search, read], (0, 2, 2), 'event'),
            'wrong scope method': ([{**search, 'method': 'session.search.page'}, read], (0, 1, 2), 'event'),
            'wrong search query': ([{**search, 'params': {**search['params'], 'query': 'other'}}, read], (0, 1, 2), 'event'),
            'wrong request session': ([search, {**read, 'params': {**read['params'], 'session_id': 'peer'}}], (0, 1, 2), 'event'),
            'wrong receipt session': ([search, {**read, 'result': {**read['result'], 'session_id': 'peer'}}], (0, 1, 2), 'event'),
            'wrong hit session': ([{**search, 'result': {**search['result'], 'matches': [{**hit, 'session_id': 'peer'}]}},
                                   read], (0, 1, 2), 'event'),
            'wrong clicked id': ([search, read], (0, 1, 2), 'other'),
            'wrong read receipt id': ([search, {**read, 'result': {**read['result'], 'event_id': 'other'}}], (0, 1, 2), 'event'),
            'missing fingerprint': ([search_without_sha, read_without_sha], (0, 1, 2), 'event'),
            'extra in-flight search': ([search, {'method': 'session.search'}, read], (0, 2, 3), 'event'),
            'extra in-flight read': ([search, read, pending], (0, 1, 3), 'event'),
            'in-flight read only': ([search, pending], (0, 1, 2), 'event'),
            'failed read': ([search, {**pending, 'http': 200, 'error': {'code': -32000}}], (0, 1, 2), 'event'),
            'different read text': ([search, {**read, 'result': {**read['result'], 'text': text.strip()}}], (0, 1, 2), 'event'),
        }
        for name, (rpc, marks, event_id) in cases.items():
            with self.subTest(name=name), self.assertRaises(webui.base.Failure):
                session_history.require_history_read(rpc, marks, session_id='current', query='原文',
                                                     role='user', event_id=event_id, text=text)

    def test_workspace_history_read_requires_fresh_source_receipts(self) -> None:
        text, event = '合成归档原文', 'source-event'
        session_id, query, role = 'source', '归档', 'assistant'
        sha = hashlib.sha256(text.encode('utf-8')).hexdigest()
        reference = {'session_id': session_id, 'event_id': event, 'seq': '29', 'role': role, 'text_sha256': sha}
        search = {'method': 'session.search.page', 'http': 200, 'params': {'query': query, 'lifecycle': 'archived'},
                  'result': {'workspace_id': 'workspace', 'matches': [{**reference, 'session_lifecycle': 'archived'}]}}
        read = {'method': 'session.event.get', 'http': 200, 'params': {
            'session_id': session_id, 'event_id': event, 'offset': 0, 'expected_text_sha256': sha},
            'result': {**reference, 'text': text, 'end_of_event': True, 'truncated': False,
                       'start_offset': 0, 'next_offset': len(text.encode('utf-8'))}}

        def validate(rpc, marks=(0, 1, 2), clicked=event):
            return session_history.require_history_read(
                rpc, marks, session_id=session_id, query=query, role=role, event_id=clicked, text=text,
                workspace_lifecycle=('archived', 'archived'))
        # None stands for legitimate source metadata RPCs in this scope.
        self.assertEqual(validate([search, read, search, None, read], (2, 4, 5)), read['result'])

        other_event = {**read, 'params': {**read['params'], 'event_id': 'other-event'},
                       'result': {**read['result'], 'event_id': 'other-event'}}
        cases = {
            'same session, body and hash but different read event': ([search, other_event], (0, 1, 2), event),
            'same event read before clicked': ([search, read, None], (0, 2, 3), event),
            'only the previously successful archived read': ([search, read, search, None], (2, 3, 4), event),
            'wrong clicked event': ([search, read], (0, 1, 2), 'other-event'),
            'workspace request scoped to session': ([{**search, 'params': {**search['params'], 'session_id': None}},
                                                    read], (0, 1, 2), event),
            'wrong requested lifecycle': ([{**search, 'params': {**search['params'], 'lifecycle': 'all'}}, read],
                                          (0, 1, 2), event),
            'wrong returned lifecycle': ([{**search, 'result': {**search['result'],
                                           'matches': [{**reference, 'session_lifecycle': 'active'}]}}, read], (0, 1, 2), event),
            'wrong returned sequence': ([search, {**read, 'result': {**read['result'], 'seq': '30'}}], (0, 1, 2), event),
            'truncated read': ([search, {**read, 'result': {**read['result'], 'truncated': True}}], (0, 1, 2), event),
            'second read still in flight': ([search, read, {'method': 'session.event.get'}], (0, 1, 3), event),
        }
        for name, (rpc, marks, clicked) in cases.items():
            with self.subTest(case=name), self.assertRaises(webui.base.Failure):
                validate(rpc, marks, clicked)


class BrowserHistoryLinkCancelTests(unittest.TestCase):
    prompt = '当前系统提示尚未保存。切换会话并放弃这份提示草稿？'
    lookup = ['session.get', 'other', 200, 'other', False]

    def browser(self, calls):
        ui = Mock(report={'checks': []})
        ui.take_alert.return_value = self.prompt
        ui.js.side_effect = [None, calls]
        return ui

    def test_dismisses_native_prompt_and_checks_the_same_draft_before_and_after(self):
        ui = self.browser([self.lookup])
        result = session_history.exercise_history_link_cancel(ui, 'current', '#session=other')
        ui.panel.assert_called_once_with('#model-panel')
        ui.type.assert_called_once_with('#prompt-override', 'synthetic unsaved prompt')
        ui.take_alert.assert_called_once_with(accept=False)
        draft_before, draft_after = [c.args[1] for c in ui.check.call_args_list]
        self.assertEqual(draft_before, draft_after)
        self.assertIn('#manage-session-id', draft_after)
        self.assertIn('#prompt-dirty', draft_after)
        schedule, read = [c.args for c in ui.js.call_args_list]
        self.assertEqual(schedule[1], '#session=other')
        self.assertIn('o.historyLinkCursor=o.rpc.length;location.hash=hash;', schedule[0])
        self.assertNotIn('window.confirm', schedule[0])
        self.assertEqual(read[1], 'other')
        self.assertEqual(result, {'source_session_id': 'current', 'requested_session_id': 'other',
                                  'native_prompt_dismissed': True, 'target_lookups': 1,
                                  'target_state_reads': 0, 'prompt_writes': 0})

    def test_requires_the_native_prompt_for_this_switch(self):
        for case in ('missing', 'unrelated'):
            with self.subTest(case=case):
                ui = self.browser([self.lookup])
                if case == 'missing':
                    ui.take_alert.side_effect = RuntimeError('expected native alert did not appear')
                else:
                    ui.take_alert.return_value = 'unrelated confirmation'
                error = RuntimeError if case == 'missing' else webui.base.Failure
                with self.assertRaisesRegex(error, 'native (alert|prompt)'):
                    session_history.exercise_history_link_cancel(ui, 'current', '#session=other')
                self.assertEqual(ui.check.call_count, 1)
                self.assertEqual(ui.js.call_count, 1)

    def test_rejects_stale_wrong_or_mutating_link_receipts(self):
        bad_observations = (None, [], [self.lookup] * 2,
                            [['session.get', 'peer', 200, 'peer', False]],
                            [['session.get', 'other', 200, 'peer', False]],
                            [['session.get', 'other', 200, 'other', True]],
                            [self.lookup, ['session.state', 'other', 200, 'other', False]],
                            [self.lookup, ['session.prompt.set', 'current', 200, 'current', False]])
        for calls in bad_observations:
            with self.subTest(calls=calls), self.assertRaisesRegex(webui.base.Failure, 'look up the target'):
                session_history.exercise_history_link_cancel(self.browser(calls), 'current', '#session=other')

    def test_rejects_non_session_or_same_session_links_before_typing(self):
        for link in ('#settings', '#session=', '#session=current'):
            ui = self.browser([self.lookup])
            with self.subTest(link=link), self.assertRaisesRegex(webui.base.Failure, 'distinct session link'):
                session_history.exercise_history_link_cancel(ui, 'current', link)
            ui.type.assert_not_called()
            ui.take_alert.assert_not_called()


class BrowserDeleteConfirmationTests(unittest.TestCase):
    active = {'session_id': 'current', 'lifecycle': 'active', 'revision': 3}
    deleted = {**active, 'lifecycle': 'deleted', 'revision': 4}
    sent = {'method': 'session.delete', 'params': {'session_id': 'current', 'operation_id': 'delete-op'}}
    accepted = {**sent, 'http': 200, 'result': {'session_id': 'current', 'metadata': deleted, 'operation': {
        'session_id': 'current', 'operation_id': 'delete-op', 'action': {'type': 'delete'},
    }}}

    def exercise_fixture(self, *, cancel_writes: tuple[dict, ...] = (),
                         after_cancel: dict | None = None, late_writes: tuple[dict, ...] = (),
                         emit_confirmation: bool = True) -> tuple[Mock, Mock]:
        rpc = [self.accepted]  # Earlier observations must not enter either window.
        ui = Mock()

        def observe(_script, start, end, methods):
            return [entry for entry in rpc[start:end] if entry['method'] in methods]

        def click(selector):
            if selector == '#delete-cancel-btn':
                rpc.extend([{'method': 'session.state'}, *cancel_writes])
            if selector == '#delete-confirm-btn' and emit_confirmation:
                rpc.append(self.accepted)

        def click_with_cursor(selector):
            if selector == '#delete-confirm-btn':
                rpc.extend(late_writes)
            cursor = len(rpc)
            ui.click(selector)
            return cursor, None

        ui.js.side_effect, ui.click.side_effect = observe, click
        ui.click_with_rpc_cursor.side_effect = click_with_cursor
        read = Mock(side_effect=[self.active, self.active if after_cancel is None else after_cancel, self.deleted])
        return ui, read

    def test_cancel_is_read_only_then_confirm_is_one_new_scoped_delete(self) -> None:
        ui, read = self.exercise_fixture()
        with patch.object(webui.base, 'wait_for', side_effect=lambda _label, predicate: self.assertTrue(predicate())):
            session_lifecycle.exercise_delete_confirmation(ui, 'current', read)
        self.assertEqual(ui.click.call_args_list, [call('#delete-btn'), call('#delete-cancel-btn'),
                                                   call('#delete-btn'), call('#delete-confirm-btn')])
        self.assertEqual(ui.click_with_rpc_cursor.call_args_list, [call('#delete-btn'), call('#delete-confirm-btn')])
        self.assertEqual(read.call_count, 3)

    def test_delayed_write_between_reopening_and_confirmation_is_not_the_confirm_receipt(self) -> None:
        for late in (self.accepted, {'method': 'session.archive', 'params': {'session_id': 'peer'}}):
            ui, read = self.exercise_fixture(late_writes=(late,), emit_confirmation=False)
            with (self.subTest(late=late), self.assertRaisesRegex(webui.base.Failure, 'before the native delete'),
                  patch.object(webui.base, 'wait_for') as wait):
                session_lifecycle.exercise_delete_confirmation(ui, 'current', read)
            ui.click_with_rpc_cursor.assert_called_with('#delete-confirm-btn')
            wait.assert_not_called()
            self.assertEqual(read.call_count, 2)

    def test_cancel_rejects_any_lifecycle_write_or_changed_stored_metadata(self) -> None:
        for writes, after in (
            ((self.sent,), self.active),
            (({**self.sent, 'http': 200, 'error': {'code': -32000}},), self.active),
            (({'method': 'session.archive', 'params': {'session_id': 'peer'}},), self.active),
            (({'method': 'session.restore', 'params': {'session_id': 'peer'}},), self.active),
            (({**self.sent, 'params': {**self.sent['params'], 'session_id': 'peer'}},), self.active),
            ((), {**self.active, 'revision': 4}),
            ((), self.deleted),
        ):
            ui, read = self.exercise_fixture(cancel_writes=writes, after_cancel=after)
            with self.subTest(writes=writes, after=after), self.assertRaisesRegex(webui.base.Failure, 'delete cancellation'):
                session_lifecycle.exercise_delete_confirmation(ui, 'current', read)
            self.assertEqual(ui.click.call_args_list, [call('#delete-btn'), call('#delete-cancel-btn')])

    def test_confirm_rejects_pending_failed_extra_or_mismatched_receipt(self) -> None:
        delete = self.accepted
        result = delete['result']
        for calls in (
            [], [self.sent], [delete, self.sent], [delete, {'method': 'session.restore'}],
            [{**self.sent, 'http': 200, 'error': {'code': -32000}}],
            [{**delete, 'params': {**self.sent['params'], 'session_id': 'peer'}}],
            [{**delete, 'result': {**result, 'session_id': 'peer'}}],
            [{**delete, 'result': {**result, 'operation': {**result['operation'], 'operation_id': 'other'}}}],
            [{**delete, 'result': {**result, 'metadata': self.active}}],
        ):
            with self.subTest(calls=calls), self.assertRaisesRegex(webui.base.Failure, 'delete confirmation'):
                session_lifecycle.require_single_lifecycle_receipt(calls, 'current', action='delete')


class BrowserArchiveRestoreTests(unittest.TestCase):
    active = {'session_id': 'current', 'lifecycle': 'active', 'revision': 5}
    stopped = {'metadata': active, 'controls': {'user_stopped': True},
               'effective_controls': {'user_stopped': True}, 'active_run_id': None}
    accepted = {'method': 'session.restore', 'params': {'session_id': 'current', 'operation_id': 'restore-op'},
                'http': 200, 'result': {'session_id': 'current', 'metadata': active, 'requires_resume': True,
                                        'operation': {'session_id': 'current', 'operation_id': 'restore-op',
                                                      'action': {'type': 'restore'}}}}
    archived = {**active, 'lifecycle': 'archived'}
    archive = {'method': 'session.archive', 'params': {'session_id': 'current', 'operation_id': 'archive-op'},
               'http': 200, 'result': {'session_id': 'current', 'metadata': archived, 'requires_resume': True,
                                       'operation': {'session_id': 'current', 'operation_id': 'archive-op',
                                                     'action': {'type': 'archive'}}}}

    def fixture(self, previous: str, *, before_click: tuple[dict, ...] = (),
                receipts: tuple[dict, ...] | None = None, after: dict | None = None) -> tuple[Mock, Mock]:
        record = self.archive if previous == 'active' else self.accepted
        rpc = [record]
        ui = Mock(report={'checks': []})

        def observe(_script, *args):
            if not args:
                return len(rpc)
            start, end, methods = args
            return [entry for entry in rpc[start:end] if entry['method'] in methods]

        def click(_selector):
            rpc.extend(before_click)
            cursor = len(rpc)
            rpc.extend([record] if receipts is None else receipts)
            return cursor, None

        ui.js.side_effect = observe
        ui.click_with_rpc_cursor.side_effect = click
        read = Mock(side_effect=[{'metadata': {**self.active, 'lifecycle': previous, 'revision': 4}},
                                 {**self.stopped, 'metadata': record['result']['metadata']} if after is None else after])
        return ui, read

    def exercise(self, ui: Mock, read: Mock, previous: str) -> None:
        def wait_once(label, predicate):
            webui.base.require(predicate(), label)

        with patch.object(webui.base, 'wait_for', side_effect=wait_once):
            session_lifecycle.exercise_session_archive_or_restore(ui, 'current', read, previous_lifecycle=previous)

    def test_archived_and_deleted_restore_are_bound_to_the_native_click(self) -> None:
        for previous in ('archived', 'deleted'):
            with self.subTest(previous=previous):
                ui, read = self.fixture(previous)
                self.exercise(ui, read, previous)
                ui.click_with_rpc_cursor.assert_called_once_with('#restore-btn')
                self.assertEqual(read.call_count, 2)
                self.assertEqual(ui.report['checks'], ['native restore from ' + previous + ' matches stopped stored state'])

    def test_archive_records_the_new_click_revision_and_independent_stopped_state(self) -> None:
        ui, read = self.fixture('active')
        self.exercise(ui, read, 'active')
        ui.click_with_rpc_cursor.assert_called_once_with('#archive-btn')
        self.assertEqual(read.call_count, 2)
        self.assertEqual(ui.report, {'checks': ['native archive from active matches stopped stored state'],
                                     'session_archive': {'session_id': 'current', 'operation_id': 'archive-op',
                                                         'revision_before': 4, 'revision_after': 5, 'http': 200,
                                                         'lifecycle': 'archived', 'writes_before_click': 0,
                                                         'writes_from_click': 1, 'requires_resume': True,
                                                         'user_stopped': True, 'effective_user_stopped': True,
                                                         'active_run_id': None}})

    def test_archive_rejects_a_wrong_or_inactive_baseline_before_clicking(self) -> None:
        for metadata in ({**self.active, 'session_id': 'peer'}, self.archived, {**self.active, 'revision': True}):
            ui, _ = self.fixture('active')
            read = Mock(return_value={'metadata': metadata})
            with self.subTest(metadata=metadata), self.assertRaisesRegex(webui.base.Failure, 'scoped active baseline'):
                self.exercise(ui, read, 'active')
            ui.click_with_rpc_cursor.assert_not_called()
            self.assertEqual(ui.report, {'checks': []})

    def test_previous_or_before_click_receipts_are_not_the_current_transition(self) -> None:
        for previous, action, receipt in (('active', 'archive', self.archive), ('deleted', 'restore', self.accepted)):
            for early in ((), (receipt,), ({'method': 'session.delete'},)):
                ui, read = self.fixture(previous, before_click=early, receipts=(receipt,) if early else ())
                error = f'before native {action} click' if early else f'session {action} RPC reply'
                with self.subTest(action=action, early=early), self.assertRaisesRegex(webui.base.Failure, error):
                    self.exercise(ui, read, previous)
                self.assertEqual(ui.report, {'checks': []})

    def test_incomplete_duplicate_replayed_or_mismatched_transition_is_rejected(self) -> None:
        for previous, accepted in (('active', self.archive), ('archived', self.accepted)):
            result = accepted['result']
            sent = {'method': accepted['method']}
            for receipts in ((sent,), (accepted, sent), ({**sent, 'transportError': 'interrupted'},),
                             ({**accepted, 'result': {**result, 'requires_resume': False}},),
                             ({**accepted, 'result': {**result, 'already_recorded': True}},),
                             ({**accepted, 'result': {**result, 'metadata': {**result['metadata'], 'revision': 4}}},),
                             ({**accepted, 'result': {**result, 'operation': {**result['operation'], 'operation_id': 'other'}}},),
                             ({**accepted, 'params': {**accepted['params'], 'session_id': 'peer'}},)):
                ui, read = self.fixture(previous, receipts=receipts)
                with self.subTest(previous=previous, receipts=receipts), self.assertRaises(webui.base.Failure):
                    self.exercise(ui, read, previous)
                self.assertEqual(ui.report, {'checks': []})

    def test_stopped_control_and_persisted_metadata_are_checked_independently(self) -> None:
        for previous, lifecycle, metadata in (('active', 'archived', self.archived), ('archived', 'restored', self.active)):
            stopped = {**self.stopped, 'metadata': metadata}
            for after in ({**stopped, 'active_run_id': 'run'},
                          {**stopped, 'controls': {'user_stopped': False}},
                          {**stopped, 'effective_controls': {'user_stopped': False}},
                          {**stopped, 'metadata': {**metadata, 'revision': 6}}):
                ui, read = self.fixture(previous, after=after)
                with self.subTest(previous=previous, after=after), self.assertRaisesRegex(webui.base.Failure, lifecycle + ' state'):
                    self.exercise(ui, read, previous)
                self.assertEqual(ui.report, {'checks': []})


class BrowserSlashStopTests(unittest.TestCase):
    command = '  /stop\n'
    baseline = {
        'metadata': {'session_id': 'current', 'lifecycle': 'active'},
        'controls': {'user_stopped': False}, 'effective_controls': {'user_stopped': False},
        'inputs': [{'id': 'input', 'consumed_by': 'run', 'content': 'original'}],
        'runs': [{'id': 'run', 'status': 'completed'}], 'active_run_id': None,
    }
    stopped = {**baseline, 'controls': {'user_stopped': True}, 'effective_controls': {'user_stopped': True},
               'stop_mode': 'boundary', 'control_persistence_pending': False}
    receipt_state = {**stopped, 'inputs': [], 'window': {'pending_inputs': 0, 'omitted_inputs': 0}}
    receipt = {'id': 8, 'method': 'session.command', 'http': 200,
               'params': {'session_id': 'current', 'command': command},
               'result': {'command': '/stop', 'control_only': True, 'queued': False, 'state': receipt_state}}

    def fixture(self, *, early=(), calls=None, late=(), before=None, after=None, users_after=1) -> tuple[Mock, Mock]:
        rpc = [{**self.receipt, 'id': 7}]
        counts = iter((1, users_after))
        ui = Mock(report={'checks': []})

        def observe(script, *args):
            if args:
                start, end, methods = args
                return [entry for entry in rpc[start:end] if entry['method'] in methods]
            return next(counts) if '.msg-user' in script else len(rpc)

        def click(selector):
            if selector == '#stop-immediate-btn':
                rpc.extend(late)
                cursor = len(rpc)
                rpc.append({'method': 'session.stop'})
                return cursor, None
            self.assertEqual(selector, '#send-btn')
            rpc.extend(early)
            cursor = len(rpc)
            rpc.extend([self.receipt] if calls is None else calls)
            return cursor, None

        ui.js.side_effect = observe
        ui.click_with_rpc_cursor.side_effect = click
        return ui, Mock(side_effect=[self.baseline if before is None else before,
                                     self.stopped if after is None else after])

    def exercise(self, ui: Mock, read: Mock) -> None:
        def wait_once(label, predicate):
            webui.base.require(predicate(), label)

        with patch.object(webui.base, 'wait_for', side_effect=wait_once):
            session_controls.exercise_default_slash_stop(ui, 'current', read, ui.count)

    def test_native_click_binds_a_new_stop_receipt_to_the_independent_readback(self) -> None:
        ui, read = self.fixture()
        self.exercise(ui, read)
        ui.type.assert_called_once_with('#composer-input', self.command)
        self.assertEqual(ui.click_with_rpc_cursor.call_args_list, [call('#send-btn'), call('#stop-immediate-btn')])
        ui.count.assert_called_once_with(3, 'slash stop no model request')
        self.assertEqual(read.call_count, 2)
        self.assertEqual(ui.report['checks'], ['slash stop independent of ordinary input'])
        evidence = ui.report['slash_stop']
        self.assertEqual((evidence['rpc_id'], evidence['http'], evidence['session_id']), (8, 200, 'current'))
        self.assertEqual((evidence['writes_before_click'], evidence['writes_from_click']), (0, 1))
        self.assertIs(evidence['user_stopped_before'], False)
        self.assertIs(evidence['user_stopped_after'], True)
        self.assertEqual(evidence['receipt_pending_inputs'], 0)
        self.assertIs(evidence['window_closed_at_native_immediate_stop'], True)
        self.assertEqual((evidence['unchanged_input_count'], evidence['unchanged_run_count']), (1, 1))

    def test_rejects_a_late_control_before_the_next_native_click(self) -> None:
        ui, read = self.fixture(late=({'method': 'session.stop'},))
        with self.assertRaisesRegex(webui.base.Failure, 'before the native immediate stop click'):
            self.exercise(ui, read)
        self.assertEqual(read.call_count, 2)
        self.assertNotIn('slash_stop', ui.report)

    def test_old_early_and_additional_control_or_submit_observations_do_not_count(self) -> None:
        unresolved = {'method': 'session.command', 'params': self.receipt['params']}
        for label, early, calls in (
            ('stale only', (), ()), ('before click', (self.receipt,), ()),
            ('unresolved new command beside stale', (), (unresolved,)),
            ('duplicate pending', (), (self.receipt, unresolved)),
            ('submit pending', (), (self.receipt, {'method': 'session.submit'})),
            ('immediate stop pending', (), (self.receipt, {'method': 'session.stop'})),
            ('resume pending', (), (self.receipt, {'method': 'session.resume'})),
        ):
            ui, read = self.fixture(early=early, calls=calls)
            with self.subTest(label=label), self.assertRaises(webui.base.Failure):
                self.exercise(ui, read)
            self.assertNotIn('slash_stop', ui.report)

    def test_http_exact_command_and_current_session_are_required(self) -> None:
        result = self.receipt['result']
        for fields in ({'http': 409}, {'error': {'code': -32602}},
                       {'params': {'session_id': 'other', 'command': self.command}},
                       {'params': {'session_id': 'current', 'command': '/stop'}},
                       {'result': {**result, 'queued': True}},
                       {'result': {**result, 'state': {**self.receipt_state, 'stop_mode': 'immediate'}}}):
            ui, read = self.fixture(calls=({**self.receipt, **fields},))
            with self.subTest(fields=fields), self.assertRaises(webui.base.Failure):
                self.exercise(ui, read)
            self.assertNotIn('slash_stop', ui.report)

    def test_reply_queue_and_independent_input_and_run_history_are_checked_separately(self) -> None:
        changed_input = {**self.stopped, 'inputs': [{**self.stopped['inputs'][0], 'content': 'changed'}]}
        hidden_queue = {**self.receipt_state, 'window': {'pending_inputs': 1, 'omitted_inputs': 1}}
        changed_reply = {**self.receipt, 'result': {**self.receipt['result'], 'state': hidden_queue}}
        for kwargs in ({'calls': (changed_reply,)}, {'after': changed_input},
                       {'after': {**self.stopped, 'runs': []}}, {'users_after': 2},
                       {'after': {**self.stopped, 'control_persistence_pending': True}},
                       {'after': {**self.stopped, 'effective_controls': {'user_stopped': False}}},
                       {'after': {**self.stopped, 'active_run_id': 'other'}}):
            ui, read = self.fixture(**kwargs)
            with self.subTest(kwargs=kwargs), self.assertRaises(webui.base.Failure):
                self.exercise(ui, read)
            self.assertNotIn('slash_stop', ui.report)

    def test_an_already_stopped_baseline_cannot_prove_this_click(self) -> None:
        ui, read = self.fixture(before=self.stopped)
        with self.assertRaisesRegex(webui.base.Failure, 'before it is stopped'):
            self.exercise(ui, read)
        ui.click_with_rpc_cursor.assert_not_called()
        self.assertNotIn('slash_stop', ui.report)


class BrowserPluginRestartTests(unittest.TestCase):
    def test_only_one_confirmed_success_counts(self):
        check = catalog_settings.require_single_confirmed_restart
        sent = {'params': {'confirm': True}}
        accepted = {**sent, 'http': 200, 'result': {'accepted': True}}
        failed = {**sent, 'http': 200, 'error': {'message': 'restart rejected'}}
        check([accepted])
        for calls in ([], [accepted, accepted], [accepted, sent], [failed, accepted], [sent], [failed],
                      [{**accepted, 'http': 503}], [{**accepted, 'result': {'accepted': False}}],
                      [{**accepted, 'params': {'confirm': 1}}], [{**accepted, 'params': {'confirm': True, 'extra': 1}}]):
            with self.subTest(calls=calls), self.assertRaises(webui.base.Failure):
                check(calls)

    def test_missing_either_capability_keeps_endpoint_without_browser_action(self):
        for caps in (set(), {'plugin.status'}, {'plugin.restart'}):
            ui = SimpleNamespace(report={})
            with self.subTest(caps=caps):
                endpoint = catalog_settings.exercise_plugin_restart(ui, caps, 'old', None, None, None)
                self.assertEqual(endpoint, 'old')
                self.assertEqual(ui.report, {'plugin_restart': {'skipped': 'plugin.status/plugin.restart capability absent'}})


class ConversationLayoutCaptureTests(unittest.TestCase):
    def test_narrow_zoom_is_only_used_for_clamped_windows(self):
        for width, outer in ((420, 560), (438, 584)):
            for native in (True, False):
                with self.subTest(width=width, native=native):
                    ui = webui.Browser(Mock(), {})
                    with (patch.object(ui, 'js', return_value=width if native else 500),
                          patch.object(ui, 'set_page_zoom') as zoom):
                        changed = ui.set_narrow_viewport(width)
                    self.assertEqual(changed, not native)
                    self.assertEqual([call.kwargs for call in ui.driver.set_window_rect.call_args_list],
                                     [{'width': w, 'height': 900} for w in ([width] if native else [width, outer])])
                    if native:
                        zoom.assert_not_called()
                    else:
                        zoom.assert_called_once_with(4 / 3)

    def test_phone_zoom_accounts_for_the_minimum_outer_window(self):
        ui = webui.Browser(Mock(), {})
        with patch.object(ui, 'js', return_value=500), patch.object(ui, 'set_page_zoom') as zoom:
            self.assertTrue(ui.set_narrow_viewport(360))
        outer = ui.driver.set_window_rect.call_args.kwargs['width']
        self.assertEqual(max(500, outer) / zoom.call_args.args[0], 360)

    def test_measured_frame_follows_conversation_without_resizing_or_saving_wrong_png(self):
        ui = webui.Browser(Mock(), {'screenshots': []})
        # A 1x1 PNG is a valid image, but cannot substantiate a 420px layout.
        ui.driver.screenshot.return_value = ('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8'
                                             '/x8AAwMCAO+jWZkAAAAASUVORK5CYII=')
        with tempfile.TemporaryDirectory() as directory, patch.object(ui, 'js') as scroll:
            with self.assertRaisesRegex(webui.base.Failure, 'PNG dimensions differ'):
                ui.snapshot(Path(directory), 'narrow', 420, 900, expected_size=[420, 611])
            self.assertFalse((Path(directory) / 'narrow.png').exists())
        ui.driver.set_window_rect.assert_not_called()
        scroll.assert_called_once()
        self.assertIn('scrollTop=e.scrollHeight', scroll.call_args.args[0])
        self.assertIs(scroll.call_args.args[1], True)
        ui.driver.screenshot.assert_called_once_with(format='base64', full=False)
        self.assertEqual(ui.report['screenshots'], [])

    def test_failed_inspector_frame_restores_zoom_and_desktop(self):
        ui = Mock()
        ui.report = {}
        ui.set_narrow_viewport.return_value = True
        sizes = iter(([420, 613], [420, 611]))
        ui.js.side_effect = lambda script: next(sizes) if "matchMedia('(width: 420px)')" in script else None
        ui.snapshot.side_effect = [None, None, None, RuntimeError('inspector frame failed')]
        with self.assertRaisesRegex(RuntimeError, 'inspector frame failed'):
            conversation_layout.exercise_conversation_layout(ui, None)
        calls = ui.snapshot.call_args_list
        self.assertEqual([c.args[1] for c in calls], ['desktop', 'desktop-settings', 'narrow', 'narrow-settings'])
        self.assertEqual([c.kwargs['expected_size'] for c in calls], [None, None, [420, 613], [420, 611]])
        ui.set_page_zoom.assert_called_once_with(1)
        self.assertEqual([c.kwargs for c in ui.driver.set_window_rect.call_args_list],
                         [{'width': 1440, 'height': 1000}] * 2)  # Desktop entry and narrow cleanup.

    def test_editor_and_history_captures_reject_clamped_png_and_restore_desktop(self):
        for capture, args, width, desktop, narrow_name in (
            (capture_history_body, (), 438, 'history-body-desktop', 'history-body-narrow'),
            (session_model.capture_prompt_append, ('append body',), 420, 'desktop-prompt-append', 'narrow-prompt-append'),
        ):
            with self.subTest(width=width), tempfile.TemporaryDirectory() as directory:
                driver = Mock()
                driver.screenshot.return_value = CLAMPED_PNG
                ui = webui.Browser(driver, {'screenshots': []})
                with (patch.object(webui.base, 'ROOT', Path(directory)), patch.object(ui, 'js') as scroll,
                      patch.object(ui, 'navigate_panel'), patch.object(ui, 'check', return_value=[width, 611]),
                      patch.object(ui, 'set_narrow_viewport', return_value=True) as narrow,
                      patch.object(ui, 'set_page_zoom') as zoom):
                    with self.assertRaisesRegex(webui.base.Failure, 'PNG dimensions differ'):
                        capture(ui, Path(directory), *args)
                self.assertFalse((Path(directory) / (narrow_name + '.png')).exists())
                self.assertEqual(ui.report, {'screenshots': [desktop + '.png']})
                narrow.assert_called_once_with(width)
                zoom.assert_called_once_with(1)
                scroll.assert_called_once()  # Only the desktop snapshot may reset scrolling.
                self.assertEqual([c.kwargs['full'] for c in driver.screenshot.call_args_list], [True, False])
                self.assertEqual([c.kwargs for c in driver.set_window_rect.call_args_list],
                                 [{'width': 1440, 'height': 1000}] * 2)

    def test_failed_settings_png_is_not_recorded_and_restores_desktop(self):
        ui = Mock()
        ui.report = {}
        ui.js.return_value = [420, 611]
        ui.check.return_value = 'archive'
        ui.set_narrow_viewport.return_value = True
        ui.snapshot.side_effect = [None, None, None, webui.base.Failure('PNG dimensions differ')]
        with patch.object(settings_layout.time, 'sleep'), self.assertRaisesRegex(webui.base.Failure, 'PNG dimensions'):
            settings_layout.exercise_settings_layouts(ui, None, [], ['archive'])
        self.assertEqual(ui.report['settings_layout_frames'], {'narrow-dialog': {'viewport': [420, 611], 'tab': 'archive'}})
        ui.set_page_zoom.assert_called_once_with(1)
        self.assertEqual(ui.driver.set_window_rect.call_args.kwargs, {'width': 1440, 'height': 1000})


class SkillViewportTests(unittest.TestCase):
    def test_inspector_and_form_use_their_own_measured_frames(self) -> None:
        ui = Mock(report={'skills': {}})
        first, second = [438, 601], [438, 611]
        ui.check.side_effect = [first, second]
        with patch('browser_smoke_harness_settings.open_skill_settings', return_value=73) as reopen:
            self.assertEqual(harness_settings.capture_skill_settings_layout(ui, None), 73)
        reopen.assert_called_once_with(ui, cached=True)
        ui.set_narrow_viewport.assert_called_once_with(438)
        self.assertEqual([call.args[1] for call in ui.snapshot.call_args_list],
                         ['narrow-dialog-configuration', 'narrow-dialog-skills'])
        self.assertEqual([call.kwargs for call in ui.snapshot.call_args_list], [
            {'verify': False, 'preserve_scroll': True, 'expected_size': size} for size in (first, second)])
        source, form = [call.args[1] for call in ui.check.call_args_list]
        for value in ('#model-config-source', '#inspector', 'session.state.configuration'):
            self.assertIn(value, source)
        for value in ('#settings-skills-disabled', '.settings-body', 'extra.team:hidden'):
            self.assertIn(value, form)
        self.assertEqual(ui.report['skills']['narrow_viewports'], [first, second])
        self.assertTrue(ui.report['skills']['narrow_438'])
        ui.set_page_zoom.assert_called_once_with(1)
        ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)

    def test_second_png_failure_restores_desktop_without_certifying_pair(self) -> None:
        ui = Mock(report={'skills': {}})
        ui.check.side_effect = [[438, 601], [438, 611]]
        ui.snapshot.side_effect = [None, webui.base.Failure('PNG dimensions differ')]
        with patch('browser_smoke_harness_settings.open_skill_settings'), self.assertRaisesRegex(
                webui.base.Failure, 'PNG dimensions differ'):
            harness_settings.capture_skill_settings_layout(ui, None)
        self.assertNotIn('narrow_438', ui.report['skills'])
        ui.set_page_zoom.assert_called_once_with(1)
        ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)


class HarnessGridViewportTests(unittest.TestCase):
    def test_saved_fields_share_one_measured_frame_and_report(self) -> None:
        cases = [
            (harness_settings.capture_cumulative_budget, 'cumulative-budget', {'follow_bottom': False},
             {'#settings-cumulative-requests': '1000000', '#settings-cumulative-tokens': ''}),
            (harness_settings.capture_context_policy, 'context-policy', {'verify': False},
             {'#settings-policy-scenario': 'document', '#settings-policy-threshold': '8192'}),
        ]
        for capture, name, desktop_options, fields in cases:
            with self.subTest(name=name):
                ui = Mock()
                ui.check.return_value = [438, 579]  # Measured, not the requested outer height.
                report = capture(ui, None)
                ui.check.assert_called_once()
                for pair in fields.items():
                    self.assertIn(json.dumps(pair), ui.check.call_args.args[1])
                ui.set_narrow_viewport.assert_called_once_with(438)
                desktop, narrow = ui.snapshot.call_args_list
                self.assertEqual(desktop.args, (None, 'desktop-' + name, 1440, 1000))
                self.assertEqual(desktop.kwargs, desktop_options)
                self.assertEqual(narrow.args, (None, 'narrow-' + name, 438, 900))
                self.assertTrue(narrow.kwargs['preserve_scroll'])
                self.assertEqual(narrow.kwargs['expected_size'], report['narrow_viewport'])
                self.assertEqual(report['narrow_viewport'], [438, 579])
                if name == 'cumulative-budget':
                    self.assertEqual(report['narrow_inner_width'], 438)
                ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)

    def test_clipped_scenario_does_not_capture_a_narrow_frame(self) -> None:
        ui = Mock()
        ui.check.side_effect = webui.base.Failure('scenario controls fit narrow settings panel')
        with self.assertRaisesRegex(webui.base.Failure, 'scenario controls'):
            harness_settings.capture_context_policy(ui, None)
        ui.snapshot.assert_called_once_with(None, 'desktop-context-policy', 1440, 1000, verify=False)
        ui.set_page_zoom.assert_called_once_with(1)
        ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)


class TeamViewportTests(unittest.TestCase):
    def setUp(self) -> None:
        self.ui = Mock()
        self.ui.set_narrow_viewport.return_value = True
        self.failure = RuntimeError('narrow Team step failed')

    def fail_in_narrow_view(self, *_args: object) -> None:
        self.ui.set_narrow_viewport.assert_called_once_with(438)
        self.ui.set_page_zoom.assert_not_called()
        self.ui.driver.set_window_rect.assert_not_called()
        raise self.failure

    def assert_desktop_restored(self) -> None:
        self.ui.set_page_zoom.assert_called_once_with(1)
        self.ui.driver.set_window_rect.assert_called_once_with(width=1440, height=1000)

    def test_queue_read_failure_restores_desktop(self) -> None:
        api = Mock()
        api.rpc.return_value = [{'status': 'blocked'}]
        with self.assertRaises(RuntimeError) as raised:
            exercise_narrow_team_queue(self.ui, None, {}, api, {}, self.fail_in_narrow_view)
        self.assertIs(raised.exception, self.failure)
        self.assert_desktop_restored()

    def test_activity_layout_failure_restores_desktop(self) -> None:
        self.ui.check.side_effect = self.fail_in_narrow_view
        task = {'id': 'blocked', 'assignment_mode': 'manual'}
        with self.assertRaises(RuntimeError) as raised:
            exercise_narrow_team_activity(self.ui, None, Mock(), {}, Mock(), 0, task, task, [], {})
        self.assertIs(raised.exception, self.failure)
        self.assert_desktop_restored()


class KbWorkspaceViewportTests(unittest.TestCase):
    @patch.object(kb_workspace.time, 'sleep')
    def test_review_hands_narrow_window_to_evidence(self, _sleep: Mock) -> None:
        for zoomed in (False, True):
            with self.subTest(zoomed=zoomed):
                ui = Mock()
                ui.set_narrow_viewport.return_value = zoomed
                for exercise, args, window in (
                    (kb_workspace.exercise_kb_workspace_review_layout, (), (438, 900)),
                    (kb_workspace.exercise_kb_workspace_empty_evidence_layout, (True,), (1440, 1000)),
                ):
                    exercise(ui, None, *args)
                    ui.set_narrow_viewport.assert_called_once_with(438)
                    self.assertEqual(ui.set_page_zoom.call_args_list, [call(1)] if zoomed else [])
                    ui.driver.set_window_rect.assert_called_once_with(width=window[0], height=window[1])
                    ui.reset_mock()

    @patch.object(kb_workspace.time, 'sleep')
    def test_failures_propagate_after_requesting_the_exit_window(self, _sleep: Mock) -> None:
        for exercise, args, window in (
            (kb_workspace.exercise_kb_workspace_review_layout, (), (438, 900)),
            (kb_workspace.exercise_kb_workspace_empty_evidence_layout, (True,), (1440, 1000)),
        ):
            for stage in ('set_narrow_viewport', 'check', 'set_page_zoom'):
                with self.subTest(exercise=exercise.__name__, stage=stage):
                    ui = Mock()
                    ui.set_narrow_viewport.return_value = True
                    failure = RuntimeError(stage)
                    getattr(ui, stage).side_effect = failure
                    with self.assertRaises(RuntimeError) as raised:
                        exercise(ui, None, *args)
                    self.assertIs(raised.exception, failure)
                    ui.set_narrow_viewport.assert_called_once_with(438)
                    self.assertEqual(ui.mock_calls[-2:], [
                        call.set_page_zoom(1), call.driver.set_window_rect(width=window[0], height=window[1]),
                    ])


class DeepSettingsContextTests(unittest.TestCase):
    def assert_debug_row(
        self, row: dict[str, object], label: str, windows: int | None,
        dismissed: bool, dialog: bool | None,
    ) -> None:
        self.assertEqual(row, {
            'label': label,
            'window_count': windows,
            'alert_dismissed': dismissed,
            'dialog_open': dialog,
        })
        # Dict equality alone accepts True == 1 and False == 0.
        self.assertIs(type(row['window_count']), type(windows))
        self.assertIs(row['alert_dismissed'], dismissed)
        self.assertIs(row['dialog_open'], dialog)

    def test_appends_only_structural_context_and_dismisses_native_alert_once(self) -> None:
        alert = SimpleNamespace(text='canary-alert-text', dismiss=Mock())
        driver = SimpleNamespace(
            window_handles=['canary-handle-one', 'canary-handle-two'],
            current_window_handle='canary-handle-one',
            current_url='https://example.invalid/canary-driver-url',
            switch_to_alert=Mock(side_effect=[alert, RuntimeError('canary-no-alert')]),
        )
        dialog_open = iter((True, False))

        def js(script: str) -> bool | str:
            if 'location.href' in script:
                return 'https://example.invalid/canary-js-url'
            return next(dialog_open)

        ui = SimpleNamespace(driver=driver, js=js, report={'stage': 'canary-report-stage'})
        harness_settings.record_deep_settings_context(ui, 'before restore native confirm')
        harness_settings.record_deep_settings_context(ui, 'restore native confirm failed')

        rows = ui.report['deep_debug']
        self.assertEqual(len(rows), 2)
        self.assert_debug_row(rows[0], 'before restore native confirm', 2, True, True)
        self.assert_debug_row(rows[1], 'restore native confirm failed', 2, False, False)
        alert.dismiss.assert_called_once_with()
        self.assertNotIn('canary-', json.dumps(rows))

    def test_missing_failed_and_non_boolean_probes_record_no_raw_details(self) -> None:
        driver = Mock()
        type(driver).window_handles = property(Mock(side_effect=RuntimeError('canary-window-error')))
        driver.switch_to_alert.side_effect = RuntimeError('canary-native-alert-error')
        for result in (None, 'canary-unexpected-dialog', 1, RuntimeError('canary-dialog-error')):
            with self.subTest(result=result):
                js = Mock(side_effect=[result])
                ui = SimpleNamespace(driver=driver, js=js, report={'stage': 'canary-report-stage'})
                label = 'before restore native confirm'
                harness_settings.record_deep_settings_context(ui, label)

                rows = ui.report['deep_debug']
                self.assertEqual(len(rows), 1)
                self.assert_debug_row(rows[0], label, None, False, None)
                self.assertNotIn('canary-', json.dumps(rows))


class DeepHarnessRevisionTests(unittest.TestCase):
    def test_only_a_failed_revision_wait_records_the_revision_diagnostic(self):
        for step in ('open_workspace_settings', 'ensure_tab', 'check'):
            with self.subTest(step=step), patch.object(harness_settings, 'record_deep_settings_context') as record:
                ui = Mock()
                getattr(ui, step).side_effect = RuntimeError('fixture interruption')
                with self.assertRaisesRegex(RuntimeError, 'fixture interruption'):
                    harness_settings.exercise_deep_harness_conflict(ui, 'fixture', ui.ensure_tab)
                if step == 'check':
                    record.assert_called_once_with(ui, 'A harness revision wait failed')
                else:
                    record.assert_not_called()


class SecondSettingsTabTests(unittest.TestCase):
    def setUp(self) -> None:
        self.endpoint = 'https://example.invalid/canary-url'
        self.primary = 'canary-primary'
        self.peer = 'canary-peer'
        self.old = 'canary-old'
        self.driver = Mock(current_window_handle=self.primary, window_handles=[self.old, self.primary])
        self.driver.switch_to_window.side_effect = self.switch_window
        self.driver.execute_script.side_effect = self.open_window
        self.driver.close.side_effect = self.close_window
        self.ui = Mock(driver=self.driver)
        self.ui.js.side_effect = [False, True]
        self.opened = [self.peer]
        waiter = patch.object(harness_settings.base, 'wait_for', side_effect=self.wait_for)
        self.addCleanup(waiter.stop)
        waiter.start()

    def switch_window(self, handle: str) -> None:
        self.assertIn(handle, self.driver.window_handles)
        self.driver.current_window_handle = handle

    def open_window(self, script: str, *, script_args: list[str]) -> None:
        self.assertEqual(script, "window.open(arguments[0], '_blank');")
        self.assertEqual(script_args, [self.endpoint])
        self.assertEqual(self.driver.current_window_handle, self.primary)

    def close_window(self) -> None:
        self.assertEqual(self.driver.current_window_handle, self.peer)
        self.driver.window_handles.remove(self.peer)

    def wait_for(self, label: str, predicate: Callable[[], str | bool | None]) -> str | bool | None:
        if label == 'second settings tab created':
            self.assertIsNone(predicate())
            self.driver.window_handles[:0] = self.opened
        else:
            self.assertEqual(label, 'second settings tab authenticated')
            self.assertEqual(self.driver.current_window_handle, self.peer)
            self.assertFalse(predicate())
        return predicate()

    def assert_restored(self) -> None:
        self.assertEqual(self.driver.current_window_handle, self.primary)
        self.assertEqual(self.driver.window_handles, [self.old, self.primary])
        self.driver.close.assert_called_once_with()
        self.driver.navigate.assert_not_called()

    def test_waits_for_new_authenticated_tab_and_closes_only_it(self) -> None:
        with harness_settings.second_settings_tab(self.ui, self.endpoint):
            self.assertEqual(self.driver.current_window_handle, self.peer)
            self.assertEqual(self.ui.js.call_count, 2)
            for selector in ('#app-view', '#settings-btn'):
                self.assertIn(selector, self.ui.js.call_args.args[0])
            self.driver.switch_to_window(self.old)
        self.assert_restored()

    def test_authentication_error_closes_peer_before_returning_primary(self) -> None:
        failure = webui.base.Failure('second settings tab authenticated: deadline')
        self.ui.js.side_effect = [False, failure]
        with self.assertRaises(webui.base.Failure) as raised:
            with harness_settings.second_settings_tab(self.ui, self.endpoint):
                self.fail('unauthenticated peer reached the body')
        self.assertIs(raised.exception, failure)
        self.assert_restored()

    def test_body_error_closes_peer_before_returning_primary(self) -> None:
        failure = RuntimeError('settings step failed')
        with self.assertRaises(RuntimeError) as raised:
            with harness_settings.second_settings_tab(self.ui, self.endpoint):
                raise failure
        self.assertIs(raised.exception, failure)
        self.assert_restored()

    def test_ambiguous_windows_are_neither_selected_nor_closed(self) -> None:
        self.opened.append('canary-unrelated')
        with self.assertRaisesRegex(webui.base.Failure, 'ambiguous new windows') as raised:
            with harness_settings.second_settings_tab(self.ui, self.endpoint):
                self.fail('ambiguous peer reached the body')
        self.assertNotIn('canary-', str(raised.exception))
        self.driver.switch_to_window.assert_called_once_with(self.primary)
        self.driver.close.assert_not_called()
        self.ui.js.assert_not_called()

    def test_close_error_still_restores_primary_without_leaking_driver_details(self) -> None:
        self.driver.close.side_effect = RuntimeError(self.peer + self.endpoint)
        with self.assertRaisesRegex(webui.base.Failure, 'cleanup failed') as raised:
            with harness_settings.second_settings_tab(self.ui, self.endpoint):
                pass
        self.assertNotIn('canary-', str(raised.exception))
        self.assertIsNone(raised.exception.__context__)
        self.assertEqual(self.driver.current_window_handle, self.primary)


class ProviderDefaultReceiptTests(unittest.TestCase):
    target = ['legacy', 'default']

    def row(self, method, revision=None, **fields):
        return {'method': method, 'expected': None, 'sent': None, 'default': None, 'revision': revision,
                'error': None, **fields}

    def check(self, rows, action):
        return catalog_settings._default_write_revision(rows, 'old', self.target, action=action)

    def test_domain_rejection_does_not_advance_revision_or_read_back(self):
        rejected = self.row('save', expected='old', sent=self.target, error=[-32020, 'chat_vision_configuration'])
        self.assertEqual(self.check([rejected], 'reject'), 'old')
        for changes in ({'error': [-32020, 'settings_revision_mismatch']}, {'error': [-32602, 'chat_vision_configuration']},
                        {'expected': 'stale'}, {'sent': ['other', 'model']}, {'revision': 'published'}):
            with self.subTest(changes=changes), self.assertRaises(webui.base.Failure):
                self.check([dict(rejected, **changes)], 'reject')
        with self.assertRaises(webui.base.Failure):
            self.check([rejected, self.row('get', 'old')], 'reject')

    def test_fresh_read_is_bound_to_its_write_revision_and_default(self):
        for action in ('save', 'reset'):
            write = self.row(action, 'new', expected='old', sent=self.target if action == 'save' else None, default=self.target)
            read = self.row('get', 'new', default=self.target)
            self.assertEqual(self.check([write, read], action), 'new')
            for rows in ([read, write], [write], [write, read, read], [dict(write, expected='stale'), read],
                         [dict(write, revision='old'), dict(read, revision='old')], [dict(write, revision=None), read],
                         [write, dict(read, revision='different')], [write, dict(read, default=['other', 'model'])],
                         [dict(write, default=None), read], [write, dict(read, error=[-32020, 'conflict'])]):
                with self.subTest(action=action, rows=rows), self.assertRaises(webui.base.Failure):
                    self.check(rows, action)


class DeepMobileViewportTests(unittest.TestCase):
    def test_reload_uses_site_zoom_only_when_clamped_and_restores_on_error(self):
        for native in (True, False):
            with self.subTest(native=native):
                ui = webui.Browser(Mock(), {})
                with (patch.object(ui, 'js', return_value=420 if native else 500),
                      patch.object(ui, 'set_site_zoom') as site, patch.object(ui, 'set_page_zoom') as page,
                      self.assertRaisesRegex(RuntimeError, 'reload interrupted'),
                      narrow_viewport(ui, 420, reloadable=True)):
                    raise RuntimeError('reload interrupted')
                self.assertEqual(site.call_args_list, [] if native else [call(1.25), call(1)])
                page.assert_not_called()
                sizes = [(420, 900)] + ([] if native else [(525, 900)]) + [(1440, 1000)]
                self.assertEqual(ui.driver.set_window_rect.call_args_list, [call(width=w, height=h) for w, h in sizes])

    def test_landscape_failure_does_not_return_receipt_and_restores_desktop(self):
        ui = Mock()
        ui.set_narrow_viewport.return_value = True
        def js(script, *args):
            if '[outerHeight,innerHeight]' in script:
                return [900, 814]
            if 'innerWidth>1000' in script:
                return [1440, 914]
            return True
        ui.js.side_effect = js
        ui.check.side_effect = [[420, 651], [420, 651], [420, 611], webui.base.Failure('landscape mismatch')]
        observe, tab = Mock(), Mock()
        with self.assertRaisesRegex(webui.base.Failure, 'landscape mismatch'):
            deep_settings.exercise_deep_mobile_layout(ui, 'http://fixture/#session=s', 's', tab, observe)
        ui.driver.refresh.assert_called_once_with()
        observe.assert_called_once_with(ui)
        tab.assert_called_once_with('system')
        ui.set_site_zoom.assert_called_once_with(1)
        ui.set_page_zoom.assert_called_once_with(1)
        self.assertEqual(ui.driver.set_window_rect.call_args_list,
                         [call(width=w, height=h) for w, h in [(1440, 1000), (844, 900), (844, 476), (1440, 1000)]])


class DesktopSessionRefreshTests(unittest.TestCase):
    url, sid = 'http://fixture.invalid/#session=sample', 'sample'

    def test_same_document_cannot_install_observer(self):
        ui, observe = Mock(), Mock()
        ui.js.side_effect = [True, 1000, False]  # Selected, original time origin, no new document.

        def bounded_wait(label, predicate):
            webui.base.require(predicate(), label)

        with (patch.object(session_controls.base, 'wait_for', side_effect=bounded_wait),
              self.assertRaisesRegex(webui.base.Failure, 'new session document')):
            session_controls.reload_selected_session(ui, self.url, self.sid, observe)
        ui.driver.refresh.assert_called_once_with()
        observe.assert_not_called()
        ui.check.assert_not_called()

    def test_new_document_must_restore_the_original_session(self):
        ui, observe = Mock(), Mock()
        ui.js.side_effect = [True, 1000, True, False]  # Original session, old origin, new document, wrong session.
        with (patch.object(session_controls.base, 'wait_for',
                           side_effect=lambda label, predicate: webui.base.require(predicate(), label)),
              self.assertRaisesRegex(webui.base.Failure, 'reload restored selected session')):
            session_controls.reload_selected_session(ui, self.url, self.sid, observe)
        ui.driver.refresh.assert_called_once_with()
        observe.assert_called_once_with(ui)

    def test_receipt_uses_the_accepted_controls_sample(self):
        ui, observe = Mock(), Mock()
        controls = dict(composer=False, stop=True, resume=True, archive=False, restore=True, delete=False)
        before, accepted = json.dumps(controls), json.dumps(controls)
        ui.js.side_effect = ['Agenda', before]  # No separate, possibly stale after-read.
        ui.check.return_value = accepted
        with patch.object(session_controls, 'reload_selected_session') as reload:
            receipt = session_controls.exercise_deep_session_refresh(ui, self.url, self.sid, observe)
        reload.assert_called_once_with(ui, self.url, self.sid, observe, title='Agenda')
        self.assertEqual(receipt, {'session_id': self.sid, 'readonly_before': before, 'readonly_after': accepted})
        self.assertIs(receipt['readonly_after'], accepted)

    def test_failed_controls_check_cannot_return_a_receipt(self):
        ui = Mock()
        ui.js.side_effect = ['Agenda', '{}']
        ui.check.side_effect = webui.base.Failure('control mismatch')
        with (patch.object(session_controls, 'reload_selected_session'),
              self.assertRaisesRegex(webui.base.Failure, 'control mismatch')):
            session_controls.exercise_deep_session_refresh(ui, self.url, self.sid, Mock())


class DeepVerdictTests(unittest.TestCase):
    def _exercise(self, deep: dict | str, *, requested: bool = True, late_failure: bool = False) -> dict:
        report = {'passed': False, 'stage': 'preflight'}

        def finish(*args: object) -> None:
            report.update(deep=deep, stage='later stage')
            if late_failure:
                raise RuntimeError('later failure')

        with (
            tempfile.TemporaryDirectory() as directory,
            patch.dict(os.environ, {'PA_SMOKE_DEEP': '1'} if requested else {}, clear=True),
            patch.object(webui, 'exercise_ui', side_effect=finish) as exercise_ui,
            patch.object(webui.Browser, 'js', return_value={}),
            patch.object(webui.Browser, 'snapshot') as snapshot,
        ):
            root = Path(directory)
            args = (Mock(), 'http://fixture.invalid', '', root, root, None, root, None, root, report)
            if late_failure:
                with patch('sys.stderr'), self.assertRaisesRegex(RuntimeError, 'later failure'):
                    webui.exercise(*args)
                self.assertIn('later failure', report['traceback'])
            else:
                webui.exercise(*args)
                snapshot.assert_not_called()
                self.assertNotIn('traceback', report)
                self.assertNotIn('dom', report)
            exercise_ui.assert_called_once()
        self.assertEqual(report['deep'], deep)
        return report

    def test_blocked_uses_deep_stage_and_constant_error_without_diagnostics(self) -> None:
        errors = []
        for stage in ('mobile layout', 'approval countdown'):
            report = self._exercise({'status': 'blocked', 'stage': stage})
            self.assertFalse(report['passed'])
            self.assertEqual(report['stage'], stage)
            self.assertIsInstance(report['error'], str)
            self.assertTrue(report['error'].strip())
            errors.append(report['error'])
        self.assertEqual(errors[0], errors[1])

    def test_success_branch_skip_and_disabled_keep_later_verdict(self) -> None:
        for requested, deep in ((True, {'native_confirm_restored': True}),
                                (True, {'provider_conflict': 'skipped: backend revision absent'}),
                                (False, 'skipped (PA_SMOKE_DEEP not set)')):
            with self.subTest(deep=deep):
                report = self._exercise(deep, requested=requested)
                self.assertNotIn('error', report)
                self.assertEqual(report['stage'], 'later stage')

    def test_later_exception_keeps_its_own_stage_and_diagnostics(self) -> None:
        report = self._exercise({'status': 'blocked', 'stage': 'mobile layout'}, late_failure=True)
        self.assertEqual(report['stage'], 'later stage')
        self.assertNotIn('error', report)


class BrowserFirstSendTests(unittest.TestCase):
    prompt = webui.base.FIRST_INPUT
    scope = {'session_id': 'fixture-session'}
    before = {'session': {'id': scope['session_id']}, 'metadata': {'lifecycle': 'active'},
              'inputs': [], 'runs': [], 'active_run_id': None}
    item = {'id': 'input-first', **scope, 'operation_id': 'first-operation', 'content': prompt, 'consumed_by': None}
    receipt = {'id': 12, 'method': 'session.submit', 'http': 200,
               'params': {**scope, 'operation_id': item['operation_id'], 'text': prompt},
               'result': {**scope, 'input': item, 'queued': True}}
    completed_run = {'id': 'run-first', **scope, 'status': 'completed', 'finished_at': 'finished', 'requests': 3}
    snapshot = {'type': 'request.snapshot', **scope, 'event_id': 'snapshot-first',
                'payload': {'run_id': completed_run['id'], 'purpose': 'main', 'input_ids': [item['id']]}}
    subsequent = {**snapshot['payload'], 'input_ids': []}
    journal = {'has_more': False, 'events': [snapshot,
               {**snapshot, 'event_id': 'snapshot-second', 'payload': subsequent},
               {**snapshot, 'event_id': 'snapshot-third', 'payload': subsequent}]}
    stored = {**item, 'consumed_by': snapshot['event_id']}
    after = {**before, 'inputs': [stored], 'runs': [completed_run], 'pending_approval_id': None,
             'approval_state': {'evaluations': [{'source': 'policy', 'category': 'workspace_builtin_policy',
                                                 'outcome': 'allowed'}]}}

    def scenario(self, *, early=(), sent=None, during_state=(), during_events=(), after_readback=(),
                 before=None, after=None, journal=None) -> tuple[Mock, Mock]:
        observed = [{**self.receipt, 'id': 11}]
        ui = Mock(report={'checks': []})

        def js(_script, *args):
            if not args:
                return len(observed)
            start, end = args
            return [c for c in observed[start:end] if c['method'] in ('session.submit', 'session.command')]

        def click(_selector):
            observed.extend(early)
            cursor = len(observed)
            observed.extend((self.receipt,) if sent is None else sent)
            return cursor, None

        def read_completed():
            observed.extend(during_state)
            return self.after if after is None else after

        def read_events():
            observed.extend(during_events)
            return self.journal if journal is None else journal

        def check(label, _condition):
            if label == 'two durable tool results and no user approval':
                observed.extend(after_readback)

        api = Mock()
        responses = iter((lambda: self.before if before is None else before,
                          lambda: {'permission_mode': 'workspace-write'},
                          read_completed, read_events))
        api.rpc.side_effect = lambda *args: next(responses)()
        ui.js.side_effect = js
        ui.click_with_rpc_cursor.side_effect = click
        ui.check.side_effect = check
        return ui, api

    def exercise(self, ui: Mock, api: Mock) -> None:
        def wait_once(label, condition):
            webui.base.require(condition(), label)

        with tempfile.TemporaryDirectory() as temp, patch.object(webui.base, 'wait_for', side_effect=wait_once):
            workspace = Path(temp)
            (workspace / 'doc.txt').write_text('after', encoding='utf-8')
            session_controls.exercise_default_first_send(ui, api, self.scope['session_id'], workspace, ui.count)

    def test_current_click_joins_the_raw_receipt_to_the_single_stored_input_and_run(self) -> None:
        ui, api = self.scenario()
        self.exercise(ui, api)
        ui.type.assert_called_once_with('#composer-input', self.prompt)
        ui.click_with_rpc_cursor.assert_called_once_with('#send-btn')
        ui.count.assert_called_once_with(3, 'default primary-root write did not request AI approval')
        self.assertEqual(api.rpc.call_args_list, [call('session.state', self.scope),
                         call('session.configuration', self.scope), call('session.state', self.scope),
                         call('session.events', {**self.scope, 'window': True, 'limit': 100})])
        proof = ui.report['first_send']
        self.assertEqual((proof['http'], proof['rpc_id'], proof['writes_before_click'], proof['writes_through_readback']),
                         (200, 12, 0, 1))
        self.assertEqual((proof['operation_id'], proof['input_id'], proof['completed_run_id']),
                         (self.item['operation_id'], self.item['id'], self.completed_run['id']))
        self.assertEqual(proof['consumed_snapshot_id'], self.snapshot['event_id'])
        self.assertEqual(proof['input_sha256'], hashlib.sha256(self.prompt.encode('utf-8')).hexdigest())

    def test_window_excludes_a_pending_write_after_authenticated_readback(self) -> None:
        pending = {'method': 'session.submit', 'params': self.receipt['params']}
        ui, api = self.scenario(after_readback=(pending,))
        self.exercise(ui, api)
        self.assertEqual(ui.report['first_send']['writes_through_readback'], 1)

    def test_stale_early_extra_and_unfinished_calls_cannot_prove_the_first_send(self) -> None:
        pending = {'method': 'session.submit', 'params': self.receipt['params']}
        for variant in ({'sent': ()}, {'early': (pending,)}, {'sent': (pending,)},
                        {'sent': (self.receipt, pending)}, {'during_state': (pending,)},
                        {'during_events': (pending,)},
                        {'sent': (self.receipt, {'method': 'session.command'})}):
            ui, api = self.scenario(**variant)
            with self.subTest(variant=variant), self.assertRaises(webui.base.Failure):
                self.exercise(ui, api)
            self.assertNotIn('first_send', ui.report)

    def test_receipt_http_scope_operation_and_wire_whitespace_are_checked(self) -> None:
        params, reply = self.receipt['params'], self.receipt['result']
        for changes in ({'http': 409}, {'error': {'code': -32602}}, {'transportError': 'lost'},
                        {'params': {**params, 'session_id': 'other'}},
                        {'params': {**params, 'text': self.prompt.strip()}},
                        {'result': {**reply, 'queued': False}},
                        {'result': {**reply, 'input': {**self.item, 'operation_id': 'other'}}}):
            ui, api = self.scenario(sent=({**self.receipt, **changes},))
            with self.subTest(changes=changes), self.assertRaises(webui.base.Failure):
                self.exercise(ui, api)
            self.assertNotIn('first_send', ui.report)

    def test_readback_rejects_a_different_input_or_run_even_with_a_good_receipt(self) -> None:
        for change in ({'inputs': [{**self.stored, 'content': self.prompt.strip()}]},
                       {'inputs': [{**self.stored, 'id': 'other'}]},
                       {'inputs': [{**self.stored, 'operation_id': 'other'}]},
                       {'inputs': [{**self.stored, 'consumed_by': 'other'}]},
                       {'inputs': [self.stored, {**self.stored, 'id': 'other'}]},
                       {'runs': [{**self.completed_run, 'status': 'failed'}]},
                       {'runs': [{**self.completed_run, 'session_id': 'other'}]},
                       {'runs': [{**self.completed_run, 'requests': 2}]}, {'active_run_id': self.completed_run['id']},
                       {'inputs': [self.item], 'runs': [{**self.completed_run, 'id': None}]}):
            ui, api = self.scenario(after={**self.after, **change})
            with self.subTest(change=change), self.assertRaises(webui.base.Failure):
                self.exercise(ui, api)
            self.assertNotIn('first_send', ui.report)

    def test_journal_must_show_the_matching_consuming_snapshot_and_not_be_truncated(self) -> None:
        snapshot, second, third = self.journal['events']
        payload = snapshot['payload']
        changes = ({'event_id': self.completed_run['id']}, {'session_id': 'other'},
                   {'payload': {**payload, 'run_id': 'other'}}, {'payload': {**payload, 'purpose': 'summary'}},
                   {'payload': {**payload, 'input_ids': ['other']}})
        variants = [{**self.journal, 'events': [{**snapshot, **change}, second, third]} for change in changes]
        variants.extend(({**self.journal, 'has_more': True},
                         {**self.journal, 'events': [snapshot, {**second, 'payload': payload}, third]}))
        for journal in variants:
            ui, api = self.scenario(journal=journal)
            with self.subTest(journal=journal), self.assertRaisesRegex(webui.base.Failure, 'request snapshot'):
                self.exercise(ui, api)
            self.assertNotIn('first_send', ui.report)

    def test_preexisting_history_does_not_count_as_the_first_send(self) -> None:
        ui, api = self.scenario(before=self.after)
        with self.assertRaisesRegex(webui.base.Failure, 'no input or run'):
            self.exercise(ui, api)
        ui.click_with_rpc_cursor.assert_not_called()
        self.assertNotIn('first_send', ui.report)


class BrowserSessionLifecycleHandoffTests(unittest.TestCase):
    def test_archive_delete_and_restore_keep_same_session_and_order(self) -> None:
        steps = Mock()
        ui = steps.ui
        sid = 'first-session'
        read_state, read_metadata = Mock(), Mock()
        with (patch.object(session_lifecycle, 'exercise_session_archive_or_restore', steps.archive_or_restore),
              patch.object(session_lifecycle, 'exercise_delete_confirmation', steps.delete_confirmation)):
            session_lifecycle.exercise_default_session_lifecycle(
                ui, sid, read_state, read_metadata, reselect=steps.reselect, stopped=steps.stopped, count=steps.count)

        self.assertEqual(steps.mock_calls, [
            call.ui.panel('#management-panel'),
            call.archive_or_restore(ui, sid, read_state, previous_lifecycle='active'),
            call.ui.check('lifecycle archived', ANY),
            call.ui.check('archived read-only', ANY),
            call.ui.close_inspector(),
            call.ui.select('#session-lifecycle-filter', 'archived'),
            call.reselect(sid),
            call.ui.panel('#management-panel'),
            call.ui.check('lifecycle archived', ANY),
            call.archive_or_restore(ui, sid, read_state, previous_lifecycle='archived'),
            call.ui.check('lifecycle active', ANY),
            call.stopped('archive restore does not resume'),
            call.delete_confirmation(ui, sid, read_metadata),
            call.archive_or_restore(ui, sid, read_state, previous_lifecycle='deleted'),
            call.ui.check('lifecycle active', ANY),
            call.stopped('delete restore does not resume'),
            call.count(3, 'lifecycle operations no model request'),
        ])


if __name__ == "__main__":
    unittest.main()
