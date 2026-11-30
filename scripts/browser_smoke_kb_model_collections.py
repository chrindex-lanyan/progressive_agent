"""Model collection changes and human approval in the isolated global fixture."""
import browser_smoke as base

NOTE = '<script>window.modelCollectionInjected=true</script> MODEL_COLLECTION_NOTE'


def seed(call, target, category):
    endpoint = call('kb.item.create', {'scope': 'global', 'category_id': category,
        'title': 'MODEL_COLLECTION_ENDPOINT', 'body': 'endpoint', 'process': 'p',
        'structure': 's', 'relation_summary': 'r', 'status': 'active'})['item']
    evidence = [call('kb.evidence.add', {'scope': 'global', 'item_id': target,
        'kind': 'manual', 'locator': 'source ' + str(i), 'excerpt': 'original ' + str(i)})['evidence']
        for i in range(6)]

    def relation(source, destination, kind, direction, links):
        return call('kb.relation.create', {'scope': 'global', 'from_item_id': source,
            'to_item_id': destination, 'relation_type': kind, 'direction': direction,
            'process_note': 'original process', 'structure_note': 'retained structure',
            'confidence': 0.5, 'evidence_ids': links})['relation']

    incoming = relation(endpoint['id'], target, 'association', 'forward', [])
    shapes = [(kind, direction) for kind in ['association', 'evolution']
        for direction in ['forward', 'reverse', 'bidirectional']] + [('causal', 'forward'), ('dependency', 'forward')]
    outgoing = [relation(target, endpoint['id'], kind, direction, [evidence[0]['id']] if i == 0 else [])
        for i, (kind, direction) in enumerate(shapes)]
    return {'endpoint': endpoint['id'], 'evidence': evidence, 'outgoing': outgoing, 'incoming': incoming}


def candidate(fixture, source_result, endpoint_result):
    data = fixture.model_collections
    base.require(source_result.get('truncated') is True, 'model collection source must be truncated')
    source = source_result['item']
    endpoint = endpoint_result.get('item', {})
    base.require(endpoint.get('id') == data['endpoint'] and isinstance(endpoint.get('revision'), int),
                 'model endpoint revision was not read')
    # Derive update identities from actual model-visible data, never the seed.
    evidence = source['evidence']
    relations = [r for r in source['relations'] if r['from_item_id'] == source['id']]
    update = next(r for r in relations if r['id'] == data['outgoing'][0]['id'])
    remove = next(r for r in relations if r['id'] == data['outgoing'][1]['id'])
    keys = ['id', 'to_item_id', 'relation_type', 'direction', 'process_note', 'structure_note', 'confidence', 'evidence_ids']
    changed = {key: update[key] for key in keys}
    changed['process_note'] = NOTE
    addition = dict(changed, relation_type='composition', process_note='new relation')
    addition.pop('id')
    return {'evidence': {'upsert': [dict(id=evidence[0]['id'], kind='manual', locator='changed source', excerpt='MODEL_COLLECTION_EVIDENCE'),
            dict(kind='manual', locator='added source', excerpt='new evidence')], 'remove': [evidence[1]['id']]},
        'relations': {'upsert': [changed, addition], 'remove': [remove['id']],
            'endpoint_revisions': [{'item_id': endpoint['id'], 'revision': endpoint['revision']}]}}


def review(ui, call, fixture, proposal, output, report):
    ui.check('model collection differences are reviewable before application',
        "document.querySelector('#settings-kb-review-diff').textContent.includes('MODEL_COLLECTION_EVIDENCE')&&document.querySelector('#settings-kb-review-diff').textContent.includes('MODEL_COLLECTION_NOTE')&&!document.querySelector('#settings-kb-review-approve').disabled&&window.modelCollectionInjected!==true")
    ui.navigate_panel('.settings-kb-relation-diff')
    ui.js("document.querySelector('.settings-kb-relation-diff').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'model-collections-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('.settings-kb-relation-diff').scrollIntoView({block:'start'});return true;")
    ui.check('model collection review fits narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+2')
    ui.snapshot(output, 'model-collections-narrow', 438, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.navigate_panel('#settings-kb-review-approve')
    ui.click('#settings-kb-review-approve')
    ui.check('model collections approved by human review', "document.querySelector('#settings-kb-review-approve').disabled")
    after = call('kb.item.get', {'scope': 'global', 'id': fixture.global_write_item['id']})['item']
    data = fixture.model_collections
    base.require(after['revision'] == fixture.global_write_item['revision'] + 1
        and len(after['evidence']) == 6 and len(after['relations']) == 9
        and all(row in after['evidence'] for row in data['evidence'][4:])
        and data['incoming'] in after['relations']
        and data['outgoing'][-1] in after['relations']
        and next(row for row in after['relations'] if row['id'] == data['outgoing'][0]['id'])['process_note'] == NOTE
        and call('kb.proposal.get', {'scope': 'global', 'proposal_id': proposal['id']})['proposal']['status'] == 'approved',
        'model collection approval lost retained records or failed atomic revision')
    report['model_collections'] = {'approved': True, 'changes': 6, 'evidence': 6, 'relations': 9,
        'unseen_evidence_retained': 2, 'unseen_relation_retained': 1, 'incoming_retained': 1}
