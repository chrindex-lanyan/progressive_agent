"""Default workspace KB merge job lifecycle for the isolated browser smoke."""

import json
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


def exercise_kb_workspace_merge_jobs(ui: Any, output: Path) -> tuple[str, str]:
    ui.js("document.querySelector('#settings-kb-merge-details').open=true;document.querySelector('#settings-kb-grants-details').open=true;return true;")
    ui.navigate_panel('#settings-kb-merge-details')
    ui.js("document.querySelector('#settings-kb-merge-details').scrollIntoView({block:'start'});return true;")
    ui.click('#settings-kb-merge-preview')
    base.wait_for('merge preview without grant', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.preview'&&x.result);"))
    ui.check('merge preview needs no grant and shows active/excluded digest counts', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.preview'&&x.result);
          const meta=document.querySelector('#settings-kb-merge-preview-meta').textContent;
          return !!call && Object.keys(call.params).join(',')==='source_scope'
            && call.result.source_digest.length===64 && call.result.counts.items>0
            && meta.includes('source_digest') && meta.includes('active ')
            && !window.smokeObservations.rpc.some(x=>x.method==='grant.grant');
        })()""")
    initial_merge_source_digest = ui.js("return window.smokeObservations.rpc.find(x=>x.method==='kb.merge.preview'&&x.result).result.source_digest;")
    ui.click('#settings-kb-merge-plan')
    base.wait_for('merge plan denied without read grant', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.plan'&&x.error);"))
    ui.check('merge plan without read grant is denied without auto grant or target write', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.error);
          return !!call && call.error.data?.code==='kb_grant_denied'
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply')
            && !window.smokeObservations.rpc.some(x=>x.method==='grant.grant')
            && document.querySelector('#settings-kb-merge-preview-meta').textContent.includes('active ');
        })()""")
    ui.click('#settings-kb-grant-read')
    base.wait_for('merge read grant recorded', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.result&&x.params.scopes.includes('read'));"))
    ui.click('#settings-kb-merge-plan')
    base.wait_for('merge plan after read grant', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).length>0;"))
    ui.check('merge plan sends preview source digest and no local update target', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result);
          return !!call && call.params.source_scope==='workspace' && call.params.target_scope==='global'
            && call.params.expected_source_digest===""" + json.dumps(initial_merge_source_digest) + """
            && !Object.hasOwn(call.params,'update') && !Object.hasOwn(call.params,'item_mappings')
            && call.result.plan_digest.length===64 && call.result.job.status==='planned'
            && call.result.job.plan_digest===call.result.plan_digest
            && document.querySelector('#settings-kb-merge-units').textContent.includes('计划 target_id')
            && document.querySelector('#settings-kb-merge-mappings').textContent.includes('target_id');
        })()""")
    first_merge_job = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.id;")
    first_merge_digest = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.plan_digest;")
    ui.navigate_panel('#settings-kb-merge-details')
    ui.js("document.querySelector('#settings-kb-merge-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-merge-plan', 1440, 1000, verify=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-merge-plan', 'narrow merge plan has no horizontal overflow',
        '#settings-kb-merge-units .settings-kb-merge-unit', '#settings-kb-merge-details',
        "target.textContent.includes('source_ref') && target.textContent.includes('计划 target_id')"
        " && document.querySelector('#settings-kb-merge-mappings').textContent.includes('source_key')")
    ui.click('#settings-kb-merge-apply')
    base.wait_for('merge apply denied without write grant', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply'&&x.error);"))
    ui.check('merge apply without write grant is denied and leaves job planned', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.error);
          return !!call && call.error.data?.code==='kb_grant_denied'
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply'&&x.result)
            && document.querySelector('#settings-kb-merge-job-meta').textContent.includes('status planned');
        })()""")
    ui.click('#settings-kb-grant-write')
    base.wait_for('merge write grant recorded', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result&&x.params.scopes.includes('write')).length>0;"))
    read_grant_id = ''
    for _ in range(30):
        grant_results = json.loads(ui.js(
            "return JSON.stringify(window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result).map(x=>x.result));") or '[]')
        read_grant_id = next((grant['grant_id'] for result in reversed(grant_results)
                              for grant in result.get('grants', []) if grant.get('scope') == 'read'), '')
        if read_grant_id:
            break
        time.sleep(0.05)
    assert read_grant_id, 'read grant id must exist immediately after write grant: ' + json.dumps(grant_results, ensure_ascii=False)
    base.wait_for('read grant selected in Grant UI early', lambda: ui.js(
        "const s=document.querySelector('#settings-kb-grant-select');s.value=" + json.dumps(read_grant_id)
        + ";return s.value===" + json.dumps(read_grant_id) + ";"))
    ui.click('#settings-kb-merge-apply')
    base.wait_for('merge apply completed', lambda: ui.js(
        "const a=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result);return !!a&&a.result.job.status==='completed';"))
    ui.check('merge apply sends only job id/plan digest/confirm and completes', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result);
          return !!call && Object.keys(call.params).sort().join(',')==='confirm,job_id,plan_digest'
            && call.params.job_id===""" + json.dumps(first_merge_job) + """
            && call.params.plan_digest===""" + json.dumps(first_merge_digest) + """
            && call.params.confirm===true && call.result.job.id===call.params.job_id
            && call.result.job.plan_digest===call.params.plan_digest
            && document.querySelector('#settings-kb-merge-status').textContent.includes('已完成')
            && document.querySelector('#settings-kb-merge-apply').disabled===true;
        })()""")
    ui.navigate_panel('#settings-kb-merge-job-meta')
    ui.js("document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-merge-completed', 1440, 1000, verify=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-merge-completed', 'narrow merge shows the completed job',
        '#settings-kb-merge-job-meta', '#settings-kb-merge-details',
        "target.textContent.includes('job_id '+" + json.dumps(first_merge_job) + "+' · status completed')")
    apply_requests_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply').length;")
    ui.js("document.querySelector('#settings-kb-merge-apply').onclick();return true;")
    time.sleep(0.3)
    ui.check('completed merge is read-only and repeated apply sends no duplicate request', """(() => {
          const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply');
          const successful=calls.filter(x=>x.result);
          return calls.length===""" + str(apply_requests_before) + """ && successful.length===1
            && document.querySelector('#settings-kb-merge-apply').disabled===true
            && successful[0].result.job.counts.applied>0;
        })()""")
    ui.js("document.querySelector('#settings-kb-merge-preview').click();return true;")
    base.wait_for('merge preview after completed unchanged source', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).length>=2;"))
    ui.check('merge apply does not change workspace source digest', """(() => {
          const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result);
          return calls.at(-1).result.source_digest===""" + json.dumps(initial_merge_source_digest) + """;
        })()""")
    ui.click('#settings-kb-merge-plan')
    base.wait_for('merge second plan for cancel', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).length>=2;"))
    second_cancel_job = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.id;")
    second_cancel_revision = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.revision;")
    ui.click('#settings-kb-merge-cancel')
    base.wait_for('merge planned cancel completed with revision CAS', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.cancel'&&x.result);"))
    ui.check('merge planned cancel uses latest revision and leaves source unchanged', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.cancel'&&x.result);
          return !!call && call.params.source_scope==='workspace'
            && call.params.job_id===""" + json.dumps(second_cancel_job) + """
            && call.params.expected_revision===""" + str(second_cancel_revision) + """
            && call.result.job.status==='cancelled'
            && call.result.job.id===call.params.job_id
            && document.querySelector('#settings-kb-merge-apply').disabled===true
            && [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.preview'&&x.result).result.source_digest===""" + json.dumps(initial_merge_source_digest) + """;
        })()""")
    ui.navigate_panel('#settings-kb-merge-job-meta')
    ui.js("document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-merge-cancelled', 1440, 1000, verify=False)
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-merge-cancelled', 'narrow merge job status and source unchanged text is reachable',
        '#settings-kb-merge-job-meta', '#settings-kb-merge-details',
        "target.textContent.includes('job_id '+" + json.dumps(second_cancel_job) + "+' · status cancelled')")
    second_cancel_digest = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.plan_digest;")
    selected_read = False
    for _ in range(20):
        selected_read = ui.js(
            "const s=document.querySelector('#settings-kb-grant-select');s.value=" + json.dumps(read_grant_id)
            + ";return s.value===" + json.dumps(read_grant_id) + ";")
        if selected_read:
            break
        time.sleep(0.05)
    assert selected_read, 'read grant must remain selectable in Grant UI before revoke'
    ui.check('Grant UI selects the read grant before revoke',
             "(() => { const s=document.querySelector('#settings-kb-grant-select'); return s.value==="
             + json.dumps(read_grant_id) + "; })()")
    ui.click('#settings-kb-grant-revoke')
    base.wait_for('merge read grant revoked', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='grant.revoke'&&!x.error);"))
    ui.check('merge read grant revoke uses the selected read grant', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='grant.revoke'&&!x.error);
          return !!call && call.params.grant_id===""" + json.dumps(read_grant_id) + """;
        })()""")
    ui.click('#settings-kb-merge-refresh')
    base.wait_for('merge list denied after read revoke', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.list'&&x.error);"))
    ui.check('revoked read rejects the real list and clears cached job details without creating barrier', """(() => {
          const l=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.list'&&x.error);
          return !!l && l.error.data?.code==='kb_grant_denied'
            && document.querySelector('#settings-kb-merge-refresh-job').disabled===true
            && !document.querySelector('#settings-kb-merge-job-meta').textContent.includes('status cancelled')
            && !document.querySelector('#settings-kb-merge-jobs').textContent.includes(""" + json.dumps(second_cancel_job) + """)
            && !document.querySelector('#settings-kb-merge-job-meta').textContent.includes('对账屏障');
        })()""")
    ui.click('#settings-kb-grant-read')
    base.wait_for('merge read grant restored', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result&&x.params.scopes.includes('read')).length>=2;"))
    ui.click('#settings-kb-merge-refresh')
    base.wait_for('merge list succeeds after read regrant', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.list'&&x.result);"))
    ui.check('regrant read lists the original cancelled job without auto-get', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.list'&&x.result);
          return !!call && call.result.jobs.some(j=>j.id===""" + json.dumps(second_cancel_job) + """
              && j.plan_digest===""" + json.dumps(second_cancel_digest) + """)
            && document.querySelector('#settings-kb-merge-jobs').textContent.includes(""" + json.dumps(second_cancel_job) + """)
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.get'&&x.result);
        })()""")
    ui.js("const id=" + json.dumps(second_cancel_job) + ";const card=[...document.querySelectorAll('#settings-kb-merge-jobs li')].find(li=>li.textContent.includes(id));const b=card?.querySelector('button');b?.click();return !!b;")
    base.wait_for('merge get succeeds after regrant and explicit open', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.get'&&x.result);"))
    ui.check('original terminal job get returns same id/digest after read restore', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.get'&&x.result);
          return !!call && call.params.job_id===""" + json.dumps(second_cancel_job) + """
            && call.result.job.id===""" + json.dumps(second_cancel_job) + """
            && call.result.job.plan_digest===""" + json.dumps(second_cancel_digest) + """
            && call.result.job.status==='cancelled'
            && document.querySelector('#settings-kb-merge-job-meta').textContent.includes('status cancelled');
        })()""")
    ui.navigate_panel('#settings-kb-merge-jobs')
    ui.js("document.querySelector('#settings-kb-merge-jobs').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-merge-list-get', 1440, 1000, verify=False)
    # Frame the listed job we actually opened, not a second copy of its detail screenshot.
    card_index = ui.js("const cards=[...document.querySelector('#settings-kb-merge-jobs').children];"
                       "return 1+cards.findIndex(card=>card.textContent.includes(" + json.dumps(second_cancel_job) + "));")
    assert card_index, 'opened merge job must remain listed'
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-merge-list-get', 'narrow merge list/get evidence has no horizontal overflow',
        f'#settings-kb-merge-jobs > :nth-child({card_index})', '#settings-kb-merge-details', """(() => {
          const jobs=target.parentElement, meta=document.querySelector('#settings-kb-merge-job-meta');
          const id=""" + json.dumps(second_cancel_job) + """;
          return jobs.scrollWidth<=jobs.clientWidth+1 && target.textContent.includes('job_id '+id)
            && target.querySelector('strong')?.textContent.includes('cancelled') && target.querySelector('button')
            && meta.textContent.includes('job_id '+id+' · status cancelled');
        })()""")
    return initial_merge_source_digest, second_cancel_job


def exercise_kb_workspace_merge_update(
    ui: Any, output: Path, graph_grand_id: str, initial_merge_source_digest: str,
    graph_select_item: Callable[[str], None],
) -> None:
    def click_merge(action: str, label: str) -> str:
        # Entries are appended on send and filled in place on response.
        start = ui.js("return window.smokeObservations.rpc.length;")
        ui.click('#settings-kb-merge-' + action)
        index = base.wait_for(label, lambda: ui.js("""
            const rpc=window.smokeObservations.rpc;
            const i=rpc.findIndex((x,i)=>i>=arguments[0] && x.method===arguments[1]);
            return rpc[i]?.result ? i+1 : 0;
        """, start, 'kb.merge.' + action))
        return f'window.smokeObservations.rpc[{index-1}]'

    ui.driver.set_window_rect(width=1440, height=1000)
    time.sleep(0.2)
    call = click_merge('preview', 'merge preview after cancel still unchanged source')
    ui.check('merge cancel keeps source workspace digest unchanged', """(() => {
          const call=""" + call + """;
          return Object.keys(call.params).join(',')==='source_scope' && call.params.source_scope==='workspace'
            && call.result.source_digest===""" + json.dumps(initial_merge_source_digest) + """;
        })()""")
    ui.js("const s=document.querySelector('#settings-kb-scope');s.value='global';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    base.wait_for('merge update target global visible', lambda: ui.js(
        "return document.querySelector('#settings-kb-summary').textContent.includes('global')&&document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
    graph_select_item('Graph grand')
    merge_update_target_id = ui.check('merge update target is the Core-created global Graph grand', """(() => {
      const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global');
      return !!get && get.result.item.id!==""" + json.dumps(graph_grand_id) + """
        && get.result.item.title==='Graph grand' && get.result.item.id;
    })()""")
    ui.js("""(() => {
      const set=(id,value)=>{const e=document.querySelector(id);e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));};
      set('#settings-kb-evidence-kind','url');
      set('#settings-kb-evidence-locator','https://example.test/global-independent-evidence');
      set('#settings-kb-evidence-excerpt','Global independent evidence must survive conservative update');return true;
    })()""")
    ui.click('#settings-kb-evidence-add')
    base.wait_for('global independent evidence added before update', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.evidence.add'&&x.result&&x.params.scope==='global'&&x.params.locator==='https://example.test/global-independent-evidence');"))
    merge_update_base_revision = base.wait_for('global detail refresh reflects the evidence write revision', lambda: ui.js("""return (() => {
      const added=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.evidence.add'&&x.result&&x.params.scope==='global'&&x.params.locator==='https://example.test/global-independent-evidence');
      const detail=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global'&&x.params.id===added?.params.item_id);
      return added?.params.item_id===""" + json.dumps(merge_update_target_id) + """
            && !!detail && detail.result.item.revision===added.result.revision && detail.result.item.revision;
    })()"""))
    ui.js("const s=document.querySelector('#settings-kb-scope');s.value='workspace';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    base.wait_for('merge update source workspace visible', lambda: ui.js(
        "return document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
    graph_select_item('Graph grand')
    ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Graph body for Graph grand updated by conservative merge';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.click('#settings-kb-item-update')
    base.wait_for('merge update source body changed', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.id===" + json.dumps(graph_grand_id) + "&&x.result.item.body==='Graph body for Graph grand updated by conservative merge');"))
    ui.js("""(() => {
      const set=(id,value)=>{const e=document.querySelector(id);e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));};
      set('#settings-kb-evidence-kind','url');
      set('#settings-kb-evidence-locator','https://example.test/source-update-evidence');
      set('#settings-kb-evidence-excerpt','Source evidence added after the original create-only merge');return true;
    })()""")
    ui.click('#settings-kb-evidence-add')
    base.wait_for('merge update source evidence added', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.evidence.add'&&x.result&&x.params.scope==='workspace'&&x.params.item_id===" + json.dumps(graph_grand_id) + "&&x.params.locator==='https://example.test/source-update-evidence');"))
    base.wait_for('merge update capability discovered', lambda: ui.js(
        "const s=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.observe.summary'&&x.result);return !!s&&s.result.merge_update_modes?.includes('conservative_v1')&&!document.querySelector('#settings-kb-merge-update').hidden;"))
    ui.click('#settings-kb-merge-update-enable')
    ui.check('merge update explicit opt-in is visible and checked', """(() => {
      const box=document.querySelector('#settings-kb-merge-update-enable');
      return box.checked===true && document.querySelector('#settings-kb-merge-update').hidden===false
        && document.querySelector('#settings-kb-merge-update-note').textContent.includes('源删除不传播');
    })()""")
    call = click_merge('preview', 'conservative merge update preview completed')
    merge_update_source_digest = ui.check('merge update preview sends update empty object with read grant and reports update actions', """(() => {
      const call=""" + call + """;
      return !!call && Object.keys(call.params).sort().join(',')==='source_scope,update'
        && call.params.source_scope==='workspace' && call.result.target_scope==='global'
        && JSON.stringify(call.params.update)==='{}' && call.result.source_digest!==""" + json.dumps(initial_merge_source_digest) + """
        && call.result.actions.update>0 && call.result.actions.conflict===0
        && !Object.hasOwn(call.params,'item_mappings') && call.result.source_digest;
    })()""")
    call = click_merge('plan', 'conservative merge update plan completed')
    merge_update_job, merge_update_digest = ui.check('merge update plan binds historical target and exact base revision without local mappings', """(() => {
      const call=""" + call + """;
      const unit=call?.result.units.find(u=>u.kind==='item'&&u.source_ref===""" + json.dumps(graph_grand_id) + """);
      return !!call && Object.keys(call.params).sort().join(',')==='expected_source_digest,source_scope,target_scope,update'
        && call.params.expected_source_digest===""" + json.dumps(merge_update_source_digest) + """
        && call.params.source_scope==='workspace' && call.params.target_scope==='global'
            && JSON.stringify(call.params.update)==='{}' && !Object.hasOwn(call.params,'item_mappings')
        && call.result.actions.update>0 && call.result.actions.conflict===0
        && !!unit && unit.kind==='item' && unit.action==='update'
        && unit.target_id===""" + json.dumps(merge_update_target_id) + """
        && unit.base_target_revision===""" + json.dumps(merge_update_base_revision) + """
        && document.querySelector('#settings-kb-merge-plan-meta').textContent.includes('update')
        && document.querySelector('#settings-kb-merge-units').textContent.includes('base_target_revision')
            && call.result.job.id && call.result.plan_digest && call.result.job.plan_digest===call.result.plan_digest
            && [call.result.job.id,call.result.plan_digest];
    })()""")
    ui.navigate_panel('#settings-kb-merge-plan-meta')
    ui.js("document.querySelector('#settings-kb-merge-plan-meta').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'desktop-dialog-kb-merge-update-plan', 1440, 1000, verify=False)
    row_index = ui.js("""
        const units=document.querySelector('#settings-kb-merge-units');
        return 1+[...units.children].findIndex(row=>row.querySelector('strong')?.innerText.startsWith('item · ')
          && row.querySelector('p')?.innerText.includes(' · source_ref '+arguments[0]+' → '));
    """, graph_grand_id)
    assert row_index, 'Graph grand source must be present among the planned units'
    snapshot_kb_438(
        ui, output, 'narrow-dialog-kb-merge-update-plan',
        '438px populated merge update plan exposes CAS and actions without overflow',
        f'#settings-kb-merge-units > .settings-kb-merge-unit:nth-child({row_index})', '#settings-kb-merge-details',
        """(() => {
          const [heading, ids, cas]=target.children, units=target.parentElement;
          const source=""" + json.dumps(graph_grand_id) + """, dest=""" + json.dumps(merge_update_target_id) + """;
          const revision=""" + json.dumps(merge_update_base_revision) + """;
          // An inline strong has zero clientWidth in Firefox; measure its visible box inside the card.
          const card=target.getBoundingClientRect(), title=heading?.getBoundingClientRect();
          return [heading,ids,cas].every(e=>e?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}))
            && title.left>=card.left-1 && title.right<=card.right+1
            && [ids,cas,target,units].every(e=>e.scrollWidth<=e.clientWidth+1)
            && heading.innerText.startsWith('item · update（保守更新既有目标） · ')
            && ids.innerText.endsWith(' · source_ref '+source+' → 历史映射 target_id '+dest)
            && cas.innerText.startsWith('base_target_revision '+revision+'（')
            && document.querySelector('#settings-kb-merge-plan-meta').textContent.includes('update');
        })()""")
    call = click_merge('apply', 'conservative merge update apply completed')
    ui.check('merge update apply uses only Core job id and plan digest', """(() => {
      const call=""" + call + """;
      return !!call && Object.keys(call.params).sort().join(',')==='confirm,job_id,plan_digest'
        && call.params.job_id===""" + json.dumps(merge_update_job) + """
        && call.params.plan_digest===""" + json.dumps(merge_update_digest) + """
        && call.result.job.id===call.params.job_id && call.params.confirm===true && call.result.job.status==='completed'
        && call.result.job.plan_digest===call.params.plan_digest
        && !Object.hasOwn(call.params,'item_mappings') && !Object.hasOwn(call.params,'update');
    })()""")
    ui.js("const s=document.querySelector('#settings-kb-scope');s.value='global';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    base.wait_for('updated global Graph grand visible', lambda: ui.js(
        "return document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
    graph_select_item('Graph grand')
    base.wait_for('updated global Graph grand detail loaded', lambda: ui.js(
        "const g=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global');return !!g&&g.result.item.body==='Graph body for Graph grand updated by conservative merge';"))
    ui.check('conservative update preserves target identity and independent evidence with one revision increment', """(() => {
      const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global');
      const evidence=get?.result.item.evidence||[];
      return !!get && get.result.item.id===""" + json.dumps(merge_update_target_id) + """
        && get.result.item.revision===""" + json.dumps(merge_update_base_revision) + """+1
        && get.result.item.body==='Graph body for Graph grand updated by conservative merge'
        && evidence.length===2
        && evidence.some(e=>e.locator==='https://example.test/global-independent-evidence')
        && evidence.some(e=>e.locator==='https://example.test/source-update-evidence');
    })()""")
    ui.check('merge update leaves no browser-authored item mapping anywhere', """(() => {
      return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'||x.method==='kb.merge.plan'||x.method==='kb.merge.apply')
        .every(x=>!Object.hasOwn(x.params??{},'item_mappings'));
    })()""")
