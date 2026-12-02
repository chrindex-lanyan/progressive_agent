"""Default workspace KB-local archive, read-only access, and restore journey."""

import json
import time
from pathlib import Path
from typing import Any

import browser_smoke as base
from browser_smoke_kb_layout import snapshot_kb_438


def exercise_kb_archive(ui: Any, output: Path, caps_now: list[str], second_cancel_job: str,
                        report: dict[str, Any]) -> None:
    if 'kb.scope.archive' not in caps_now:
        ui.js("document.querySelector('#settings-kb-archive')?.click();return true;")
        time.sleep(0.15)
        ui.check('kb archive hidden without capability and sends zero RPC', """(() => {
          return document.querySelector('#settings-kb-archive-actions').hidden===true
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.scope.archive'||x.method==='kb.scope.restore').length===0;
        })()""")
        report['kb_archive'] = 'capability not advertised; archive controls hidden and zero RPC checked'
        return

    rpc_length = 'return window.smokeObservations.rpc.length;'
    archive_start = ui.js(rpc_length)
    ui.js("window.__smokeKbArchiveConfirm=window.confirm;window.__smokeKbArchiveText='';"
          "window.confirm=(text)=>{window.__smokeKbArchiveText=String(text||'');return true;};return true;")
    try:
        ui.click('#settings-kb-archive')
        base.wait_for('kb archive RPC acknowledged', lambda: ui.js(
            f"return window.smokeObservations.rpc.slice({archive_start}).some(x=>x.method==='kb.scope.archive'&&x.result);"))
        base.wait_for('kb archive summary and readonly banner applied after reread', lambda: ui.js(
            "return document.querySelector('#settings-kb-archive-banner').hidden===false"
            "&&document.querySelector('#settings-kb-summary').textContent.includes('已归档')"
            "&&document.querySelector('#settings-kb-item-create').disabled===true"
            "&&document.querySelector('#settings-kb-category-create').disabled===true"
            "&&document.querySelector('#settings-kb-tag-create').disabled===true"
            "&&document.querySelector('#settings-kb-search').disabled===false"
            "&&document.querySelector('#settings-kb-item-filter-apply').disabled===false"
            "&&document.querySelector('#settings-kb-audit-read').disabled===false"
            "&&document.querySelector('#settings-kb-export-options').disabled===false;"))
        ui.check('kb archive sends exact workspace confirm operation_id and disables only writes', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(archive_start) + """).filter(x=>x.method==='kb.scope.archive');
          const call=calls[0], r=call?.result||{};
          return calls.length===1 && !!call.result && Object.keys(call.params).sort().join(',')==='confirm,operation_id,scope'
            && call.params.scope==='workspace' && call.params.confirm===true
            && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(call.params.operation_id)
            && r.scope==='workspace' && r.archived===true && r.changed===true
            && window.__smokeKbArchiveText.includes('归档')
            && document.querySelector('#settings-kb-archive').hidden===true
            && document.querySelector('#settings-kb-restore').hidden===false
            && document.querySelector('#settings-kb-archive-banner').textContent.includes('只读')
            && document.querySelector('#settings-kb-item-create').disabled===true
            && document.querySelector('#settings-kb-review-approve').disabled===true
            && (document.querySelector('#settings-kb-merge-details').hidden
              || (document.querySelector('#settings-kb-merge-preview').disabled===false
                && document.querySelector('#settings-kb-merge-refresh').disabled===false
                && document.querySelector('#settings-kb-merge-plan').disabled===true
                && document.querySelector('#settings-kb-merge-apply').disabled===true
                && document.querySelector('#settings-kb-merge-cancel').disabled===true
                && document.querySelector('#settings-kb-merge-update-enable').disabled===true))
            && document.querySelector('#settings-kb-search').disabled===false;
        })()""")
        if not ui.js("return document.querySelector('#settings-kb-merge-details').hidden;"):
            ui.driver.set_window_rect(width=1440, height=1000)
            job_id = json.dumps(second_cancel_job)
            preview_start = ui.js(rpc_length)
            ui.click('#settings-kb-merge-preview')
            base.wait_for('archived merge preview read acknowledged', lambda: ui.js(
                f"return window.smokeObservations.rpc.slice({preview_start}).some(x=>x.method==='kb.merge.preview'"
                "&&x.params.source_scope==='workspace'&&x.result?.source_digest?.length===64)"
                "&&document.querySelector('#settings-kb-merge-preview').disabled===false;"))
            list_start = ui.js(rpc_length)
            ui.click('#settings-kb-merge-refresh')
            base.wait_for('archived merge list read acknowledged', lambda: ui.js(
                f"return window.smokeObservations.rpc.slice({list_start}).some(x=>x.method==='kb.merge.list'"
                f"&&x.params.source_scope==='workspace'&&x.result?.jobs?.some(j=>j.id==={job_id}))"
                "&&document.querySelector('#settings-kb-merge-refresh').disabled===false;"))
            matching_get = ("x=>x.method==='kb.merge.get'&&x.params.source_scope==='workspace'"
                            f"&&x.params.job_id==={job_id}&&x.result?.job?.id==={job_id}"
                            "&&x.result.job.status==='cancelled'")
            open_start = ui.js(rpc_length)
            ui.js("const card=[...document.querySelectorAll('#settings-kb-merge-jobs li')]"
                  f".find(li=>li.textContent.includes({job_id}));card.querySelector('button').click();")
            base.wait_for('archived merge get/open read acknowledged', lambda: ui.js(
                f"return window.smokeObservations.rpc.slice({open_start}).some({matching_get})"
                "&&document.querySelector('#settings-kb-merge-refresh-job').disabled===false;"))
            reload_start = ui.js(rpc_length)
            ui.click('#settings-kb-merge-refresh-job')
            base.wait_for('archived merge refresh-job read acknowledged', lambda: ui.js(
                f"return window.smokeObservations.rpc.slice({reload_start}).some({matching_get})"
                "&&document.querySelector('#settings-kb-merge-refresh-job').disabled===false;"))
            ui.check('archived merge preview/list/get/open are readable while plan/apply/cancel stay blocked', """(() => {
                return document.querySelector('#settings-kb-merge-preview').disabled===false
                && document.querySelector('#settings-kb-merge-refresh').disabled===false
                && document.querySelector('#settings-kb-merge-refresh-job').disabled===false
                && document.querySelector('#settings-kb-merge-plan').disabled===true
                && document.querySelector('#settings-kb-merge-apply').disabled===true
                && document.querySelector('#settings-kb-merge-cancel').disabled===true
                && document.querySelector('#settings-kb-merge-update-enable').disabled===true;
            })()""")
            ui.check('archived merge reads add no plan/apply/cancel RPC',
                     f"!window.smokeObservations.rpc.slice({archive_start}).some("
                     "x=>['kb.merge.plan','kb.merge.apply','kb.merge.cancel'].includes(x.method))")
            report['kb_archive_merge_reads'] = 'preview/list/get/open/job-refresh available while archived; plan/apply/cancel/update disabled; zero new plan/apply/cancel RPC'
        ui.navigate_panel('#settings-kb-archive-banner')
        ui.js("document.querySelector('#settings-kb-archive-banner').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-archive', 1440, 1000, verify=False)
        narrow = snapshot_kb_438(
            ui, output, 'narrow-dialog-kb-archive', 'narrow 438 archive banner/actions do not overflow',
            '#settings-kb-archive-banner', '#settings-panel-kb', """(() => {
              const actions=document.querySelector('#settings-kb-archive-actions');
              const restore=actions.querySelector('#settings-kb-restore'), r=restore.getBoundingClientRect();
              return target.textContent.includes('只读') && target.scrollWidth<=target.clientWidth+1
                && actions.scrollWidth<=actions.clientWidth+1 && !restore.disabled
                && restore.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})
                && r.width>0 && r.height>0 && r.left>=Math.max(0,paneRect.left)-1
                && r.right<=Math.min(innerWidth,paneRect.left+pane.clientWidth)+1
                && r.top>=Math.max(0,paneRect.top)-1 && r.bottom<=Math.min(innerHeight,paneRect.top+pane.clientHeight)+1
                && restore.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
            })()""")
        restore_start = ui.js(rpc_length)
        ui.click('#settings-kb-restore')
        base.wait_for('kb restore RPC acknowledged', lambda: ui.js(
            f"return window.smokeObservations.rpc.slice({restore_start}).some(x=>x.method==='kb.scope.restore'&&x.result);"))
        base.wait_for('kb restore reread re-enables writes and hides banner', lambda: ui.js(
            "return document.querySelector('#settings-kb-archive-banner').hidden===true"
            "&&document.querySelector('#settings-kb-item-create').disabled===false"
            "&&document.querySelector('#settings-kb-category-create').disabled===false"
            "&&document.querySelector('#settings-kb-archive').hidden===false"
            "&&document.querySelector('#settings-kb-restore').hidden===true;"))
        ui.check('kb restore sends exact workspace confirm operation_id and re-enables writes', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(restore_start) + """).filter(x=>x.method==='kb.scope.restore');
          const call=calls[0], r=call?.result||{};
          return calls.length===1 && !!call.result && Object.keys(call.params).sort().join(',')==='confirm,operation_id,scope'
            && call.params.scope==='workspace' && call.params.confirm===true
            && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(call.params.operation_id)
            && r.scope==='workspace' && r.archived===false && r.changed===true
            && window.__smokeKbArchiveText.includes('恢复')
            && document.querySelector('#settings-kb-item-create').disabled===false
            && document.querySelector('#settings-kb-category-create').disabled===false
            && document.querySelector('#settings-kb-archive-banner').hidden===true;
        })()""")
        if 'kb.audit.list' in caps_now:
            ui.js("""(() => {
              const set=(selector,value)=>{const e=document.querySelector(selector);if(!e)return;e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};
              document.querySelector('#settings-kb-audit-details').open=true;
              set('#settings-kb-audit-item-id', '');
              set('#settings-kb-audit-page-size', '20');
              return true;
            })()""")
            for action in ('archive', 'restore'):
                ui.js("const e=document.querySelector('#settings-kb-audit-action');"
                      f"e.value='scope.{action}';"
                      "e.dispatchEvent(new Event('input',{bubbles:true}));"
                      "e.dispatchEvent(new Event('change',{bubbles:true}));")
                audit_start = ui.js(rpc_length)
                ui.click('#settings-kb-audit-read')
                audit_row = (
                    f"window.smokeObservations.rpc.slice({audit_start}).some(x=>x.method==='kb.audit.list'"
                    f"&&x.params.action==='scope.{action}'&&x.result?.audits?.some("
                    f"row=>row.action==='scope.{action}'&&row.item_id===null))"
                    "&&[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')]"
                    f".some(li=>li.dataset.auditAction==='scope.{action}'&&!li.hasAttribute('data-audit-item-id'))")
                base.wait_for(f'kb {action} audit row rendered', lambda: ui.js('return ' + audit_row))
                ui.check(f'kb {action} audit action is exact and item_id is null', audit_row +
                         "&&!/result_json|digest|SECRET|scope_id/.test(document.querySelector('#settings-kb-audits').textContent)")
            ui.navigate_panel('#settings-kb-audit-details')
            ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-kb-archive-audit', 1440, 1000, verify=False)
            report['kb_archive'] = {
                'capability': 'kb.scope.archive', 'archive_audit': 'scope.archive',
                'restore_audit': 'scope.restore', 'item_id_null': True,
                'write_disabled_archive': True, 'writes_enabled_restore': True,
                'narrow_438': narrow[0] == 438, 'real_provider_calls': 0,
            }
        else:
            report['kb_archive'] = 'archive/restore UI verified; kb.audit.list not advertised so audit row check skipped'
    finally:
        ui.js("if(window.__smokeKbArchiveConfirm){window.confirm=window.__smokeKbArchiveConfirm;}window.__smokeKbArchiveConfirm=null;window.__smokeKbArchiveText='';return true;")
