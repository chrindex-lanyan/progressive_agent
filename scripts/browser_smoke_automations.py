"""Opt-in browser journey for one-shot and periodic automations."""

import json

import browser_smoke as base
from browser_smoke_export_assets import archive_calls
from browser_smoke_session_controls import reload_selected_session
from browser_smoke_viewport import capture_viewport_target, narrow_viewport
from browser_smoke_workbench import Api


_DELETE = 'automation.delete'
_DELETE_WARNING = '删除此自动化？已入队或运行中的任务保留，可用会话停止控制。'


def _card(automation_id):
    return '#automations-list [data-automation-id=' + json.dumps(automation_id) + ']'


def _explicit_read(ui, selector, method):
    mark, _ = ui.click_with_rpc_cursor(selector)
    return f'window.smokeObservations.rpc.slice({mark}).findLast(c=>c.method==={json.dumps(method)})'


def _completed_run(ui, label, sid, automation_id, expected=None):
    call = _explicit_read(ui, _card(automation_id) + ' button:nth-child(3)', 'automation.runs')
    return ui.check(label, """((call,sid,id,expected) => {
      const result=call?.result,row=result?.runs?.[0];
      const completed=[...document.querySelectorAll('#automation-results p')].filter(p=>p.textContent.includes('运行已完成'));
      return call?.http===200 && !call.error && call.params?.session_id===sid && call.params.id===id
        && call.params.offset===0 && call.params.limit===20
        && result?.session_id===sid && result.automation_id===id && result.offset===0 && result.has_more===false
        && result.runs?.length===1 && row?.session_id===sid && row.automation_id===id && row.status==='completed'
        && typeof row.run_id==='string' && row.run_id.trim() && (expected===null || row.run_id===expected)
        && completed.length===1 && completed[0].textContent.endsWith('运行 ID：'+row.run_id) && row.run_id;
    })""" + f'({call},{json.dumps(sid)},{json.dumps(automation_id)},{json.dumps(expected)})')


def _stored_definitions(api, sid):
    reply = api.rpc('automation.list', {'session_id': sid})
    rows = reply.get('automations') if isinstance(reply, dict) and reply.get('session_id') == sid else None
    base.require(isinstance(rows, list) and all(isinstance(row, dict) and row.get('session_id') == sid
                 and isinstance(row.get('id'), str) and row.get('deleted') is False
                 and type(row.get('revision')) is int and row['revision'] > 0 for row in rows)
                 and len({row['id'] for row in rows}) == len(rows), 'automation.list returned an invalid definition set')
    return {row['id']: row for row in rows}


def _stored_completed_run(api, sid, automation_id):
    reply = api.rpc('automation.runs', {'session_id': sid, 'id': automation_id, 'offset': 0, 'limit': 20})
    scope = {'session_id': sid, 'automation_id': automation_id}
    rows = reply.get('runs') if isinstance(reply, dict) else None
    base.require(isinstance(rows, list) and len(rows) == 1 and isinstance(rows[0], dict)
                 and all(reply.get(k) == rows[0].get(k) == v for k, v in scope.items())
                 and reply.get('offset') == 0 and reply.get('has_more') is False
                 and rows[0].get('status') == 'completed' and isinstance(rows[0].get('run_id'), str)
                 and rows[0]['run_id'].strip(), 'automation.runs did not return the scoped completed receipt')
    return rows[0]['run_id']


def _require_delete_receipt(calls, cursor, once):
    base.require(not any(call['rpc_index'] < cursor for call in calls),
                 'automation.delete issued a request before its trusted confirmation click')
    base.require(len(calls) == 1, 'automation confirmation must send exactly one delete request')
    call = calls[0]
    params, result = call.get('params'), call.get('result')
    scope = {'session_id': once['session_id'], 'id': once['id']}
    base.require(call.get('method') == _DELETE and call.get('http') == 200
                 and call.get('error') is None and not call.get('transportError')
                 and params == {**scope, 'expected_revision': once['revision'], 'confirm': True}
                 and type(params['expected_revision']) is int and params['confirm'] is True
                 and isinstance(result, dict) and all(result.get(k) == v for k, v in scope.items())
                 and type(result.get('revision')) is int and result['revision'] == once['revision'] + 1
                 and result.get('deleted') is True and result.get('enabled') is False
                 and 'next_due_at' in result and result['next_due_at'] is None,
                 'automation.delete requires a successful CAS tombstone for the selected one-shot')
    return call


