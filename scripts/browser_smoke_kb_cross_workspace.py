"""UI-only foreign KB source fixture; one owned offline Core identity switch."""
import json

import browser_smoke as base
from browser_smoke_kb_archive_merge import archived_fixture_snapshot, create_archived_source_fixture


def exercise_kb_cross_workspace(ui, endpoint, token, workspace, output, report, observe, fixture):
    report['boundaries'] = {'provider': 'none', 'real_provider_calls': 0,
                            'fixture': 'UI-created archived source; owned Core stop/restart with same DataDir',
                            'database': 'read-only assertions on owned fixture'}
    item, proposal, before = create_archived_source_fixture(ui, endpoint, token, workspace, report, observe)
    source = before['source']['scope']['workspace_id']
    scope = before['source']['scope']['scope_id']
    base.require(not before['targets'], 'foreign source fixture global target must start empty')
    report['stage'] = 'cross workspace: offline identity switch'
    endpoint = fixture.restart_cross_workspace_core()
    ui.driver.navigate(endpoint)
    ui.check('cross workspace new Core login', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('cross workspace new Core ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', 'Cross workspace consumer')
    ui.click('#create-session-btn')
    ui.check('cross workspace current session list isolated', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('cross workspace current KB empty', """(() => {
      const s=window.smokeObservations.rpc.filter(x=>x.method==='kb.observe.summary'&&x.result).at(-1);
      return s?.result.counts.items===0&&!document.querySelector('#settings-kb-refresh').disabled;
    })()""")
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;return true;")
    ui.check('cross workspace source capability available', "!document.querySelector('#settings-kb-merge-workspace').hidden")
    ui.click('#settings-kb-merge-workspace-read')
    ui.check('cross workspace catalog contains identity only', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.sources'&&x.result).at(-1);
      const r=c?.result.sources?.[0];return c?.result.sources.length===1&&r.workspace_id===""" + json.dumps(source) + """
        &&r.source_scope_id===""" + json.dumps(scope) + """&&r.kb_archived===true
        &&!('items' in r)&&!('counts' in r)&&!('body' in r)&&!document.querySelector('#settings-kb-merge-workspace-select').disabled;
    })()""")
    ui.select('#settings-kb-merge-workspace-choice', source)
    ui.click('#settings-kb-merge-workspace-select')
    ui.check('cross workspace selection does not implicitly grant or read', """(() => {
      return document.querySelector('#settings-kb-merge-preview').disabled
        &&!window.smokeObservations.rpc.some(x=>x.method==='grant.grant'||x.method==='kb.merge.preview')
        &&document.querySelector('#settings-kb-merge-workspace-selected').textContent.includes(""" + json.dumps(source) + ");})()")
    ui.click('#settings-kb-merge-workspace-grant')
    ui.check('cross workspace source grant is separate and explicit', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.params.target==='workspace_kb'&&x.result).at(-1);
      return c?.params.confirm===true&&!!c.params.operation_id&&c.params.scopes.join(',')==='read'
        &&c.params.source_workspace_id===""" + json.dumps(source) + """&&c.params.source_scope_id===""" + json.dumps(scope) + """
        &&!document.querySelector('#settings-kb-merge-workspace-revoke').disabled;
    })()""")
    ui.click('#settings-kb-merge-source-enable')
    ui.click('#settings-kb-merge-preview')
    ui.check('cross workspace source preview uses v2 identity policy without global Grant', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).at(-1);
      return c?.params.source_workspace_id===""" + json.dumps(source) + """&&c.params.allow_archived_source===true
        &&c.result.selection.source_policy.version===2&&c.result.source_snapshot.workspace_id===""" + json.dumps(source) + """
        &&c.result.counts.items===1&&c.result.excluded.pending_proposals===1
        &&!window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.params.target!=='workspace_kb');
    })()""")
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;return true;")
    for access in ['read', 'write']:
        ui.click('#settings-kb-grant-' + access)
        ui.check('cross workspace separate global ' + access + ' Grant', "window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.result?.grants?.some(g=>g.target==='global'&&g.scope===" + json.dumps(access) + "))&&!document.querySelector('#settings-kb-grant-write').disabled")
    if not ui.js("return document.querySelector('#settings-kb-merge-source-enable').checked;"):
        ui.click('#settings-kb-merge-source-enable')
    ui.click('#settings-kb-merge-preview')
    ui.check('cross workspace authorized preview ready', "!document.querySelector('#settings-kb-merge-plan').disabled")
    ui.click('#settings-kb-merge-plan')
    ui.check('cross workspace frozen plan bound to selected source', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).at(-1);
      return c?.params.source_workspace_id===""" + json.dumps(source) + """&&c.result.job.source_scope_id===""" + json.dumps(scope) + """
        &&c.result.job.selection.source_policy.version===2&&!document.querySelector('#settings-kb-merge-apply').disabled;
    })()""")
    first_job = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).at(-1).result.job.id;")
    base.require(archived_fixture_snapshot(workspace, item, proposal) == before, 'planning changed source or target')
    ui.click('#settings-kb-merge-workspace-revoke')
    ui.check('cross workspace source revoke clears content and preserves choice', """(() => {
      return window.smokeObservations.rpc.some(x=>x.method==='grant.revoke'&&x.result?.grant?.target==='workspace_kb')
        &&document.querySelector('#settings-kb-merge-apply').disabled&&document.querySelector('#settings-kb-merge-preview').disabled
        &&document.querySelectorAll('#settings-kb-merge-units .settings-kb-merge-unit').length===0
        &&document.querySelector('#settings-kb-merge-workspace-selected').textContent.includes(""" + json.dumps(source) + ")&&!document.querySelector('#settings-kb-merge-workspace-grant').disabled;})()")
    ui.click('#settings-kb-merge-workspace-grant')
    ui.check('cross workspace regrant uses a new explicit confirmation', """(() => {
      const calls=window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.params.target==='workspace_kb'&&x.result);
      return calls.length===2&&calls[0].params.operation_id!==calls[1].params.operation_id
        &&calls[0].result.grants[0].grant_id!==calls[1].result.grants[0].grant_id&&!document.querySelector('#settings-kb-merge-refresh').disabled;
    })()""")
    ui.click('#settings-kb-merge-refresh')
    ui.check('cross workspace list loads persisted source job', "document.querySelectorAll('#settings-kb-merge-jobs button').length===1")
    ui.click('#settings-kb-merge-jobs button')
    ui.check('cross workspace get allows explicit archived job apply', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).at(-1);
      return c?.params.source_workspace_id===""" + json.dumps(source) + """&&c.result.job.id===""" + json.dumps(first_job) + """
        &&!document.querySelector('#settings-kb-merge-apply').disabled;
    })()""")
    ui.click('#settings-kb-merge-apply')
    ui.check('cross workspace apply completes selected source only', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply'&&x.result).at(-1);
      return c?.params.source_workspace_id===""" + json.dumps(source) + """&&c.params.confirm===true
        &&c.result.job.status==='completed'&&c.result.job.id===""" + json.dumps(first_job) + ";})()")
    after = archived_fixture_snapshot(workspace, item, proposal)
    base.require(after['source'] == before['source'], 'foreign merge modified source records or controls')
    base.require(len(after['targets']) == 1 and after['targets'][0]['body'] == before['source']['item']['body']
                 and after['targets'][0]['id'] != item, 'foreign merge target copy mismatch')
    report['cross_fixture'] = {'source_workspace_id': source, 'source_scope_id': scope, 'source_item': item,
                               'target_item': after['targets'][0]['id'], 'source_archived': True,
                               'proposal_status': after['source']['proposal']['status'], 'target_count': 1,
                               'job_id': first_job, 'offline_identity_switch': True}
    report['checks'].append('cross workspace merge preserves source rows, proposals, lifecycle and controls')
    ui.js("document.querySelector('#settings-kb-merge-workspace').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-cross-workspace-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('cross workspace narrow layout has no horizontal overflow', "document.documentElement.scrollWidth<=window.innerWidth+1")
    report['cross_fixture']['measured_narrow_width'] = ui.js('return window.innerWidth;')
    ui.snapshot(output, 'merge-cross-workspace-narrow', 438, 920, follow_bottom=False)
    ui.check('cross workspace source and global mutations remain explicit', """(() => {
      const calls=window.smokeObservations.rpc;
      return calls.filter(x=>x.method==='kb.merge.apply').length===1
        &&!calls.some(x=>['kb.item.update','kb.scope.restore','workspace.restore','session.submit'].includes(x.method))
        &&calls.filter(x=>x.method.startsWith('kb.merge.')&&x.method!=='kb.merge.sources').every(x=>x.params.source_workspace_id===""" + json.dumps(source) + ");})()")
