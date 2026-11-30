"""One loopback organization request consumed by the actual candidate review UI."""

import hashlib
import json
from pathlib import Path

import browser_smoke as base
from browser_smoke_kb_merge import fixture_snapshot

INSTRUCTIONS = '合并重复表述，保留来源支持的事实。'
BODY = '<script>window.organizationInjected=true</script>\n' + '模型整理的待审正文🙂\n' * 1200


def organization_reply(fixture, n, body):
    expected = getattr(fixture, 'organization_expected', None)
    base.require(expected is not None and n == 1, 'unexpected organization request or retry')
    messages = body.get('messages', [])
    base.require('tools' not in body and 'tool_choice' not in body and len(messages) == 2
                 and messages[0].get('role') == 'system' and messages[1].get('role') == 'user',
                 'organization must be isolated from chat history and tools')
    prefix = "User's organization request:\n" + INSTRUCTIONS + '\n\nFrozen reference data (JSON):\n'
    base.require(messages[1].get('content', '').startswith(prefix), 'explicit organization instructions differ')
    frozen = json.loads(messages[1]['content'][len(prefix):])
    base.require(frozen['parent_job_id'] == expected['parent_job_id']
                 and frozen['parent_plan_digest'] == expected['parent_plan_digest']
                 and len(frozen['targets']) == 1
                 and frozen['targets'][0]['primary_source_item_id'] == expected['source_id']
                 and frozen['targets'][0]['source_item_ids'] == [expected['source_id']]
                 and frozen['original_sources'][0]['source_ref'] == expected['source_id']
                 and frozen['original_sources'][0]['fields']['body'] == expected['body'],
                 'organization frozen source, parent or fixed primary differs')
    with fixture.lock:
        fixture.organization_input_verified = True
    output = {'version': 1, 'edits': [{'source_item_id': expected['source_id'], 'fields': {
        'title': 'Browser organized pending', 'body': BODY, 'process': 'Organized process',
        'structure': 'Organized structure', 'relation_summary': 'Organized relation summary'}}]}
    return n, {'role': 'assistant', 'content': json.dumps(output, ensure_ascii=False)}, 'stop'


def organization_capability_count(capabilities: list[str]) -> int:
    """Require the four capabilities used by the organization panel."""
    actual = set(capabilities)
    missing = {'kb.merge.candidate.organize' + suffix for suffix in ('', '.get', '.cancel', '.list')} - actual
    base.require(not missing, f'missing KB organization capabilities: {sorted(missing)}')
    base.require(len(capabilities) == len(actual), 'duplicate KB organization capabilities')
    return len(actual)


