"""History and usage checks in the default Firefox journey."""

from __future__ import annotations

import json
import re
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport

if TYPE_CHECKING:
    from browser_smoke_browser import Browser
    from browser_smoke_api import Api


def exercise_history_usage(ui: Browser, fixture: base.Fixture, report: dict[str, Any],
                           count: Callable[[int, str, int], None], *, api: Api, session_id: str) -> None:
    ui.check('history keeps event reading without the retired selection reader', """(() => {
      const read=document.querySelector('#history-panel #history-read-text');
      return read?.tagName==='PRE'
        && !document.querySelector('#reader-text,#reader-load-btn,#reader-clear-btn,[data-panel-target=reader-panel]');
    })()""")
    # Help and history pagination are local, read-only controls.
    ui.check('usage panel is present, read-only and non-blocking', """(() => {
      const panel=document.querySelector('#usage-panel');
      if(!panel || panel.tagName!=='DETAILS') return false;
      const body=panel.querySelector('#usage-body'),empty=panel.querySelector('#usage-empty');
      const warning=panel.querySelector('#usage-warning');
      const details=document.querySelector('.overview-tools > #usage-details');
      const history=document.querySelector('.overview-tools > #usage-compaction-history');
      if(!details||!history)return false;
      const trigger=details.querySelector('#usage-estimate-help-trigger'),help=details.querySelector('#usage-estimate-help');
      const visible=(body && !body.hidden) || (empty && !empty.hidden);
      return visible && warning?.getAttribute('role')==='status'
        && trigger?.tagName==='BUTTON' && trigger.type==='button' && trigger.hasAttribute('data-field-help')
        && trigger.getAttribute('aria-controls')===help?.id && help?.getAttribute('role')==='note'
        && [panel,details,history].every(section=>[...section.querySelectorAll('form,button,input,select,textarea')].every(control=>
          control.matches('button[type="button"][data-field-help],button#usage-compaction-history-more')));
    })()""")
    count(5, 'usage panel did not call model or probe', 1)
    ui.check('usage compaction projection is present and safely degrades', """(() => {
      const section=document.querySelector('#usage-compaction');
      const hidden=section?.hidden===true;
      return !!section && section.tagName==='SECTION'
        && (hidden || ['usage-compaction-mode','usage-compaction-covered','usage-compaction-l1','usage-compaction-l2','usage-compaction-keep']
          .every(id=>document.querySelector('#'+id)?.textContent?.length>0));
    })()""")
    _exercise_typed_compact(ui, api, session_id, fixture)
    current_usage = """(() => {
      const sid=document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;
      return sid&&window.smokeObservations.rpc.findLast(x=>x.method==='session.state'&&x.result?.session?.id===sid)?.result.usage;
    })()"""
    usage_observed = ui.js("return !document.querySelector('#usage-body').hidden || Boolean(" + current_usage + ");")
    if not usage_observed:
        report['checks'].append('usage panel values not advertised (skipped)')
        report['usage'] = 'session.state.usage not advertised; skipped'
    else:
        ui.check('usage panel reflects observed session.state usage', """(() => {
          const body=document.querySelector('#usage-details'),usage=""" + current_usage + """;
          if(body.hidden||!usage)return false;
          const countMatches=(selector,label,value)=>{
            if(!Number.isSafeInteger(value)||value<0)return false;
            const formatted=value<10000 ? String(value) :
              value.toLocaleString('zh-CN',{notation:'compact',maximumFractionDigits:2})+'（'+value.toLocaleString('en-US')+'）';
            return body.querySelector(selector)?.textContent===label+formatted;
          };
          return countMatches('#usage-requests','模型响应 ',usage.requests)
            && countMatches('#usage-missing','缺用量响应 ',usage.missing_usage)
            && ['#usage-last-input','#usage-estimated-input','#usage-remaining','#usage-total']
              .every(s=>body.querySelector(s)?.textContent?.length>0);
        })()""")
        ui.panel('#usage-panel')
        ui.check('usage panel keeps card padding aligned with session tool panels', """(() => {
          const panel=document.querySelector('#usage-panel');
          const body=panel?.querySelector('#usage-body');
          if(!panel||!body||body.hidden)return true;
          const style=getComputedStyle(panel), pr=panel.getBoundingClientRect(), br=body.getBoundingClientRect();
          const left=parseFloat(style.paddingLeft), right=parseFloat(style.paddingRight);
          const borderLeft=parseFloat(style.borderLeftWidth), borderRight=parseFloat(style.borderRightWidth);
          return left>=12 && right>=12 && borderLeft>=1
            && br.left>=pr.left+borderLeft+left-0.5 && br.right<=pr.right-borderRight-right+0.5;
        })()""")
        ui.check('usage panel metrics readable', """(() => {
          const details=document.querySelector('#usage-details');
          return details && !details.open && ['#usage-context-amount','#usage-prompt-total',
            '#usage-completion-total','#usage-cache-rate'].every(s=>{
              const r=document.querySelector(s)?.getBoundingClientRect();
              return r && r.width>=40 && r.height>=12;
            });
        })()""")
        ui.js("document.querySelector('#usage-details').open=true;")
        ui.check('session tool help triggers stay compact 18px circles', """(() => {
          const triggers=[...document.querySelectorAll('#inspector-session-space .field-help-trigger')]
            .filter(b=>b.getClientRects().length);
          return triggers.length>0 && triggers.every(trigger => {
            const rect=trigger.getBoundingClientRect();
            return Math.abs(rect.width-18)<=0.5 && Math.abs(rect.height-18)<=0.5;
          });
        })()""")
        ui.js("document.querySelector('#usage-details').open=false;")
        ui.close_inspector()
        # Default global KB probes before explicit grant return expected kb_grant_denied;
        # the UI exposes the grant entry, so this is not a page/RPC failure.
        ui.check('usage panel page and observed RPC errors zero',
                 "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>{"
                 "const expected=!x.transportError&&x.params?.scope==='global'&&"
                 "['kb.observe.summary','kb.category.list','kb.tag.list','kb.item.list'].includes(x.method)&&"
                 "x.error?.code===-32020&&x.error?.data?.code==='kb_grant_denied';"
                 "return (x.error||x.transportError)&&!expected;"
                 "})")
        report['usage'] = 'rendered observed session.state usage'
        ui.check('cumulative usage distinguishes reported reserved and unknown cost', """(() => {
          const c=document.querySelector('#usage-cumulative');
          const usage=""" + current_usage + """;
          const requests=usage?.cumulative?.requests;
          return !!c && !c.hidden && Number.isSafeInteger(requests)
            && document.querySelector('#usage-cumulative-requests').textContent.split(' / ')[0]===String(requests)
            && document.querySelector('#usage-cumulative-tokens-value').textContent.length>0
            && (!usage.cumulative.estimated_tokens || document.querySelector('#usage-cumulative-tokens').textContent.includes('预留估算'))
            && document.querySelector('#usage-cumulative-cost-value').textContent==='未计价';
        })()""")


