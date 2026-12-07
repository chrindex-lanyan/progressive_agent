"""Default workspace KB journeys driven by the isolated browser smoke."""

import json
import time

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_kb_workspace_basics(ui):
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    # The library now defaults to global; this journey exercises workspace
    # categories/items, so select that scope explicitly instead of relying on
    # an implicit workspace default.
    ui.select('#settings-kb-scope', 'workspace')
    base.wait_for('kb workspace loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.observe.summary'&&x.result?.scope==='workspace');"))
    ui.check('kb panel loads summary, categories, tags and items via RPC', """(() => {
          const summary=document.querySelector('#settings-kb-summary').textContent;
          const methods=window.smokeObservations.rpc.map(x=>x.method);
          return summary.includes('范围：workspace') && summary.includes('条目')
            && methods.includes('kb.category.list') && methods.includes('kb.tag.list') && methods.includes('kb.item.list')
            && document.querySelector('#settings-kb-grants').textContent.length>0
            && document.querySelector('#settings-panel-kb').textContent.includes('不直接访问数据库');
        })()""")
    ui.js("document.querySelector('#settings-kb-categories-details').open=true;return true;")
    ui.type('#settings-kb-category-name', 'Smoke category')
    ui.click('#settings-kb-category-create')
    base.wait_for('kb category listed', lambda: ui.js(
        "return document.querySelector('#settings-kb-categories').textContent.includes('Smoke category');"))
    category_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.create'&&x.result)?.result?.category?.id;")
    ui.js("document.querySelector('#settings-kb-categories-details').open=true;const s=document.querySelector('#settings-kb-category-select');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.js("const e=document.querySelector('#settings-kb-category-rename-name');e.value='Smoke category renamed';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.click('#settings-kb-category-rename')
    base.wait_for('kb category renamed via CAS', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.rename'&&x.result)&&document.querySelector('#settings-kb-categories').textContent.includes('Smoke category renamed');"))
    ui.check('kb category rename sends id and expected revision', """(() => {
          const rename=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.rename'&&x.result);
          return !!rename && rename.params.id===""" + json.dumps(category_id) + """
            && rename.params.name==='Smoke category renamed' && Number.isInteger(rename.params.expected_revision);
        })()""")
    ui.js("const s=document.querySelector('#settings-kb-category-select');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.js("const s=document.querySelector('#settings-kb-category-move-parent');s.value='';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.click('#settings-kb-category-move')
    base.wait_for('kb category move sent', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.move'&&x.result);"))
    ui.check('kb category move sends parent and expected revision', """(() => {
          const move=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.move'&&x.result);
          return !!move && move.params.id===""" + json.dumps(category_id) + """
            && move.params.parent_id===null && Number.isInteger(move.params.expected_revision);
        })()""")
    ui.js("document.querySelector('#settings-kb-tags-details').open=true;return true;")
    ui.type('#settings-kb-tag-name', 'smoke-tag')
    ui.click('#settings-kb-tag-create')
    base.wait_for('kb tag listed', lambda: ui.js(
        "return document.querySelector('#settings-kb-tags').textContent.includes('smoke-tag');"))
    tag_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.tag.create'&&x.result)?.result?.tag?.id;")
    ui.js("document.querySelector('#settings-kb-items-details').open=true;return true;")
    ui.js("const s=document.querySelector('#settings-kb-item-category');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.type('#settings-kb-item-title', 'Smoke knowledge item')
    ui.type('#settings-kb-item-body', 'Smoke KB body for search.')
    ui.js("const s=document.querySelector('#settings-kb-item-status');s.value='active';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.type('#settings-kb-item-process', 'Smoke process note')
    ui.type('#settings-kb-item-structure', 'Smoke structure note')
    ui.type('#settings-kb-item-relation', 'Smoke relation summary')
    ui.type('#settings-kb-item-tags', 'smoke-tag')
    ui.click('#settings-kb-item-create')
    base.wait_for('kb item created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.create'&&x.result);"))
    ui.check('kb item create maps tag name to UUID and omits default confidence', """(() => {
          const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.create'&&x.result);
          return !!create && create.params.scope==='workspace' && create.params.status==='active'
            && create.params.category_id===""" + json.dumps(category_id) + """
            && JSON.stringify(create.params.tags)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && !Object.hasOwn(create.params,'confidence')
            && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item');
        })()""")
    ui.js("const b=[...document.querySelectorAll('#settings-kb-items button')].find(x=>x.textContent==='打开详情');b.click();return true;")
    base.wait_for('kb tagged item detail resolves tag names to IDs', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.get'&&x.result)&&document.querySelector('#settings-kb-item-tags').value===" + json.dumps(tag_id) + "&&document.querySelector('#settings-kb-items').textContent.includes('smoke-tag');"))
    ui.check('kb opened item keeps tag name visible and UUID in edit field', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result);
          return !!get && document.querySelector('#settings-kb-item-tags').value===""" + json.dumps(tag_id) + """
            && document.querySelector('#settings-kb-items').textContent.includes('smoke-tag')
            && get.result.item.tags.includes('smoke-tag');
        })()""")
    ui.click('#settings-kb-item-update')
    base.wait_for('kb tagged item updates successfully', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result);"))
    ui.check('kb update submits tag UUID and keeps the tag name after reload', """(() => {
          const update=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.update'&&x.result);
          return !!update && JSON.stringify(update.params.tags)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && document.querySelector('#settings-kb-items').textContent.includes('smoke-tag');
        })()""")
    base.wait_for('kb tagged item update completed', lambda: ui.js(
        "return document.querySelector('#settings-kb-status').textContent.includes('条目已更新');"))
    return category_id, tag_id


def exercise_kb_workspace_first_approval(ui, item_updates_before_review):
    base.wait_for('kb proposal queue loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.list'&&x.result);"))
    ui.check('kb review capability is independent and queue is available', """(() => {
              const note=document.querySelector('#settings-kb-review-capability-note').textContent;
              return note.includes('kb.proposals') && note.includes('kb.review')
                && document.querySelector('#settings-kb-review-details').hidden===false
                && !document.querySelector('#settings-kb-review-list').textContent.includes('localStorage');
            })()""")
    item_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result)?.result?.item?.id;")
    item_revision = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result)?.result?.item?.revision;")
    ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Smoke KB body candidate approved.';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.type('#settings-kb-proposal-reason', 'Smoke review reason')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb pending proposal created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result);"))
    ui.check('kb proposal create sends only changed candidate fields without digest', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result);
              const candidate=call?.params?.candidate||{};
              return !!call && call.params.scope==='workspace'
                && call.params.target_item_id===""" + json.dumps(item_id) + """
                && call.params.base_revision===""" + str(item_revision) + """
                && JSON.stringify(Object.keys(candidate).sort())==='["body"]'
                && candidate.body==='Smoke KB body candidate approved.'
                && call.params.reason==='Smoke review reason';
            })()""")
    ui.check('kb proposal create omits expected revision and digest', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result);
              return !!call && !Object.hasOwn(call.params,'expected_revision') && !Object.hasOwn(call.params,'candidate_digest');
            })()""")
    ui.check('kb proposal create leaves active item JSON unchanged', """(() => {
              return document.querySelector('#settings-kb-item-detail-json').textContent.includes('Smoke KB body for search.');
            })()""")
    ui.check('kb proposal create does not call kb.item.update', """(() => {
              return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review) + """;
            })()""")
    ui.check('pending proposal leaves active item and search data readable', """(() => {
              const panel=document.querySelector('#settings-panel-kb');
              return panel.textContent.includes('Smoke knowledge item')
                && document.querySelector('#settings-kb-review-list').textContent.includes('待审')
                && document.querySelector('#settings-kb-review-detail').hidden===false;
            })()""")
    ui.check('review detail shows candidate diff against current active value', """(() => {
              const diff=document.querySelector('#settings-kb-review-diff').textContent;
              return diff.includes('正文') && diff.includes('当前：Smoke KB body for search.')
                && diff.includes('候选：Smoke KB body candidate approved.');
            })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('kb proposal approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result);"))
    ui.check('kb approve uses proposal revision and refreshes active without item.update', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result);
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result);
              return !!call && call.params.scope==='workspace'
                && call.params.proposal_id===create.result.proposal.id
                && call.params.expected_revision===create.result.proposal.revision
                && call.result.item.body==='Smoke KB body candidate approved.'
                && document.querySelector('#settings-kb-item-body').value==='Smoke KB body candidate approved.'
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review) + """;
            })()""")
    return item_id


def exercise_kb_workspace_saved_revision(ui, output):
    ui.check('saved revision detail starts idle after an approval', "document.querySelector('#settings-kb-revision-detail').hidden&&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get').length===0")
    ui.js("const b=[...document.querySelectorAll('#settings-kb-confidence-rows [data-revision-detail-id]')].at(-1);if(b)b.click();return !!b;")
    base.wait_for('approved saved revision detail', lambda: ui.js(
        "return !document.querySelector('#settings-kb-revision-detail').hidden&&document.querySelector('#settings-kb-revision-detail-changes').textContent.includes('Smoke KB body candidate approved.');"))
    ui.check('saved approval detail uses recorded before and after with an applied-version reference', """(() => {
              const detail=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1).result;
              const approval=window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result).at(-1).result;
              return detail.coverage==='recorded_changes'&&detail.changes.state==='inline'
                &&detail.changes.value.body.before==='Smoke KB body for search.'
                &&detail.changes.value.body.after==='Smoke KB body candidate approved.'
                &&detail.reviews.relationship==='applied_version_reference'
                &&detail.reviews.entries.some(r=>r.proposal_id===approval.proposal.id&&r.applied_revision===detail.revision.seq)
                &&document.querySelector('#settings-kb-revision-detail-reviews').textContent.includes('不能据此认定')
                &&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.content').length===0;
            })()""")
    ui.click('#settings-kb-revision-detail-read')
    base.wait_for('approved revision original text fragment', lambda: ui.js(
        "return document.querySelector('#settings-kb-revision-detail-content').textContent.includes('Smoke KB body candidate approved.');"))
    ui.check('saved revision original text binds the exact record fingerprint and byte range', """(() => {
              const get=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1);
              const part=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.content'&&x.result).at(-1);
              return part.params.revision_id===get.result.revision.id&&part.params.fingerprint.sha256===get.result.changes.fingerprint.sha256
                &&part.result.eof&&part.result.next_offset===new TextEncoder().encode(part.result.text).length
                &&JSON.parse(part.result.text).body.after==='Smoke KB body candidate approved.'
                &&document.querySelector('#settings-kb-revision-detail-next').disabled;
            })()""")
    viewport = 'return [innerWidth,innerHeight];'
    desktop = ui.js(viewport)
    mark = ui.js('return window.smokeObservations.rpc.length;')
    with narrow_viewport(ui, 438):
        ui.navigate_panel('#settings-kb-revision-detail')
        measured = ui.check('438px saved revision detail and original are readable', """(() => {
          const detail=document.querySelector('#settings-kb-revision-detail');
          const body=detail.closest('.settings-body'), page=document.documentElement;
          const changes=detail.querySelector('#settings-kb-revision-detail-changes');
          const original=detail.querySelector('#settings-kb-revision-detail-content');
          const fits=e=>e.clientWidth>0&&e.scrollWidth<=e.clientWidth+1;
          if(innerWidth!==438||!matchMedia('(width: 438px)').matches||detail.hidden||![page,body,detail].every(fits))return false;
          const readable=e=>{
            e.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
            const r=e.getBoundingClientRect(), b=body.getBoundingClientRect();
            return fits(e)&&r.height>0&&r.left>=Math.max(0,b.left)-1&&r.right<=Math.min(innerWidth,b.left+body.clientWidth)+1
              &&r.top>=Math.max(0,b.top)-1&&r.bottom<=Math.min(innerHeight,b.bottom)+1
              &&e.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
          };
          return changes.textContent.includes('Smoke KB body for search.')
            &&changes.textContent.includes('Smoke KB body candidate approved.')
            &&original.textContent.includes('Smoke KB body candidate approved.')
            &&readable(changes)&&readable(original)&&[innerWidth,innerHeight];
        })()""")
        ui.snapshot(output, 'narrow-dialog-kb-saved-revision', 438, 900, preserve_scroll=True, expected_size=measured)
    base.wait_for('saved revision desktop viewport restored', lambda: ui.js(viewport) == desktop)
    ui.click('#settings-kb-revision-detail-close')
    ui.check('closing saved revision detail clears rendered content', "document.querySelector('#settings-kb-revision-detail').hidden&&document.querySelector('#settings-kb-revision-detail-changes').textContent===''&&document.querySelector('#settings-kb-revision-detail-content').textContent===''")
    base.require(not ui.js("return window.smokeObservations.rpc.slice(arguments[0]).some(c=>c.method.startsWith('kb.'));", mark),
                 'saved revision viewport capture or close called KB RPC')


def exercise_kb_workspace_rejection(ui, item_updates_before_review: int) -> None:
    ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Smoke KB body rejected.';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.type('#settings-kb-proposal-reason', 'Smoke review reject reason')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb reject candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result).length>=2;"))
    base.wait_for('kb review idle after reject candidate create', lambda: ui.js(
        "return !document.querySelector('#settings-kb-review-refresh').disabled;"))
    ui.click('#settings-kb-review-refresh')
    base.wait_for('kb reject pending card listed', lambda: ui.js(
        "return !!document.querySelector('#settings-kb-review-list') && document.querySelector('#settings-kb-review-list').textContent.includes('Smoke review reject reason');"))
    ui.js("const card=[...document.querySelectorAll('#settings-kb-review-list li')].find(li=>li.textContent.includes('Smoke review reject reason'));if(card)card.querySelector('button').click();return !!card;")
    base.wait_for('kb reject proposal selected and enabled', lambda: ui.js(
        "const b=document.querySelector('#settings-kb-review-reject');const e=document.querySelector('#settings-kb-review-reject-reason');return !!b&&!b.hidden&&!b.disabled&&!!e&&e.getClientRects().length>0;"))
    ui.type('#settings-kb-review-reject-reason', 'Smoke review rejected')
    ui.click('#settings-kb-review-reject')
    base.wait_for('kb proposal rejected', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.reject'&&x.result);"))
    ui.check('kb reject uses proposal CAS and leaves active unchanged', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.reject'&&x.result);
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.params.reason==='Smoke review reject reason');
              return !!call && call.params.scope==='workspace'
                && call.params.proposal_id===create.result.proposal.id
                && call.params.expected_revision===create.result.proposal.revision
                && call.params.reason==='Smoke review rejected'
                && call.result.proposal.status==='rejected'
                && document.querySelector('#settings-kb-item-detail-json').textContent.includes('Smoke KB body candidate approved.')
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review) + """;
            })()""")


def exercise_kb_workspace_stale_approval(ui, item_updates_before_review):
    ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Smoke KB body external pending.';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.type('#settings-kb-proposal-reason', 'Smoke review external CAS')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb external candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result).length>=3;"))
    ui.js("const t=document.querySelector('#settings-kb-item-title');t.value='Smoke knowledge item external';t.dispatchEvent(new Event('input',{bubbles:true}));const e=document.querySelector('#settings-kb-item-body');e.value='External active body';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")
    ui.click('#settings-kb-item-update')
    base.wait_for('external active edit bumps item revision', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update'&&x.result).length===" + str(item_updates_before_review + 1) + ";"))
    base.wait_for('external active edit completed', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.title==='Smoke knowledge item external');"))
    ui.check('external active edit is a real base revision change', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.update'&&x.result);
              const approved=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result);
              return !!call && !!approved && call.result.item.title==='Smoke knowledge item external'
                && call.params.expected_revision===approved.result.item.revision
                && call.result.item.revision===approved.result.item.revision+1;
            })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('kb stale proposal approve rejected', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.error);"))
    for _ in range(40):
        if ui.js("return document.querySelector('#settings-kb-review-approve').disabled===true;"):
            break
        time.sleep(0.05)
    ui.check('stale proposal CAS blocks approval, keeps active and requires reread', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.error);
              return !!call && call.error.data?.code==='kb_proposal_base_mismatch'
                && document.querySelector('#settings-kb-status').textContent.includes('revision')
                && document.querySelector('#settings-kb-review-detail-status').textContent.includes('重新读取')
                && document.querySelector('#settings-kb-review-approve').disabled===true
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review + 1) + """;
            })()""")


def exercise_kb_workspace_reject_stale_proposal(ui):
    pending_gets = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.get'&&x.result).length;")
    ui.click('#settings-kb-review-reload-proposal')
    base.wait_for('kb evidence scenario reloads stale pending proposal', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.get'&&x.result).length>" + str(pending_gets) + ";"))
    ui.type('#settings-kb-review-reject-reason', 'Smoke evidence pending cleanup')
    ui.click('#settings-kb-review-reject')
    base.wait_for('kb evidence scenario clears stale pending proposal', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.reject'&&x.result&&x.params.reason==='Smoke evidence pending cleanup');"))


def exercise_kb_workspace_first_evidence_approval(ui, item_updates_before_review):
    ui.js("const c=document.querySelector('#settings-kb-candidate-evidence-enable');c.checked=true;c.dispatchEvent(new Event('change',{bubbles:true}));return c.checked;")
    ui.js("document.querySelector('#settings-kb-candidate-evidence-add').click();const row=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows li')].at(-1);const set=(f,v)=>{const e=row.querySelector('[data-evidence-field=\\\"'+f+'\\\"]');e.value=v;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};set('kind','url');set('locator','https://example.test/smoke-evidence');set('excerpt','Smoke evidence excerpt');set('captured_at','2026-11-03T12:00:00Z');return row.textContent;")
    ui.type('#settings-kb-proposal-reason', 'Smoke evidence candidate')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb evidence candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.candidate&&Array.isArray(x.result.proposal.candidate.evidence)&&x.result.proposal.candidate.evidence.length===1);"))
    ui.check('kb evidence candidate sends new row without browser ID', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence));
                  const row=call&&call.params.candidate.evidence[0];
                  return !!row && !Object.hasOwn(row,'id') && row.kind==='url' && row.locator==='https://example.test/smoke-evidence'
                    && row.captured_at==='2026-11-03T12:00:00Z'
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review + 1) + """;
                })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('kb evidence candidate approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.id===[...window.smokeObservations.rpc].reverse().find(y=>y.method==='kb.proposal.create'&&y.result&&Array.isArray(y.result.proposal.candidate?.evidence))?.result?.proposal?.id);"))
    ui.check('kb evidence approve applies active evidence without direct evidence RPC', """(() => {
                  const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result);
                  return !!approve && Array.isArray(approve.result.item?.evidence) && approve.result.item.evidence.length===1
                    && approve.result.item.evidence[0].locator==='https://example.test/smoke-evidence'
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0;
                })()""")


def exercise_kb_workspace_evidence_modification(ui, output):
    ui.js("const e=document.querySelector('#settings-kb-candidate-evidence-enable');e.checked=true;e.dispatchEvent(new Event('change',{bubbles:true}));return true;")
    ui.js("const row=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows li')][0];const e=row.querySelector('[data-evidence-field=\\\"locator\\\"]');e.value='https://example.test/smoke-evidence-modified';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.navigate_panel('#settings-kb-candidate-evidence')
    ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-evidence').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-evidence-editor', 1440, 1000, verify=False)
    with narrow_viewport(ui, 438):
        measured = ui.check('438px populated evidence rows contain all fields without overflow', """(() => {
                      const box=document.querySelector('#settings-kb-candidate-evidence');
                      const body=box.closest('.settings-body'), page=document.documentElement;
                      const rows=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows li')];
                      const fits=e=>e.clientWidth>0&&e.scrollWidth<=e.clientWidth+1;
                      if(innerWidth!==438||!matchMedia('(width: 438px)').matches||box.hidden
                        ||rows.length!==1||![page,body,box].every(fits))return false;
                      const grid=rows[0].querySelector('.settings-grid');
                      const fields=[...grid.querySelectorAll('input,select,textarea')];
                      grid.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
                      const b=body.getBoundingClientRect();
                      return fields.length===4&&fields.every(node=>{
                        const r=node.getBoundingClientRect();
                        return r.width>0&&r.height>0&&r.left>=Math.max(0,b.left)-1
                          &&r.right<=Math.min(innerWidth,b.left+body.clientWidth)+1
                          &&r.top>=Math.max(0,b.top)-1&&r.bottom<=Math.min(innerHeight,b.top+body.clientHeight)+1;
                      })&&[innerWidth,innerHeight];
                    })()""")
        ui.snapshot(output, 'narrow-dialog-kb-evidence-editor', 438, 900,
                    preserve_scroll=True, expected_size=measured)
    time.sleep(0.2)
    ui.type('#settings-kb-proposal-reason', 'Smoke evidence modify')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb evidence modify candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence)&&x.result.proposal.candidate.evidence.length===1).length>=2;"))
    ui.check('kb evidence modify keeps the Core-assigned ID', """(() => {
                  const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence)&&x.result.proposal.candidate.evidence.length===1);
                  const previous=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence));
                  const row=calls.at(-1)?.params.candidate.evidence[0];
                  return !!row && !!row.id && row.id===previous?.result?.item?.evidence?.[0]?.id
                    && row.locator==='https://example.test/smoke-evidence-modified';
                })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('kb evidence modify approved', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence)).length>=2;"))
    ui.check('kb evidence modify approval increments item revision once', """(() => {
                  const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence));
                  return calls.length>=2 && calls.at(-1).result.item.evidence[0].locator==='https://example.test/smoke-evidence-modified'
                    && calls.at(-1).result.item.revision===calls.at(-2).result.item.revision+1;
                })()""")


def exercise_kb_workspace_evidence_omission(ui):
    ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke evidence omission';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.type('#settings-kb-proposal-reason', 'Smoke evidence omission')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb evidence omission candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');"))
    ui.check('kb evidence omission never sends candidate evidence', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');
                  return !!call && !Object.hasOwn(call.params.candidate,'evidence');
                })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('kb evidence omission approved', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');"))
    ui.check('kb evidence omission approval preserves active evidence', """(() => {
                  const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');
                  return !!approve && Array.isArray(approve.result.item?.evidence) && approve.result.item.evidence.length===1
                    && approve.result.item.evidence[0].locator==='https://example.test/smoke-evidence-modified';
                })()""")


def exercise_kb_workspace_evidence_clear(ui, item_updates_before_review):
    ui.js("const e=document.querySelector('#settings-kb-candidate-evidence-enable');e.checked=true;e.dispatchEvent(new Event('change',{bubbles:true}));const buttons=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows button')].filter(b=>b.textContent==='移除该证据行');buttons[0]?.click();return true;")
    ui.type('#settings-kb-proposal-reason', 'Smoke evidence clear all')
    ui.click('#settings-kb-proposal-create')
    base.wait_for('kb evidence clear candidate created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence)&&x.result.proposal.candidate.evidence.length===0);"))
    ui.check('kb evidence clear-all sends explicit empty array', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence));
                  return !!call && Array.isArray(call.params.candidate.evidence) && call.params.candidate.evidence.length===0
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0;
                })()""")
    ui.click('#settings-kb-review-approve')
    base.wait_for('kb evidence clear approved', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence)&&x.result.item.evidence.length===0).length>=1;"))
    ui.check('kb evidence clear approval leaves no active evidence and still no direct write', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence)&&x.result.item.evidence.length===0);
                  return !!call && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review + 1) + """;
                })()""")


