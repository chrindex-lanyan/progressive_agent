"""Workspace KB incident relation snapshots and paged queries in the default browser smoke."""

import json
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import browser_smoke as base


def exercise_kb_incident_snapshot(
    ui: Any, output: Path,
    graph_create_item: Callable[[str], str],
    graph_select_item: Callable[[str], None],
    graph_create_relation: Callable[[str, str, str, str], str],
) -> tuple[str, str]:
    graph_root_id = graph_create_item('Graph root')
    graph_child_id = graph_create_item('Graph child')
    graph_grand_id = graph_create_item('Graph grand')
    graph_root_child_relation = graph_create_relation('Graph root', graph_child_id, 'causal', 'forward')
    graph_create_relation('Graph child', graph_grand_id, 'causal', 'forward')
    graph_child_root_relation = graph_create_relation('Graph child', graph_root_id, 'association', 'bidirectional')
    graph_grand_root_relation = graph_create_relation('Graph grand', graph_root_id, 'association', 'forward')
    graph_create_relation('Graph grand', graph_child_id, 'association', 'reverse')
    incident_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
    incident_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
    graph_select_item('Graph root')
    base.wait_for('incident root rows rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-relations').children.length===3;"))
    incident_item_get_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
    incident_relation_list_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
    ui.check('kb incident list maps all three direct item.get relations and no extra RPC', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const byId=Object.fromEntries(rows.map(row=>[row.getAttribute('data-relation-id'),row]));
          const outgoing=byId[""" + json.dumps(graph_root_child_relation) + """];
          const bidirectional=byId[""" + json.dumps(graph_child_root_relation) + """];
          const incoming=byId[""" + json.dumps(graph_grand_root_relation) + """];
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.id===""" + json.dumps(graph_root_id) + """)?.result?.item;
          const expectedOrder=(get?.relations||[]).map(r=>r.id);
          return rows.length===3 && !!outgoing && !!bidirectional && !!incoming
            && JSON.stringify(rows.map(row=>row.getAttribute('data-relation-id')))===JSON.stringify(expectedOrder)
            && outgoing.getAttribute('data-stored-from')===""" + json.dumps(graph_root_id) + """
            && outgoing.getAttribute('data-stored-to')===""" + json.dumps(graph_child_id) + """
            && outgoing.getAttribute('data-direction')==='forward'
            && outgoing.getAttribute('data-storage-role')==='outgoing'
            && outgoing.getAttribute('data-logical-role')==='outgoing'
            && outgoing.getAttribute('data-other-item-id')===""" + json.dumps(graph_child_id) + """
            && bidirectional.getAttribute('data-stored-from')===""" + json.dumps(graph_child_id) + """
            && bidirectional.getAttribute('data-stored-to')===""" + json.dumps(graph_root_id) + """
            && bidirectional.getAttribute('data-direction')==='bidirectional'
            && bidirectional.getAttribute('data-storage-role')==='incoming'
            && bidirectional.getAttribute('data-logical-role')==='bidirectional'
            && bidirectional.getAttribute('data-other-item-id')===""" + json.dumps(graph_child_id) + """
            && incoming.getAttribute('data-stored-from')===""" + json.dumps(graph_grand_id) + """
            && incoming.getAttribute('data-stored-to')===""" + json.dumps(graph_root_id) + """
            && incoming.getAttribute('data-direction')==='forward'
            && incoming.getAttribute('data-storage-role')==='incoming'
            && incoming.getAttribute('data-logical-role')==='incoming'
            && incoming.getAttribute('data-other-item-id')===""" + json.dumps(graph_grand_id) + """
            && inc.getAttribute('data-incident-source')==='kb.item.get'
            && inc.getAttribute('data-incident-returned')==='3'
            && inc.getAttribute('data-incident-complete')==='snapshot'
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('3 条关系')
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('存储：出边 1 · 入边 2')
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('逻辑：出边 1 · 入边 1 · 双向 1')
            && document.querySelector('#settings-kb-relations').textContent.includes('grand')
            && document.querySelector('#settings-kb-relations').textContent.includes('→');
        })()""")
    ui.check('incident projection added no item.get or relation.list RPC', str(incident_item_get_after) + "===" + str(incident_item_get_before) + "+1 && " + str(incident_relation_list_after) + "===" + str(incident_relation_list_before))
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-incidents', 1440, 1000, verify=False)
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'narrow-dialog-kb-incidents', 438, 900, verify=False)
    ui.check('narrow incident list has no horizontal overflow', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return document.documentElement.scrollWidth<=window.innerWidth+1
            && inc.scrollWidth<=inc.clientWidth+1
            && document.querySelector('#settings-kb-relations').children.length===3;
        })()""")
    incident_paged_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    incident_paged_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
    incident_paged_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
    ui.click('#settings-kb-incident-read')
    base.wait_for('incident paged rows rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.relation.query' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===3;"))
    ui.check('incident pager sends exactly one explicit query with scope/item/offset/limit and shows exact total/roles', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const byId=Object.fromEntries(rows.map(row=>[row.getAttribute('data-relation-id'),row]));
          const outgoing=byId[""" + json.dumps(graph_root_child_relation) + """];
          const bidirectional=byId[""" + json.dumps(graph_child_root_relation) + """];
          const incoming=byId[""" + json.dumps(graph_grand_root_relation) + """];
          const queries=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result);
          const q=queries.at(-1);
          const expectedOrder=(q?.result?.relations||[]).map(r=>r.id);
          return !!q && rows.length===3 && !!outgoing && !!bidirectional && !!incoming
            && JSON.stringify(rows.map(row=>row.getAttribute('data-relation-id')))===JSON.stringify(expectedOrder)
            && q.result.scope===document.querySelector('#settings-kb-scope').value
            && q.result.item_id===""" + json.dumps(graph_root_id) + """
            && q.result.total===3 && q.result.offset===0 && q.result.limit===50
            && q.result.relations.length===3
            && q.result.relations.every(r=>typeof r.created_at==='string' && typeof r.id==='string')
            && outgoing.getAttribute('data-logical-role')==='outgoing'
            && bidirectional.getAttribute('data-logical-role')==='bidirectional'
            && incoming.getAttribute('data-logical-role')==='incoming'
            && outgoing.getAttribute('data-storage-role')==='outgoing'
            && bidirectional.getAttribute('data-storage-role')==='incoming'
            && incoming.getAttribute('data-storage-role')==='incoming'
            && !!q && Object.keys(q.params).sort().join(',')==='direction,item_id,limit,offset,relation_type,scope'
            && q.params.direction==='all' && q.params.relation_type===null
            && q.result.consistency==='scope_revision' && typeof q.result.snapshot==='string'
            && q.params.scope===document.querySelector('#settings-kb-scope').value
            && q.params.item_id===""" + json.dumps(graph_root_id) + """
            && q.params.offset===0 && q.params.limit===50
            && inc.getAttribute('data-incident-mode')==='paged'
            && inc.getAttribute('data-incident-source')==='kb.relation.query'
            && inc.getAttribute('data-incident-returned')==='3'
            && inc.getAttribute('data-incident-total')==='3'
            && inc.getAttribute('data-incident-offset')==='0'
            && inc.getAttribute('data-incident-limit')==='50'
            && inc.getAttribute('data-incident-complete')==='paged'
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('1–3 / 共 3 条')
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('第 1/1 页')
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('当前筛选共 3 条关系')
            && document.querySelector('#settings-kb-incident-refresh').disabled===false
            && document.querySelector('#settings-kb-incident-return').disabled===false
            && document.querySelector('#settings-kb-incident-read').disabled===true
            && document.querySelector('#settings-kb-incident-prev').disabled===true
            && document.querySelector('#settings-kb-incident-next').disabled===true
            && document.querySelector('#settings-kb-incident-page-size').value==='50';
        })()""")
    incident_paged_query_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    incident_paged_item_get_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
    incident_paged_relation_list_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
    ui.check('incident pager added exactly one query and no item.get or relation.list RPC', str(incident_paged_query_after) + "===" + str(incident_paged_query_before) + "+1 && " + str(incident_paged_item_get_after) + "===" + str(incident_paged_item_get_before) + " && " + str(incident_paged_relation_list_after) + "===" + str(incident_paged_relation_list_before))
    ui.check('narrow paged incident list has no horizontal overflow', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return document.documentElement.scrollWidth<=window.innerWidth+1
            && inc.scrollWidth<=inc.clientWidth+1
            && document.querySelector('#settings-kb-relations').children.length===3
            && document.querySelector('#settings-kb-incident-pager').scrollWidth<=document.querySelector('#settings-kb-incident-pager').clientWidth+1;
        })()""")
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'narrow-dialog-kb-incidents-paged', 438, 900, verify=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    time.sleep(0.2)
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-incidents-paged', 1440, 1000, verify=False)
    incident_return_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    ui.click('#settings-kb-incident-return')
    base.wait_for('incident snapshot restored after pager', lambda: ui.js(
        "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.item.get' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===3;"))
    incident_return_query_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    ui.check('returning to snapshot does not call kb.relation.query', str(incident_return_query_before) + "===" + str(incident_return_query_after))
    return graph_root_id, graph_grand_id


