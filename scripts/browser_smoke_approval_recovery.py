"""Default Firefox journey: manually approve a fixture command, review its unknown outcome, then resume."""

import json
import re
import time

import browser_smoke as base


def _sample_countdown(ui, deep, session_id):
    # Only the deep report checks the countdown. Do not delay an ordinary approval.
    if not deep:
        return None, None
    read = """
      const selected=document.querySelectorAll('#session-list .session-item.is-selected');
      const rows=document.querySelectorAll('#pending-approval-dock:not([hidden]) #pending-approval-list > .approval-item');
      if(selected.length!==1 || selected[0].dataset.sessionId!==arguments[0] || rows.length!==1)return null;
      const clocks=rows[0].querySelectorAll('details[data-approval-key^="pending:"] .approval-remaining');
      if(clocks.length!==1)return null;
      const clock=clocks[0], key=clock.closest('details[data-approval-key^="pending:"]').dataset.approvalKey;
      const deadline=clock.dataset.deadlineUtc;
      return key !== 'pending:' && deadline ? {key,deadline,text:clock.textContent} : null;
    """
    before = ui.js(read, session_id)
    time.sleep(2.2)
    return before, ui.js(read, session_id)


def check_approval_countdown(ui, before, after):
    # These are historical samples. Polling the page now cannot change either one.
    label = 'approval countdown advances while pending'
    ui.report['stage'] = label
    base.require(before and after and before['key'] == after['key'] and before['deadline'] == after['deadline'],
                 'approval countdown samples do not identify the same pending approval and deadline')
    first, last = (re.fullmatch(r'剩余 ([1-9]|[1-5][0-9]) 秒', sample['text']) for sample in (before, after))
    base.require(first and last and int(last[1]) < int(first[1]), label)
    ui.report['checks'].append(label)
    return {'before': before['text'], 'after': after['text']}


def _inspect_approval_history(ui, session_id, decision_mark, reason):
    # Check public history facts during the existing visit, before inspecting sensitive detail.
    approved_id = ui.check('human command approval has a matching settled Core receipt', """(() => {
      const sid=""" + json.dumps(session_id) + """;
      const calls=window.smokeObservations.rpc.slice(""" + str(decision_mark) + """).filter(c=>c.method==='approval.decide');
      const get=calls[0], a=get?.result?.approval;
      return calls.length===1 && get.http===200 && get.params?.approved===true && get.params.session_id===sid
        && a?.id && a.id===get.params.approval_id && a.session_id===sid && a.source==='human' && a.status==='approved'
        && a.request?.risk==='manual' && a.request.tool==='command.execute' ? a.id : false;
    })()""")
    history_review = '#approvals-list details[data-approval-key=' + json.dumps('history:' + approved_id) + ']'
    history_record = 'const d=document.querySelector(' + json.dumps(history_review) + ');'
    history_mark = ui.js('return window.smokeObservations.rpc.length;')
    history_reads = 'const calls=window.smokeObservations.rpc.slice(' + str(history_mark) + ');'
    ui.check('matching approval history starts collapsed with a public summary', '(() => {' + history_record + """
      const summary=d?.querySelector(':scope > summary');
      const selected=document.querySelector('#session-list .session-item.is-selected');
      return selected?.dataset.sessionId===""" + json.dumps(session_id) + """ && d?.open===false
        && summary?.getClientRects().length>0 && getComputedStyle(summary).visibility==='visible'
        && summary.textContent==='运行命令 · 人工审批 · 已允许'
        && !document.querySelector('#approvals-list').textContent.includes(""" + json.dumps(reason) + """);
    })()""")
    ui.click(history_review + ' > summary')
    ui.check('native approval history disclosure shows public facts without inspecting', '(() => {' + history_record + history_reads + """
      const facts=[...(d?.querySelectorAll(':scope > .approval-facts')??[])];
      return d?.open===true && facts.some(row=>row.getClientRects().length>0 && getComputedStyle(row).visibility==='visible'
          && row.textContent==='风险：仅人工 · 来源：人工审批 · 状态：已允许 · 工具：command.execute')
        && d.querySelector('.approval-operation')?.childElementCount===0
        && !d.querySelector('pre,textarea,[data-decision]') && !document.querySelector('#approvals-list .approval-json')
        && !calls.some(c=>c.method==='approval.inspect'||c.method==='approval.decide');
    })()""")
    ui.click(history_review + ' > button')
    ui.check('explicit history inspection only reads the matching decision note', '(() => {' + history_record + history_reads + """
      const ids=""" + json.dumps({'session_id': session_id, 'approval_id': approved_id}) + """;
      const reads=calls.filter(c=>c.method==='approval.inspect');
      const get=reads[0], result=get?.result, reason=""" + json.dumps(reason) + """;
      const note=[...(d?.querySelectorAll('.approval-operation > .approval-facts')??[])].find(row=>row.textContent==='审批备注：'+reason);
      return d?.open===true && reads.length===1 && get.http===200 && result?.can_allow===false
        && Object.entries(ids).every(([key,value])=>get.params?.[key]===value&&result[key]===value)
        && result.display?.decision_note===reason && note?.getClientRects().length>0 && getComputedStyle(note).visibility==='visible'
        && !d.querySelector('pre:not(.approval-command),textarea,[data-decision]') && !document.querySelector('#approvals-list .approval-json')
        && !calls.some(c=>c.method==='approval.decide');
    })()""")
    ui.report['approval_history'] = {'session_id': session_id, 'approval_id': approved_id, 'explicit_inspections': 1}


