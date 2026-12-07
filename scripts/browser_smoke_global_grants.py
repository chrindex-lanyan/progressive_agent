"""Opt-in two-tab global KB client grant smoke with no selected session."""

import json

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


def revoked_history_after_click(start, grant_ids):
    """Use only the first Grant list request emitted after the native refresh click."""
    return """((start,ids) => {
      const calls=window.smokeObservations.rpc;
      const at=calls.findIndex((c,i)=>i>=start&&c.method==='grant.list');
      const call=calls[at], result=call?.result;
      const history=result?.history, events=history?.events;
      const expected=[['revoked','read'],['revoked','write'],['granted','write'],['granted','read']];
      if(call?.http!==200||call.error||result?.grants?.length!==0
        ||history?.retention!=='current_client_memory'||events?.length!==expected.length
        ||!events.every((e,i)=>e.action===expected[i][0]&&e.grant?.scope===expected[i][1]
          &&e.grant.target==='global'&&e.grant.grant_id===ids[e.grant.scope])
        ||document.querySelectorAll('.settings-kb-grant-event').length!==events.length
        ||document.querySelector('#settings-kb-item-body').value!==''
        ||document.querySelector('#settings-kb-grants-refresh').disabled)return false;
      return {click_rpc_cursor:start, request_index:at, request_id:call.id, http:call.http,
        active_grants:result.grants.length, history:events.map(({action,grant})=>
          ({action,scope:grant.scope,grant_id:grant.grant_id,target:grant.target}))};
    })(%s,%s)""" % (start, json.dumps(grant_ids))


