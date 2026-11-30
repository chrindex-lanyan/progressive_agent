"""Implicit global read, explicit proposal write grant and real pending review."""
import json
import os
from pathlib import Path

import browser_smoke as base
from browser_smoke_kb_model_global import (
    IMPLICIT_READ_CAPABILITIES, TOOLS as READ_TOOLS, matches_implicit_read, require_global_registry,
)

WRITE_TOOLS = {'kb_global_proposal_create', 'kb_global_proposal_create_new'}
TITLE = 'Global pending <script>window.globalWriteInjected=true</script>'
BODY = 'GLOBAL WRITE CANDIDATE: human review decides this content'
EDIT_BODY = ('Proposed correction ' + 'x' * 6000 + '<script>window.reviewTextInjected=true</script> REVIEW_TEXT_TAIL'
             if os.environ.get('PA_SMOKE_KB_REVIEW_TEXT') == '1' else 'Proposed correction')


def write_reply(fixture, n, body):
    expected = getattr(fixture, 'global_write_item', None)
    collections = getattr(fixture, 'model_collections', None)
    base.require(expected is not None and 1 <= n <= 5, 'unexpected global write request or retry')
    require_global_registry(body, READ_TOOLS | (WRITE_TOOLS if n <= 3 else set()))
    results = {}
    for message in body.get('messages', []):
        if message.get('role') == 'tool':
            row = json.loads(message['content'])
            base.require(row.get('status') == 'completed', 'global write tool did not complete')
            results[message['tool_call_id']] = row

    def calls(items):
        return n, {'role': 'assistant', 'content': None, 'tool_calls': [
            {'index': i, 'id': key, 'type': 'function',
             'function': {'name': name, 'arguments': json.dumps(args, ensure_ascii=False)}}
            for i, (key, name, args) in enumerate(items)]}, 'tool_calls'

    if n == 1:
        base.require(not results, 'unexpected global initial history')
        reads = [('global-source', 'kb_global_item_get', {'id': expected['id']}),
                 ('global-category', 'kb_global_category_list', {'limit': 20})]
        if collections:
            reads.append(('global-endpoint', 'kb_global_item_get', {'id': collections['endpoint']}))
        return calls(reads)
    source = results.get('global-source', {}).get('result', {}).get('item', {})
    base.require(all(source.get(key) == expected[key] for key in ['id', 'category_id', 'revision', 'title', 'body']),
                 'global existing content differs')
    categories = results.get('global-category', {}).get('result', {}).get('categories', [])
    base.require([row['id'] for row in categories] == [expected['category_id']], 'global category scope differs')
    if n == 2:
        base.require(set(results) == {'global-source', 'global-category'} | ({'global-endpoint'} if collections else set()), 'unexpected global read history')
        correction = {'body': EDIT_BODY}
        if collections:
            from browser_smoke_kb_model_collections import candidate
            correction['collection_patch'] = candidate(fixture, results['global-source']['result'], results['global-endpoint']['result'])
        return calls([
            ('global-new', 'kb_global_proposal_create_new', {'category_id': expected['category_id'],
             'reason': 'new finding for review', 'candidate': {'title': TITLE, 'body': BODY,
             'process': 'observed', 'structure': 'one finding', 'relation_summary': 'context'}}),
            ('global-edit', 'kb_global_proposal_create', {'target_item_id': expected['id'],
             'base_revision': expected['revision'], 'reason': 'review a correction', 'candidate': correction})])
    for key in ['global-new', 'global-edit']:
        row = results.get(key, {})
        pending = row.get('result', {})
        base.require(row.get('effect') == 'confirmed' and pending.get('status') == 'pending_review'
                     and pending.get('applied') is False and pending.get('requires_review') is True,
                     'global write did not remain pending')
    base.require(results['global-new']['result'].get('base') is None
                 and results['global-edit']['result'].get('base') == expected['revision'], 'global pending bases differ')
    if n == 3:
        base.require(set(results) == {'global-source', 'global-category', 'global-new', 'global-edit'} | ({'global-endpoint'} if collections else set()),
                     'unexpected pending global write history')
        return n, {'role': 'assistant', 'content': 'GLOBAL WRITE PENDING'}, 'stop'
    if n == 4:
        return calls([('global-reviewed', 'kb_global_item_get', {'id': results['global-new']['result']['target']})])
    reviewed = results.get('global-reviewed', {})
    base.require(reviewed.get('effect') == 'none' and reviewed.get('result', {}).get('item', {}).get('body') == BODY,
                 'read after independent write revocation differs')
    with fixture.lock:
        fixture.global_write_verified = True
    return n, {'role': 'assistant', 'content': 'GLOBAL WRITE REVOKED READ PRESERVED'}, 'stop'


