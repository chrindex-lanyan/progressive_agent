"""Opt-in browser journey for one-shot and periodic automations."""

import json

import browser_smoke as base
from browser_smoke_session_controls import reload_selected_session
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_automations(ui, endpoint, token, fixture, output, report, observe):
    """Actual Firefox form actions, real Core scheduler and loopback model."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'automation': 'UTC once/elapsed interval; existing session budget and permissions'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('automations login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('automations capabilities', "!document.querySelector('#app-view').hidden && (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('automation.save')")
    ui.type('#session-title', 'Automations browser acceptance')
    ui.click('#create-session-btn')
    sid = ui.check('automation session created', "document.querySelector('#session-list .is-selected')?.dataset.sessionId")
    ui.panel('#automations-panel')
    ui.type('#automation-title', '<img src=x> once')
    ui.type('#automation-prompt', 'Browser scheduled check')
    ui.js("document.querySelector('#automation-due_at').value='2026-01-01T00:00:00Z'; document.querySelector('#automation-timezone').value='Asia/Shanghai';")
    ui.click('#automation-save')
    first = ui.check('one-shot saved through real RPC', "document.querySelector('#automations-list').children.length===1 && !document.querySelector('#automation-save').disabled && document.querySelector('#automations-list li')?.dataset.automationId")
    card = '#automations-list [data-automation-id="' + first + '"]'
    ui.check('one-shot model result persisted', "document.querySelector('#transcript-list').textContent.includes('Automation browser result 1') && document.querySelector('#run-active').textContent==='—'")

    def explicit_read(selector, method):
        mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click(selector)
        return f'window.smokeObservations.rpc.slice({mark}).findLast(c=>c.method==={json.dumps(method)})'

    def completed_run(label, expected=None):
        call = explicit_read(card + ' button:nth-child(3)', 'automation.runs')
        return ui.check(label, """((call,sid,id,expected) => {
          const result=call?.result,row=result?.runs?.[0];
          return call?.http===200 && !call.error && call.params?.session_id===sid && call.params.id===id && call.params.offset===0
            && result?.session_id===sid && result.automation_id===id && result.offset===0 && result.has_more===false
            && result.runs?.length===1 && row?.session_id===sid && row.automation_id===id && row.status==='completed'
            && typeof row.run_id==='string' && row.run_id.trim() && (expected===null || row.run_id===expected)
            && [...document.querySelectorAll('#automation-results p')].some(p=>p.textContent.includes('运行已完成')
              && p.textContent.endsWith('运行 ID：'+row.run_id)) && row.run_id;
        })""" + f'({call},{json.dumps(sid)},{json.dumps(first)},{json.dumps(expected)})')

    once_run = completed_run('one-shot result is completed')
    ui.check('automation title is safe text', "!document.querySelector('#automations-list img') && document.querySelector('#automations-list').textContent.includes('<img src=x>')")
    base.require(fixture.count == 1, 'one-shot did not execute exactly once before reload')
    reload_selected_session(ui, ui.js('return location.href;'), sid, observe)
    ui.panel('#automations-panel')
    call = explicit_read('#automations-refresh', 'automation.list')
    ui.check('reload restores selected session', """((call,sid,id) => {
      const rows=call?.result?.automations,row=rows?.[0],cards=document.querySelectorAll('#automations-list li'),card=cards[0];
      return call?.http===200 && !call.error && call.params?.session_id===sid && call.result?.session_id===sid
        && rows?.length===1 && row?.session_id===sid && row.id===id && row.title==='<img src=x> once'
        && row.enabled===false && row.next_due_at===null && row.interval_seconds===null
        && cards.length===1 && card.dataset.automationId===id && card.querySelector('strong')?.textContent===row.title
        && card.textContent.includes('已暂停/结束 · 无后续计划') && card.textContent.includes('一次性');
    })""" + f'({call},{json.dumps(sid)},{json.dumps(first)})')
    completed_run('reload reconciles one-shot without reexecution', once_run)
    base.require(fixture.count == 1, 'one-shot executed again after reload')
    ui.click('#automation-new')
    ui.type('#automation-title', 'periodic')
    ui.type('#automation-prompt', 'Browser scheduled check periodic')
    ui.js("document.querySelector('#automation-due_at').value='2026-01-01T00:00:00Z';")
    ui.type('#automation-interval_seconds', '60')
    ui.click('#automation-enabled')
    ui.click('#automation-save')
    ui.check('paused periodic saved', "document.querySelector('#automations-list').children.length===2 && !document.querySelector('#automation-save').disabled")
    periodic = ui.js("return [...document.querySelectorAll('#automations-list li')].find(n=>n.querySelector('strong')?.textContent==='periodic').dataset.automationId;")
    card2 = '#automations-list [data-automation-id="' + periodic + '"]'
    base.require(fixture.count == 1, 'paused definition dispatched')
    ui.click(card2 + ' button:nth-child(2)')
    ui.check('resume coalesces missed periods', "document.querySelector('#transcript-list').textContent.includes('Automation browser result 2') && document.querySelector('#run-active').textContent==='—'")
    ui.click('#automations-refresh')
    ui.check('periodic refresh reconciled revision', "!document.querySelector('#automation-save').disabled && document.querySelector('#automations-status').textContent.includes('2 个任务')")
    ui.click(card2 + ' button:nth-child(2)')
    ui.check('periodic pause accepted', "document.querySelector('" + card2 + " button:nth-child(2)').textContent==='恢复' && !document.querySelector('#automation-save').disabled")
    ui.click(card2 + ' button:nth-child(1)')
    ui.js("document.querySelector('#automation-title').value='periodic edited';")
    ui.click('#automation-save')
    ui.check('edit persists through CAS', "document.querySelector('#automations-list').textContent.includes('periodic edited') && !document.querySelector('#automation-save').disabled")
    ui.schedule_click(card + ' button:nth-child(4)')
    ui.take_alert(accept=True)
    ui.check('delete hides definition and preserves other schedule', "document.querySelector('#automations-list').children.length===1 && !document.querySelector('#automation-save').disabled")
    ui.click(card2 + ' button:nth-child(3)')
    ui.check('periodic has exactly one catch-up receipt', "[...document.querySelectorAll('#automation-results p')].filter(n=>n.textContent.includes('运行已完成')).length===1")
    ui.snapshot(output, 'automations-desktop', 1440, 1000, follow_bottom=False)
    with narrow_viewport(ui, 438):
        narrow_size = capture_viewport_target(
            ui, output, 'automations-narrow', 'automation panel narrow layout', card2, '#automations-panel', """(() => {
              const list=section.querySelector('#automations-list'), title=target.querySelector(':scope > strong');
              const [state,interval]=target.querySelectorAll(':scope > p.hint');
              const result=target.querySelector(':scope > .actions > button:nth-child(3)');
              return section.dataset.tabActive==='true' && list?.children.length===1 && list.firstElementChild===target
                && title?.textContent==='periodic edited' && state?.textContent.startsWith('已暂停/结束 · ')
                && interval?.textContent==='每 60 秒' && result?.textContent==='查看结果' && result.matches(':enabled')
                && [title,state,interval,result].every(n=>n.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}) && visibleInPane(n))
                && target.scrollWidth<=target.clientWidth+1 && document.documentElement.scrollWidth<=innerWidth && !list.querySelector('img');
            })()""", pane_selector='#inspector')
    base.require(fixture.count == 2 and fixture.rejected == 0 and fixture.errors == 0,
                 'automation provider count or fixture errors differ')
    report['automations'] = {'session_id': sid, 'once_id': first, 'once_run_id': once_run,
                             'periodic_id': periodic, 'model_requests': fixture.count, 'narrow_size': narrow_size,
                             'crud': True, 'page_reload': True, 'missed_periods_coalesced': True}
