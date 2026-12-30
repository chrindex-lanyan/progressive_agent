"""Focused Firefox scenarios; all writes go through the production controls."""

from __future__ import annotations

import json
import threading
from collections.abc import Callable
from hashlib import sha256
from pathlib import Path
from typing import TYPE_CHECKING, Any
from uuid import uuid4

import browser_smoke as base
from browser_smoke_viewport import capture_viewport_target, narrow_viewport

if TYPE_CHECKING:
    from browser_smoke_browser import Browser
    from browser_smoke_api import Api


GOAL_MODE = 'PA_SMOKE_SESSION_GOAL'
THINKING_MODE = 'PA_SMOKE_SESSION_THINKING'


def login_and_create(ui, endpoint, token, observe, title):
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('fixture login ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', title)
    ui.click('#create-session-btn')
    ui.check('new session is open', f"document.querySelector('#chat-title').textContent==={json.dumps(title)}")
    return ui.check('observed session identity', "window.smokeObservations.rpc.find(x=>x.method==='session.state'&&x.result)?.params.session_id")


def mock_replies(fixture, expected, first_release=None, first_entered=None):
    """Keep the existing loopback HTTP/SSE transport and counters."""
    def reply(body):
        with fixture.lock:
            n = fixture.count + 1
            base.require(n <= len(expected), 'unexpected extra session control model request')
            marker, effort = expected[n - 1]
            base.require(body['model'] == 'browser-fixture', 'unexpected fixture model')
            base.require(body.get('reasoning_effort') == effort, 'unexpected request thinking effort')
            latest = body['messages'][-1]
            base.require(latest['role'] == 'user' and isinstance(latest['content'], str)
                         and all(text in latest['content'] for text in marker), 'unexpected user input or goal notice')
            fixture.count = n
        if n == 1 and first_entered is not None:
            first_entered.set()
        if n == 1 and first_release is not None:
            base.require(first_release.wait(20), 'fixture did not release the held model request')
        delta = {'role': 'assistant', 'content': f'Session controls fixture reply {n}.'}
        if effort is not None:
            # DeepSeek thinking requires reasoning content in tool-enabled history.
            delta['reasoning_content'] = 'Synthetic fixture reasoning.'
        return n, delta, 'stop'

    fixture.reply = reply


def assert_model_calls(fixture, count):
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.rejected, fixture.errors) == (count, count, 0, 0),
                     'loopback model request totals differ')


def wait_idle(ui, reply):
    ui.check('durable fixture reply ' + str(reply),
             f"document.querySelector('#transcript-list').textContent.includes('Session controls fixture reply {reply}.')"
             " && document.querySelector('#run-active').textContent==='—'")


def replace(ui, selector, value):
    from marionette_driver.by import By
    ui.click(selector)
    ui.driver.find_element(By.CSS_SELECTOR, selector).clear()
    ui.type(selector, value)
    ui.check('field replaced: ' + selector,
             f'document.querySelector({json.dumps(selector)}).value === {json.dumps(value)}')


def open_goal(ui):
    ui.panel('#goal-panel')
    ui.check('goal opens as a first-level session tab', """(() => {
      const tab=document.querySelector('#inspector-nav-goal-panel');
      return tab?.getAttribute('role')==='tab' && tab.getAttribute('aria-selected')==='true'
        && tab.getAttribute('aria-controls')==='goal-panel'
        && document.querySelector('#goal-panel').getClientRects().length>0
        && !document.querySelector('#goal-dialog');
    })()""")


def goal_text(ui, field, value, label):
    ui.check(label, f"document.querySelector('#goal-{field}').textContent === {json.dumps(value)}")


def exercise_goal(ui, endpoint, token, fixture, report, observe):
    release = threading.Event()
    mock_replies(fixture, [(('Original goal', 'continuation round 1 of 2'), None),
                           (('Local draft', 'continuation round 2 of 2'), None)], release)
    session = login_and_create(ui, endpoint, token, observe, 'Session goal fixture')
    open_goal(ui)
    ui.check('new session has no goal', "!document.querySelector('#goal-empty').hidden")
    ui.click('#goal-new')
    ui.type('#goal-objective', 'Original goal')
    ui.type('#goal-rounds', '2')
    try:
        ui.click('#goal-save')
        goal_text(ui, 'armed', '自动续轮已启用', 'create arms goal')
        base.wait_for('first goal round reached loopback', lambda: fixture.count == 1)
        ui.click('#goal-refresh')
        goal_text(ui, 'used', '1 / 2', 'latest revision includes admitted goal round')
        ui.click('#goal-pause')
        goal_text(ui, 'phase', '已暂停', 'pause prevents another round')
        goal_text(ui, 'armed', '自动续轮未启用', 'pause disarms the goal')
    finally:
        release.set()
    wait_idle(ui, 1)
    assert_model_calls(fixture, 1)

    ui.click('#goal-edit')
    replace(ui, '#goal-objective', 'Local draft')
    first = ui.driver.current_window_handle
    ui.js("window.open(arguments[0], '_blank');", endpoint + '#session=' + session)
    base.wait_for('open second goal tab', lambda: len(ui.driver.window_handles) == 2)
    peer = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(peer)
    ui.check('peer opens same session', "document.querySelector('#chat-title').textContent==='Session goal fixture'")
    observe(ui)
    open_goal(ui)
    ui.click('#goal-edit')
    replace(ui, '#goal-rounds', '3')
    ui.click('#goal-save')
    goal_text(ui, 'used', '1 / 3', 'peer saved newer cap')
    peer_revision = ui.check('peer saved exactly once', """(() => {
      const writes=smokeObservations.rpc.filter(x=>x.method==='session.goal.update');
      return writes.length===1 && writes[0].params.action==='edit' && writes[0].result?.goal?.revision;
    })()""")
    ui.driver.close()
    ui.driver.switch_to_window(first)
    ui.click('#goal-refresh')
    ui.check('stale draft survives but cannot be saved', "document.querySelector('#goal-objective').value==='Local draft'"
             " && document.querySelector('#goal-save').disabled && !document.querySelector('#goal-rebase').hidden"
             " && smokeObservations.rpc.filter(x=>x.method==='session.goal.update').length===1")
    ui.click('#goal-rebase')
    ui.check('explicit rebase preserves local text and takes peer cap', "document.querySelector('#goal-objective').value==='Local draft'"
             " && document.querySelector('#goal-rounds').value==='3'")
    # Use the peer cap as evidence, then cap this run at the next round.
    replace(ui, '#goal-rounds', '2')
    ui.click('#goal-save')
    goal_text(ui, 'body', 'Local draft', 'rebased goal saved')
    assert_model_calls(fixture, 1)
    ui.click('#goal-resume')
    goal_text(ui, 'phase', '轮次已用完', 'start runs through the exact goal cap')
    goal_text(ui, 'used', '2 / 2', 'exact round count persisted')
    ui.close_inspector()
    wait_idle(ui, 2)
    assert_model_calls(fixture, 2)
    ui.check('goal actions used latest revision once and never submitted chat', """(() => {
      const rpc=smokeObservations.rpc;
      const writes=rpc.filter(x=>x.method==='session.goal.update');
      return writes.map(x=>x.params.action).join(',')==='pause,edit,resume'
        && writes.every(x=>x.result) && writes[1].params.revision===%d
        && writes[2].params.revision===writes[1].result.goal.revision
        && !rpc.some(x=>x.method==='session.submit'||x.method==='session.resume');
    })()""" % peer_revision)
    report['session_goal'] = {'peer_rebase': True, 'exact_loopback_rounds': 2}


def edit_catalog(ui, initial):
    model = '#settings-providers .settings-provider .settings-model'
    ui.menu_click('#settings-btn')
    ui.click('#settings-tab-provider')
    ui.check('only the isolated provider model is editable', f"document.querySelectorAll({json.dumps(model)}).length===1")
    toggle = '#settings-providers .settings-provider-toggle'
    if ui.js("return document.querySelector(arguments[0]).getAttribute('aria-expanded')==='false';", toggle):
        ui.click(toggle)
    # Model cards are collapsed by default; open them before real clicks land.
    ui.js("""for(const t of document.querySelectorAll('#settings-providers .settings-model-toggle[aria-expanded="false"]'))t.click();
      return true;""")
    if initial and not ui.js('return document.querySelector(arguments[0]).checked;', model + ' [id$="-thinking"]'):
        ui.click(model + ' [id$="-thinking"]')
    if initial:
        for effort in ['none', 'max']:
            remove = model + f' button[id$="-remove-{effort}"]'
            if ui.js('return !!document.querySelector(arguments[0]);', remove):
                ui.click(remove)
        for effort in ['low', 'high']:
            preset = model + ' select[id$="-reasoning-preset"]'
            if ui.js('return !!document.querySelector(arguments[0]);', preset + f' option[value="{effort}"]'):
                ui.select(preset, effort)
                ui.click(model + ' button[id$="-reasoning-add-preset"]')
        ui.select(model + ' select[id$="-default_thinking_level"]', 'low')
    else:
        ui.click(model + ' button[id$="-remove-high"]')
    ui.click('#settings-save')
    ui.check('catalog saved and re-read through Settings', "document.querySelector('#settings-status').classList.contains('is-ok')"
             " && document.querySelector('#settings-status').textContent.includes('已重新读取服务端目录')")
    ui.click('#settings-close')