def exercise_kb_incident_pagination(
    ui: Any, output: Path, endpoint: str,
    graph_create_item: Callable[[str], str],
    graph_select_item: Callable[[str], None],
    graph_create_relation: Callable[[str, str, str, str], str],
    observe: Callable[[Any], None],
) -> str:
    ui.js("const s=document.querySelector('#settings-kb-item-page-size');s.value='50';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    base.wait_for('pager item list idle after page size 50', lambda: ui.js(
        "return document.querySelector('#settings-kb-item-create').disabled===false;"))
    # >200 and 1e6 boundary remain Rust/controller-only; this browser path is 21 rows with 20/1 pages.
    pager_root_id = graph_create_item('Pager root')
    pager_target_ids = [graph_create_item('Pager target 1'), graph_create_item('Pager target 2'),
        graph_create_item('Pager target 3'), graph_create_item('Pager target 4'),
        graph_create_item('Pager target 5'), graph_create_item('Pager target 6'),
        graph_create_item('Pager target 7')]
    for pager_target in pager_target_ids:
        for pager_direction in ('forward', 'reverse', 'bidirectional'):
            graph_create_relation('Pager root', pager_target, 'association', pager_direction)
    graph_select_item('Pager root')
    base.wait_for('pager root snapshot has 21 rows', lambda: ui.js(
        "return document.querySelector('#settings-kb-relations').children.length===21;"))
    pager_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    pager_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
    pager_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
    ui.check('pager root snapshot has 21 rows and page-size change stays snapshot with zero query', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return inc.getAttribute('data-incident-mode')==='snapshot'
            && inc.getAttribute('data-incident-source')==='kb.item.get'
            && inc.getAttribute('data-incident-returned')==='21'
            && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length===""" + str(pager_query_before) + """;
        })()""")
    ui.js("const s=document.querySelector('#settings-kb-incident-page-size');s.value='20';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.check('pager snapshot page-size change issues no query and keeps 21 rows', """(() => {
          return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.item.get'
            && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length===""" + str(pager_query_before) + """;
        })()""")
    ui.click('#settings-kb-incident-read')
    base.wait_for('pager page1 rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.relation.query' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20;"))
    pager_query_after_page1 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    ui.check('pager page1 has 20 rows, total21, offset0, limit20 and q.result order', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          const expected=(q?.result?.relations||[]).map(r=>r.id);
          return !!q && rows.length===20 && q.result.total===21 && q.result.offset===0 && q.result.limit===20
            && q.result.relations.length===20
            && q.result.scope===document.querySelector('#settings-kb-scope').value
            && q.result.item_id===""" + json.dumps(pager_root_id) + """
            && JSON.stringify(rows.map(row=>row.getAttribute('data-relation-id')))===JSON.stringify(expected)
            && inc.getAttribute('data-incident-returned')==='20'
            && inc.getAttribute('data-incident-total')==='21'
            && inc.getAttribute('data-incident-offset')==='0'
            && inc.getAttribute('data-incident-limit')==='20'
            && inc.getAttribute('data-incident-complete')==='paged'
            && document.querySelector('#settings-kb-incident-next').disabled===false
            && document.querySelector('#settings-kb-incident-prev').disabled===true
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('1–20');
        })()""")
    ui.check('pager page1 added no item.get or relation.list RPC', str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(pager_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(pager_relation_list_before))
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-pager-incidents', 1440, 1000, verify=False)
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.check('narrow pager page1 has no horizontal overflow', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return document.documentElement.scrollWidth<=window.innerWidth+1
            && inc.scrollWidth<=inc.clientWidth+1
            && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20;
        })()""")
    ui.snapshot(output, 'narrow-dialog-kb-pager-incidents', 438, 900, verify=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    time.sleep(0.2)
    ui.click('#settings-kb-incident-next')
    base.wait_for('pager page2 rendered', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===1;"))
    pager_query_after_page2 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    ui.check('pager page2 has one row, total21, offset20, limit20, next disabled/prev enabled and direct q.result row', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          const rel=q?.result?.relations?.[0];
          return !!q && !!rel && rows.length===1
            && q.result.total===21 && q.result.offset===20 && q.result.limit===20
            && q.result.relations.length===1
            && q.params.snapshot===q.result.snapshot
            && q.params.snapshot===window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result&&x.params.item_id===q.params.item_id&&x.params.offset===0).at(-1).result.snapshot
            && q.result.scope===document.querySelector('#settings-kb-scope').value
            && q.result.item_id===""" + json.dumps(pager_root_id) + """
            && rows[0].getAttribute('data-relation-id')===rel.id
            && rows[0].getAttribute('data-stored-from')===rel.from_item_id
            && rows[0].getAttribute('data-stored-to')===rel.to_item_id
            && rows[0].getAttribute('data-direction')===rel.direction
            && inc.getAttribute('data-incident-returned')==='1'
            && inc.getAttribute('data-incident-total')==='21'
            && inc.getAttribute('data-incident-offset')==='20'
            && inc.getAttribute('data-incident-limit')==='20'
            && document.querySelector('#settings-kb-incident-next').disabled===true
            && document.querySelector('#settings-kb-incident-prev').disabled===false
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('第 2/2 页');
        })()""")
    ui.check('pager page1/page2 added exactly two incident queries and no item.get or relation.list', str(pager_query_after_page2) + "===" + str(pager_query_before) + "+2 && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(pager_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(pager_relation_list_before))
    pager_return_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    ui.click('#settings-kb-incident-return')
    base.wait_for('pager snapshot restored with 21 rows', lambda: ui.js(
        "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.item.get' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21;"))
    pager_return_query_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
    ui.check('pager return restores 21 snapshot rows with zero additional incident query', str(pager_return_query_before) + "===" + str(pager_return_query_after))
    filter_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query').length;")
    ui.select('#settings-kb-incident-type', 'association')
    ui.select('#settings-kb-incident-direction', 'incoming')
    ui.check('relation filters clear old rows and wait for explicit query', "document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===0 && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query').length===" + str(filter_calls_before))
    ui.click('#settings-kb-incident-read')
    base.wait_for('filtered logical incoming relations', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===14;"))
    ui.check('relation filter includes reverse and bidirectional edges with exact total', """(() => {
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          return q.params.relation_type==='association' && q.params.direction==='incoming'
            && !Object.hasOwn(q.params,'snapshot') && q.result.total===14 && rows.length===14
            && q.result.relations.every(r=>r.relation_type==='association'&&r.direction!=='forward')
            && rows.filter(r=>r.dataset.logicalRole==='incoming').length===7
            && rows.filter(r=>r.dataset.logicalRole==='bidirectional').length===7;
        })()""")
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-incidents')
    ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
    ui.check('relation filter controls fit narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-kb-incident-filters').scrollWidth<=document.querySelector('#settings-kb-incident-filters').clientWidth+1")
    ui.snapshot(output, 'narrow-dialog-kb-relation-query', 438, 900, verify=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.select('#settings-kb-incident-type', '')
    ui.select('#settings-kb-incident-direction', 'all')
    ui.click('#settings-kb-incident-read')
    base.wait_for('unfiltered page ready before peer write', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20&&!document.querySelector('#settings-kb-incident-next').disabled;"))
    query_primary = ui.driver.current_window_handle
    query_handles = set(ui.driver.window_handles)
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
    base.wait_for('relation query peer tab created', lambda: len(set(ui.driver.window_handles)-query_handles) == 1)
    query_peer = next(iter(set(ui.driver.window_handles)-query_handles))
    ui.driver.switch_to_window(query_peer)
    base.wait_for('relation query peer authenticated', lambda: ui.js(
        "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
    observe(ui)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    # This peer tab writes workspace categories; select the workspace scope
    # explicitly because the library now opens on global by default.
    ui.select('#settings-kb-scope', 'workspace')
    base.wait_for('relation query peer KB ready', lambda: ui.js(
        "return document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-category-create').disabled;"))
    ui.type('#settings-kb-category-name', 'Relation query revision marker')
    ui.click('#settings-kb-category-create')
    base.wait_for('relation query peer write committed', lambda: ui.js(
        "return document.querySelector('#settings-kb-categories').textContent.includes('Relation query revision marker');"))
    ui.driver.close()
    ui.driver.switch_to_window(query_primary)
    ui.click('#settings-kb-incident-next')
    base.wait_for('stale relation page rejected', lambda: ui.js(
        "return document.querySelector('#settings-kb-incident-page-status').textContent.includes('资料库已变化');"))
    ui.check('peer write clears stale relations and disables navigation', "document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===0&&document.querySelector('#settings-kb-incident-next').disabled&&document.querySelector('#settings-kb-incident-prev').disabled")
    ui.click('#settings-kb-incident-refresh')
    base.wait_for('relation query explicitly restarted after peer write', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20;"))
    ui.check('relation query refresh restarts first page without old snapshot', """(() => {
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          return q.params.offset===0 && !Object.hasOwn(q.params,'snapshot') && q.result.total===21;
        })()""")
    ui.click('#settings-kb-incident-return')
    base.wait_for('relation query returns to item snapshot', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21;"))
    return pager_root_id
