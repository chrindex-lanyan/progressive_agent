"""Two-tab global Grant revocation journey for the isolated browser smoke."""

import json
from collections.abc import Callable
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


def exercise_kb_peer_grants(
    ui: Any, output: Path, endpoint: str, fixture: Any,
    observe: Callable[[Any], None], graph_select_item: Callable[[str], None],
    count: Callable[[int, str], None], report: dict[str, Any],
) -> None:
    # Both pages must clear the same UI, including unsaved form fields.
    cleared = """(document.querySelector('#settings-kb-scope').value==='global'
        && document.querySelector('#settings-kb-summary').textContent==='尚未读取。'
        && !document.querySelector('#settings-kb-items').textContent.includes('Graph grand')
        && document.querySelector('#settings-kb-item-detail-json').textContent===''
        && document.querySelector('#settings-kb-item-body').value===''
        && document.querySelector('#settings-kb-item-title').value===''
        && document.querySelector('#settings-kb-item-detail').hidden)"""

    # A second real tab shares the login cookie and client reference, but
    # owns its own KB cache. Observe actual Core frames without fabricating
    # events, requests or application state.
    revocation_primary = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
    base.wait_for('peer Grant tab created', lambda: len(ui.driver.window_handles) == 2)
    revocation_peer = next(handle for handle in ui.driver.window_handles if handle != revocation_primary)
    ui.driver.switch_to_window(revocation_peer)
    base.wait_for('peer Grant tab authenticated', lambda: ui.js(
        "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
    observe(ui)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    # The library opens on global now; this peer first verifies workspace
    # cache isolation, so select that scope before switching to global.
    ui.select('#settings-kb-scope', 'workspace')
    base.wait_for('peer workspace KB ready', lambda: ui.js(
        "return document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-refresh').disabled;"))
    ui.select('#settings-kb-scope', 'global')
    base.wait_for('peer global item ready', lambda: ui.js(
        "return document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
    graph_select_item('Graph grand')
    ui.check('peer tab holds its own global body copy', "document.querySelector('#settings-kb-item-body').value==='Graph body for Graph grand updated by conservative merge'")
    ui.type('#settings-kb-item-body', ' unsaved peer edit')
    base.require(ui.js("return document.querySelector('#settings-kb-item-body').value.includes(' unsaved peer edit');"),
                 'peer must have an unsaved edit before revocation')
    with fixture.lock:
        revocation_requests_before = fixture.count
    ui.driver.switch_to_window(revocation_primary)
    current_read_grant = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='grant.list'&&x.result)?.result.grants.find(x=>x.scope==='read'&&x.target==='global')?.grant_id;")
    base.require(isinstance(current_read_grant, str), 'global read grant must be observed before revocation')
    ui.select('#settings-kb-grant-select', current_read_grant)
    revoke_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-kb-grant-revoke')
    base.wait_for('global body read grant revoked', lambda: ui.js(
        """const call=window.smokeObservations.rpc.slice(arguments[0]).find(x=>x.method==='grant.revoke');
           return call?.params.grant_id===arguments[1] && call.result?.revoked===true
             && call.result.grant?.grant_id===arguments[1];""", revoke_mark, current_read_grant))
    ui.check('revocation purges global body summary list and copied edit fields', cleared)
    ui.driver.switch_to_window(revocation_peer)
    ui.check('peer tab receives the actual client Grant revocation event', "window.smokeObservations.grantEvents.some(e=>e.grant_id===" + json.dumps(current_read_grant) + "&&e.scope==='read'&&e.target==='global')")
    ui.check('peer revocation clears body and unsaved copies without another mutation',
             cleared + " && !window.smokeObservations.rpc.some(x=>x.method==='grant.revoke'||x.method==='grant.grant')")
    ui.js("document.querySelector('#settings-kb-summary').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-dialog-kb-peer-revoked', 1440, 1000, follow_bottom=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-peer-revoked',
        '438px peer tab shows the unread summary after the read grant is revoked',
        '#settings-kb-summary', '#settings-panel-kb',
        cleared)
    ui.driver.close()
    ui.driver.switch_to_window(revocation_primary)
    count(revocation_requests_before, 'two-window revocation adds no model requests')
    ui.js("document.querySelector('#settings-kb-grants').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-dialog-kb-revoked', 1440, 1000, follow_bottom=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-revoked',
        '438px primary grants expose the read grant action after revocation',
        '#settings-kb-grant-read', '#settings-kb-grants-details',
        """target.textContent==='授权 global 读取' && !target.disabled
        && [...section.querySelectorAll('#settings-kb-grants strong')].some(e=>e.textContent==='全局资料写入')
        && ![...section.querySelectorAll('#settings-kb-grants strong')].some(e=>e.textContent==='全局资料读取')""")
    regrant_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-kb-grant-read')
    ui.check('regrant read leaves old body cleared until explicit refresh', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(regrant_mark) + """);
          const pos=calls.findIndex(x=>x.method==='grant.grant'), created=calls[pos];
          const isRead=g=>g.target==='global'&&g.scope==='read';
          const id=created?.result?.grants?.find(isRead)?.grant_id;
          const listed=calls.slice(pos+1).find(x=>x.method==='grant.list')?.result?.grants;
          return id && created.params.target==='global' && created.params.scopes?.join(',')==='read'
            && listed?.some(g=>isRead(g)&&g.grant_id===id) && !document.querySelector('#settings-kb-refresh').disabled
            && """ + cleared + """;
        })()""")
    ui.click('#settings-kb-refresh')
    base.wait_for('merge target global visible', lambda: ui.js(
        "return document.querySelector('#settings-kb-summary').textContent.includes('global')&&document.querySelector('#settings-kb-items').textContent.includes('Graph root');"))
    ui.check('merge target global contains created items while merge is hidden outside workspace', """(() => {
          return document.querySelector('#settings-kb-merge-details').hidden===true
            && document.querySelector('#settings-kb-items').textContent.includes('Graph root')
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.plan'&&x.params.source_scope!=='workspace');
        })()""")
    # Publish the summary only after the refreshed global items are visible.
    report['grant_revocation'] = {
        'global_body_cleared': True, 'copied_fields_cleared': True, 'merge_cache_cleared': True,
        'explicit_regrant_refresh': True, 'peer_notification_received': True, 'peer_copies_cleared': True,
        'peer_mutations': 0, 'model_request_delta': 0, 'real_provider_calls': 0,
    }