def thinking_value(ui, level, text):
    ui.check('persisted thinking ' + (level or 'inherit') + ': ' + text,
             f"document.querySelector('#thinking-level').value==={json.dumps(level)}"
             f" && document.querySelector('#thinking-effective').textContent.includes({json.dumps(text)})"
             " && document.querySelector('#thinking-save-btn').disabled")


def save_thinking(ui, level, text):
    ui.select('#thinking-level', level)
    ui.click('#thinking-save-btn')
    thinking_value(ui, level, text)


def submit(ui, message, n):
    ui.type('#composer-input', message)
    ui.click('#send-btn')
    wait_idle(ui, n)


def exercise_field_help(ui):
    from marionette_driver.by import By
    from marionette_driver.keys import Keys
    from marionette_driver.marionette import Actions

    ui.menu_click('#settings-btn')
    ui.click('#settings-tab-runtime')
    trigger = '#settings-runtime-context-budget-help-trigger'
    panel = '#settings-runtime-context-budget-help'
    ui.check('secondary budget explanation starts collapsed',
             f"document.querySelector('{panel}').hidden===true")
    element = ui.driver.find_element(By.CSS_SELECTOR, trigger)
    Actions(ui.driver).sequence('pointer', 'field-help', {'pointerType': 'mouse'}).pointer_move(0, 0, origin=element).perform()
    ui.check('hover shows the Chinese budget explanation', f"""(() => {{
      const panel=document.querySelector('{panel}'), rect=panel.getBoundingClientRect();
      return !panel.hidden && panel.textContent.includes('输入窗口') && rect.left>=0 && rect.right<=innerWidth
        && document.querySelector('{trigger}').getAttribute('aria-expanded')==='true';
    }})()""")
    ui.click(trigger)
    element.send_keys(Keys.ESCAPE)
    ui.check('Escape dismisses the explanation without closing settings',
             f"document.querySelector('{panel}').hidden && document.querySelector('#settings-dialog').open")
    ui.click('#settings-tab-tools')
    ui.check('executor exposure warning stays visible without opening help',
             "document.querySelector('#settings-tools-exposure-note').getClientRects().length>0")
    ui.click('#settings-close')


def exercise_thinking(ui, endpoint, token, fixture, report, observe):
    first_release, first_entered = threading.Event(), threading.Event()
    mock_replies(fixture, [(('First thinking input',), 'high'), (('Inherited thinking input',), 'low')],
                 first_release=first_release, first_entered=first_entered)
    reply = fixture.reply
    def with_preview(body):
        index, delta, stop = reply(body)
        names = {tool['function']['name'] for tool in body.get('tools', [])}
        base.require(('team_member_create' in names) == (index == 2),
                     'the team tool must appear only after the live settings save')
        if index == 2:
            delta['content'] += '\n\n## 轻量预览\n\n- 基础列表\n\n| 格式 | 结果 |\n| --- | --- |\n| 文本 | OK |\n\n'
            for language, snippet in [('json', '{"value": true}'), ('sh', 'if true; then echo "text"; fi # note'),
                                      ('bash', 'export A="text"'), ('bat', 'REM note\nSET A=text'),
                                      ('powershell', 'if ($true) { Write-Host "text" } # note'), ('python', 'def sample():\n  return "text" # note')]:
                delta['content'] += f'```{language}\n{snippet}\n```\n\n'
            delta['content'] += '[禁止链接](javascript:alert(1))\n<script>window.previewInjected=true</script>'
        return index, delta, stop
    fixture.reply = with_preview
    login_and_create(ui, endpoint, token, observe, 'Session thinking fixture')
    exercise_field_help(ui)
    edit_catalog(ui, initial=True)
    ui.panel('#model-panel')
    thinking_value(ui, '', '当前生效：低 · 继承模型默认')
    save_thinking(ui, 'high', '当前生效：高 · 已保存覆盖：高')
    ui.type('#composer-input', 'First thinking input')
    ui.click('#send-btn')
    try:
        base.require(first_entered.wait(10), 'the first fixture request did not reach HTTP')
        ui.check('model and thinking settings remain editable during the held request', """(() => {
          return document.querySelector('#run-active').textContent!=='—'
            && !document.querySelector('#model-provider').disabled
            && !document.querySelector('#thinking-level').disabled;
        })()""")
        save_thinking(ui, '', '后续步骤配置：低 · 继承模型默认')
        ui.panel('#session-team-panel')
        ui.check('team switch is enabled while the first HTTP request is still held',
                 "document.querySelector('#run-active').textContent!=='—'"
                 " && !document.querySelector('#settings-team-mode').checked"
                 " && !document.querySelector('#settings-team-mode').disabled")
        ui.click('#settings-team-mode')
        ui.check('team mode was persisted without changing the held request', """(() => {
          return document.querySelector('#settings-team-mode').checked
            && smokeObservations.rpc.some(x=>x.method==='team.mode.set'&&x.result?.enabled===true
               && x.result?.notice_queued===false);
        })()""")
    finally:
        first_release.set()
    wait_idle(ui, 1)
    ui.panel('#model-panel')
    thinking_value(ui, '', '当前生效：低 · 继承模型默认')
    save_thinking(ui, 'high', '当前生效：高 · 已保存覆盖：高')
    edit_catalog(ui, initial=False)
    ui.click('#thinking-read-btn')
    ui.check('removed level remains visible as invalid until explicitly cleared', """(() => {
      const s=document.querySelector('#thinking-level');
      return s.value==='high' && s.selectedOptions[0].disabled && !s.disabled
        && document.querySelector('#thinking-note').textContent.includes('已保存挡位不再可用');
    })()""")
    save_thinking(ui, '', '当前生效：低 · 继承模型默认')
    ui.click('#thinking-read-btn')
    ui.check('read-back removed the invalid option', "!document.querySelector('#thinking-level option[value=high]')"
             " && document.querySelector('#thinking-status').textContent.includes('已重读会话挡位')")
    submit(ui, 'Inherited thinking input', 2)
    ui.check('Markdown lists and tables plus six code fences render safely', """(() => {
      const root=document.querySelector('#transcript-list');
      const code=[...root.querySelectorAll('.markdown pre code')];
      return root.querySelector('.markdown h5')?.textContent==='轻量预览'&&root.querySelector('.markdown li')?.textContent==='基础列表'
        && root.querySelector('.markdown td')?.textContent==='文本'&&code.length===6
        && code.every(block=>block.querySelector('.code-keyword')&&block.querySelector('.code-string,.code-comment'))
        && !root.querySelector('script, a[href^="javascript:"]')&&!window.previewInjected
        && root.textContent.includes('<script>window.previewInjected=true</script>');
    })()""")
    assert_model_calls(fixture, 2)
    ui.check('only explicit saves wrote thinking and advanced the revision', """(() => {
      const writes=smokeObservations.rpc.filter(x=>x.method==='session.thinking.set');
      return JSON.stringify(writes.map(x=>x.params.level))==='["high",null,"high",null]'
        && writes.every((x,i)=>x.result && (!i||x.params.expected_revision>writes[i-1].params.expected_revision));
    })()""")
    report['session_thinking'] = {'catalog_invalidated_then_cleared': True, 'exact_loopback_turns': 2,
                                  'saved_thinking_and_team_with_request_in_flight': True}


APPROVAL_DOCK_MODE = 'PA_SMOKE_APPROVAL_DOCK'


