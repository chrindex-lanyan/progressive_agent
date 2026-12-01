"""History and usage checks in the default Firefox journey."""

import browser_smoke as base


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