def _exercise_typed_compact(ui: Browser, api: Api, session_id: str, fixture: base.Fixture) -> None:
    """The short fixture has no legal old prefix, so the command must finish locally."""
    def provider_counts() -> tuple[int, int, int, int]:
        with fixture.lock:
            return fixture.attempts, fixture.count, fixture.probes, fixture.probe_rejected

    scope = {'session_id': session_id}
    journal = {**scope, 'window': True, 'limit': 100}
    label = 'typed /compact immediately checks history without auto-send'
    requests = provider_counts()
    observed_from = ui.js('return window.smokeObservations.rpc.length;')
    before = api.rpc('session.state', scope)
    before_events = api.rpc('session.events', journal)
    base.require(before['session']['id'] == session_id and before['metadata']['lifecycle'] == 'active'
                 and before['active_run_id'] is None and before_events.get('has_more') is False,
                 'typed /compact needs the active idle session and its complete fixture journal')

    command = '/compact'
    ui.type('#composer-input', command)
    clicked_at, _ = ui.click_with_rpc_cursor('#send-btn')
    ui.report['stage'] = label
    base.wait_for('typed /compact clears the same composer', lambda: ui.js("""
      return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId===arguments[0]
        && document.querySelector('#composer-input').value==='' && !document.querySelector('#compact-btn')
        && window.smokeObservations.errors===0;
    """, session_id))
    def settled() -> bool:
        nonlocal after
        after = api.rpc('session.state', scope)
        compact = after.get('usage', {}).get('compaction', {})
        return not compact.get('manual_running') and not compact.get('manual_pending')

    after: dict[str, Any] = {}
    base.wait_for('manual compaction finishes', settled)
    after_events = api.rpc('session.events', journal)
    early, calls = ui.js("""
      const [start,click]=arguments, rpc=window.smokeObservations.rpc;
      const isWrite=c=>['session.submit','session.command','session.stop','session.resume'].includes(c.method);
      return [rpc.slice(start,click).filter(isWrite),rpc.slice(click).filter(isWrite)];
    """, observed_from, clicked_at)
    base.require(not early, 'session control or submit request before the native /compact click')
    base.require(len(calls) == 1, 'native /compact must issue exactly one command and no submit or other control')
    call = calls[0]
    reply = call.get('result') or {}
    base.require(call['method'] == 'session.command' and call.get('http') == 200
                 and call.get('error') is None and call.get('transportError') is None
                 and call.get('params') == {**scope, 'command': command} and reply.get('command') == command
                 and reply.get('control_only') is True and reply.get('queued') is False and reply.get('running') is True
                 and reply.get('pending') is True and reply.get('already_queued') is False,
                 'native /compact needs a successful new pending receipt for this session')

    events, previous = after_events['events'], before_events['events']
    base.require(after_events.get('has_more') is False and len(events) == len(previous) + 2 and events[:-2] == previous,
                 'typed /compact must append request and result to the same complete journal')
    audit, outcome = events[-2:]
    base.require(outcome.get('type') == 'audit.note' and outcome.get('session_id') == session_id
                 and outcome['payload'].get('action') == 'manual_compact_failed'
                 and outcome['payload'].get('reason') == 'l2_recent_window',
                 'typed /compact must report why this short history was skipped')
    event_id = audit.get('event_id')
    base.require(audit.get('session_id') == session_id and audit.get('type') == 'audit.note'
                 and (audit.get('payload') or {}).get('action') == 'manual_compact_requested'
                 and isinstance(event_id, str) and bool(event_id) and all(e['event_id'] != event_id for e in previous),
                 'typed /compact needs a new manual_compact_requested audit event for this session')
    unchanged = ('metadata', 'inputs', 'runs', 'controls', 'effective_controls',
                 'stop_mode', 'stop_after_step_id', 'control_persistence_pending')
    base.require(after['session']['id'] == session_id and after['active_run_id'] is None
                 and all(after[key] == before[key] for key in unchanged),
                 'typed /compact changed session state, input, or run history')
    base.require(provider_counts() == requests, 'typed /compact sent a model/probe request')
    ui.report['compact'] = {
        'path': 'typed /compact', 'status': 'skipped', 'session_id': session_id, 'rpc_id': call['id'], 'http': call['http'],
        'control_only': reply['control_only'], 'queued': reply['queued'], 'pending': reply['pending'],
        'already_queued': reply['already_queued'], 'writes_before_click': len(early), 'writes_through_readback': len(calls),
        'audit_event_id': event_id, 'journal_events_before': len(previous), 'journal_events_after': len(events),
        'unchanged_input_count': len(after['inputs']), 'unchanged_run_count': len(after['runs']),
        'active_run_id': after['active_run_id'], 'control_state_unchanged': True,
        'model_requests': 0, 'model_attempts': 0, 'probes': 0,
    }
    ui.report['checks'].append(label)