def exercise_approval_dock(ui, endpoint, token, workspace, fixture, report, observe, output):
    target = workspace / 'browser-approval-dock.txt'
    prompt = '请在测试工作区写入一份样例。'
    reply_text = '样例已写入。'

    def reply(body):
        with fixture.lock:
            fixture.count += 1
            n = fixture.count
        messages = body['messages']
        base.require(n in (1, 2) and body['model'] == 'browser-fixture', 'unexpected approval fixture request')
        base.require('Reply in the language of the user' in messages[0]['content'], 'language guidance absent on the wire')
        if n == 1:
            base.require(messages[-1]['role'] == 'user' and messages[-1]['content'].endswith(prompt),
                         'approval fixture did not preserve user input')
            call = {'index': 0, 'id': 'approval-dock-write', 'type': 'function', 'function': {
                'name': 'file_write', 'arguments': json.dumps({'path': target.name, 'content': 'sample', 'create_new': True,
                                                            'description': '写入样例文件'})}}
            return n, {'role': 'assistant', 'tool_calls': [call]}, 'tool_calls'
        base.require(any(m.get('role') == 'tool' and m.get('tool_call_id') == 'approval-dock-write'
                         and json.loads(m['content']).get('status') == 'completed' for m in messages),
                     'the second request did not see the approved write')
        return n, {'role': 'assistant', 'content': reply_text}, 'stop'

    fixture.reply = reply
    from browser_smoke_api import Api
    session_id = login_and_create(ui, endpoint, token, observe, '底部审批夹具')
    ui.check('topbar navigation and menu are equal compact icon buttons', """(() => {
        const nav=document.querySelector('#sidebar-toggle'), menu=document.querySelector('#app-menu-btn');
        const brand=document.querySelector('.topbar .brand-mark');
        const a=nav.getBoundingClientRect(), b=menu.getBoundingClientRect();
        return !nav.textContent.includes('导航') && nav.title==='收起工作区导航'
          && Math.abs(a.width-34)<=1 && Math.abs(a.height-34)<=1
          && Math.abs(a.width-b.width)<=1 && Math.abs(a.height-b.height)<=1
          && a.left<brand.getBoundingClientRect().left;
    })()""")
    api = Api(endpoint, token)
    scope = {'session_id': session_id}
    config = api.rpc('session.configuration', scope)
    base.require(config['permission_mode'] == 'workspace-write', 'approval dock fixture did not start in workspace-write')
    updated = api.rpc('session.permission.set', {
        **scope, 'operation_id': str(uuid4()), 'expected_revision': config['revision'], 'mode': 'read-only',
    })
    base.require(updated['permission_mode'] == 'read-only', 'approval dock fixture could not set read-only')
    ui.js("""
       const page=window.wrappedJSObject||window;
       document.querySelector('#composer-form').addEventListener('submit',()=>{
         page.__localSendImmediate=!!document.querySelector('#operation-feedback [data-stage=sending] .operation-spinner')
          && document.querySelector('#operation-feedback').textContent.includes('请在测试工作区写入一份样例。')
          && !document.querySelector('#transcript-list').textContent.includes('请在测试工作区写入一份样例。');
       },{once:true});
    """)
    ui.type('#composer-input', prompt)
    ui.click('#send-btn')
    ui.check('local input appears in the same event before transport can settle', 'window.__localSendImmediate===true')
    ui.check('session header follows live waiting-approval state', "/ · 等待审批$/.test(document.querySelector('#chat-meta').textContent)")
    ui.check('pending approval explains why automatic evaluation was not attempted', """(() => {
        const dock=document.querySelector('#pending-approval-dock');
        return !dock.hidden && dock.textContent.includes('当前会话权限模式要求人工审批')
          && dock.querySelector('button[data-decision="allow"]')?.disabled===true
          && dock.querySelector('button[data-decision="deny"]')?.disabled===false;
    })()""")
    ui.check('approval polling has not fetched exact details or the legacy list',
             "!window.smokeObservations.rpc.some(row=>['approval.inspect','approval.list'].includes(row.method))")
    ui.js("Array.from(document.querySelectorAll('#pending-approval-dock button')).find(b=>b.textContent==='查看本条审批详情').click();")
    ui.check('explicit inspection reveals the exact purpose and path and unlocks Allow', """(() => {
        const dock=document.querySelector('#pending-approval-dock');
        return dock.textContent.includes('用途：写入样例文件') && dock.textContent.includes('browser-approval-dock.txt')
          && dock.querySelector('button[data-decision="allow"]')?.disabled===false;
    })()""")
    base.require(not target.exists(), 'write occurred before the explicit approval')
    assert_model_calls(fixture, 1)
    ui.click('#handle-approval')
    ui.check('the approval shortcut focuses a card above the composer without opening tools', """(() => {
        const dock=document.querySelector('#pending-approval-dock');
        const composer=document.querySelector('#composer-form');
        const shell=document.querySelector('#approval-dock-shell');
        return document.activeElement===dock && document.querySelector('#inspector').hidden
          && !!shell && (shell.compareDocumentPosition(composer)&Node.DOCUMENT_POSITION_FOLLOWING)!==0
          && dock.getBoundingClientRect().bottom<=composer.getBoundingClientRect().top+1;
    })()""")
    ui.driver.set_window_rect(width=500, height=850)
    ui.check('approval card above the composer fits the viewport in both directions', """(() => {
        const dock=document.querySelector('#pending-approval-dock'), r=dock.getBoundingClientRect();
        const composer=document.querySelector('#composer-form').getBoundingClientRect();
        const button=dock.querySelector('button[aria-label="允许当前待审批操作"]');
        const b=button.getBoundingClientRect(), hit=document.elementFromPoint(b.x+b.width/2,b.y+b.height/2);
        return innerWidth<=520 && r.width>0 && r.left>=0 && r.right<=innerWidth+1 && r.top>=0
          && r.bottom<=composer.top+1 && composer.bottom<=innerHeight+1
          && b.top>=r.top && b.bottom<=r.bottom && (hit===button||button.contains(hit))
          && document.documentElement.scrollWidth<=innerWidth+1;
    })()""")
    from marionette_driver.by import By
    from marionette_driver.keys import Keys
    dock = ui.driver.find_element(By.CSS_SELECTOR, '#pending-approval-dock')
    dock.send_keys(Keys.TAB)
    ui.check('Tab from the approval dock reaches the reason input',
             "document.activeElement.matches('#pending-approval-dock .approval-actions textarea')")
    field = ui.driver.find_element(By.CSS_SELECTOR, '#pending-approval-dock .approval-actions textarea')
    field.send_keys('本地键盘验收', Keys.TAB)
    ui.check('next Tab reaches the allow button',
             "document.activeElement.matches('#pending-approval-dock button[aria-label=\"允许当前待审批操作\"]')")
    allow = ui.driver.find_element(By.CSS_SELECTOR, '#pending-approval-dock button[aria-label="允许当前待审批操作"]')
    ui.js("""
        const page=window.wrappedJSObject||window;
        document.querySelector('#pending-approval-dock').addEventListener('click',()=>{
          const notice=document.querySelector('#operation-feedback .approval-feedback[data-stage=sending]');
          const button=document.querySelector('#pending-approval-dock button[data-submitting=true]');
          page.__localApprovalImmediate=notice?.textContent.includes('批准提交中')
            &&!!notice.querySelector('.operation-spinner')&&button?.disabled===true;
        },{once:true});
    """)
    allow.send_keys(Keys.ENTER)
    ui.check('approval gives same-event feedback without claiming success', 'window.__localApprovalImmediate===true')
    ui.expand_run_history()
    ui.check('the completed approval hides the dock and displays the reply', """document.querySelector('#pending-approval-dock').hidden
      && document.querySelector('#transcript-list').textContent.includes('样例已写入。')
      && !document.querySelector('#transcript-list').textContent.includes('资料整理提醒')
      && document.querySelector('#run-active').textContent==='—'
      && document.querySelector('#runs-list').textContent.includes('已完成')""")
    base.require(target.read_text() == 'sample', 'approved fixture did not produce the expected file')
    assert_model_calls(fixture, 2)

    ui.driver.set_window_rect(width=1440, height=1000)
    ui.check('composer attachment and permission select share one aligned row', """(() => {
        const bar=document.querySelector('.composer-attachment-bar');
        const toggle=document.querySelector('#composer-attachment-toggle');
        const permission=document.querySelector('#composer-permission');
        const trigger=document.querySelector('#composer-permission-trigger');
        if (toggle.hidden || permission.hidden || !trigger || trigger.offsetParent===null) return true;
        const a=bar.getBoundingClientRect(), b=trigger.getBoundingClientRect();
        const send=document.querySelector('#send-btn').getBoundingClientRect();
        return Math.abs(a.height-send.height)<=1
          && Math.abs((a.top+a.bottom)/2-(b.top+b.bottom)/2)<=1.5 && a.right<=b.left;
    })()""")
    ui.check('sidebar separator resizes by keyboard and persists the width', """(() => {
        const handle=document.querySelector('#sidebar-resizer'), sidebar=document.querySelector('#session-sidebar');
        const before=sidebar.getBoundingClientRect().width;
        handle.focus();
        handle.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowRight',bubbles:true,cancelable:true}));
        const after=sidebar.getBoundingClientRect().width;
        const saved=JSON.parse(localStorage.getItem('progressive-agent.layout.v1')||'null');
        const css=getComputedStyle(document.documentElement).getPropertyValue('--sidebar-width').trim();
        const present=!handle.hidden && handle.getBoundingClientRect().width>0;
        handle.dispatchEvent(new MouseEvent('dblclick',{bubbles:true,cancelable:true}));
        const reset=Math.abs(sidebar.getBoundingClientRect().width-280)<=1;
        return present && after>=before+15 && saved?.sidebar===Math.round(after) && css===Math.round(after)+'px' && reset;
    })()""")
    ui.check('inspector separator follows the panel visibility and keyboard width', """(() => {
        const toggle=document.querySelector('#inspector-toggle'), panel=document.querySelector('#inspector');
        const handle=document.querySelector('#inspector-resizer');
        toggle.click();
        const open=!panel.hidden && !handle.hidden && handle.getBoundingClientRect().width>0;
        const before=panel.getBoundingClientRect().width;
        handle.focus();
        handle.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowLeft',bubbles:true,cancelable:true}));
        const after=panel.getBoundingClientRect().width;
        document.querySelector('#inspector-toggle').click();
        return open && after>=before+15 && panel.hidden && handle.hidden;
    })()""")
    ui.click('#inspector-toggle')
    ui.click('[data-panel-target="authorization-panel"]')
    ui.check('authorization page keeps compact visible copy and exposes inline help', r"""(() => {
        const panel=document.querySelector('#authorization-panel');
        const trigger=panel?.querySelector(':scope > .authorization-summary .field-help-trigger');
        const copy=panel?.cloneNode(true);
        copy?.querySelectorAll('.field-help-panel').forEach(node=>node.remove());
        const visible=copy?.textContent.replace(/\s+/g,'').length??0;
        return !panel.hidden && panel.open && !!trigger && visible>0 && visible<900;
    })()""")
    ui.click('#authorization-panel > .authorization-summary .field-help-trigger')
    ui.check('authorization help is available on demand', """(() => {
        const panel=document.querySelector('#authorization-help');
        const trigger=document.querySelector('#authorization-panel > .authorization-summary .field-help-trigger');
        return !panel.hidden && trigger.getAttribute('aria-expanded')==='true' && panel.textContent.includes('不会跳过审批');
    })()""")
    ui.snapshot(output, 'pane-resizers-desktop', 1440, 1000)
    ui.click('#inspector-toggle')
    report['approval_dock'] = {'bottom': True, 'permission_mode_reason_visible': True, 'purpose_and_path_visible': True,
                               'default_no_kb_wrapup': True, 'loopback_requests': 2, 'pane_resizers': True}


