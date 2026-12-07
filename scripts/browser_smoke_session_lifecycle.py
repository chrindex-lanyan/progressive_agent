"""Default session archive, recycle-bin confirmation, and stopped restoration journey."""

from __future__ import annotations

import json
from collections.abc import Callable
from typing import TYPE_CHECKING, Any, Literal

import browser_smoke as base

if TYPE_CHECKING:
    from browser_smoke_browser import Browser


def lifecycle_writes(ui: Browser, start: int, end: int | None = None) -> list[dict[str, Any]]:
    return ui.js('return window.smokeObservations.rpc.slice(arguments[0],arguments[1]??undefined)'
                 '.filter(c=>arguments[2].includes(c.method));',
                 start, end, ['session.archive', 'session.delete', 'session.restore'])


def require_single_lifecycle_receipt(writes: list[dict[str, Any]], session_id: str, *,
                                     action: Literal['archive', 'delete', 'restore']) -> dict[str, Any]:
    label = 'delete confirmation' if action == 'delete' else 'session ' + action
    expected = {'archive': 'archived', 'delete': 'deleted', 'restore': 'active'}[action]
    base.require(len(writes) == 1, label + ' must send exactly one session lifecycle request')
    call = writes[0]
    params, result = call.get('params') or {}, call.get('result') or {}
    operation, metadata = result.get('operation') or {}, result.get('metadata') or {}
    operation_id = params.get('operation_id')
    base.require(call['method'] == 'session.' + action and call.get('http') == 200
                 and not call.get('error') and not call.get('transportError')
                 and params.get('session_id') == result.get('session_id') == session_id
                 and operation.get('session_id') == metadata.get('session_id') == session_id
                 and isinstance(operation_id, str) and bool(operation_id) and operation.get('operation_id') == operation_id
                 and operation.get('action') == {'type': action} and metadata.get('lifecycle') == expected,
                 label + ' requires a successful receipt for the same session and operation')
    return result


def exercise_delete_confirmation(ui: Browser, session_id: str,
                                 read_metadata: Callable[[], dict[str, Any]]) -> None:
    before = read_metadata()
    base.require(before.get('session_id') == session_id and before.get('lifecycle') == 'active'
                 and type(before.get('revision')) is int, 'delete cancellation needs an active scoped baseline')
    cancel_start, _ = ui.click_with_rpc_cursor('#delete-btn')
    ui.check('delete requires confirmation', "!document.querySelector('#delete-confirm').hidden&&document.querySelector('#manage-lifecycle').textContent==='活跃'")
    ui.click('#delete-cancel-btn')
    ui.check('delete cancellation unchanged', "document.querySelector('#delete-confirm').hidden&&document.querySelector('#manage-lifecycle').textContent==='活跃'")
    after_cancel = read_metadata()
    base.require(not lifecycle_writes(ui, cancel_start), 'delete cancellation issued a session lifecycle write')
    base.require(after_cancel == before, 'delete cancellation changed stored session metadata')

    ui.click('#delete-btn')
    base.require(not lifecycle_writes(ui, cancel_start), 'opening the delete confirmation issued a session lifecycle write')
    confirm_start, _ = ui.click_with_rpc_cursor('#delete-confirm-btn')
    base.require(not lifecycle_writes(ui, cancel_start, confirm_start),
                 'session lifecycle write issued before the native delete confirmation click')
    ui.check('lifecycle deleted', "document.querySelector('#manage-lifecycle').textContent==='已删除'")
    ui.check('deleted read-only', "document.querySelector('#composer-input').disabled")
    # The page can receive the lifecycle notification before the HTTP reply arrives.
    base.wait_for('delete confirmation RPC reply', lambda: any(
        'http' in call or call.get('transportError') for call in lifecycle_writes(ui, confirm_start)))
    after_confirm = read_metadata()
    receipt = require_single_lifecycle_receipt(lifecycle_writes(ui, confirm_start), session_id, action='delete')
    base.require(after_confirm == receipt['metadata'], 'confirmed delete receipt differs from stored session metadata')


