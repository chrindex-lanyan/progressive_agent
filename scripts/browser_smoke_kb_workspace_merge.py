"""Default workspace KB merge job lifecycle for the isolated browser smoke."""

import json
import time
from pathlib import Path
from typing import Any

import browser_smoke as base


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
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-merge-details')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-details').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'narrow-dialog-kb-merge-plan', 438, 900, verify=False)
    ui.check('narrow merge plan has no horizontal overflow', """(() => {
          const details=document.querySelector('#settings-kb-merge-details');
          return details.scrollWidth<=details.clientWidth+1
            && document.documentElement.scrollWidth<=window.innerWidth+1
            && document.querySelector('#settings-kb-merge-units').textContent.includes('source_ref')
            && document.querySelector('#settings-kb-merge-mappings').textContent.includes('source_key');
        })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    time.sleep(0.2)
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
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-merge-job-meta')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'narrow-dialog-kb-merge-completed', 438, 900, verify=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    time.sleep(0.2)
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
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-merge-job-meta')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'narrow-dialog-kb-merge-cancelled', 438, 900, verify=False)
    ui.check('narrow merge job status and source unchanged text is reachable', """(() => {
          const meta=document.querySelector('#settings-kb-merge-job-meta');
          const rect=meta.getBoundingClientRect();
          return meta.textContent.includes('status cancelled') && rect.top<window.innerHeight
            && rect.bottom>0 && rect.left>=-1 && rect.right<=window.innerWidth+1;
        })()""")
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
    ui.driver.set_window_rect(width=438, height=900)
    ui.navigate_panel('#settings-kb-merge-jobs')
    ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-jobs').scrollIntoView({block:'start'});return true;")
    time.sleep(0.2)
    ui.snapshot(output, 'narrow-dialog-kb-merge-list-get', 438, 900, verify=False)
    ui.check('narrow merge list/get evidence has no horizontal overflow', """(() => {
          const jobs=document.querySelector('#settings-kb-merge-jobs');
          return jobs.scrollWidth<=jobs.clientWidth+1
            && document.documentElement.scrollWidth<=window.innerWidth+1
            && jobs.textContent.includes(""" + json.dumps(second_cancel_job) + """);
        })()""")
    return initial_merge_source_digest, second_cancel_job
