"""Shared workspace KB editing, review, history and graph journey."""

import json
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_graph_relations import (
    exercise_kb_candidate_relations,
    exercise_kb_workspace_graph,
)
from browser_smoke_kb_history_audit import exercise_kb_history_audit
from browser_smoke_kb_incidents import (
    exercise_kb_incident_pagination,
    exercise_kb_incident_snapshot,
)
from browser_smoke_kb_workspace import (
    exercise_kb_workspace_basics,
    exercise_kb_workspace_empty_evidence_layout,
    exercise_kb_workspace_evidence_clear,
    exercise_kb_workspace_evidence_modification,
    exercise_kb_workspace_evidence_omission,
    exercise_kb_workspace_filtered_list_and_search,
    exercise_kb_workspace_first_approval,
    exercise_kb_workspace_first_evidence_approval,
    exercise_kb_workspace_reject_stale_proposal,
    exercise_kb_workspace_rejection,
    exercise_kb_workspace_reselect_rejected_proposal,
    exercise_kb_workspace_restore_title_after_evidence_clear,
    exercise_kb_workspace_review_layout,
    exercise_kb_workspace_saved_revision,
    exercise_kb_workspace_stale_approval,
    exercise_kb_workspace_tagged_editor_layout,
    exercise_kb_workspace_tagged_list_layout,
)


def _workspace_candidate_field(ui: Any, field: str) -> bool:
    return ui.js("""const summary=window.smokeObservations.rpc.findLast(call=>call.method==='kb.observe.summary'
          && call.result?.scope==='workspace')?.result;
        return Array.isArray(summary?.proposal_candidate_fields)&&summary.proposal_candidate_fields.includes(arguments[0]);""", field)


