"""Settings-only browser journeys for Provider continuation and capabilities."""

import json
import os

import browser_smoke as base


MODES = (
    'PA_SMOKE_RESPONSES_DYNAMIC_TOOLS',
    'PA_SMOKE_RESPONSES_CONFIGURATION_UPDATES',
    'PA_SMOKE_RESPONSES_UNENCRYPTED_REASONING',
    'PA_SMOKE_ANTHROPIC_THINKING',
    'PA_SMOKE_CAPABILITY_MATRIX',
)


def exercise_provider_continuation_settings(ui, endpoint, token, fixture, output, report, observe):
    report['stage'] = 'Provider continuation settings'
    report['boundaries'] = {'real_provider_calls': 0, 'settings_only': True}
    with fixture.lock:
        before = (fixture.count, fixture.probes)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('provider settings login ready', "!document.querySelector('#app-view').hidden")
    ui.open_workspace_settings()
    ui.click('#settings-tab-provider')
    ui.check('provider settings loaded', "!!document.querySelector('#settings-providers .settings-provider')")
    ui.js("window.confirm=()=>true;return true;")
    if os.environ.get('PA_SMOKE_CAPABILITY_MATRIX') == '1':
        exercise_capability_matrix(ui, report, output)
        base.require(report['capability_matrix'].get('four_profiles_read_only') is True,
                     'adapter capability matrix was not exercised')
    elif os.environ.get('PA_SMOKE_ANTHROPIC_THINKING') == '1':
        exercise_anthropic_thinking_settings(ui, report, output)
        base.require(report['anthropic_thinking_settings'].get('save_reload_modes_reset') is True,
                     'Anthropic thinking settings were not exercised')
    elif os.environ.get('PA_SMOKE_RESPONSES_UNENCRYPTED_REASONING') == '1':
        exercise_responses_feature_settings(ui, report, output,
            field='responses_unencrypted_reasoning_replay', other='responses_dynamic_tools',
            label='允许 Responses 回放未加密推理', slug='unencrypted-reasoning-replay')
        base.require(report['responses_unencrypted_reasoning_replay_settings'].get('save_reload_disable_reset') is True,
                     'unencrypted reasoning replay settings were not exercised')
    else:
        if os.environ.get('PA_SMOKE_RESPONSES_CONFIGURATION_UPDATES') == '1':
            exercise_configuration_updates_settings(ui, report, output)
            base.require(report['responses_configuration_updates_settings'].get('save_reload_disable_reset') is True,
                         'configuration update settings were not exercised')
        exercise_dynamic_tools_settings(ui, report, output)
        base.require(report['responses_dynamic_tools_settings'].get('save_reload_disable_reset') is True,
                     'dynamic tools settings were not exercised')
    with fixture.lock:
        base.require((fixture.count, fixture.probes) == before, 'settings issued unexpected HTTP requests')
    ui.click('#settings-close')
    ui.check('provider settings close cleanly', "!document.querySelector('#settings-dialog').open")


def exercise_dynamic_tools_settings(ui, report, output=None):
    exercise_responses_feature_settings(ui, report, output,
        field='responses_dynamic_tools', other='responses_configuration_updates',
        label='启用 Responses 动态工具续接', slug='dynamic-tools')


def exercise_configuration_updates_settings(ui, report, output=None):
    exercise_responses_feature_settings(ui, report, output,
        field='responses_configuration_updates', other='responses_dynamic_tools',
        label='启用 Responses 思考挡位续接', slug='configuration-updates')