def capture_history_body(ui, output):
    ui.snapshot(output, 'history-body-desktop', 1440, 1000, follow_bottom=False)
    with narrow_viewport(ui, 438):
        measured = ui.check('history body panel fits narrow viewport', """(expected => {
          const panel=document.querySelector('#history-panel'), pane=panel.closest('#inspector');
          const query=panel.querySelector('#history-query'), body=panel.querySelector('#history-read-text');
          if(innerWidth!==438 || !matchMedia('(width: 438px)').matches || body.textContent!==expected
            || !body.checkVisibility({checkVisibilityCSS:true,checkOpacity:true}))return false;
          body.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
          const r=body.getBoundingClientRect(), q=query.getBoundingClientRect(), p=pane.getBoundingClientRect();
          const left=Math.max(0,p.left), right=Math.min(innerWidth,p.right);
          return [document.documentElement,pane,panel,body].every(e=>e.scrollWidth<=e.clientWidth+1)
            && q.width>0 && q.left>=left-1 && q.right<=right+1
            && r.width>0 && r.height>0 && r.left>=left-1 && r.right<=right+1
            && r.top>=Math.max(0,p.top)-1 && r.bottom<=Math.min(innerHeight,p.bottom)+1
            && body.contains(document.elementFromPoint(r.left+r.width/2,r.top+r.height/2))
            && [innerWidth,innerHeight];
        })(""" + json.dumps(base.FIRST_INPUT) + ')')
        ui.snapshot(output, 'history-body-narrow', 438, 900, preserve_scroll=True, expected_size=measured)
        ui.report['history_body_viewport'] = measured


