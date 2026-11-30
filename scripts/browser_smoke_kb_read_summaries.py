"""Search and graph summaries, using the granted global model-read scenario."""
import json

import browser_smoke as base

PROCESS = '过程摘要 <script>window.readSummaryInjected=true</script> ' + '资料🙂' * 60
STRUCTURE = '组成与层级 summary structure'
RELATION = '关联知识 summary relation'


def seed(call, fixture):
    target = fixture.global_item
    call('kb.item.update', {'scope': 'global', 'id': target['id'], 'expected_revision': target['revision'],
        'process': PROCESS, 'structure': STRUCTURE, 'relation_summary': RELATION})
    endpoint = call('kb.item.create', {'scope': 'global', 'category_id': target['category_id'],
        'title': 'Summary endpoint', 'body': 'endpoint body', 'process': 'endpoint source',
        'structure': 'endpoint parts', 'relation_summary': 'endpoint related', 'status': 'active'})['item']
    draft = call('kb.item.create', {'scope': 'global', 'category_id': target['category_id'],
        'title': 'Draft excluded from search summaries', 'body': 'draft', 'status': 'draft'})['item']
    for kind in ['causal', 'dependency', 'composition', 'association', 'evolution']:
        call('kb.relation.create', {'scope': 'global', 'from_item_id': target['id'],
            'to_item_id': draft['id'] if kind == 'evolution' else endpoint['id'], 'relation_type': kind,
            'direction': 'forward', 'process_note': 'private full note', 'structure_note': 'private full structure'})
    fixture.global_item = call('kb.item.get', {'scope': 'global', 'id': target['id']})['item']
    fixture.read_summaries = {'endpoint': endpoint['id'], 'draft': draft['id']}


def verify_model(fixture, search):
    hit = search['hits'][0]
    summary = hit['three_elements']['process']
    base.require(hit['revision'] == fixture.global_item['revision']
        and summary['bytes'] == len(PROCESS.encode()) and summary['truncated'] is True
        and PROCESS.startswith(summary['text']) and 0 < len(summary['text'].encode()) <= 128
        and hit['three_elements']['structure'] == {'text': STRUCTURE, 'bytes': len(STRUCTURE.encode()), 'truncated': False},
        'model did not receive current bounded three-element summaries')
    relations = hit['relations']
    base.require(relations['active_endpoints_only'] is True and relations['total'] == 4
        and relations['omitted'] == 1 and len(relations['items']) == 3
        and all(row['to_item_id'] == fixture.read_summaries['endpoint'] for row in relations['items']),
        'model relation summary lost actual count or included a draft endpoint')


def exercise(ui, call, fixture, output, report):
    ui.menu_click_js('#settings-btn')
    ui.click('#settings-tab-kb')
    ui.select('#settings-kb-scope', 'global')
    ui.click('#settings-kb-refresh')
    ui.check('summary global list loaded', "!document.querySelector('#settings-kb-search').disabled")
    ui.navigate_panel('#settings-kb-search-query')
    ui.type('#settings-kb-search-query', 'GLOBAL_READ_FIXTURE')
    before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get').length;")
    ui.click('#settings-kb-search')
    ui.check('search displays bounded literal summaries and relation omissions', """(() => {
      const box=document.querySelector('#settings-kb-search-results');
      return box.querySelectorAll('.settings-kb-search-hit').length===1
        &&box.querySelectorAll('[data-kb-summary-field]').length===3
        &&box.textContent.includes('过程摘要 <script>window.readSummaryInjected=true</script>')
        &&box.textContent.includes('摘要有省略')&&box.textContent.includes('4 条 · 显示 3 条 · 省略 1 条')
        &&window.readSummaryInjected!==true;
    })()""")
    base.require(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get').length;") == before,
                 'summary rendering issued an implicit detail read')
    ui.js("document.querySelector('#settings-kb-search-results').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'read-summary-search-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('#settings-kb-search-results').scrollIntoView({block:'start'});return true;")
    ui.check('summary search fits narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+2')
    ui.snapshot(output, 'read-summary-search-narrow', 438, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-kb-search-results button')
    ui.check('summary result opens the exact target', "document.querySelector('#settings-kb-item-title').value===" + json.dumps(fixture.global_item['title']))
    ui.navigate_panel('#settings-kb-graph-details')
    ui.js("for(const e of document.querySelectorAll('[id^=settings-kb-graph-type-]'))if(e.type==='checkbox')e.checked=e.id==='settings-kb-graph-type-causal';return true;")
    ui.click('#settings-kb-graph-open')
    ui.check('graph has filtered edges and bounded node summaries', """(() => {
      const graph=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).at(-1)?.result;
      const box=document.querySelector('#settings-kb-graph-nodes');
      return graph?.nodes.length===2&&graph.edges.length===1&&graph.edges[0].relation_type==='causal'
        &&graph.within_depth_complete&&box.querySelectorAll('[data-kb-summary-field]').length===6
        &&box.textContent.includes('过程摘要')&&box.textContent.includes('摘要有省略')
        &&window.readSummaryInjected!==true;
    })()""")
    ui.js("document.querySelector('#settings-kb-graph-nodes').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'read-summary-graph-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('#settings-kb-graph-nodes').scrollIntoView({block:'start'});return true;")
    ui.check('summary graph fits narrow viewport', 'document.documentElement.scrollWidth<=window.innerWidth+2')
    ui.snapshot(output, 'read-summary-graph-narrow', 438, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.select('#settings-kb-scope', 'workspace')
    ui.check('scope switch clears global search and graph summaries', "!document.querySelector('#settings-kb-search-results').textContent.includes('过程摘要')&&!document.querySelector('#settings-kb-graph-nodes').textContent.includes('过程摘要')")
    ui.click('#settings-close')
    report['read_summaries'] = {'model_verified': True, 'relations': 4, 'shown': 3, 'omitted': 1,
        'graph_nodes': 2, 'graph_edges': 1, 'implicit_detail_reads': 0}
