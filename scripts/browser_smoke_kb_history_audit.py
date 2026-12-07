"""Retained revisions and metadata audits in the default workspace KB browser smoke."""

import json
import time
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


def exercise_kb_history_audit(
    ui: Any, output: Path, pager_root_id: str, caps_now: list[str], report: dict[str, Any],
    *, proposal_fixture: bool,
) -> None:
    _exercise_retained_history(ui, output)
    # Audit metadata is independent: only an advertised kb.audit.list may show
    # the section, and even then it stays behind explicit Read/Refresh/Prev/Next.
    audit_capable = ui.js("return (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('kb.audit.list');")
    audit_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
    if not audit_capable:
        ui.js("document.querySelector('#settings-kb-audit-read')?.click();return true;")
        time.sleep(0.15)
        ui.check('kb audit hidden without capability and sends zero RPC even on a hidden click', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              return !!sec && sec.hidden===true
                && !document.querySelector('#settings-tab-kb-audit')
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length===0;
            })()""")
        report['kb_audit'] = 'capability not advertised; section hidden and zero audit RPC checked'
    else:
        _exercise_audit_pagination(ui, output, pager_root_id, audit_calls_before)
        if proposal_fixture:
            if 'kb.audit.actor_filter' in caps_now and 'kb.audit.list' in caps_now:
                _exercise_audit_actor_filter(ui, output, report)
            if 'kb.audit.get' in caps_now:
                _exercise_audit_detail(ui, output, report)
        elif {'kb.audit.actor_filter', 'kb.audit.get'}.intersection(caps_now):
            report['kb_proposal_audit'] = {'skipped': 'proposal audit fixture not created'}
        report['kb_audit'] = 'UI-created Pager root 21 relation.create audits read as 20/1 pages with strict DOM/RPC comparison'


def _exercise_retained_history(ui: Any, output: Path) -> None:
    history_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query').length;")
    ui.check('retained revision controls start on the twenty-row detail snapshot without a query', "document.querySelectorAll('#settings-kb-confidence-rows > li').length===20&&document.querySelector('#settings-kb-confidence-history').getAttribute('data-history-source')==='kb.item.get'&&" + str(history_calls_before) + "===0")
    ui.click('#settings-kb-revision-read')
    base.wait_for('retained revision first page', lambda: ui.js(
        "return document.querySelector('#settings-kb-confidence-history').getAttribute('data-history-source')==='kb.revision.query'&&document.querySelectorAll('#settings-kb-confidence-rows > li').length===20&&!document.querySelector('#settings-kb-revision-next').disabled;"))
    history_total = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query'&&x.result).at(-1).result.total;")
    base.require(20 < history_total < 40, 'real relation edits must produce more than twenty retained revisions')
    ui.check('retained history exposes range, exact total and confidence metadata without historical bodies', """(() => {
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query'&&x.result).at(-1);
          const rows=[...document.querySelectorAll('#settings-kb-confidence-rows > li')];
          return q.params.offset===0&&!Object.hasOwn(q.params,'expected_item_revision')
            &&q.result.projection==='revision_metadata'&&q.result.consistency==='item_revision'
            &&q.result.retention.complete_from_creation===true&&q.result.retention.oldest_seq===1
            &&q.result.retention.newest_seq===q.result.item_revision&&q.result.total===q.result.item_revision
            &&q.result.revisions.every(r=>!Object.hasOwn(r,'changed'))
            &&JSON.stringify(rows.map(r=>Number(r.dataset.revSeq)))===JSON.stringify(q.result.revisions.map(r=>r.seq).sort((a,b)=>a-b))
            &&document.querySelector('#settings-kb-revision-page-info').textContent.includes('当前保留 '+q.result.total+' 条')
            &&document.querySelector('#settings-kb-confidence-summary').textContent.includes('仅汇总本页');
        })()""")
    ui.click('#settings-kb-revision-next')
    base.wait_for('retained revision second page', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-confidence-rows > li').length===" + str(history_total-20) + ";"))
    ui.check('retained history continuation binds the same item version and exposes the oldest revisions', """(() => {
          const queries=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query'&&x.result);
          const first=queries.at(-2),next=queries.at(-1);
          return next.params.offset===20&&next.params.expected_item_revision===first.result.item_revision
            &&next.result.revisions.at(-1).seq===1&&next.result.total===first.result.total
            &&document.querySelector('#settings-kb-revision-next').disabled
            &&!document.querySelector('#settings-kb-revision-prev').disabled;
        })()""")
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-retained-history', 'retained history page fits the measured narrow viewport',
        '#settings-kb-revision-page-info', '#settings-kb-revision-pager',
        "target.textContent.includes('当前保留') && document.querySelector('#settings-kb-revision-next').disabled")
    ui.click('#settings-kb-confidence-rows > li[data-rev-seq="1"] [data-revision-detail-id]')
    base.wait_for('creation saved revision detail', lambda: ui.js(
        "return document.querySelector('#settings-kb-revision-detail-summary').textContent.includes('版本 1')&&!document.querySelector('#settings-kb-revision-detail-reload').disabled;"))
    ui.check('creation revision does not reconstruct missing historical body from the current item', """(() => {
          const detail=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1).result;
          return detail.revision.seq===1&&detail.revision.change_summary==='item.created'
            &&!Object.hasOwn(detail.changes.value,'body')
            &&document.querySelector('#settings-kb-revision-detail-summary').textContent.includes('缺失字段不代表当时为空');
        })()""")
    ui.click('#settings-kb-revision-return')
    ui.check('history page change clears saved detail', "document.querySelector('#settings-kb-revision-detail').hidden&&document.querySelector('#settings-kb-revision-detail-changes').textContent===''")
    ui.check('retained history return restores the original snapshot without another query', "document.querySelectorAll('#settings-kb-confidence-rows > li').length===20&&document.querySelector('#settings-kb-confidence-history').getAttribute('data-history-source')==='kb.item.get'&&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query').length===" + str(history_calls_before+2))


def _exercise_audit_pagination(ui: Any, output: Path, pager_root_id: str, audit_calls_before: int) -> None:
    ui.check('kb audit starts idle with zero automatic queries', str(audit_calls_before) + "===0 && document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='idle'")
    ui.check('kb audit capability exposes the independent section without a tab', """(() => {
              const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
              const sec=document.querySelector('#settings-kb-audit-details');
              return caps.includes('kb.audit.list') && !!sec && sec.hidden===false
                && !document.querySelector('#settings-tab-kb-audit')
                && document.querySelector('#settings-kb-audit-page-size').value==='20';
            })()""")
    audit_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
    audit_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
    ui.js("""(() => {
              const set=(selector,value)=>{const e=document.querySelector(selector);if(!e)return;e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};
              document.querySelector('#settings-kb-audit-details').open=true;
              set('#settings-kb-audit-item-id', PAGER_ROOT);
              set('#settings-kb-audit-action', 'relation.create');
              set('#settings-kb-audit-page-size', '20');
              return true;
            })()""".replace('PAGER_ROOT', json.dumps(pager_root_id)))
    time.sleep(0.2)
    audit_calls_after_filters = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
    ui.check('kb audit filter edits issue no query and stay idle', str(audit_calls_after_filters) + "===" + str(audit_calls_before) + " && document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='idle'")
    ui.navigate_panel('#settings-kb-audit-details')
    ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-audit-filters', 1440, 1000, verify=False)
    ui.click('#settings-kb-audit-read')
    base.wait_for('kb audit page1 rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='paged' && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===20;"))
    ui.check('kb audit page1 uses explicit Pager root/item action/limit and matches observed RPC row order', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
              const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
              const audits=q?.result?.audits||[];
              const keys=o=>Object.keys(o).sort().join(',');
              return !!q && rows.length===20
                && keys(q.params)==='action,item_id,limit,offset,scope'
                && q.params.scope===document.querySelector('#settings-kb-scope').value
                && q.params.item_id===PAGER_ROOT
                && q.params.action==='relation.create'
                && q.params.offset===0 && q.params.limit===20
                && keys(q.result)==='audits,limit,offset,scope,total'
                && q.result.scope===document.querySelector('#settings-kb-scope').value
                && q.result.total===21 && q.result.offset===0 && q.result.limit===20
                && q.result.audits.length===20
                && audits.every(r=>keys(r)==='action,actor,created_at,id,item_id,operation_id')
                && audits.every(r=>r.item_id===PAGER_ROOT && r.action==='relation.create')
                && audits.every((row,index)=>index===0
                    || audits[index-1].created_at>row.created_at
                    || (audits[index-1].created_at===row.created_at && audits[index-1].id>row.id))
                && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21
                && JSON.stringify(rows.map(r=>r.getAttribute('data-audit-id')))===JSON.stringify(audits.map(r=>r.id))
                && rows.every((row,index)=>row.getAttribute('data-audit-action')===audits[index].action
                    && row.getAttribute('data-audit-created-at')===audits[index].created_at
                    && (audits[index].operation_id===null ? !row.hasAttribute('data-audit-operation-id') : row.getAttribute('data-audit-operation-id')===audits[index].operation_id)
                    && (audits[index].item_id===null ? !row.hasAttribute('data-audit-item-id') : row.getAttribute('data-audit-item-id')===audits[index].item_id))
                && sec.getAttribute('data-audit-mode')==='paged'
                && sec.getAttribute('data-audit-source')==='kb.audit.list'
                && sec.getAttribute('data-audit-returned')==='20'
                && sec.getAttribute('data-audit-total')==='21'
                && sec.getAttribute('data-audit-offset')==='0'
                && sec.getAttribute('data-audit-limit')==='20'
                && sec.getAttribute('data-audit-complete')==='paged'
                && sec.getAttribute('data-audit-filter-item-id')===PAGER_ROOT
                && sec.getAttribute('data-audit-filter-action')==='relation.create'
                && document.querySelector('#settings-kb-audit-refresh').disabled===false
                && document.querySelector('#settings-kb-audit-prev').disabled===true
                && document.querySelector('#settings-kb-audit-next').disabled===false
                && document.querySelector('#settings-kb-audit-page-info').textContent.includes('1–20 / 共 21 条')
                && document.querySelector('#settings-kb-audit-page-info').textContent.includes('第 1/2 页')
                && document.querySelector('#settings-kb-audit-summary').textContent.includes('审计来源 kb.audit.list')
                && !/result_json|digest|SECRET|scope_id/.test(document.querySelector('#settings-kb-audits').textContent)
                && !document.querySelector('#settings-kb-audits').querySelector('script,img,iframe,object,embed');
            })()""".replace('PAGER_ROOT', json.dumps(pager_root_id)))
    audit_calls_page1 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
    ui.check('kb audit page1 added exactly one query and no item.get/relation.list RPC', str(audit_calls_page1) + "===1 && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(audit_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(audit_relation_list_before))
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-audit-paged', 'narrow audit page1 has no horizontal overflow',
        '#settings-kb-audit-page-info', '#settings-kb-audit-details',
        "target.textContent.includes('第 1/2 页') && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===20")
    time.sleep(0.2)
    ui.click('#settings-kb-audit-next')
    base.wait_for('kb audit page2 rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-offset')==='20' && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===1;"))
    ui.check('kb audit page2 uses the same filters, shows one row and matches the observed RPC', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
              const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
              const audits=q?.result?.audits||[];
              const keys=o=>Object.keys(o).sort().join(',');
              return !!q && rows.length===1 && audits.length===1
                && keys(q.params)==='action,item_id,limit,offset,scope'
                && q.params.scope===document.querySelector('#settings-kb-scope').value
                && q.params.item_id===PAGER_ROOT && q.params.action==='relation.create'
                && q.params.offset===20 && q.params.limit===20
                && keys(q.result)==='audits,limit,offset,scope,total'
                && q.result.scope===document.querySelector('#settings-kb-scope').value
                && q.result.total===21 && q.result.offset===20 && q.result.limit===20
                && rows[0].getAttribute('data-audit-id')===audits[0].id
                && rows[0].getAttribute('data-audit-action')===audits[0].action
                && sec.getAttribute('data-audit-returned')==='1'
                && sec.getAttribute('data-audit-total')==='21'
                && sec.getAttribute('data-audit-offset')==='20'
                && sec.getAttribute('data-audit-limit')==='20'
                && sec.getAttribute('data-audit-filter-item-id')===PAGER_ROOT
                && sec.getAttribute('data-audit-filter-action')==='relation.create'
                && document.querySelector('#settings-kb-audit-next').disabled===true
                && document.querySelector('#settings-kb-audit-prev').disabled===false
                && document.querySelector('#settings-kb-audit-page-info').textContent.includes('第 2/2 页')
                && !/result_json|digest|SECRET|scope_id/.test(document.querySelector('#settings-kb-audits').textContent)
                && !rows[0].textContent.includes('打开审核记录')
                && !document.querySelector('#settings-kb-audits').querySelector('script,img,iframe,object,embed');
            })()""".replace('PAGER_ROOT', json.dumps(pager_root_id)))
    audit_calls_page2 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
    ui.check('kb audit page1/page2 added exactly two queries and no item.get/relation.list RPC', str(audit_calls_page2) + "===2 && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(audit_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(audit_relation_list_before))
    ui.navigate_panel('#settings-kb-audit-details')
    ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-audit-paged', 1440, 1000, verify=False)
    ui.js("""(() => {
              const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('change',{bubbles:true}));}};
              set('#settings-kb-audit-item-id', '');
              set('#settings-kb-audit-action', '');
              set('#settings-kb-audit-page-size', '20');
              const sec=document.querySelector('#settings-kb-audit-details');if(sec)sec.open=false;
              return true;
            })()""")
    ui.check('kb audit filter reset keeps the selected tab without an extra query', """(() => {
              return document.querySelector('#settings-kb-audit-details').dataset.tabActive==='true'
                && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===0
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length===AFTER;
            })()""".replace('AFTER', str(audit_calls_page2)))


def _exercise_audit_actor_filter(ui: Any, output: Path, report: dict[str, Any]) -> None:
    # Discover the real actor from a real proposal.create audit row.
    # Browser RPC uses the current client identity (a UUID here), not
    # the synthetic 'operator' subject used by service unit fixtures.
    ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', '');
                  set('#settings-kb-audit-action', 'proposal.create');
                  const sec=document.querySelector('#settings-kb-audit-details');if(sec)sec.open=true;
                  return true;
                })()""")
    ui.click('#settings-kb-audit-read')
    base.wait_for('proposal actor source rows rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-filter-action')==='proposal.create'"
        "&&document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length>0;"))
    audit_actor = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1)?.result?.audits?.[0]?.actor||'';")
    base.require(isinstance(audit_actor, str) and 0 < len(audit_actor),
                 'a real proposal.create audit row must expose its nonempty actor')
    ui.js("window.__smokeKbAuditActor=" + json.dumps(audit_actor) + ";return true;")
    ui.check('proposal actor source comes from the observed real audit row', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const row=q?.result?.audits?.[0];
                  return !!q && q.params.action==='proposal.create' && !Object.hasOwn(q.params,'actor')
                    && !!row && row.action==='proposal.create' && row.actor===window.__smokeKbAuditActor;
                })()""")
    ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', window.__smokeKbAuditActor);
                  set('#settings-kb-audit-item-id', '');
                  set('#settings-kb-audit-action', '');
                  const sec=document.querySelector('#settings-kb-audit-details');if(sec)sec.open=true;
                  return true;
                })()""")
    actor_explicit_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
    ui.check('actor filter field is visible only with list plus actor_filter', """(() => {
                  const field=document.querySelector('#settings-kb-audit-actor-field');
                  return !!field && field.hidden===false
                    && document.querySelector('#settings-kb-audit-details').hidden===false
                    && !!document.querySelector('#settings-kb-audit-actor');
                })()""")
    ui.click('#settings-kb-audit-read')
    base.wait_for('explicit observed actor page rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='paged'"
        "&&document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-filter-actor')===window.__smokeKbAuditActor"
        "&&document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length>0;"))
    actor_explicit = ui.js("""return (() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  const keys=o=>Object.keys(o||{}).sort().join(',');
                  return {requested:q?.params?.actor||null, params:keys(q?.params), rowCount:rows.length,
                    observed:q?.result?.audits||[], allEqual:(q?.result?.audits||[]).every(r=>r.actor===window.__smokeKbAuditActor),
                    domAllEqual:rows.length>0&&rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor),
                    summary:document.querySelector('#settings-kb-audit-summary').textContent};
                })()""")
    ui.check('explicit observed actor request is exact and every row equals it', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.params.actor===window.__smokeKbAuditActor
                    && Object.keys(q.params).sort().join(',')==='actor,limit,offset,scope'
                    && q.result.audits.length>0
                    && q.result.audits.every(r=>r.actor===window.__smokeKbAuditActor)
                    && rows.length>0 && rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor)
                    && document.querySelector('#settings-kb-audit-summary').textContent.includes('actor='+window.__smokeKbAuditActor);
                })()""")
    ui.snapshot(output, 'desktop-dialog-kb-audit-actor', 1440, 1000, verify=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-audit-actor', 'narrow observed actor filter page stays contained',
        '#settings-kb-audit-actor', '#settings-kb-audit-details', """(() => {
                      const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                      return target.value===window.__smokeKbAuditActor && rows.length>0
                        && rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor);
                    })()""")
    time.sleep(0.2)
    ui.js("""(() => {
                  const e=document.querySelector('#settings-kb-audit-actor');
                  e.value='t39-unknown-actor';e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));
                  return true;
                })()""")
    ui.click('#settings-kb-audit-read')
    base.wait_for('unknown actor empty page rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-total')==='0'"
        "&&document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-filter-actor')==='t39-unknown-actor';"))
    actor_unknown = ui.js("""return (() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return {requested:q?.params?.actor||null, rowCount:rows.length, total:q?.result?.total,
                    empty:rows.length===0 && q?.result?.audits?.length===0};
                })()""")
    ui.check('unknown actor stays an exact empty page with no local fallback', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.params.actor==='t39-unknown-actor' && q.result.total===0
                    && rows.length===0 && q.result.audits.length===0;
                })()""")
    ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', window.__smokeKbAuditActor);
                  set('#settings-kb-audit-action', 'proposal.create');
                  return true;
                })()""")
    ui.click('#settings-kb-audit-read')
    base.wait_for('observed actor proposal.create audit combination rendered', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='paged'"
        "&&document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length>0;"))
    actor_combination = ui.js("""return (() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return {action:q?.params?.action||null, actor:q?.params?.actor||null, rowCount:rows.length,
                    allAction:(q?.result?.audits||[]).every(r=>r.action==='proposal.create'),
                    allActor:(q?.result?.audits||[]).every(r=>r.actor===window.__smokeKbAuditActor),
                    domAll:(rows.length>0&&rows.every(r=>r.getAttribute('data-audit-action')==='proposal.create'
                      &&r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor))};
                })()""")
    ui.check('actor plus proposal.create combination filters both dimensions', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.params.actor===window.__smokeKbAuditActor && q.params.action==='proposal.create'
                    && q.result.audits.length>0 && q.result.audits.every(r=>r.actor===window.__smokeKbAuditActor&&r.action==='proposal.create')
                    && rows.length>0 && rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor
                      &&r.getAttribute('data-audit-action')==='proposal.create');
                })()""")
    report['kb_audit_actor_filter'] = {
        'capability':'kb.audit.actor_filter',
        'explicit':actor_explicit, 'unknown':actor_unknown,
        'combination':actor_combination,
        'actor_source':'first row of the explicit unfiltered proposal.create list',
        'rpc_derived':True,
    }
    ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', '');
                  set('#settings-kb-audit-action', '');
                  document.querySelector('#settings-kb-audit-details').open=false;
                  return true;
                })()""")


def _exercise_audit_detail(ui: Any, output: Path, report: dict[str, Any]) -> None:
    audit_detail_unsupported_get_calls = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get').length;")
    ui.js("""(() => {
                  const action=document.querySelector('#settings-kb-audit-action');
                  action.value='proposal.create';action.dispatchEvent(new Event('change',{bubbles:true}));
                  const sec=document.querySelector('#settings-kb-audit-details');sec.open=true;
                  return true;
                })()""")
    ui.click('#settings-kb-audit-read')
    base.wait_for('proposal audit row rendered for detail v1', lambda: ui.js(
        "const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];"
        "return rows.length>0 && rows.length<=20"
        "&&rows.every(row=>row.getAttribute('data-audit-action')==='proposal.create')"
        "&&!!rows[0].querySelector('button');"))
    ui.check('proposal audit detail stays idle until explicit open and unsupported rows sent no get', """(() => {
                  const gets=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get');
                  const row=document.querySelector('#settings-kb-audits > li[data-audit-id]');
                  return gets.length===0 && !!row && !!row.querySelector('button');
                })()""")
    ui.click('#settings-kb-audits > li[data-audit-id] button')
    base.wait_for('proposal audit detail opened', lambda: ui.js(
        "return document.querySelector('#settings-kb-audit-detail').hidden===false"
        "&&document.querySelector('#settings-kb-audit-detail-result').textContent.includes('candidate_digest');"))
    ui.check('proposal audit detail matches exact real row, whitelist and legacy coverage', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result).at(-1);
                  const d=q?.result, row=document.querySelector('#settings-kb-audits > li[data-audit-id]');
                  const keys=o=>Object.keys(o||{}).sort().join(',');
                  return !!q && q.params.scope==='workspace' && q.params.id===row.getAttribute('data-audit-id')
                    && keys(q.params)==='id,scope'
                    && keys(d)==='audit,digest,digest_coverage,integrity,result,scope'
                    && d.scope==='workspace' && d.integrity==='verified'
                    && JSON.stringify(d.digest_coverage)===JSON.stringify(['action','scope_id','item_id','actor','result','scope'])
                    && /^[0-9a-f]{64}$/.test(d.digest)
                    && keys(d.audit)==='action,actor,created_at,id,item_id,operation_id'
                    && d.audit.id===row.getAttribute('data-audit-id')
                    && d.audit.action==='proposal.create'
                    && d.audit.operation_id===row.getAttribute('data-audit-operation-id')
                    && d.audit.item_id===row.getAttribute('data-audit-item-id')
                    && keys(d.result)==='base_revision,candidate_digest,proposal_id,status,target_item_id'
                    && d.result.status==='pending_review' && /^[0-9a-f]{64}$/.test(d.result.candidate_digest)
                    && !JSON.stringify(d).includes('archive') && !JSON.stringify(d.result).includes('export_id')
                    && document.querySelector('#settings-kb-audit-detail-integrity').textContent.includes('id / operation_id / created_at 不在 digest 内')
                    && !document.querySelector('#settings-kb-audit-detail').querySelector('script,img,iframe,object,embed');
                })()""")
    ui.click('#settings-kb-audit-reload-detail')
    base.wait_for('proposal audit detail reloaded exactly once', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result).length===2;"))
    ui.check('proposal audit reload repeats the same explicit get without list or model calls', """(() => {
                  const gets=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result);
                  const lists=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result);
                  return gets.length===2 && gets[0].params.id===gets[1].params.id
                    && gets[0].params.scope===gets[1].params.scope
                    && lists.at(-1).params.action==='proposal.create';
                })()""")
    ui.navigate_panel('#settings-kb-audit-detail')
    ui.js("document.querySelector('#settings-kb-audit-detail').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-dialog-kb-audit-detail', 1440, 1000, verify=False)
    audit_detail_size = snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-audit-detail', 'narrow proposal audit detail stays contained without download controls',
        '#settings-kb-audit-detail-integrity', '#settings-kb-audit-detail',
        "target.textContent.includes('id / operation_id / created_at 不在 digest 内')"
        " && !section.querySelector('a[download],input[type=password],script,img,iframe,object,embed')")
    time.sleep(0.2)
    ui.click('#settings-kb-audit-refresh')
    ui.check('audit list refresh closes detail and never auto reopens it', """(() => {
                  const detail=document.querySelector('#settings-kb-audit-detail');
                  return detail.hidden===true
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get').length===2;
                })()""")
    audit_detail_get_calls = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result).length;")
    audit_detail_export_handles = ui.js("""return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result
                  &&((x.result.result||{}).archive||(x.result.result||{}).export_id)).length;""")
    audit_detail_coverage = ui.js(
        "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.audit.get'&&x.result)?.result?.digest_coverage||null;")
    base.require(audit_detail_coverage == ['action','scope_id','item_id','actor','result','scope'],
                 'audit detail digest coverage differs from the fixed legacy contract')
    report['kb_audit_detail'] = {
        'action':'proposal.create', 'explicit_get_calls':audit_detail_get_calls,
        'digest_coverage':audit_detail_coverage,
        'unsupported_relation_get_calls':audit_detail_unsupported_get_calls,
        'export_handles':audit_detail_export_handles,
        'registry_only_legacy_mismatch':'Node frontend suite; no old binary',
        'narrow_438':audit_detail_size[0] == 438, 'real_provider_calls':0,
    }
    ui.js("""(() => {
                  const action=document.querySelector('#settings-kb-audit-action');
                  action.value='';action.dispatchEvent(new Event('change',{bubbles:true}));
                  document.querySelector('#settings-kb-audit-details').open=false;
                  return true;
                })()""")


