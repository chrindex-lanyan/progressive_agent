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


def _confirm_unknown(ui, api, scope):
    """Prove that the native decision records exactly one still-unknown outcome."""
    def observed(start, end=None):
        return ui.js("return window.smokeObservations.rpc.slice(arguments[0],arguments[1]??undefined)"
                     ".filter(c=>c.method.startsWith('tool.verification.')||"
                     "['session.stop','session.resume','session.submit','session.command'].includes(c.method));", start, end)

    start = ui.js('return window.smokeObservations.rpc.length;')
    method = 'tool.verification.list'
    pending = api.rpc(method, scope)
    session = scope['session_id']
    base.require(pending['session_id'] == session and pending['unresolved_total'] == len(pending['unresolved']) == 1
                 and pending['verifications_total'] == 0 and pending['verifications'] == [],
                 'expected one unreviewed result in this session')
    before = api.rpc('session.state', scope)
    base.require(before['session']['id'] == session and before['active_run_id'] is None
                 and before['effective_controls']['needs_review'] is True, 'expected the idle session to need review')
    call = pending['unresolved'][0]
    base.require(call['tool'] == 'command.execute' and call['status'] == call['effect'] == 'unknown'
                 and 'unknown-started' in call['arguments_preview'], 'unexpected unresolved fixture call')
    warning = (f"共有 1 个待处理结果。将 {call['tool']} #{call['primary_seq']} 仍记为未知（既不认定成功，也不认定未执行）？\n\n"
               '请先核对受影响的文件或外部系统，不要直接重复该操作。记录不会启动模型或重跑命令。')

    def pending_read(row):
        return (row['method'] == method and row.get('http') == 200 and not (row.get('error') or row.get('transportError'))
                and row.get('params') == scope and row.get('result') == pending)

    ui.close_inspector()
    selector = '#tool-outcome-acknowledge-btn'
    cancelled_at = ui.click_with_native_confirmation(selector, accept=False, expected_text=warning)
    ui.check('dismissal records nothing', "document.querySelector('#send-btn').disabled")
    base.require(api.rpc(method, scope) == pending, 'cancelled acknowledgement changed the stored result')
    dismissed = api.rpc('session.state', scope)
    base.require(dismissed['session']['id'] == session
                 and all(dismissed[k] == before[k] for k in ('active_run_id', 'controls', 'effective_controls', 'inputs')),
                 'cancelled acknowledgement changed the stored input or controls')
    cancelled = observed(cancelled_at)
    base.require(not observed(start, cancelled_at) and len(cancelled) == 1 and pending_read(cancelled[0]),
                 'cancelled acknowledgement must only read the same pending result')

    accepted_at = ui.click_with_native_confirmation(selector, accept=True, expected_text=warning)
    base.require(observed(cancelled_at, accepted_at) == cancelled, 'late request before acknowledgement confirmation')
    ui.check('review cleared but remains stopped', "document.querySelector('#control-chips').textContent.includes('未知结果待处理：否')&&document.querySelector('#control-chips').textContent.includes('用户停止：是')&&document.querySelector('#composer-resume-btn').getClientRects().length>0&&!document.querySelector('#resume-btn').disabled&&!document.querySelector('#reset-budget').checked")
    base.wait_for('native acknowledgement response', lambda: any(
        row.get('http') is not None or row.get('transportError') for row in observed(accepted_at)[1:]))
    reviewed = api.rpc(method, scope)
    state = api.rpc('session.state', scope)
    accepted = observed(accepted_at)
    ui.report['stage'] = 'match the native acknowledgement to its stored verification'
    base.require(len(accepted) == 2 and pending_read(accepted[0])
                 and accepted[1]['method'] == 'tool.verification.acknowledge',
                 'acceptance must read pending and send exactly one acknowledgement')
    reply = accepted[1]
    params, result = reply.get('params') or {}, reply.get('result') or {}
    record = result.get('verification') or {}
    keys = {key: call[key] for key in ('call_id', 'primary_event_id')}
    operation = params.get('operation_id')
    # Preserve both supported shapes without filling missing modern fields from the legacy envelope.
    modern = any(k in result for k in ('session_id', 'operation_id', 'controls'))
    if modern:
        fresh = (result.get('session_id') == session and result.get('operation_id') == operation
                 and result.get('already_recorded') is False)
        receipt_controls = result.get('controls') or {}
    else:
        receipt_state = result.get('state') or {}
        fresh = (receipt_state.get('session', {}).get('id') == session and result.get('requires_resume') is True
                 and 'already_recorded' not in result)
        receipt_controls = receipt_state.get('controls') or {}
    base.require(reply.get('http') == 200 and not (reply.get('error') or reply.get('transportError'))
                 and isinstance(operation, str) and operation and params == {**scope, **keys, 'operation_id': operation}
                 and fresh and record.get('session_id') == session
                 and all(record.get(k) == v for k, v in keys.items()) and record.get('operation_id') == operation
                 and record.get('resolution') == 'acknowledged_unknown' and record.get('input_id') and record.get('event_id'),
                 'acknowledgement receipt does not match the pending result and operation')
    identity = {k: record[k] for k in (*keys, 'operation_id', 'resolution', 'input_id', 'event_id')}
    stored = reviewed['verifications']
    base.require(reviewed['session_id'] == session and reviewed['unresolved_total'] == 0 and reviewed['unresolved'] == []
                 and reviewed['verifications_total'] == len(stored) == 1
                 and all(stored[0].get(k) == v for k, v in identity.items()),
                 'stored verification does not match the native acknowledgement receipt')
    inputs = [item for item in state['inputs'] if item.get('origin') == 'operator_verification']
    base.require(state['session']['id'] == session and state['active_run_id'] is None
                 and all(row.get('user_stopped') is True and row.get('needs_review') is False
                         for row in (receipt_controls, state['controls'], state['effective_controls']))
                 and type(receipt_controls.get('budget_exhausted')) is bool
                 and receipt_controls['budget_exhausted'] is state['controls']['budget_exhausted']
                 and len(inputs) == 1 and inputs[0]['id'] == record['input_id'] and inputs[0]['session_id'] == session
                 and inputs[0]['operation_id'] == operation and inputs[0]['consumed_by'] is None,
                 'acknowledgement must only queue the matching verification and leave the session stopped')
    ui.report['unknown_acknowledgement'] = {
        'session_id': session, **identity, 'http': reply['http'], 'rpc_id': reply['id'],
        'cancelled_writes': 0, 'accepted_writes': 1, 'cancelled_state_unchanged': True,
        'receipt_shape': 'modern' if modern else 'legacy', 'active_run_id': state['active_run_id'], 'user_stopped': True,
    }


