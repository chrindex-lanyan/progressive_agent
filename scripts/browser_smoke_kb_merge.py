"""Explicit item mappings through the real Core and browser, using UI-created fixtures."""

import contextlib
import hashlib
import json
import sqlite3
import uuid
from pathlib import Path

import browser_smoke as base


def fixture_snapshot(workspace, item_ids, target):
    workspace = Path(workspace).resolve()
    base.require(workspace.is_relative_to((base.ROOT / 'tmp').resolve())
                 and workspace.name == 'workspace'
                 and workspace.parent.name.startswith('browser-smoke-')
                 and workspace.parent.parent.name.startswith('ui-smoke-webui-'),
                 'mapping fixture workspace ownership mismatch')
    database = workspace / '.state/storage.sqlite3'
    base.require(database.is_file() and database.resolve().is_relative_to(workspace),
                 'mapping fixture database ownership mismatch')
    with contextlib.closing(sqlite3.connect(database.as_uri() + '?mode=ro', uri=True)) as conn:
        conn.row_factory = sqlite3.Row
        items = {}
        item_labels = {}
        for item_id in item_ids:
            row = conn.execute('SELECT * FROM kb_items WHERE id=?', (item_id,)).fetchone()
            base.require(row is not None, 'mapping fixture item missing')
            items[item_id] = dict(row)
            item_labels[item_id] = [r[0] for r in conn.execute('SELECT label FROM kb_item_related_labels WHERE item_id=? ORDER BY label', (item_id,))]
        origins = [row[0] for row in conn.execute(
            "SELECT DISTINCT source_ref FROM kb_merge_units WHERE kind='item' AND target_id=? AND status='applied' ORDER BY source_ref",
            (target,))]
        labels = [row[0] for row in conn.execute('SELECT label FROM kb_item_related_labels WHERE item_id=? ORDER BY label', (target,))]
        jobs = conn.execute('SELECT count(*) FROM kb_merge_jobs').fetchone()[0]
        proposals = {row['id']: dict(row) for row in conn.execute('SELECT * FROM kb_change_proposals ORDER BY id')}
        return {'items': items, 'item_labels': item_labels, 'origins': origins, 'labels': labels, 'jobs': jobs,
                'proposals': proposals, 'item_count': conn.execute('SELECT count(*) FROM kb_items').fetchone()[0]}