def exercise_responses_feature_settings(ui, report, output, *, field, other, label, slug):
    prefix = 'const field=' + json.dumps(field) + ';const other=' + json.dumps(other) + ';'

    def check(name, script):
        ui.check(name, '(() => {' + script + '})()')

    supported = ui.js(prefix + """const get=[...window.smokeObservations.rpc].reverse()
      .find(x=>x.method==='provider.settings.get'&&x.result);
      return Object.hasOwn(get?.result?.defaults?.model||{},field);""")
    if not supported:
        report[field + '_settings'] = {'skipped': 'Core model defaults omit this field'}
        return
    before = ui.js("return window.smokeObservations.rpc.filter(x=>['provider.test','provider.models.discover','session.submit'].includes(x.method)).length;")
    original_profile = ui.js("return document.querySelector('#settings-providers select[id$=\"-profile\"]').value;")
    selector = '#settings-providers input[id$="-' + field + '"]'

    def expand():
        ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
          if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
          for(const detail of document.querySelectorAll('#settings-providers details'))detail.open=true;
          for(const toggle of document.querySelectorAll('#settings-providers .settings-model-toggle[aria-expanded="false"]'))toggle.click();
          return true;""")

    expand()
    ui.select('#settings-providers select[id$="-profile"]', 'open_ai_responses')
    expand()
    check(slug + ' default-off and explicitly labeled', prefix + """const box=document.querySelector('input[id$="-'+field+'"]');
      return !!box && !box.checked && document.querySelector('label[for="'+box.id+'"]')
        .textContent.includes(""" + json.dumps(label) + ");")
    ui.js("""const box=document.querySelector('#settings-providers input[id$="-thinking"]');
      box.checked=true;box.dispatchEvent(new Event('change',{bubbles:true}));return true;""")
    fields = '#settings-providers '
    ui.type(fields + 'input[id$="-reasoning-alias"]', 'careful')
    ui.click(fields + 'button[id$="-reasoning-add-alias"]')
    check(slug + ' identifies the unmapped declared level', "return document.querySelector('p[id$=\"-reasoning-status\"]').textContent.includes('待补配置：careful');")
    ui.select(fields + 'select[id$="-effort-careful"]', 'medium')
    ui.select(fields + 'select[id$="-reasoning-preset"]', 'high')
    ui.click(fields + 'button[id$="-reasoning-add-preset"]')
    ui.select(fields + 'select[id$="-default_thinking_level"]', 'careful')
    check(slug + ' declares both levels without a JSON field', "return document.querySelector('p[id$=\"-reasoning-status\"]').textContent.includes('已配为会话挡位：careful、high')&&!document.querySelector('textarea[id$=\"-thinking_level_mapText\"]');")
    ui.click(selector)
    ui.click('#settings-save')
    check(slug + ' saves and reloads independently with effort mapping', prefix + """const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
      const provider=get?.result?.catalog?.providers?.legacy;
      const model=provider?.models?.default;
      const box=document.querySelector('input[id$="-'+field+'"]');
      return provider?.profile==='open_ai_responses' && model?.[field]===true && model?.[other]===false
        && model.thinking_level_map.careful.reasoning_effort==='medium'
        && model.thinking_levels.includes('high') && !Object.hasOwn(model.thinking_level_map,'high')
        && box?.checked===true
        && document.querySelector('#settings-status').classList.contains('is-ok');""")
    if slug == 'configuration-updates':
        ui.click('#settings-close')
        if ui.js("return !document.querySelector('#session-title').getClientRects().length;"):
            ui.click('#create-session-toggle')
        ui.type('#session-title', 'Responses 挡位验收')
        ui.click('#create-session-btn')
        ui.check('Responses fixture has selected its new session', "document.querySelector('#chat-title').textContent==='Responses 挡位验收'")
        ui.panel('#model-panel')
        ui.js("document.querySelector('#thinking-level').closest('details').open=true; return true;")
        ui.check('Responses model exposes inherit plus both configured levels', "(()=>{const select=document.querySelector('#thinking-level'); return !select.disabled && [...select.options].map(o=>o.value).join(',')===',careful,high';})()")
        ui.select('#thinking-level', 'high')
        ui.click('#thinking-save-btn')
        ui.check('Responses session explicitly saves high without a model call', "document.querySelector('#thinking-level').value==='high'&&document.querySelector('#thinking-effective').textContent.includes('已保存覆盖：高')&&window.smokeObservations.rpc.some(row=>row.method==='session.thinking.set'&&row.params.level==='high'&&row.result)")
        ui.close_inspector()
        ui.open_workspace_settings()
        ui.click('#settings-tab-provider')
    expand()
    if output is not None:
        for suffix, width in [('desktop', 1440), ('narrow', 438)]:
            ui.driver.set_window_rect(width=width, height=1000)
            ui.js(prefix + "document.querySelector('input[id$=\"-'+field+'\"]').scrollIntoView({block:'center'});return true;")
            check(slug + ' ' + suffix + ' option visible', prefix + """const box=document.querySelector('input[id$="-'+field+'"]');
              const rect=document.querySelector('label[for="'+box.id+'"]')?.getBoundingClientRect();
              const body=box.closest('.settings-body').getBoundingClientRect();
              return box.checked && rect.left>=0 && rect.right<=innerWidth && rect.top>=body.top && rect.bottom<=body.bottom;""")
            ui.snapshot(output, 'responses-' + slug + '-' + suffix, width, 1000, follow_bottom=False)
        ui.check(slug + ' fits narrow layout', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-dialog').scrollWidth<=document.querySelector('#settings-dialog').clientWidth+1")
        ui.driver.set_window_rect(width=1440, height=1000)
    ui.click(selector)
    ui.click('#settings-save')
    check(slug + ' can be disabled and reloaded', prefix + """const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
      return get?.result?.catalog?.providers?.legacy?.models?.default?.[field]===false
        && document.querySelector('input[id$="-'+field+'"]')?.checked===false;""")
    ui.click('#settings-reset')
    check(slug + ' reset restores original profile and disabled features', prefix + """const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
      const model=get?.result?.catalog?.providers?.legacy?.models?.default;
      return get?.result?.catalog?.providers?.legacy?.profile===""" + json.dumps(original_profile) + """
        && model?.[field]===false && model?.[other]===false;""")
    after = ui.js("return window.smokeObservations.rpc.filter(x=>['provider.test','provider.models.discover','session.submit'].includes(x.method)).length;")
    base.require(before == after, slug + ' settings unexpectedly called a provider or submitted work')
    report[field + '_settings'] = {'save_reload_disable_reset': True, 'independent': True, 'provider_calls': 0}


def exercise_capability_matrix(ui, report, output):
    def expand():
        ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
          if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
          const support=card.querySelector('.settings-adapter-capabilities');if(support)support.open=true;
          for(const toggle of document.querySelectorAll('#settings-providers .settings-model-toggle[aria-expanded="false"]'))toggle.click();
          return true;""")

    ui.check('capability matrix comes from current Core without changing declarations', """(() => {
      const result=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result)?.result;
      window.__matrixCatalog=JSON.stringify(result?.catalog);
      window.__matrixOriginalProfile=result?.catalog?.providers?.legacy?.profile;
      return result?.adapter_capabilities?.version===1 && result.adapter_capabilities.profiles.length===4
        && result.adapter_capabilities.scope==='adapter_implementation'
        && result.adapter_capabilities.unsupported_behavior==='reject'
        && !Object.hasOwn(result.catalog,'adapter_capabilities');
    })()""")
    for profile, expected in [('open_ai', '文本历史'), ('deep_seek', '保留思考正文'),
                              ('open_ai_responses', '完整加密原项'), ('anthropic_messages', '完整思考、签名与脱敏块')]:
        expand()
        ui.select('#settings-providers select[id$="-profile"]', profile)
        expand()
        ui.check('capability matrix binds ' + profile, """(() => {
          const panel=document.querySelector('.settings-adapter-capabilities');
          return panel?.open && panel.querySelectorAll('tr').length===12
            && panel.textContent.includes(""" + json.dumps(expected) + """)
            && panel.textContent.includes(""" + json.dumps('图片输入尚未接通，请求会被拒绝' if profile == 'deep_seek' else '图片输入已接通；须确认模型支持') + """)
            && !panel.querySelector('input,button,select');
        })()""")
    for label, width in [('desktop', 1440), ('narrow', 438)]:
        ui.driver.set_window_rect(width=width, height=1000)
        for position in ['top', 'bottom']:
            ui.js("""const panel=document.querySelector('.settings-adapter-capabilities');
              const target=""" + ("panel.querySelector('summary')" if position == 'top' else "panel.querySelector('tr:last-child')")
                  + ";target.scrollIntoView({block:'" + ('start' if position == 'top' else 'end') + "'});return true;")
            ui.snapshot(output, 'capability-matrix-' + label + '-' + position, width, 1000, follow_bottom=False)
        ui.check('capability matrix ' + label + ' fits without horizontal overflow', """(() => {
          const table=document.querySelector('.settings-adapter-capabilities table'),rect=table.getBoundingClientRect();
          return rect.left>=0 && rect.right<=innerWidth
            && document.documentElement.scrollWidth<=innerWidth+1
            && document.querySelector('#settings-dialog').scrollWidth<=document.querySelector('#settings-dialog').clientWidth+1;
        })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-reload')
    ui.check('capability matrix reload preserves saved model declarations', """(() => {
      const result=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result)?.result;
      return JSON.stringify(result?.catalog)===window.__matrixCatalog
        && document.querySelector('#settings-providers select[id$="-profile"]').value===window.__matrixOriginalProfile;
    })()""")
    ui.check('capability matrix performs no writes or provider operations', """window.smokeObservations.rpc.every(x=>
      !['provider.settings.save','provider.settings.reset','provider.test','provider.models.discover','session.submit'].includes(x.method))""")
    report['capability_matrix'] = {'four_profiles_read_only': True, 'declarations_preserved': True,
                                  'provider_calls': 0, 'settings_writes': 0}


def exercise_anthropic_thinking_settings(ui, report, output):
    from marionette_driver.by import By

    def check(name, script):
        ui.check('Anthropic ' + name, '(() => {' + script + '})()')

    def expand():
        ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
          if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
          for(const detail of document.querySelectorAll('#settings-providers details'))detail.open=true;
          for(const toggle of document.querySelectorAll('#settings-providers .settings-model-toggle[aria-expanded="false"]'))toggle.click();
          return true;""")

    def set_field(suffix, value, tag='input'):
        selector = '#settings-providers ' + tag + '[id$="-' + suffix + '"]'
        ui.driver.find_element(By.CSS_SELECTOR, selector).clear()
        ui.type(selector, value)

    def set_mode(mode, budget=None):
        ui.select('#settings-providers select[id$="-mode-careful"]', mode)
        if budget is not None:
            set_field('budget-careful', str(budget))

    read_model = """const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
      const provider=get?.result?.catalog?.providers?.legacy;const model=provider?.models?.default;"""
    before = ui.js("return window.smokeObservations.rpc.filter(x=>['provider.test','provider.models.discover','session.submit'].includes(x.method)).length;")
    original_profile = ui.js("return document.querySelector('#settings-providers select[id$=\"-profile\"]').value;")
    expand()
    ui.select('#settings-providers select[id$="-profile"]', 'anthropic_messages')
    expand()
    compat = '#settings-providers input[id$="-anthropic_allow_empty_signature"]'
    check('empty-signature compatibility is explicit and off by default', """const box=document.querySelector(""" + json.dumps(compat) + """);
      const help=document.getElementById(box?.getAttribute('aria-describedby'));
      return !!box && !box.checked && box.labels[0]?.textContent.includes('允许 Anthropic 回放空签名思考')
        && help?.textContent.includes('新建会话');""")
    ui.click(compat)
    ui.js("""const box=document.querySelector('#settings-providers input[id$="-thinking"]');
      box.checked=true;box.dispatchEvent(new Event('change',{bubbles:true}));return true;""")
    for field, value in [('max_output_tokens', '8192'), ('output_tokens', '4096')]:
        set_field(field, value)
    ui.type('#settings-providers input[id$="-reasoning-alias"]', 'careful')
    ui.click('#settings-providers button[id$="-reasoning-add-alias"]')
    set_mode('adaptive')
    ui.select('#settings-providers select[id$="-effort-careful"]', 'high')
    ui.select('#settings-providers select[id$="-default_thinking_level"]', 'careful')
    ui.click('#settings-save')
    check('adaptive and empty-signature compatibility save and reload', read_model + """return provider?.profile==='anthropic_messages'
       && model?.anthropic_allow_empty_signature===true
      && model?.thinking_level_map?.careful?.anthropic_thinking?.type==='adaptive'
      && model.thinking_level_map.careful.reasoning_effort==='high'
      && document.querySelector('#settings-status').classList.contains('is-ok');""")
    expand()
    saves = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save').length;")
    set_mode('enabled', 4096)
    ui.click('#settings-save')
    check('equal-to-output budget blocked before RPC', "return document.querySelector('#settings-status').textContent.includes('思考预算') && window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save').length===" + str(saves) + ';')
    set_mode('enabled', 1024)
    ui.click('#settings-save')
    check('manual budget saves and reloads', read_model + """return model?.thinking_level_map?.careful?.anthropic_thinking?.type==='enabled'
      && model.thinking_level_map.careful.anthropic_thinking.budget_tokens===1024
      && model.output_tokens===4096 && model.max_output_tokens===8192
      && model.anthropic_allow_empty_signature===true
      && document.querySelector('#settings-status').classList.contains('is-ok');""")
    expand()
    for suffix, width in [('desktop', 1440), ('narrow', 438)]:
        ui.driver.set_window_rect(width=width, height=1000)
        ui.js("document.querySelector('#settings-providers input[id$=\"-thinking\"]').scrollIntoView({block:'center'});return true;")
        check(suffix + ' model switches are grouped without tall gaps', """const group=document.querySelector('#settings-providers .settings-model-checks');
          const checks=[...(group?.querySelectorAll('input[type="checkbox"]')??[])];
          const rows=checks.map(box=>box.getBoundingClientRect()).filter(rect=>rect.width>0&&rect.height>0)
            .map(rect=>rect.top).sort((a,b)=>a-b);
          return rows.length===4&&rows.every((top,i)=>i===0||top-rows[i-1]<=40);""")
        check(suffix + ' thinking checkbox aligns with label', """const box=document.querySelector('#settings-providers input[id$="-thinking"]');
          const label=box?.labels?.[0];if(!label)return false;
          const walker=document.createTreeWalker(label,NodeFilter.SHOW_TEXT);let text;
          while((text=walker.nextNode())&&!text.textContent.trim()){}
          if(!text)return false;const range=document.createRange();range.selectNodeContents(text);
          const boxRect=box.getBoundingClientRect(),textRect=range.getClientRects()[0];
          return !!textRect&&boxRect.width>0&&textRect.left>=boxRect.right
            && Math.abs((textRect.top+textRect.bottom-boxRect.top-boxRect.bottom)/2)<=7;""")
        ui.js("document.querySelector('input[id$=\"-budget-careful\"]').scrollIntoView({block:'center'});return true;")
        check(suffix + ' budget field and explanation visible', """const input=document.querySelector('input[id$="-budget-careful"]');
          const rect=input.getBoundingClientRect(),body=input.closest('.settings-body').getBoundingClientRect();
          return input.value==='1024' && rect.left>=0 && rect.right<=innerWidth
            && rect.top>=body.top && rect.bottom<=body.bottom
            && document.querySelector('label[for="'+input.id+'"]').textContent.includes('须小于输出预算');""")
        ui.snapshot(output, 'anthropic-thinking-' + suffix, width, 1000, follow_bottom=False)
    ui.check('Anthropic narrow layout fits', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-dialog').scrollWidth<=document.querySelector('#settings-dialog').clientWidth+1")
    ui.driver.set_window_rect(width=1440, height=1000)
    set_mode('adaptive')
    check('saved empty-signature option is checked', 'return document.querySelector(' + json.dumps(compat) + ')?.checked===true;')
    ui.click(compat)
    ui.click('#settings-save')
    check('switches back to adaptive and disables empty-signature compatibility', read_model + """return model?.thinking_level_map?.careful?.anthropic_thinking?.type==='adaptive'
      && !Object.hasOwn(model.thinking_level_map.careful.anthropic_thinking,'budget_tokens')
      && model.anthropic_allow_empty_signature===false;""")
    ui.click('#settings-reset')
    check('reset restores original profile and strict default', read_model + 'return provider?.profile===' + json.dumps(original_profile) + ' && model?.anthropic_allow_empty_signature===false;')
    after = ui.js("return window.smokeObservations.rpc.filter(x=>['provider.test','provider.models.discover','session.submit'].includes(x.method)).length;")
    base.require(before == after, 'Anthropic settings unexpectedly called a provider or submitted work')
    report['anthropic_thinking_settings'] = {'save_reload_modes_reset': True, 'invalid_budget_rejected': True,
                                           'empty_signature_compatibility': True,
                                           'graphical_editor': True, 'provider_calls': 0}
