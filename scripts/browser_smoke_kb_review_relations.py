"""Complete proposal relation comparison inside the owned global-write fixture."""
import browser_smoke as base


def exercise_review_relations(ui, call, target, category, output, report):
    kinds = ['causal', 'composition', 'dependency', 'association', 'evolution']
    endpoints = [call('kb.item.create', {'scope': 'global', 'category_id': category,
        'title': 'Review endpoint ' + str(i), 'body': 'endpoint', 'process': 'p', 'structure': 's',
        'relation_summary': 'r', 'status': 'active'})['item']['id'] for i in range(40)]

    def relation(source, destination, kind, process):
        return call('kb.relation.create', {'scope': 'global', 'from_item_id': source,
            'to_item_id': destination, 'relation_type': kind, 'direction': 'forward',
            'process_note': process, 'structure_note': 'retained structure', 'confidence': 0.5,
            'evidence_ids': []})['relation']

    incoming = relation(endpoints[0], target, 'association', 'INCOMING_RETAINED')
    outgoing = [relation(target, endpoints[i // 5], kinds[i % 5],
        'REVIEW_CURRENT_TAIL' if i == 199 else 'current ' + str(i)) for i in range(200)]
    before = call('kb.item.get', {'scope': 'global', 'id': target})['item']
    base.require(len(before['relations']) == 200 and outgoing[-1]['id'] not in {r['id'] for r in before['relations']},
                 'review collection fixture did not exceed the detail snapshot')
    revisions = [{'item_id': endpoint, 'revision': call('kb.item.get', {'scope': 'global', 'id': endpoint})['item']['revision']}
                 for endpoint in endpoints]
    keep = {key: outgoing[-1][key] for key in ['id', 'to_item_id', 'relation_type', 'direction',
        'process_note', 'structure_note', 'confidence', 'evidence_ids']}
    keep['process_note'] = '<script>window.relationReviewInjected=true</script> REVIEW_CANDIDATE_TAIL'
    proposal = call('kb.proposal.create', {'scope': 'global', 'target_item_id': target,
        'base_revision': before['revision'], 'reason': 'Review the complete relation replacement',
        'candidate': {'relations': [keep], 'relation_endpoint_revisions': revisions}})['proposal']
    ui.navigate_panel('#settings-kb-review-refresh')
    ui.click('#settings-kb-review-refresh')
    ui.check('complete relation proposal is listed', "!!document.querySelector('#settings-kb-review-list [data-proposal-id=\"" + proposal['id'] + "\"]')")
    ui.click('#settings-kb-review-list [data-proposal-id="' + proposal['id'] + '"] button')
    ui.check('truncated relation comparison cannot be approved',
        "document.querySelector('#settings-kb-review-diff').textContent.includes('暂不标记新增')&&document.querySelector('#settings-kb-review-approve').disabled&&!document.querySelector('#settings-kb-review-reject').disabled")
    ui.navigate_panel('[data-review-relations-action="read"]')
    ui.click('[data-review-relations-action="read"]')
    ui.check('all relation pages compare the previously missing tail',
        "document.querySelector('#settings-kb-review-diff').textContent.includes('active 出边 200 条 · candidate 1 条 · added 0 · modified 1 · removed 199')&&document.querySelector('#settings-kb-review-diff').textContent.includes('REVIEW_CURRENT_TAIL')&&!document.querySelector('#settings-kb-review-approve').disabled")
    pages = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query').map(x=>x.params);")
    base.require([p['offset'] for p in pages] == [0, 100, 200] and pages[1]['snapshot'] == pages[2]['snapshot'],
                 'review relation requests did not share the same snapshot')
    ui.navigate_panel('.settings-kb-relation-diff')
    ui.js("document.querySelector('.settings-kb-relation-diff').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'review-relations-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=1000)
    ui.navigate_panel('.settings-kb-relation-diff')
    ui.js("document.querySelector('.settings-kb-relation-diff').scrollIntoView({block:'start'});return true;")
    ui.check('complete relation review stays literal and fits narrow viewport',
        "window.relationReviewInjected!==true&&document.documentElement.scrollWidth<=window.innerWidth+2")
    ui.snapshot(output, 'review-relations-narrow', 438, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.navigate_panel('#settings-kb-review-approve')
    ui.click('#settings-kb-review-approve')
    ui.check('complete relation proposal approved by the review UI', "document.querySelector('#settings-kb-review-approve').disabled")
    after = call('kb.item.get', {'scope': 'global', 'id': target})['item']
    base.require(after['revision'] == before['revision'] + 1
        and {row['id'] for row in after['relations']} == {incoming['id'], outgoing[-1]['id']}
        and next(row for row in after['relations'] if row['id'] == keep['id'])['process_note'] == keep['process_note']
        and call('kb.proposal.get', {'scope': 'global', 'proposal_id': proposal['id']})['proposal']['status'] == 'approved',
        'complete relation approval did not preserve incoming and apply exact outgoing replacement')
    report['review_relations'] = {'pages': 3, 'current_relations': 201, 'outgoing': 200,
        'modified': 1, 'removed': 199, 'incoming_retained': 1, 'approved': True}