AUTO_TITLE_MODE = 'PA_SMOKE_AUTO_TITLE'


def exercise_automatic_title(ui, endpoint, token, fixture, report, observe):
    """Browser, durable session title, and ordinary tool loop; loopback only."""
    generated = '修复会话 <标题>'
    local_body = '请测试本地　回退   <浏览器>'
    local_title = '请测试本地 回退 <浏览器>'
    manual = '手动保留的标题'

    def reply(body):
        with fixture.lock:
            n = fixture.count + 1
            tools = [item['function']['name'] for item in body.get('tools', [])]
            latest = body['messages'][-1]
            base.require(n <= 4, 'unexpected separate title request')
            if n == 1:
                base.require(latest['role'] == 'user' and '自动标题' in latest['content']
                             and 'set_session_title' in tools, 'main turn lacks the title tool')
            elif n == 2:
                base.require(latest['role'] == 'tool' and 'set_session_title' not in tools,
                             'ordinary continuation did not consume the one-shot tool result')
            elif n == 3:
                base.require(latest['role'] == 'user' and local_body in latest['content']
                             and 'set_session_title' in tools, 'fallback fixture did not enter the ordinary main request')
            else:
                base.require(latest['role'] == 'user' and '明确命名' in latest['content']
                             and 'set_session_title' not in tools, 'explicit title was not protected')
            fixture.count = n
        if n == 1:
            return n, {'role':'assistant', 'tool_calls':[{'index':0,'id':'title_fixture','type':'function',
                'function':{'name':'set_session_title','arguments':json.dumps({'title':generated},ensure_ascii=False)}}]}, 'tool_calls'
        return n, {'role':'assistant','content':f'Session controls fixture reply {n}.'}, 'stop'

    fixture.reply = reply
    report['stage'] = 'automatic title: ordinary unnamed session'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('title fixture login', "!document.querySelector('#app-view').hidden")
    if ui.js("return !document.querySelector('#session-title').getClientRects().length;"):
        ui.click('#create-session-toggle')
    ui.click('#create-session-btn')
    ui.check('unnamed creation omits title', "window.smokeObservations.rpc.some(row=>row.method==='session.create'&&row.result&&!Object.hasOwn(row.params,'title'))")
    ui.check('unnamed session ready', "!document.querySelector('#composer-input').disabled")
    submit(ui,'请测试自动标题',2)
    expected = json.dumps(generated)
    ui.check('automatic title is plain text in the header and sidebar',
        f"document.querySelector('#chat-title').textContent==={expected}"
        f" && document.querySelector('#session-list .is-selected').textContent.includes({expected})"
        " && !document.querySelector('#chat-title').children.length")
    if ui.js("return !document.querySelector('#session-title').getClientRects().length;"):
        ui.click('#create-session-toggle')
    ui.click('#create-session-btn')
    ui.check('second unnamed session is ready',
             "document.querySelector('#chat-title').textContent==='Untitled'"
             " && !document.querySelector('#composer-input').disabled")
    submit(ui, local_body, 3)
    local = json.dumps(local_title)
    ui.check('text-only main reply updates the fallback title without markup',
             f"document.querySelector('#chat-title').textContent==={local}"
             f" && document.querySelector('#session-list .is-selected').textContent.includes({local})"
             " && !document.querySelector('#chat-title').children.length")
    assert_model_calls(fixture, 3)
    if ui.js("return !document.querySelector('#session-title').getClientRects().length;"):
        ui.click('#create-session-toggle')
    ui.type('#session-title',manual)
    ui.click('#create-session-btn')
    ui.check('explicitly named session selected and ready',
        f"document.querySelector('#chat-title').textContent==={json.dumps(manual)}"
        " && !document.querySelector('#composer-input').disabled")
    submit(ui,'请保留这条明确命名',4)
    ui.check('explicit title unchanged and other sidebar title preserved',
        f"document.querySelector('#chat-title').textContent==={json.dumps(manual)}"
        f" && document.querySelector('#session-list').textContent.includes({expected})"
        f" && document.querySelector('#session-list').textContent.includes({local})")
    assert_model_calls(fixture, 4)
    report['automatic_title'] = {'updated_in_place': True, 'local_fallback': True,
                                 'explicit_title_preserved': True, 'requests': 4}


CHROME_PRUNE_MODE = 'PA_SMOKE_CHROME_PRUNE'


