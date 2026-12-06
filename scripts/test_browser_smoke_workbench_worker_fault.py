"""Check the fault scenario's evidence gates with no processes or sockets."""
from dataclasses import replace
import json
import os
from pathlib import Path
import signal
import unittest
from unittest.mock import Mock, call, patch

from browser_smoke import Failure
import browser_smoke_workbench_worker_fault as fault


@unittest.skipUnless(hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal"), "requires Linux pidfds")
class WorkerPidfdTests(unittest.TestCase):
    target = fault.ProcessIdentity(101, 100, 11, (1000,) * 4, Path('/fixture-core'), (2, 9),
                                   Path('/fixture'), ('/fixture-core', '--workbench-worker'))

    def test_only_the_validated_pidfd_receives_the_single_fault(self):
        pins = fault.WorkerPins()
        with (patch.object(fault.os, 'pidfd_open', return_value=12) as open_fd,
              patch.object(fault.os, 'close') as close_fd,
              patch.object(fault, 'pidfd_ready', side_effect=[False, False, True, True]) as ready,
              patch.object(fault, 'read_identity', return_value=self.target),
              patch.object(fault.signal, 'pidfd_send_signal') as send):
            pins.track(self.target, lambda: [self.target])
            pins.fault(self.target, lambda: [self.target])
            pins.close()
        open_fd.assert_called_once_with(self.target.pid, 0)
        send.assert_called_once_with(12, signal.SIGKILL)
        self.assertEqual(ready.call_args_list, [call(12), call(12), call(12, 5), call(12, 1)])
        close_fd.assert_called_once_with(12)
        self.assertEqual(pins.pins, {})

    def test_unproven_or_exited_worker_never_receives_a_signal(self):
        reused = replace(self.target, start=12)
        for label, candidates, identity, exited in (
            ('no match', [], self.target, False),
            ('ambiguous match', [self.target, replace(self.target, pid=102)], self.target, False),
            ('PID reuse', [self.target], reused, False),
            ('already gone', [self.target], self.target, True),
        ):
            with (self.subTest(label=label),
                  patch.object(fault.os, 'pidfd_open', return_value=12),
                  patch.object(fault.os, 'close') as close_fd,
                  patch.object(fault, 'pidfd_ready', side_effect=[False, exited]),
                  patch.object(fault, 'read_identity', side_effect=[self.target, identity]),
                  patch.object(fault.signal, 'pidfd_send_signal') as send):
                pins = fault.WorkerPins()
                pins.track(self.target, lambda: [self.target])
                with self.assertRaises(Failure):
                    pins.fault(self.target, lambda: candidates)
                send.assert_not_called()
                close_fd.assert_not_called()  # Retained for the owned teardown.

    def test_identity_change_during_pin_closes_the_fd_without_tracking_it(self):
        pins = fault.WorkerPins()
        with (patch.object(fault.os, 'pidfd_open', return_value=12),
              patch.object(fault.os, 'close') as close_fd,
              patch.object(fault, 'pidfd_ready', return_value=False),
              patch.object(fault, 'read_identity', return_value=replace(self.target, start=12))):
            with self.assertRaises(Failure):
                pins.track(self.target, lambda: [self.target])
        close_fd.assert_called_once_with(12)
        self.assertEqual(pins.pins, {})

    def test_pidfd_failure_has_no_numeric_pid_fallback(self):
        pins = fault.WorkerPins()
        with (patch.object(fault.os, 'pidfd_open', side_effect=ProcessLookupError),
              patch.object(fault.os, 'kill') as kill,
              patch.object(fault.signal, 'pidfd_send_signal') as send):
            with self.assertRaises(ProcessLookupError):
                pins.track(self.target, lambda: [self.target])
        kill.assert_not_called()
        send.assert_not_called()
        self.assertEqual(pins.pins, {})


class BrowserTraceTests(unittest.TestCase):
    sid = 'b-session'

    def trace(self, **override):
        trace = fault.BrowserTrace.__new__(fault.BrowserTrace)
        trace.ui = Mock()
        trace.ui.js.return_value = {'state': 1, 'life': ['open'], 'frames': [], **override}
        return trace

    def frame(self, *, outer=None, event=None, method='session.event'):
        return json.dumps({'jsonrpc': '2.0', 'method': method, 'params': {
            'session_id': outer or self.sid,
            'event': {'session_id': event or self.sid, 'type': 'run.finished', 'event_id': 'finished', 'seq': '8',
                      'payload': {'status': 'completed', 'run_id': 'b-run'}},
        }})

    def test_only_the_original_open_socket_and_local_events_are_evidence(self):
        frame = self.frame()
        self.assertEqual(self.trace(frames=[frame]).frames(self.sid), [frame])
        for override in (
            {'state': 3},
            {'life': ['open', 'close', 'open']},
            {'life': ['open', 'error']},
            {'frames': [self.frame(outer='a-session')]},
            {'frames': [self.frame(event='a-session')]},
            {'frames': [self.frame(method='events.lagged')]},
        ):
            with self.subTest(override=override), self.assertRaises(Failure):
                self.trace(**override).frames(self.sid)
