"""Implicit model global read, actual reads and scoped provenance."""
import json
import os
from pathlib import Path

import browser_smoke as base

TITLE = 'Global read <script>window.globalKbInjected=true</script>'
BODY = 'GLOBAL_READ_FIXTURE: authorized evidence only'
GOAL_TOOLS = {'goal_get', 'goal_create', 'goal_update'}
IMPLICIT_READ_CAPABILITIES = {'grant.model_global_kb', 'kb.model_global.implicit_read'}
TOOLS = {'kb_global_search', 'kb_global_item_get', 'kb_global_category_list'}


def require_global_registry(body, expected):
    names = {tool.get('function', {}).get('name', '') for tool in body.get('tools', [])}
    base.require(GOAL_TOOLS <= names and {name for name in names if name.startswith('kb_global_')} == expected,
                 'global registry or main goal tools differ')
    base.require(not names.intersection({'kb_item_delete', 'kb_proposal_approve', 'kb_proposal_reject', 'kb_item_create'}),
                 'global registry exposes direct mutation or review')


def matches_implicit_read(audit, scope_id):
    return audit.get('grant_ids') == [scope_id] and audit.get('source_permissions') == [{'global_scope_id': scope_id}]


def global_reply(fixture, n, body):
    expected = getattr(fixture, 'global_item', None)
    base.require(expected is not None and 1 <= n <= 2, 'unexpected global read request or retry')
    require_global_registry(body, TOOLS)
    results = {}
    for message in body.get('messages', []):
        if message.get('role') == 'tool':
            results[message['tool_call_id']] = json.loads(message['content'])
    if n == 1:
        base.require(not results, 'global read first request has tool history')
        calls = [('global-search', 'kb_global_search', {'query': 'GLOBAL_READ_FIXTURE'}),
                 ('global-item', 'kb_global_item_get', {'id': expected['id']}),
                 ('global-categories', 'kb_global_category_list', {'limit': 20})]
        return n, {'role': 'assistant', 'content': None, 'tool_calls': [
            {'index': i, 'id': call_id, 'type': 'function', 'function': {'name': name, 'arguments': json.dumps(args)}}
            for i, (call_id, name, args) in enumerate(calls)]}, 'tool_calls'
    base.require(set(results) == {'global-search', 'global-item', 'global-categories'}
                 and all(row.get('status') == 'completed' and row.get('effect') == 'none' for row in results.values()),
                 'global reads did not complete without effects')
    search, item, categories = [results[key]['result'] for key in ['global-search', 'global-item', 'global-categories']]
    base.require(search['total'] == 1 and [hit['id'] for hit in search['hits']] == [expected['id']], 'global search scope differs')
    if getattr(fixture, 'read_summaries', None):
        from browser_smoke_kb_read_summaries import verify_model
        verify_model(fixture, search)
    base.require(item['item']['id'] == expected['id'] and item['item']['body'] == BODY, 'global item content differs')
    base.require([row['id'] for row in categories['categories']] == [expected['category_id']], 'global category scope differs')
    with fixture.lock:
        fixture.global_verified = n
    return n, {'role': 'assistant', 'content': 'GLOBAL READ COMPLETE'}, 'stop'


def exercise_kb_model_global(ui, endpoint, token, workspace, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    base.require(owned.is_relative_to((base.ROOT / 'tmp').resolve()) and owned.name == 'workspace',
                 'global read fixture ownership mismatch')
    report['boundaries'] = {'provider': 'loopback only', 'real_provider_calls': 0,
                            'fixture': 'isolated global data; implicit main-model read authority'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('global login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('global login ready', "!document.querySelector('#app-view').hidden")
    request_id = 99400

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
                     'global fixture API failed: ' + method)
        return reply['result']

    info = call('system.info', {})
    base.require(IMPLICIT_READ_CAPABILITIES <= set(info['capabilities']), 'implicit global read capability missing')
    call('grant.grant', {'target': 'global', 'scopes': ['read', 'write']})
    category = call('kb.category.create', {'scope': 'global', 'name': 'Global read category'})['category']['id']
    fixture.global_item = call('kb.item.create', {'scope': 'global', 'category_id': category,
        'title': TITLE, 'body': BODY, 'process': 'p', 'structure': 's', 'relation_summary': 'r', 'status': 'active'})['item']
    if os.environ.get('PA_SMOKE_KB_READ_SUMMARIES') == '1':
        from browser_smoke_kb_read_summaries import seed
        seed(call, fixture)
    # Identical text in the workspace must never be returned by global tools.
    local_category = call('kb.category.create', {'name': 'Workspace excluded'})['category']['id']
    call('kb.item.create', {'category_id': local_category, 'title': TITLE, 'body': BODY,
                           'process': 'p', 'structure': 's', 'relation_summary': 'r', 'status': 'active'})
    ui.type('#session-title', TITLE)
    ui.click('#create-session-btn')
    ui.check('global main session ready', "document.querySelector('#chat-title').textContent===" + json.dumps(TITLE) + "&&!document.querySelector('#composer-input').disabled")
    session = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")

    def panel():
        ui.menu_click_js('#settings-btn')
        ui.click('#settings-tab-kb')
        ui.click('#settings-kb-tabs-settings-kb-grants-details')

    panel()
    ui.check('implicit model read needs no grant', "!document.querySelector('#kb-model-grants').hidden&&document.querySelector('#kb-model-grant-create').hidden&&document.querySelector('#kb-model-grant-list').children.length===0")
    base.require(call('grant.list', {})['model_global_kb']['grants'] == [], 'unexpected model grant before implicit read')
    ui.click('#settings-close')
    ui.close_inspector()
    ui.type('#composer-input', 'Read shared global knowledge and its category.')
    ui.click('#send-btn')
    ui.check('global model completes three authorized reads', "document.querySelector('#transcript-list').textContent.includes('GLOBAL READ COMPLETE')&&document.querySelector('#run-active').textContent==='—'")
    records = call('session.events', {'session_id': session, 'after_seq': '0', 'limit': 100})['events']
    audits = [row['payload'] for row in records if row['type'] == 'audit.note' and row['payload'].get('action') == 'session_history_read']
    scope_id = next(iter(audits[0].get('grant_ids', [])), None) if audits else None
    base.require(isinstance(scope_id, str) and bool(scope_id) and len(audits) == 3 and all(a['version'] == 5 and matches_implicit_read(a, scope_id) for a in audits),
                 'implicit global provenance differs')
    base.require(call('session.replay', {'session_id': session})['replayable'], 'global frozen replay failed')
    if getattr(fixture, 'read_summaries', None):
        from browser_smoke_kb_read_summaries import exercise
        exercise(ui, call, fixture, output, report)
    ui.check('global browser has no errors or injection', 'window.smokeObservations.errors===0&&window.globalKbInjected!==true')
    with fixture.lock:
        base.require(fixture.count == fixture.global_verified == 2 and fixture.rejected == fixture.errors == 0, 'global fixture model count differs')
    report['model_global_read'] = {'session_id': session, 'model_requests': 2, 'read_audits': 3,
                                  'implicit_read': True, 'capabilities': len(info['capabilities'])}
