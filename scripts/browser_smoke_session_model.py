"""Default session model selection, prompt editing and explicit connection probe."""

from __future__ import annotations

import json
from collections.abc import Callable
from contextlib import suppress
from pathlib import Path
from typing import TYPE_CHECKING, Any

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport

if TYPE_CHECKING:
    from browser_smoke_browser import Browser


def model_binding_matches(label, diagnostic):
    return ("(() => {const binding=document.querySelector('#model-binding');"
            f"return binding?.textContent==={json.dumps(label)}&&binding.title==={json.dumps(diagnostic)};"
            "})()")


def capture_prompt_append(ui, output, expected):
    ui.snapshot(output, 'desktop-prompt-append', 1440, 1000)
    with narrow_viewport(ui, 420):
        ui.navigate_panel('#prompt-override')
        measured = ui.check('420px prompt append controls remain contained', """(expected => {
          const panel=document.querySelector('#model-panel'), pane=panel.closest('#inspector');
          const mode=panel.querySelector('#prompt-mode'), editor=panel.querySelector('#prompt-override');
          if(innerWidth!==420 || !matchMedia('(width: 420px)').matches
            || mode.value!=='append' || editor.value!==expected)return false;
          editor.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
          const bounds=pane.getBoundingClientRect();
          const visible=e=>{
            const r=e.getBoundingClientRect();
            return e.checkVisibility({checkVisibilityCSS:true,checkOpacity:true})
              && r.width>0 && r.height>0 && r.left>=Math.max(0,bounds.left)-1
              && r.right<=Math.min(innerWidth,bounds.right)+1 && r.top>=Math.max(0,bounds.top)-1
              && r.bottom<=Math.min(innerHeight,bounds.bottom)+1
              && e.contains(document.elementFromPoint(r.left+r.width/2,r.top+r.height/2));
          };
          return [document.documentElement,pane,panel].every(e=>e.scrollWidth<=e.clientWidth+1)
            && visible(mode) && visible(editor) && [innerWidth,innerHeight];
        })(""" + json.dumps(expected) + ')')
        ui.snapshot(output, 'narrow-prompt-append', 420, 900, preserve_scroll=True, expected_size=measured)
        ui.report['prompt_append_viewport'] = measured


def _require_prompt_clear(writes: list[dict[str, Any]], session_id: str,
                          before: dict[str, Any]) -> dict[str, Any]:
    base.require(len(writes) == 1, 'native prompt clear must issue exactly one prompt write')
    call = writes[0]
    params, result = call.get('params') or {}, call.get('result') or {}
    operation, metadata = result.get('operation') or {}, result.get('metadata') or {}
    operation_id = params.get('operation_id')
    base.require(call.get('method') == 'session.prompt.set' and call.get('http') == 200
                 and call.get('error') is None and result.get('already_recorded', False) is False
                 and params.get('session_id') == result.get('session_id') == operation.get('session_id') == session_id
                 and isinstance(operation_id, str) and bool(operation_id) and operation.get('operation_id') == operation_id
                 and 'prompt' in params and params['prompt'] is None and params.get('mode', 'override') == 'override'
                 and operation.get('action') == {'type': 'set_prompt', 'prompt': None, 'mode': 'override'}
                 and operation.get('metadata') == metadata and type(metadata.get('revision')) is int
                 and metadata == {**before, 'system_prompt': None, 'prompt_mode': 'override',
                                  'revision': before['revision'] + 1},
                 'native prompt clear needs a fresh scoped null receipt and cleared metadata')
    return metadata


def _read_state_after_reconnect(ui: Browser, session_id: str) -> dict[str, Any]:
    ui.close_inspector()
    ui.open_menu()
    # The clear itself schedules a state read. Use a cursor at the new connection,
    # not a count of completed reads (a pre-reconnect response could finish late).
    ui.js("""
      const status=document.querySelector('#connection-status');
      const observation={from:null};
      let connecting=false;
      const observer=new MutationObserver(()=>{
        if(status.textContent==='连接中')connecting=true;
        if(connecting && status.textContent==='已连接'){
          observation.from=window.smokeObservations.rpc.length;
          observer.disconnect();
        }
      });
      function onClick(event){
        if(!event.isTrusted || !event.target?.closest?.('#reconnect-btn'))return;
        window.removeEventListener('click',onClick,true);
        if(status.textContent==='已连接')observer.observe(status,{childList:true});
      }
      observation.dispose=()=>{
        observer.disconnect();window.removeEventListener('click',onClick,true);
        delete window.__smokePromptReconnect;
      };
      window.__smokePromptReconnect=observation;
      window.addEventListener('click',onClick,true);
    """)
    try:
        ui.click('#reconnect-btn')
        ui.check('native prompt reconnect opened a new connection',
                 'Number.isSafeInteger(window.__smokePromptReconnect?.from)')
        ui.report['stage'] = 'independent session.state after prompt reconnect'
        return base.wait_for(ui.report['stage'], lambda: ui.js("""
          const read=window.smokeObservations.rpc.slice(window.__smokePromptReconnect.from)
            .find(row=>row.method==='session.state' && row.params?.session_id===arguments[0]);
          return read?.http!==undefined ? read : null;
        """, session_id))
    finally:
        with suppress(Exception):
            ui.js('window.__smokePromptReconnect?.dispose();')


