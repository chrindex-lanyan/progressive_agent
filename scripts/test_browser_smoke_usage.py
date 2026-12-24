"""Tests for binding usage controls and replay to scoped journals."""

import os
import unittest
from collections.abc import Iterator
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Lock
from types import SimpleNamespace
from typing import Any
from unittest.mock import ANY, Mock, call, patch

import browser_smoke_usage as usage


class DefaultCompactTests(unittest.TestCase):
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
        self.outcome = {'event_id': 'result', **self.scope, 'type': 'audit.note',
                        'payload': {'action': 'manual_compact_failed', 'reason': 'l2_no_legal_coverage'}}
        self.receipt = {
            'id': 9, 'method': 'session.command', 'http': 200, 'params': {**self.scope, 'command': '/compact'},
            'result': {'command': '/compact', 'control_only': True, 'queued': False, 'running': True,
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
        after = {'events': [self.event, self.audit, self.outcome], 'has_more': False} if event_page is None else event_page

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
        self.assertEqual((compact['journal_events_before'], compact['journal_events_after']), (1, 3))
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

    def test_the_journal_needs_a_fresh_request_and_result(self) -> None:
        for events in ([self.event], [self.event, self.audit],
                       [dict(self.event, type='run.started'), self.audit, self.outcome]):
            with self.subTest(events=events):
                self.exercise(event_page={'events': events, 'has_more': False}, error='append request and result')
        self.exercise(event_page={'events': [self.event, self.audit, self.audit], 'has_more': False},
                      error='why this short history was skipped')
        self.exercise(event_page={'events': [self.event, self.audit], 'has_more': True}, error='complete journal')
        for audit in (dict(self.audit, session_id='first-session'), dict(self.audit, event_id='previous'),
                      dict(self.audit, payload={'action': 'manual_compact_failed'}),
                      dict(self.audit, type='context.summary')):
            with self.subTest(audit=audit):
                self.exercise(event_page={'events': [self.event, audit, self.outcome], 'has_more': False},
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


class SessionReplayTests(unittest.TestCase):
    scope = {'session_id': 'replay-session'}
    cursor = 13
    baseline = 11

    def setUp(self) -> None:
        self.events = [
            {**self.scope, 'seq': str(i), 'event_id': id_, 'type': kind,
             'payload': {'request_sha256': sha} if sha else {'fixture': 'unchanged'}}
            for i, (id_, kind, sha) in enumerate([
                ('created', 'session.created', None),
                ('frozen-first', 'request.snapshot', 'a' * 64),
                ('frozen-second', 'request.snapshot', 'b' * 64),
            ], 1)
        ]
        self.receipt = {'method': 'session.replay', 'id': 29, 'params': self.scope, 'http': 200,
                        'result': {**self.scope, 'replayable': True, 'network_called': False, 'tools_called': False,
                                   'requests': [
                {'snapshot_event_id': e['event_id'], 'rebuilt_sha256': e['payload']['request_sha256'], 'matches': True}
                for e in self.events[1:]
            ]}}
        self.scope_window = {**self.scope, 'after_seq': '0', 'window': True, 'limit': 100}

    def page(self, events=None, **kwargs):
        events = self.events if events is None else events
        return {'events': events, 'next_seq': str(len(events)), 'has_more': False, **kwargs}

    def exercise(self, *, n=2, before=None, after=None, early=False, calls=None, final_calls=None,
                 change=None, dom=True, cursor=None, error=None):
        flow = Mock()
        ui, api = flow.ui, flow.api
        ui.report = {'checks': []}
        ui.click_with_rpc_cursor.return_value = (self.cursor if cursor is None else cursor, None)
        fixture = SimpleNamespace(lock=Lock(), count=2 if n else 0, attempts=2 if n else 0,
                                  probes=0, probe_rejected=0)
        calls = [self.receipt] if calls is None else calls
        ui.js.side_effect = [self.baseline, (14, early, calls), dom,
                             (18, False, calls if final_calls is None else final_calls)]
        with TemporaryDirectory() as tmp:
            work = Path(tmp)
            path = work / 'fixture.txt'
            path.write_text('same length', encoding='utf-8')

            def readbacks():
                yield self.page() if before is None else before
                if change == 'bytes_only':
                    stat = path.stat()
                    path.write_text('some length', encoding='utf-8')
                    os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))
                elif change:
                    setattr(fixture, change, getattr(fixture, change) + 1)
                yield self.page() if after is None else after

            api.rpc.side_effect = readbacks()

            def wait(label, poll):
                value = poll()
                usage.base.require(value, label)
                return value

            with patch.object(usage.base, 'wait_for', side_effect=wait):
                if error:
                    with self.assertRaisesRegex(usage.base.Failure, error):
                        usage.exercise_session_replay(ui, self.scope['session_id'], n, work, fixture, api=api,
                                                      expected_posts=2 if n else 0, fixture_name=path.name)
                    self.assertEqual(ui.report['checks'], [])
                    self.assertNotIn('session_replays', ui.report)
                else:
                    result = usage.exercise_session_replay(ui, self.scope['session_id'], n, work, fixture, api=api,
                                                           expected_posts=2 if n else 0, fixture_name=path.name)
                    return flow, result

    def test_native_replay_uses_independent_scoped_journal_through_readback(self) -> None:
        flow, result = self.exercise()
        expected = [{'event_id': 'frozen-first', 'sha256': 'a' * 64}, {'event_id': 'frozen-second', 'sha256': 'b' * 64}]
        self.assertEqual(result, expected)
        self.assertEqual(flow.mock_calls, [
            call.ui.js('return window.smokeObservations.rpc.length;'), call.api.rpc('session.events', self.scope_window),
            call.ui.panel('#export-panel'), call.ui.click_with_rpc_cursor('#replay-btn'),
            call.ui.js(ANY, self.baseline, self.cursor), call.ui.js(ANY, self.scope['session_id'], expected),
            call.api.rpc('session.events', self.scope_window), call.ui.js(ANY, self.baseline, self.cursor),
        ])
        replay = flow.ui.report['session_replays'][0]
        self.assertEqual((replay['snapshots'], replay['journal_events'], replay['rpc_id']), (expected, 3, 29))
        self.assertIs(replay['journal_unchanged'], True)
        self.assertEqual((replay['panel_baseline'], replay['trusted_click_cursor'], replay['readback_cursor']),
                         (self.baseline, self.cursor, 18))
        self.assertNotIn('payload', str(replay))

    def test_empty_has_a_real_journal_and_no_frozen_snapshots(self) -> None:
        empty_page = self.page(self.events[:1])
        receipt = {**self.receipt, 'result': {**self.receipt['result'], 'requests': []}}
        flow, result = self.exercise(n=0, before=empty_page, after=empty_page, calls=[receipt])
        self.assertEqual(result, [])
        self.assertEqual(flow.ui.report['session_replays'][0]['journal_events'], 1)
        self.exercise(n=0, before=empty_page, calls=[self.receipt], error='ordered frozen')
        self.exercise(n=0, before=empty_page, calls=[receipt], dom=False, error='0 matching read-only')

    def test_incomplete_wrong_scope_or_bad_frozen_journal_does_not_pass(self) -> None:
        for page in (self.page(has_more=True), self.page(has_more=0), self.page(next_seq='2'),
                     self.page(self.events[1:]), self.page([]),
                     self.page([{**self.events[0], 'session_id': 'other-session'}, *self.events[1:]])):
            with self.subTest(page=page):
                self.exercise(before=page, error='complete scoped fixture journal')
        for e in ({**self.events[2], 'event_id': self.events[1]['event_id']}, {**self.events[2], 'payload': {}}):
            with self.subTest(event=e):
                self.exercise(before=self.page([*self.events[:2], e]), error='distinct frozen snapshots')

    def test_early_absent_pending_duplicate_or_late_requests_do_not_pass(self) -> None:
        self.exercise(early=True, error='preceded the trusted click')
        self.exercise(cursor=self.baseline - 1, error='RPC window changed')
        pending = {'method': 'session.replay', 'params': {'session_id': 'other-session'}, 'id': 30}
        for calls in ([], [pending]):
            with self.subTest(calls=calls):
                self.exercise(calls=calls, error='receipt from the trusted replay click')
        self.exercise(calls=[self.receipt, pending], error='exactly one session.replay')
        self.exercise(final_calls=[self.receipt, pending], error='exactly one session.replay')
        self.exercise(final_calls=[{**self.receipt, 'id': 30}], error='changed through the independent readback')

    def test_wrong_receipt_scope_or_error_is_not_a_success(self) -> None:
        for receipt in ({**self.receipt, 'http': 503}, {**self.receipt, 'error': {}},
                        {**self.receipt, 'transportError': 'disconnect'},
                        {**self.receipt, 'params': {'session_id': 'wrong'}},
                        {**self.receipt, 'result': {**self.receipt['result'], 'session_id': 'wrong'}}):
            with self.subTest(receipt=receipt):
                self.exercise(calls=[receipt], error='successful receipt for the selected session')
        for changes in ({'replayable': 1}, {'network_called': True}, {'tools_called': 0}, {'requests': None}):
            with self.subTest(changes=changes):
                self.exercise(calls=[{**self.receipt, 'result': {**self.receipt['result'], **changes}}],
                              error='preserves boolean evidence')

    def test_matching_rpc_and_dom_cannot_substitute_a_different_frozen_list(self) -> None:
        first, second = self.receipt['result']['requests']
        for rows in ([first, first], [second, first], [first, {**second, 'rebuilt_sha256': '0' * 64}],
                     [first], [first, {**second, 'snapshot_event_id': 'unlogged'}]):
            with self.subTest(rows=rows):
                self.exercise(calls=[{**self.receipt, 'result': {**self.receipt['result'], 'requests': rows}}],
                              error='ordered frozen journal snapshots')

    def test_same_size_file_or_journal_change_and_provider_attempt_fail(self) -> None:
        events = deepcopy(self.events)
        events[0]['payload']['fixture'] = 'new value'
        self.exercise(after=self.page(events), error='changed the scoped fixture journal')
        self.exercise(change='bytes_only', error='modified fixture')
        for counter in ('count', 'attempts', 'probes', 'probe_rejected'):
            with self.subTest(counter=counter):
                self.exercise(change=counter, error='no model side effects')