def _acknowledge_and_resume(ui, api, scope, fixture, count, unknown):
    no_review_rpc = "!window.smokeObservations.rpc.some(x=>x.method?.startsWith('tool.verification.'))"
    review_writes = "window.smokeObservations.rpc.filter(x=>x.method==='tool.verification.acknowledge'||x.method==='tool.verification.submit')"
    acknowledge = '#tool-outcome-acknowledge-btn'
    ui.check('unknown outcome blocks send and resume pending explicit action',
             "!document.querySelector('#tool-outcome-notice').hidden"
             "&&document.querySelector('#send-btn').disabled&&document.querySelector('#resume-btn').disabled"
             "&&!document.querySelector('#verification-section,.verification-submit')&&" + no_review_rpc)
    count(4, 'unknown does not auto resume')
    pending = api.rpc('tool.verification.list', scope)
    call, = pending['unresolved']
    base.require(pending['unresolved_total'] == 1 and pending['verifications_total'] == 0
                 and call['tool'] == 'command.execute' and call['status'] == 'unknown'
                 and 'unknown-started' in call['arguments_preview'], 'unexpected unresolved fixture call')
    ui.close_inspector()
    ui.schedule_click(acknowledge)
    dismissed = ui.take_alert(accept=False)
    base.require('command.execute #' + call['primary_seq'] in dismissed and '不认定成功' in dismissed,
                 'acknowledgement prompt did not identify the unknown result')
    ui.check('dismissal records nothing', review_writes + ".length===0&&document.querySelector('#send-btn').disabled")
    ui.schedule_click(acknowledge)
    ui.take_alert(accept=True)
    ui.check('review cleared but remains stopped', "document.querySelector('#control-chips').textContent.includes('未知结果待处理：否')&&document.querySelector('#control-chips').textContent.includes('用户停止：是')&&!document.querySelector('#resume-btn').disabled")
    reviewed = api.rpc('tool.verification.list', scope)
    record, = reviewed['verifications']
    base.require(reviewed['unresolved_total'] == 0 and record['call_id'] == call['call_id']
                 and record['primary_event_id'] == call['primary_event_id']
                 and record['resolution'] == 'acknowledged_unknown', 'Core did not preserve the unknown result')
    count(4, 'acknowledgement alone no model request')
    time.sleep(0.4)
    count(4, 'still idle before explicit resume')
    ui.close_inspector()
    ui.click('#composer-resume-btn')
    base.wait_for('fifth request after explicit resume', lambda: fixture.count == 5)
    ui.check('final answer after explicit resume', "document.querySelector('#transcript-list').textContent.includes(" + json.dumps(base.FINAL_TWO) + ")&&document.querySelector('#run-active').textContent==='—'")
    ui.check('original tool result remains unknown after verification', unknown)
    ui.check('resume does not submit another effect review', review_writes + ".length===1")
    ui.check('acknowledgement origin and unknown conclusion visible', "document.querySelector('[data-input-origin=operator_verification] .message-text')?.textContent.includes('Resolution: acknowledged_unknown')")
    base.require(fixture.final_body_verified, 'fifth request missing original unknown result or injected verification with timing')