def exercise_kb_merge(ui, endpoint, token, workspace, output, report, observe):
    report['boundaries'] = {'provider': 'none', 'real_provider_calls': 0,
                            'fixture': 'UI-created source items; public API pending edits; read-only owned SQLite assertions',
                            'old_core_browser': False}
    report['stage'] = 'explicit mapping: fixture setup'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('mapping login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('mapping login ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', 'Explicit mapping acceptance')
    ui.click('#create-session-btn')
    ui.check('mapping session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('mapping KB ready', "!document.querySelector('#settings-kb-category-create').disabled")

    def replace_input(selector, value):
        ui.js("const e=document.querySelector(arguments[0]);e.value='';e.dispatchEvent(new Event('input',{bubbles:true}));return true;", selector)
        ui.type(selector, value)

    def create_category():
        ui.js("document.querySelector('#settings-kb-categories-details').open=true;return true;")
        replace_input('#settings-kb-category-name', 'Mapping fixture')
        before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.category.create'&&x.result).length;")
        ui.click('#settings-kb-category-create')
        base.wait_for('mapping fixture category', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.category.create'&&x.result).length>" + str(before)
            + "&&!document.querySelector('#settings-kb-category-create').disabled;"))
        return ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.category.create'&&x.result).at(-1).result.category.id;")

    def create_item(category, title, body, labels='', status='active'):
        ui.select('#settings-kb-item-category', category)
        ui.select('#settings-kb-item-status', status)
        replace_input('#settings-kb-item-title', title)
        replace_input('#settings-kb-item-body', body)
        replace_input('#settings-kb-item-labels', labels)
        for field in ('process', 'structure', 'relation'):
            replace_input('#settings-kb-item-' + field, 'mapping fixture ' + field)
        ui.click('#settings-kb-item-create')
        base.wait_for('mapping fixture item ready', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.create'&&x.result?.item.title==="
            + json.dumps(title) + ")&&!document.querySelector('#settings-kb-item-create').disabled;"))
        return ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).at(-1).result.item.id;")

    category = create_category()
    body_a = '<script>window.mappingInjected=true</script> ' + '界🙂 mapped source ' * 100
    page_labels = ['page-' + str(n).zfill(2) for n in range(21)]
    expected_labels = page_labels + ['shared', 'source-only', 'target-only']
    source_a = create_item(category, 'Mapping source Alpha', body_a, ','.join(['SHARED', 'source-only'] + page_labels))
    source_b = create_item(category, 'Mapping source Beta', 'Second source body', 'Shared')
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;return true;")
    ui.click('#settings-kb-merge-explicit-enable')
    ui.check('explicit mode without read Grant cannot read targets or fall back to source-only preview', """(() => {
      return document.querySelector('#settings-kb-merge-explicit-enable').checked
        &&document.querySelector('#settings-kb-merge-target-read').disabled
        &&document.querySelector('#settings-kb-merge-preview').disabled
        &&!window.smokeObservations.rpc.some(x=>x.method==='grant.grant'||x.method==='kb.merge.preview');
    })()""")
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;return true;")
    ui.click('#settings-kb-grant-read')
    ui.check('mapping read Grant explicitly created', "window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.result?.grants?.some(g=>g.scope==='read'))&&!document.querySelector('#settings-kb-grant-write').disabled")
    read_grant = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result).flatMap(x=>x.result.grants).find(g=>g.scope==='read').grant_id;")
    ui.click('#settings-kb-grant-write')
    ui.check('mapping write Grant explicitly created', "window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.result?.grants?.some(g=>g.scope==='write'))&&!document.querySelector('#settings-kb-grant-write').disabled")
    ui.select('#settings-kb-scope', 'global')
    base.wait_for('mapping global scope ready', lambda: ui.js("return document.querySelector('#settings-kb-scope').value==='global'&&!document.querySelector('#settings-kb-category-create').disabled;"))
    target = create_item(create_category(), 'Independent global target', 'Original global body', 'shared,target-only')
    ui.select('#settings-kb-scope', 'workspace')
    base.wait_for('mapping source scope ready', lambda: ui.js("return document.querySelector('#settings-kb-scope').value==='workspace'&&!document.querySelector('#settings-kb-refresh').disabled&&document.querySelector('#settings-kb-items').textContent.includes('Mapping source Alpha');"))
    before = fixture_snapshot(workspace, [source_a, source_b, target], target)
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;return true;")
    ui.click('#settings-kb-merge-explicit-enable')

    def choose(source, revision):
        ui.click('#settings-kb-merge-target-read')
        base.wait_for('mapping target metadata ready', lambda: ui.js(
            "return !document.querySelector('#settings-kb-merge-target-read').disabled&&Array.from(document.querySelector('#settings-kb-merge-target-choice').options).some(x=>x.value===" + json.dumps(target) + ');'))
        ui.select('#settings-kb-merge-source-choice', source)
        ui.select('#settings-kb-merge-target-choice', target)
        ui.click('#settings-kb-merge-map-add')
        ui.check('mapping selected target revision ' + str(revision),
                 "document.querySelectorAll('#settings-kb-merge-explicit-rows button').length===1"
                 "&&document.querySelector('#settings-kb-merge-explicit-rows').textContent.includes('目标版本 " + str(revision) + "')"
                 "&&!document.querySelector('#settings-kb-merge-preview').disabled")

    choose(source_a, 1)
    ui.click('#settings-kb-merge-preview')
    ui.check('mapping preview binds exact source target and full-body fingerprint', """(() => {
      const call=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).at(-1);
      const row=call?.result.target_changes?.[0];const body=row?.replacements.find(x=>x.field==='body');
      return call?.params.item_ids?.length===1&&call.params.item_ids[0]===SOURCE
        &&call.params.item_mappings?.[0]?.target_item_id===TARGET&&row?.expected_target_revision===1
        &&body?.after.truncated&&body.after.bytes===SIZE&&body.after.sha256===SHA
        &&new TextEncoder().encode(body.after.excerpt).length<=128
        &&!document.querySelector('#settings-kb-merge-target-changes').hidden
        &&!document.querySelector('#settings-kb-merge-plan').disabled&&!window.mappingInjected
        &&!document.querySelector('#settings-kb-merge-target-change-rows script');
    })()""".replace('SOURCE', json.dumps(source_a)).replace('TARGET', json.dumps(target))
             .replace('SIZE', str(len(body_a.encode('utf-8')))).replace('SHA', json.dumps(hashlib.sha256(body_a.encode('utf-8')).hexdigest())))
    ui.check('mapping collection details distinguish added shared and retained labels', """(() => {
      const c=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).at(-1).result.target_changes[0].collection_changes;
      const labels=c?.related_labels;return c?.version===1&&labels.total===24&&labels.truncated&&labels.entries.length===20
        &&labels.counts.add===22&&labels.counts.unchanged===1&&labels.counts.retain===1
        &&!window.smokeObservations.rpc.some(x=>x.method==='kb.merge.collection.query')
        &&document.querySelector('#settings-kb-merge-target-change-rows').textContent.includes('生成并保存计划后')
        &&document.querySelectorAll('.settings-kb-merge-collection').length===4
        &&document.querySelector('#settings-kb-merge-target-change-rows').textContent.includes('保留目标内容');
    })()""")
    ui.js("document.querySelector('#settings-kb-merge-target-changes').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-explicit-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=900)
    ui.check('mapping field changes fit narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1")
    ui.snapshot(output, 'merge-explicit-narrow', 438, 900, verify=False, follow_bottom=False)
    narrow = ui.js('return window.innerWidth;')
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.js("const e=document.querySelectorAll('.settings-kb-merge-collection')[1];e.open=true;e.scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-collections-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('mapping collection details fit narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1")
    ui.snapshot(output, 'merge-collections-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)

    page_read = '[data-merge-collection-action="read"][data-merge-collection="related_labels"]'
    page_next = '[data-merge-collection-action="next"][data-merge-collection="related_labels"]'

    def read_saved_page(revision, first=False):
        ui.js("const e=document.querySelector('.settings-kb-merge-collection[data-collection=related_labels]');e.open=true;e.scrollIntoView({block:'start'});return true;")
        ui.click(page_read)
        ui.check('mapping saved collection first page at version ' + str(revision), """(() => {
          const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.collection.query'&&x.result).at(-1);
          const job=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).at(-1).result.job;
          return p?.result.offset===0&&p.result.entries.length===20&&p.result.total===24&&p.result.next_offset===20
            &&p.params.expected_details_digest===job.collection_details.digest&&p.result.job_id===job.id
            &&p.result.plan_digest===job.plan_digest&&!document.querySelector('[data-merge-collection-action=next]').disabled;
        })()""")
        ui.click(page_next)
        ui.check('mapping saved collection last page at version ' + str(revision), """(() => {
          const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.collection.query'&&x.result).at(-1).result;
          return p.offset===20&&p.entries.length===4&&p.next_offset===null
            &&document.querySelector('[data-merge-collection-action=next]').disabled
            &&document.querySelector('#settings-kb-merge-target-change-rows').textContent.includes('当前 21–24 项');
        })()""")
        if first:
            ui.snapshot(output, 'merge-collection-pages-desktop', 1440, 1000, follow_bottom=False)
            ui.driver.set_window_rect(width=438, height=920)
            ui.check('mapping complete collection page fits narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+1')
            ui.snapshot(output, 'merge-collection-pages-narrow', 438, 920, follow_bottom=False)
            ui.driver.set_window_rect(width=1440, height=1000)

    def plan_apply(source, revision, expected_jobs):
        ui.click('#settings-kb-merge-plan')
        ui.check('mapping plan retains selected identity at version ' + str(revision), """(() => {
          const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).at(-1)?.result;
          return p?.job.status==='planned'&&p.units[0].source_ref===SOURCE&&p.units[0].target_id===TARGET
            &&p.units[0].action==='update'&&p.units[0].base_target_revision===REV
            &&p.job.target_changes[0].expected_target_revision===REV
            &&!document.querySelector('#settings-kb-merge-apply').disabled;
        })()""".replace('SOURCE', json.dumps(source)).replace('TARGET', json.dumps(target)).replace('REV', str(revision)))
        read_saved_page(revision, first=revision == 1)
        planned = fixture_snapshot(workspace, [source_a, source_b, target], target)
        base.require(planned['items'][target]['revision'] == revision, 'planning wrote the target')
        report['checks'].append('mapping plan does not modify target at revision ' + str(revision))
        ui.click('#settings-kb-merge-apply')
        ui.check('mapping apply completed at target version ' + str(revision + 1), """(() => {
          const a=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply'&&x.result).at(-1);
          return a?.params.confirm===true&&a.result.job.status==='completed'
            &&a.result.job.units[0].target_id===TARGET&&a.result.job.units[0].applied_revision===REV
            &&document.querySelector('#settings-kb-merge-apply').disabled;
        })()""".replace('TARGET', json.dumps(target)).replace('REV', str(revision + 1)))
        actual = fixture_snapshot(workspace, [source_a, source_b, target], target)
        base.require(actual['items'][source_a] == before['items'][source_a]
                     and actual['items'][source_b] == before['items'][source_b]
                     and all(actual['item_labels'][s] == before['item_labels'][s] for s in [source_a, source_b]), 'merge modified a source item or labels')
        base.require(actual['items'][target]['revision'] == revision + 1
                     and actual['items'][target]['body'] == actual['items'][source]['body']
                     and actual['labels'] == expected_labels and actual['jobs'] == expected_jobs,
                     'mapped target identity, content, independent label or job count differs')
        report['checks'].append('mapping preserves source rows and target-only labels at version ' + str(revision + 1))
        ui.js("document.querySelector('.settings-kb-merge-collection[data-collection=related_labels]').open=true;return true;")
        ui.click(page_read)
        ui.check('mapping completed job keeps creation-time collection counts at version ' + str(revision), """(() => {
          const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.collection.query'&&x.result).at(-1).result;
          const job=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply'&&x.result).at(-1).result.job;
          return p.offset===0&&p.job_id===job.id&&JSON.stringify(p.counts)===JSON.stringify(job.target_changes[0].collection_changes.related_labels.counts)
            &&p.details_digest===job.collection_details.digest;
        })()""")
        return actual

    plan_apply(source_a, 1, 1)
    ui.click('#settings-kb-merge-preview')
    ui.check('mapping stale selected version is rejected without an automatic new target or revision refresh',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview').at(-1)?.error?.data?.code==='kb_merge_mapping_revision_mismatch'"
             "&&document.querySelector('#settings-kb-merge-plan').disabled"
             "&&document.querySelector('#settings-kb-merge-explicit-rows').textContent.includes('目标版本 1')")
    base.require(fixture_snapshot(workspace, [target], target)['jobs'] == 1, 'stale preview persisted a job')
    ui.click('#settings-kb-merge-explicit-rows button')
    choose(source_b, 2)
    ui.click('#settings-kb-merge-preview')
    ui.check('mapping second origin preview is available', "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).at(-1)?.result.target_changes?.[0]?.expected_target_revision===2&&!document.querySelector('#settings-kb-merge-plan').disabled")
    actual = plan_apply(source_b, 2, 2)
    base.require(actual['origins'] == sorted([source_a, source_b]), 'both source origins must remain recorded')
    report['checks'].append('two separate explicit merges retain both origins for the same target UUID')

    report['stage'] = 'primary group: two origins into one existing target'
    ui.click('#settings-kb-merge-groups-enable')
    ui.check('group mode clears prior single mapping', "document.querySelector('#settings-kb-merge-groups-enable').checked&&document.querySelector('#settings-kb-merge-explicit-rows').querySelectorAll('button').length===0")
    ui.click('#settings-kb-merge-target-read')
    base.wait_for('group target metadata ready', lambda: ui.js("return !document.querySelector('#settings-kb-merge-target-read').disabled&&Array.from(document.querySelector('#settings-kb-merge-target-choice').options).some(x=>x.value===" + json.dumps(target) + ');'))
    for source in [source_a, source_b]:
        ui.select('#settings-kb-merge-source-choice', source)
        ui.select('#settings-kb-merge-target-choice', target)
        ui.click('#settings-kb-merge-map-add')
    ui.check('group with two origins cannot preview without an explicit primary', "document.querySelectorAll('[data-merge-primary-source]').length===2&&document.querySelector('#settings-kb-merge-preview').disabled")
    ui.click('[data-merge-primary-source="' + source_a + '"]')
    ui.check('group primary enables preview without writing', "!document.querySelector('#settings-kb-merge-preview').disabled&&document.querySelector('#settings-kb-merge-explicit-rows').textContent.includes('主来源：')")
    ui.js("document.querySelector('#settings-kb-merge-groups').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-primary-groups-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('group primary controls fit narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+1')
    ui.snapshot(output, 'merge-primary-groups-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-merge-preview')
    ui.check('group preview binds primary all sources and one target summary', """(() => {
      const call=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).at(-1);
      const group=call?.params.item_groups?.[0],rows=call?.result.target_changes;
      return group?.primary_source_item_id===PRIMARY&&group.target_item_id===TARGET&&group.expected_target_revision===3
        &&group.source_item_ids.length===2&&rows?.length===1&&rows[0].group_sources.length===2
        &&rows[0].source_item_id===PRIMARY&&rows[0].collection_changes.related_labels.total===24
        &&!document.querySelector('#settings-kb-merge-plan').disabled;
    })()""".replace('PRIMARY', json.dumps(source_a)).replace('TARGET', json.dumps(target)))
    ui.click('#settings-kb-merge-plan')
    ui.check('group plan preserves both origin units for one target revision', """(() => {
      const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).at(-1)?.result;
      return p?.job.selection.update.item_groups?.length===1&&p.units.length===2
        &&p.units.every(x=>x.action==='update'&&x.target_id===TARGET&&x.base_target_revision===3)
        &&!document.querySelector('#settings-kb-merge-apply').disabled;
    })()""".replace('TARGET', json.dumps(target)))
    read_saved_page(3)
    base.require(fixture_snapshot(workspace, [target], target)['items'][target]['revision'] == 3, 'group planning modified target')
    ui.click('#settings-kb-merge-apply')
    ui.check('group apply records one new target revision for both origins', """(() => {
      const a=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply'&&x.result).at(-1)?.result.job;
      return a?.selection.update.item_groups?.length===1&&a.status==='completed'&&a.units.length===2
        &&a.units.every(x=>x.status==='applied'&&x.applied_revision===4&&x.target_id===TARGET)
        &&document.querySelector('#settings-kb-merge-apply').disabled;
    })()""".replace('TARGET', json.dumps(target)))
    actual = fixture_snapshot(workspace, [source_a, source_b, target], target)
    base.require(actual['items'][target]['revision'] == 4 and actual['items'][target]['body'] == body_a
                 and actual['labels'] == expected_labels and actual['origins'] == sorted([source_a, source_b])
                 and actual['jobs'] == 3 and all(actual['items'][s] == before['items'][s]
                                               and actual['item_labels'][s] == before['item_labels'][s] for s in [source_a, source_b]),
                 'group primary, one revision, unions, provenance or unchanged sources differ')
    report['checks'].append('same-batch group writes primary body once and retains all collections and origins')
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;return true;")
    ui.select('#settings-kb-grant-select', read_grant)
    ui.click('#settings-kb-grant-revoke')
    ui.check('mapping revoke clears target choices and field changes while retaining explicit mode',
             "document.querySelector('#settings-kb-merge-explicit-enable').checked"
             "&&document.querySelector('#settings-kb-merge-groups-enable').checked"
             "&&document.querySelector('#settings-kb-merge-preview').disabled"
             "&&document.querySelector('#settings-kb-merge-target-changes').hidden"
             "&&document.querySelectorAll('#settings-kb-merge-explicit-rows button').length===0"
             "&&document.querySelector('#settings-kb-merge-target-choice').options.length===1")
    ui.check('mapping flow uses only explicit grants and no model or direct item update',
             "window.smokeObservations.rpc.filter(x=>x.method==='grant.grant').length===2"
             "&&!window.smokeObservations.rpc.some(x=>['session.submit','session.resume','kb.item.update','kb.proposal.create'].includes(x.method))")
    report['stage'] = 'candidate sources: explicit selection and read-only preview'
    candidate_body = '<script>window.candidateInjected=true</script> ' + '候选正文界🙂 ' * 1100
    draft = create_item(category, 'Candidate draft', candidate_body, status='draft')
    ui.select('#settings-kb-item-filter', source_a)
    base.wait_for('candidate proposal source selected', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).at(-1)?.result.item.id==="
        + json.dumps(source_a) + "&&document.querySelector('#settings-kb-item-body').value===" + json.dumps(body_a) + ";"))
    replace_input('#settings-kb-item-body', 'Candidate proposal replacement')
    ui.js("document.querySelector('#settings-kb-review-details').open=true;return true;")
    replace_input('#settings-kb-proposal-reason', 'Candidate selection does not approve')
    ui.click('#settings-kb-proposal-create')
    ui.check('candidate pending source created without publishing',
             "window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result?.proposal.status==='pending_review')"
             "&&document.querySelector('#settings-kb-proposal-reason').value===''")
    proposal = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result).at(-1).result.proposal.id;")
    candidate_before = fixture_snapshot(workspace, [source_a, source_b, target, draft], target)
    candidate_rpc_start = ui.js("return window.smokeObservations.rpc.length;")
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;const e=document.querySelector('#settings-kb-merge-candidates');e.open=true;e.scrollIntoView({block:'start'});return true;")
    ui.check('candidate reads are optional capabilities and no candidate is selected automatically', """(() => {
      const caps=window.smokeObservations.rpc.filter(x=>x.method==='system.info'&&x.result).at(-1)?.result.capabilities;
      return caps?.includes('kb.merge.candidate.list')&&caps.includes('kb.merge.candidate.preview')&&caps.includes('kb.merge.candidate.content')
        &&document.querySelector('#settings-kb-merge-candidate-preview').disabled
        &&!window.smokeObservations.rpc.some(x=>x.method.startsWith('kb.merge.candidate.'));
    })()""")
    ui.click('#settings-kb-merge-candidate-read')
    ui.check('candidate draft inventory excludes active sources', """(() => {
      const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.list'&&x.result).at(-1)?.result;
      return p?.kind==='draft'&&p.total===1&&p.candidates[0].id===DRAFT&&p.candidates[0].status==='draft'
        &&!document.querySelector('#settings-kb-merge-candidate-read').disabled;
    })()""".replace('DRAFT', json.dumps(draft)))
    ui.click('[data-merge-candidate-kind="draft"][data-merge-candidate-id="' + draft + '"]')
    ui.select('#settings-kb-merge-candidate-kind', 'proposal')
    ui.click('#settings-kb-merge-candidate-read')
    ui.check('candidate proposal inventory retains only pending sources',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.list'&&x.result).at(-1)?.result.candidates[0]?.id==="
             + json.dumps(proposal) + "&&!document.querySelector('#settings-kb-merge-candidate-read').disabled")
    ui.click('[data-merge-candidate-kind="proposal"][data-merge-candidate-id="' + proposal + '"]')
    ui.click('#settings-kb-merge-candidate-preview')
    ui.check('candidate preview binds both selections and keeps review separate', """(() => {
      const p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.preview'&&x.result).at(-1);
      return p?.params.candidates.length===2&&p.result.read_only===true&&p.result.requires_review===true
        &&p.result.candidates.some(x=>x.id===DRAFT&&x.status==='draft'&&x.fields.body.truncated)
        &&p.result.candidates.some(x=>x.id===PROPOSAL&&x.status==='pending_review'&&x.representation==='proposal_patch')
        &&p.result.excluded.active_items===2&&p.result.excluded.draft_items===0&&p.result.excluded.pending_proposals===0
        &&document.querySelector('#settings-kb-merge-candidate-result').hidden===false
        &&window.candidateInjected!==true;
    })()""".replace('DRAFT', json.dumps(draft)).replace('PROPOSAL', json.dumps(proposal)))
    ui.js("const d=document.querySelector('[data-merge-candidate-field=body]');d.open=true;d.scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidates-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('candidate snapshots fit the narrow viewport without executing source markup',
             "document.documentElement.scrollWidth<=window.innerWidth+1&&window.candidateInjected!==true"
             "&&!document.querySelector('#settings-kb-merge-candidate-result script')")
    ui.snapshot(output, 'merge-candidates-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;return true;")
    before_refresh = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='grant.list'&&x.result).length;")
    ui.click('#settings-kb-grants-refresh')
    ui.check('candidate field disclosure survives unchanged grant refresh',
             "window.smokeObservations.rpc.filter(x=>x.method==='grant.list'&&x.result).length>" + str(before_refresh)
             + "&&!document.querySelector('#settings-kb-grants-refresh').disabled&&document.querySelector('[data-merge-candidate-field=body]').open")
    ui.click('[data-merge-candidate-content-field="body"][data-merge-candidate-id="' + draft + '"]')
    ui.check('candidate original first page binds the selected source and field fingerprint', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.content'&&x.result).at(-1);
      const source=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.preview'&&x.result).at(-1)?.result;
      const row=source?.candidates.find(r=>r.kind==='draft');
      return x?.params.expected_source_digest===row?.source_digest&&x.params.candidate.id===row.id
        &&x.params.fingerprint.sha256===row.fields.body.sha256&&x.result.offset===0&&x.result.limit===16384
        &&x.result.eof===false&&x.result.read_only===true&&x.result.requires_review===true
        &&!document.querySelector('#settings-kb-merge-candidate-content').hidden
        &&document.querySelector('#settings-kb-merge-candidate-content-text').textContent===x.result.text
        &&document.querySelector('#settings-kb-merge-candidate-content-prev').disabled
        &&!document.querySelector('#settings-kb-merge-candidate-content-next').disabled;
    })()""")
    first_part = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.content'&&x.result).at(-1).result;")
    ui.click('#settings-kb-merge-candidate-content-next')
    ui.check('candidate original next page reaches the exact UTF-8 end',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.content'&&x.result).at(-1)?.result.offset==="
             + str(first_part['next_offset']) + "&&document.querySelector('#settings-kb-merge-candidate-content-next').disabled"
             "&&!document.querySelector('#settings-kb-merge-candidate-content-prev').disabled")
    last_part = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.content'&&x.result).at(-1).result;")
    base.require(last_part['eof'] and first_part['text'] + last_part['text'] == candidate_body,
                 'candidate original pages did not reconstruct the complete body')
    base.require(first_part['fingerprint']['sha256'] == hashlib.sha256(candidate_body.encode()).hexdigest(),
                 'candidate original field fingerprint did not cover the complete body')
    report['checks'].append('candidate original UTF-8 pages reconstruct the complete source and SHA-256')
    ui.click('#settings-kb-merge-candidate-content-prev')
    ui.check('candidate original previous page restores the first fragment',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.content'&&x.result).at(-1)?.result.offset===0"
             "&&!document.querySelector('#settings-kb-merge-candidate-content-next').disabled")
    ui.js("document.querySelector('#settings-kb-merge-candidate-content').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-content-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('candidate original content fits narrow viewport as literal text',
             "document.documentElement.scrollWidth<=window.innerWidth+1&&window.candidateInjected!==true"
             "&&!document.querySelector('#settings-kb-merge-candidate-content-text script')")
    ui.snapshot(output, 'merge-candidate-content-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    before_refresh = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='grant.list'&&x.result).length;")
    ui.click('#settings-kb-grants-refresh')
    ui.check('candidate original page survives unchanged grant refresh',
             "window.smokeObservations.rpc.filter(x=>x.method==='grant.list'&&x.result).length>" + str(before_refresh)
             + "&&!document.querySelector('#settings-kb-grants-refresh').disabled&&document.querySelector('#settings-kb-merge-candidate-content-text').textContent==="
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.content'&&x.result).at(-1).result.text")
    base.require(fixture_snapshot(workspace, [source_a, source_b, target, draft], target) == candidate_before,
                 'candidate reads modified sources, proposals, targets or merge jobs')
    report['checks'].append('candidate preview preserves every source row proposal status target and job')
    ui.check('candidate reads never approve publish merge grant or call a model', """(() => {
      const calls=window.smokeObservations.rpc.slice(START);
      return !calls.some(x=>['kb.proposal.approve','kb.proposal.reject','kb.item.update','kb.item.create',
        'kb.merge.plan','kb.merge.apply','grant.grant','session.submit','session.resume'].includes(x.method));
    })()""".replace('START', str(candidate_rpc_start)))
    ui.js("document.querySelector('#settings-kb-merge-candidates').scrollIntoView({block:'start'});return true;")
    ui.click('[data-merge-candidate-kind="proposal"][data-merge-candidate-id="' + proposal + '"]')
    ui.check('candidate selection changes clear the old preview',
             "document.querySelector('#settings-kb-merge-candidate-result').hidden&&!document.querySelector('#settings-kb-merge-candidate-result').textContent"
             "&&document.querySelector('#settings-kb-merge-candidate-content').hidden&&!document.querySelector('#settings-kb-merge-candidate-content-text').textContent")
    report['stage'] = 'candidate target plans: save, reload and cancel without applying'
    ui.check('candidate target planning requires explicit global read authorization',
             "document.querySelector('#settings-kb-merge-candidate-plan').disabled")
    ui.click('#settings-kb-grant-read')
    ui.check('candidate target read Grant explicitly restored',
             "window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result).length===3"
             "&&!document.querySelector('#settings-kb-grant-read').disabled")
    ui.select('#settings-kb-merge-candidate-kind', 'draft')
    ui.click('#settings-kb-merge-candidate-read')
    ui.check('candidate plan draft list explicitly reloaded',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.list'&&x.result).at(-1)?.result.kind==='draft'"
             "&&!document.querySelector('#settings-kb-merge-candidate-read').disabled")
    draft_choice = '[data-merge-candidate-kind="draft"][data-merge-candidate-id="' + draft + '"]'
    if not ui.js("return document.querySelector(arguments[0]).checked;", draft_choice):
        ui.click(draft_choice)
    ui.select('#settings-kb-merge-candidate-kind', 'proposal')
    ui.click('#settings-kb-merge-candidate-read')
    ui.check('candidate plan proposal list explicitly reloaded',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.list'&&x.result).at(-1)?.result.kind==='proposal'"
             "&&!document.querySelector('#settings-kb-merge-candidate-read').disabled")
    ui.click('[data-merge-candidate-kind="proposal"][data-merge-candidate-id="' + proposal + '"]')
    ui.click('#settings-kb-merge-candidate-preview')
    ui.check('candidate target plan uses a newly inspected mixed selection',
             "!document.querySelector('#settings-kb-merge-candidate-plan').disabled"
             "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.preview'&&x.result).at(-1)?.result.candidates.length===2")
    plan_start = ui.js("return window.smokeObservations.rpc.length;")
    ui.click('#settings-kb-merge-candidate-plan')
    ui.check('candidate target plan freezes independent review and keeps active apply unavailable', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1);
      const j=x?.result.job,p=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.preview'&&x.result).at(-1)?.result;
      return j?.status==='planned'&&j.candidate_review.status==='pending_review'&&j.candidate_review.active_apply_allowed===false
        &&x.params.operation_id&&x.params.expected_preview_digest===p.preview_digest&&j.selection.active_only===false
        &&j.selection.candidate_source.origins.length===2&&j.candidate_review.projections.length===2
        &&document.querySelector('#settings-kb-merge-apply').hidden&&!document.querySelector('#settings-kb-merge-cancel').disabled
        &&!document.querySelector('#settings-kb-merge-candidate-review').hidden;
    })()""")
    saved = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1).result;")
    projected = {row['source_ref']: row['fields'] for row in saved['job']['candidate_review']['projections']}
    base.require(projected[draft]['body']['sha256'] == hashlib.sha256(candidate_body.encode()).hexdigest()
                 and projected[source_a]['body']['excerpt'] == 'Candidate proposal replacement',
                 'candidate plan did not materialize the draft and proposal patch')
    after_plan = fixture_snapshot(workspace, [source_a, source_b, target, draft], target)
    base.require(after_plan == {**candidate_before, 'jobs': candidate_before['jobs'] + 1},
                 'candidate target plan changed source proposal or target business data')
    report['checks'].append('candidate target plan materializes patch and changes only the saved plan')
    ui.js("const e=document.querySelector('[data-candidate-plan-field=body]');e.open=true;e.scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-plan-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('saved candidate plan fits narrow viewport and renders source markup literally',
             "document.documentElement.scrollWidth<=window.innerWidth+1&&window.candidateInjected!==true"
             "&&!document.querySelector('#settings-kb-merge-candidate-review-fields script')")
    ui.snapshot(output, 'merge-candidate-plan-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    candidate_target = next(unit['target_id'] for unit in saved['units']
                            if unit['kind'] == 'item' and unit['source_ref'] == draft)
    ui.check('candidate target content waits for explicit review',
             "!window.smokeObservations.rpc.some(x=>x.method==='kb.merge.candidate.review')"
             "&&!document.querySelector('#settings-kb-merge-target-review').hidden")
    ui.click('[data-candidate-review-target="' + candidate_target + '"]')
    ui.check('candidate target review matches the saved job source and target identities', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1);
      const j=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1).result.job;
      return x?.result.job_id===j.id&&x.result.plan_digest===j.plan_digest&&x.result.source_digest===j.source_digest
        &&x.result.target_digest===j.target_digest&&x.result.target_item_id===TARGET&&x.result.primary_source_item_id===SOURCE
        &&x.result.read_only===true&&x.result.requires_review===true
        &&!window.smokeObservations.rpc.some(x=>x.method==='kb.merge.candidate.review.content');
    })()""".replace('TARGET', json.dumps(candidate_target)).replace('SOURCE', json.dumps(draft)))
    ui.js("document.querySelector('[data-candidate-target-field=body]').open=true;return true;")
    ui.click('[data-candidate-target-read=body]')
    ui.check('candidate target first fragment is explicitly bound and rendered literally', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1);
      const r=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1).result;
      return x?.params.expected_review_digest===r.review_digest&&x.params.review.target_item_id===r.target_item_id
        &&x.result.fingerprint.sha256===r.fields.body.sha256&&x.result.offset===0&&x.result.eof===false
        &&document.querySelector('#settings-kb-merge-target-review-text').textContent===x.result.text
        &&document.querySelector('#settings-kb-merge-target-review-prev').disabled
        &&!document.querySelector('#settings-kb-merge-target-review-next').disabled;
    })()""")
    target_first = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result;")
    ui.click('#settings-kb-merge-target-review-next')
    ui.check('candidate target next fragment reaches the exact UTF-8 end',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1)?.result.offset==="
             + str(target_first['next_offset']) + "&&document.querySelector('#settings-kb-merge-target-review-next').disabled"
             "&&!document.querySelector('#settings-kb-merge-target-review-prev').disabled")
    target_last = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result;")
    base.require(target_last['eof'] and target_first['text'] + target_last['text'] == candidate_body
                 and target_first['fingerprint']['sha256'] == hashlib.sha256(candidate_body.encode()).hexdigest(),
                 'complete target fragments or fingerprint differ from the frozen plan')
    report['checks'].append('complete candidate target body matches all UTF-8 bytes and SHA-256')
    ui.click('#settings-kb-merge-target-review-prev')
    ui.check('candidate target previous page restores the first fragment',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1)?.result.offset===0"
             "&&!document.querySelector('#settings-kb-merge-target-review-next').disabled")
    before_review_refresh = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='grant.list'&&x.result).length;")
    ui.click('#settings-kb-grants-refresh')
    ui.check('candidate target content survives unchanged grant refresh',
             "window.smokeObservations.rpc.filter(x=>x.method==='grant.list'&&x.result).length>" + str(before_review_refresh)
             + "&&!document.querySelector('#settings-kb-grants-refresh').disabled"
             "&&document.querySelector('#settings-kb-merge-target-review-text').textContent==="
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result.text")
    ui.navigate_panel('#settings-kb-merge-target-review-content')
    ui.check('candidate target content is visible in the active merge tab',
             "document.querySelector('#settings-kb-merge-details').dataset.tabActive==='true'"
             "&&document.querySelector('#settings-kb-merge-target-review-text').getClientRects().length>0")
    ui.js("document.querySelector('#settings-kb-merge-target-review-content').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-target-content-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('candidate target content fits narrow viewport without interpreting markup',
             "document.querySelector('#settings-kb-merge-target-review-text').getClientRects().length>0"
             "&&document.documentElement.scrollWidth<=window.innerWidth+1&&window.candidateInjected!==true"
             "&&!document.querySelector('#settings-kb-merge-target-review-text script')")
    ui.snapshot(output, 'merge-candidate-target-content-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-merge-refresh-job')
    ui.check('saved candidate target plan reloads the same frozen origins and fields',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).at(-1)?.result.job.id==="
             + json.dumps(saved['job']['id']) + "&&document.querySelector('#settings-kb-merge-apply').hidden"
             "&&!document.querySelector('#settings-kb-merge-refresh-job').disabled"
             "&&document.querySelector('#settings-kb-merge-candidate-review-fields').textContent.includes('Candidate proposal replacement')")
    ui.click('#settings-kb-merge-cancel')
    ui.check('candidate target plan can be cancelled without applying any unit',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.cancel'&&x.result).at(-1)?.result.job.status==='cancelled'"
             "&&document.querySelector('#settings-kb-merge-cancel').disabled&&document.querySelector('#settings-kb-merge-apply').hidden")
    ui.check('candidate target plan flow never approves sources or applies targets',
             "!window.smokeObservations.rpc.slice(" + str(plan_start) + ").some(x=>['kb.merge.apply','kb.proposal.approve','kb.proposal.reject',"
             "'kb.item.update','kb.item.create','session.submit','session.resume'].includes(x.method))")
    base.require(fixture_snapshot(workspace, [source_a, source_b, target, draft], target) == after_plan,
                 'candidate plan reload or cancel changed source proposal or target business data')
    report['candidate_plan_fixture'] = {'job_id': saved['job']['id'], 'source_unchanged': True,
                                      'target_unchanged': True, 'source_kinds': ['draft', 'proposal'],
                                      'complete_target_bytes': len(candidate_body.encode()), 'target_content_pages': 2,
                                      'target_content_sha256': hashlib.sha256(candidate_body.encode()).hexdigest(),
                                      'status': 'cancelled', 'saved_jobs': after_plan['jobs']}
    ui.select('#settings-kb-merge-candidate-target-mode', 'grouped')
    ui.check('candidate target grouping requires all selected sources before saving',
             "document.querySelector('#settings-kb-merge-candidate-plan').disabled"
             "&&!document.querySelector('#settings-kb-merge-candidate-target-read').disabled")
    ui.click('#settings-kb-merge-candidate-target-read')
    ui.check('candidate targets are read explicitly with current global revisions',
             "!document.querySelector('#settings-kb-merge-candidate-target-read').disabled"
             "&&Array.from(document.querySelector('#settings-kb-merge-candidate-target-choice').options).some(x=>x.value===" + json.dumps(target) + ")")
    for candidate_source in [draft, source_a]:
        ui.select('#settings-kb-merge-candidate-source-choice', candidate_source)
        ui.select('#settings-kb-merge-candidate-target-choice', target)
        ui.click('#settings-kb-merge-candidate-target-add')
    ui.check('candidate group cannot save without an explicit primary source',
             "document.querySelectorAll('#settings-kb-merge-candidate-target-rows li').length===2"
             "&&document.querySelector('#settings-kb-merge-candidate-plan').disabled")
    ui.click('[data-candidate-primary-source="' + source_a + '"]')
    ui.check('candidate group primary enables saving a pending target plan',
             "!document.querySelector('#settings-kb-merge-candidate-plan').disabled"
             "&&document.querySelector('#settings-kb-merge-candidate-target-rows').textContent.includes('主来源：')")
    ui.js("document.querySelector('#settings-kb-merge-candidate-target-rows').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-target-choices-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('candidate target choices fit a narrow viewport and keep source markup literal',
             "document.documentElement.scrollWidth<=window.innerWidth+1"
             "&&!document.querySelector('#settings-kb-merge-candidate-target-rows script')")
    ui.snapshot(output, 'merge-candidate-target-choices-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-merge-candidate-plan')
    ui.check('candidate group saves exact target version primary and both source origins', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1);
      const g=x?.params.item_groups?.[0],j=x?.result.job;
      return g?.target_item_id===TARGET&&g.expected_target_revision===4&&g.primary_source_item_id===PRIMARY
        &&g.source_item_ids.length===2&&g.source_item_ids.includes(DRAFT)&&j.status==='planned'
        &&j.selection.active_only===false&&j.selection.update.item_groups[0].primary_source_item_id===PRIMARY
        &&j.units.filter(u=>u.kind==='item').every(u=>u.target_id===TARGET&&u.base_target_revision===4&&u.action==='update')
        &&document.querySelector('#settings-kb-merge-target-changes').textContent.includes('Candidate proposal replacement')
        &&document.querySelector('#settings-kb-merge-apply').hidden;
    })()""".replace('TARGET', json.dumps(target)).replace('PRIMARY', json.dumps(source_a)).replace('DRAFT', json.dumps(draft)))
    grouped_saved = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1).result;")
    ui.click('[data-candidate-review-target="' + target + '"]')
    ui.check('candidate grouped target review keeps primary body and retained target labels',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1)?.result.fields.body.excerpt==='Candidate proposal replacement'"
             "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1)?.result.source_item_ids.length===2")
    ui.js("document.querySelector('[data-candidate-target-field=related_labels]').open=true;return true;")
    ui.click('[data-candidate-target-read=related_labels]')
    ui.check('candidate grouped target complete collections preserve independent target labels',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1)?.result.field==='related_labels'"
             "&&document.querySelector('#settings-kb-merge-target-review-text').textContent.includes('target-only')")
    ui.click('#settings-kb-merge-cancel')
    ui.check('candidate group cancels without active apply or source approval',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.cancel'&&x.result).at(-1)?.result.job.status==='cancelled'"
             "&&!window.smokeObservations.rpc.slice(" + str(plan_start) + ").some(x=>['kb.merge.apply','kb.proposal.approve','kb.proposal.reject','kb.item.update','kb.item.create'].includes(x.method))")
    grouped_after = fixture_snapshot(workspace, [source_a, source_b, target, draft], target)
    base.require(grouped_after == {**after_plan, 'jobs': after_plan['jobs'] + 1},
                 'candidate group selection or saved review changed source or target business data')
    report['checks'].append('candidate grouping saves one extra job and leaves all source and target business rows unchanged')
    report['candidate_target_selection_fixture'] = {'job_id': grouped_saved['job']['id'], 'target_item_id': target,
        'expected_target_revision': 4, 'primary_source_item_id': source_a, 'source_item_ids': sorted([draft, source_a]),
        'source_unchanged': True, 'target_unchanged': True, 'status': 'cancelled', 'saved_jobs': grouped_after['jobs']}
    report['stage'] = 'candidate target application: explicit confirmation and atomic update'
    before_candidate_apply = ui.js("return window.smokeObservations.rpc.length;")
    ui.click('#settings-kb-merge-candidate-preview')
    ui.check('new candidate preview clears old target choices and confirmations',
             "!document.querySelector('#settings-kb-merge-candidate-preview').disabled"
             "&&document.querySelector('#settings-kb-merge-candidate-target-rows').children.length===0"
             "&&document.querySelector('#settings-kb-merge-candidate-confirmed-targets').children.length===0")
    ui.click('#settings-kb-merge-candidate-target-read')
    base.wait_for('candidate application target metadata', lambda: ui.js(
        "return !document.querySelector('#settings-kb-merge-candidate-target-read').disabled"
        "&&Array.from(document.querySelector('#settings-kb-merge-candidate-target-choice').options).some(x=>x.value===" + json.dumps(target) + ');'))
    for candidate_source in [draft, source_a]:
        ui.select('#settings-kb-merge-candidate-source-choice', candidate_source)
        ui.select('#settings-kb-merge-candidate-target-choice', target)
        ui.click('#settings-kb-merge-candidate-target-add')
    ui.click('[data-candidate-primary-source="' + source_a + '"]')
    ui.click('#settings-kb-merge-candidate-plan')
    ui.check('candidate application starts with no target confirmations',
             "!document.querySelector('#settings-kb-merge-candidate-plan').disabled===false"
             "&&document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('0 / 1')"
             "&&document.querySelector('#settings-kb-merge-candidate-apply').disabled"
             "&&!document.querySelector('#settings-kb-merge-candidate-apply').hidden")
    application_plan = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1).result;")
    ui.click('[data-candidate-review-target="' + target + '"]')
    ui.check('candidate application requires complete collection reading before confirmation',
             "document.querySelector('#settings-kb-merge-target-review-meta').textContent.includes(" + json.dumps(target) + ")"
             "&&document.querySelector('#settings-kb-merge-target-confirm').disabled"
             "&&document.querySelector('#settings-kb-merge-target-read-progress').textContent.includes('确认前请读完')")
    reviewed = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1).result;")
    page_count = 0
    for field, summary in reviewed['fields'].items():
        if not summary['truncated']:
            continue
        ui.js("document.querySelector(arguments[0]).open=true;return true;", '[data-candidate-target-field="' + field + '"]')
        seen = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length;")
        ui.click('[data-candidate-target-read="' + field + '"]')
        chunks = []
        while True:
            base.wait_for('candidate full confirmation field ' + field, lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length>" + str(seen)
                + "&&!document.querySelector('#settings-kb-merge-target-review-first').disabled;"))
            part = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result;")
            base.require(part['field'] == field and part['review_digest'] == reviewed['review_digest'], 'candidate confirmation page identity mismatch')
            chunks.append(part['text'])
            page_count += 1
            seen += 1
            if part['eof']:
                break
            ui.click('#settings-kb-merge-target-review-next')
        complete = ''.join(chunks).encode('utf-8')
        base.require(len(complete) == summary['bytes'] and hashlib.sha256(complete).hexdigest() == summary['sha256'],
                     'candidate confirmation did not read the complete frozen field')
    ui.check('candidate full target reading enables confirmation without applying',
             "!document.querySelector('#settings-kb-merge-target-confirm').disabled"
             "&&document.querySelector('#settings-kb-merge-candidate-apply').disabled"
             "&&!window.smokeObservations.rpc.some(x=>x.method==='kb.merge.candidate.apply')")
    ui.click('#settings-kb-merge-target-confirm')
    ui.check('candidate explicit target confirmation enables final batch application',
             "!document.querySelector('#settings-kb-merge-candidate-apply').disabled"
             "&&document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('1 / 1')"
             "&&!window.smokeObservations.rpc.some(x=>x.method==='kb.merge.candidate.apply')")
    ui.navigate_panel('#settings-kb-merge-candidate-application')
    ui.js("document.querySelector('#settings-kb-merge-candidate-application').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-confirmation-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('candidate confirmation fits narrow viewport with visible explicit action',
             "document.documentElement.scrollWidth<=window.innerWidth+1"
             "&&document.querySelector('#settings-kb-merge-candidate-apply').getClientRects().length>0")
    ui.snapshot(output, 'merge-candidate-confirmation-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-merge-candidate-apply')
    ui.check('candidate atomic application returns the exact confirmed receipt and completes the group', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.apply'&&x.result).at(-1);
      const j=x?.result.job,r=j?.candidate_application;
      return x?.params.confirm===true&&x.params.expected_revision===1&&x.params.target_reviews.length===1
        &&x.params.target_reviews[0].target_item_id===TARGET&&x.params.target_reviews[0].review_digest===DIGEST
        &&x.result.atomic===true&&x.result.applied===true&&j.status==='completed'&&j.revision===2
        &&r.atomic===true&&r.source_unchanged===true&&r.operation_id===x.params.operation_id
        &&document.querySelector('#settings-kb-merge-candidate-receipt').textContent.includes(r.operation_id)
        &&document.querySelector('#settings-kb-merge-candidate-apply').hidden
        &&document.querySelector('#settings-kb-merge-target-review').hidden
        &&document.querySelector('#settings-kb-merge-cancel').disabled;
    })()""".replace('TARGET', json.dumps(target)).replace('DIGEST', json.dumps(reviewed['review_digest'])))
    applied = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.apply'&&x.result).at(-1).result;")
    ui.click('#settings-kb-merge-refresh-job')
    ui.check('candidate completed receipt survives explicit get without retransmitting writes',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).at(-1)?.result.job.id===" + json.dumps(application_plan['job']['id'])
             + "&&document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('已完成 1 个目标')"
             "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.apply').length===1")
    ui.js("document.querySelector('#settings-kb-merge-candidate-application').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-receipt-desktop', 1440, 1000, follow_bottom=False)
    applied_snapshot = fixture_snapshot(workspace, [source_a, source_b, target, draft], target)
    for source_id in [source_a, source_b, draft]:
        base.require(applied_snapshot['items'][source_id] == grouped_after['items'][source_id]
                     and applied_snapshot['item_labels'][source_id] == grouped_after['item_labels'][source_id], 'candidate application modified source rows')
    base.require(applied_snapshot['proposals'] == grouped_after['proposals'], 'candidate application approved or modified source proposals')
    base.require(applied_snapshot['items'][target]['body'] == 'Candidate proposal replacement'
                 and applied_snapshot['items'][target]['revision'] == 5
                 and applied_snapshot['item_count'] == grouped_after['item_count']
                 and applied_snapshot['origins'] == sorted([source_a, source_b, draft])
                 and set(grouped_after['labels']).issubset(applied_snapshot['labels'])
                 and applied_snapshot['jobs'] == grouped_after['jobs'] + 1, 'candidate primary target result or retained collections differ')
    report['checks'].append('candidate application updates the target once retains collections and all origins and leaves every source row unchanged')
    ui.check('candidate application never uses active apply or source approval',
             "!window.smokeObservations.rpc.slice(" + str(before_candidate_apply) + ").some(x=>['kb.merge.apply','kb.proposal.approve','kb.proposal.reject',"
             "'kb.item.update','kb.item.create','session.submit','session.resume'].includes(x.method))")
    report['candidate_application_fixture'] = {'job_id': application_plan['job']['id'], 'operation_id': applied['operation_id'],
        'target_item_id': target, 'primary_source_item_id': source_a, 'target_revision': 5, 'status': 'completed',
        'atomic': True, 'source_unchanged': True, 'source_draft_status': applied_snapshot['items'][draft]['status'],
        'source_proposal_status': applied_snapshot['proposals'][proposal]['status'], 'complete_field_pages': page_count}
    report['stage'] = 'explicit active source: mixed selection and independent confirmation'
    while ui.js("return document.querySelectorAll('#settings-kb-merge-candidate-selected button').length;"):
        ui.click('#settings-kb-merge-candidate-selected button')
    ui.select('#settings-kb-merge-candidate-kind', 'active')
    ui.click('#settings-kb-merge-candidate-read')
    ui.check('active candidate list preserves source state and selects nothing implicitly',
             "!document.querySelector('#settings-kb-merge-candidate-read').disabled"
             "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.list'&&x.result).at(-1)?.result.kind==='active'"
             "&&document.querySelector('#settings-kb-merge-candidate-selected').textContent.includes('已选 0 / 64')")
    ui.click('[data-merge-candidate-kind="active"][data-merge-candidate-id="' + source_b + '"]')
    ui.select('#settings-kb-merge-candidate-kind', 'draft')
    ui.click('#settings-kb-merge-candidate-read')
    base.wait_for('active candidate mixed draft list', lambda: ui.js(
        "return !document.querySelector('#settings-kb-merge-candidate-read').disabled&&!!document.querySelector(arguments[0]);", draft_choice))
    ui.click(draft_choice)
    ui.select('#settings-kb-merge-candidate-target-mode', 'new')
    ui.click('#settings-kb-merge-candidate-preview')
    ui.check('active and draft preview keeps explicit kinds and reports unselected active and pending sources', """(() => {
      const x=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.preview'&&x.result).at(-1)?.result;
      return x?.candidates.some(r=>r.kind==='active'&&r.status==='active'&&r.representation==='active_snapshot')
        &&x.candidates.some(r=>r.kind==='draft'&&r.status==='draft')&&x.excluded.active_items===1&&x.excluded.pending_proposals===1
        &&document.querySelector('#settings-kb-merge-candidate-result').textContent.includes('不会改写源条目')
        &&!document.querySelector('#settings-kb-merge-candidate-plan').disabled;
    })()""")
    ui.click('#settings-kb-merge-candidate-plan')
    ui.check('active and draft target plan remains pending until both targets are confirmed',
             "document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('0 / 2')"
             "&&document.querySelector('#settings-kb-merge-candidate-apply').disabled&&document.querySelector('#settings-kb-merge-apply').hidden")
    active_plan = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1).result;")
    active_target_ids = []
    for source_id in [source_b, draft]:
        planned_target = next(u['target_id'] for u in active_plan['units'] if u['kind'] == 'item' and u['source_ref'] == source_id)
        active_target_ids.append(planned_target)
        ui.click('[data-candidate-review-target="' + planned_target + '"]')
        base.wait_for('mixed active candidate target identity', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1)?.result.target_item_id===" + json.dumps(planned_target) + ';'))
        current_review = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1).result;")
        for field, summary in current_review['fields'].items():
            if not summary['truncated']:
                continue
            ui.js("document.querySelector(arguments[0]).open=true;return true;", '[data-candidate-target-field="' + field + '"]')
            seen = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length;")
            ui.click('[data-candidate-target-read="' + field + '"]')
            chunks = []
            while True:
                base.wait_for('mixed active candidate complete field', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length>" + str(seen)
                    + "&&!document.querySelector('#settings-kb-merge-target-review-first').disabled;"))
                part = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result;")
                base.require(part['field'] == field and part['review']['target_item_id'] == planned_target, 'active candidate field identity mismatch')
                chunks.append(part['text'])
                seen += 1
                if part['eof']:
                    break
                ui.click('#settings-kb-merge-target-review-next')
            complete = ''.join(chunks).encode('utf-8')
            base.require(len(complete) == summary['bytes'] and hashlib.sha256(complete).hexdigest() == summary['sha256'], 'active candidate complete field differs')
        ui.click('#settings-kb-merge-target-confirm')
        if source_id == source_b:
            ui.check('confirming the active target alone cannot apply the mixed batch',
                     "document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('1 / 2')"
                     "&&document.querySelector('#settings-kb-merge-candidate-apply').disabled")
    ui.check('all active and draft target confirmations enable one independent batch action',
             "document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('2 / 2')"
             "&&!document.querySelector('#settings-kb-merge-candidate-apply').disabled")
    ui.navigate_panel('#settings-kb-merge-candidate-application')
    ui.js("document.querySelector('#settings-kb-merge-candidate-application').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-active-confirmation-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('mixed active candidate confirmations fit the narrow viewport',
             "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-kb-merge-candidate-apply').getClientRects().length>0")
    ui.snapshot(output, 'merge-candidate-active-confirmation-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-merge-candidate-apply')
    ui.check('active source candidate application completes only the two explicitly confirmed targets',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.apply'&&x.result).at(-1)?.result.job.id===" + json.dumps(active_plan['job']['id'])
             + "&&document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('已完成 2 个目标')"
             "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.apply').length===2")
    active_after = fixture_snapshot(workspace, [source_a, source_b, target, draft] + active_target_ids, target)
    for source_id in [source_a, source_b, target, draft]:
        base.require(active_after['items'][source_id] == applied_snapshot['items'][source_id]
                     and active_after['item_labels'][source_id] == applied_snapshot['item_labels'][source_id], 'mixed active application changed an unselected target or source')
    base.require(active_after['proposals'] == applied_snapshot['proposals'] and active_after['item_count'] == applied_snapshot['item_count'] + 2
                 and active_after['items'][active_target_ids[0]]['body'] == applied_snapshot['items'][source_b]['body']
                 and active_after['items'][active_target_ids[1]]['body'] == candidate_body, 'mixed active target content or source proposal state differs')
    report['checks'].append('mixed active and draft application creates exactly two targets without editing any source or approving its proposal')
    report['candidate_active_fixture'] = {'job_id': active_plan['job']['id'], 'source_kinds': ['active', 'draft'],
        'source_unchanged': True, 'target_item_ids': active_target_ids, 'new_targets': 2, 'status': 'completed'}
    report['stage'] = 'prepared organized text reviewed and applied through browser'

    def prepared_rpc(method, params, request_id):
        # This slice validates consuming a saved organized candidate. Its input
        # is prepared through the public API, not presented as model execution
        # or as an editor the current page does not yet provide.
        reply = ui.driver.execute_async_script(
            "const done=arguments[arguments.length-1];fetch('/rpc',{method:'POST',credentials:'same-origin',"
            "headers:{'Content-Type':'application/json'},body:JSON.stringify(arguments[0])})"
            ".then(r=>r.json()).then(done).catch(e=>done({transport_error:String(e)}));",
            script_args=[{'jsonrpc': '2.0', 'id': request_id, 'method': method, 'params': params}],
            sandbox=None, script_timeout=10000)
        base.require(reply.get('id') == request_id and 'result' in reply and 'error' not in reply, 'organized fixture API request failed')
        return reply['result']

    edited_body = '<script>window.organizedInjected=true</script>\n' + '整理后的待审正文🙂\n' * 1600
    edited_preview = prepared_rpc('kb.merge.candidate.preview', {
        'expected_source_scope_id': active_plan['source_scope_id'],
        'candidates': [{'kind': 'active', 'id': source_b, 'expected_revision': active_after['items'][source_b]['revision']}]}, 98101)
    edited_plan = prepared_rpc('kb.merge.candidate.plan', {
        'expected_source_scope_id': edited_preview['source_scope_id'], 'expected_source_policy': edited_preview['source_policy'],
        'expected_preview_digest': edited_preview['preview_digest'], 'candidates': edited_preview['selection'],
        'content_edits': [{'source_item_id': source_b, 'fields': {'title': 'Organized pending target', 'body': edited_body}}],
        'operation_id': str(uuid.uuid4())}, 98102)
    edited_target = next(u['target_id'] for u in edited_plan['units'] if u['kind'] == 'item')
    base.require(edited_plan['job']['status'] == 'planned' and not edited_plan['conflicts']
                 and edited_plan['job']['candidate_review']['projections'][0]['fields']['body']['excerpt'] == active_after['items'][source_b]['body'],
                 'organized pending target must retain its original source projection')
    pending_snapshot = fixture_snapshot(workspace, [source_a, source_b, target, draft] + active_target_ids, target)
    base.require(pending_snapshot['jobs'] == active_after['jobs'] + 1
                 and all(pending_snapshot[key] == value for key, value in active_after.items() if key != 'jobs'),
                 'saving organized pending text must not write any business item or proposal')
    ui.click('#settings-kb-merge-refresh')
    ui.check('saved organized candidate appears in the explicit job list',
             "!document.querySelector('#settings-kb-merge-refresh').disabled&&document.querySelector('#settings-kb-merge-jobs').textContent.includes(" + json.dumps(edited_plan['job']['id']) + ")")
    ui.js("[...document.querySelectorAll('#settings-kb-merge-jobs li')].find(n=>n.textContent.includes(arguments[0])).querySelector('button').click();return true;", edited_plan['job']['id'])
    ui.check('opened organized candidate separates original source and pending text without executing markup',
             "document.querySelector('#settings-kb-merge-job-meta').textContent.includes(" + json.dumps(edited_plan['job']['id']) + ")"
             "&&document.querySelector('#settings-kb-merge-candidate-review-fields').textContent.includes('上方保留原来源')"
             "&&document.querySelector('[data-candidate-edited-field=body]').textContent.includes('<script>window.organizedInjected=true</script>')"
             "&&window.organizedInjected!==true&&document.querySelector('#settings-kb-merge-candidate-apply').disabled")
    ui.js("document.querySelector('[data-candidate-edited-field=body]').open=true;document.querySelector('#settings-kb-merge-candidate-review').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'merge-candidate-edited-diff-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('organized source and pending field excerpts fit the narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+1')
    ui.snapshot(output, 'merge-candidate-edited-diff-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('[data-candidate-review-target="' + edited_target + '"]')
    ui.check('organized target requires reading the complete rewritten body before confirmation',
             "document.querySelector('#settings-kb-merge-target-review-meta').textContent.includes(" + json.dumps(edited_target) + ")"
             "&&document.querySelector('#settings-kb-merge-target-confirm').disabled&&document.querySelector('#settings-kb-merge-target-read-progress').textContent.includes('正文')")
    current_review = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1).result;")
    fields_read = {}
    for field, summary in current_review['fields'].items():
        if not summary['truncated']:
            continue
        ui.js("document.querySelector(arguments[0]).open=true;return true;", '[data-candidate-target-field="' + field + '"]')
        seen = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length;")
        ui.click('[data-candidate-target-read="' + field + '"]')
        chunks = []
        while True:
            base.wait_for('organized field content', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length>" + str(seen)
                + "&&!document.querySelector('#settings-kb-merge-target-review-first').disabled;"))
            part = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result;")
            base.require(part['field'] == field and part['review']['target_item_id'] == edited_target, 'organized content identity differs')
            chunks.append(part['text'])
            seen += 1
            if part['eof']:
                break
            ui.click('#settings-kb-merge-target-review-next')
        complete = ''.join(chunks).encode('utf-8')
        base.require(len(complete) == summary['bytes'] and hashlib.sha256(complete).hexdigest() == summary['sha256'], 'organized full field differs')
        fields_read[field] = complete
    base.require(fields_read['body'] == edited_body.encode('utf-8'), 'organized complete body differs from prepared pending text')
    ui.click('#settings-kb-merge-target-confirm')
    ui.check('organized target only becomes applicable after its full text and explicit confirmation',
             "!document.querySelector('#settings-kb-merge-candidate-apply').disabled&&window.organizedInjected!==true")
    ui.click('#settings-kb-merge-candidate-apply')
    ui.check('organized candidate completes through the independent atomic application',
             "window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.apply'&&x.result).at(-1)?.result.job.id===" + json.dumps(edited_plan['job']['id'])
             + "&&document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('已完成 1 个目标')")
    edited_after = fixture_snapshot(workspace, [source_a, source_b, target, draft] + active_target_ids + [edited_target], target)
    base.require(edited_after['item_count'] == active_after['item_count'] + 1 and edited_after['proposals'] == active_after['proposals']
                 and all(edited_after['items'][item_id] == item for item_id, item in active_after['items'].items())
                 and all(edited_after['item_labels'][item_id] == labels for item_id, labels in active_after['item_labels'].items())
                 and edited_after['items'][edited_target]['body'] == edited_body
                 and edited_after['items'][edited_target]['title'] == 'Organized pending target', 'organized target or retained source rows differ')
    report['checks'].append('organized candidate writes exactly the fully reviewed text while all original items and proposal states remain unchanged')
    report['candidate_edits_fixture'] = {'job_id': edited_plan['job']['id'], 'input': 'explicit_public_api_fixture', 'model_calls': 0,
        'source_unchanged': True, 'target_item_id': edited_target, 'body_bytes': len(edited_body.encode('utf-8')), 'status': 'completed'}
    report['candidate_fixture'] = {'draft': draft, 'proposal': proposal, 'source_unchanged': True,
                                   'draft_status': candidate_before['items'][draft]['status'],
                                   'proposal_status': candidate_before['proposals'][proposal]['status'],
                                   'item_count': candidate_before['item_count'], 'jobs': candidate_before['jobs'],
                                   'content_bytes': len(candidate_body.encode()), 'content_pages': 2,
                                   'content_sha256': hashlib.sha256(candidate_body.encode()).hexdigest()}
    report['mapping_fixture'] = {'source_items': [source_a, source_b], 'target_item': target,
                                 'target_revision': 4, 'origins': actual['origins'], 'primary_groups_v1': True,
                                 'jobs': actual['jobs'], 'measured_narrow_width': narrow,
                                 'collections_v1': True, 'normalized_target_labels_preserved': True, 'saved_collection_pages': True, 'collection_total': 24}
    report['stage'] = 'explicit mapping complete'