def exercise_chrome_prune(ui, endpoint, token, workspace, downloads, fixture, report, observe):
    """Exercise the moved controls and an actual unknown result on loopback only."""
    from pathlib import Path
    marker = workspace / base.UNKNOWN_MARKER
    prompt = '请求运行隔离测试命令。'
    next_prompt = '只回答新的任务，不依赖也不重做上次命令。'

    def reply(body):
        with fixture.lock:
            n = fixture.count + 1
            base.require(n in (1, 2) and body['model'] == 'browser-fixture', 'unexpected prune fixture request')
            messages = body['messages']
            if n == 1:
                base.require(messages[-1]['role'] == 'user' and messages[-1]['content'].endswith(prompt),
                             'unexpected initial test input')
            else:
                tools = [m for m in messages if m['role'] == 'tool']
                users = [m['content'] for m in messages if m['role'] == 'user' and isinstance(m['content'], str)]
                base.require(len(tools) == 1 and tools[0]['tool_call_id'] == 'prune-fixture-timeout',
                             'original tool result missing, duplicated or replaced')
                outcome = json.loads(tools[0]['content'])
                base.require(outcome.get('effect') == 'unknown' and outcome.get('result', {}).get('code') == 'timeout',
                             'original timeout was changed')
                base.require(any(next_prompt in text for text in users)
                             and any('source=operator_verification' in text and 'Resolution: acknowledged_unknown' in text
                                     and 'Do not replay this call' in text for text in users),
                             'new input and explicit acknowledgement were not both delivered')
            fixture.count = n
        if n == 2:
            return n, {'role': 'assistant', 'content': 'Session controls fixture reply 2.'}, 'stop'
        args = {'timeout_ms': 300, 'description': '隔离测试超时与状态提醒',
                'scripts': [{'executor': 'sh', 'args': ['-c', 'echo started > ' + base.UNKNOWN_MARKER + '; exec sleep 30']}]}
        return n, {'role': 'assistant', 'content': None, 'tool_calls': [{'index': 0, 'id': 'prune-fixture-timeout',
                   'type': 'function', 'function': {'name': 'command_execute', 'arguments': json.dumps(args)}}]}, 'tool_calls'

    fixture.reply = reply
    session_id = login_and_create(ui, endpoint, token, observe, '会话工具精简夹具')
    ui.check('browser starts at the bounded transcript tail and reads bounded state', """(() => {
      const calls=window.smokeObservations.rpc;
      const tail=calls.find(row=>row.method==='session.transcript'&&row.result);
      const state=calls.find(row=>row.method==='session.state'&&row.params?.window===true&&row.result);
      return tail?.params?.tail===true&&typeof tail.result.has_older==='boolean'&&state?.result?.window?.rounds===0;
    })()""")
    ui.click('#app-menu-btn')
    ui.click('#settings-btn')
    ui.click('#settings-tab-runtime')
    ui.check('skills are managed only in settings and old utility panels are gone', """(() => {
      const panel=document.querySelector('#settings-panel-runtime');
      return panel.dataset!==undefined&&!panel.hidden&&panel.querySelector('#settings-skills-advanced')
        &&panel.querySelector('#settings-skills-diagnostics')
        &&!document.querySelector('#skills-panel,#reader-panel,#audit-panel,#verification-section,#settings-tab-team');
    })()""")
    ui.click('#settings-close')
    ui.panel('#session-team-panel')
    ui.check('team lives in session tools as read-only observation with one switch', """(() => {
      const panel=document.querySelector('#session-team-panel'), attempts=window.smokeObservations.rpc;
      const toggle=panel.querySelector('#settings-team-mode');
      return panel.closest('#inspector')&&panel.open&&panel.querySelector('#settings-team-members-details').open
        &&panel.querySelector('#settings-team-tasks-details').open&&!panel.querySelector('#settings-team-board-details').open
        &&toggle&&!toggle.disabled&&!toggle.checked
        &&!panel.querySelector('#session-team-invoke-details,#settings-team-member-create,#settings-team-task-save')
        &&attempts.some(r=>r.method==='team.get'&&r.params.session_id===""" + json.dumps(session_id) + """&&r.result);
    })()""")
    ui.click('#settings-team-mode')
    ui.check('operator can enable team without starting work', "document.querySelector('#settings-team-mode').checked&&!document.querySelector('#settings-team-mode').disabled&&window.smokeObservations.rpc.some(r=>r.method==='team.mode.set'&&r.result?.enabled===true)")
    ui.click('#settings-team-mode')
    ui.check('operator can disable team without starting work', "!document.querySelector('#settings-team-mode').checked&&!document.querySelector('#settings-team-mode').disabled&&window.smokeObservations.rpc.some(r=>r.method==='team.mode.set'&&r.result?.enabled===false)")
    ui.close_inspector()
    assert_model_calls(fixture, 0)
    ui.type('#composer-input', prompt)
    ui.click('#send-btn')
    ui.inspect_pending_approval()
    button = '#pending-approval-dock button[aria-label="允许当前待审批操作"]'
    ui.check('synthetic fixture waits for explicit approval', f"!!document.querySelector({json.dumps(button)})&&!document.querySelector({json.dumps(button)}).disabled")
    base.require(not marker.exists(), 'synthetic side effect occurred before approval')
    ui.click(button)
    ui.check('unknown outcome is visible and cannot submit or resume via WebUI', """(() => {
      const warn=document.querySelector('#tool-outcome-notice');
      return !warn.hidden&&warn.textContent.includes('不要直接重复操作')&&warn.textContent.includes('继续使用原会话')
        &&!document.querySelector('#tool-outcome-acknowledge-btn').hidden
        &&document.querySelector('#send-btn').disabled&&document.querySelector('#resume-btn').disabled
        &&!document.querySelector('#handle-verification,.verification-submit')
        &&[...document.querySelectorAll('.tool-card .badge')].some(node=>node.textContent==='结果未确认 · 执行超时');
    })()""")
    base.require(marker.read_text().strip() == 'started', 'fixture did not reach the intended started timeout')
    before = marker.stat().st_mtime_ns
    ui.panel('#export-panel')
    ui.click('#audit-export-btn')
    audit_file = Path(downloads) / f'session-audit-{session_id}.json'
    base.wait_for('audit metadata JSON downloaded', lambda: audit_file.is_file() and audit_file.stat().st_size > 0)
    audit = json.loads(audit_file.read_text())
    entries = audit.get('events', [])
    base.require(audit.get('session_id') == session_id and audit.get('scan_limit_reached') is False
                 and any(row.get('type') == 'approval.decided' and row.get('decision') == 'allow' for row in entries)
                 and any(row.get('action') == 'approval_evaluation' and row.get('phase') == 'human'
                         and 'decision' not in row for row in entries)
                 and prompt not in audit_file.read_text() and base.UNKNOWN_MARKER not in audit_file.read_text(),
                 'audit export did not preserve safe approval facts or leaked input/command arguments')
    ui.check('no browser verification, retry or skill selection request was sent', """(() => {
      const attempts=window.smokeObservations.rpc;
      return attempts.filter(row=>row.method==='session.submit').length===1
        &&!attempts.some(row=>['tool.verification.list','tool.verification.submit','tool.verification.acknowledge','session.resume','session.skills','session.command'].includes(row.method));
    })()""")
    ui.close_inspector()
    new_title = '与未确认操作隔离的新会话'
    ui.type('#session-title', new_title)
    ui.click('#create-session-btn')
    ui.check('a separate session is usable without confirming or replaying the old action', """(() => {
      const newTitle=""" + json.dumps(new_title) + """;
      return document.querySelector('#chat-title').textContent===newTitle
        &&document.querySelector('#tool-outcome-notice').hidden
        &&!document.querySelector('#send-btn').disabled;
    })()""")
    ui.panel('#session-team-panel')
    ui.check('the migrated team view reads the new session, not the blocked one', """(() => {
      const calls=window.smokeObservations.rpc.filter(row=>row.method==='team.get'&&row.result);
      return calls.length>=2&&calls.at(-1).params.session_id!==""" + json.dumps(session_id) + """;
    })()""")
    ui.driver.set_window_rect(width=500, height=850)
    ui.check('the expanded session team is still contained at narrow width', """(() => {
      const team=document.querySelector('#session-team-panel'), r=team.getBoundingClientRect();
      const mode=team.querySelector('#settings-team-mode-field').getBoundingClientRect();
      return innerWidth<=520 && r.width>0 && r.left>=-1 && r.right<=innerWidth+1
        && mode.width>=36 && mode.left>=r.left && mode.right<=r.right+1
        && team.scrollWidth<=team.clientWidth+1 && document.documentElement.scrollWidth<=innerWidth+1;
    })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.panel('#management-panel')
    ui.check('management displays the selected session ID as copyable text', """(() => {
      const input=document.querySelector('#manage-session-id');
      const session=window.smokeObservations.rpc.filter(row=>row.method==='team.get'&&row.result).at(-1).params.session_id;
      return input.readOnly&&input.value===session&&!document.querySelector('#copy-session-id').disabled;
    })()""")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#history-grants').open=true; window.smokeOriginalConfirm=window.confirm; window.confirm=()=>true; return true;")
    ui.type('#history-grant-source', session_id)
    ui.click('#history-grant-session')
    ui.check('one explicit grant can stay with the recipient session', """(() =>
      window.smokeObservations.rpc.some(row=>row.method==='grant.grant'&&row.params.lifetime==='session'&&row.result?.grants?.[0]?.lifetime==='session')
      && document.querySelector('#history-grant-list').textContent.includes('同工作区会话级授权'))()""")
    ui.panel('#management-panel')
    ui.click('#archive-btn')
    ui.check('the isolated new session was archived', "document.querySelector('#manage-lifecycle').textContent==='已归档'")
    ui.panel('#session-team-panel')
    ui.check('archived teams retain read-only access without enabled mutations', """(() => {
      const mode=document.querySelector('#settings-team-mode');
      return mode.disabled&&!document.querySelector('#settings-team-refresh').disabled;
    })()""")
    assert_model_calls(fixture, 1)
    base.require(marker.stat().st_mtime_ns == before, 'audit download or a new session retried the old tool')
    ui.js('window.confirm=window.smokeOriginalConfirm; delete window.smokeOriginalConfirm;')
    ui.close_inspector()
    ui.click('#session-list .session-item[data-session-id=' + json.dumps(session_id) + ']')
    chooser = '#tool-outcome-acknowledge-btn'
    ui.check('original session still has the unresolved result',
             f"!document.querySelector({json.dumps(chooser)}).disabled && document.querySelector('#send-btn').disabled")
    writes = "window.smokeObservations.rpc.filter(r=>r.method==='tool.verification.acknowledge'||r.method==='tool.verification.submit')"
    ui.schedule_click(chooser)
    prompt_text = ui.take_alert(accept=False)
    base.require('command.execute #' in prompt_text and '既不认定成功，也不认定未执行' in prompt_text,
                 'acknowledgement was not an explicit choice for the exact unknown call')
    ui.check('dismissing confirmation does not clear the original gate',
             writes + ".length===0 && document.querySelector('#send-btn').disabled")
    ui.schedule_click(chooser)
    ui.take_alert(accept=True)
    ui.check('one durable acknowledgement keeps the original session paused',
             f"{writes}.length===1 && {writes}[0].params.session_id==={json.dumps(session_id)}"
             f" && {writes}[0].result?.verification?.resolution==='acknowledged_unknown'"
             " && document.querySelector('#tool-outcome-notice').hidden && !document.querySelector('#resume-btn').disabled"
             " && !document.querySelector('#reset-budget').checked"
             " && document.querySelector('#control-chips').textContent.includes('用户停止')")
    assert_model_calls(fixture, 1)
    ui.type('#composer-input', next_prompt)
    ui.click('#send-btn')
    ui.check('new input is queued on the original session',
             f"window.smokeObservations.rpc.some(r=>r.method==='session.submit'"
             f" && r.params.session_id==={json.dumps(session_id)} && r.params.text==={json.dumps(next_prompt)} && r.result?.queued)")
    assert_model_calls(fixture, 1)
    ui.panel('#activity-details')
    ui.click('#run-actions-toggle')
    ui.check('reset budget switch gates stop controls without disabling resume', "document.querySelector('#reset-budget').checked===false&&!document.querySelector('#resume-btn').disabled&&!document.querySelector('#stop-boundary-btn').disabled")
    ui.click('#reset-budget')
    ui.check('enabling reset budget disables stop actions while resume stays available', "document.querySelector('#reset-budget').checked&&!document.querySelector('#resume-btn').disabled&&document.querySelector('#stop-boundary-btn').disabled&&document.querySelector('#stop-immediate-btn').disabled")
    ui.click('#resume-btn')
    wait_idle(ui, 2)
    ui.check('original tool result remains visibly unknown after the distinct new task',
             "[...document.querySelectorAll('.tool-card .badge')].some(node=>node.textContent==='结果未确认 · 执行超时')")
    base.require(marker.stat().st_mtime_ns == before, 'continuation rewrote the original side-effect marker')
    assert_model_calls(fixture, 2)
    report['chrome_prune'] = {'audit_events': len(entries), 'unknown_blocked': True,
                              'same_session_continued': True, 'original_tool_not_replayed': True,
                              'loopback_requests': 2}


def exercise_personal_plan(ui, output, caps_now):
    ui.panel('#task-panel')
    ui.check('the personal plan is separate, read-only and does not write reminder settings', """(() => {
          const panel=document.querySelector('#task-panel'),team=document.querySelector('#session-team-panel');
          return panel.open && !team.contains(panel) && panel.textContent.includes('主模型维护')
            && !panel.querySelector('input,button,textarea,select')
            && !window.smokeObservations.rpc.some(x=>['session.plan.set','tasknode.set','task.plan.set','tasknode.reminder.configure'].includes(x.method));
        })()""")
    if 'session.plan.get' in caps_now:
        ui.check('task page and bar reflect the same scoped durable snapshot', """(() => {
              const session=document.querySelector('#session-list .is-selected')?.dataset.sessionId;
              const get=window.smokeObservations.rpc.findLast(x=>x.method==='session.plan.get'&&x.params.session_id===session&&x.result);
              const plan=get?.result,items=document.querySelector('#task-plan-items'),bar=document.querySelector('#task-plan-bar');
              return plan?.session_id===session && Array.isArray(plan.items) && items.children.length===plan.items.length
                && document.querySelector('#task-plan-rows').children.length===plan.items.length && bar.hidden===(plan.items.length===0)
                && !document.querySelector('#task-plan-metadata').hidden;
            })()""")
        ui.click('#task-plan-metadata > summary')
        ui.check('reminder metadata is read-only', "document.querySelector('#task-plan-metadata').open&&document.querySelector('#task-plan-interval').textContent.includes('提醒周期：')")
    else:
        ui.check('old Core does not request the unavailable personal plan', "document.querySelector('#task-plan-bar').hidden&&document.querySelector('#task-plan-status').textContent.includes('未提供')&&!window.smokeObservations.rpc.some(x=>x.method==='session.plan.get')")
    ui.snapshot(output, 'desktop-session-personal-plan', 1440, 1000, verify=False)
    with narrow_viewport(ui, 438):
        if 'session.plan.get' in caps_now:
            target = '#task-plan-metadata[open] #task-plan-interval'
            condition = """(() => {
                const session=document.querySelector('#session-list .is-selected')?.dataset.sessionId;
                const plan=window.smokeObservations.rpc.findLast(x=>x.method==='session.plan.get'
                  && x.params.session_id===session && x.http===200 && !x.error && x.result)?.result;
                if (!session || plan?.session_id!==session) return false;
                const interval=plan.reminder_interval_sec;
                const expected=!Object.hasOwn(plan,'reminder_interval_sec') ? '不可得（旧 Core）'
                  : interval==null || interval==='' ? '未记录' : interval+' 秒';
                return target.textContent==='提醒周期：'+expected;
            })()"""
        else:
            target = '#task-plan-status'
            condition = """target.textContent.includes('未提供')
                && !window.smokeObservations.rpc.some(x=>x.method==='session.plan.get')"""
        capture_viewport_target(ui, output, 'narrow-session-personal-plan',
                                '438px drawer shows the read-only personal plan without overflow',
                                target, '#task-panel[open]',
                                "!section.querySelector('input,button,textarea,select') && " + condition,
                                pane_selector='#inspector')


def reload_session_document(ui):
    old_document = ui.js('return performance.timeOrigin;')
    ui.driver.refresh()  # Navigating to the same fragment can leave the document untouched.
    base.wait_for('new session document', lambda: ui.js(
        "return performance.timeOrigin!==arguments[0] && performance.getEntriesByType('navigation')[0]?.type==='reload';",
        old_document))


def reload_selected_session(ui, refresh_url, session_id, observe, *, title=None):
    """Require a new document and the same selected session, not just the same chat title."""
    selected = ("((url,id) => location.href===new URL(url,location.href).href && location.hash==='#session='+id && "
                "document.querySelector('#app-view')?.hidden===false && "
                "document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId===id)"
                f"({json.dumps(refresh_url)},{json.dumps(session_id)})")
    def in_session():
        return ui.js('return ' + selected + ';')

    base.require(in_session(), 'reload must start on the selected session URL')
    reload_session_document(ui)
    observe(ui)
    if title is None:
        base.wait_for('reload restored selected session', in_session)
    else:
        ui.check('refresh restores hash session, list and chat',
                 selected + " && document.querySelector('#chat-title').textContent===" + json.dumps(title))


def exercise_deep_session_refresh(ui, refresh_url, session_id, observe):
    title = ui.js("return document.querySelector('#chat-title').textContent;")
    controls = """JSON.stringify({composer:document.querySelector('#composer-input').disabled,
      stop:document.querySelector('#stop-immediate-btn').disabled, resume:document.querySelector('#resume-btn').disabled,
      archive:document.querySelector('#archive-btn').disabled, restore:document.querySelector('#restore-btn').disabled,
      delete:document.querySelector('#delete-btn').disabled})"""
    before = ui.js('return ' + controls + ';')
    reload_selected_session(ui, refresh_url, session_id, observe, title=title)
    after = ui.check('refresh preserves control/read-only state',
                     f'(actual => actual==={json.dumps(before)} && actual)({controls})')
    return {'session_id': session_id, 'readonly_before': before, 'readonly_after': after}


ACTIVITY_STATUS_MODE = 'PA_SMOKE_ACTIVITY_STATUS'


def check_activity_status(ui, state, text, *, in_tools=False, reduced_motion=False):
    expected = json.dumps({'state': state, 'text': text, 'inTools': in_tools, 'reduced': reduced_motion})
    ui.check(f'activity {state}: main status and tools visibility', """((expected) => {
      const header=document.querySelector('#chat-meta'),status=document.querySelector('#activity-state');
      const inspector=document.querySelector('#inspector'),panel=document.querySelector('#activity-details');
      const shown=e=>!!e?.getClientRects().length;
      return shown(header) && (expected.state==='idle'||header.textContent.includes(expected.text))
        && status?.dataset.state===expected.state && status.textContent===expected.text && inspector.contains(panel)
        && (shown(status)===expected.inTools) && (!expected.inTools || panel.dataset.tabActive==='true')
        && matchMedia('(prefers-reduced-motion: reduce)').matches===expected.reduced
        && getComputedStyle(header).animationName==='none';
    })(""" + expected + ')')


def exercise_activity_status(ui, endpoint, token, fixture, report, observe):
    release = threading.Event()
    prompt = 'Activity status browser fixture'
    mock_replies(fixture, [((prompt,), None)], release)
    login_and_create(ui, endpoint, token, observe, 'Activity status')
    motion_pref = 'ui.prefersReducedMotion'
    ui.driver.set_pref(motion_pref, 0)
    check_activity_status(ui, 'idle', '空闲')
    ui.panel('#activity-details')
    check_activity_status(ui, 'idle', '空闲', in_tools=True)
    ui.close_inspector()

    try:
        ui.type('#composer-input', prompt)
        ui.click('#send-btn')
        base.wait_for('active run reached the held loopback reply', lambda: fixture.count == 1)
        check_activity_status(ui, 'running', '运行中')
        ui.panel('#activity-details')
        check_activity_status(ui, 'running', '运行中', in_tools=True)
        ui.close_inspector()
        ui.driver.set_pref(motion_pref, 1)
        check_activity_status(ui, 'running', '运行中', reduced_motion=True)
    finally:
        release.set()
    ui.driver.set_pref(motion_pref, 0)
    wait_idle(ui, 1)

    ui.panel('#activity-details')
    ui.click('#stop-immediate-btn')
    check_activity_status(ui, 'stopped', '已停止', in_tools=True)
    ui.close_inspector()
    check_activity_status(ui, 'stopped', '已停止')
    assert_model_calls(fixture, 1)
    report['activity_status'] = {'source': 'real Core/UI with loopback model', 'loopback_requests': 1,
                                 'reduced_motion': 'Firefox preference, while the same run was active'}


def _queued_submit_input(session: str, prompt: str, calls: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Identify the stored input admitted by one ordinary browser submit."""
    submits = [c for c in calls if c['method'] == 'session.submit']
    if len(submits) != 1:
        return None
    call = submits[0]
    params, reply = call.get('params') or {}, call.get('result') or {}
    item = reply.get('input') or {}
    if not (call.get('http') == 200 and not call.get('error') and reply.get('queued') is True
            and params.get('session_id') == reply.get('session_id') == item.get('session_id') == session
            and params.get('text') == item.get('content') == prompt and item.get('origin', 'user') == 'user'
            and item.get('id') and params.get('operation_id') and item.get('operation_id') == params['operation_id']):
        return None
    return item


def send_failure_evidence(session, prompt, calls):
    """Return a report-safe verdict only for this click's complete receipt-to-failure chain."""
    item = _queued_submit_input(session, prompt, calls)
    if item is None:
        return None
    reads = [c for c in calls if c.get('http') == 200 and not c.get('error') and c.get('result')
             and c.get('params', {}).get('session_id') == session]
    states = [c['result'] for c in reads if c['method'] == 'session.state']
    if not states:
        return None
    state = states[-1]
    runs = state.get('runs') or []
    if (state.get('session', {}).get('id') != session or state.get('active_run_id', True) is not None
            or len(runs) != 1 or runs[0].get('session_id') != session or runs[0].get('status') != 'failed'
            or not runs[0].get('finished_at') or not runs[0].get('id')):
        return None
    events = {e['event_id']: e for c in reads if c['method'] == 'session.events'
              for e in c['result'].get('events', []) if e.get('event_id') and e.get('session_id') == session
              and e.get('payload', {}).get('run_id') == runs[0]['id']}
    chain = [[e for e in events.values() if e['type'] == kind]
             for kind in ('request.snapshot', 'model.failed', 'run.finished')]
    if not all(len(matches) == 1 for matches in chain):
        return None
    snapshot, failure, finished = (matches[0] for matches in chain)
    snap, error, end = (e['payload'] for e in (snapshot, failure, finished))
    seq = [e.get('seq') for e in (snapshot, failure, finished)]
    if not all(isinstance(s, str) and s.isascii() and s.isdecimal() for s in seq):
        return None
    if not (int(seq[0]) < int(seq[1]) < int(seq[2]) and snap.get('purpose') == 'main'
            and snap.get('input_ids') == [item['id']] and snap.get('step_id') and error.get('step_id') == snap['step_id']
            and error.get('snapshot_event_id') == snapshot['event_id'] and error.get('http_status') == 401
            and error.get('attempt_id') and end.get('model_failure_attempt_id') == error['attempt_id']
            and end.get('status') == 'failed'):
        return None
    return {'submit_count': 1, 'failed_runs': 1, 'http_status': 401, 'terminal_attempt_linked': True}


def exercise_send_failure(ui, endpoint, token, fixture, output, report, observe):
    # Publish counts and verdicts only, never the raw submit receipt or provider payload.
    report['send_failure'] = {}
    report['boundaries'] = {'provider': 'local loopback HTTP 401 fixture', 'real_s1': False}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('independent Core retains sessions without a browser directory override',
             "!document.querySelector('#app-view').hidden&&!document.querySelector('#workbench-legacy-note').hidden&&"
             "!document.querySelector('#workspace-entry')&&!document.querySelector('#settings-workspace-dir')")
    ui.type('#session-title','Send diagnostics')
    ui.click('#create-session-btn')
    ui.check('session model ready', "!document.querySelector('#send-btn').disabled")
    ui.click('#inspector-toggle')
    if ui.js("return document.querySelector('#inspector-space-session').getAttribute('aria-selected')!=='true';"):
        ui.click('#inspector-space-session')
    ui.check('right sidebar exposes every session tool without a more toggle', "[...document.querySelectorAll('#inspector-nav > [role=tab]')].map(b=>b.textContent).join('、')==='用量、任务、搜索、团队、大黑板、会话'&&[...document.querySelectorAll('#inspector-nav > [role=tab]')].every(b=>b.getClientRects().length>0)&&!document.querySelector('#inspector-more')&&!document.querySelector('#inspector-extra-tabs')")
    ui.snapshot(output,'session-tools-primary',1440,1000,preserve_scroll=True)
    ui.click('[data-panel-target="management-panel"]')
    ui.check('session management group exposes export and model panels', "!!document.querySelector('#export-panel #audit-export-btn')&&!document.querySelector('#audit-panel')")
    ui.click('[data-panel-target="task-panel"]')
    ui.check('selecting task closes the management group', "document.querySelector('#task-panel').dataset.tabActive==='true'&&document.querySelector('#model-panel').dataset.tabActive==='false'")
    ui.click('#inspector-toggle')
    prompt = 'Synthetic send diagnostic'
    selected = "document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId"
    session = ui.check('selected send session has no pre-existing failure notice',
                       "document.querySelector('#chat-title').textContent==='Send diagnostics' && "
                       "document.querySelector('#run-failure-notice').hidden && " + selected)
    ui.type('#composer-input', prompt)
    observe(ui)  # Start after login and immediately before the real submit.
    ui.click('#send-btn')
    ui.check('provider failure is visible without opening activities or audit', selected + "===" + json.dumps(session) +
             "&&document.querySelector('#inspector').hidden&&!document.querySelector('#activity-details').open"
             "&&document.querySelector('#run-failure-notice').getClientRects().length>0"
             "&&!document.querySelector('#failure-details').open"
             "&&document.querySelector('#failure-code').textContent.includes('HTTP 401')"
             "&&document.querySelector('#run-failure-notice').textContent.includes('模型服务商拒绝了认证')"
             "&&document.querySelector('#chat-meta').textContent.includes('最近运行失败')")
    ui.click('#failure-details > summary')
    ui.check('diagnostic shows the HTTP status without disclosing the response body',
             "document.querySelector('#failure-code').getClientRects().length>0"
             "&&!document.querySelector('#run-failure-panel').textContent.includes('SYNTHETIC_PROVIDER_BODY_NOT_FOR_UI')")
    ui.check('failed send has no stale success and no phantom pending input', "!document.querySelector('#chat-status').textContent.includes('已接受')&&document.querySelector('#queue-count').textContent.includes('待处理 0')")
    label = 'this submit produced the current failed run and its terminal HTTP 401 attempt'
    report['stage'] = label
    # Core events can arrive across pages. Use the real browser read responses after
    # the click, not a historical run or a second artificial submission.
    evidence = base.wait_for(label, lambda: send_failure_evidence(
        session, prompt, ui.js("return window.smokeObservations.rpc.filter(c=>['session.submit','session.state','session.events'].includes(c.method));")))
    report['checks'].append(label)
    report['send_failure'] = evidence
    ui.snapshot(output,'send-failure-http-401',1440,1000,preserve_scroll=True)
    base.require((fixture.attempts,fixture.count,fixture.rejected)==(1,1,0),'unexpected send diagnostic model request count')


def exercise_default_slash_stop(ui: Browser, session_id: str, read_state: Callable[[], dict[str, Any]],
                                count: Callable[[int, str], None]) -> None:
    """Verify the idle stop command up to the next explicit immediate-stop click."""
    def writes(start: int, end: int | None = None) -> list[dict[str, Any]]:
        return ui.js('return window.smokeObservations.rpc.slice(arguments[0],arguments[1]??undefined)'
                     '.filter(call=>arguments[2].includes(call.method));',
                     start, end, ['session.submit', 'session.command', 'session.stop', 'session.resume'])

    observed_from = ui.js('return window.smokeObservations.rpc.length;')
    before = read_state()
    inputs, runs = before['inputs'], before['runs']
    base.require(before['metadata']['session_id'] == session_id and before['metadata']['lifecycle'] == 'active'
                 and before['controls']['user_stopped'] is False
                 and before['effective_controls']['user_stopped'] is False and before['active_run_id'] is None
                 and inputs and all(item['consumed_by'] is not None for item in inputs),
                 'slash stop needs the active idle session before it is stopped')
    user_rows = "return document.querySelectorAll('.msg-user').length;"
    user_count = ui.js(user_rows)
    command = '  /stop\n'
    ui.type('#composer-input', command)
    clicked_at, _ = ui.click_with_rpc_cursor('#send-btn')
    early = writes(observed_from, clicked_at)
    base.require(not early, 'session control or submit request before the native slash stop click')
    ui.check('slash stop leaves user stopped', "document.querySelector('#control-chips').textContent.includes('用户停止')")

    label = 'slash stop independent of ordinary input'
    ui.report['stage'] = label
    base.wait_for('slash stop RPC reply', lambda: any(
        'http' in call or call.get('transportError') for call in writes(clicked_at)))
    after = read_state()
    base.require(ui.js(user_rows) == user_count, 'slash stop added a user message')
    calls = writes(clicked_at)
    base.require(len(calls) == 1 and calls[0]['method'] == 'session.command',
                 'native slash stop must issue exactly one command and no submit or other control')
    call = calls[0]
    reply = call.get('result') or {}
    base.require(call.get('http') == 200 and not call.get('error') and not call.get('transportError')
                 and call.get('params') == {'session_id': session_id, 'command': command}
                 and reply.get('command') == '/stop' and reply.get('control_only') is True and reply.get('queued') is False,
                 'native slash stop needs a successful, unqueued control receipt for the exact command and session')
    stopped = reply.get('state') or {}
    for state in (stopped, after):
        metadata = state.get('metadata') or {}
        base.require(metadata.get('session_id') == session_id and metadata.get('lifecycle') == 'active'
                     and state.get('stop_mode') == 'boundary' and state.get('active_run_id', True) is None
                     and (state.get('controls') or {}).get('user_stopped') is True
                     and (state.get('effective_controls') or {}).get('user_stopped') is True
                     and state.get('control_persistence_pending') is False,
                     'slash stop receipt and independent readback must show the same idle boundary stop')
    # The command reply is a bounded state window; only the independent reads
    # include consumed inputs and can prove their full contents are unchanged.
    window = stopped.get('window') or {}
    base.require(stopped.get('inputs') == [] and window.get('pending_inputs') == 0 and window.get('omitted_inputs') == 0,
                 'slash stop returned pending input')
    base.require(after.get('inputs') == inputs and stopped.get('runs') == after.get('runs') == runs,
                 'slash stop changed the existing input or run history')
    ui.report['checks'].append(label)
    count(3, 'slash stop no model request')
    # End just before the next intended control write, including requests that
    # appeared after the independent readback but before that trusted click.
    next_click, _ = ui.click_with_rpc_cursor('#stop-immediate-btn')
    ui.report['stage'] = 'slash stop request window before immediate stop'
    base.require(writes(clicked_at, next_click) == calls,
                 'extra session control or submit before the native immediate stop click')
    ui.report['slash_stop'] = {
        'session_id': session_id, 'rpc_id': call['id'], 'command': command, 'http': call['http'],
        'writes_before_click': len(early), 'writes_from_click': len(calls),
        'window_closed_at_native_immediate_stop': True,
        'control_only': reply['control_only'], 'queued': reply['queued'],
        'stop_mode': after['stop_mode'], 'user_stopped_before': before['controls']['user_stopped'],
        'user_stopped_after': after['controls']['user_stopped'],
        'effective_user_stopped': after['effective_controls']['user_stopped'], 'active_run_id': after['active_run_id'],
        'receipt_pending_inputs': window['pending_inputs'],
        'unchanged_input_count': len(inputs), 'unchanged_run_count': len(runs),
    }


def exercise_default_first_send(ui: Browser, api: Api, session_id: str, workspace: Path,
                                count: Callable[[int, str], None]) -> None:
    """Bind the first ordinary click to the completed, policy-admitted fixture run."""
    scope = {'session_id': session_id}
    prompt = base.FIRST_INPUT
    observed_from = ui.js('return window.smokeObservations.rpc.length;')
    before = api.rpc('session.state', scope)
    base.require(before['session']['id'] == session_id and before['metadata']['lifecycle'] == 'active'
                 and before['inputs'] == before['runs'] == [] and before['active_run_id'] is None,
                 'first send needs the new idle session with no input or run')
    ui.type('#composer-input', prompt)
    clicked_at, _ = ui.click_with_rpc_cursor('#send-btn')

    def sends(start: int, end: int | None = None) -> list[dict[str, Any]]:
        return ui.js("return window.smokeObservations.rpc.slice(arguments[0],arguments[1]??undefined)"
                     ".filter(call=>['session.submit','session.command'].includes(call.method));", start, end)

    base.require(not sends(observed_from, clicked_at), 'submit or command before the native first send click')
    configuration = api.rpc('session.configuration', scope)
    base.require(configuration['permission_mode'] == 'workspace-write', 'default session permission is not workspace-write')
    ui.check('temporary stream separate from durable history', 'window.smokeObservations.previewSeparated')
    ui.expand_run_history()
    ui.check('first run completed and preview retired', "[...document.querySelectorAll('.msg-assistant h4')].some(x=>x.textContent==='Browser smoke complete')&&document.querySelector('#run-active').textContent==='—'&&document.querySelector('#runs-list').textContent.includes('已完成')&&document.querySelector('#preview-box').hidden")
    base.require((workspace / 'doc.txt').read_text() == 'after', 'workspace-policy write missing')
    ui.report['stage'] = 'read back the native first send'
    base.wait_for('first send RPC reply', lambda: any(
        'http' in call or call.get('transportError') for call in sends(clicked_at)))
    state = api.rpc('session.state', scope)
    journal = api.rpc('session.events', {**scope, 'window': True, 'limit': 100})
    calls = sends(clicked_at)  # Close the write window before the remaining DOM waits.
    evaluations = state['approval_state']['evaluations']
    base.require(state.get('pending_approval_id') is None and len(evaluations) == 1
                 and evaluations[0]['source'] == 'policy' and evaluations[0]['category'] == 'workspace_builtin_policy'
                 and evaluations[0]['outcome'] == 'allowed', 'primary-root write did not use policy admission')
    ui.check('two durable tool results and no user approval',
             "document.querySelectorAll('.msg-tool').length===2"
             "&&!window.smokeObservations.rpc.some(x=>x.method==='approval.decide')")
    count(3, 'default primary-root write did not request AI approval')
    ui.check('raw input whitespace exact in DOM', "(() => {const rows=document.querySelectorAll('.msg-user .message-text');"
             "return rows.length===1&&rows[0].textContent===" + json.dumps(prompt) + ';})()')

    ui.report['stage'] = 'match the first submit receipt to its completed run'
    item = _queued_submit_input(session_id, prompt, calls)
    base.require(len(calls) == 1 and item is not None and not calls[0].get('transportError'),
                 'first send requires exactly one successful ordinary submission for this click')
    inputs, runs = state['inputs'], state['runs']
    base.require(state['session']['id'] == session_id and state['active_run_id'] is None
                 and len(inputs) == len(runs) == 1, 'first send must leave this session with one input and one idle run')
    stored, run = inputs[0], runs[0]
    base.require(stored['session_id'] == run['session_id'] == session_id and stored['id'] == item['id']
                 and stored['operation_id'] == item['operation_id'] and stored['content'] == prompt
                 and stored.get('origin', 'user') == 'user' and run['id'] and stored['consumed_by']
                 and run['status'] == 'completed' and run['finished_at'] and run['requests'] == 3,
                 'queued receipt must link the exact stored input to its only completed run')
    # The consumed_by pointer names a request.snapshot event, not a run.
    snapshots = [e for e in journal['events'] if e['type'] == 'request.snapshot']
    base.require(journal.get('has_more') is False and len(snapshots) == run['requests']
                 and snapshots[0]['event_id'] == stored['consumed_by']
                 and all(event['session_id'] == session_id and event['payload']['run_id'] == run['id']
                         and event['payload']['purpose'] == 'main'
                         and event['payload']['input_ids'] == ([stored['id']] if i == 0 else [])
                         for i, event in enumerate(snapshots)),
                 'first submit must be consumed by its completed run’s first main request snapshot')
    text = stored['content'].encode('utf-8')
    ui.report['first_send'] = {
        'session_id': session_id, 'rpc_id': calls[0]['id'], 'http': calls[0]['http'],
        'writes_before_click': 0, 'writes_through_readback': len(calls),
        'operation_id': item['operation_id'], 'input_id': stored['id'],
        'consumed_snapshot_id': stored['consumed_by'], 'completed_run_id': run['id'],
        'stored_input_count': len(inputs), 'stored_run_count': len(runs), 'active_run_id': state['active_run_id'],
        'input_utf8_bytes': len(text), 'input_sha256': sha256(text).hexdigest(), 'run_requests': run['requests'],
    }
