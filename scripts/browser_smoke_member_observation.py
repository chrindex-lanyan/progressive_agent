"""Isolated Firefox + real Core acceptance for read-only team member observation."""
import json
from uuid import uuid4

import browser_smoke as base
from browser_smoke_api import Api
from browser_smoke_session_controls import reload_session_document


def member_observation_reply(n, body):
    messages = body.get('messages', [])
    last = messages[-1] if messages else {}
    expected = f'TO-01 fixture input {n}'
    base.require(n <= 8 and last.get('role') == 'user' and last.get('content') == expected
                 and bool(body.get('tools')) == (n in (4, 8)), 'unexpected model call in member observation fixture')
    if n == 8:
        return n, {'role': 'assistant', 'content': 'SYNTHETIC_FAILURE_BODY_NOT_FOR_OBSERVER'}, 'length'
    # Enough persisted text for a second page without dozens of model calls.
    content = f'TO-01 fixture answer {n}\n' + ('local data ' * 3100 if n < 5 else 'second member')
    return n, {'role': 'assistant', 'content': content}, 'stop'


def exercise_member_observation(ui, endpoint, token, report, observe, fixture):
    report['stage'] = 'member observation: login and fixture preparation'
    report['boundaries'] = {'provider': 'loopback', 'real_provider_calls': 0}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    # Capture the actual connection when the app attaches its receiver. The
    # observer still sees genuine Core frames; this only lets the fixture close
    # its own socket to exercise the production reconnect path.
    base.require(ui.js("""
      const page=window.wrappedJSObject||window, proto=page.WebSocket.prototype;
      const handler=Object.getOwnPropertyDescriptor(proto,'onmessage');
      if(!handler?.set||!handler?.configurable)return false;
      Object.defineProperty(proto,'onmessage',{...handler,set(value){
        window.__memberObserverFixtureSocket=this;
        return handler.set.call(this,value);
      }});
      return true;
    """), 'isolated fixture can capture the WebSocket to close it')
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('operator member observation capability', "!document.querySelector('#app-view').hidden && "
             "(window.smokeObservations.rpc.findLast(x=>x.method==='system.info'&&x.result)?.result.capabilities||[]).includes('team.member.observe')")
    api = Api(endpoint, token)
    session = api.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'Member observation parent'})['id']
    second = api.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'Unrelated parent'})['id']
    common = {'session_id': session}
    members = [api.rpc('team.member.create', dict(common, name=name, context='Synthetic member.'))['id']
               for name in ['Observer A', 'Observer B']]
    for n in range(1, 6):
        member = members[0 if n < 5 else 1]
        api.rpc('team.member.invoke', dict(common, member_id=member, input=f'TO-01 fixture input {n}', tools=n == 4))
    with fixture.lock:
        base.require(fixture.count == 5 and fixture.errors == 0 and fixture.rejected == 0, 'fixture invokes did not complete')
    latest = api.rpc('team.member.observe', dict(common, member_id=members[0]))
    cursor = latest['history']['before_message_id']
    base.require(cursor and len(latest['runs']) == 4 and latest['runs'][0]['status'] == 'completed'
                 and any(message['truncated'] for message in latest['history']['messages']),
                 'real member observation did not supply run evidence and a clipped, pageable history')
    step_run = latest['runs'][0]
    base.require(step_run['step_usage'] == {'prepared': 1, 'reported': 0}
                 and step_run['usage_tokens'] is None and step_run['dispatch_attempt'] is None
                 and all(run['step_usage'] is None for run in latest['runs'][1:]),
                 'tool-step coverage or missing single-turn evidence is incorrect')
    api.rpc('team.member.observe', {'session_id': second, 'member_id': members[0]}, denied=True)
    api.rpc('team.member.observe', dict(common, member_id=members[1], run_id=step_run['run_id']), denied=True)
    api.rpc('team.member.observe', {'session_id': second, 'member_id': members[0], 'run_id': step_run['run_id']}, denied=True)
    api.rpc('team.member.observe', dict(common, member_id=members[1], before_message_id=cursor), denied=True)

    report['stage'] = 'member observation: switch, page, and return'
    ui.click('#refresh-sessions-btn')
    parent = f'#session-list .session-item[data-session-id="{session}"]'
    ui.check('parent loaded', f'!!document.querySelector({json.dumps(parent)})')
    ui.click(parent)
    ui.check('parent selected and composer ready', 'document.querySelector("#session-list .is-selected")?.dataset.sessionId===' + json.dumps(session)
             + ' && !document.querySelector("#composer-input").disabled')
    ui.type('#composer-input', 'Unsent parent draft')
    ui.panel('#session-team-panel')
    entry = f'.team-member-observe[data-member-id="{members[0]}"]'
    ui.check('registered member has observe entry', f'!!document.querySelector({json.dumps(entry)})')
    ui.click(entry)
    ui.check('latest history, clipping and scoped metrics arrive', "(() => {const q=id=>document.querySelector(id);"
             "const h=q('#team-observer-history');return !!q('#team-member-observer[open]')"
             " && h?.textContent.includes('TO-01 fixture answer 4') && !h.textContent.includes('TO-01 fixture answer 5')"
             " && h.textContent.includes('正文已截断') && q('#team-observer-runs')?.children.length===4"
             " && q('#team-observer-runs').firstElementChild.textContent.includes('0/1（0%）')"
             " && q('#team-observer-runs').textContent.includes('逐步用量记录不可得')"
             " && q('#team-observer-runs').textContent.includes('末次结算总 token 未报告')"
             " && q('#team-observer-older')?.getAttribute('aria-disabled')==='false';})()")
    ui.click('.team-observer-run-steps')
    ui.check('recorded tool-run step exposes status and explicit missing provider total',
             "(() => {const steps=document.querySelector('#team-observer-steps');return !steps.hidden"
             " && steps.textContent.includes('步骤 1 · 已收到回复') && steps.textContent.includes('回执未报告总 token')"
             " && steps.textContent.includes('本页已报总 token 小计 不可得（0/1 步有报告）')"
             " && /准备至回执 [0-9]+ ms/.test(steps.textContent)"
             " && !steps.textContent.includes('fixture input') && !steps.textContent.includes('fixture answer')"
             " && document.querySelectorAll('.team-observer-run-steps').length===1;})()")
    ui.click('#team-observer-older')
    ui.check('older history replaces the page', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 1')"
             " && !document.querySelector('#team-observer-history').textContent.includes('TO-01 fixture answer 4')")
    older_link = ui.js('return location.href')
    base.require(older_link.endswith(f'#session={session}&member={members[0]}&before={cursor}'),
                 'older page link must identify the parent, selected member and its position')
    ui.click('#team-observer-latest')
    ui.check('return to latest page', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 4')")
    ui.select('#team-observer-member', members[1])
    ui.check('member switch isolates histories', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 5')"
             " && !document.querySelector('#team-observer-history').textContent.includes('TO-01 fixture answer 4')")
    ui.check('previous member step detail is cleared on switch',
             "document.querySelector('#team-observer-steps').hidden && !document.querySelector('#team-observer-steps').textContent")
    report['stage'] = 'member observation: live refresh and WebSocket reconnect'
    def invoke(n, member):
        return api.rpc('team.member.invoke', dict(common, member_id=member, input=f'TO-01 fixture input {n}'))['run']['id']

    run = invoke(6, members[1])
    ui.check('durably committed run start and completion reached the browser', "(() => {const seen=window.smokeObservations.teamActivity"
             ".filter(x=>x.run_id===" + json.dumps(run) + " && x.member_id===" + json.dumps(members[1]) + ");"
             "return seen.some(x=>x.kind==='run'&&x.status==='running')&&seen.some(x=>x.status==='completed');})()")
    ui.check('the selected latest page refreshes without a manual read', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 6')")
    ui.select('#team-observer-member', members[0])
    ui.check('first member latest is restored', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 4')")
    ui.click('#team-observer-older')
    ui.check('older member page opens before a new activity', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 1')")
    invoke(7, members[0])
    ui.check('older page stays put and receives an update hint', "document.querySelector('#team-observer-freshness')?.textContent.includes('有新活动')"
             " && document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 1')"
             " && !document.querySelector('#team-observer-history').textContent.includes('TO-01 fixture answer 7')")
    base.require(ui.js("""
      const socket=window.__memberObserverFixtureSocket;
      if(socket?.readyState!==1)return false;
      window.__memberObserverOldSocket=socket;socket.close(4000,'isolated fixture');return true;
    """), 'exercise a disconnect on the fixture socket')
    ui.check('notification disconnect names the channel and clears the selected observer data', "!!document.querySelector('#team-member-observer[open]')"
             " && document.querySelector('#team-observer-freshness')?.textContent.includes('连接待确认')"
             " && document.querySelector('#connection-status')?.textContent.includes('实时通知已断开')"
             " && document.querySelector('#connection-status')?.textContent.includes('尝试定期读取')"
             " && !document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 1')")
    ui.check('a new connection re-reads the same older page and preserves the hint', "window.__memberObserverFixtureSocket!==window.__memberObserverOldSocket"
             " && window.__memberObserverFixtureSocket?.readyState===1"
             " && document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 1')"
             " && document.querySelector('#team-observer-freshness')?.textContent.includes('有新活动')"
             " && document.querySelector('#team-observer-member')?.value===" + json.dumps(members[0]))
    ui.click('#team-observer-newer')
    ui.check('newer page reads the new durable page and clears the hint', "document.querySelector('#team-observer-history')?.textContent.includes('TO-01 fixture answer 7')"
             " && document.querySelector('#team-observer-freshness')?.hidden")
    ui.driver.set_window_rect(width=410, height=850)
    ui.check('observer is readable at narrow width and contains no composer', "(() => {const d=document.querySelector('#team-member-observer[open]');"
             "return d?.clientWidth>0&&d.scrollWidth<=d.clientWidth+2&&!d.querySelector('textarea,[contenteditable=true],form[action]');})()")
    ui.click('#team-observer-close')
    ui.check('return keeps parent identity and unsent draft', "!document.querySelector('#team-member-observer[open]')"
             " && document.querySelector('#composer-input')?.value==='Unsent parent draft'"
             " && document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(session))
    ui.driver.navigate(older_link)
    reload_session_document(ui)
    ui.check('reloading the member link restores its parent, member and older page',
             "location.href === " + json.dumps(older_link)
             + " && !!document.querySelector('#team-member-observer[open]')"
             + " && document.querySelector('#team-observer-member').value === " + json.dumps(members[0])
             + " && document.querySelector('#team-observer-newer').getAttribute('aria-disabled') === 'true'"
             + " && document.querySelector('#team-observer-latest').getAttribute('aria-disabled') === 'false'"
             + " && document.querySelector('#session-list .is-selected')?.dataset.sessionId === " + json.dumps(session)
             + " && document.querySelector('#team-observer-history').textContent.includes('TO-01 fixture answer 1')")
    ui.click('#team-observer-close')
    ui.check('closing restored observation returns to the parent URL', 'location.hash === ' + json.dumps(f'#session={session}'))
    with fixture.lock:
        base.require(fixture.count == 7 and fixture.errors == 0 and fixture.rejected == 0,
                     'opening, refreshing or switching observer started execution')
    # An explicit provider failure records both its terminal run and its failed step.
    status, reply = api.post('/rpc', {'jsonrpc':'2.0', 'id':'failure-evidence', 'method':'team.member.invoke',
                                'params':dict(common, member_id=members[0], input='TO-01 fixture input 8', tools=True)})
    error = (reply or {}).get('error', {}).get('data', {})
    base.require(status == 200 and error.get('code') == 'output_length' and error.get('outcome') == 'failed',
                 'fixture did not return the expected recorded provider failure')
    failed_id = error['invocation_id']
    detail = api.rpc('team.member.observe', dict(common, member_id=members[0], run_id=failed_id))
    failure = detail['steps'][0]['failure']
    base.require(detail['record']['completion_id'] == error['completion_id'] and
                 detail['record']['failure']['record_id'] == failed_id and failure['code'] == 'output_length' and
                 'SYNTHETIC_FAILURE_BODY_NOT_FOR_OBSERVER' not in json.dumps(detail),
                 'failed step or terminal run did not match the invocation')
    ui.panel('#session-team-panel')
    ui.click(entry)
    button = '.team-observer-run-steps[data-run="' + failed_id + '"]'
    ui.check('the failed invocation is available from the recent member runs',
             'document.querySelector(' + json.dumps(button) + ')?.textContent==="查看失败记录"')
    ui.click(button)
    ui.check('the failure opens its recorded completion and step without provider content',
             "(()=>{const t=document.querySelector('#team-observer-steps')?.textContent??'';"
             + 'return ' + json.dumps([failed_id, error['completion_id'], failure['record_id'], 'output_length', '步骤回执'])
             + ".every(v=>t.includes(v)) && !t.includes('SYNTHETIC_FAILURE_BODY_NOT_FOR_OBSERVER');})()")
    with fixture.lock:
        base.require(fixture.count == 8 and fixture.errors == 0 and fixture.rejected == 0,
                     'reading failure evidence caused an extra model call')
    report['member_observation'] = {'switch_preserved_parent': True, 'scoped_cursor_rejected': True,
                                    'older_page_checked': True, 'fixture_invocations': 8, 'failure_record_checked': True,
                                    'step_usage_checked': True, 'run_steps_checked': True, 'live_refresh_checked': True, 'reconnect_checked': True, 'deep_link_reload_checked': True,
                                    'model_calls_caused_by_observation': 0}
