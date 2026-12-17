"""Archive and restore the current workspace in the opt-in lifecycle journey."""

import json
from pathlib import Path
from uuid import UUID

import browser_smoke as base
from browser_smoke_export_assets import archive_calls
from browser_smoke_usage import exercise_session_replay
from browser_smoke_viewport import capture_viewport_target, narrow_viewport
from browser_smoke_api import Api


_WORKSPACE_WRITES = ('workspace.archive', 'workspace.restore')
_WARNINGS = {
    'archive': '归档当前工作区？项目文件、会话历史和资料会保留。所有会话将停止，历史与附加目录授权会撤销。',
    'restore': '恢复当前工作区？会话仍保持停止，需要手动恢复运行；历史与附加目录权限需要重新授权。',
}


def _matches_workspace(workspace, expected):
    return (isinstance(workspace, dict) and type(workspace.get('revision')) is int
            and workspace.get('path_utf8') is True
            and workspace.get('execution_available') is expected['execution_available']
            and all(workspace.get(key) == value for key, value in expected.items()))


def _matches_idle_workspace(reply, expected):
    return (isinstance(reply, dict) and reply.get('running_session_ids') == []
            and _matches_workspace(reply.get('workspace'), expected))


def require_workspace_receipt(writes, start, action, before, after):
    label = 'confirmed workspace ' + action
    base.require(len(writes) == 1, label + ' must send exactly one lifecycle request')
    call = writes[0]
    params, result = call.get('params'), call.get('result')
    operation_id = params.get('operation_id') if isinstance(params, dict) else None
    try:
        operation = UUID(operation_id) if isinstance(operation_id, str) else None
    except ValueError:
        operation = None
    base.require(type(call.get('rpc_index')) is int and call['rpc_index'] >= start
                 and call.get('method') == 'workspace.' + action and call.get('http') == 200
                 and not (call.get('error') or call.get('transportError'))
                 and operation is not None and operation.int != 0 and str(operation) == operation_id
                 and params == {'workspace_id': before['workspace_id'], 'expected_revision': before['revision'],
                                'operation_id': operation_id, 'confirm': True}
                 and type(params['expected_revision']) is int and params['confirm'] is True
                 and isinstance(result, dict) and result.get('operation_id') == operation_id
                 and result.get('changed') is True and result.get('requires_resume') is True
                 and _matches_workspace(result.get('workspace'), after),
                 label + ' requires a successful CAS receipt for the same workspace, operation and new revision')
    return operation_id


def confirm_workspace_transition(ui, api, action, before, prior_writes):
    label = 'workspace ' + action
    selector = '#workspace-lifecycle-' + action
    base.require(archive_calls(ui, *_WORKSPACE_WRITES) == prior_writes,
                 label + ' found a write before the native dialog')
    ui.click_with_native_confirmation(selector, accept=False, expected_text=_WARNINGS[action], trusted_cursor=True)
    base.require(_matches_idle_workspace(api.rpc('workspace.get'), before)
                 and archive_calls(ui, *_WORKSPACE_WRITES) == prior_writes,
                 label + ' cancellation changed stored state or issued a lifecycle write')
    ui.check(label + ' cancellation sends no mutation',
             f'!document.querySelector({json.dumps(selector)}).disabled'
             f'&&document.querySelector("#workspace-lifecycle-revision").textContent==={json.dumps(str(before["revision"]))}')
    start = ui.click_with_native_confirmation(selector, accept=True, expected_text=_WARNINGS[action], trusted_cursor=True)
    prior = [call for call in archive_calls(ui, *_WORKSPACE_WRITES) if call['rpc_index'] < start]
    base.require(prior == prior_writes, label + ' issued a lifecycle write before its trusted confirmation click')

    def writes_after_click():
        return archive_calls(ui, *_WORKSPACE_WRITES, cursor=start)

    base.wait_for(label + ' lifecycle reply', lambda: any('http' in call or call.get('transportError')
                  for call in writes_after_click()))
    active = action == 'restore'
    after = {**before, 'revision': before['revision'] + 1,
             'lifecycle': 'active' if active else 'archived', 'execution_available': active}
    readback = api.rpc('workspace.get')
    writes = writes_after_click()
    operation_id = require_workspace_receipt(writes, start, action, before, after)
    base.require(_matches_idle_workspace(readback, after), label + ' receipt differs from the independent workspace readback')
    return after, prior_writes + writes, {'action': action, 'operation_id': operation_id, 'writes': 1,
                                         'cancel_writes': 0, 'rpc_cursor': start, 'rpc_index': writes[0]['rpc_index'],
                                         'revision_before': before['revision'], 'revision_after': after['revision']}


