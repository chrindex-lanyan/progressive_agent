"""Default session model selection, prompt editing and explicit connection probe."""

import json

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport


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


def exercise_session_model(ui, output, stopped, count):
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
    ui.click('#prompt-clear-btn')
    ui.check('prompt clear null restores inheritance', "window.smokeObservations.rpc.some(x=>x.method==='session.prompt.set'&&x.params.prompt===null&&x.result?.metadata?.system_prompt===null&&x.result?.metadata?.prompt_mode==='override')&&document.querySelector('#prompt-override').value===''&&document.querySelector('#prompt-dirty').textContent.includes('继承')")
    ui.click('#model-save-btn')
    ui.check('model selection persisted', "window.smokeObservations.rpc.some(x=>x.method==='session.model.select'&&x.params.selection.provider_id==='legacy'&&x.params.selection.model_id==='default'&&x.result)&&document.querySelector('#model-status').classList.contains('is-ok')")
    stopped('model and prompt settings keep stopped')
    count(3, 'settings do not resume or infer', 0)
    ui.click('#model-probe-btn')
    ui.check('manual GET probe JSON confirms no inference', "(()=>{try{const r=JSON.parse(document.querySelector('#model-probe-result').textContent);return r.reachable===true&&r.inference_called===false&&JSON.stringify(r).includes('browser-fixture');}catch{return false;}})()")
    count(3, 'probe exactly one GET no POST', 1)
    stopped('probe keeps stopped')
