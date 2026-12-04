"""Archive and restore the current workspace in the opt-in lifecycle journey."""

import json
from pathlib import Path

import browser_smoke as base
from browser_smoke_usage import exercise_session_replay
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_workspace_lifecycle(ui, endpoint, token, workspace, fixture, output, report, observe):
    """Current-identity lifecycle through production UI; no inference or HTTP bypass."""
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
    ui.driver.switch_to_window(first)
    ui.schedule_click('#workspace-lifecycle-archive')
    base.require('归档' in ui.take_alert(accept=False), 'workspace archive confirmation missing')
    ui.check('workspace archive cancellation sends no mutation', "!window.smokeObservations.rpc.some(c=>c.method==='workspace.archive')&&!document.querySelector('#workspace-lifecycle-archive').disabled")
    ui.schedule_click('#workspace-lifecycle-archive')
    ui.take_alert(accept=True)
    ui.check('workspace archive confirmed with CAS and durable receipt', "(()=>{const r=window.smokeObservations.rpc.find(c=>c.method==='workspace.archive');return r?.params?.confirm===true&&r.params.expected_revision===1&&r.result?.operation_id===r.params.operation_id&&r.result?.workspace?.lifecycle==='archived'&&!document.querySelector('#workspace-lifecycle-restore').disabled;})()")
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
    ui.check('workspace archive reaches peer without a selected session', "document.querySelector('#create-session-btn').disabled&&document.querySelector('#runtime-notice').textContent.includes('工作区已归档')")
    ui.driver.switch_to_window(first)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.click('#settings-kb-refresh')
    ui.check('workspace archive preserves KB category and blocks write', "document.querySelector('#settings-kb-categories').textContent.includes('Lifecycle retained category')&&document.querySelector('#settings-kb-category-create').disabled")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('workspace restore ready', "!document.querySelector('#workspace-lifecycle-restore').disabled")
    ui.schedule_click('#workspace-lifecycle-restore')
    base.require('恢复' in ui.take_alert(accept=True), 'workspace restore confirmation missing')
    ui.check('workspace restored with original identity and new revision', "document.querySelector('#workspace-lifecycle-id').textContent==="+json.dumps(workspace_id)+"&&document.querySelector('#workspace-lifecycle-revision').textContent==='3'&&!document.querySelector('#workspace-lifecycle-archive').disabled")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('workspace restore does not restore attached authority', "document.querySelectorAll('#root-grant-list li').length===0&&!document.querySelector('#root-grant-create').disabled")
    ui.close_inspector()
    ui.check('workspace restored session remains stopped and idle', "document.querySelector('#control-chips').textContent.includes('用户停止：是')&&document.querySelector('#run-active').textContent==='—'&&!document.querySelector('#resume-btn').disabled")
    from browser_smoke_workbench import Api
    exercise_session_replay(ui, session_id, 0, note.parent, fixture, api=Api(endpoint, token),
                            expected_posts=0, fixture_name=note.name)
    report['checks'].append('workspace preserved history remains replayable')
    ui.driver.switch_to_window(second)
    ui.check('workspace restore reaches peer without choosing a session', "!document.querySelector('#create-session-btn').disabled&&!document.querySelector('#session-list .is-selected')")
    ui.driver.close()
    ui.driver.switch_to_window(first)
    base.require(note.read_text(encoding='utf-8') == 'project remains unchanged', 'workspace lifecycle changed a project file')
    base.require(fixture.count == 0, 'workspace lifecycle UI started inference')
    report['workspace_lifecycle'] = {'workspace_id':workspace_id,'session_id':session_id,'revision':3,
        'project_unchanged':True,'kb_retained':True,'peer_without_session':True,'grants_revoked':True,
        'restored_session_stopped':True,'provider_requests':0,'optional_merge_entry':True,
        'entry_global_reads':0,'entry_mutations':0,'direct_archive_without_merge':True,
        'narrow_viewports':{'prearchive':prearchive_size,'archived':archived_size}}
