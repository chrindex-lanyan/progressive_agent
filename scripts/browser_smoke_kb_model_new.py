"""Main-model new proposal through chat, followed by actual UI review."""
import hashlib
import json
from pathlib import Path

import browser_smoke as base

BODY = 'New model finding awaiting review\n' + 'v' * 7600 + '\nEND 新内容 <script>window.newKbInjected=true</script>'
TITLE = 'Browser model new knowledge'


def new_reply(fixture, n, body):
    expected = getattr(fixture, 'new_category', None)
    base.require(expected is not None and 1 <= n <= 4, 'unexpected new-item request or retry')
    names = {tool.get('function', {}).get('name') for tool in body.get('tools', [])}
    base.require({'kb_category_list', 'kb_proposal_create_new', 'kb_search', 'kb_item_get', 'kb_proposal_create'} <= names,
                 'new-item main registry missing tools')
    base.require(not names.intersection({'kb_proposal_approve', 'kb_proposal_reject', 'kb_item_create'}),
                 'new-item registry exposes direct application')
    results = {}
    for message in body.get('messages', []):
        if message.get('role') == 'tool':
            result = json.loads(message['content'])
            base.require(result.get('status') == 'completed', 'new-item tool did not complete')
            results[message['tool_call_id']] = result['result']

    def call(call_id, name, args):
        return n, {'role': 'assistant', 'content': None, 'tool_calls': [{
            'index': 0, 'id': call_id, 'type': 'function',
            'function': {'name': name, 'arguments': json.dumps(args, ensure_ascii=False)}}]}, 'tool_calls'

    if n == 1:
        base.require(not results, 'new-item first request has tool history')
        return call('new-category', 'kb_category_list', {'limit': 20})
    category = results.get('new-category', {})
    base.require(category.get('categories') == [{'id': expected, 'parent_id': None, 'name': 'Model new category',
                                              'depth': 1, 'revision': 1}], 'new-item category scope or identity differs')
    if n == 2:
        base.require(set(results) == {'new-category'}, 'unexpected new-item history')
        return call('new-proposal', 'kb_proposal_create_new', {'category_id': expected,
                    'reason': 'Save this finding for human review', 'candidate': {'title': TITLE, 'body': BODY,
                    'process': 'Derived from the current task', 'structure': 'One finding',
                    'relation_summary': 'Related to the current work', 'confidence': 0.7}})
    proposal = results.get('new-proposal', {})
    base.require(proposal.get('status') == 'pending_review' and proposal.get('applied') is False
                 and proposal.get('requires_review') is True and proposal.get('base') is None
                 and isinstance(proposal.get('target'), str), 'new-item result is not pending-only')
    if n == 3:
        base.require(set(results) == {'new-category', 'new-proposal'}, 'unexpected new-item proposal history')
        return call('new-search', 'kb_search', {'query': TITLE})
    base.require(set(results) == {'new-category', 'new-proposal', 'new-search'}
                 and results['new-search'].get('hits') == [], 'pending new item became searchable')
    with fixture.lock:
        fixture.new_verified = True
    return n, {'role': 'assistant', 'content': 'NEW KB PROPOSAL READY'}, 'stop'


