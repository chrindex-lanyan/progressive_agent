"""Tests for binding the default /compact check to this click and journal."""

import unittest
from collections.abc import Iterator
from threading import Lock
from types import SimpleNamespace
from typing import Any
from unittest.mock import ANY, Mock, call, patch

import browser_smoke_usage as usage


class DefaultCompactQueueTests(unittest.TestCase):
    session_id = 'second-session'

    def setUp(self) -> None:
        self.scope = {'session_id': self.session_id}
        self.journal = {**self.scope, 'window': True, 'limit': 100}
        self.state = {
            'session': {'id': self.session_id}, 'active_run_id': None, 'metadata': {'lifecycle': 'active'},
            'inputs': [{'id': 'input', 'consumed_by': 'request'}], 'runs': [{'id': 'run', 'status': 'completed'}],
            'controls': {'user_stopped': False}, 'effective_controls': {'user_stopped': False},
            'stop_mode': None, 'stop_after_step_id': None, 'control_persistence_pending': False,
        }
        self.event = {'event_id': 'previous', **self.scope, 'type': 'run.finished'}
        self.audit = {'event_id': 'new', **self.scope, 'type': 'audit.note',
                      'payload': {'action': 'manual_compact_requested'}}
        self.receipt = {
            'id': 9, 'method': 'session.command', 'http': 200, 'params': {**self.scope, 'command': '/compact'},
            'result': {'command': '/compact', 'control_only': True, 'queued': True,
                       'pending': True, 'already_queued': False},
        }

    def exercise(self, *, early: tuple[dict[str, Any], ...] = (), calls: list[dict[str, Any]] | None = None,
                 event_page: dict[str, Any] | None = None, state: dict[str, Any] | None = None,
                 fixture_change: str | None = None, late_write: bool = False, error: str | None = None) -> Mock:
        flow = Mock()
        ui, api = flow.ui, flow.api
        ui.report = {'checks': []}
        ui.click_with_rpc_cursor.return_value = (13, None)
        writes = [self.receipt] if calls is None else calls.copy()
        ui.js.side_effect = [11, True, (list(early), writes)]
        fixture = SimpleNamespace(lock=Lock(), attempts=5, count=5, probes=1, probe_rejected=0)
        before = {'events': [self.event], 'has_more': False}
        after = {'events': [self.event, self.audit], 'has_more': False} if event_page is None else event_page

        def readbacks() -> Iterator[dict[str, Any]]:
            yield self.state
            yield before
            yield self.state if state is None else state
            if fixture_change is not None:
                setattr(fixture, fixture_change, getattr(fixture, fixture_change) + 1)
            if late_write:
                writes.append({'method': 'session.submit', 'params': self.scope})
            yield after

        api.rpc.side_effect = readbacks()
        with patch.object(usage.base, 'wait_for', side_effect=lambda _label, ready: self.assertTrue(ready())):
            if error is None:
                usage._exercise_typed_compact(ui, api, self.session_id, fixture)
            else:
                with self.assertRaisesRegex(usage.base.Failure, error):
                    usage._exercise_typed_compact(ui, api, self.session_id, fixture)
                self.assertEqual(ui.report['checks'], [])
                self.assertNotIn('compact', ui.report)
        return flow

    def test_native_click_closes_after_scoped_readbacks_and_records_only_the_new_audit(self) -> None:
        flow = self.exercise()
        self.assertEqual(flow.mock_calls, [
            call.ui.js('return window.smokeObservations.rpc.length;'),
            call.api.rpc('session.state', self.scope), call.api.rpc('session.events', self.journal),
            call.ui.type('#composer-input', '/compact'), call.ui.click_with_rpc_cursor('#send-btn'),
            call.ui.js(ANY, self.session_id),
            call.api.rpc('session.state', self.scope), call.api.rpc('session.events', self.journal),
            call.ui.js(ANY, 11, 13),
        ])
        self.assertEqual(len(flow.ui.report['checks']), 1)
        compact = flow.ui.report['compact']
        self.assertEqual((compact['session_id'], compact['rpc_id'], compact['audit_event_id']),
                         (self.session_id, self.receipt['id'], self.audit['event_id']))
        self.assertEqual((compact['writes_before_click'], compact['writes_through_readback']), (0, 1))
        self.assertEqual((compact['journal_events_before'], compact['journal_events_after']), (1, 2))
        self.assertEqual((compact['unchanged_input_count'], compact['unchanged_run_count']), (1, 1))
        self.assertIs(compact['control_state_unchanged'], True)

    def test_stale_early_or_extra_writes_and_bad_receipts_do_not_pass(self) -> None:
        for calls in ([], [self.receipt, self.receipt],
                      [self.receipt, {'method': 'session.submit', 'params': self.scope}]):
            with self.subTest(calls=calls):
                self.exercise(calls=calls, error='exactly one command')
        self.exercise(early=(self.receipt,), error='before the native')
        self.exercise(late_write=True, error='exactly one command')
        for receipt in (
            dict(self.receipt, params={'session_id': 'first-session', 'command': '/compact'}),
            dict(self.receipt, http=503), dict(self.receipt, error={}),
            dict(self.receipt, transportError='disconnected'),
            dict(self.receipt, result={'control_only': True, 'queued': True}),
            dict(self.receipt, result=dict(self.receipt['result'], already_queued=True)),
            dict(self.receipt, result=dict(self.receipt['result'], pending=1)),
        ):
            with self.subTest(receipt=receipt):
                self.exercise(calls=[receipt], error='successful new pending receipt')

    def test_the_only_journal_delta_is_a_fresh_scoped_requested_audit(self) -> None:
        for events in ([self.event], [self.event, self.audit, self.audit],
                       [dict(self.event, type='run.started'), self.audit]):
            with self.subTest(events=events):
                self.exercise(event_page={'events': events, 'has_more': False}, error='exactly one event')
        self.exercise(event_page={'events': [self.event, self.audit], 'has_more': True}, error='complete journal')
        for audit in (dict(self.audit, session_id='first-session'), dict(self.audit, event_id='previous'),
                      dict(self.audit, payload={'action': 'manual_compact_failed'}),
                      dict(self.audit, type='context.summary')):
            with self.subTest(audit=audit):
                self.exercise(event_page={'events': [self.event, audit], 'has_more': False},
                              error='new manual_compact_requested')

    def test_new_input_run_control_or_even_rejected_provider_traffic_does_not_pass(self) -> None:
        for changed in ({'inputs': [{'id': 'other', 'consumed_by': 'request'}]}, {'active_run_id': 'extra'},
                        {'runs': []}, {'effective_controls': {'user_stopped': True}},
                        {'stop_mode': 'boundary'}, {'stop_after_step_id': 'step'}, {'control_persistence_pending': True}):
            with self.subTest(changed=changed):
                self.exercise(state={**self.state, **changed}, error='changed session state')
        for changed_counter in ('attempts', 'count', 'probes', 'probe_rejected'):
            with self.subTest(changed_counter=changed_counter):
                self.exercise(fixture_change=changed_counter, error='model/probe request')
