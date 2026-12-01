"""Provider catalog and read-only Ingress settings in the default Firefox journey."""

import json

import browser_smoke as base
from browser_smoke_provider_continuation import exercise_dynamic_tools_settings


def exercise_catalog_settings(ui, fixture, report, count):
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.open_menu()
    ui.check('provider settings entry visible and accessible', """(() => {
          const b=document.querySelector('#settings-btn');
          return !!b && !b.hidden && !b.disabled && b.getClientRects().length>0 &&
            b.getAttribute('aria-controls')==='settings-dialog' &&
            b.textContent.trim()==='设置' &&
            b.getAttribute('aria-expanded')==='false';
        })()""")
    models_before = ui.js("return document.querySelector('#model-provider').options.length;")
    ui.open_menu()
    ui.open_workspace_settings()
    ui.js("document.querySelector('#settings-tab-provider').click();return true;")
    ui.check('provider settings dialog loaded editable catalog', """(() => {
          const d=document.querySelector('#settings-dialog');
          const source=document.querySelector('#settings-source').textContent;
          return !!d && d.open &&
            document.querySelectorAll('#settings-providers .settings-provider').length>=1 &&
            source.includes('provider-catalog.json') &&
            document.querySelector('#settings-default-provider').value==='legacy' &&
            document.querySelector('#settings-default-model').value==='default';
        })()""")
    ui.check('settings advanced details start folded until requested', """(() => {
          const details=[...document.querySelectorAll('#settings-dialog details:not([data-tab-panel])')];
          return details.length>0 && details.every(item=>item.open===false);
        })()""")
    providers_before = ui.js("return document.querySelectorAll('#settings-providers .settings-provider').length;")
    ui.check('provider cards default collapsed and fold with a clear toggle', """(() => {
          const pick=()=>({toggle:document.querySelector('#settings-providers .settings-provider-toggle'),
            body:document.querySelector('#settings-providers .settings-provider-body')});
          let item=pick(); if(!item.toggle||!item.body)return false;
          const initial=item.body.hidden===true&&item.toggle.getAttribute('aria-expanded')==='false';
          item.toggle.click();
          item=pick();
          const expanded=item.body.hidden===false&&item.toggle.getAttribute('aria-expanded')==='true';
          item.toggle.click();
          item=pick();
          return initial&&expanded&&item.body.hidden===true&&item.toggle.getAttribute('aria-expanded')==='false';
        })()""")
    ui.check('provider labels are Chinese business names and direct key is write-only', """(() => {
          const labels=[...document.querySelectorAll('#settings-providers label')].map(x=>x.textContent).join(' ');
          const input=document.querySelector('#settings-providers input[type=password]');
          const note=document.querySelector('#settings-note').textContent;
          return labels.includes('服务商 ID') && labels.includes('协议类型') && labels.includes('接口地址') &&
            !labels.includes('Provider ID') && !labels.includes('Base URL') &&
            !!input && input.getAttribute('autocomplete')==='new-password' && input.value==='' &&
            input.placeholder.includes('服务端私有文件 0600，不回显') &&
            note.includes('只写') && note.includes('不回显');
        })()""")
    ui.check('provider profile choices include OpenAI Responses without changing the draft', """(() => {
          const select=document.querySelector('#settings-providers select[id$="-profile"]');
          const values=[...select.options].map(option=>option.value);
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const current=get?.result?.catalog?.providers?.legacy?.profile;
          return values.includes('deep_seek') && values.includes('open_ai') &&
            values.includes('open_ai_responses') && select.value===current;
        })()""")
    ui.check('provider profile choices include Anthropic Messages without changing the draft', """(() => {
          const select=document.querySelector('#settings-providers select[id$="-profile"]');
          const values=[...select.options].map(option=>option.value);
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const current=get?.result?.catalog?.providers?.legacy?.profile;
          return values.includes('anthropic_messages') && select.value===current;
        })()""")
    ui.check('direct API key input matches the core credentials capability', """(() => {
          const input=document.querySelector('#settings-providers input[type=password]');
          const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
          const supported=caps.includes('provider.settings.credentials');
          return !!input && input.disabled!==supported;
        })()""")
    ui.report['provider_probe'] = ui.js("""return (() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const limits=get?.result?.limits, defs=get?.result?.defaults;
          const card=document.querySelector('#settings-providers .settings-provider');
          const timeout=card?.querySelector('input[id$="-connect_timeout_ms"]');
          const context=card?.querySelector('input[id$="-context_window"]');
          return {hasDefaults:!!defs?.provider,hasModel:!!defs?.model,hasLimits:!!limits,
            disabled:document.querySelector('#settings-add-provider')?.disabled,
            note:document.querySelector('#settings-provider-template-note')?.textContent,
            timeoutMax:timeout?.max,contextMax:context?.max,limits,activeTab:document.querySelector('.settings-tab[aria-selected="true"]')?.id};
        })()""")
    ui.check('provider defaults/limits are consumed from Core for new templates and bounds', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const defs=get?.result?.defaults, limits=get?.result?.limits;
          const card=document.querySelector('#settings-providers .settings-provider');
          const timeout=card?.querySelector('input[id$="-connect_timeout_ms"]');
          const context=card?.querySelector('input[id$="-context_window"]');
          return !!defs?.provider && !!defs?.model && !!limits
            && document.querySelector('#settings-add-provider').disabled===false
            && document.querySelector('#settings-provider-template-note').textContent.includes('Core')
            && Number(timeout?.max)===limits.max_timeout_ms
            && Number(context?.max)===limits.max_tokens;
        })()""")
    ui.check('provider settings controls have labels', """(() => {
          const controls=[...document.querySelectorAll('#settings-dialog input,#settings-dialog select,#settings-dialog textarea')];
          return controls.length>0 && controls.every(e=>e.id && document.querySelector('label[for="'+e.id+'"]'));
        })()""")
    ui.driver.set_window_rect(width=420, height=900)
    ui.check('420px settings dialog has no horizontal overflow', """(() => {
          const dialog=document.querySelector('#settings-dialog');
          const body=dialog.querySelector(':scope > .settings-body');
          return dialog.getBoundingClientRect().width<=window.innerWidth
            && dialog.scrollWidth<=dialog.clientWidth+1
            && body.clientWidth>0 && body.scrollWidth<=body.clientWidth+1
            && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1;
        })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.check('provider diagnostics expose credential state without secret values', """(() => {
          const badges=[...document.querySelectorAll('#settings-providers .settings-provider .badge')]
            .map(x=>x.textContent);
          const text=document.querySelector('#settings-dialog').textContent;
          return badges.some(x=>x.includes('读取时凭据')) &&
            !/sk-[A-Za-z0-9]{8,}/.test(text) &&
            !/api[_-]?key\\s*[:=]\\s*[^\\s]/.test(text);
        })()""")
    ui.check('provider settings get carries environment names only', """(() => {
          const e=window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.get'&&x.result).at(-1);
          if(!e)return false;
          const providers=Object.values(e.result.catalog?.providers||{});
          return providers.length===""" + str(providers_before) + """ &&
            providers.every(p=>typeof p.api_key_env==='string' &&
              !('api_key' in p) && !('apiKey' in p));
        })()""")
    ui.click('#settings-add-provider')
    ui.check('new provider expands and offers cancel without delete', """(() => {
          const cards=[...document.querySelectorAll('#settings-providers .settings-provider')];
          const card=cards.at(-1);
          return cards.length===""" + str(providers_before + 1) + """
            && !!card.querySelector('.settings-cancel-new')
            && card.querySelector('.settings-provider-toggle').getAttribute('aria-expanded')==='true'
            && !card.querySelector('.settings-provider-head .settings-delete');
        })()""")
    # Exercise actual navigation/close without persisting this throwaway draft.
    ui.check('new DeepSeek preset exposes independent model and search controls', """(() => {
          const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);
          return !!card.querySelector('[id$="-plugin"]') && !!card.querySelector('[id$="-web_search"]');
        })()""")
    ui.js("const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);window.__presetDraftId=card.querySelector('[id$=\"-plugin\"]').id;const key=card.querySelector('[id$=\"-api-key\"]');key.value='fake-browser-unsaved-key';key.dispatchEvent(new Event('input',{bubbles:true}));return true;")
    preset_id = ui.js("return window.__presetDraftId;")
    ui.select('#' + preset_id, 'deepseek')
    ui.click('#' + preset_id.removesuffix('-plugin') + '-web_search')
    ui.click('#settings-tab-runtime')
    ui.click('#settings-tab-provider')
    provider_scroll_top = ui.set_settings_scroll(120)
    ui.click('#settings-close')
    ui.check('close keeps configuration draft without a confirmation', "!document.querySelector('#settings-dialog').open")
    ui.open_workspace_settings()
    ui.check('reopen keeps preset choices and clears the unsaved key', """(() => {
          const select=document.getElementById(window.__presetDraftId);
          const prefix=window.__presetDraftId.replace(/-plugin$/,'');
          return select?.value==='deepseek' && document.getElementById(prefix+'-web_search').checked
            && document.getElementById(prefix+'-api-key').value===''
            && document.querySelector('#settings-dirty').textContent.includes('未保存');
        })()""")
    ui.check('reopen preserves real provider expansion and scroll position', """(() => {
          const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);
          return !!card && !card.querySelector('.settings-provider-body').hidden
            && document.querySelector('#settings-dialog > .settings-body').scrollTop===""" + json.dumps(provider_scroll_top) + """
            && document.querySelector('#settings-dialog').open;
        })()""")
    ui.schedule_click('#settings-discard')
    ui.take_alert(accept=False)
    ui.check('cancelling discard keeps settings and draft', "document.querySelector('#settings-dialog').open&&!!document.getElementById(window.__presetDraftId)")
    ui.schedule_click('#settings-discard')
    ui.take_alert(accept=True)
    ui.check('confirming discard closes without saving', "!document.querySelector('#settings-dialog').open&&!window.smokeObservations.rpc.some(x=>x.method==='provider.settings.save')")
    ui.open_workspace_settings()
    ui.check('discarded new provider is absent after reload', "document.querySelectorAll('#settings-providers .settings-provider').length===" + str(providers_before))
    ui.click('#settings-add-provider')
    ui.click('#settings-providers .settings-cancel-new')
    ui.check('cancel new provider restores the unsaved card count', "document.querySelectorAll('#settings-providers .settings-provider').length===" + str(providers_before))
    ui.click('#settings-add-provider')
    ui.check('provider settings added throwaway provider', "document.querySelectorAll('#settings-providers .settings-provider').length==="
             + str(providers_before + 1) + "&&document.querySelectorAll('#settings-providers .settings-model').length>="
             + str(providers_before + 1))
    ui.click('#settings-collapse-all')
    ui.check('settings collapse-all closes provider bodies and advanced details', """(() => {
          const cards=[...document.querySelectorAll('#settings-providers .settings-provider')];
          return cards.every(card=>card.querySelector('.settings-provider-body').hidden===true)
            && [...document.querySelectorAll('#settings-dialog details:not([data-tab-panel])')].every(d=>d.open===false)
            && document.querySelector('#settings-status').textContent.includes('已收起');
        })()""")
    ui.click('#settings-save')
    ui.check('provider settings save refreshed model selectors', """(() => {
          const s=document.querySelector('#settings-status');
          return s.classList.contains('is-ok') && s.textContent.includes('已保存') &&
            document.querySelector('#model-provider').options.length===""" + str(models_before + 1) + """;
        })()""")
    ui.check('provider save re-reads full catalog before reporting success', """(() => {
          const calls=window.smokeObservations.rpc;
          const saveIndex=calls.map(x=>x.method).lastIndexOf('provider.settings.save');
          const getAfter=calls.findIndex((x,index)=>index>saveIndex&&x.method==='provider.settings.get'&&x.result);
          const s=document.querySelector('#settings-status');
          return saveIndex>=0 && getAfter>saveIndex && s.classList.contains('is-ok')
            && s.textContent.includes('已重新读取服务端目录')
            && document.querySelector('#settings-source').textContent.includes('provider-catalog.json');
        })()""")
    ui.check('provider settings save sent only catalog and env names', """(() => {
          const e=window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save'&&x.result).at(-1);
          if(!e)return false;
          const params=e.params||{};
          const providers=Object.values(params.catalog?.providers||{});
          const keys=Object.keys(params);
          return keys.every(k=>['catalog','expected_revision','credentials','clear_credentials'].includes(k)) && !!params.catalog &&
            (params.expected_revision===undefined||(typeof params.expected_revision==='string'?/^[A-Za-z0-9:_-]{8,256}$/.test(params.expected_revision):Number.isSafeInteger(params.expected_revision))) &&
            providers.length===""" + str(providers_before + 1) + """ &&
            providers.every(p=>typeof p.api_key_env==='string' &&
              !('api_key' in p) && !('apiKey' in p) && !('secret' in p) && !('token' in p));
        })()""")
    ui.js("window.confirm=()=>true;return true;")
    ui.click('#settings-reset')
    ui.check('provider settings reset restored server catalog', """(() => {
          const s=document.querySelector('#settings-status');
          return s.classList.contains('is-ok') && s.textContent.includes('已恢复') &&
            document.querySelector('#model-provider').options.length===""" + str(models_before) + """ &&
            document.querySelector('#settings-source').textContent.includes('provider-catalog.json');
        })()""")
    exercise_dynamic_tools_settings(ui, report)
    caps_now = ui.js("return (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);")
    if 'ingress.settings.get' in caps_now:
        ui.click('#settings-tab-ingress')
        base.wait_for('ingress settings current card loaded', lambda: ui.js(
            "return document.querySelector('#settings-ingress-current-name').textContent!=='不可得';"))
        ui.check('plugin settings tab shows read-only current and editable full ingress', """(() => {
              const panel=document.querySelector('#settings-panel-ingress');
              const current=panel.querySelector('section[aria-labelledby="settings-ingress-current-title"]')?.textContent||'';
              const controls=[...panel.querySelectorAll('input[id],textarea[id],select[id]')];
              const labels=[...panel.querySelectorAll('label')].map(x=>x.textContent).join(' ');
              return !panel.hidden && current.includes('当前进程信息（只读）')
                && /\\d+/.test(document.querySelector('#settings-ingress-current-args-count').textContent)
                && !document.querySelector('#settings-ingress-current-args')
                && controls.every(control => document.querySelector('label[for="'+control.id+'"]'))
                && labels.includes('启动参数（JSON 字符串数组，原样传递）')
                && (() => { try { const args=JSON.parse(document.querySelector('#settings-ingress-args').value); return Array.isArray(args)&&args.every(item=>typeof item==='string'); } catch { return false; } })()
                && labels.includes('环境变量白名单（一行一个变量名）')
                && document.querySelector('#settings-save').textContent==='保存插件'
                && document.querySelector('#settings-reset').textContent==='恢复启动配置'
                && !!document.querySelector('#settings-ingress-config')
                && !window.smokeObservations.rpc.some(x=>x.method==='ingress.settings.save'||x.method==='ingress.settings.reset');
            })()""")
        ui.driver.set_window_rect(width=420, height=900)
        ui.check('420px plugin form has no horizontal overflow', """(() => {
              const panel=document.querySelector('#settings-panel-ingress');
              const dialog=document.querySelector('#settings-dialog');
              return panel.scrollWidth<=panel.clientWidth+1
                && dialog.scrollWidth<=dialog.clientWidth+1
                && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1;
            })()""")
        ui.driver.set_window_rect(width=1440, height=1000)
        report['ingress_settings'] = {'tab': 'loaded read-only current + editable form', 'write': 'none'}
    else:
        report['checks'].append('plugin settings tab skipped (ingress.settings.get not advertised)')
    ui.click('#settings-close')
    ui.check('provider settings closed and collapsed', """(() => {
          const d=document.querySelector('#settings-dialog');
          const b=document.querySelector('#settings-btn');
          return !d.open && b.getAttribute('aria-expanded')==='false' && document.activeElement.id==='app-menu-btn';
        })()""")
    count(5, 'provider settings did not call model or probe', 1)
    with fixture.lock:
        base.require(fixture.rejected == 0 and fixture.errors == 0 and fixture.probe_rejected == 0,
                     'provider settings fixture side effects')
    report['checks'].append('provider settings fixture side effects zero')
    ui.check('provider settings page and observed RPC errors zero',
             "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>x.error||x.transportError)")
    report['provider_settings'] = {
        'models_options_before': models_before,
        'models_options_after_save': models_before + 1,
        'providers_before': providers_before,
        'providers_after_save': providers_before + 1,
        'source': 'config then settings then config; reset restored selectors',
    }
    return caps_now
