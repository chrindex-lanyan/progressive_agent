"""Focused real-Core history reads for a fixture whose legacy detail exceeds a frame."""

import contextlib
import hashlib
import json
import sqlite3
import uuid
from pathlib import Path

import browser_smoke as base


def seed_saved_changes(workspace, item_id):
    """Seed only an owned disposable fixture; exercise performs all reads through UI."""
    workspace = Path(workspace).resolve()
    base.require(workspace.is_relative_to((base.ROOT / 'tmp').resolve())
                 and workspace.name == 'workspace'
                 and workspace.parent.name.startswith('browser-smoke-')
                 and workspace.parent.parent.name.startswith('ui-smoke-webui-'),
                 'history fixture workspace ownership mismatch')
    database = workspace / '.state/storage.sqlite3'
    base.require(database.is_file() and database.resolve().is_relative_to(workspace),
                 'history fixture database ownership mismatch')
    body = ('\t' * 130 + '界🙂') * 2000
    changed = {'body': {'before': 'initial', 'after': body}}
    raw = json.dumps(changed, ensure_ascii=False, separators=(',', ':')).encode('utf-8')
    legacy_minimum = len(json.dumps({'body': body, 'revisions': [{'changed': changed}]},
                                   ensure_ascii=False, separators=(',', ':')).encode('utf-8'))
    base.require(legacy_minimum > 1024 * 1024, 'fixture must exceed the managed frame')
    revision_id = str(uuid.uuid4())
    with contextlib.closing(sqlite3.connect(database)) as conn, conn:
        conn.execute('PRAGMA foreign_keys=ON')
        conn.execute('BEGIN IMMEDIATE')
        row = conn.execute('SELECT scope_id,title,body,revision,status,confidence,updated_at '
                           'FROM kb_items WHERE id=?', (item_id,)).fetchone()
        base.require(row is not None and row[1:5] == ('Oversized saved history', 'initial', 1, 'active'),
                     'history fixture is not the expected untouched UI-created item')
        base.require(conn.execute('SELECT count(*) FROM kb_revisions WHERE item_id=?',
                                  (item_id,)).fetchone()[0] == 1,
                     'history fixture already has saved updates')
        conn.execute('UPDATE kb_items SET body=?,revision=2 WHERE id=? AND revision=1', (body, item_id))
        conn.execute('DELETE FROM kb_fts WHERE item_id=?', (item_id,))
        conn.execute('INSERT INTO kb_fts(item_id,title,body,process,structure,relation_summary) '
                     'SELECT id,title,body,process,structure,relation_summary FROM kb_items WHERE id=?', (item_id,))
        conn.execute('INSERT INTO kb_revisions '
                     '(id,scope_id,item_id,seq,change_summary,changed_json,confidence_before,confidence_after,actor,created_at) '
                     'VALUES (?,?,?,2,?,?,?,?,?,?)',
                     (revision_id, row[0], item_id, 'fixture.body.updated', raw.decode('utf-8'),
                      row[5], row[5], 'owned-browser-fixture', row[6]))
        item_bytes = conn.execute('SELECT length(CAST(title AS BLOB))+length(CAST(body AS BLOB))'
                                  '+length(CAST(process AS BLOB))+length(CAST(structure AS BLOB))'
                                  '+length(CAST(relation_summary AS BLOB))+'
                                  '(SELECT sum(length(CAST(change_summary AS BLOB))'
                                  '+length(CAST(changed_json AS BLOB))) FROM kb_revisions WHERE item_id=kb_items.id) '
                                  'FROM kb_items WHERE id=?', (item_id,)).fetchone()[0]
        base.require(item_bytes < 1024 * 1024, 'fixture must remain within default stored-item quota')
    return {'item_id': item_id, 'revision_id': revision_id, 'raw': raw,
            'sha256': hashlib.sha256(raw).hexdigest(), 'stored_item_bytes': item_bytes,
            'legacy_response_lower_bound': legacy_minimum}