def _acknowledge_and_resume(ui, api, scope, fixture, count, unknown):
    no_review_rpc = "!window.smokeObservations.rpc.some(x=>x.method?.startsWith('tool.verification.'))"
    review_writes = "window.smokeObservations.rpc.filter(x=>x.method==='tool.verification.acknowledge'||x.method==='tool.verification.submit')"
    ui.check('unknown outcome blocks send and resume pending explicit action',
             "!document.querySelector('#tool-outcome-notice').hidden"
             "&&document.querySelector('#send-btn').disabled&&document.querySelector('#resume-btn').disabled"
             "&&!document.querySelector('#verification-section,.verification-submit')&&" + no_review_rpc)
    count(4, 'unknown does not auto resume')
    _confirm_unknown(ui, api, scope)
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
      const results=[...document.querySelectorAll('.tool-card .tool-card-content pre[data-tool-part="result"]')];
      if(results.length!==1)return false;
      const r=JSON.parse(results[0]?.textContent||'null');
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


_APPROVAL_ENTRY_TITLE = 'Browser unknown fixture'
_APPROVAL_ENTRY_WRITES = ('session.create', 'session.submit', 'session.command', 'session.stop', 'session.resume',
                          'session.archive', 'session.delete', 'session.restore', 'approval.decide')


def _approval_entry_writes(ui, start, end=None):
    return ui.js('return window.smokeObservations.rpc.slice(arguments[0],arguments[1]??undefined)'
                 '.filter(c=>arguments[2].includes(c.method));', start, end, list(_APPROVAL_ENTRY_WRITES))


def _require_approval_entry_creation(writes, session_id, state, page):
    base.require(len(writes) == 1, 'the approval session click must issue exactly one creation request')
    call = writes[0]
    params, result = call.get('params') or {}, call.get('result') or {}
    operation = params.get('operation_id')
    base.require(call['method'] == 'session.create' and call.get('id') is not None and call.get('http') == 200
                 and not (call.get('error') or call.get('transportError'))
                 and params.get('title') == result.get('title') == _APPROVAL_ENTRY_TITLE
                 and result.get('id') == session_id and isinstance(operation, str) and bool(operation),
                 'the native create receipt must identify the second session and its operation')
    base.require(state.get('session') == result and result.get('status') == 'idle'
                 and (state.get('metadata') or {}).get('lifecycle') == 'active'
                 and (state.get('controls') or {}).get('user_stopped') is False
                 and 'active_run_id' in state and state['active_run_id'] is None
                 and state.get('inputs') == state.get('runs') == [],
                 'the new approval session must be independently idle without inputs or runs')
    events = page.get('events') or []
    base.require(page.get('has_more') is False and page.get('next_seq') == '1' and len(events) == 1,
                 'the second session must have a complete journal with just the creation event')
    event = events[0]
    payload = event.get('payload') or {}
    base.require(event.get('type') == 'session.created' and event.get('seq') == '1'
                 and event.get('session_id') == session_id and event.get('event_id')
                 and payload.get('operation_id') == operation and payload.get('session') == result,
                 'the persisted creation must match the native request, result and selected session')
    return {'session_id': session_id, 'rpc_id': call['id'], 'http': call['http'],
            'operation_id': operation, 'event_id': event['event_id'], 'creation_events': len(events),
            'inputs': len(state['inputs']), 'runs': len(state['runs']), 'active_run_id': state['active_run_id']}


