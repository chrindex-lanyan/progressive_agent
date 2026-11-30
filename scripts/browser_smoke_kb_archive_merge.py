"""Explicit archived-source merge through real UI/Core; only fixture reads use SQLite."""

import contextlib
import json
import sqlite3
from pathlib import Path

import browser_smoke as base


def archived_fixture_snapshot(workspace, item_id, proposal_id):
    workspace = Path(workspace).resolve()
    base.require(workspace.is_relative_to((base.ROOT / 'tmp').resolve())
                 and workspace.name == 'workspace'
                 and workspace.parent.name.startswith('browser-smoke-')
                 and workspace.parent.parent.name.startswith('ui-smoke-webui-'),
                 'archived merge fixture ownership mismatch')
    database = workspace / '.state/storage.sqlite3'
    base.require(database.is_file() and database.resolve().is_relative_to(workspace),
                 'archived merge fixture database ownership mismatch')
    with contextlib.closing(sqlite3.connect(database.as_uri() + '?mode=ro', uri=True)) as conn:
        conn.row_factory = sqlite3.Row
        item = dict(conn.execute('SELECT * FROM kb_items WHERE id=?', (item_id,)).fetchone())
        scope = dict(conn.execute('SELECT * FROM kb_scopes WHERE scope_id=?', (item['scope_id'],)).fetchone())
        proposal = dict(conn.execute('SELECT * FROM kb_change_proposals WHERE id=?', (proposal_id,)).fetchone())
        revisions = [dict(row) for row in conn.execute('SELECT * FROM kb_revisions WHERE item_id=? ORDER BY seq', (item_id,))]
        lifecycle = tuple(conn.execute('SELECT id,lifecycle,revision FROM workspaces WHERE id=?', (scope['workspace_id'],)).fetchone())
        controls = [dict(row) for row in conn.execute('SELECT c.* FROM session_controls c JOIN sessions s ON s.id=c.session_id WHERE s.workspace_id=? ORDER BY c.session_id', (scope['workspace_id'],))]
        targets = [dict(row) for row in conn.execute("SELECT i.* FROM kb_items i JOIN kb_scopes s ON s.scope_id=i.scope_id WHERE s.kind='global' ORDER BY i.id")]
        return {'source': {'item': item, 'scope': scope, 'proposal': proposal, 'revisions': revisions,
                           'workspace': lifecycle, 'controls': controls}, 'targets': targets}


def create_archived_source_fixture(ui, endpoint, token, workspace, report, observe):
    report['stage'] = 'archived merge: fixture setup'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('archived merge login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('archived merge login ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', 'Archived source acceptance')
    ui.click('#create-session-btn')
    ui.check('archived merge session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('archived merge KB ready', "!document.querySelector('#settings-kb-category-create').disabled")
    ui.js("document.querySelector('#settings-kb-categories-details').open=true;return true;")
    ui.type('#settings-kb-category-name', 'Archived source category')
    ui.click('#settings-kb-category-create')
    ui.check('archived merge category created', "window.smokeObservations.rpc.some(x=>x.method==='kb.category.create'&&x.result)&&!document.querySelector('#settings-kb-category-create').disabled")
    category = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.category.create'&&x.result).at(-1).result.category.id;")
    ui.select('#settings-kb-item-category', category)
    ui.select('#settings-kb-item-status', 'active')
    for field, value in [('title', 'Keep archived source'), ('body', 'Preserved source body 界🙂'),
                         ('process', 'Source process'), ('structure', 'Source structure'), ('relation', 'Source relation')]:
        ui.type('#settings-kb-item-' + field, value)
    ui.click('#settings-kb-item-create')
    ui.check('archived merge item created', "window.smokeObservations.rpc.some(x=>x.method==='kb.item.create'&&x.result)&&!document.querySelector('#settings-kb-item-create').disabled")
    item = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).at(-1).result.item.id;")
    ui.click('#settings-kb-items [data-item-id="' + item + '"] button')
    ui.check('archived merge source opened', "!document.querySelector('#settings-kb-item-update').disabled")
    ui.js("document.querySelector('#settings-kb-review-details').open=true;const e=document.querySelector('#settings-kb-item-body');e.value='Pending proposal must remain pending';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")
    ui.type('#settings-kb-proposal-reason', 'Retain proposal during archive merge')
    ui.click('#settings-kb-proposal-create')
    ui.check('archived merge pending proposal created', "window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result)&&!document.querySelector('#settings-kb-archive').disabled")
    proposal = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result).at(-1).result.proposal.id;")
    ui.js("window.confirm=()=>true;return true;")
    ui.click('#settings-kb-archive')
    ui.check('archived merge source remains read only', "!document.querySelector('#settings-kb-archive-banner').hidden&&document.querySelector('#settings-kb-item-create').disabled&&!document.querySelector('#settings-kb-refresh').disabled")
    before = archived_fixture_snapshot(workspace, item, proposal)
    return item, proposal, before


