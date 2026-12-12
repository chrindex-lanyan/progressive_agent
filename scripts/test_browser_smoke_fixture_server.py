"""Offline regressions for loopback smoke fixture startup and teardown."""

import ast
import contextlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import inspect
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

try:
    import marionette_driver  # noqa: F401
except ModuleNotFoundError as exc:
    raise unittest.SkipTest(f"browser smoke dependency unavailable: {exc}")

import browser_smoke as base
import browser_smoke_default_journey as journey
import browser_smoke_workbench as workbench
from browser_smoke_model_discovery import DiscoveryFixture


class LoopbackHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


class FixtureServerTests(unittest.TestCase):
    def test_start_failure_only_closes_bound_listener(self):
        with ThreadingHTTPServer(('127.0.0.1', 0), LoopbackHandler) as listener:
            fixture = base.FixtureServer(listener)
            with patch.object(base.threading.Thread, 'start', side_effect=RuntimeError('worker unavailable')):
                with self.assertRaisesRegex(RuntimeError, 'worker unavailable'):
                    fixture.start(poll_interval=0.05)
            with patch.object(listener, 'shutdown') as shutdown:
                self.assertEqual(fixture.close(join_timeout=2), [])
            shutdown.assert_not_called()
            self.assertEqual(listener.socket.fileno(), -1)

    def test_worker_delayed_past_interrupted_start_does_not_poll(self):
        server = Mock()
        fixture = base.FixtureServer(server)
        thread = Mock()
        thread.start.side_effect = base.Failure('interrupted by signal')
        thread.is_alive.side_effect = [True, False]
        with patch.object(base.threading, 'Thread', return_value=thread) as constructor:
            with self.assertRaisesRegex(base.Failure, 'interrupted by signal'):
                fixture.start()
        thread.join.side_effect = lambda *, timeout: constructor.call_args.kwargs['target']()

        self.assertEqual(fixture.close(join_timeout=2), [])
        server.shutdown.assert_not_called()
        server.server_close.assert_called_once_with()
        server.handle_request.assert_not_called()
        thread.join.assert_called_once_with(timeout=2)

    def test_running_fixture_serves_loopback_and_closes_listener(self):
        with ThreadingHTTPServer(('127.0.0.1', 0), LoopbackHandler) as listener:
            fixture = base.FixtureServer(listener)
            fixture.start(poll_interval=0.05)
            try:
                with contextlib.closing(HTTPConnection('127.0.0.1', listener.server_port, timeout=2)) as client:
                    client.request('GET', '/')
                    with client.getresponse() as response:
                        self.assertEqual(response.status, 204)
                        self.assertEqual(response.read(), b'')
            finally:
                self.assertEqual(fixture.close(join_timeout=2), [])
            self.assertEqual(listener.timeout, 0.05)
            self.assertEqual(listener.socket.fileno(), -1)

    def test_discovery_fixture_preserves_management_get_and_rejected_inference(self):
        server = DiscoveryFixture()
        fixture = base.FixtureServer(server)
        try:
            fixture.start(poll_interval=0.05)
            with contextlib.closing(HTTPConnection('127.0.0.1', server.server_port, timeout=2)) as client:
                client.request('GET', '/empty/models', headers={'Authorization': 'Bearer fake-discovery-regression'})
                with client.getresponse() as response:
                    self.assertEqual(response.status, 200)
                    self.assertEqual(json.load(response), {'object': 'list', 'data': []})
                client.request('POST', '/v1/chat/completions')
                with client.getresponse() as response:
                    self.assertEqual(response.status, 405)
                    self.assertEqual(response.read(), b'')
        finally:
            self.assertEqual(fixture.close(join_timeout=2), [])
        with server.lock:
            self.assertEqual(server.requests, [('/empty/models', 'Bearer fake-discovery-regression')])
            self.assertEqual(server.media_calls, 1)
        self.assertEqual(server.socket.fileno(), -1)

    def test_stalled_poll_cannot_keep_close_waiting(self):
        entered, resume, returned = (base.threading.Event() for _ in range(3))
        server = Mock()

        def poll():
            entered.set()
            resume.wait(3)
            returned.set()

        server.handle_request.side_effect = poll
        fixture = base.FixtureServer(server)
        fixture.start()
        try:
            self.assertTrue(entered.wait(2))
            self.assertEqual(fixture.close(join_timeout=0), ['mock-thread-join'])
            self.assertFalse(returned.is_set())
            server.server_close.assert_called_once_with()
            server.shutdown.assert_not_called()
        finally:
            resume.set()
        self.assertTrue(returned.wait(2))

    def test_cleanup_reports_join_and_socket_close_errors_independently(self):
        server = Mock()
        server.server_close.side_effect = OSError('socket close failed')
        thread = Mock()
        thread.is_alive.return_value = True
        thread.join.side_effect = RuntimeError('join failed')
        fixture = base.FixtureServer(server)
        with patch.object(base.threading, 'Thread', return_value=thread):
            fixture.start()

        self.assertEqual(fixture.close(join_timeout=3), ['mock-thread-join', 'mock-server-close'])
        self.assertEqual(server.timeout, 0.5)
        server.server_close.assert_called_once_with()
        thread.join.assert_called_once_with(timeout=3)


    def test_discovery_deadline_during_join_still_closes_listener(self):
        server = Mock()
        thread = Mock()
        thread.is_alive.return_value = True
        thread.join.side_effect = base.Failure('total deadline')
        fixture = base.FixtureServer(server)
        with patch.object(base.threading, 'Thread', return_value=thread):
            fixture.start()

        with self.assertRaisesRegex(base.Failure, 'total deadline'):
            fixture.close(join_timeout=2)
        server.server_close.assert_called_once_with()