def exercise_kb_organization(ui, endpoint, token, workspace, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    base.require(owned.is_relative_to((base.ROOT / 'tmp').resolve()) and owned.name == 'workspace'
                 and owned.parent.name.startswith('browser-smoke-'), 'organization fixture ownership mismatch')
    report['boundaries'] = {'provider': 'loopback only', 'real_provider_calls': 0,
                            'fixture': 'public API creates source only; UI plans, invokes model, reloads, reads and applies'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('organization login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('organization login ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', 'Organization accounting')
    ui.click('#create-session-btn')
    ui.check('organization accounting session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('organization KB loaded', "!document.querySelector('#settings-kb-category-create').disabled")

    request_id = 99000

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
                     'organization fixture API failed: ' + method)
        return reply['result']

    category = call('kb.category.create', {'name': 'Organization fixture'})['category']['id']
    source_body = '<script>window.organizationSourceInjected=true</script> Original meaning'
    source = call('kb.item.create', {'category_id': category, 'title': 'Original draft', 'body': source_body,
                                   'process': 'Process', 'structure': 'Structure', 'relation_summary': 'Relation',
                                   'status': 'draft', 'related_labels': ['preserved']})['item']['id']
    before = fixture_snapshot(workspace, [source], source)
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;return true;")
    ui.check('organization cannot start without read authorization and a saved candidate',
             "document.querySelector('#settings-kb-organization-start').disabled&&document.querySelector('#settings-kb-organization-list').disabled")
    ui.click('#settings-kb-grant-read')
    ui.check('organization read authorization is explicit', "!document.querySelector('#settings-kb-organization-list').disabled")
    ui.navigate_panel('#settings-kb-merge-candidate-read')
    ui.js("const e=document.querySelector('#settings-kb-merge-candidates');e.open=true;e.scrollIntoView({block:'start'});return true;")
    ui.click('#settings-kb-merge-candidate-read')
    ui.check('organization source draft listed', "!!document.querySelector('[data-merge-candidate-id=\"' + arguments[0] + '\"]')".replace('arguments[0]', json.dumps(source)))
    ui.click('[data-merge-candidate-kind="draft"][data-merge-candidate-id="' + source + '"]')
    ui.click('#settings-kb-merge-candidate-preview')
    ui.check('organization candidate preview ready', "!document.querySelector('#settings-kb-merge-candidate-plan').disabled")
    ui.click('#settings-kb-merge-candidate-plan')
    ui.check('organization parent saved for review', "window.smokeObservations.rpc.some(x=>x.method==='kb.merge.candidate.plan'&&x.result)&&!document.querySelector('#settings-kb-organization-model').disabled")
    parent = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.plan'&&x.result).at(-1).result.job;")
    fixture.organization_expected = {'parent_job_id': parent['id'], 'parent_plan_digest': parent['plan_digest'], 'source_id': source, 'body': source_body}
    choice = ui.js("return [...document.querySelector('#settings-kb-organization-model').options].find(o=>o.value&&!o.disabled)?.value;")
    base.require(isinstance(choice, str), 'organization has no explicit enabled model choice')
    ui.select('#settings-kb-organization-model', choice)
    ui.type('#settings-kb-organization-instructions', INSTRUCTIONS)
    ui.check('organization starts with read grant only and exact current accounting session', "!document.querySelector('#settings-kb-organization-start').disabled&&document.querySelector('#settings-kb-organization-accounting').textContent.includes('Organization accounting')")
    ui.click('#settings-kb-organization-start')
    ui.check('organization saved operation is visible without applying its parent', "!document.querySelector('#settings-kb-organization-refresh').disabled&&document.querySelector('#settings-kb-merge-candidate-apply').disabled&&document.querySelector('#settings-kb-merge-cancel').disabled")
    # User-style explicit status reads; they are not a resend of the model request.
    for _ in range(10):
        ui.click('#settings-kb-organization-refresh')
        base.wait_for('organization status response', lambda: ui.js("return !document.querySelector('#settings-kb-organization-refresh').disabled;"))
        if ui.js("return !document.querySelector('#settings-kb-organization-open').disabled;"):
            break
    ui.check('completed organization waits for explicit opening', "!document.querySelector('#settings-kb-organization-open').disabled&&document.querySelector('#settings-kb-merge-job-meta').textContent.includes(" + json.dumps(parent['id']) + ")")
    operation = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.organize.get'&&x.result).at(-1).result;")
    base.require(operation['status'] == 'completed', 'organization did not save a candidate')
    pending = fixture_snapshot(workspace, [source], source)
    base.require(pending == {**before, 'jobs': before['jobs'] + 2}, 'organization changed source or global content before review')
    old = call('kb.merge.get', {'job_id': parent['id']})['job']
    base.require(old['status'] == 'cancelled' and old['candidate_review'] == parent['candidate_review'], 'parent replacement lost original content')
    report['checks'].append('one-shot organization only saves a child and preserves original source and parent content')
    ui.js("document.querySelector('#settings-kb-organization').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'organization-completed-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=920)
    ui.check('organization controls and metadata fit the narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+1')
    ui.snapshot(output, 'organization-completed-narrow', 438, 920, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)

    (output / 'browser-before-reload.json').write_text(
        json.dumps(ui.js('return window.smokeObservations;'), ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.check('organization reload reconnects to the session list', "!document.querySelector('#app-view').hidden&&document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.check('organization reload rechecks the same authenticated clients live read grant',
             "window.smokeObservations.rpc.some(x=>x.method==='grant.list'&&x.result?.grants?.some(g=>g.scope==='read'))"
             "&&!document.querySelector('#settings-kb-organization-list').disabled&&!window.smokeObservations.rpc.some(x=>x.method==='grant.grant')")
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;return true;")
    ui.click('#settings-kb-organization-list')
    ui.check('organization history is discoverable after reload without a remembered operation', "document.querySelector('#settings-kb-organization-records').textContent.includes(" + json.dumps(operation['operation_id']) + ")&&document.querySelector('#settings-kb-organization-open').disabled")
    ui.click('#settings-kb-organization-records button')
    ui.check('organization record explicitly selected after reload', "!document.querySelector('#settings-kb-organization-open').disabled")
    ui.click('#settings-kb-organization-open')
    ui.check('organization child opens as a fresh unconfirmed candidate', "document.querySelector('#settings-kb-merge-job-meta').textContent.includes(" + json.dumps(operation['candidate_job_id']) + ")&&document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('已确认 0 / 1')")
    child = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).at(-1).result.job;")
    target = next(u['target_id'] for u in child['units'] if u['kind'] == 'item')
    ui.click('#settings-kb-grant-write')
    ui.click('[data-candidate-review-target="' + target + '"]')
    ui.check('organization output must be read completely before confirmation', "document.querySelector('#settings-kb-merge-target-read-progress').textContent.includes('正文')&&document.querySelector('#settings-kb-merge-target-confirm').disabled")
    review = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review'&&x.result).at(-1).result;")
    for field, summary in review['fields'].items():
        if not summary['truncated']:
            continue
        ui.js("document.querySelector(arguments[0]).open=true;return true;", '[data-candidate-target-field="' + field + '"]')
        seen = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length;")
        ui.click('[data-candidate-target-read="' + field + '"]')
        chunks = []
        while True:
            base.wait_for('organization full field page', lambda: ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).length>" + str(seen) + "&&!document.querySelector('#settings-kb-merge-target-review-first').disabled;"))
            part = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.candidate.review.content'&&x.result).at(-1).result;")
            base.require(part['field'] == field and part['review']['target_item_id'] == target, 'organization field identity differs')
            chunks.append(part['text'])
            seen += 1
            if part['eof']:
                break
            ui.click('#settings-kb-merge-target-review-next')
        complete = ''.join(chunks).encode('utf-8')
        base.require(len(complete) == summary['bytes'] and hashlib.sha256(complete).hexdigest() == summary['sha256'], 'organization complete field fingerprint differs')
        if field == 'body':
            base.require(complete == BODY.encode('utf-8'), 'model output differs from reviewed body')
    ui.check('organization output is literal and requires explicit confirmation', "window.organizationInjected!==true&&window.organizationSourceInjected!==true&&!document.querySelector('#settings-kb-merge-target-confirm').disabled&&document.querySelector('#settings-kb-merge-candidate-apply').disabled")
    ui.click('#settings-kb-merge-target-confirm')
    ui.click('#settings-kb-merge-candidate-apply')
    ui.check('organization child applies only after full reading and explicit target confirmation', "document.querySelector('#settings-kb-merge-candidate-confirmations').textContent.includes('已完成 1 个目标')")
    final = fixture_snapshot(workspace, [source, target], target)
    base.require(final['items'][source] == before['items'][source] and final['item_labels'][source] == before['item_labels'][source]
                 and final['proposals'] == before['proposals'] and final['item_count'] == before['item_count'] + 1
                 and final['items'][target]['body'] == BODY and final['labels'] == ['preserved'], 'organization apply changed source or lost text/collections')
    capability_count = organization_capability_count(call('system.info', {})['capabilities'])
    with fixture.lock:
        base.require(fixture.count == 1 and fixture.rejected == 0 and fixture.errors == 0 and fixture.organization_input_verified,
                     'organization request count, frozen input or fixture errors differ')
    ui.check('organization browser has no script or asynchronous errors', 'window.smokeObservations.errors===0')
    report['checks'].append('exactly one tool-free model request, full generated body and preserved source/labels verified')
    report['organization'] = {'operation_id': operation['operation_id'], 'parent_job_id': parent['id'], 'candidate_job_id': child['id'],
        'model_requests': 1, 'reloaded_from_server_list': True, 'body_bytes': len(BODY.encode('utf-8')),
        'body_sha256': hashlib.sha256(BODY.encode('utf-8')).hexdigest(), 'source_unchanged': True, 'capabilities': capability_count}