def _delete_completed_automation(ui, api, sid, first, periodic, once_run):
    before = _stored_definitions(api, sid)
    base.require(first != periodic and before.keys() == {first, periodic},
                 'independent delete baseline must contain exactly the one-shot and periodic definitions')
    once, survivor = before[first], before[periodic]
    base.require(once['title'] == '<img src=x> once' and once['enabled'] is False
                 and once['next_due_at'] is None and once['interval_seconds'] is None
                 and survivor['title'] == 'periodic edited' and survivor['enabled'] is False
                 and survivor['interval_seconds'] == 60, 'automation delete baseline definitions were not reconciled')
    periodic_run = _stored_completed_run(api, sid, periodic)
    selector = _card(first) + ' button:nth-child(4)'
    base.require(not archive_calls(ui, _DELETE), 'automation.delete was sent before opening the confirmation')
    cancel_cursor = ui.click_with_native_confirmation(selector, accept=False, expected_text=_DELETE_WARNING,
                                                     trusted_cursor=True)
    base.require(_stored_definitions(api, sid) == before and not archive_calls(ui, _DELETE),
                 'automation delete cancellation changed stored definitions or issued a delete request')
    ui.check('automation delete cancellation preserves both schedules',
             f'document.querySelector({json.dumps(selector)})?.matches(":enabled")'
             f'&&!!document.querySelector({json.dumps(_card(periodic))})'
             '&&document.querySelector("#automations-list").children.length===2')
    cursor = ui.click_with_native_confirmation(selector, accept=True, expected_text=_DELETE_WARNING,
                                              trusted_cursor=True)

    def replies():
        calls = archive_calls(ui, _DELETE)
        return calls if any('http' in call or call.get('transportError') for call in calls) else None

    calls = base.wait_for('automation.delete reply', replies)
    receipt = _require_delete_receipt(calls, cursor, once)
    base.require(_stored_definitions(api, sid) == {periodic: survivor},
                 'independent automation.list did not retain only the unchanged periodic definition')
    history_run = _stored_completed_run(api, sid, first)
    base.require(history_run == once_run, 'deleted one-shot lost its original completed run receipt')
    ui.check('delete hides definition and preserves other schedule', """((id) => {
      const list=document.querySelector('#automations-list'),card=list.firstElementChild;
      return list.children.length===1 && card?.dataset.automationId===id
        && card.querySelector('strong')?.textContent==='periodic edited'
        && card.querySelector('button:nth-child(2)')?.textContent==='恢复'
        && !document.querySelector('#automation-save').disabled;
    })""" + f'({json.dumps(periodic)})')
    _completed_run(ui, 'periodic has exactly one catch-up receipt', sid, periodic, periodic_run)
    base.require(archive_calls(ui, _DELETE) == calls, 'automation.delete issued an additional request after confirmation')
    return {'cancel_rpc_cursor': cancel_cursor, 'cancel_delete_requests': 0, 'rpc_cursor': cursor,
            'rpc_index': receipt['rpc_index'], 'rpc_id': receipt['id'], 'delete_requests': 1,
            'revision_before': once['revision'], 'revision_after': receipt['result']['revision'],
            'deleted_history_run_id': history_run, 'periodic_run_id': periodic_run}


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
    ui.check('one-shot model result persisted', "document.querySelector('#transcript-list').textContent.includes('Automation browser result 1') && document.querySelector('#run-active').textContent==='—'")

    once_run = _completed_run(ui, 'one-shot result is completed', sid, first)
    ui.check('automation title is safe text', "!document.querySelector('#automations-list img') && document.querySelector('#automations-list').textContent.includes('<img src=x>')")
    base.require(fixture.count == 1, 'one-shot did not execute exactly once before reload')
    reload_selected_session(ui, ui.js('return location.href;'), sid, observe)
    ui.panel('#automations-panel')
    call = _explicit_read(ui, '#automations-refresh', 'automation.list')
    ui.check('reload restores selected session', """((call,sid,id) => {
      const rows=call?.result?.automations,row=rows?.[0],cards=document.querySelectorAll('#automations-list li'),card=cards[0];
      return call?.http===200 && !call.error && call.params?.session_id===sid && call.result?.session_id===sid
        && rows?.length===1 && row?.session_id===sid && row.id===id && row.title==='<img src=x> once'
        && row.enabled===false && row.next_due_at===null && row.interval_seconds===null
        && cards.length===1 && card.dataset.automationId===id && card.querySelector('strong')?.textContent===row.title
        && card.textContent.includes('已暂停/结束 · 无后续计划') && card.textContent.includes('一次性');
    })""" + f'({call},{json.dumps(sid)},{json.dumps(first)})')
    _completed_run(ui, 'reload reconciles one-shot without reexecution', sid, first, once_run)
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
    card2 = _card(periodic)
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
    deletion = _delete_completed_automation(ui, Api(endpoint, token), sid, first, periodic, once_run)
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
    delete_calls = archive_calls(ui, _DELETE)
    base.require([(call['rpc_index'], call['id']) for call in delete_calls] == [(deletion['rpc_index'], deletion['rpc_id'])],
                 'automation.delete changed after the periodic readback')
    report['automations'] = {'session_id': sid, 'once_id': first, 'once_run_id': once_run,
                             'periodic_id': periodic, 'model_requests': fixture.count, 'narrow_size': narrow_size,
                             'crud': True, 'page_reload': True, 'missed_periods_coalesced': True,
                             'delete': deletion}
