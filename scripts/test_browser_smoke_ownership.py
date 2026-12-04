"""Offline regressions for the Firefox launcher ownership and cleanup boundary."""

import ast
import inspect
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call, patch

import browser_smoke as base
import browser_smoke_workbench as workbench
from browser_smoke import Failure, MarionetteSession, stop_owned_processes


class MarionetteSessionTests(unittest.TestCase):
    def setUp(self):
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.profile = Path(tmp) / 'profile'
        self.profile.mkdir()
        self.client = Mock(spec=['start_session', 'delete_session'])
        self.session = MarionetteSession(self.client)
        self.pid = 52
        self.timer = self.enterContext(patch.object(base.signal, 'setitimer'))

    def test_matching_pid_and_canonical_profile_allow_server_delete(self):
        alias = self.profile.with_name('profile-alias')
        alias.symlink_to(self.profile, target_is_directory=True)
        self.client.start_session.return_value = {'moz:processID': self.pid, 'moz:profile': str(alias)}

        self.assertIs(self.session.start(pid=self.pid, profile=self.profile, timeout=15), self.client)
        self.session.close()

        self.assertEqual(self.client.mock_calls, [call.start_session(timeout=15), call.delete_session(send_request=True)])
        self.assertEqual(self.timer.mock_calls, [call(base.signal.ITIMER_REAL, 3), call(base.signal.ITIMER_REAL, 0)])

    def test_unverified_pid_or_profile_only_releases_local_connection(self):
        valid = {'moz:processID': self.pid, 'moz:profile': str(self.profile)}
        for caps in (
            {**valid, 'moz:processID': self.pid + 1}, {'moz:profile': valid['moz:profile']},
            {**valid, 'moz:profile': str(self.profile.with_name('elsewhere'))},
            {'moz:processID': self.pid}, {**valid, 'moz:profile': ''}, {**valid, 'moz:profile': 12},
        ):
            with self.subTest(caps=caps):
                self.client.start_session.return_value = caps
                with self.assertRaisesRegex(Failure, 'Marionette (PID|profile)'):
                    self.session.start(pid=self.pid, profile=self.profile)
                self.session.close()
                self.assertEqual(self.client.mock_calls, [call.start_session(), call.delete_session(send_request=False)])
                self.timer.assert_not_called()
                self.client.reset_mock()

    def test_start_failure_does_not_grant_remote_cleanup(self):
        self.client.start_session.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            self.session.start(pid=self.pid, profile=self.profile)
        self.session.close()
        self.client.delete_session.assert_called_once_with(send_request=False)


class OwnedProcessStartupTests(unittest.TestCase):
    def setUp(self):
        self.directory = self.enterContext(tempfile.TemporaryDirectory())
        self.owned = []
        self.spawned = []
        popen = base.subprocess.Popen

        def spawn(*args, **kwargs):
            child = popen(*args, **kwargs)
            self.spawned.append(child)
            self.addCleanup(self.reap_test_child, child)
            return child

        self.enterContext(patch.object(base.subprocess, 'Popen', side_effect=spawn))

    @staticmethod
    def reap_test_child(child):
        # Fallback if an assertion fails, only for a child spawned by this test.
        if child.poll() is None:
            child.kill()
            child.wait(timeout=3)
        child.stdout.close()

    def launch(self, program):
        return base.OwnedProcess([sys.executable, '-I', '-c', program], self.directory, {}, owned=self.owned)

    def test_reader_setup_failure_leaves_exact_child_owned_and_reapable(self):
        for step in ('constructor', 'start'):
            with self.subTest(step=step):
                self.owned.clear()
                failure = RuntimeError('fixture reader unavailable')
                if step == 'constructor':
                    reject = patch.object(base.threading, 'Thread', side_effect=failure)
                else:
                    reject = patch.object(base.threading.Thread, 'start', side_effect=failure)
                with reject, self.assertRaises(RuntimeError) as raised:
                    self.launch('import signal; signal.pause()')
                self.assertIs(raised.exception, failure)
                self.assertEqual(len(self.owned), 1)
                child = self.spawned[-1]
                self.assertIs(self.owned[0].process, child)
                self.assertEqual(base.os.getpgid(child.pid), child.pid)
                self.assertEqual(stop_owned_processes(self.owned), [])
                self.assertIsNotNone(child.returncode)
                self.assertTrue(child.stdout.closed)
                with self.assertRaises(ChildProcessError):
                    base.os.waitid(base.os.P_PID, child.pid, base.os.WEXITED | base.os.WNOHANG | base.os.WNOWAIT)

    def test_successful_reader_still_drains_both_readiness_markers(self):
        child = self.launch('print("endpoint=http://127.0.0.1:12345"); print("Marionette Listening on port 23456")')
        self.assertEqual(self.owned, [child])
        child.reader.join(timeout=2)
        self.assertEqual(child.endpoint, 'http://127.0.0.1:12345')
        self.assertEqual(child.listening_port, 23456)
        self.assertEqual(stop_owned_processes(self.owned), [])
        self.assertTrue(child.process.stdout.closed)