def exercise_kb_workspace_journey(
    ui: Any, output: Path, endpoint: str, caps_now: list[str], report: dict[str, Any],
    observe: Callable[[Any], None],
) -> tuple[str, Callable[[str], None]]:
    category_id, tag_id = exercise_kb_workspace_basics(ui)
    ui.js("document.querySelector('#settings-kb-review-details').open=true;return true;")
    item_updates_before_review = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length;")
    proposal_read = 'kb.proposals' in caps_now
    review_roundtrip = proposal_read and 'kb.review' in caps_now
    if review_roundtrip:
        item_id = exercise_kb_workspace_first_approval(ui, item_updates_before_review)
        exercise_kb_workspace_saved_revision(ui, output)
        exercise_kb_workspace_rejection(ui, item_updates_before_review)
        exercise_kb_workspace_stale_approval(ui, item_updates_before_review)
        ui.check('kb evidence candidate editor is exactly gated by summary proposal_candidate_fields', """(() => {
              const summary=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.observe.summary'&&x.result);
              const supported=!!summary&&Array.isArray(summary.result.proposal_candidate_fields)&&summary.result.proposal_candidate_fields.includes('evidence');
              const box=document.querySelector('#settings-kb-candidate-evidence');
              return !!box && (supported ? box.hidden===false : box.hidden===true);
            })()""")
        evidence_candidate_supported = _workspace_candidate_field(ui, 'evidence')
        # This stale proposal is also the durable review-layout fixture when the evidence field is absent.
        exercise_kb_workspace_reject_stale_proposal(ui)
        if evidence_candidate_supported:
            exercise_kb_workspace_first_evidence_approval(ui, item_updates_before_review)
            exercise_kb_workspace_evidence_modification(ui, output)
            exercise_kb_workspace_evidence_omission(ui)
            exercise_kb_workspace_evidence_clear(ui, item_updates_before_review)
            exercise_kb_workspace_restore_title_after_evidence_clear(ui, output)
        else:
            ui.check('old Core without evidence candidate field hides editor and base KB remains usable', """(() => {
                  return document.querySelector('#settings-kb-candidate-evidence').hidden===true
                    && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item')
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create').every(x=>!Object.hasOwn(x.params?.candidate??{},'evidence'));
                })()""")
        exercise_kb_workspace_reselect_rejected_proposal(ui)
        exercise_kb_workspace_review_layout(ui, output)
        exercise_kb_workspace_empty_evidence_layout(ui, output, evidence_candidate_supported)
    elif proposal_read:
        ui.check('kb proposal queue stays readable without approval controls', """(() => {
          const list=window.smokeObservations.rpc.findLast(call=>call.method==='kb.proposal.list'
            && call.params?.scope==='workspace' && call.http===200 && call.result && !call.error);
          return !!list && !document.querySelector('#settings-kb-review-details').hidden
            && ['approve','reject'].every(action=>{
              const button=document.querySelector('#settings-kb-review-'+action);
              return button?.hidden===true && button.disabled;
            });
        })()""")
    else:
        ui.check('old Core hides KB review without disabling base KB', """(() => {
              return document.querySelector('#settings-kb-review-details').hidden===true
                && document.querySelector('#settings-kb-proposal-from-item').hidden===true
                && document.querySelector('#settings-kb-candidate-evidence').hidden===true
                && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item')
                && !window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.list');
            })()""")
    if not review_roundtrip:
        report['kb_proposal_review'] = {'skipped': 'missing ' + ', '.join(
            cap for cap in ('kb.proposals', 'kb.review') if cap not in caps_now)}
    exercise_kb_workspace_tagged_editor_layout(ui, output, tag_id)
    exercise_kb_workspace_tagged_list_layout(ui, output)
    time.sleep(0.2)
    exercise_kb_workspace_filtered_list_and_search(ui, tag_id, category_id)
    def graph_create_item(title):
        ui.js("""(() => {
              const set=(id,value)=>{const e=document.querySelector(id);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));}};
              set('#settings-kb-item-title', TITLE);
              set('#settings-kb-item-body', 'Graph body for ' + TITLE);
              set('#settings-kb-item-process', 'Graph process');
              set('#settings-kb-item-structure', 'Graph structure');
              set('#settings-kb-item-relation', 'Graph relation summary');
              set('#settings-kb-item-tags', 'smoke-tag');
              set('#settings-kb-item-labels', '');
              const s=document.querySelector('#settings-kb-item-status');if(s){s.value='active';s.dispatchEvent(new Event('change',{bubbles:true}));}
              const c=document.querySelector('#settings-kb-item-category');if(c){c.value=CATEGORY;c.dispatchEvent(new Event('change',{bubbles:true}));}
              return true;
            })()""".replace('TITLE', json.dumps(title)).replace('CATEGORY', json.dumps(category_id)))
        before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).length;")
        ui.click('#settings-kb-item-create')
        base.wait_for('graph item created ' + title, lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).length>" + str(before) + ";"))
        item_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.create'&&x.result)?.result?.item?.id;")
        base.wait_for('graph item listed ' + title, lambda: ui.js(
            "return document.querySelector('#settings-kb-items').textContent.includes(" + json.dumps(title) + ");"))
        return item_id
    def graph_select_item(title):
        base.wait_for('graph item list idle before ' + title, lambda: ui.js(
            "return document.querySelector('#settings-kb-item-create').disabled===false;"))
        before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
        ui.js("""(() => {
              const cards=[...document.querySelectorAll('#settings-kb-items li')];
              const card=cards.find(li=>li.textContent.includes(TITLE));
              const button=card?[...card.querySelectorAll('button')].find(x=>x.textContent==='打开详情'):null;
              if(button)button.click();
              return !!button;
            })()""".replace('TITLE', json.dumps(title)))
        base.wait_for('graph item selected ' + title, lambda: ui.js("""return (() => {
              const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result);
              const get=calls[BEFORE];
              let selected=null;
              try { selected=JSON.parse(document.querySelector('#settings-kb-item-detail-json').textContent); } catch {}
              return calls.length>BEFORE && !!get && !!selected && get.result.item.title===TITLE
                && get.params.scope===document.querySelector('#settings-kb-scope').value
                && selected.id===get.result.item.id && selected.revision===get.result.item.revision
                && document.querySelector('#settings-kb-item-title').value===TITLE;
            })()""".replace('TITLE', json.dumps(title)).replace('BEFORE', str(before))))
    def graph_create_relation(source, target_id, relation_type, direction):
        graph_select_item(source)
        ui.js("""(() => {
              const target=document.querySelector('#settings-kb-relation-to');target.value=TARGET;target.dispatchEvent(new Event('change',{bubbles:true}));
              const type=document.querySelector('#settings-kb-relation-type');type.value=TYPE;type.dispatchEvent(new Event('change',{bubbles:true}));
              const dir=document.querySelector('#settings-kb-relation-direction');dir.value=DIR;dir.dispatchEvent(new Event('change',{bubbles:true}));
              const p=document.querySelector('#settings-kb-relation-process');p.value='Graph relation process';p.dispatchEvent(new Event('input',{bubbles:true}));
              const s=document.querySelector('#settings-kb-relation-structure');s.value='Graph relation structure';s.dispatchEvent(new Event('input',{bubbles:true}));
              return true;
            })()""".replace('TARGET', json.dumps(target_id)).replace('TYPE', json.dumps(relation_type)).replace('DIR', json.dumps(direction)))
        before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'&&x.result).length;")
        ui.click('#settings-kb-relation-create')
        base.wait_for('graph relation created ' + source + ' ' + relation_type, lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'&&x.result).length>" + str(before) + ";"))
        return ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.relation.create'&&x.result)?.result?.relation?.id;")
    graph_root_id, graph_grand_id = exercise_kb_incident_snapshot(
        ui, output, graph_create_item, graph_select_item, graph_create_relation)
    pager_root_id = exercise_kb_incident_pagination(
        ui, output, endpoint, graph_create_item, graph_select_item, graph_create_relation, observe)
    exercise_kb_history_audit(ui, output, pager_root_id, caps_now, report, proposal_fixture=review_roundtrip)

    exercise_kb_workspace_graph(ui, output, graph_root_id, graph_grand_id, graph_select_item)
    relation_candidate_supported = proposal_read and _workspace_candidate_field(ui, 'relations')
    if review_roundtrip and relation_candidate_supported:
        exercise_kb_candidate_relations(
            ui, output, item_id, graph_create_item, graph_select_item, graph_create_relation)
    elif not relation_candidate_supported:
        ui.check('without proposal read or relation candidate field, editor stays hidden and base KB remains usable', """(() => {
              const box=document.querySelector('#settings-kb-candidate-relations');
              return !!box && box.hidden===true && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item')
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create').every(x=>!Object.hasOwn(x.params?.candidate??{},'relations'));
            })()""")
    else:
        ui.check('relation draft editor remains visible without approval capability',
                 "document.querySelector('#settings-kb-candidate-relations').hidden===false")
    if not review_roundtrip:
        allowed_reads = ['kb.proposal.list', 'kb.proposal.get'] if proposal_read else []
        ui.check('unavailable proposal round-trip sends no proposal writes', """window.smokeObservations.rpc.every(
            call=>!call.method.startsWith('kb.proposal.')||""" + json.dumps(allowed_reads) + '.includes(call.method))')
    return graph_grand_id, graph_select_item