def wait_for_peer_workspace(ui, cursor, expected):
    def readback():
        return next((call for call in archive_calls(ui, 'workspace.get', cursor=cursor)
                     if call.get('http') == 200 and not (call.get('error') or call.get('transportError'))
                     and _matches_idle_workspace(call.get('result'), expected)), None)

    call = base.wait_for('workspace peer reread ' + expected['lifecycle'], readback)
    return call['rpc_index']


def exercise_workspace_lifecycle(ui, endpoint, token, workspace, fixture, output, report, observe):
    """Mutate only through the UI; use an independent client for readback."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'workspace_lifecycle': 'current identity, original directory and history'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('workspace lifecycle login ready', "!document.querySelector('#app-view').hidden&&!document.querySelector('#create-session-btn').disabled")
    ui.type('#session-title', 'Workspace retained session')
    ui.click('#create-session-btn')
    ui.check('workspace lifecycle session created', "document.querySelector('#chat-title').textContent==='Workspace retained session'")
    session_id = ui.js("return document.querySelector('#session-list .session-item.is-selected').dataset.sessionId;")
    note = Path(workspace) / 'retained-project.txt'
    note.write_text('project remains unchanged', encoding='utf-8')
    attached = Path(workspace).parent / 'lifecycle-attached'
    attached.mkdir()
    ui.open_workspace_management()
    ui.check('workspace current identity and active revision loaded', "!document.querySelector('#workspace-lifecycle').hidden&&!document.querySelector('#workspace-lifecycle-archive').disabled&&document.querySelector('#workspace-lifecycle-revision').textContent==='1'")
    workspace_id = ui.text('#workspace-lifecycle-id')
    api = Api(endpoint, token)
    active = {'workspace_id': workspace_id, 'workspace_dir': str(note.parent.resolve()),
              'revision': 1, 'lifecycle': 'active', 'path_utf8': True, 'execution_available': True}
    base.require(_matches_idle_workspace(api.rpc('workspace.get'), active),
                 'workspace UI identity or directory does not match the independent active baseline')
    ui.check('optional prearchive merge entry is available', "!document.querySelector('#workspace-lifecycle-merge').hidden&&!document.querySelector('#workspace-lifecycle-merge').disabled&&document.querySelector('#workspace-lifecycle-merge-help').textContent.includes('也可直接归档')")
    ui.js("document.querySelector('#workspace-lifecycle').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'workspace-prearchive-desktop', 1440, 1000, follow_bottom=False)
    with narrow_viewport(ui, 438):
        ui.open_workspace_management()
        prearchive_size = capture_viewport_target(
            ui, output, 'workspace-prearchive-narrow', 'optional prearchive actions fit narrow layout',
            '#workspace-lifecycle-merge', '#workspace-lifecycle', """(() => {
              const archive=section.querySelector('#workspace-lifecycle-archive');
              return !target.disabled && archive && !archive.disabled
                && archive.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}) && visibleInPane(archive);
            })()""", pane_selector='#session-sidebar')
    before_merge = ui.js("return window.smokeObservations.rpc.length;")
    ui.click('#workspace-lifecycle-merge')
    ui.check('optional entry opens source merge choices', "!document.querySelector('#settings-panel-kb').hidden&&document.querySelector('#settings-kb-merge-details').dataset.tabActive==='true'&&!document.querySelector('#settings-kb-refresh').disabled")
    ui.check('opening merge choices neither reads global nor writes', "!window.smokeObservations.rpc.slice(" + str(before_merge) + ").some(c=>c.params?.scope==='global'||c.method.startsWith('kb.merge.')||c.method==='workspace.archive'||c.method==='grant.grant')")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('direct archive remains available after opening merge choices', "!document.querySelector('#workspace-lifecycle-archive').disabled&&document.querySelector('#workspace-lifecycle-revision').textContent==='1'")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.type('#root-grant-path', str(attached))
    ui.click('#root-grant-create')
    ui.check('workspace attached root explicitly granted', "document.querySelectorAll('#root-grant-list li').length===1&&!document.querySelector('#root-grant-create').disabled")
    ui.close_inspector()
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('workspace KB available before archive', "!document.querySelector('#settings-kb-category-create').disabled")
    ui.type('#settings-kb-category-name', 'Lifecycle retained category')
    ui.click('#settings-kb-category-create')
    ui.check('workspace KB category persisted', "window.smokeObservations.rpc.some(c=>c.method==='kb.category.create'&&c.result?.category?.name==='Lifecycle retained category')")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('workspace archive ready after KB write', "!document.querySelector('#workspace-lifecycle-archive').disabled")
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
    base.wait_for('workspace lifecycle peer window', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('workspace peer has no selected session', "!document.querySelector('#app-view').hidden&&!document.querySelector('#create-session-btn').disabled&&!document.querySelector('#session-list .is-selected')")
    observe(ui)
    peer_cursor = ui.js('return window.smokeObservations.rpc.length;')
    ui.driver.switch_to_window(first)
    archived, writes, archive_receipt = confirm_workspace_transition(ui, api, 'archive', active, [])
    ui.check('workspace archive confirmed with CAS and durable receipt',
             "!document.querySelector('#workspace-lifecycle-restore').disabled&&document.querySelector('#workspace-lifecycle-revision').textContent==='2'")
    ui.check('workspace archive disables new sessions and root grants', "document.querySelector('#create-session-btn').disabled&&document.querySelector('#root-grant-create').disabled&&document.querySelector('#send-btn').disabled&&document.querySelector('#resume-btn').disabled")
    ui.check('archived workspace disables prearchive entry', "document.querySelector('#workspace-lifecycle-merge').disabled")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('workspace archive clears attached grants but retains revoke record', "document.querySelectorAll('#root-grant-list li').length===0&&document.querySelector('#root-grant-records').textContent.includes('撤销')")
    ui.close_inspector()
    ui.open_workspace_management()
    ui.js("document.querySelector('#workspace-lifecycle details').open=true;return true;")
    ui.select('#workspace-lifecycle-filter', 'archived')
    ui.check('workspace archived filter retains original identity', "document.querySelectorAll('#workspace-lifecycle-list li').length===1&&document.querySelector('#workspace-lifecycle-list').textContent.includes("+json.dumps(workspace_id)+")")
    ui.snapshot(output, 'workspace-archived-desktop', 1440, 1000, follow_bottom=False)
    with narrow_viewport(ui, 438):
        ui.open_workspace_management()
        archived_size = capture_viewport_target(
            ui, output, 'workspace-archived-narrow', 'workspace lifecycle narrow layout fits',
            '#workspace-lifecycle-list > li.card:only-child', '#workspace-lifecycle', """(() => {
              const filter=section.querySelector('#workspace-lifecycle-filter'), title=target.querySelector('strong');
              const identity=target.querySelector('.hint');
              return filter?.value==='archived' && title?.innerText==='已归档 · 当前工作区'
                && identity?.innerText==='ID：'+""" + json.dumps(workspace_id) + """+' · 修订 2'
                && [filter,title,identity].every(node=>node.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})
                  && visibleInPane(node))
                && [target,filter,identity].every(node=>node.scrollWidth<=node.clientWidth+1);
            })()""", pane_selector='#session-sidebar')
    ui.driver.switch_to_window(second)
    ui.check('workspace archive reaches peer without a selected session', "document.querySelector('#create-session-btn').disabled&&document.querySelector('#runtime-notice').textContent.includes('工作区已归档')&&!document.querySelector('#session-list .is-selected')")
    archive_receipt['peer_readback_index'] = wait_for_peer_workspace(ui, peer_cursor, archived)
    peer_cursor = ui.js('return window.smokeObservations.rpc.length;')
    ui.driver.switch_to_window(first)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.click('#settings-kb-refresh')
    ui.check('workspace archive preserves KB category and blocks write', "document.querySelector('#settings-kb-categories').textContent.includes('Lifecycle retained category')&&document.querySelector('#settings-kb-category-create').disabled")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('workspace restore ready', "!document.querySelector('#workspace-lifecycle-restore').disabled")
    restored, writes, restore_receipt = confirm_workspace_transition(ui, api, 'restore', archived, writes)
    base.require(restore_receipt['operation_id'] != archive_receipt['operation_id'],
                 'workspace restore reused the archive operation id')
    ui.check('workspace restored with original identity and new revision', "document.querySelector('#workspace-lifecycle-id').textContent==="+json.dumps(workspace_id)+"&&document.querySelector('#workspace-lifecycle-revision').textContent==='3'&&!document.querySelector('#workspace-lifecycle-archive').disabled")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('workspace restore does not restore attached authority', "document.querySelectorAll('#root-grant-list li').length===0&&!document.querySelector('#root-grant-create').disabled")
    ui.close_inspector()
    ui.check('workspace restored session remains stopped and idle', "document.querySelector('#control-chips').textContent.includes('用户停止：是')&&document.querySelector('#run-active').textContent==='—'&&!document.querySelector('#composer-resume-btn').hidden&&!document.querySelector('#resume-btn').disabled&&!document.querySelector('#reset-budget').checked")
    exercise_session_replay(ui, session_id, 0, note.parent, fixture, api=api,
                            expected_posts=0, fixture_name=note.name)
    report['checks'].append('workspace preserved history remains replayable')
    ui.driver.switch_to_window(second)
    ui.check('workspace restore reaches peer without choosing a session', "!document.querySelector('#create-session-btn').disabled&&!document.querySelector('#session-list .is-selected')")
    restore_receipt['peer_readback_index'] = wait_for_peer_workspace(ui, peer_cursor, restored)
    base.require(not archive_calls(ui, *_WORKSPACE_WRITES), 'peer tab unexpectedly issued a workspace lifecycle write')
    ui.driver.close()
    ui.driver.switch_to_window(first)
    base.require(archive_calls(ui, *_WORKSPACE_WRITES) == writes, 'unexpected workspace lifecycle write after the transitions')
    base.require(note.read_text(encoding='utf-8') == 'project remains unchanged', 'workspace lifecycle changed a project file')
    base.require(fixture.attempts == fixture.probes == 0, 'workspace lifecycle UI attempted inference or a provider probe')
    report['workspace_lifecycle'] = {'workspace_id':workspace_id,'session_id':session_id,'revision':restored['revision'],
        'transitions': [archive_receipt, restore_receipt], 'peer_writes':0,
        'project_unchanged':True,'kb_retained':True,'peer_without_session':True,'grants_revoked':True,
        'restored_session_stopped':True,'provider_requests':0,'optional_merge_entry':True,
        'entry_global_reads':0,'entry_mutations':0,'direct_archive_without_merge':True,
        'narrow_viewports':{'prearchive':prearchive_size,'archived':archived_size}}