def exercise_kb_workspace_restore_title_after_evidence_clear(ui, output):
    ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke knowledge item external';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.click('#settings-kb-item-update')
    base.wait_for('evidence scenario restores searchable active title', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.title==='Smoke knowledge item external'&&Array.isArray(x.result.item.evidence)&&x.result.item.evidence.length===0);"))
    ui.js("const c=document.querySelector('#settings-kb-candidate-evidence-enable');if(c&&!c.checked){c.checked=true;c.dispatchEvent(new Event('change',{bubbles:true}));}return true;")
    ui.navigate_panel('#settings-kb-candidate-evidence')
    ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-evidence').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-evidence', 1440, 1000, verify=False)


def exercise_kb_workspace_reselect_rejected_proposal(ui):
    # The stale pending proposal was rejected to unblock evidence creates.
    # Re-select its durable rejected record for the existing narrow
    # detail checks instead of expecting the old pending selection.
    ui.js("const s=document.querySelector('#settings-kb-review-status-filter');s.value='rejected';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    base.wait_for('evidence scenario lists rejected external proposal', lambda: ui.js(
        "return document.querySelector('#settings-kb-review-list').textContent.includes('Smoke review external CAS');"))
    ui.js("const card=[...document.querySelectorAll('#settings-kb-review-list li')].find(li=>li.textContent.includes('Smoke review external CAS'));if(card)card.querySelector('button').click();return !!card;")
    base.wait_for('evidence scenario restores rejected external proposal detail', lambda: ui.js(
        "return document.querySelector('#settings-kb-review-detail').hidden===false&&document.querySelector('#settings-kb-review-diff').textContent.includes('候选：Smoke KB body external pending.');"))