def _replay_journal(api: Api, scope: dict[str, str]) -> list[dict[str, Any]]:
    # These fixtures have fewer than 100 events. Fail closed on a byte- or
    # count-truncated page rather than treating a partial journal as complete.
    page = api.rpc('session.events', {**scope, 'after_seq': '0', 'window': True, 'limit': 100})
    events = page.get('events')
    base.require(page.get('has_more') is False and isinstance(events, list) and events
                 and page.get('next_seq') == str(len(events))
                 and all(event.get('session_id') == scope['session_id'] and event.get('seq') == str(seq)
                         for seq, event in enumerate(events, 1)),
                 'replay needs the complete scoped fixture journal from sequence one')
    return events


def exercise_session_replay(ui: Browser, session_id: str, n: int, workspace: Path, fixture: base.Fixture,
                            *, api: Api, expected_posts: int, fixture_name: str = 'doc.txt') -> list[dict[str, str]]:
    scope = {'session_id': session_id}
    doc = workspace / fixture_name

    def file_state():
        return doc.stat().st_mtime_ns, doc.read_bytes()

    def provider_counts():
        with fixture.lock:
            return fixture.count, fixture.attempts, fixture.probes, fixture.probe_rejected

    observed_from = ui.js('return window.smokeObservations.rpc.length;')
    original_file, counts = file_state(), provider_counts()
    journal = _replay_journal(api, scope)
    snapshots = [{'event_id': e['event_id'], 'sha256': (e.get('payload') or {}).get('request_sha256')}
                 for e in journal if e['type'] == 'request.snapshot']
    base.require(len(snapshots) == n and all(isinstance(q['event_id'], str) and q['event_id']
                 and isinstance(q['sha256'], str) and re.fullmatch('[0-9a-f]{64}', q['sha256']) for q in snapshots)
                 and len({q['event_id'] for q in snapshots}) == n,
                 'replay fixture must contain the distinct frozen snapshots and digests')

    ui.panel('#export-panel')
    clicked_at, _ = ui.click_with_rpc_cursor('#replay-btn')
    base.require(clicked_at >= observed_from, 'replay RPC window changed before the trusted click')

    def observed_replay():
        end, early, calls = ui.js("""
          const [start,click]=arguments, rpc=window.smokeObservations.rpc;
          const isReplay=c=>c.method==='session.replay';
          return [rpc.length,rpc.slice(start,click).some(isReplay),rpc.slice(click).filter(isReplay)];
        """, observed_from, clicked_at)
        base.require(not early, 'session.replay request preceded the trusted click')
        base.require(len(calls) <= 1, 'native replay must issue exactly one session.replay request')
        if calls and ('http' in calls[0] or calls[0].get('transportError') is not None):
            return calls[0], end
        return None

    rows_label = f'{n} matching read-only replay snapshots'
    ui.report['stage'] = rows_label
    call, _ = base.wait_for('receipt from the trusted replay click', observed_replay)
    result = call.get('result')
    base.require(call.get('http') == 200 and call.get('error') is None and call.get('transportError') is None
                 and call.get('params') == scope and isinstance(result, dict) and result.get('session_id') == session_id,
                 'native replay needs a successful receipt for the selected session')
    boolean_label = 'replay RPC preserves boolean evidence'
    requests = result.get('requests')
    base.require(result.get('replayable') is True and result.get('network_called') is False
                 and result.get('tools_called') is False and isinstance(requests, list)
                 and all(isinstance(q, dict) and q.get('matches') is True for q in requests), boolean_label)
    base.require([{'event_id': q.get('snapshot_event_id'), 'sha256': q.get('rebuilt_sha256')} for q in requests] == snapshots,
                 'replay receipt does not match the ordered frozen journal snapshots')

    base.wait_for(rows_label, lambda: ui.js("""
      const [sid,snapshots]=arguments, root=document.querySelector('#replay-result');
      const visible=e=>e?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true});
      // The active session can be absent from the filtered sidebar after restore.
      if(document.querySelector('#manage-session-id')?.value!==sid
        || !visible(root) || !document.querySelector('#replay-status.is-ok'))return false;
      const rows=root.querySelectorAll('.replay-item');
      const badges=[...root.querySelectorAll('.replay-summary .badge')].filter(visible).map(b=>b.textContent);
      if(rows.length!==snapshots.length || !['可回放：是','已访问网络：否','已调用工具：否'].every(s=>badges.includes(s)))return false;
      if(snapshots.length===0 && ![...root.querySelectorAll('p.hint')].some(p=>visible(p)
        && p.textContent==='没有请求快照，未进行逐请求比对'))return false;
      return snapshots.every(({event_id:id,sha256:sha},i)=>{
        const row=rows[i], badge=row.querySelector('.badge'), hash=row.querySelector('.replay-sha');
        return visible(row) && visible(badge) && badge.textContent==='匹配：是'
          && [...row.querySelectorAll('p')].some(p=>visible(p) && p.textContent==='快照事件 ID：'+id)
          && visible(hash) && hash.textContent==='重建 SHA-256：'+sha;
      });
    """, session_id, snapshots))

    base.require(_replay_journal(api, scope) == journal, 'read-only replay changed the scoped fixture journal')
    base.require(file_state() == original_file, 'replay modified fixture')
    effects_label = 'replay has no model side effects'
    base.require(counts[0] == expected_posts and provider_counts() == counts, effects_label)
    readback = observed_replay()
    base.require(readback is not None and readback[0] == call,
                 'native replay receipt changed through the independent readback')
    ui.report['checks'].extend((rows_label, boolean_label, effects_label))
    ui.report.setdefault('session_replays', []).append({
        'rpc_id': call['id'], 'session_id': session_id, 'snapshots': snapshots,
        'panel_baseline': observed_from, 'trusted_click_cursor': clicked_at, 'readback_cursor': readback[1],
        'journal_events': len(journal), 'journal_unchanged': True,
    })
    return snapshots