def _require_reconnected_prompt(read: dict[str, Any], session_id: str,
                                metadata: dict[str, Any], inherited_source: str) -> dict[str, Any]:
    state = read.get('result') or {}
    base.require(read.get('method') == 'session.state' and read.get('http') == 200 and read.get('error') is None
                 and (read.get('params') or {}).get('session_id') == (state.get('session') or {}).get('id') == session_id
                 and state.get('metadata') == metadata
                 and (state.get('configuration') or {}).get('prompt_source') == inherited_source
                 and (state.get('controls') or {}).get('user_stopped') is True
                 and (state.get('effective_controls') or {}).get('user_stopped') is True
                 and 'active_run_id' in state and state['active_run_id'] is None,
                 'reconnected session state must match the cleared revision and inheritance, and remain stopped')
    return state


def _exercise_prompt_clear(ui: Browser, session_id: str, read_state: Callable[[], dict[str, Any]],
                           append_prompt: str, inherited_source: str) -> None:
    state = read_state()
    before = state.get('metadata') or {}
    base.require((state.get('session') or {}).get('id') == before.get('session_id') == session_id
                 and (state.get('configuration') or {}).get('prompt_source') == 'session_append'
                 and before.get('system_prompt') == append_prompt and before.get('prompt_mode') == 'append'
                 and type(before.get('revision')) is int,
                 'prompt clear needs the same session with a saved append revision')
    start, _ = ui.click_with_rpc_cursor('#prompt-clear-btn')

    def writes() -> list[dict[str, Any]]:
        return ui.js('return window.smokeObservations.rpc.slice(arguments[0])'
                     '.filter(row=>row.method==="session.prompt.set");', start)

    ui.report['stage'] = 'native prompt clear RPC reply'
    base.wait_for(ui.report['stage'], lambda: any('http' in row for row in writes()))
    metadata = _require_prompt_clear(writes(), session_id, before)
    read = _read_state_after_reconnect(ui, session_id)
    after = _require_reconnected_prompt(read, session_id, metadata, inherited_source)
    ui.panel('#model-panel')
    ui.check('cleared prompt displays inheritance after reconnect',
             "document.querySelector('#prompt-mode').value==='override'&&"
             "document.querySelector('#prompt-override').value===''&&"
             "document.querySelector('#prompt-dirty').textContent==='继承服务端系统提示'&&"
             "document.querySelector('#model-config-prompt_source').title===" + json.dumps(inherited_source))
    write_count = len(writes())
    base.require(write_count == 1, 'prompt reconnect must not repeat the clear or issue another prompt write')
    ui.report['checks'].append('native prompt clear matches independent reconnected stopped state')
    ui.report['prompt_clear_reconnect'] = {
        'prompt_writes': write_count, 'append_revision': before['revision'], 'clear_revision': metadata['revision'],
        'reconnect_revision': after['metadata']['revision'], 'system_prompt': after['metadata']['system_prompt'],
        'prompt_mode': after['metadata']['prompt_mode'], 'prompt_source': after['configuration']['prompt_source'],
        'user_stopped': after['controls']['user_stopped'], 'active_run_id': after['active_run_id'],
    }