def exercise_kb_workspace_review_layout(ui, output):
    ui.navigate_panel('#settings-kb-review-details')
    ui.js("document.querySelector('#settings-kb-review-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-review', 1440, 1000, verify=False)
    # Hand off the narrow outer window to the following evidence view.
    with narrow_viewport(ui, 438, restore_window=(438, 900)):
        ui.navigate_panel('#settings-kb-review-details')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;return true;")
        queue_size = ui.check('narrow review queue/detail has no horizontal overflow', """(() => {
              const details=document.querySelector('#settings-kb-review-details');
              const pane=details.closest('.settings-body'), page=document.documentElement;
              const cards=document.querySelectorAll('#settings-kb-review-list > li');
              const card=[...cards].find(li=>li.textContent.includes('Smoke review external CAS'));
              if(innerWidth!==438||!matchMedia('(width: 438px)').matches||!details.open||!card)return false;
              card.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
              const r=card.getBoundingClientRect(), b=pane.getBoundingClientRect();
              const contained=[...details.querySelectorAll('p,pre,button,ul,li,input,textarea')].every(node=>{
                const rect=node.getBoundingClientRect(); return rect.width===0||(rect.left>=-1&&rect.right<=innerWidth+1);
              });
              return [page,pane,details].every(node=>node.scrollWidth<=node.clientWidth+1)&&contained
                &&r.width>0&&r.height>0&&r.top>=Math.max(0,b.top)-1&&r.bottom<=Math.min(innerHeight,b.bottom)+1
                &&card.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2))&&[innerWidth,innerHeight];
            })()""")
        ui.snapshot(output, 'narrow-dialog-kb-review', 438, 900, preserve_scroll=True, expected_size=queue_size)
        ui.navigate_panel('#settings-kb-review-diff')
        detail_size = ui.check('narrow selected review detail/diff is visible and reachable', """(() => {
              const detail=document.querySelector('#settings-kb-review-detail');
              const diff=document.querySelector('#settings-kb-review-diff');
              const card=[...diff.querySelectorAll('.settings-kb-proposal-diff')].find(node=>
                node.textContent.includes('候选：Smoke KB body external pending.'));
              if(innerWidth!==438||!matchMedia('(width: 438px)').matches||detail.hidden||!card)return false;
              card.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
              const rect=diff.getBoundingClientRect(), r=card.getBoundingClientRect();
              const b=detail.closest('.settings-body').getBoundingClientRect();
              return rect.left>=-1&&rect.right<=innerWidth+1&&r.width>0&&r.height>0
                &&r.top>=Math.max(0,b.top)-1&&r.bottom<=Math.min(innerHeight,b.bottom)+1
                &&card.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2))&&[innerWidth,innerHeight];
            })()""")
        ui.snapshot(output, 'narrow-dialog-kb-review-detail', 438, 900, preserve_scroll=True, expected_size=detail_size)


def exercise_kb_workspace_empty_evidence_layout(ui, output, evidence_candidate_supported):
    with narrow_viewport(ui, 438):
        ui.navigate_panel('#settings-kb-candidate-evidence')
        measured = ui.check('narrow evidence candidate editor has no horizontal overflow', """((supported) => {
              const viewport=window.innerWidth, size=[viewport,innerHeight];
              if(viewport!==438||!matchMedia('(width: 438px)').matches) return false;
              const box=document.querySelector('#settings-kb-candidate-evidence');
              if(!supported) return box.hidden&&size;
              const empty=box.querySelector('#settings-kb-candidate-evidence-rows > .empty');
              if(box.hidden||!empty) return false;
              box.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
              const pane=box.closest('.settings-body'), b=pane.getBoundingClientRect();
              const contained=[...box.querySelectorAll('p,button,ul,li,input,textarea,select,label')].every(node=>{
                const r=node.getBoundingClientRect(); return r.width===0 || (r.left>=-1 && r.right<=viewport+1);
              });
              const controls=['enable','add','reset'].map(action=>box.querySelector('#settings-kb-candidate-evidence-'+action));
              const reachable=[empty,...controls].every(node=>{
                if(!node||node.disabled)return false;
                const r=node.getBoundingClientRect();
                return r.width>0&&r.height>0
                  &&r.left>=Math.max(0,b.left)-1&&r.right<=Math.min(viewport,b.left+pane.clientWidth)+1
                  &&r.top>=Math.max(0,b.top)-1&&r.bottom<=Math.min(innerHeight,b.top+pane.clientHeight)+1
                  &&node.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
              });
              return [document.documentElement,pane,box].every(node=>node.scrollWidth<=node.clientWidth+1)
                &&contained&&reachable&&size;
            })(""" + json.dumps(evidence_candidate_supported) + ')')
        ui.snapshot(output, 'narrow-dialog-kb-evidence', 438, 900, preserve_scroll=True, expected_size=measured)


def exercise_kb_workspace_tagged_list_layout(ui, output):
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.navigate_panel('#settings-kb-items')
    ui.js("document.querySelector('#settings-kb-items').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-tagged-list', 1440, 1000, verify=False)
    with narrow_viewport(ui, 438):
        ui.navigate_panel('#settings-kb-items')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;return true;")
        measured = ui.check('438px tagged KB item list keeps the title, tag and detail action visible', """(() => {
              if(innerWidth!==438||!matchMedia('(width: 438px)').matches)return false;
              const list=document.querySelector('#settings-kb-items');
              const selected=document.querySelector('#settings-kb-item-filter').value;
              const card=[...list.querySelectorAll('li[data-item-id]')].find(row=>row.dataset.itemId===selected);
              if(!card)return false;
              const title=card.querySelector('strong');
              const tag=[...card.querySelectorAll('p.hint')].find(node=>node.textContent==='tags：smoke-tag');
              const open=[...card.querySelectorAll('.actions button')].find(node=>node.textContent==='打开详情');
              if(!title?.textContent.startsWith('Smoke knowledge item')||!tag||!open||open.disabled)return false;
              card.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
              const pane=list.closest('.settings-body'), b=pane.getBoundingClientRect();
              return [document.documentElement,pane,list,card].every(node=>node.scrollWidth<=node.clientWidth+1)
                &&[card,title,tag,open].every(node=>{
                  const r=node.getBoundingClientRect();
                  return r.width>0&&r.height>0
                    &&r.left>=Math.max(0,b.left)-1&&r.right<=Math.min(innerWidth,b.left+pane.clientWidth)+1
                    &&r.top>=Math.max(0,b.top)-1&&r.bottom<=Math.min(innerHeight,b.top+pane.clientHeight)+1
                    &&node.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
                })&&[innerWidth,innerHeight];
            })()""")
        ui.snapshot(output, 'narrow-dialog-kb-tagged-list', 438, 900, preserve_scroll=True, expected_size=measured)


def exercise_kb_workspace_filtered_list_and_search(ui, tag_id, category_id):
    selected = ui.js("return document.querySelector('#settings-kb-item-filter').value;")

    def cursor():
        return ui.js("return window.smokeObservations.rpc.length;")

    def check_page(label, start, *, tags=(), category=None, search=False):
        expected = dict(start=start, id=selected, tags=tags, category=category, search=search)
        ui.check(label, """(e => {
          const calls=window.smokeObservations.rpc.slice(e.start).filter(x=>['kb.item.list','kb.search'].includes(x.method));
          if(calls.length!==1)return false;
          const {method,params:p,result:r,http,error}=calls[0];
          if(method!==(e.search?'kb.search':'kb.item.list')||http!==200||error||!r||!p)return false;
          if(p.scope!=='workspace'||p.limit!==10||(p.offset??0)!==0||(p.category_id??null)!==e.category
            ||JSON.stringify(p.tag_ids??[])!==JSON.stringify(e.tags)||(e.search&&p.query!=='Smoke knowledge'))return false;
          const rows=e.search?r.hits:r.items;
          if(r.scope!=='workspace'||r.offset!==0||r.limit!==10||r.total!==1||rows?.length!==1
            ||!e.id||rows[0]?.id!==e.id||!rows[0].title?.startsWith('Smoke knowledge item'))return false;
          const $=id=>document.querySelector('#settings-kb-'+id);
          const page=e.search?'search':'item';
          const cards=$(e.search?'search-results':'items').querySelectorAll(':scope > li');
          if(cards.length!==1||cards[0].querySelector('strong')?.textContent!==rows[0].title
            ||$(page+'-page-info').textContent!=='第 1–1 / 共 1 条 · 当前页 1 条'
            ||!$(page+'-prev').disabled||!$(page+'-next').disabled)return false;
          if(e.search)return [...cards[0].querySelectorAll('p.hint')].some(n=>n.textContent.startsWith('id：'+e.id+' ·'))
            &&!document.querySelector('#settings-panel-kb').textContent.includes('localStorage');
          return cards[0].dataset.itemId===e.id && $('item-filter').value===e.id
            &&(!e.category||(!$('item-detail').hidden&&$('status').textContent.includes('条目页已读取')));
        })(""" + json.dumps(expected) + ')')

    start = cursor()
    ui.js("const s=document.querySelector('#settings-kb-item-page-size');s.value='10';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    check_page('kb item page size and boundaries come from response total', start)
    ui.type('#settings-kb-item-tag-filter', 'smoke-tag')
    start = cursor()
    ui.click('#settings-kb-item-filter-apply')
    check_page('kb item tag filter submits the selected tag UUID', start, tags=[tag_id])
    start = cursor()
    ui.js("const s=document.querySelector('#settings-kb-item-filter-category');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    check_page('kb item category filter is explicit and keeps the current item usable', start, tags=[tag_id], category=category_id)
    ui.js("document.querySelector('#settings-kb-search-details').open=true;return true;")
    ui.type('#settings-kb-search-query', 'Smoke knowledge')
    ui.type('#settings-kb-search-tag-filter', 'smoke-tag')
    ui.js("const s=document.querySelector('#settings-kb-search-page-size');s.value='10';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    start = cursor()
    ui.click('#settings-kb-search')
    check_page('kb search uses UUID tag filter, page size and returns a hit', start, tags=[tag_id], search=True)


def exercise_kb_workspace_tagged_editor_layout(ui, output, tag_id):
    """Frame the assigned tag in the open item editor, not the preceding evidence form."""
    field = '#settings-kb-item-tags'
    section = '#settings-kb-items-details'
    condition = """section.open && section.querySelector('#settings-kb-item-filter').value!==''
        && !target.disabled && !target.readOnly && target.value!=='' && target.value===""" + json.dumps(tag_id) + """
        && target.labels[0]?.textContent.includes('标签') && visibleInPane(target.labels[0])"""
    start = ui.js("return window.smokeObservations.rpc.length;")
    ui.navigate_panel(field)
    capture_viewport_target(ui, output, 'desktop-dialog-kb-tagged', 'desktop KB tagged item editor shows assigned tag',
                            field, section, condition, window_size=(1440, 1000))
    snapshot_kb_438(ui, output, 'narrow-dialog-kb-tagged', '438px KB tagged item editor shows assigned tag',
                    field, section, condition)
    base.require(ui.js("return !window.smokeObservations.rpc.slice(arguments[0]).some(x=>x.method.startsWith('kb.'));", start),
                 'tagged editor captures must not issue KB requests')
