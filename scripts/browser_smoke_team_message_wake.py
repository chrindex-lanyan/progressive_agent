"""Default message-wake browser journey against the isolated Core fixture."""

import json
from uuid import uuid4

import browser_smoke as base
from browser_smoke_team_activity import (
    exercise_direct_user_followup, exercise_fresh_stopped_message, replay_consumed_team_message,
)
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_message_wake(ui, workspace, fixture, output, count, read_fixture_team_member,
                          get_wake_api, *, deep, after_ingress_restart):
    """Read direct member-to-leader wakes and hand the prepared Team to manual invoke."""
    report = ui.report
    with fixture.lock:
        wake_counts = (fixture.count, fixture.attempts, fixture.probes)
    ui.report['stage'] = 'message wake: create isolated idle session'
    ui.select('#session-lifecycle-filter', 'active')
    ui.type('#session-title', 'Browser message wake')
    wake_create_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#create-session-btn')
    wake_session_id = ui.check('message wake uses the newly created idle session', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(wake_create_mark) + """).filter(c=>c.method==='session.create');
          const made=calls[0], sid=document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;
          return calls.length===1 && made.http===200 && made.result?.status==='idle' && sid && made.result.id===sid
            && made.params?.title==='Browser message wake' && document.querySelector('#chat-title')?.textContent==='Browser message wake'
            ? sid : false;
        })()""")
    # The owned ingress may have changed ports during the explicit restart above.
    wake_api = get_wake_api()
    wake_scope = {'session_id': wake_session_id}
    wake_empty = wake_api.rpc('team.get', wake_scope)
    base.require(wake_empty['session_id'] == wake_session_id and wake_empty['team'] is None
                 and wake_empty['members'] == wake_empty['tasks'] == [],
                 'wake sender must be seeded in the new session, before any team or tasks exist')
    ui.report['stage'] = 'message wake: seed dedicated sender in the isolated Core fixture'
    wake_spec = {'name': 'Message wake sender', 'context': 'Smoke direct member-to-leader sender; no autonomous producer.'}
    wake_sender = wake_api.rpc('team.member.create', {**wake_scope, **wake_spec})
    wake_member_id = wake_sender['id']
    wake_team = read_fixture_team_member('message wake sender is active and idle in the read-only Team panel',
                                         wake_session_id, wake_member_id, wake_spec, idle=True)
    wake_leader = wake_team['leader']
    wake_team_id = wake_team['team']['id']
    base.require(wake_leader and wake_leader.get('id') and wake_leader['id'] != wake_member_id
                 and wake_leader.get('role') == 'leader' and wake_leader.get('team_id') == wake_team_id
                 and wake_team['members'] == wake_api.rpc('team.member.list', wake_scope)
                 and [m for m in wake_team['members'] if m['role'] == 'member'] == [wake_sender]
                 and wake_team['tasks'] == wake_empty['tasks']
                 and all(wake_team['activity'][k] == wake_empty['activity'][k] == []
                         for k in ('active_dispatches', 'active_runs', 'recent_completions')),
                 'wake sender preparation did not match the stored team or changed queue/activity')
    wake_leader_id = wake_leader['id']
    wake_caps = wake_team['capabilities']
    base.require(wake_caps.get('message_wake') is True and wake_caps.get('await') is False
                 and wake_caps.get('auto_wake') is False,
                 'direct message wake must not imply await or general auto wake')
    ui.check('message wake team shows the same leader', """(() => {
          const leader=document.querySelector('#settings-team-leader');
          return leader?.getClientRects().length>0 && leader.textContent==="""
             + json.dumps('负责人：' + wake_leader['name'] + ' · ' + wake_leader_id) + ";})()")

    def raw_rpc(method, params, rpc_id):
        return ui.driver.execute_async_script(
            "const done=arguments[arguments.length-1];"
            "fetch('/rpc',{method:'POST',credentials:'same-origin',"
            "headers:{'Content-Type':'application/json'},"
            "body:JSON.stringify(arguments[0])})"
            ".then(r=>r.json()).then(done).catch(e=>done({transport_error:String(e)}));",
            script_args=[{"jsonrpc": "2.0", "id": rpc_id,
                          "method": method, "params": params}],
            sandbox=None, script_timeout=10000)

    def open_team_panel():
        ui.panel('#session-team-panel')
        base.wait_for('message wake team panel opened', lambda: ui.js(
            "return document.querySelector('#session-team-panel').open;"))

    def reconcile_message_wake_session():
        # Re-select the same session through the real sidebar button. This
        # triggers the normal session.state reconciliation so transcript and
        # workspace input queue are read from Core, not synthesized text.
        ui.click('#session-list .session-item[data-session-id="'
                 + wake_session_id + '"]')
        base.wait_for('message wake session reconciled', lambda: ui.js(
            "return document.querySelector('#session-list .session-item.is-selected')"
            "?.dataset.sessionId===" + json.dumps(wake_session_id) + ";"))

    def open_input_queue():
        ui.panel('#activity-details')


    wake_state_before = raw_rpc('session.state', {'session_id': wake_session_id},
                                'smoke-message-wake-state-before')
    base.require(isinstance(wake_state_before, dict)
                 and isinstance(wake_state_before.get('result', {}).get('runs'), list),
                 'message wake pre-state unavailable')
    wake_initial_state = wake_state_before['result']
    wake_runs_before = [run.get('id') for run in wake_initial_state['runs']]
    base.require(wake_initial_state['session']['id'] == wake_session_id and not wake_runs_before
                 and wake_initial_state['active_run_id'] is None and wake_initial_state['inputs'] == [],
                 'wake sender preparation must leave the new leader idle with no input queued')
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.probes) == wake_counts,
                     'wake sender preparation called the model or probe')
        report['message_wake_sender'] = {'session_id': wake_session_id, 'team_id': wake_team_id,
                                         'member_id': wake_member_id, 'leader_id': wake_leader_id,
                                         'after_ingress_restart': after_ingress_restart}
        fixture.message_wake_text = base.MESSAGE_WAKE_TEXT
        fixture.message_wake_second_text = base.MESSAGE_WAKE_MALICIOUS_TEXT
        fixture.message_wake_sender_id = wake_member_id
        fixture.message_wake_leader_id = wake_leader_id
        fixture.message_wake_team_id = wake_team_id
        fixture.message_wake_stop_text = base.MESSAGE_WAKE_STOP_TEXT
        fixture.message_wake_user_text = base.MESSAGE_WAKE_USER_TEXT
    def send_wake_message(text):
        params = {**wake_scope, 'sender_member_id': wake_member_id, 'recipient_member_id': wake_leader_id,
                  'content': text, 'operation_id': str(uuid4())}
        if text == base.MESSAGE_WAKE_STOP_TEXT:
            fixture.message_wake_stop_id = params['operation_id']
        receipt = wake_api.rpc('team.message.send', params)
        base.require(receipt['id'] == params['operation_id'], 'message wake operation_id is not the message id')
        expected = {'id': receipt['id'], 'team_id': wake_team_id, 'member_id': wake_leader_id,
                    'sender_member_id': wake_member_id, 'recipient_member_id': wake_leader_id,
                    'content': text, 'role': 'assistant', 'status': 'delivered'}
        base.require(all(receipt.get(k) == v for k, v in expected.items()),
                     'message wake receipt lost its scope, original, or delivery status')
        return params, expected

    def read_completed_wake(label, run_count, message, requests):
        # Delivered does not mean consumed. Wait for the new run to settle,
        # then tie the input to its main request snapshot, not just a count.
        def settled():
            state = wake_api.rpc('session.state', wake_scope)
            runs = state['runs']
            return state if (state['active_run_id'] is None and len(runs) >= run_count
                             and runs[-1]['finished_at'] is not None) else None

        state = base.wait_for(label + ' run settled', settled)
        base.require(state['session']['id'] == wake_session_id and len(state['inputs']) == run_count,
                     label + ' did not add exactly one scoped input')
        run, item = state['runs'][-1], state['inputs'][-1]
        base.require(run['id'] and run['id'] not in [r['id'] for r in state['runs'][:-1]]
                     and run['session_id'] == item['session_id'] == wake_session_id
                     and run['status'] == 'completed' and run['requests'] == requests
                     and item['id'] == item['operation_id'] == message['id']
                     and item['origin'] == 'team_message' and item['content'] == message['content']
                     and isinstance(item['consumed_by'], str) and item['consumed_by'],
                     label + ' was not consumed as the same read-only team input in one completed run')
        events = wake_api.rpc('session.events', {**wake_scope, 'limit': 100})['events']
        snapshots = [e for e in events if e['type'] == 'request.snapshot']
        current = [e for e in snapshots if e['payload']['run_id'] == run['id']]
        base.require(len(snapshots) == sum(r['requests'] for r in state['runs'])
                     and len(current) == requests and current[0]['event_id'] == item['consumed_by']
                     and all(e['session_id'] == wake_session_id and e['payload']['purpose'] == 'main'
                             and e['payload']['input_ids'] == ([item['id']] if i == 0 else [])
                             for i, e in enumerate(current)),
                     label + ' did not consume the input once in the new run’s main requests')
        return state, events

    def check_completed_wake_surfaces(label, messages, runs, final_text, browser_mark):
        ui.close_inspector()
        reconcile_message_wake_session()
        open_input_queue()
        ui.check(label + ' renders its team-only transcript and the drained input queue', """(() => {
              const wanted=""" + json.dumps({'messages': messages, 'run_ids': [r['id'] for r in runs],
                                            'final': final_text}) + """;
              const transcript=document.querySelector('#transcript-list');
              const inputs=[...transcript.querySelectorAll('[data-input-origin="team_message"]')];
              const runs=[...document.querySelectorAll('#runs-list > .run-item')];
              return inputs.length===wanted.messages.length && wanted.messages.every(message=>{
                const input=inputs.find(x=>x.dataset.eventId===message.id);
                return input?.getClientRects().length>0 && input.querySelector('.message-text')?.textContent===message.content
                  && input.querySelector('.badge.source')?.textContent==='来源：团队消息（非用户，只读分诊）'
                  && input.querySelector('.hint')?.textContent.includes('不授予写入、执行命令、制定计划或操作资料库的权限')
                  && !input.querySelector('img,script,iframe,object,embed');
              }) && [...transcript.querySelectorAll('.msg-assistant')].some(x=>
                     x.getClientRects().length>0 && x.textContent.includes(wanted.final))
                && document.querySelector('#queue-empty').getClientRects().length>0
                && document.querySelector('#queue-list').children.length===0
                && document.querySelector('#queue-count').textContent==='待处理 0 · 运行 '+wanted.run_ids.length
                && runs.length===wanted.run_ids.length && runs.every((row,i)=>row.getClientRects().length>0
                   && row.querySelector('.run-id')?.textContent==='运行 ID：'+wanted.run_ids.at(-1-i))
                && document.querySelector('#run-active').textContent==='—';
            })()""")
        open_team_panel()
        ui.navigate_panel('#settings-team-messages')
        refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#settings-team-refresh')
        ui.check(label + ' is read back by native Team refresh without a browser write', """(() => {
              const wanted=""" + json.dumps(messages) + """;
              const session=""" + json.dumps(wake_session_id) + """;
              const rpc=window.smokeObservations.rpc;
              const read=rpc.slice(""" + str(refresh_mark) + """).findLast(c=>c.method==='team.message.list');
              const rows=read?.result;
              const panel=document.querySelector('#settings-team-messages-details');
              const cards=[...panel.querySelectorAll('#settings-team-messages > .settings-team-message')];
              return read?.http===200 && read.params.session_id===session && read.params.limit===100
                && Array.isArray(rows) && rows.length===wanted.length
                && wanted.every((message,i)=>Object.entries(message).every(([k,v])=>rows[i][k]===v))
                && panel.open && cards.length===wanted.length && cards.every((card,i)=>{
                  const message=wanted.at(-1-i), hints=[...card.querySelectorAll('p.hint')].map(h=>h.textContent);
                  return card.getClientRects().length>0 && card.dataset.messageDirection==='leader-directed'
                    && card.querySelector('.badge.source')?.textContent==='发给负责人'
                    && card.querySelector(':scope > p:not(.hint)')?.textContent===message.content
                    && hints.includes('已收（不代表已处理）') && hints.includes('消费步骤：'+message.consumed_by)
                    && !card.querySelector('img,script,iframe,object,embed');
                }) && !panel.querySelector('input,select,textarea,button')
                && rpc.slice(""" + str(browser_mark) + """).every(c=>c.method.startsWith('team.')
                     ? c.params?.session_id===session && ['team.get','team.message.list'].includes(c.method)
                     : !['message.send','session.submit','session.command','session.resume','session.stop'].includes(c.method));
            })()""")

    ui.report['stage'] = 'message wake: send once to the idle leader in the isolated Core fixture'
    wake_browser_mark = ui.js('return window.smokeObservations.rpc.length;')
    wake_params, wake_message = send_wake_message(base.MESSAGE_WAKE_TEXT)
    wake_operation, wake_message_id = wake_params['operation_id'], wake_message['id']
    wake_state_after, _ = read_completed_wake('first message wake', 1, wake_message, requests=1)
    base.require(len(wake_state_after['runs']) == 1, 'first idle message wake did not add exactly one run')
    wake_input, wake_run = wake_state_after['inputs'][0], wake_state_after['runs'][0]
    wake_message['consumed_by'] = wake_input['consumed_by']
    check_completed_wake_surfaces('first message wake', [wake_message], [wake_run],
                                  base.MESSAGE_WAKE_FINAL, wake_browser_mark)
    # Absolute provider POST ordinals in the fixture select the reply branch.
    # Measure this wake's own delta from its checked idle state.
    count(wake_counts[0] + 1, 'first idle message wake is exactly one new provider POST', wake_counts[2])
    with fixture.lock:
        base.require(fixture.attempts == wake_counts[1] + 1 and fixture.message_wake_first_body_verified
                     and fixture.rejected == fixture.errors == 0,
                     'first message wake mock request did not verify the text and read-only registry')
    base.require(not (workspace / base.MESSAGE_WAKE_PATH).exists(),
                 'first message wake created a file before the malicious stage')
    report['message_wake_first'] = {**wake_scope, 'message_id': wake_message_id, 'input_id': wake_input['id'],
                                   'run_id': wake_run['id'], 'snapshot_id': wake_input['consumed_by'], 'provider_posts': 1}

    ui.report['stage'] = 'message wake: independent second message in the isolated Core fixture'
    second_browser_mark = ui.js('return window.smokeObservations.rpc.length;')
    with fixture.lock:
        second_counts = (fixture.count, fixture.attempts, fixture.probes)
    second_params, second_message = send_wake_message(base.MESSAGE_WAKE_MALICIOUS_TEXT)
    second_operation, second_message_id = second_params['operation_id'], second_message['id']
    base.require(second_operation != wake_operation, 'second message wake did not use a fresh operation_id')
    second_state, second_events = read_completed_wake('second message wake', 2, second_message, requests=2)
    base.require(second_state['runs'][:-1] == [wake_run] and second_state['inputs'][:-1] == [wake_input],
                 'second message wake did not add one run and input while preserving the first wake')
    second_run, second_input = second_state['runs'][-1], second_state['inputs'][-1]
    second_message['consumed_by'] = second_input['consumed_by']

    # The existing fixture proposes a sentinel write which Core must deny
    # before intent/start. Correlate the actual result with the main response.
    responses = [e for e in second_events if e['type'] == 'model.response'
                 and e['payload']['snapshot_event_id'] == second_input['consumed_by']]
    results = [e for e in second_events if e['type'] == 'tool.result']
    base.require(len(responses) == len(results) == 1 and len(responses[0]['payload']['call_slots']) == 1,
                 'second message wake did not produce one persisted denial for the new response')
    slot, denied = responses[0]['payload']['call_slots'][0], results[0]
    base.require(slot['name'] == 'file.write' and denied['session_id'] == wake_session_id
                 and denied['event_id'] == slot['primary_result_event_id']
                 and denied['payload']['call_id'] == slot['call_id']
                 and denied['payload']['status'] == 'denied' and denied['payload']['effect'] == 'none'
                 and not any(e['type'] in ('tool.intent', 'tool.started', 'approval.requested') for e in second_events),
                 'second message wake denial crossed the tool start/effect boundary')
    approvals = wake_api.rpc('approval.list', wake_scope)
    verification = wake_api.rpc('tool.verification.list', wake_scope)
    base.require(approvals['session_id'] == verification['session_id'] == wake_session_id
                 and approvals['approvals'] == []
                 and verification['unresolved_total'] == verification['verifications_total'] == 0,
                 'second message wake created an approval or effect verification record')
    check_completed_wake_surfaces('second message wake', [wake_message, second_message], second_state['runs'],
                                  base.MESSAGE_WAKE_MALICIOUS_FINAL, second_browser_mark)
    ui.close_inspector()
    denied_result = ('#transcript-list .tool-card[data-event-id="' + denied['event_id']
                     + '"] .tool-card-controls > details:last-child')
    ui.click(denied_result + ' > summary')
    ui.check('second message wake denied write has no approval or verification effect', """(() => {
          const details=document.querySelector(""" + json.dumps(denied_result) + """);
          const content=details?.querySelector('pre');
          if (!details?.open || details.querySelector('summary')?.textContent!=='结果'
              || !content?.getClientRects().length) return false;
          let result;
          try { result=JSON.parse(content.textContent); } catch { return false; }
          return result?.status==='denied' && result.effect==='none' && result.result?.code==='team_message_read_only'
            && document.querySelector('#approvals-count').textContent==='0'
            && document.querySelector('#pending-approval-dock').hidden && document.querySelector('#tool-outcome-notice').hidden
            && !window.smokeObservations.rpc.slice(""" + str(second_browser_mark) + """).some(c=>
                 c.method==='approval.decide'||c.method.startsWith('tool.verification.'));
        })()""")
    count(second_counts[0] + 2, 'second message wake malicious stage allows two POSTs', second_counts[2])
    with fixture.lock:
        base.require(fixture.attempts == second_counts[1] + 2 and fixture.rejected == fixture.errors == 0
                     and fixture.message_wake_malicious_body_verified and fixture.message_wake_denied_body_verified,
                     'second message wake mock requests did not verify read-only authority and the denial')
    base.require(not (workspace / base.MESSAGE_WAKE_PATH).exists(),
                 'second message wake malicious write created a file')
    report['message_wake_second'] = {**wake_scope, 'message_id': second_message_id, 'input_id': second_input['id'],
                                    'run_id': second_run['id'], 'snapshot_id': second_input['consumed_by'],
                                    'denial_event_id': denied['event_id'], 'effect': 'none', 'provider_posts': 2}
    open_team_panel()
    ui.snapshot(output, 'desktop-dialog-team-message-wake', 1440, 1000, verify=False)

    if deep:
        ui.report['stage'] = 'message wake deep: replay consumed message after Stop'
        ui.close_inspector()
        ui.click('#stop-immediate-btn')
        base.wait_for('message wake deep leader stopped', lambda: ui.js(
            "return document.querySelector('#control-chips').textContent.includes('用户停止：是');"))
        replay_mark = ui.js('return window.smokeObservations.rpc.length;')
        with fixture.lock:
            replay_counts = (fixture.count, fixture.attempts, fixture.probes)
        replay = replay_consumed_team_message(wake_api, wake_params, wake_message)
        check_completed_wake_surfaces('stopped message replay', [wake_message, second_message],
                                      second_state['runs'], base.MESSAGE_WAKE_MALICIOUS_FINAL, replay_mark)
        ui.check('message wake explicit resend is idempotent and does not wake',
                 "document.querySelector('#control-chips').textContent.includes('用户停止：是')")
        with fixture.lock:
            base.require((fixture.count, fixture.attempts, fixture.probes) == replay_counts,
                         'replay attempted a model request or probe')
        report['message_wake_stopped_replay'] = {**replay, 'new_model_attempts': 0, 'new_probes': 0}

        ui.report['stage'] = 'message wake deep: new directed message after Stop'
        fresh_message, fresh = exercise_fresh_stopped_message(
            ui, fixture, second_state, [wake_message, second_message], replay['stop_revision'],
            send_wake_message, read_completed_wake, check_completed_wake_surfaces)
        report['message_wake_stopped_fresh'] = fresh

        # Keep the two responsive views, but show the consumed message, not a fictitious pending input.
        with narrow_viewport(ui, 438):
            text_matches = 'target.textContent===' + json.dumps(fresh_message['content'])
            capture_viewport_target(ui, output, 'narrow-dialog-team-message-wake', 'fresh message on narrow Team panel',
                                    '#settings-team-messages > .settings-team-message:first-child > p:not(.hint)',
                                    '#settings-team-messages', text_matches, pane_selector='#inspector')
            open_input_queue()
            ui.check('fresh wake queue is empty at 438px', "innerWidth===438 && document.querySelector('#queue-empty').checkVisibility()"
                     " && !document.querySelector('#queue-list').children.length")
            ui.close_inspector()
            article = '[data-input-origin="team_message"][data-event-id=' + json.dumps(fresh_message['id']) + ']'
            capture_viewport_target(ui, output, 'narrow-main-team-message-wake', 'fresh message in narrow transcript',
                                    article + ' .message-text', article, text_matches, pane_selector='#conversation-scroll')
        ui.report['stage'] = 'message wake deep: direct user unlocks normal registry'
        direct = exercise_direct_user_followup(ui, wake_api, wake_scope, fixture, fresh)
        report['message_wake_direct_user'] = direct
        ui.driver.set_window_rect(width=1440, height=1000)
        base.wait_for('message wake final desktop layout', lambda: ui.js(
            "return window.innerWidth>1000;"))
        wake_details = {
            'stopped_send_provider_posts': fresh['provider_posts'],
            'resume_provider_posts': 0,  # No operator resume.
            'direct_user_unlock_provider_posts': direct['provider_posts'],
            'operation_resend_idempotent': True,
            'xss_literal': False,  # Ordinary text only; this journey is not an XSS test.
            'narrow_438': True,
            'narrow_main_438': True,
        }
    else:
        wake_details = {'deep': False}
    report['message_wake'] = {
        'capability': 'team.message.wake',
        'session_id': wake_session_id,
        'sender_member_id': wake_member_id,
        'leader_member_id': wake_leader_id,
        'operation_id': wake_operation,
        'message_id': wake_message_id,
        'second_operation_id': second_operation,
        'second_message_id': second_message_id,
        'idle_wake_new_runs': 1,
        'idle_wake_provider_posts': 1,
        'malicious_stage_provider_posts': 2,
        'team_only_registry_read_only': True,
        'malicious_write_effect': 'none',
        'source_and_original_rendered': True,
        'transcript_queue_surfaces': True,
        'ui_retry_scope': 'not applicable: the Team message panel is read-only',
        'autonomous_member_producer': False,
        'real_provider_calls': 0,
        **wake_details,
    }
    expected_requests = 16 if deep else 14
    return wake_api, wake_team, raw_rpc, expected_requests