def exercise_approval_recovery(ui, api, scope, workspace, fixture, count, *, deep):
    ui.type('#composer-input', base.SESSION_TWO_INPUT)
    ui.click('#send-btn')
    ui.check('chat names the blocking approval before opening tools', "!document.querySelector('#handle-approval').hidden&&document.querySelector('#chat-meta').textContent.includes('等待审批')")
    ui.click('#handle-approval')
    ui.check('approval focuses the pending dock without opening inspector', "document.querySelector('#inspector').hidden&&document.activeElement.id==='pending-approval-dock'")
    ui.panel('#approvals-panel')
    ui.check('inspector tabs keep one active pane, including a repeated click', """(() => {
      const nav=document.querySelector('#inspector-nav');
      const approvals=document.querySelector('#approvals-panel');
      const model=document.querySelector('#model-panel');
      const approvalTab=nav?.querySelector('#inspector-extra-tabs [aria-controls=approvals-panel]');
      if(!approvalTab?.getClientRects().length||!approvals?.open||model?.open)return false;
      const button=nav.querySelector('[data-panel-target="model-panel"]');
      button.click(); button.click();
      const selected=model.open&&!approvals.open&&button.getAttribute('aria-selected')==='true';
      approvalTab.click();
      return selected&&approvals.open&&!model.open;
    })()""")
    ui.check('inspector nav reflects exactly one visible pane', """(() => {
      const visible=[...document.querySelectorAll('#inspector > [data-tab-panel]')].filter(d=>d.getClientRects().length);
      const selected=[...document.querySelectorAll('#inspector-nav [data-panel-target]')]
        .filter(b=>b.getAttribute('aria-selected')==='true');
      return visible.length===1 && selected.length===1
        && visible[0].id===selected[0].dataset.panelTarget;
    })()""")
    ui.inspect_pending_approval()
    ui.check('command approval pending', "(()=>{const b=document.querySelector('button[aria-label=\"允许当前待审批操作\"]');return b&&!b.disabled&&b.closest('.approval-item').textContent.includes('unknown-started');})()")
    marker = workspace / base.UNKNOWN_MARKER
    base.require(not marker.exists(), 'command executed before approval')
    count(4, 'command approval fourth request')
    countdown = _sample_countdown(ui, deep, scope['session_id'])
    reason = 'Allow only this fake fixture command'
    ui.type('.approval-actions textarea', reason)
    ui.inspect_pending_approval()
    decision_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('button[aria-label="允许当前待审批操作"]')
    base.wait_for('unknown marker exists', lambda: marker.is_file() and marker.stat().st_size > 0)
    marker_bytes, marker_mtime = marker.read_bytes(), marker.stat().st_mtime_ns
    ui.check('unknown run needs review and is idle', "document.querySelector('#control-chips').textContent.includes('未知结果待处理：是')&&document.querySelector('#run-active').textContent==='—'&&document.querySelector('#runs-list').textContent.includes('needs_review')")
    unknown = """(() => {
      const results=[...document.querySelectorAll('.tool-card details')]
        .filter(details=>details.querySelector('summary')?.textContent==='结果');
      if(results.length!==1)return false;
      const r=JSON.parse(results[0].querySelector('pre')?.textContent||'null');
      return r?.status==='unknown'&&r.effect==='unknown'&&r.result?.code==='timeout'
        &&r.result.scripts?.length===1&&r.result.scripts[0].reaped===true;
    })()"""
    ui.check('original unknown timeout result is reaped', unknown)
    manual = api.rpc('session.state', scope)['approval_state']['evaluations']
    base.require(any(row['source'] == 'human' for row in manual), 'command did not record the human approval source')
    _inspect_approval_history(ui, scope['session_id'], decision_mark, reason)
    _acknowledge_and_resume(ui, api, scope, fixture, count, unknown)
    base.require(marker.read_bytes() == marker_bytes and marker.stat().st_mtime_ns == marker_mtime, 'unknown command was retried or marker rewritten')
    ui.report['checks'].append('fifth request exact fixture contract and marker unchanged')
    return countdown