class OwnedProcessCleanupTests(unittest.TestCase):
    def test_reader_scheduled_after_interrupted_start_does_not_read_closed_pipe(self):
        child, worker = Mock(pid=42, returncode=0), Mock()
        worker.start.side_effect = Failure('interrupted by signal')
        worker.is_alive.return_value = False
        owned = []
        with (patch.object(base.subprocess, 'Popen', return_value=child),
              patch.object(base.threading, 'Thread', return_value=worker) as constructor,
              patch.object(base.OwnedProcess, 'read_output') as read_output):
            with self.assertRaisesRegex(Failure, 'interrupted by signal'):
                base.OwnedProcess(['not launched'], Path(), {}, owned=owned)
            self.assertEqual(len(owned), 1)
            self.assertEqual(stop_owned_processes(owned), [])
            child.stdout.close.assert_called_once_with()
            worker.join.assert_not_called()
            constructor.call_args.kwargs['target']()
            read_output.assert_not_called()
    def test_stop_runs_in_reverse_even_after_multiple_errors(self):
        processes = Mock()
        processes.firefox.stop.side_effect = OSError('fixture browser close failure')
        processes.ingress.stop.side_effect = TimeoutError
        errors = stop_owned_processes([processes.core, processes.ingress, processes.firefox])
        self.assertEqual(processes.mock_calls, [call.firefox.stop(), call.ingress.stop(), call.core.stop()])
        self.assertEqual(errors, ['owned-process-cleanup', 'owned-process-cleanup'])

    def test_clean_stops_are_not_reported_as_errors(self):
        process = Mock()
        self.assertEqual(stop_owned_processes([process]), [])
        process.stop.assert_called_once_with()


class LauncherCleanupWiringTests(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.events = Mock()
        self.events.client.start_session.return_value = {'moz:processID': 99, 'moz:profile': str(self.directory)}
        self.events.handlers.return_value = base.signal.SIG_DFL
        self.enterContext(patch.object(base.signal, 'signal', self.events.handlers))
        self.enterContext(patch.object(base.signal, 'setitimer', self.events.timer))
        self.marionette = Mock(return_value=self.events.client)

    def run_browser_phase(self, main, **fixtures):
        # Run the actual attach statements and exception/finally blocks with
        # stubs in place of the preceding Core, model and Firefox launches.
        source = ast.parse(inspect.getsource(main))
        for block in ast.walk(source):
            if isinstance(block, ast.Try):
                for start, statement in enumerate(block.body):
                    if any(isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                           and node.func.id == 'Marionette' for node in ast.walk(statement)):
                        selected = ast.Try(body=block.body[start:start + 2], handlers=block.handlers,
                                           orelse=[], finalbody=block.finalbody)
                        program = ast.fix_missing_locations(ast.Module(body=[selected], type_ignores=[]))
                        browser = SimpleNamespace(pid=42, stop=self.events.firefox.stop)
                        namespace = dict(main.__globals__, Marionette=self.marionette, browser=browser,
                                         browser_session=None, driver=None, profile=self.directory, port=6137,
                                         processes=[self.events.core, browser], **fixtures)
                        exec(compile(program, inspect.getsourcefile(main), 'exec'), namespace)
                        return
        self.fail('launcher lost the protected Marionette attach block')

    def test_default_mismatch_does_not_read_page_or_send_delete(self):
        report = {'passed': False, 'stage': 'Firefox readiness'}
        self.run_browser_phase(base.main, report=report, output=self.directory, fixture=None, fixture_server=None,
                               temp_handle=None, old_handlers={}, print=Mock())
        self.marionette.assert_called_once_with(host='127.0.0.1', port=6137, socket_timeout=10, startup_timeout=15)
        self.assertEqual(self.events.client.mock_calls, [call.start_session(timeout=15), call.delete_session(send_request=False)])
        self.assertFalse(report['passed'])
        self.assertEqual(report['error'], 'Marionette PID does not match owned Firefox')
        self.assertNotIn('diagnostic', report)
        self.events.core.stop.assert_called_once_with()

    def test_workbench_mismatch_and_failed_stop_still_close_model(self):
        self.events.firefox.stop.side_effect = OSError('fixture browser stop failure')
        model_server = base.FixtureServer(self.events.model)
        self.events.thread.is_alive.side_effect = [True, False]
        with patch.object(base.threading, 'Thread', return_value=self.events.thread):
            model_server.start()
        self.events.reset_mock()
        with self.assertRaisesRegex(Failure, 'workbench owned process cleanup failed') as error:
            self.run_browser_phase(workbench.main, api=self.events.api, release=self.events.model.release,
                                   model_server=model_server)
        self.assertIsInstance(error.exception.__context__, Failure)
        self.marionette.assert_called_once_with(host='127.0.0.1', port=6137, socket_timeout=12, startup_timeout=15)
        self.assertEqual(self.events.mock_calls, [
            call.client.start_session(), call.timer(base.signal.ITIMER_REAL, 0),
            call.handlers(base.signal.SIGINT, base.signal.SIG_IGN), call.handlers(base.signal.SIGTERM, base.signal.SIG_IGN),
            call.model.release.set(), call.api.post('/api/logout', {}), call.client.delete_session(send_request=False),
            call.firefox.stop(), call.core.stop(), call.thread.is_alive(), call.thread.join(timeout=3),
            call.thread.is_alive(), call.model.server_close(),
            call.handlers(base.signal.SIGINT, base.signal.SIG_DFL), call.handlers(base.signal.SIGTERM, base.signal.SIG_DFL),
        ])