@unittest.skipUnless(sys.platform == "linux", "launchers use Linux process ownership and POSIX alarm cleanup")
class FixtureLauncherFailureTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.executable = self.root / 'not-run'
        self.executable.touch(mode=0o700)
        self.enterContext(patch.dict(base.os.environ, {}, clear=True))
        self.enterContext(patch.object(base.signal, 'signal', return_value=base.signal.SIG_DFL))
        self.enterContext(patch.object(base.signal, 'setitimer'))
        self.process = self.enterContext(patch.object(base, 'OwnedProcess'))

    def test_default_reports_worker_start_and_cleanup_errors_before_any_child(self):
        server = Mock(count=0, attempts=0, rejected=0, errors=0, probes=0, probe_rejected=0)
        server.server_close.side_effect = OSError('socket close failed')
        argv = ['browser_smoke_webui.py', '--core', str(self.executable), '--firefox', str(self.executable),
                '--ingress', str(self.executable)]
        module = SimpleNamespace(Marionette=Mock())
        with (patch.object(base, 'ROOT', self.root), patch.object(base, 'exercise', Mock()),
              patch.object(base, 'Fixture', return_value=server), patch.object(sys, 'argv', argv),
              patch.dict(sys.modules, {'marionette_driver.marionette': module}),
              patch.object(base.threading.Thread, 'start', side_effect=RuntimeError('worker unavailable')),
              contextlib.redirect_stdout(io.StringIO())):
            self.assertEqual(base.main(), 1)

        temp = self.root / 'tmp'
        report = json.loads((temp / 'ui-smoke/report.json').read_text(encoding='utf-8'))
        self.assertEqual((report['passed'], report['error'], report['stage']), (False, 'RuntimeError', 'preflight'))
        self.assertEqual(report['fixture']['model_requests'], 0)
        self.assertEqual(report['cleanup_errors'], ['mock-server-close'])
        self.assertEqual(list(temp.glob('browser-smoke-*')), [])
        server.server_close.assert_called_once_with()
        server.shutdown.assert_not_called()
        self.process.assert_not_called()
        module.Marionette.assert_not_called()

    def test_default_does_not_read_or_close_a_foreign_browser(self):
        driver = Mock()
        driver.start_session.return_value = {'moz:processID': -1}

        def launch(argv, cwd, env, *, owned):
            if '--legacy-single-workspace' in argv:
                (Path(cwd) / 'workspace/.state').mkdir(mode=0o700)
            return Mock(pid=42)

        self.process.side_effect = launch
        argv = ['browser_smoke_webui.py', '--core', str(self.executable), '--firefox', str(self.executable),
                '--ingress', str(self.executable)]
        with (patch.object(base, 'ROOT', self.root), patch.object(base, 'exercise', Mock()),
              patch.object(base, 'wait_for', return_value='http://127.0.0.1:12345'), patch.object(sys, 'argv', argv),
              patch.dict(sys.modules, {'marionette_driver.marionette': SimpleNamespace(Marionette=Mock(return_value=driver))}),
              contextlib.redirect_stdout(io.StringIO())):
            self.assertEqual(base.main(), 1)
        driver.execute_script.assert_not_called()
        driver.delete_session.assert_called_once_with(send_request=False)

    def test_workbench_closes_model_after_process_stop_fails(self) -> None:
        server = Mock(server_port=12345)
        child = Mock()
        child.stop.side_effect = OSError('stop failed')

        def launch(*args, owned, **kwargs):
            owned.append(child)
            return child
        self.process.side_effect = launch
        argv = ['browser_smoke_workbench.py', '--core', str(self.executable), '--headless-only']
        with (patch.object(sys, 'argv', argv),
              patch('pwd.getpwuid', return_value=SimpleNamespace(pw_dir=str(self.root))),
              patch.object(workbench, 'ThreadingHTTPServer', return_value=server),
              patch.object(base, 'wait_for', side_effect=base.Failure('readiness failed')),
              self.assertRaisesRegex(base.Failure, 'workbench owned process cleanup failed')):
            workbench.main()
        child.stop.assert_called_once()
        server.server_close.assert_called_once()
        self.assertTrue(server.release.is_set())

    def test_workbench_config_failure_remains_primary_on_model_cleanup(self):
        for close_failed in (False, True):
            with self.subTest(close_failed=close_failed):
                self.check_workbench_config_failure(close_failed)

    def check_workbench_config_failure(self, close_failed):
        server = Mock(server_port=12345)
        if close_failed:
            server.server_close.side_effect = OSError('socket close failed')
        thread = Mock()
        thread.is_alive.side_effect = [True, False]
        argv = ['browser_smoke_workbench.py', '--core', str(self.executable), '--headless-only']
        stderr = io.StringIO()
        with (patch('pwd.getpwuid', return_value=SimpleNamespace(pw_dir=str(self.root))),
              patch.object(sys, 'argv', argv), patch.object(workbench, 'ThreadingHTTPServer', return_value=server),
              patch.object(base.threading, 'Thread', return_value=thread),
              patch.object(workbench, 'put_core_config', side_effect=OSError('fixture config failed')),
              contextlib.redirect_stderr(stderr), self.assertRaisesRegex(OSError, 'fixture config failed')):
            workbench.main()

        self.assertTrue(server.release.is_set())
        server.shutdown.assert_not_called()
        server.server_close.assert_called_once_with()
        thread.join.assert_called_once_with(timeout=3)
        self.assertEqual(stderr.getvalue(), 'workbench model fixture cleanup failed: mock-server-close\n' if close_failed else '')
        self.process.assert_not_called()