def exercise_kb_confidence_snapshot(ui: Any, output: Path) -> None:
    """Inspect a selected item's detail snapshot without reading paginated history."""
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.js("const s=document.querySelector('#settings-kb-scope');s.value='workspace';"
          "s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    base.wait_for('KB item list for confidence timeline', lambda: ui.js(
        "return (document.querySelector('#settings-kb-items')?.textContent||'').includes('Smoke knowledge item external');"))
    selection = ui.js("""const li=[...document.querySelectorAll('#settings-kb-items .settings-kb-item')]
      .find(row=>row.querySelector('strong')?.textContent==='Smoke knowledge item external');
      const button=li?.querySelector('button'), id=li?.dataset.itemId;
      if(!button||!id)return null;
      const start=window.smokeObservations.rpc.length;
      button.click();return [start,id];""")
    base.require(selection, 'KB confidence target item button was not found/clicked')
    confidence_start, confidence_id = selection
    expected_revisions = base.wait_for('KB confidence target item detail response', lambda: ui.js("""
      const [start,id]=arguments;
      const call=window.smokeObservations.rpc.slice(start).find(x=>x.method==='kb.item.get'
        && x.params?.scope==='workspace' && x.params.id===id);
      const item=call?.result?.item;
      return call?.result?.scope==='workspace' && item?.id===id && item.title==='Smoke knowledge item external'
        ? item.revisions : null;""", confidence_start, confidence_id))
    ui.check('KB confidence current detail is the selected target',
             "document.querySelector('#settings-kb-item-title').value==='Smoke knowledge item external'"
             "&&document.querySelector('#settings-kb-history-target').textContent.includes(" + json.dumps(confidence_id) + ")")
    base.wait_for('KB confidence timeline populated', lambda: ui.js(
        "return document.querySelectorAll('#settings-kb-confidence-rows [data-rev-seq]').length>0;"))
    valid_revisions = [row for row in expected_revisions
                       if isinstance(row.get('confidence_before'), (int, float))
                       and isinstance(row.get('confidence_after'), (int, float))
                       and 0 <= row['confidence_before'] <= 1 and 0 <= row['confidence_after'] <= 1]
    valid_revisions.sort(key=lambda row: row['seq'])
    dom_revisions = ui.js("return [...document.querySelectorAll('#settings-kb-confidence-rows [data-rev-seq]')]"
        ".map(e=>({seq:Number(e.dataset.revSeq),before:Number(e.dataset.confidenceBefore),"
        "after:Number(e.dataset.confidenceAfter),delta:Number(e.dataset.confidenceDelta),"
        "text:e.textContent}));")
    base.require(len(dom_revisions) == len(valid_revisions), 'KB confidence timeline row count mismatch')
    up = down = flat = 0
    for dom, expected in zip(dom_revisions, valid_revisions):
        before, after = expected['confidence_before'], expected['confidence_after']
        delta = after - before
        base.require(dom['seq'] == expected['seq']
                     and abs(dom['before'] - before) < 1e-9
                     and abs(dom['after'] - after) < 1e-9
                     and abs(dom['delta'] - delta) < 1e-9,
                     'KB confidence timeline value/order mismatch')
        base.require(str(expected['seq']) in dom['text']
                     and expected.get('change_summary', '') in dom['text'],
                     'KB confidence timeline text mismatch')
        if delta > 0: up += 1
        elif delta < 0: down += 1
        else: flat += 1
    ui.check('KB confidence timeline summary matches valid revisions', """(() => {
      const s=document.querySelector('#settings-kb-confidence-summary')?.textContent||'';
      return s.includes('有效记录 """ + str(len(valid_revisions)) + """ 条')
        &&s.includes('上升 """ + str(up) + """')&&s.includes('下降 """ + str(down) + """')
        &&s.includes('持平 """ + str(flat) + """')&&s.includes('不宣称全量历史');
    })()""")
    ui.check('KB confidence timeline uses existing item revisions without another history RPC',
             "document.querySelector('#settings-kb-confidence-history').dataset.historySource==='kb.item.get'"
             f"&&!window.smokeObservations.rpc.slice({confidence_start}).some(x=>x.method.startsWith('kb.revision.'))")
    ui.snapshot(output, 'desktop-dialog-kb-confidence', 1440, 1000)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-confidence', '438px confidence revision row is visible and fits',
        f'#settings-kb-confidence-rows > li[data-rev-seq="{valid_revisions[0]["seq"]}"]',
        '#settings-kb-confidence-history',
        "section.dataset.historySource==='kb.item.get' && target.scrollWidth<=target.clientWidth+1",
        verify=True)