def exercise_kb_model_new(ui, endpoint, token, workspace, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    base.require(owned.is_relative_to((base.ROOT / 'tmp').resolve()) and owned.name == 'workspace',
                 'new-item fixture ownership mismatch')
    report['boundaries'] = {'provider': 'loopback only', 'real_provider_calls': 0,
                            'fixture': 'only category is seeded; chat model creates proposal and UI approves'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('new-item login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('new-item login ready', "!document.querySelector('#app-view').hidden")
    request_id = 99100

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
                     'new-item fixture API failed: ' + method)
        return reply['result']

    fixture.new_category = call('kb.category.create', {'name': 'Model new category'})['category']['id']
    ui.type('#session-title', 'New KB review')
    ui.click('#create-session-btn')
    ui.check('new-item session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('new-item composer ready', "!document.querySelector('#composer-input').disabled")
    ui.type('#composer-input', 'Propose new knowledge for review; do not approve it.')
    ui.click('#send-btn')
    ui.check('new-item model completed with pending proposal', "document.querySelector('#transcript-list').textContent.includes('NEW KB PROPOSAL READY')&&document.querySelector('#run-active').textContent==='—'")
    pending = call('kb.proposal.list', {'status': 'pending_review'})
    base.require(pending['total'] == 1 and call('kb.item.list', {})['total'] == 0,
                 'new-item pending proposal changed active knowledge')
    proposal = pending['proposals'][0]
    base.require(proposal['base_revision'] is None and proposal['candidate']['body'] == BODY
                 and proposal['created_by'].startswith('model:session:'), 'new-item stored proposal differs')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('new-item review queue loaded', "document.querySelector('#settings-kb-review-list').textContent.includes(" + json.dumps(TITLE) + ")")
    ui.check('current KB read clears the obsolete archive notice', "!document.querySelector('#settings-kb-archive-status').textContent.includes('归档状态未知')")
    ui.js("const e=document.querySelector('#settings-kb-review-details');e.open=true;e.scrollIntoView({block:'start'});return true;")
    ui.click('#settings-kb-review-list .settings-kb-proposal button')
    ui.check('new-item is explicitly marked inactive', "document.querySelector('#settings-kb-review-detail-status').textContent.includes('尚未生效')&&!document.querySelector('#settings-kb-review-approve').disabled")
    ui.check('new-item complete literal body is visible before approval',
             "document.querySelector('#settings-kb-review-diff').textContent.includes(" + json.dumps(BODY) + ")&&window.newKbInjected!==true")
    ui.navigate_panel('#settings-kb-review-detail')
    ui.js("document.querySelector('#settings-kb-review-detail').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'new-item-review-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-review-detail')
    ui.js("document.querySelector('#settings-kb-review-detail').scrollIntoView({block:'start'});return true;")
    ui.check('new-item review fits narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+2")
    ui.snapshot(output, 'new-item-review-narrow', 438, 900, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.navigate_panel('#settings-kb-review-approve')
    ui.click('#settings-kb-review-approve')
    ui.check('new-item approval refreshes the server item page', "document.querySelector('#settings-kb-items').textContent.includes(" + json.dumps(TITLE) + ")&&document.querySelector('#settings-kb-review-approve').disabled")
    active = call('kb.item.get', {'id': proposal['target_item_id']})['item']
    base.require(active['body'] == BODY and active['revision'] == 1 and active['status'] == 'active'
                 and call('kb.item.list', {})['total'] == 1, 'new-item approval lost content or duplicated item')
    reviewed = call('kb.proposal.get', {'proposal_id': proposal['id']})['proposal']
    base.require(reviewed['status'] == 'approved' and reviewed['applied_revision'] == 1, 'new-item review not recorded')
    ui.check('new-item browser contains no scripts or asynchronous errors', 'window.smokeObservations.errors===0&&window.newKbInjected!==true')
    ev = ui.js('return window.smokeObservations;')
    base.require(not any(row['method'] in {'kb.item.create', 'kb.item.update', 'kb.proposal.create'} for row in ev['rpc']),
                 'browser bypassed the model proposal or review')
    with fixture.lock:
        base.require(fixture.count == 4 and fixture.rejected == 0 and fixture.errors == 0 and fixture.new_verified,
                     'new-item model request verification differs')
    report['checks'].append('model category discovery, pending creation, hidden search and explicit review verified')
    report['model_new'] = {'proposal_id': proposal['id'], 'target_item_id': proposal['target_item_id'],
                           'model_requests': 4, 'body_bytes': len(BODY.encode('utf-8')),
                           'body_sha256': hashlib.sha256(BODY.encode('utf-8')).hexdigest(), 'active_revision': 1}
