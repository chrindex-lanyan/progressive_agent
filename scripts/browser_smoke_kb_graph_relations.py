"""Workspace graph traversal and candidate relation approvals in the default browser smoke."""

import json
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


def exercise_kb_workspace_graph(
    ui: Any, output: Path, graph_root_id: str, graph_grand_id: str,
    graph_select_item: Callable[[str], None],
) -> None:
    graph_select_item('Graph root')
    ui.driver.set_window_rect(width=1440, height=1000)
    time.sleep(0.2)
    ui.js("document.querySelector('#settings-kb-graph-details').open=true;const s=document.querySelector('#settings-kb-graph-depth');s.value='1';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.click('#settings-kb-graph-open')
    base.wait_for('graph depth1 loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.relation.graph'&&x.result&&x.params.depth===1);"))
    ui.check('kb graph sends scope/item/depth/types and shows depth1 root/edges', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.relation.graph'&&x.result);
          const nodes=document.querySelector('#settings-kb-graph-nodes').textContent;
          const edges=document.querySelector('#settings-kb-graph-edges').textContent;
          return !!call && Object.keys(call.params).sort().join(',')==='depth,item_id,relation_types,scope'
            && call.params.scope==='workspace' && call.params.item_id===""" + json.dumps(graph_root_id) + """
            && call.params.depth===1 && nodes.includes('根 · Graph root') && !nodes.includes('Graph grand')
            && edges.includes('causal') && edges.includes('forward');
        })()""")
    ui.check('bounded topology reports its real depth boundary and omits full item fields', """(() => {
          const graph=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).at(-1).result;
          return graph.projection==='topology'&&graph.consistency==='read_transaction'&&graph.within_depth_complete
            &&graph.depth_boundary_nodes===1&&graph.limits.nodes===64&&graph.limits.edges===200
            &&graph.nodes.every(n=>!Object.hasOwn(n,'body'))&&graph.edges.every(e=>!Object.hasOwn(e,'process_note'))
            &&document.querySelector('#settings-kb-graph-meta').textContent.includes('所选深度内完整')
            &&document.querySelector('#settings-kb-graph-meta').textContent.includes('1 个节点仍有未展开关系');
        })()""")
    before_filter_graph_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length;")
    ui.js("const c=document.querySelector('#settings-kb-graph-type-association');c.checked=false;c.onchange();return c.checked;")
    ui.check('kb graph filter changes clear old topology without an automatic request', """(() => {
          const edges=document.querySelector('#settings-kb-graph-edges').textContent;
          return edges==='' && document.querySelector('#settings-kb-graph-svg').childNodes.length===0
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length===""" + str(before_filter_graph_calls) + """;
        })()""")
    ui.click('#settings-kb-graph-refresh')
    base.wait_for('graph server-side type filter applied', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length>" + str(before_filter_graph_calls) + ";"))
    ui.check('graph type filter is applied before traversal and preserves its boundary metadata', """(() => {
          const call=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).at(-1);
          return !call.params.relation_types.includes('association')&&call.result.edges.length===1
            &&call.result.edges[0].relation_type==='causal'&&call.result.within_depth_complete
            &&JSON.stringify(call.result.relation_types)===JSON.stringify(call.params.relation_types)
            &&document.querySelector('#settings-kb-graph-edges').textContent.includes('causal');
        })()""")
    ui.js("const c=document.querySelector('#settings-kb-graph-type-association');c.checked=true;c.onchange();return c.checked;")
    ui.js("const s=document.querySelector('#settings-kb-graph-depth');s.value='2';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    before_graph_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length;")
    ui.click('#settings-kb-graph-refresh')
    base.wait_for('graph depth2 loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length>" + str(before_graph_calls) + ";"))
    base.wait_for('graph depth2 visible', lambda: ui.js(
        "return document.querySelector('#settings-kb-graph-nodes').textContent.includes('Graph grand');"))
    ui.check('kb graph depth2 keeps stored directions and cycle nodes static', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.relation.graph'&&x.result);
          const nodes=document.querySelector('#settings-kb-graph-nodes').textContent;
          const edges=document.querySelector('#settings-kb-graph-edges').textContent;
          return !!call && call.params.depth===2 && nodes.includes('Graph grand')
            && edges.includes('forward') && edges.includes('reverse') && edges.includes('bidirectional')
            && edges.includes('from：') && edges.includes('to：')
            && document.querySelector('#settings-kb-graph-svg svg');
        })()""")
    ui.check('graph SVG arrowheads follow stored logical directions', """(() => {
          const lines=[...document.querySelectorAll('#settings-kb-graph-svg path[data-logical-direction]')];
          return lines.length>0&&lines.some(l=>l.dataset.logicalDirection==='reverse')
            &&lines.some(l=>l.dataset.logicalDirection==='bidirectional')&&lines.every(l=>{
              const dir=l.dataset.logicalDirection;
              return (l.getAttribute('marker-end')==='url(#kb-graph-arrow)')===(dir!=='reverse')
                &&(l.getAttribute('marker-start')==='url(#kb-graph-arrow)')===(dir!=='forward');
            });
        })()""")
    ui.navigate_panel('#settings-kb-graph-details')
    ui.js("document.querySelector('#settings-kb-graph-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-graph', 1440, 1000, verify=False)
    ui.navigate_panel('#settings-kb-graph-edges')
    ui.js("document.querySelector('#settings-kb-graph-edges').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-graph-edges', 1440, 1000, verify=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-graph', 'narrow graph and edge list have no horizontal overflow',
        '#settings-kb-graph-svg svg', '#settings-kb-graph-details', """(() => {
              const painted=(node,paint)=>{
                if(!node)return false;
                const box=node.getBoundingClientRect(), style=getComputedStyle(node);
                return box.width>0 && box.height>0 && box.left>=targetRect.left-1 && box.right<=targetRect.right+1
                  && box.top>=targetRect.top-1 && box.bottom<=targetRect.bottom+1 && style.visibility==='visible'
                  && Number(style.opacity)>0 && style[paint]!=='none';
              };
              const labels=[...target.querySelectorAll('g[data-node-id] > text')];
              const arrow=target.querySelector('path[data-logical-direction="reverse"]');
              return ['Graph root','Graph child','Graph grand'].every(name=>
                  labels.some(text=>text.textContent===name && painted(text,'fill')))
                && painted(arrow,'stroke') && arrow.getTotalLength()>0
                && arrow.getAttribute('marker-start')==='url(#kb-graph-arrow)'
                && target.querySelector('marker#kb-graph-arrow > path')?.getAttribute('d')?.trim()
                && document.querySelector('#settings-kb-graph-edges').textContent.includes('reverse');
            })()""")
    # The graph response defines the row order; select the reverse card by its rendered heading.
    reverse_row = ui.js("""return [...document.querySelector('#settings-kb-graph-edges').children]
            .findIndex(row=>row.querySelector('strong')?.textContent==='association · reverse')+1;""")
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-graph-edges', 'narrow graph edge list is visible after scrolling',
        f'#settings-kb-graph-edges > li:nth-child({reverse_row})', '#settings-kb-graph-edges', """(() => {
              const list=section.getBoundingClientRect(), heading=target.querySelector('strong');
              const [stored,logical]=target.querySelectorAll('p.hint');
              return [heading,stored,logical].every(node=>node?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}))
                && heading.innerText==='association · reverse' && stored.innerText.startsWith('from：')
                && stored.innerText.includes('（Graph grand）→ to：') && stored.innerText.endsWith('（Graph child）')
                && logical.innerText==='逻辑方向：Graph child → Graph grand'
                && list.left>=-1 && list.right<=innerWidth+1 && list.top<innerHeight && list.bottom>0;
            })()""")
    time.sleep(0.2)
    ui.js("""(() => {
          const group=[...document.querySelectorAll('#settings-kb-graph-svg g[data-node-id]')].find(g=>g.getAttribute('data-node-id')===""" + json.dumps(graph_grand_id) + """);
          if(group)group.dispatchEvent(new MouseEvent('click',{bubbles:true}));
          return !!group;
        })()""")
    base.wait_for('graph node click selected grandchild', lambda: ui.js(
        "return document.querySelector('#settings-kb-item-title').value==='Graph grand';"))
    ui.check('graph node click selects same-scope item and clears graph', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result);
          return !!get && get.params.scope==='workspace' && get.params.id===""" + json.dumps(graph_grand_id) + """
            && document.querySelector('#settings-kb-graph-svg').childNodes.length===0;
        })()""")


def _open_existing_relation_draft(ui: Any, relation_id: str, endpoint_id: str) -> str:
    cursor, _ = ui.click_with_rpc_cursor('#settings-kb-candidate-relations-enable')
    # The list revision can already look valid. Wait for this toggle's item.get
    # and the ready status written in the same render that replaces the draft row.
    uid = base.wait_for('existing relation row rendered from fresh endpoint detail', lambda: ui.js("""
        const [cursor, relationId, endpointId]=arguments;
        const reply=window.smokeObservations.rpc.slice(cursor).findLast(call=>call.method==='kb.item.get'
          && call.params?.scope==='workspace' && call.params.id===endpointId);
        const revision=reply?.result?.item?.revision;
        if(reply?.http!==200 || reply.error || reply.result?.scope!=='workspace'
          || reply.result.item?.id!==endpointId || !Number.isSafeInteger(revision))return null;
        if(!document.querySelector('#settings-kb-candidate-relations-status')?.textContent.startsWith('已启用：'))return null;
        const rows=[...document.querySelectorAll('#settings-kb-candidate-relations-rows > li[data-relation-uid]')]
          .filter(row=>row.querySelector('strong')?.textContent.endsWith(' · id '+relationId));
        if(rows.length!==1)return null;
        const row=rows[0];
        return row.querySelector('[data-relation-field="to_item_id"]')?.value===endpointId
          && row.querySelector('.settings-kb-relation-base')?.value===String(revision) ? row.dataset.relationUid : null;
    """, cursor, relation_id, endpoint_id))
    return f'#settings-kb-candidate-relations-rows > li[data-relation-uid={json.dumps(uid)}]'


def exercise_kb_candidate_relations(
    ui: Any, output: Path, item_id: str, graph_create_item: Callable[[str], str],
    graph_select_item: Callable[[str], None],
    graph_create_relation: Callable[[str, str, str, str], str],
) -> None:
    relation_endpoint_id = graph_create_item('Smoke relation endpoint')
    graph_create_relation('Smoke relation endpoint', item_id, 'association', 'forward')
    graph_select_item('Smoke knowledge item external')
    relation_writes_before_candidate = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length;")
    ui.click('#settings-kb-candidate-relations-enable')
    ui.click('#settings-kb-candidate-relations-add')
    ui.js("""(() => {
              const row=document.querySelector('#settings-kb-candidate-relations-rows li');
              const set=(field,value)=>{const e=row.querySelector('[data-relation-field=\"'+field+'\"]');e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};
              set('to_item_id', ENDPOINT);set('relation_type','association');set('direction','reverse');
              set('process_note','Smoke relation process');set('structure_note','Smoke relation structure');
              set('confidence','0.7');set('evidence_ids','');return true;
            })()""".replace('ENDPOINT', json.dumps(relation_endpoint_id)))
    base.wait_for('relation candidate endpoint revision loaded', lambda: ui.js(
        "const e=document.querySelector('#settings-kb-candidate-relations-rows li .settings-kb-relation-base');return !!e&&/^\\d+$/.test(e.value);"))
    ui.type('#settings-kb-proposal-reason', 'Smoke relation candidate')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('relation candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');"))
    ui.check('relation candidate sends new outgoing row and exact endpoint CAS without browser ID', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');
              const candidate=call?.params?.candidate||{},row=candidate.relations?.[0];
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.id===""" + json.dumps(relation_endpoint_id) + """);
              return !!call && Object.keys(candidate).sort().join(',')==='relation_endpoint_revisions,relations'
                && candidate.relations.length===1 && !Object.hasOwn(row,'id') && row.to_item_id===""" + json.dumps(relation_endpoint_id) + """
                && row.direction==='reverse' && row.process_note==='Smoke relation process'
                && candidate.relation_endpoint_revisions.length===1
                && candidate.relation_endpoint_revisions[0].item_id===""" + json.dumps(relation_endpoint_id) + """
                && candidate.relation_endpoint_revisions[0].revision===get.result.item.revision
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('relation candidate approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');"))
    ui.check('relation approve allocates Core ID and preserves incoming with one target revision', """(() => {
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');
              const outgoing=approve.result.item.relations.filter(r=>r.from_item_id===""" + json.dumps(item_id) + """);
              const incoming=approve.result.item.relations.filter(r=>r.to_item_id===""" + json.dumps(item_id) + """&&r.from_item_id===""" + json.dumps(relation_endpoint_id) + """);
              return outgoing.length===1 && outgoing[0].to_item_id===""" + json.dumps(relation_endpoint_id) + """
                && outgoing[0].direction==='reverse' && outgoing[0].id && incoming.length===1
                && approve.result.item.revision===create.params.base_revision+1
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
    relation_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate').result.item.relations.find(r=>r.from_item_id===" + json.dumps(item_id) + ").id;")
    relation_created_at = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate').result.item.relations.find(r=>r.from_item_id===" + json.dumps(item_id) + ").created_at;")
    row = _open_existing_relation_draft(ui, relation_id, relation_endpoint_id)
    ui.js("""const e=document.querySelector(arguments[0]).querySelector('[data-relation-field="process_note"]');
          e.value='Smoke relation process modified';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;""", row)
    ui.navigate_panel('#settings-kb-candidate-relations')
    ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-relations').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-relation-editor', 1440, 1000, verify=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-relation-editor', '438px populated relation editor has all fields without overflow',
        '#settings-kb-candidate-relations-rows textarea[data-relation-field="process_note"]',
        '#settings-kb-candidate-relations', """(() => {
                  const rows=section.querySelectorAll('#settings-kb-candidate-relations-rows > li');
                  if(section.hidden || rows.length!==1 || !rows[0].contains(target))return false;
                  const fields=[...rows[0].querySelectorAll('input,select,textarea')];
                  const names=fields.map(node=>node.matches('.settings-kb-relation-base')?'base':node.dataset.relationField);
                  return !target.disabled && target.value==='Smoke relation process modified' && fields.length===8
                    && names.sort().join(',')==='base,confidence,direction,evidence_ids,process_note,relation_type,structure_note,to_item_id'
                    && fields.every(node=>{
                      const box=node.getBoundingClientRect();
                      return node.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}) && box.width>0 && box.height>0
                        && box.left>=Math.max(0,paneRect.left)-1 && box.right<=Math.min(innerWidth,paneRect.left+pane.clientWidth)+1;
                    });
                })()""")
    time.sleep(0.2)
    ui.type('#settings-kb-proposal-reason', 'Smoke relation modify')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('relation modify candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation modify');"))
    ui.check('relation modify preserves Core ID and endpoint CAS', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation modify');
              const candidate=call?.params?.candidate||{},row=candidate.relations?.[0];
              return !!row && row.id===""" + json.dumps(relation_id) + """ && row.process_note==='Smoke relation process modified'
                && candidate.relation_endpoint_revisions.some(e=>e.item_id===""" + json.dumps(relation_endpoint_id) + """);
            })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('relation modify approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation modify');"))
    ui.check('relation modify keeps identity created_at and increments target once', """(() => {
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation modify');
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation modify');
              const row=approve.result.item.relations.find(r=>r.id===""" + json.dumps(relation_id) + """);
              return !!row && row.created_at===""" + json.dumps(relation_created_at) + """
                && row.process_note==='Smoke relation process modified' && row.direction==='reverse'
                && approve.result.item.revision===create.params.base_revision+1;
            })()""")
    ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke relation omission';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.type('#settings-kb-proposal-reason', 'Smoke relation omission')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('relation omission candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation omission');"))
    ui.check('relation omission sends neither relations nor endpoint CAS', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation omission');
              return !!call && !Object.hasOwn(call.params.candidate,'relations')
                && !Object.hasOwn(call.params.candidate,'relation_endpoint_revisions');
            })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('relation omission approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation omission');"))
    ui.check('relation omission preserves reverse outgoing and incoming', """(() => {
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation omission');
              return approve.result.item.relations.some(r=>r.id===""" + json.dumps(relation_id) + """&&r.direction==='reverse')
                && approve.result.item.relations.some(r=>r.from_item_id===""" + json.dumps(relation_endpoint_id) + """&&r.to_item_id===""" + json.dumps(item_id) + """);
            })()""")
    row = _open_existing_relation_draft(ui, relation_id, relation_endpoint_id)
    ui.click_with_rpc_cursor(row + ' > button')
    ui.type('#settings-kb-proposal-reason', 'Smoke relation clear')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('relation clear candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation clear');"))
    ui.check('relation clear sends explicit empty set and old endpoint CAS', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation clear');
              const candidate=call?.params?.candidate||{};
              return Array.isArray(candidate.relations) && candidate.relations.length===0
                && candidate.relation_endpoint_revisions.some(e=>e.item_id===""" + json.dumps(relation_endpoint_id) + """)
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('relation clear approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation clear');"))
    ui.check('relation clear removes only outgoing and retains incoming without direct writes', """(() => {
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation clear');
              return !approve.result.item.relations.some(r=>r.from_item_id===""" + json.dumps(item_id) + """)
                && approve.result.item.relations.some(r=>r.from_item_id===""" + json.dumps(relation_endpoint_id) + """&&r.to_item_id===""" + json.dumps(item_id) + """)
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
    ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke knowledge item external';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.click('#settings-kb-item-update')
    base.wait_for('relation scenario restores active title', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.title==='Smoke knowledge item external');"))
