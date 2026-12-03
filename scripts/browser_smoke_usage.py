"""History and usage checks in the default Firefox journey."""

import json

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport


def exercise_history_usage(ui, fixture, report, count):
    ui.check('history keeps event reading without the retired selection reader', """(() => {
      const read=document.querySelector('#history-panel #history-read-text');
      return read?.tagName==='PRE'
        && !document.querySelector('#reader-text,#reader-load-btn,#reader-clear-btn,[data-panel-target=reader-panel]');
    })()""")
    # This remains valid when usage is unavailable. The local estimate help
    # is the only allowed control; it is not a setting or submit action.
    ui.check('usage panel is present, read-only and non-blocking', """(() => {
      const panel=document.querySelector('#usage-panel');
      if(!panel || panel.tagName!=='DETAILS') return false;
      const body=panel.querySelector('#usage-body'),empty=panel.querySelector('#usage-empty');
      const warning=panel.querySelector('#usage-warning');
      const trigger=panel.querySelector('#usage-estimate-help-trigger'),help=panel.querySelector('#usage-estimate-help');
      const visible=(body && !body.hidden) || (empty && !empty.hidden);
      return visible && warning?.getAttribute('role')==='status'
        && trigger?.tagName==='BUTTON' && trigger.type==='button' && trigger.hasAttribute('data-field-help')
        && trigger.getAttribute('aria-controls')===help?.id && help?.getAttribute('role')==='note'
        && [...panel.querySelectorAll('form,button,input,select,textarea')].every(control=>control===trigger);
    })()""")
    count(5, 'usage panel did not call model or probe', 1)
    ui.check('usage compaction projection is present and safely degrades', """(() => {
      const section=document.querySelector('#usage-compaction');
      const oldCopy=document.body.textContent.includes('L2 摘要与手动 /compact 尚未实现');
      const hidden=section?.hidden===true;
      return !!section && section.tagName==='SECTION' && !oldCopy
        && (hidden || ['usage-compaction-mode','usage-compaction-covered','usage-compaction-l1','usage-compaction-l2','usage-compaction-keep']
          .every(id=>document.querySelector('#'+id)?.textContent?.length>0));
    })()""")
    # All scripted model/probe requests are done. Type /compact through the
    # ordinary composer; it must queue control-only, not send inference or remain
    # as a persistent button, and no later send occurs.
    with fixture.lock:
        requests_before_compact = (fixture.count, fixture.probes)
    ui.type('#composer-input', '/compact')
    ui.click('#send-btn')
    base.wait_for('typed /compact settled', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='session.command'&&x.params?.command==='/compact'&&(x.result||x.error));"))
    ui.check('typed /compact queues control-only without auto-send or model request', """(() => {
      const cmd=window.smokeObservations.rpc.filter(x=>x.method==='session.command'&&x.params?.command==='/compact').at(-1);
      return !!cmd?.result && cmd.result.control_only===true && cmd.result.queued===true
        && cmd.params?.session_id && document.querySelector('#composer-input').value===''
        && !document.querySelector('#compact-btn') && window.smokeObservations.errors===0;
    })()""")
    with fixture.lock:
        base.require((fixture.count, fixture.probes) == requests_before_compact,
                     'typed /compact sent a model/probe request')
    report['compact'] = {'path': 'typed /compact', 'status': 'queued', 'model_requests': 0}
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
          const body=document.querySelector('#usage-body'),usage=""" + current_usage + """;
          if(body.hidden||!usage)return false;
          const countMatches=(selector,label,value)=>{
            if(!Number.isSafeInteger(value)||value<0)return false;
            const formatted=value<10000 ? String(value) :
              value.toLocaleString('zh-CN',{notation:'compact',maximumFractionDigits:2})+'（'+value.toLocaleString('en-US')+'）';
            return body.querySelector(selector)?.textContent===label+formatted;
          };
          return countMatches('#usage-requests','模型响应：',usage.requests)
            && countMatches('#usage-missing','缺少可用用量数据 的响应：',usage.missing_usage)
            && ['#usage-last-input','#usage-estimated-input','#usage-remaining','#usage-total']
              .every(s=>body.querySelector(s)?.textContent?.length>0);
        })()""")
        ui.panel('#usage-panel')
        ui.check('usage panel metrics readable', "['#usage-last-input','#usage-estimated-input','#usage-remaining','#usage-total'].every(s=>{const e=document.querySelector(s);if(!e)return false;const r=e.getBoundingClientRect();return r.width>=40&&r.height>=12&&getComputedStyle(e).fontSize!=='0px';})")
        ui.close_inspector()
        ui.check('usage panel page and observed RPC errors zero',
                 "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>x.error||x.transportError)")
        report['usage'] = 'rendered observed session.state usage'
        ui.check('cumulative usage distinguishes reported reserved and unknown cost', """(() => {
          const c=document.querySelector('#usage-cumulative');
          return !!c && !c.hidden && document.querySelector('#usage-cumulative-counts').textContent.includes('含重试、摘要、审批及成员')
            && document.querySelector('#usage-cumulative-tokens').textContent.includes('预留/估算')
            && document.querySelector('#usage-cumulative-cost').textContent.includes('费用未知');
        })()""")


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


def exercise_session_replay(ui, session_id, n, workspace, fixture, *, expected_posts, fixture_name: str = 'doc.txt'):
    ui.panel('#export-panel')
    doc = workspace / fixture_name
    mtime = doc.stat().st_mtime_ns
    with fixture.lock:
        attempts, probes, rejected_probes = fixture.attempts, fixture.probes, fixture.probe_rejected
    start = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#replay-btn')
    reply = ui.check(f'{n} matching read-only replay snapshots', """(([start, sid, n]) => {
      const calls=window.smokeObservations.rpc.slice(start).filter(c=>c.method==='session.replay');
      if(calls.length!==1)return false;
      const call=calls[0], r=call.result;
      if(call.http!==200 || call.error || call.params?.session_id!==sid || r?.session_id!==sid
        || !Array.isArray(r.requests) || r.requests.length!==n)return false;
      const root=document.querySelector('#replay-result'), rows=root.querySelectorAll('.replay-item');
      const badges=[...root.querySelectorAll('.replay-summary .badge')].map(b=>b.textContent);
      if(rows.length!==n || !['可回放：是','已访问网络：否','已调用工具：否'].every(s=>badges.includes(s)))return false;
      if(n===0 && ![...root.querySelectorAll('p.hint')].some(p=>p.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})
        && p.textContent==='没有请求快照，未进行逐请求比对'))return false;
      const match=r.requests.every(({snapshot_event_id:id,rebuilt_sha256:sha},i)=>{
        const row=rows[i];
        return typeof id==='string' && id.length>0 && /^[0-9a-f]{64}$/.test(sha)
          && row.querySelector('.badge')?.textContent==='匹配：是'
          && [...row.querySelectorAll('p')].some(p=>p.textContent==='快照事件 ID：'+id)
          && row.querySelector('.replay-sha')?.textContent==='重建 SHA-256：'+sha;
      });
      return match && {rpc_id:call.id, result:r};
    })(""" + json.dumps([start, session_id, n]) + ')')
    result = reply['result']
    label = 'replay RPC preserves boolean evidence'
    base.require(result.get('replayable') is True and result.get('network_called') is False
                 and result.get('tools_called') is False and all(q.get('matches') is True for q in result['requests']), label)
    ui.report['checks'].append(label)
    label = 'replay has no model side effects'
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.probes, fixture.probe_rejected)
                     == (expected_posts, attempts, probes, rejected_probes), label)
    base.require(doc.stat().st_mtime_ns == mtime, 'replay modified fixture')
    ui.report['checks'].append(label)
    snapshots = [{'event_id': q['snapshot_event_id'], 'sha256': q['rebuilt_sha256']} for q in result['requests']]
    ui.report.setdefault('session_replays', []).append({
        'rpc_id': reply['rpc_id'], 'session_id': session_id, 'snapshots': snapshots,
    })
    return snapshots