def exercise_session_archive_or_restore(ui: Browser, session_id: str, read_state: Callable[[], dict[str, Any]], *,
                                        previous_lifecycle: Literal['active', 'archived', 'deleted']) -> None:
    action = 'archive' if previous_lifecycle == 'active' else 'restore'
    observed_from = ui.js('return window.smokeObservations.rpc.length;')
    before = read_state().get('metadata') or {}
    base.require(before.get('session_id') == session_id and before.get('lifecycle') == previous_lifecycle
                 and type(before.get('revision')) is int, f'{action} needs a scoped {previous_lifecycle} baseline')
    start, _ = ui.click_with_rpc_cursor(f'#{action}-btn')
    early_writes = lifecycle_writes(ui, observed_from, start)
    base.require(not early_writes, f'session lifecycle write before native {action} click')
    base.wait_for(f'session {action} RPC reply', lambda: any(
        'http' in call or call.get('transportError') for call in lifecycle_writes(ui, start)))
    after = read_state()
    writes = lifecycle_writes(ui, start)
    receipt = require_single_lifecycle_receipt(writes, session_id, action=action)
    metadata = receipt['metadata']
    base.require(receipt.get('requires_resume') is True and receipt.get('already_recorded', False) is False
                 and type(metadata.get('revision')) is int and metadata['revision'] == before['revision'] + 1,
                 f'{action} needs a new revision with explicit resume still required')
    base.require(after.get('metadata') == metadata and (after.get('controls') or {}).get('user_stopped') is True
                 and (after.get('effective_controls') or {}).get('user_stopped') is True
                 and 'active_run_id' in after and after['active_run_id'] is None,
                 f'{action}d state must match the receipt and remain stopped without an active run')
    if action == 'archive':
        ui.report['session_archive'] = {
            'session_id': session_id, 'operation_id': receipt['operation']['operation_id'],
            'revision_before': before['revision'], 'revision_after': after['metadata']['revision'],
            'lifecycle': after['metadata']['lifecycle'], 'http': writes[0]['http'],
            'writes_before_click': len(early_writes), 'writes_from_click': len(writes),
            'requires_resume': receipt['requires_resume'], 'user_stopped': after['controls']['user_stopped'],
            'effective_user_stopped': after['effective_controls']['user_stopped'], 'active_run_id': after['active_run_id'],
        }
    ui.report['checks'].append(f'native {action} from {previous_lifecycle} matches stopped stored state')


def exercise_default_session_lifecycle(ui: Browser, session_id: str,
                                       read_state: Callable[[], dict[str, Any]],
                                       read_metadata: Callable[[], dict[str, Any]], *,
                                       reselect: Callable[[str], None], stopped: Callable[[str], None],
                                       count: Callable[[int, str], None]) -> None:
    """Archive and restore, then cancel and confirm deletion and restore again."""
    def lifecycle(value):
        ui.check('lifecycle ' + value, "document.querySelector('#manage-lifecycle').textContent===" + json.dumps({'active': '活跃', 'archived': '已归档', 'deleted': '已删除'}[value]))

    ui.panel('#management-panel')
    exercise_session_archive_or_restore(ui, session_id, read_state, previous_lifecycle='active')
    lifecycle('archived')
    ui.check('archived read-only', "document.querySelector('#composer-input').disabled&&document.querySelector('#send-btn').disabled")
    ui.close_inspector()
    ui.select('#session-lifecycle-filter', 'archived')
    reselect(session_id)
    ui.panel('#management-panel')
    lifecycle('archived')

    exercise_session_archive_or_restore(ui, session_id, read_state, previous_lifecycle='archived')
    lifecycle('active')
    stopped('archive restore does not resume')
    exercise_delete_confirmation(ui, session_id, read_metadata)
    exercise_session_archive_or_restore(ui, session_id, read_state, previous_lifecycle='deleted')
    lifecycle('active')
    stopped('delete restore does not resume')
    count(3, 'lifecycle operations no model request')