def exercise_kb_history(ui, endpoint, token, workspace, output, report, observe):
    report['boundaries'] = {'provider': 'none', 'real_provider_calls': 0,
                            'fixture': 'owned SQLite seed, real Core UI reads',
                            'old_core_browser': False}
    report['stage'] = 'independent history: fixture setup'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('history login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('history login ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', 'Independent history acceptance')
    ui.click('#create-session-btn')
    ui.check('history session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('history KB ready', "!document.querySelector('#settings-kb-category-create').disabled")
    ui.js("document.querySelector('#settings-kb-categories-details').open=true;return true;")
    ui.type('#settings-kb-category-name', 'History fixture')
    ui.click('#settings-kb-category-create')
    base.wait_for('history fixture category', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.create'&&x.result);"))
    category = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.category.create'&&x.result).at(-1).result.category.id;")

    def replace_input(selector, value):
        ui.js("const e=document.querySelector(arguments[0]);e.value='';e.dispatchEvent(new Event('input',{bubbles:true}));return true;", selector)
        ui.type(selector, value)

    def create_item(title):
        ui.select('#settings-kb-item-category', category)
        ui.select('#settings-kb-item-status', 'active')
        replace_input('#settings-kb-item-title', title)
        replace_input('#settings-kb-item-body', 'initial')
        for field in ('process', 'structure', 'relation'):
            replace_input('#settings-kb-item-' + field, 'fixture ' + field)
        ui.click('#settings-kb-item-create')
        base.wait_for('history fixture item ready', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.create'&&x.result?.item.title==="
            + json.dumps(title) + ")&&!document.querySelector('#settings-kb-item-create').disabled;"))
        return ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).at(-1).result.item.id;")

    large = create_item('Oversized saved history')
    small = create_item('Editable small item')
    saved = seed_saved_changes(workspace, large)
    report['history_fixture'] = {k: v for k, v in saved.items() if k != 'raw'}
    report['history_fixture']['saved_change_bytes'] = len(saved['raw'])
    report['checks'].append('legal stored item is below 1 MiB while escaped legacy detail exceeds 1 MiB')
    # Reload clears the selected editor. The fixture does not replace any application response.
    ui.driver.navigate(endpoint)
    base.wait_for('history page reauthenticated', lambda: ui.js(
        "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
    observe(ui)
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    large_button = '#settings-kb-items [data-history-item-id="' + large + '"]'
    ui.check('independent history button available without selecting a full item',
             "!!document.querySelector(" + json.dumps(large_button) + ")&&!document.querySelector("
             + json.dumps(large_button) + ").disabled&&document.querySelector('#settings-kb-item-detail').hidden")
    ui.click(large_button)
    ui.check('large history opens from metadata while full editor stays empty', """(() => {
      const calls=window.smokeObservations.rpc;
      return !document.querySelector('#settings-kb-history-section').hidden
        &&!document.querySelector('#settings-kb-history-section').closest('#settings-kb-item-detail')
        &&document.querySelector('#settings-kb-item-detail').hidden
        &&document.querySelectorAll('#settings-kb-confidence-rows > li').length===2
        &&calls.filter(x=>x.method==='kb.revision.query'&&x.result).length===1
        &&!calls.some(x=>x.method==='kb.item.get')
        &&document.querySelector('#settings-kb-revision-return').hidden;
    })()""")
    ui.click('#settings-kb-confidence-rows [data-revision-detail-id="' + saved['revision_id'] + '"]')
    ui.check('large saved changes use paged content and the actual stored fingerprint', """(() => {
      const d=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1)?.result;
      return d?.changes.state==='paged'&&d.changes.value===null
        &&d.changes.fingerprint.sha256===SHA&&d.changes.fingerprint.bytes===SIZE
        &&!document.querySelector('#settings-kb-revision-detail-read').disabled;
    })()""".replace('SHA', json.dumps(saved['sha256'])).replace('SIZE', str(len(saved['raw']))))

    def check_fragment(label, expected_offset):
        base.wait_for(label, lambda: ui.js(
            "return !document.querySelector('#settings-kb-revision-detail-read').disabled"
            "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.content'&&x.result).at(-1)?.result.offset==="
            + str(expected_offset) + ';'))
        result = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.content'&&x.result).at(-1).result;")
        base.require(result['text'].encode('utf-8') == saved['raw'][result['offset']:result['next_offset']],
                     'browser fragment differs from exact saved UTF-8 bytes')
        base.require(result['next_offset'] - result['offset'] <= 16384, 'browser fragment exceeds its requested budget')
        report['checks'].append(label + ': exact UTF-8 fragment')
        return result

    ui.click('#settings-kb-revision-detail-read')
    first = check_fragment('history first fragment', 0)
    ui.click('#settings-kb-revision-detail-next')
    second = check_fragment('history next fragment', first['next_offset'])
    base.require(second['next_offset'] > first['next_offset'], 'history fragment did not advance')
    ui.click('#settings-kb-revision-detail-prev')
    check_fragment('history previous fragment', 0)
    ui.check('history fragments leave the full editor unopened and do not accumulate text',
             "!window.smokeObservations.rpc.some(x=>x.method==='kb.item.get')"
             "&&document.querySelector('#settings-kb-item-detail').hidden"
             "&&new TextEncoder().encode(document.querySelector('#settings-kb-revision-detail-content').textContent).length<=16384")
    ui.js("document.querySelector('#settings-kb-history-section').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'history-entry-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=900)
    ui.js("document.querySelector('#settings-kb-revision-detail').scrollIntoView({block:'start'});return true;")
    ui.check('independent large history fits the measured narrow viewport',
             "document.documentElement.scrollWidth<=window.innerWidth+1")
    ui.snapshot(output, 'history-entry-narrow', 438, 900, verify=False, follow_bottom=False)
    report['history_fixture']['measured_narrow_width'] = ui.js('return window.innerWidth;')
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-items [data-item-id="' + small + '"] button')
    ui.check('small item opens for editing', "document.querySelector('#settings-kb-item-title').value==='Editable small item'")
    replace_input('#settings-kb-item-body', 'Unsaved editor draft')
    ui.type('#settings-kb-search-query', 'Oversized saved history')
    ui.click('#settings-kb-search')
    search_button = '#settings-kb-search-results [data-history-item-id="' + large + '"]'
    base.wait_for('history search result', lambda: ui.js('return !!document.querySelector(' + json.dumps(search_button) + ');'))
    # Search itself is a broader view refresh. Set the draft after it completes.
    replace_input('#settings-kb-item-body', 'Unsaved editor draft')
    get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get').length;")
    ui.click(search_button)
    ui.check('search history opens without overwriting the selected editor draft',
             "document.querySelector('#settings-kb-item-body').value==='Unsaved editor draft'"
             "&&document.querySelector('#settings-kb-item-title').value==='Editable small item'"
             "&&document.querySelector('#settings-kb-history-target').textContent.includes(" + json.dumps(large) + ')'
             "&&document.querySelectorAll('#settings-kb-confidence-rows > li').length===2"
             "&&window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get').length===" + str(get_before))
    ui.check('independent history has no model requests, grants or knowledge writes after reload',
             "!window.smokeObservations.rpc.some(x=>['session.submit','grant.grant','kb.item.update','kb.proposal.create'].includes(x.method))")
    report['stage'] = 'independent history complete'