def exercise_session_model(ui: Browser, output: Path, stopped: Callable[[str], None],
                           count: Callable[[int, str, int], None], *, session_id: str,
                           read_state: Callable[[], dict[str, Any]]) -> None:
    def reconnect_to_model():
        n = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='session.state'&&x.result).length;")
        ui.close_inspector()
        ui.menu_click('#reconnect-btn')
        ui.check('real reconnect reconciled session', "window.smokeObservations.rpc.filter(x=>x.method==='session.state'&&x.result).length>" + str(n))
        ui.panel('#model-panel')

    ui.panel('#model-panel')
    binding_matches = model_binding_matches(
        'browser-fixture', '服务商：Legacy provider（legacy） · 请求模型：browser-fixture · 模型 ID：default')
    ui.check('legacy binding and model readiness',
             "document.querySelector('#model-provider').value==='legacy'&&"
             "document.querySelector('#model-select').value==='default'&&"
             f"{binding_matches}&&document.querySelector('#model-state').textContent.includes('就绪：是')")
    ui.check('single workspace shown', "document.querySelector('#model-workspace').textContent!=='—'&&document.querySelector('#model-workspace-line').textContent.includes('唯一当前工作区')")
    ui.check('legacy harness budget note explicit', "!document.querySelector('#model-context-note').hidden&&document.querySelector('#model-context-note').textContent.includes('不是模型的真实上下文能力')")
    initial = read_state()
    inherited_source = (initial.get('configuration') or {}).get('prompt_source')
    base.require((initial.get('session') or {}).get('id') == session_id
                 and inherited_source in ('builtin', 'global', 'workspace'),
                 'prompt editing needs the original inherited source in the same session')
    ui.type('#prompt-override', base.PROMPT_TEXT)
    ui.check('prompt dirty exact draft', "document.querySelector('#prompt-override').value===" + json.dumps(base.PROMPT_TEXT) + "&&document.querySelector('#prompt-dirty').textContent.includes('未保存')")
    reconnect_to_model()
    ui.check('dirty prompt survives reconciliation', "document.querySelector('#prompt-override').value===" + json.dumps(base.PROMPT_TEXT) + "&&document.querySelector('#prompt-dirty').textContent.includes('未保存')")
    ui.click('#prompt-save-btn')
    ui.check('prompt save sends exact original and persists', "window.smokeObservations.rpc.some(x=>x.method==='session.prompt.set'&&x.params.prompt===" + json.dumps(base.PROMPT_TEXT) + "&&!Object.hasOwn(x.params,'mode')&&x.result?.metadata?.system_prompt===" + json.dumps(base.PROMPT_TEXT) + ")&&document.querySelector('#prompt-dirty').textContent.includes('已保存')")
    reconnect_to_model()
    ui.check('saved prompt survives server reconciliation', "document.querySelector('#prompt-override').value===" + json.dumps(base.PROMPT_TEXT))
    append_extra = '\nBROWSER-APPEND 原文  '
    append_prompt = base.PROMPT_TEXT + append_extra
    ui.select('#prompt-mode', 'append')
    ui.type('#prompt-override', append_extra)
    reconnect_to_model()
    ui.check('append mode and exact body survive reconciliation as dirty drafts', "document.querySelector('#prompt-mode').value==='append'&&document.querySelector('#prompt-override').value===" + json.dumps(append_prompt) + "&&document.querySelector('#prompt-dirty').textContent.includes('未保存')")
    ui.click('#prompt-save-btn')
    ui.check('prompt append persists server mode body and effective source without inference', "window.smokeObservations.rpc.some(x=>x.method==='session.prompt.set'&&x.params.mode==='append'&&x.params.prompt===" + json.dumps(append_prompt) + "&&x.result?.metadata?.prompt_mode==='append'&&x.result?.metadata?.system_prompt===" + json.dumps(append_prompt) + ")&&document.querySelector('#prompt-mode').value==='append'&&document.querySelector('#prompt-dirty').textContent.includes('追加')&&document.querySelector('#model-config-prompt_source').textContent==='会话追加'")
    reconnect_to_model()
    ui.check('saved append mode and body survive server reconciliation', "document.querySelector('#prompt-mode').value==='append'&&document.querySelector('#prompt-override').value===" + json.dumps(append_prompt) + "&&document.querySelector('#model-config-prompt_source').textContent==='会话追加'")
    capture_prompt_append(ui, output, append_prompt)
    base.wait_for('append panel desktop viewport restored', lambda: ui.js('return window.innerWidth>1000;'))
    _exercise_prompt_clear(ui, session_id, read_state, append_prompt, inherited_source)
    ui.click('#model-save-btn')
    ui.check('model selection persisted', "window.smokeObservations.rpc.some(x=>x.method==='session.model.select'&&x.params.selection.provider_id==='legacy'&&x.params.selection.model_id==='default'&&x.result)&&document.querySelector('#model-status').classList.contains('is-ok')")
    stopped('model and prompt settings keep stopped')
    count(3, 'settings do not resume or infer', 0)
    ui.click('#model-probe-btn')
    ui.check('manual GET probe JSON confirms no inference', "(()=>{try{const r=JSON.parse(document.querySelector('#model-probe-result').textContent);return r.reachable===true&&r.inference_called===false&&JSON.stringify(r).includes('browser-fixture');}catch{return false;}})()")
    count(3, 'probe exactly one GET no POST', 1)
    stopped('probe keeps stopped')