def exercise_kb_model_global_write(ui, endpoint, token, workspace, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    base.require(owned.is_relative_to((base.ROOT / 'tmp').resolve()) and owned.name == 'workspace',
                 'global write fixture ownership mismatch')
    report['boundaries'] = {'provider': 'loopback only', 'real_provider_calls': 0,
                            'fixture': 'isolated global data; model saves pending, UI approves/rejects'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('global write login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('global write login ready', "!document.querySelector('#app-view').hidden")
    request_id = 99500

    def call(method, params):
        nonlocal request_id
        request_id += 1
        reply = ui.driver.execute_async_script(
            "const done=arguments[arguments.length-1];fetch('/rpc',{method:'POST',credentials:'same-origin',"
            "headers:{'Content-Type':'application/json'},body:JSON.stringify(arguments[0])})"
            ".then(r=>r.json()).then(done).catch(e=>done({transport_error:String(e)}));",
            script_args=[{'jsonrpc': '2.0', 'id': request_id, 'method': method, 'params': params}],
            sandbox=None, script_timeout=10000)
        base.require(reply.get('id') == request_id and 'result' in reply and 'error' not in reply,
                     'global write fixture API failed: ' + method)
        return reply['result']

    info = call('system.info', {})
    base.require((IMPLICIT_READ_CAPABILITIES | {'grant.model_global_kb.write'}) <= set(info['capabilities']),
                 'implicit global read or proposal write capability missing')
    call('grant.grant', {'target': 'global', 'scopes': ['read', 'write']})
    category = call('kb.category.create', {'scope': 'global', 'name': 'Global write category'})['category']['id']
    fixture.global_write_item = call('kb.item.create', {'scope': 'global', 'category_id': category,
        'title': 'Global existing', 'body': 'Original body retained', 'process': 'p', 'structure': 's',
        'relation_summary': 'r', 'status': 'active'})['item']
    collections = os.environ.get('PA_SMOKE_KB_MODEL_COLLECTIONS') == '1'
    if collections:
        from browser_smoke_kb_model_collections import seed
        fixture.model_collections = seed(call, fixture.global_write_item['id'], category)
        fixture.global_write_item = call('kb.item.get', {'scope': 'global', 'id': fixture.global_write_item['id']})['item']
    ui.type('#session-title', TITLE)
    ui.click('#create-session-btn')
    ui.check('global writer main ready', "document.querySelector('#chat-title').textContent===" + json.dumps(TITLE) + "&&!document.querySelector('#composer-input').disabled")
    session = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")

    def panel():
        ui.menu_click_js('#settings-btn')
        ui.click('#settings-tab-kb')

    panel()
    ui.click('#settings-kb-tabs-settings-kb-grants-details')
    ui.click('#kb-model-grant-refresh')
    ui.check('global proposal write available without read grant', "!document.querySelector('#kb-model-grant-write').hidden&&!document.querySelector('#kb-model-grant-write').disabled&&document.querySelector('#kb-model-grant-create').hidden&&document.querySelector('#kb-model-grant-list').children.length===0")
    ui.js("const b=document.querySelector('#kb-model-grant-write');b.click();b.click();return true;")
    ui.check('only a global proposal write grant is issued', "document.querySelector('#kb-model-grant-list').children.length===1&&!document.querySelector('#kb-model-grant-refresh').disabled&&window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.params.target==='model_global_kb'&&x.params.scopes[0]==='write').length===1")
    grants = call('grant.list', {})['model_global_kb']['grants']
    base.require(len(grants) == 1 and grants[0]['scope'] == 'write' and grants[0]['consumer_session_id'] == session,
                 'global writer binding differs')
    write = grants[0]
    with fixture.lock:
        base.require(fixture.count == 0, 'global write grant auto-started model')
    ui.js("document.querySelector('#kb-model-grants').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'global-write-grants-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('#kb-model-grants').scrollIntoView({block:'start'});return true;")
    ui.check('global write grants fit narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+2')
    ui.snapshot(output, 'global-write-grants-narrow', 438, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-close')
    ui.close_inspector()
    ui.type('#composer-input', 'Read global knowledge and propose a new finding and one correction for review.')
    ui.click('#send-btn')
    ui.check('global model saves both pending candidates', "document.querySelector('#transcript-list').textContent.includes('GLOBAL WRITE PENDING')&&document.querySelector('#run-active').textContent==='—'")
    proposals = call('kb.proposal.list', {'scope': 'global', 'status': 'pending_review'})['proposals']
    base.require(len(proposals) == 2 and call('kb.item.list', {'scope': 'global'})['total'] == (2 if collections else 1),
                 'global pending write applied content')
    new = next(p for p in proposals if p['base_revision'] is None)
    edit = next(p for p in proposals if p['base_revision'] is not None)
    base.require(new['candidate']['body'] == BODY and all(p['created_by'] == 'model:session:' + session for p in proposals),
                 'global pending actor or content differs')
    base.require(call('kb.item.get', {'scope': 'global', 'id': fixture.global_write_item['id']})['item'] == fixture.global_write_item,
                 'global correction changed active content before review')
    panel()
    ui.select('#settings-kb-scope', 'global')
    ui.check('global review queue contains model candidates', "document.querySelector('#settings-kb-review-list').querySelectorAll('.settings-kb-proposal').length===2")
    ui.js("const e=document.querySelector('#settings-kb-review-details');e.open=true;e.scrollIntoView({block:'start'});return true;")
    ui.click('#settings-kb-review-list [data-proposal-id="' + new['id'] + '"] button')
    ui.check('global new content is literal and pending before approval', "document.querySelector('#settings-kb-review-diff').textContent.includes(" + json.dumps(TITLE) + ")&&document.querySelector('#settings-kb-review-detail-status').textContent.includes('尚未生效')&&!document.querySelector('#settings-kb-review-approve').disabled&&window.globalWriteInjected!==true")
    ui.navigate_panel('#settings-kb-review-approve')
    ui.click('#settings-kb-review-approve')
    ui.check('global new proposal approved through review', "document.querySelector('#settings-kb-items').textContent.includes(" + json.dumps(TITLE) + ")&&document.querySelector('#settings-kb-review-approve').disabled")
    ui.navigate_panel('#settings-kb-review-list')
    ui.click('#settings-kb-review-list [data-proposal-id="' + edit['id'] + '"] button')
    ui.check('global existing correction ready for rejection', "!document.querySelector('#settings-kb-review-reject').disabled&&document.querySelector('#settings-kb-review-diff').textContent.includes('Proposed correction')")
    if os.environ.get('PA_SMOKE_KB_REVIEW_TEXT') == '1':
        selector = '#settings-kb-review-diff [data-review-text="body/候选："]'
        ui.navigate_panel(selector)
        ui.click(selector + ' [data-review-text-action="open"]')
        parts = []
        for _ in range(10):
            parts.append(ui.js('return document.querySelector(arguments[0]).textContent;', selector + ' [data-review-text-page]'))
            if ui.js('return document.querySelector(arguments[0]).disabled;', selector + ' [data-review-text-action="next"]'):
                break
            ui.click(selector + ' [data-review-text-action="next"]')
        base.require(''.join(parts) == EDIT_BODY and len(parts) == 2, 'full model correction text differs')
        ui.check('review correction tail stays literal after complete paging', "document.querySelector('#settings-kb-review-diff').textContent.includes('REVIEW_TEXT_TAIL')&&window.reviewTextInjected!==true")
        ui.snapshot(output, 'review-text-desktop', 1440, 1000, follow_bottom=False)
        ui.driver.set_window_rect(width=438, height=1000)
        ui.navigate_panel(selector)
        ui.check('review text pager fits narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+2')
        ui.snapshot(output, 'review-text-narrow', 438, 1000, follow_bottom=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        report['review_text'] = {'pages': len(parts), 'characters': len(EDIT_BODY), 'complete': True}

    if collections:
        from browser_smoke_kb_model_collections import review
        review(ui, call, fixture, edit, output, report)
    else:
        ui.navigate_panel('#settings-kb-review-reject-reason')
        ui.type('#settings-kb-review-reject-reason', 'Retain original global content')
        ui.click('#settings-kb-review-reject')
        ui.check('global correction rejection completed', "document.querySelector('#settings-kb-review-reject').disabled")
    base.require(call('kb.proposal.get', {'scope': 'global', 'proposal_id': edit['id']})['proposal']['status'] == ('approved' if collections else 'rejected')
                 and call('kb.proposal.get', {'scope': 'global', 'proposal_id': new['id']})['proposal']['status'] == 'approved',
                 'global review decisions differ')
    if not collections:
        base.require(call('kb.item.get', {'scope': 'global', 'id': fixture.global_write_item['id']})['item'] == fixture.global_write_item,
                     'global rejected correction changed active content')
    if os.environ.get('PA_SMOKE_KB_REVIEW_RELATIONS') == '1':
        from browser_smoke_kb_review_relations import exercise_review_relations
        exercise_review_relations(ui, call, fixture.global_write_item['id'], category, output, report)
    ui.click('#settings-kb-tabs-settings-kb-grants-details')
    ui.click('#kb-model-grant-list button[data-kb-model-scope="write"]')
    ui.check('global write revoked while read remains', "document.querySelector('#kb-model-grant-list').children.length===0&&!document.querySelector('#kb-model-grant-write').disabled&&document.querySelector('#kb-model-grant-create').hidden")
    ui.click('#settings-close')
    ui.close_inspector()
    ui.type('#composer-input', 'Read the newly reviewed global item using implicit global read access.')
    ui.click('#send-btn')
    ui.check('global read continues after write revoke', "document.querySelector('#transcript-list').textContent.includes('GLOBAL WRITE REVOKED READ PRESERVED')&&document.querySelector('#run-active').textContent==='—'")
    records = call('session.events', {'session_id': session, 'after_seq': '0', 'limit': 200})['events']
    audits = [e['payload'] for e in records if e['type'] == 'audit.note' and e['payload'].get('action') == 'session_history_read']
    write_audits = [a for a in audits if a['version'] == 6]
    base.require(len(audits) == (6 if collections else 5) and len(write_audits) == 2 and all(a['write_grant_id'] == write['grant_id']
                 for a in write_audits) and all(matches_implicit_read(a, write['source']['global_scope_id']) for a in audits),
                 'implicit read or independent write provenance differs')
    base.require(call('session.replay', {'session_id': session})['replayable'], 'global write replay failed')
    ui.check('global write browser has no errors or injection', 'window.smokeObservations.errors===0&&window.globalWriteInjected!==true')
    with fixture.lock:
        base.require(fixture.count == 5 and fixture.global_write_verified and fixture.rejected == fixture.errors == 0,
                     'global write fixture request counts differ')
    report['model_global_write'] = {'session_id': session, 'model_requests': 5, 'pending_proposals': 2,
        'approved_new': new['id'], 'approved_update' if collections else 'rejected_update': edit['id'],
        'write_audits': 2, 'read_audits': 4 if collections else 3,
        'capabilities': len(info['capabilities']), 'implicit_read_after_write_revoke': True, 'automatic_resume_requests': 0}