def enter_default_approval_session(ui, api, first_session_id, fixture):
    """Open an independent empty session before the existing approval journey submits."""
    def provider_counts():
        with fixture.lock:
            return fixture.count, fixture.attempts, fixture.probes, fixture.probe_rejected

    observed_from = ui.js('return window.smokeObservations.rpc.length;')
    model_before = provider_counts()
    first_scope = {'session_id': first_session_id}
    before = api.rpc('session.state', first_scope)
    base.require((before.get('session') or {}).get('id') == first_session_id
                 and (before.get('controls') or {}).get('user_stopped') is True
                 and (before.get('effective_controls') or {}).get('user_stopped') is True
                 and 'active_run_id' in before and before['active_run_id'] is None,
                 'creating the approval session requires the stopped first session baseline')
    ui.close_inspector()
    ui.select('#session-lifecycle-filter', 'active')
    ui.type('#session-title', _APPROVAL_ENTRY_TITLE)
    # A successful idempotent replay also returns the original session and creation event.
    listing = api.rpc('session.list.page', {'lifecycle': 'all', 'limit': 2})
    existing = listing.get('sessions')
    base.require(listing.get('has_more') is False and listing.get('next_cursor', '') is None
                 and isinstance(existing, list) and len(existing) == 1
                 and isinstance(existing[0], dict) and existing[0].get('id') == first_session_id,
                 'only the first session may exist before the approval session click')
    start, _ = ui.click_with_rpc_cursor('#create-session-btn')
    base.require(not _approval_entry_writes(ui, observed_from, start),
                 'unexpected session or approval write before the native creation click')
    session_id = ui.check('second session created and selected', """(() => {
      const rows=[...document.querySelectorAll('#session-list .session-item')];
      const active=rows.filter(row=>row.classList.contains('is-selected'));
      const first=""" + json.dumps(first_session_id) + """, id=active[0]?.dataset.sessionId;
      return rows.length===2 && active.length===1 && rows.some(row=>row.dataset.sessionId===first)
        && id && id!==first && location.hash==='#session='+id
        && document.querySelector('#chat-title').textContent===""" + json.dumps(_APPROVAL_ENTRY_TITLE) + """
        && !document.querySelector('#composer-input').disabled && id;
    })()""")
    ui.check('composer advertises typed /compact without a persistent compact button', """(() => {
      const composer=document.querySelector('#composer-input');
      const note=document.querySelector('#composer-note')?.textContent||'';
      return !document.querySelector('#compact-btn') && !document.querySelector('#compact-status')
        && composer?.getAttribute('aria-describedby')?.split(/\\s+/).includes('composer-note')
        && note.includes('/compact') && note.includes('下一次发送前执行');
    })()""")
    base.require(isinstance(session_id, str) and bool(session_id) and session_id != first_session_id,
                 'second session id not distinct')
    scope = {'session_id': session_id}
    state = api.rpc('session.state', scope)
    page = api.rpc('session.events', {**scope, 'after_seq': '0', 'limit': 10, 'window': True})
    after = api.rpc('session.state', first_scope)
    fields = ('session', 'metadata', 'inputs', 'runs', 'controls', 'effective_controls', 'active_run_id')
    base.require(all(key in before and key in after and before[key] == after[key] for key in fields),
                 'creating the approval session changed the stopped first session')
    writes = _approval_entry_writes(ui, start)
    proof = _require_approval_entry_creation(writes, session_id, state, page)
    base.require(provider_counts() == model_before, 'creating the approval session called the model or probe')
    ui.report['default_approval_entry'] = {**proof, 'first_session_id': first_session_id,
                                          'first_stopped_state_unchanged': True, 'sessions_before_click': len(existing),
                                          'writes_before_click': 0, 'writes_through_readback': len(writes), 'provider_counts_unchanged': True}
    ui.report['compact'] = {'path': 'typed /compact', 'status': 'not exercised yet'}
    return scope