def exercise_kb_archive_merge(ui, endpoint, token, workspace, output, report, observe):
    report['boundaries'] = {'provider': 'none', 'real_provider_calls': 0,
                            'fixture': 'UI-created archived KB; read-only owned SQLite assertions',
                            'full_workspace_archive': 'backend regression only'}
    item, proposal, before = create_archived_source_fixture(ui, endpoint, token, workspace, report, observe)
    base.require(before['source']['scope']['archived'] == 1 and not before['targets'], 'fixture must start archived with empty global target')
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;return true;")
    ui.check('archived merge opt in defaults off', "!document.querySelector('#settings-kb-merge-source').hidden&&!document.querySelector('#settings-kb-merge-source-enable').checked&&document.querySelector('#settings-kb-merge-plan').disabled")
    ui.click('#settings-kb-merge-source-enable')
    ui.click('#settings-kb-merge-preview')
    ui.check('archived merge preview binds archived source without Grant', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).at(-1);
      return c?.params.allow_archived_source===true&&c.result.selection.source_policy.kb_archived===true
        &&c.result.excluded.pending_proposals===1&&!window.smokeObservations.rpc.some(x=>x.method==='grant.grant')
        &&document.querySelector('#settings-kb-item-create').disabled;
    })()""")
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;return true;")
    for access in ['read', 'write']:
        ui.click('#settings-kb-grant-' + access)
        ui.check('archived merge explicit ' + access + ' Grant', "window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.result?.grants?.some(g=>g.scope===" + json.dumps(access) + "))&&!document.querySelector('#settings-kb-grant-write').disabled")
    # Re-reading authorization can invalidate drafts; the source choice is always explicit.
    if not ui.js("return document.querySelector('#settings-kb-merge-source-enable').checked;"):
        ui.click('#settings-kb-merge-source-enable')
    ui.click('#settings-kb-merge-preview')
    ui.check('archived merge authorized preview ready', "!document.querySelector('#settings-kb-merge-plan').disabled")
    ui.click('#settings-kb-merge-plan')
    ui.check('archived merge frozen plan ready', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).at(-1);
      return c?.params.allow_archived_source===true&&c.result.job.status==='planned'
        &&c.result.job.selection.source_policy.kb_archived===true&&!document.querySelector('#settings-kb-merge-apply').disabled
        &&document.querySelector('#settings-kb-merge-apply').textContent.includes('保留来源归档状态');
    })()""")
    base.require(archived_fixture_snapshot(workspace, item, proposal) == before, 'planning changed source or target')
    report['checks'].append('archived plan changes neither source nor target records')
    ui.js("document.querySelector('#settings-kb-merge-source').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-archived-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=900)
    ui.check('archived merge fits narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1")
    narrow = ui.js('return window.innerWidth;')
    ui.snapshot(output, 'merge-archived-narrow', 438, 900, verify=False, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-merge-apply')
    ui.check('archived merge completes with explicit confirmation', "window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply'&&x.params.confirm===true&&x.result?.job.status==='completed')&&document.querySelector('#settings-kb-merge-apply').disabled")
    after = archived_fixture_snapshot(workspace, item, proposal)
    base.require(after['source'] == before['source'], 'archived merge changed source items proposals lifecycle or controls')
    base.require(len(after['targets']) == 1 and after['targets'][0]['body'] == before['source']['item']['body'], 'archived merge target content mismatch')
    report['checks'].append('archived merge preserves complete source item proposal revision lifecycle and control records')
    ui.click('#settings-kb-merge-preview')
    ui.check('archived merge second preview ready', "!document.querySelector('#settings-kb-merge-plan').disabled")
    ui.click('#settings-kb-merge-plan')
    ui.check('archived merge second plan ready', "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).length===2&&!document.querySelector('#settings-kb-merge-cancel').disabled")
    ui.click('#settings-kb-merge-cancel')
    ui.check('archived merge can cancel without restore', "window.smokeObservations.rpc.some(x=>x.method==='kb.merge.cancel'&&x.result?.job.status==='cancelled')&&document.querySelector('#settings-kb-item-create').disabled")
    base.require(archived_fixture_snapshot(workspace, item, proposal) == after, 'cancel changed source or applied target')
    ui.check('archived merge never restores or resumes execution', "!window.smokeObservations.rpc.some(x=>['kb.scope.restore','workspace.restore','session.resume','session.submit','kb.item.update','kb.proposal.approve'].includes(x.method))&&window.smokeObservations.rpc.filter(x=>x.method==='grant.grant').length===2")
    report['archive_fixture'] = {'source_item': item, 'proposal': proposal, 'target_item': after['targets'][0]['id'],
                                 'source_revision': before['source']['item']['revision'], 'source_archived': True,
                                 'proposal_status': after['source']['proposal']['status'], 'target_count': 1,
                                 'measured_narrow_width': narrow}
    report['stage'] = 'archived source complete'