def exercise_global_grants(ui, endpoint, token, fixture, output, report, observe):
    """Real two-tab Grant lifecycle with no selected session or model request."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'grants': 'same authenticated client; KB global only'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('Grant fixture login without any session', "!document.querySelector('#app-view').hidden && document.querySelectorAll('#session-list .session-item').length===0&&document.querySelector('#sessions-status').textContent.includes('已加载')")
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('workspace KB loaded without session', "document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-refresh').disabled")
    ui.click('#settings-kb-grant-write')
    ui.check('explicit read and write Grants created', "window.smokeObservations.rpc.some(c=>c.method==='grant.grant'&&c.result?.grants?.length===2)&&!document.querySelector('#settings-kb-refresh').disabled")
    grant_ids = ui.js("return Object.fromEntries([...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result).result.grants.map(g=>[g.scope,g.grant_id]));")
    ui.check('Grant records show actual creator and two distinct creations', "(()=>{const r=[...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result)?.result;return r?.history?.events?.length===2&&r.history.retention==='current_client_memory'&&r.history.events.every(e=>e.action==='granted'&&e.actor===e.grant.subject&&e.grant.created_by===e.actor&&e.occurred_at===e.grant.created_at)&&document.querySelectorAll('.settings-kb-grant-event').length===2&&document.querySelector('#settings-kb-grants').textContent.includes('创建者');})()")
    ui.select('#settings-kb-scope', 'global')
    ui.check('global KB loaded with explicit Grants', "document.querySelector('#settings-kb-summary').textContent.includes('global')&&!document.querySelector('#settings-kb-category-create').disabled")
    ui.type('#settings-kb-category-name', 'Grant fixture')
    ui.click('#settings-kb-category-create')
    ui.check('global fixture category created', "window.smokeObservations.rpc.some(c=>c.method==='kb.category.create'&&c.result)&&!document.querySelector('#settings-kb-item-create').disabled")
    category = ui.js("return [...window.smokeObservations.rpc].reverse().find(c=>c.method==='kb.category.create'&&c.result).result.category.id;")
    ui.select('#settings-kb-item-category', category)
    for selector, value in [('#settings-kb-item-title', 'Grant boundary item'),
                            ('#settings-kb-item-body', 'Grant boundary body'),
                            ('#settings-kb-item-process', 'Read only with a Grant'),
                            ('#settings-kb-item-structure', 'Two tabs'),
                            ('#settings-kb-item-relation', 'One authenticated client')]:
        ui.type(selector, value)
    ui.select('#settings-kb-item-status', 'active')
    ui.click('#settings-kb-item-create')
    ui.check('global fixture item created', "document.querySelector('#settings-kb-items').textContent.includes('Grant boundary item')&&!document.querySelector('#settings-kb-refresh').disabled")
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
    base.wait_for('Grant fixture second tab', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('peer login shared without session', "!document.querySelector('#app-view').hidden && document.querySelectorAll('#session-list .session-item').length===0&&document.querySelector('#sessions-status').textContent.includes('已加载')")
    observe(ui)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('peer workspace ready', "document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-refresh').disabled")
    ui.select('#settings-kb-scope', 'global')
    ui.check('peer global item listed', "document.querySelector('#settings-kb-items').textContent.includes('Grant boundary item')")
    ui.js("const row=[...document.querySelectorAll('#settings-kb-items li')].find(e=>e.textContent.includes('Grant boundary item'));[...row.querySelectorAll('button')].find(e=>e.textContent==='打开详情').click();return true;")
    ui.check('peer global body loaded', "document.querySelector('#settings-kb-item-body').value==='Grant boundary body'")
    ui.type('#settings-kb-item-body', ' unsaved')
    ui.driver.switch_to_window(first)
    ui.select('#settings-kb-grant-select', grant_ids['write'])
    ui.click('#settings-kb-grant-revoke')
    ui.driver.switch_to_window(second)
    ui.check('peer receives write revocation without losing draft',
             "window.smokeObservations.grantEvents.some(e=>e.grant_id===" + json.dumps(grant_ids['write']) +
             "&&e.scope==='write'&&e.target==='global')&&document.querySelector('#settings-kb-item-body').value==='Grant boundary body unsaved'")
    before = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length;")
    ui.check('periodic Grant read preserves the unsaved body', "window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length>" + str(before) + "&&document.querySelector('#settings-kb-item-body').value==='Grant boundary body unsaved'")
    before = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length;")
    ui.click('#settings-kb-grants-refresh')
    ui.check('explicit Grant-only refresh preserves unsaved body and loads revoke record', "window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length>" + str(before) + "&&document.querySelector('#settings-kb-item-body').value==='Grant boundary body unsaved'&&document.querySelector('#settings-kb-grant-history-list').textContent.includes('撤销全局写入')&&!document.querySelector('#settings-kb-grants-refresh').disabled")
    ui.driver.switch_to_window(first)
    ui.select('#settings-kb-grant-select', grant_ids['read'])
    ui.click('#settings-kb-grant-revoke')
    ui.driver.switch_to_window(second)
    ui.check('peer receives read revocation without a selected session', "window.smokeObservations.grantEvents.some(e=>e.grant_id===" + json.dumps(grant_ids['read']) + "&&e.scope==='read'&&e.target==='global')")
    cleared = """(document.querySelector('#settings-kb-scope').value==='global'
      &&document.querySelector('#settings-kb-summary').textContent==='尚未读取。'
      &&document.querySelector('#settings-kb-item-body').value===''
      &&document.querySelector('#settings-kb-item-detail-json').textContent===''
      &&!document.querySelector('#settings-kb-items').textContent.includes('Grant boundary item'))"""
    ui.check('peer read revocation clears global content and draft', cleared)
    ui.check('peer did not repeat grant mutations', "!window.smokeObservations.rpc.some(c=>c.method==='grant.grant'||c.method==='grant.revoke')")
    start, _ = ui.click_with_rpc_cursor('#settings-kb-grants-refresh')
    history_refresh = ui.check('Grant history can be read after all global permissions are revoked',
                               revoked_history_after_click(start, grant_ids))
    ui.check('history refresh does not read global content or recreate authority', "!window.smokeObservations.rpc.slice(" + str(start) + ").some(c=>c.method.startsWith('kb.')||c.method==='grant.grant'||c.method==='grant.revoke')")
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;document.querySelector('#settings-kb-grant-history').open=true;document.querySelector('#settings-kb-grant-history').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'grants-history-desktop', 1440, 1000, follow_bottom=False)
    history_size = snapshot_kb_438(
        ui, output, 'grants-history-narrow', 'Grant history fits a narrow viewport',
        '#settings-kb-grant-history-list .settings-kb-grant-event:first-child', '#settings-kb-grant-history-list',
        "target.querySelector('strong')?.textContent.startsWith('撤销全局读取')"
        "&&target.textContent.includes(" + json.dumps(grant_ids['read']) + ")")
    ui.js("document.querySelector('#settings-kb-summary').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'grants-peer-desktop', 1440, 1000, follow_bottom=False)
    peer_size = snapshot_kb_438(
        ui, output, 'grants-peer-narrow', 'peer cleared global summary is visible at 438px',
        '#settings-kb-summary', '#settings-panel-kb',
        cleared + "&&visibleInPane(section.querySelector('#settings-kb-scope'))")
    report['grant_viewport_css_px'] = {'grants-history-narrow': history_size, 'grants-peer-narrow': peer_size}
    report['global_grant_peer'] = {'history_refresh': history_refresh, **ui.js("""
      const {rpc,grantEvents}=window.smokeObservations;
      return {revocations:grantEvents.filter(e=>e.target==='global').map(
                ({grant_id,scope,target})=>({grant_id,scope,target})),
              mutations:rpc.filter(c=>c.method==='grant.grant'||c.method==='grant.revoke').length,
              refresh_methods:[...new Set(rpc.slice(arguments[0]).map(c=>c.method))]};""", start)}
    ui.driver.close()
    ui.driver.switch_to_window(first)
    ui.click('#settings-close')
    ui.menu_click_js('#logout-btn')
    ui.check('explicit logout closes the client', "!document.querySelector('#login-view').hidden")
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('new login has a fresh client', "!document.querySelector('#app-view').hidden&&document.querySelector('#sessions-status').textContent.includes('已加载')")
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('new client has no inherited global Grants', "document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&document.querySelector('#settings-kb-grants').textContent.includes('没有 global grant')")
    ui.check('new login has no records from the previous client', "document.querySelector('#settings-kb-grant-history-list').textContent.includes('暂无授权变更')&&[...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result)?.result.history.events.length===0")
    with fixture.lock:
        base.require(fixture.count == 0, 'Grant management invoked a model')
    report['grants'] = {'tabs':2, 'selected_sessions':0, 'peer_read_invalidation':True,
                        'write_revoke_preserves_draft':True, 'periodic_read_preserves_draft':True,
                        'logout_relogin_has_no_grants':True, 'bounded_history_records':4,
                        'explicit_refresh_preserves_draft':True, 'history_without_global_permission':True,
                        'logout_relogin_has_no_history':True, 'model_requests':0}