class DiscoveryFailureTests(unittest.TestCase):
    def test_discovery_worker_failure_stays_primary_and_cleanup_is_reported(self):
        for cleanup_interrupted in (False, True):
            with self.subTest(cleanup_interrupted=cleanup_interrupted):
                self.check_discovery_failure(cleanup_interrupted)

    def check_discovery_failure(self, cleanup_interrupted):
        tree = ast.parse(inspect.getsource(journey.exercise_default_journey))
        stage = next(node for node in ast.walk(tree) if isinstance(node, ast.If)
                     and isinstance(node.test, ast.Call) and isinstance(node.test.func, ast.Name)
                     and node.test.func.id == 'enter_model_discovery')
        program = compile(ast.Module(body=[stage], type_ignores=[]), journey.__file__, 'exec')
        server, thread, exercise = Mock(), Mock(), Mock()
        thread.start.side_effect = RuntimeError('worker unavailable')
        thread.is_alive.return_value = cleanup_interrupted
        if cleanup_interrupted:
            thread.join.side_effect = base.Failure('total deadline')
            expected = 'model-discovery:mock-cleanup-interrupted'
        else:
            server.server_close.side_effect = OSError('socket close failed')
            expected = 'model-discovery:mock-server-close'
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        namespace = dict(base=base, sys=sys, ui=Mock(), caps_now={'model.discovery'}, report={},
                         enter_model_discovery=Mock(return_value=True), DiscoveryFixture=Mock(return_value=server),
                         exercise_model_discovery=exercise, workspace=root, output=root, fixture=Mock())
        with (patch.object(base.threading, 'Thread', return_value=thread),
              self.assertRaisesRegex(RuntimeError, 'worker unavailable')):
            exec(program, namespace)
        self.assertEqual(namespace['report']['cleanup_errors'], [expected])
        server.server_close.assert_called_once_with()
        server.shutdown.assert_not_called()
        exercise.assert_not_called()
