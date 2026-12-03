"""Direct settings entry, Provider catalog and managed Ingress checks in Firefox."""

import json
import re
import time

import browser_smoke as base
from browser_smoke_provider_continuation import exercise_dynamic_tools_settings
from browser_smoke_viewport import layout_frames


def direct_settings_tabs(caps):
    """Expected pages for an authenticated direct Core, never Workbench host pages."""
    caps = set(caps)
    tabs = []
    if {'provider.settings.get', 'provider.settings.save', 'provider.settings.reset'} <= caps:
        tabs.append('provider')
    if {'ingress.settings.get', 'plugin.status'} & caps:
        tabs.append('ingress')
    harness = {'harness.settings.get', 'harness.settings.save', 'harness.settings.reset'} <= caps
    if harness:
        tabs.extend(('runtime', 'prompts', 'tools'))
    if {'workspace.get', 'workspace.list', 'workspace.archive', 'workspace.restore'} <= caps:
        tabs.append('archive')
    if {'kb.observe', 'kb.categories', 'kb.tags', 'kb.items', 'kb.evidence',
        'kb.relations', 'kb.revisions', 'kb.search', 'grant.manage'} <= caps:
        tabs.append('kb')
    if harness:
        tabs.append('system')
    return tabs


def observed_capabilities(ui):
    caps_now = ui.js("return window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities ?? null;")
    base.require(isinstance(caps_now, list) and all(isinstance(c, str) for c in caps_now),
                 'missing or malformed system.info capabilities on current connection')
    return caps_now


def exercise_settings_entry(ui, output, fixture, report, count):
    caps_now = observed_capabilities(ui)
    tabs = direct_settings_tabs(caps_now)
    report['settings_menu_viewport'] = exercise_settings_layouts(ui, output, caps_now, tabs)
    if 'provider' in tabs:
        exercise_catalog_settings(ui, fixture, report, count, caps_now, tabs)
    else:
        if tabs:
            ui.check('shared settings entry available without Provider catalog', """(() => {
              const entry=document.querySelector('#settings-btn'), tab=document.querySelector('#settings-tab-provider');
              return !!entry && !entry.hidden && !entry.disabled && !!tab && tab.hidden && tab.disabled;
            })()""")
        else:
            ui.check('settings entry hidden without any settings capability',
                     "document.querySelector('#settings-btn').hidden && document.querySelector('#settings-btn').disabled")
        report['provider_settings'] = 'capabilities not advertised; skipped'
    return caps_now, tabs


def exercise_settings_layouts(ui, output, caps_now, tabs):
    layout_tabs = [tab for tab in ('provider', 'runtime', 'kb', 'ingress') if tab in tabs] or ['archive']
    if tabs:
        with layout_frames(ui, output, narrow=False) as capture:
            _exercise_settings_layout(ui, 'desktop-dialog', tabs, layout_tabs, caps_now, False, capture)
    with layout_frames(ui, output, narrow=True) as capture:
        if tabs:
            _exercise_settings_layout(ui, 'narrow-dialog', tabs, layout_tabs, caps_now, True, capture)
        return ui.check('narrow app menu does not cover the composer', """(() => {
          if(innerWidth!==420 || !matchMedia('(width: 420px)').matches || document.querySelector('#settings-dialog')?.open!==false)return false;
          const menu=document.querySelector('#app-menu-btn'), form=document.querySelector('#composer-form');
          const input=form?.querySelector('#composer-input');
          const rect=n=>n?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}) && n.getBoundingClientRect();
          const b=rect(menu), c=rect(form), t=rect(input);
          const inside=r=>r && r.width>0 && r.height>0 && r.left>=-1 && r.top>=-1 && r.right<=innerWidth+1 && r.bottom<=innerHeight+1;
          // The form's center can be empty space. Hit-test its actual text input instead.
          const hit=(n,r)=>n.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
          return [b,c,t].every(inside) && hit(menu,b) && hit(input,t) && (b.bottom<=c.top+1 || b.right<=c.left+1)
            && [innerWidth,innerHeight];
        })()""")


def _exercise_settings_layout(ui, name, tabs, layout_tabs, caps_now, narrow, capture):
    def snapshot(tab=None):
        image = name if tab is None else name + '-' + tab
        if not narrow:
            capture(image)
            return
        # Reopening settings need not select Provider. Observe the active panel;
        # only named tab frames must match a particular panel.
        panel = ui.check(image + ' shows its settings panel inside the viewport', """(() => {
          const dialog=document.querySelector('#settings-dialog[open]');
          const button=dialog?.querySelector('#settings-tabs [aria-selected="true"]');
          const panel=document.getElementById(button?.getAttribute('aria-controls'));
          if (!panel || !dialog.contains(panel) || !panel.checkVisibility()) return false;
          const r=dialog.getBoundingClientRect(), b=dialog.querySelector('.settings-body').getBoundingClientRect();
          const p=panel.getBoundingClientRect(), selected=button.id.slice('settings-tab-'.length);
          const expected=""" + json.dumps(tab) + """;
          return (!expected || selected===expected) && r.width>0 && r.height>0 && r.left>=-1 && r.top>=-1
            && r.right<=innerWidth+1 && r.bottom<=innerHeight+1
            && Math.min(b.right,p.right)>Math.max(b.left,p.left) && Math.min(b.bottom,p.bottom)>Math.max(b.top,p.top)
            && selected;
        })()""")
        size = capture(image)
        ui.report.setdefault('settings_layout_frames', {})[image] = {'tab': panel, 'viewport': size}

    time.sleep(0.2)
    ui.open_workspace_settings()
    time.sleep(0.5)
    snapshot()
    for tab in layout_tabs:
        ui.check('settings tab is available (' + tab + ')', "(()=>{const tab=document.querySelector('#settings-tab-" + tab + "');return !!tab&&!tab.hidden&&!tab.disabled;})()")
        if len(tabs) == 1:
            ui.check('single settings panel opens without a tab strip (' + name + '-' + tab + ')',
                     "document.querySelector('#settings-tabs').hidden && "
                     "document.querySelector('#settings-tab-" + tab + "').getAttribute('aria-selected')==='true' && "
                     "!document.querySelector('#settings-panel-" + tab + "').hidden")
        else:
            ui.js("document.querySelector('#settings-tab-" + tab + "').click(); return true;")
            time.sleep(0.35)
            ui.check('active settings tab stays inside the horizontal strip (' + name + '-' + tab + ')', """(() => {
              const strip=document.querySelector('#settings-tabs').getBoundingClientRect();
              const button=document.querySelector('#settings-tab-""" + tab + """');
              const panel=document.getElementById(button.getAttribute('aria-controls'));
              const rect=button.getBoundingClientRect();
              return button.getAttribute('aria-selected')==='true' && panel?.hidden===false
                && rect.width>0 && rect.left>=strip.left-1 && rect.right<=strip.right+1;
            })()""")
            ui.check('settings body scroll resets to top on tab switch (' + name + '-' + tab + ')', """(() => {
              const body=document.querySelector('#settings-dialog > .settings-body');
              return body.clientHeight>0 && body.scrollTop===0
                && !document.querySelector('#settings-center-note').textContent.includes('write-only')
                && !document.querySelector('#settings-center-note').textContent.includes('TOML/ENV');
            })()""")
        if tab == 'ingress' and 'ingress.settings.get' in caps_now:
            ui.check('plugin editable form is reachable while read-only details are folded (' + name + ')', """(() => {
              const read=document.querySelector('#settings-ingress-readonly-details');
              const form=document.querySelector('#settings-ingress-name');
              return !!read && read.open===false && !!form && form.getBoundingClientRect().height>0;
            })()""")
        elif tab == 'ingress':
            ui.check('status-only plugin panel exposes no settings actions (' + name + ')', """(() => {
              const read=document.querySelector('#settings-ingress-readonly-details');
              return !document.querySelector('#settings-panel-ingress').hidden && read?.open===false
                && !!read.querySelector('#settings-plugin-status-placeholder')
                && ['save','reset','reload'].every(id=>document.querySelector('#settings-'+id).hidden);
            })()""")
        snapshot(tab)
    ui.click('#settings-close')


def exercise_catalog_settings(ui, fixture, report, count, caps_now, tabs):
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
    open_provider_settings(ui, tabs)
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
    other = next((tab for tab in ('runtime', 'ingress', 'kb', 'archive') if tab in tabs), None)
    if other:
        ui.click('#settings-tab-' + other)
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


def exercise_plugin_status_read(ui, caps_now, report):
    """Open the Ingress tab for either read capability, without a lifecycle action."""
    can_read_ingress = 'ingress.settings.get' in caps_now
    can_read_status = 'plugin.status' in caps_now
    if not (can_read_ingress or can_read_status):
        return

    plugin_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-tab-ingress')
    plugin_help = '#settings-plugin-status-placeholder [aria-controls="settings-plugin-status-help"]'
    ui.click(plugin_help)
    ui.check('native plugin help explains the read-only view without adding an operation', """(() => {
      const box=document.querySelector('#settings-plugin-status-placeholder');
      const help=box?.querySelector('#settings-plugin-status-help');
      const trigger=box?.querySelector('button[data-field-help][aria-controls="settings-plugin-status-help"]');
      const operations=[...(box?.querySelectorAll('button')||[])].filter(b=>b!==trigger);
      return box?.closest('details')?.open===true && trigger?.getAttribute('aria-expanded')==='true'
        && help?.hidden===false && help.getClientRects().length>0 && getComputedStyle(help).visibility==='visible'
        && help.getAttribute('role')==='note' && help.textContent.includes('重启次数耗尽后进入失败终态')
        && help.textContent.includes('已由 Core 脱敏')
        && operations.map(b=>b.id).sort().join(',')==='settings-plugin-status-refresh,settings-plugin-status-restart'
        && operations.every(b=>!/(安装|升级|marketplace|停止|移除)/i.test(b.textContent))
        && !box.closest('#settings-panel-ingress')?.querySelector('[data-plugin-lifecycle]');
    })()""")
    # A pinned note can cover the refresh button in the scrolled viewport.
    ui.click(plugin_help)
    status_reply = None
    if can_read_status:
        base.wait_for('initial plugin status is ready for an explicit refresh', lambda: ui.js(
            "return window.smokeObservations.rpc.some(c=>c.method==='plugin.status'&&c.http===200&&c.result)"
            "&&!document.querySelector('#settings-plugin-status-refresh').disabled;"))
        refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#settings-plugin-status-refresh')
        status_reply = ui.check('fresh plugin status projects the current read-only snapshot and restart eligibility', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(refresh_mark) + """).filter(c=>c.method==='plugin.status');
          const get=calls[0], s=get?.result, canRestart=""" + json.dumps('plugin.restart' in caps_now) + """;
          const phases={starting:'启动中',running:'运行中',restarting:'重启中',stopped:'已停止',failed:'失败'};
          const summary=document.querySelector('#settings-plugin-status-summary');
          const list=document.querySelector('#settings-plugin-list');
          const refresh=document.querySelector('#settings-plugin-status-refresh');
          const restart=document.querySelector('#settings-plugin-status-restart');
          const note=document.querySelector('#settings-plugin-status-note');
          const visible=e=>e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible';
          if (calls.length!==1 || get.http!==200 || !get.params || Object.keys(get.params).length!==0
              || s?.read_only!==true || !Object.hasOwn(phases,s.state) || !Array.isArray(s.plugins)
              || !visible(summary) || !summary.textContent.startsWith('状态：'+phases[s.state])
              || !summary.textContent.includes('只读快照：是')
              || (s.restart_attempt!=null&&!summary.textContent.includes('重启次数：'+s.restart_attempt))
              || !note?.classList.contains('is-ok') || !visible(refresh) || refresh.disabled
              || !restart || restart.hidden!==!canRestart || Boolean(visible(restart))!==canRestart
              || restart.disabled!==!(canRestart && s.restart_supported===true)) return false;
          const cards=list.querySelectorAll(':scope > .settings-plugin-item');
          if (cards.length!==s.plugins.length || (s.state==='failed' && cards.length!==0)) return false;
          if (!cards.length) {
            const empty=list.querySelector(':scope > .empty');
            const copy=s.state==='failed'?'插件重启次数已耗尽，当前无可用插件，不会自动重试。'
              :'插件尚未就绪时列表可能为空；这里只显示当前托管插件。';
            return s.state!=='running' && visible(empty) && empty.textContent.startsWith(copy)
              && !list.textContent.includes('接入地址：') ? get : false;
          }
          const fallback='不可得（已脱敏）';
          return s.plugins.every((plugin,i)=>{
            const row=cards[i], {endpoint,authentication}=plugin;
            return typeof plugin.instance_id==='string' && plugin.instance_id.length>0 && visible(row)
              && plugin.state===s.state && row.querySelector('strong')?.textContent===(plugin.name??plugin.instance_id)
              && [...row.querySelectorAll('.badge')].some(b=>b.textContent===phases[s.state])
              && row.textContent.includes('实例标识：'+plugin.instance_id+' · 重启次数：'+plugin.restart_attempt)
              && (endpoint==null || (typeof endpoint==='string' && !/[@?#\x00-\x1f\x7f-\x9f]/.test(endpoint)))
              && (authentication==null || (typeof authentication==='string' && /^[a-z0-9_.-]{1,64}$/i.test(authentication))
                || authentication==='<authentication label unavailable>')
              && row.textContent.includes('已由 Core 脱敏')
              && row.textContent.includes('接入地址：'+(endpoint??fallback)+' · 认证方式：'+(authentication??fallback));
          }) ? get : false;
        })()""")['result']
    else:
        ui.check('unsupported plugin status is visible without offering refresh or restart', """(() => {
          const summary=document.querySelector('#settings-plugin-status-summary');
          const refresh=document.querySelector('#settings-plugin-status-refresh');
          const restart=document.querySelector('#settings-plugin-status-restart');
          return summary?.getClientRects().length>0 && summary.textContent==='Core 不支持读取插件状态。'
            && refresh?.disabled===true && restart?.hidden===true && restart.disabled;
        })()""")
    plugin_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).map(c=>c.method)"
                          ".filter(m=>m.startsWith('plugin.')||m.startsWith('ingress.'));", plugin_mark)
    allowed = {'plugin.status'}
    if can_read_ingress:
        allowed.update(('ingress.info', 'ingress.settings.get'))
    base.require(set(plugin_calls) <= allowed and ('plugin.status' in plugin_calls) == can_read_status,
                 'read-only plugin status sent a lifecycle action, write or unsupported status request')
    report['plugin_status_read'] = {
        'state': status_reply['state'] if status_reply is not None else 'unsupported',
        'instance_ids': [p['instance_id'] for p in status_reply['plugins']] if status_reply is not None else [],
        'explicit_refresh_reads': int(status_reply is not None), 'methods': plugin_calls,
    }


def open_provider_settings(ui, tabs):
    # The restart check can leave the dialog open on Ingress.
    if not ui.js("return document.querySelector('#settings-dialog').open;"):
        ui.open_workspace_settings()
    if len(tabs) > 1:  # A sole Provider page is already active; the strip is hidden.
        ui.click('#settings-tab-provider')


def enter_model_discovery(ui, caps, report):
    """Enter the direct Provider page before starting any discovery fixture."""
    tabs = direct_settings_tabs(caps)
    if 'provider.models.discover' not in caps:
        skipped = 'provider.models.discover not advertised'
    elif 'provider' not in tabs:
        skipped = 'provider settings tab unavailable'
    else:
        report['stage'] = 'provider model discovery'
        ui.driver.set_window_rect(width=1440, height=1000)
        open_provider_settings(ui, tabs)
        base.wait_for('provider discovery settings loaded', lambda: ui.js("""return (
          document.querySelector('#settings-dialog').open && !document.querySelector('#settings-panel-provider').hidden
          && document.querySelector('#settings-providers .settings-provider') !== null);"""))
        return True
    report['provider_model_discovery'] = {
        'skipped': skipped, 'reason': 'requires provider.models.discover and the Provider settings tab',
    }
    report['checks'].append('provider model discovery skipped (' + skipped + ')')
    return False


def require_single_confirmed_restart(calls):
    base.require(len(calls) == 1, f'expected one plugin.restart request, observed {len(calls)}')
    call = calls[0]
    params = call.get('params')
    base.require(isinstance(params, dict) and set(params) == {'confirm'} and params['confirm'] is True,
                 'plugin.restart must send only confirm:true')
    result = call.get('result')
    base.require(call.get('http') == 200 and call.get('error') is None
                 and isinstance(result, dict) and result.get('accepted') is True,
                 'plugin.restart did not return an accepted success response')


def exercise_plugin_restart(ui, caps, endpoint, token, output, observe):
    """Restart the fixture Ingress only on confirmation; return the endpoint for later journeys."""
    report = ui.report
    if not {'plugin.status', 'plugin.restart'} <= set(caps):
        report['plugin_restart'] = {'skipped': 'plugin.status/plugin.restart capability absent'}
        return endpoint

    ui.report['stage'] = 'explicit restart: reopen ingress status'
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-ingress')
    ui.js("const d=document.querySelector('#settings-ingress-readonly-details');"
          "if(d){d.open=true;d.scrollIntoView({block:'start'});}return true;")
    base.wait_for('restart control ready', lambda: ui.js(
        "const b=document.querySelector('#settings-plugin-status-restart');"
        "return !!b&&b.hidden===false&&!b.disabled;"))

    def current_instance():
        status = base.wait_for('current plugin.status snapshot', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(c=>c.method==='plugin.status'&&c.result).at(-1)?.result;"))
        plugins = status.get('plugins') or []
        instance = plugins[0].get('instance_id') if plugins and isinstance(plugins[0], dict) else None
        base.require(isinstance(instance, str) and bool(instance), 'plugin.status lacks an instance id')
        return status, instance

    old_status, old_instance = current_instance()
    base.require(old_status.get('restart_attempt') == 0, 'restart_attempts=0 precondition not observed')

    # The observer records a request before decoding its response. Keep pending and
    # failed attempts: counting only accepted replies would hide a double submit.
    mark = ui.js('return window.smokeObservations.rpc.length;')

    def restart_calls():
        return ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method==='plugin.restart');", mark)

    ui.js("window.__smokeRestartConfirmText='';"
          "window.confirm=(text)=>{window.__smokeRestartConfirmText=String(text??'');return false;};")
    ui.click('#settings-plugin-status-restart')
    base.wait_for('restart cancellation reported', lambda: ui.js(
        "return (document.querySelector('#settings-plugin-status-note')?.textContent||'').includes('已取消');"))
    cancel_count = len(restart_calls())
    base.require(cancel_count == 0, 'cancelled restart issued an RPC')
    report['checks'].append('explicit restart cancel sends zero RPC')
    ui.check('explicit restart confirmation describes disconnect and no auto reconnect',
             "window.__smokeRestartConfirmText.includes('重启当前托管')"
             "&&window.__smokeRestartConfirmText.includes('不会自动重连')")
    ui.js("window.confirm=()=>true;")
    ui.click('#settings-plugin-status-restart')
    ui.check('accepted restart is not treated as new running',
             "(() => { const n=document.querySelector('#settings-plugin-status-restart-note');"
             "const s=document.querySelector('#settings-plugin-status-summary');"
             "return !!n&&!n.hidden&&n.textContent.includes('已接受重启请求')"
             "&&!!s&&s.textContent.includes('重启已接受'); })()")

    base.wait_for('old ingress notification connection dropped', lambda: ui.js(
        "const s=document.querySelector('#connection-status')?.textContent||'';"
        "return s.includes('通知已断开')||s.includes('通知连接异常');"))

    def new_endpoint_from_core_log():
        path = output / 'core-backend.log'
        try:
            log_text = path.read_text(encoding='utf-8', errors='replace')
        except OSError:
            return None
        endpoints = re.findall(r'ingress restarted; endpoint=(http://127\.0\.0\.1:[0-9]+)', log_text)
        return next((value for value in reversed(endpoints) if value != endpoint), None)

    new_endpoint = base.wait_for('core log reports new ingress endpoint', new_endpoint_from_core_log)
    base.require(isinstance(new_endpoint, str) and new_endpoint != endpoint,
                 'core log did not report a different new ingress endpoint')

    # This is the last observation on the old page. The UI and old WebSocket have
    # settled and the Core has published its replacement endpoint.
    calls = restart_calls()
    require_single_confirmed_restart(calls)
    report['checks'].append('explicit restart sends exactly one confirm:true and accepted result')

    ui.report['stage'] = 'explicit restart: re-login new ingress'
    ui.driver.navigate(new_endpoint)
    base.wait_for('new ingress login form', lambda: ui.js("return !!document.querySelector('#token-input');"))
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    base.wait_for('new client logged in', lambda: ui.js(
        "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
    ui.check('new ingress login creates a connected client', "document.querySelector('#connection-status').textContent.includes('已连接')")

    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-ingress')
    new_status, new_instance = current_instance()
    base.require(new_instance != old_instance, 'restart did not create a different ingress instance')
    base.require(new_status.get('state') == 'running', 'new ingress is not running')
    base.require(new_status.get('restart_supported') is True, 'new ingress does not advertise restart_supported=true')
    ui.check('new ingress is a different running instance with restart_supported',
             "document.querySelector('#settings-plugin-status-summary')?.textContent.startsWith('状态：运行中')"
             "&&document.querySelector('#settings-plugin-list .settings-plugin-item')?.textContent.includes("
             + json.dumps('实例标识：' + new_instance + ' ·') + ")"
             "&&document.querySelector('#settings-plugin-status-restart')?.disabled===false")

    report['plugin_restart'] = {
        'old_instance': old_instance,
        'new_instance': new_instance,
        'instance_changed': new_instance != old_instance,
        'cancel_rpc_calls': cancel_count,
        'cancel_confirmation_shown': True,
        'confirm_rpc_calls': len(calls),
        'accepted_rpc_calls': len(calls),
        'accepted': True,
        'restart_attempt_zero': old_status.get('restart_attempt') == 0,
        'accepted_not_running': True,
        'old_connection_closed': True,
        'new_endpoint_from_core_log': True,
        'new_endpoint_differs': True,
        'relogin_new_client': True,
        'new_state': new_status.get('state'),
        'restart_supported': new_status.get('restart_supported'),
    }
    return new_endpoint


def _default_write_revision(calls, previous, target, *, action):
    """Validate just the catalog calls since the last action, without retaining a catalog."""
    method = 'reset' if action == 'reset' else 'save'
    methods = [method] if action == 'reject' else [method, 'get']
    base.require([row['method'] for row in calls] == methods, 'unexpected Provider settings calls for ' + action)
    write = calls[0]
    base.require(bool(previous) and write['expected'] == previous, 'Provider write used the wrong revision')
    if method == 'save':
        base.require(write['sent'] == target, 'Provider write sent the wrong default')
    if action == 'reject':
        base.require(write['error'] == [-32020, 'chat_vision_configuration'] and not write['revision'],
                     'expected the Core vision configuration rejection, not a revision conflict')
        return previous
    fresh = calls[1]
    revision = fresh['revision']
    base.require(isinstance(revision, str) and revision.strip() and revision != previous
                 and write['revision'] == revision and write['default'] == fresh['default'] == target
                 and write['error'] is None and fresh['error'] is None,
                 'Provider write and editable read-back must agree on the new revision and default')
    return revision


def exercise_deep_provider_defaults(ui, output):
    """One rejected draft, its correction and four consecutive default changes on the fixture catalog."""
    card = '#settings-providers .settings-provider'
    model = card + ' .settings-model'
    profile = card + ' select[id$="-profile"]'
    boot = ['legacy', 'default']
    cursor, initial = ui.check('Provider defaults start from the editable startup catalog', """(() => {
      const rpc=window.smokeObservations.rpc, get=rpc.findLast(x=>x.method==='provider.settings.get'&&x.result);
      const {revision,catalog}=get?.result??{};
      return typeof revision==='string' && revision.trim() && catalog?.default?.provider_id==='legacy'
        && catalog.default.model_id==='default' && [rpc.length,revision];
    })()""")
    revision = initial

    def record(action, target):
        nonlocal cursor, revision
        # Project only non-secret fields; never bring a transport config or credentials into the report.
        end, calls = ui.js("""const rpc=window.smokeObservations.rpc, target=d=>d?[d.provider_id,d.model_id]:null;
          return [rpc.length,rpc.slice(arguments[0]).filter(x=>x.method.startsWith('provider.settings.')).map(x=>({
            method:x.method.slice('provider.settings.'.length),expected:x.params?.expected_revision??null,
            sent:target(x.params?.catalog?.default),default:target(x.result?.catalog?.default),revision:x.result?.revision??null,
            error:x.error?[x.error.code,x.error.data?.code]:null}))];""", cursor)
        revision = _default_write_revision(calls, revision, target, action=action)
        cursor = end

    def expand(container, kind):
        if ui.js('return document.querySelector(arguments[0]).hidden;', container + ' .settings-' + kind + '-body'):
            ui.click(container + ' .settings-' + kind + '-toggle')

    def save(label, target):
        ui.click('#settings-save')
        ui.check(label, """(([p,m]) => {const s=document.querySelector('#settings-status');
          return s.classList.contains('is-ok') && s.textContent.includes('已重新读取服务端目录')
            && document.querySelector('#settings-default-provider').value===p
            && document.querySelector('#settings-default-model').value===m;
        })(""" + json.dumps(target) + ')')
        record('save', target)

    expand(card, 'provider')
    original = ui.js('return document.querySelector(arguments[0]).value;', profile)
    ui.select(profile, 'deep_seek')
    expand(model, 'model')
    vision = [model + ' input[id$="-' + name + '"]' for name in ('vision', 'vision_enabled')]
    changed = [selector for selector in vision if not ui.js('return document.querySelector(arguments[0]).checked;', selector)]
    for selector in changed:
        ui.click(selector)
    ui.click('#settings-save')
    ui.check('provider invalid default is a configuration error, not a stale revision', """(() => {
      const s=document.querySelector('#settings-status'), text=s.textContent;
      return s.classList.contains('is-error') && text.includes('当前协议不支持的视觉输入')
        && !text.includes('chat_vision_configuration') && !text.includes('设置已在其他窗口更新')
        && document.querySelector('#settings-dialog').open && document.querySelector('#settings-dirty').textContent.includes('未保存')
        && document.querySelector('#settings-providers select[id$="-profile"]').value==='deep_seek'
        && ['vision','vision_enabled'].every(k=>document.querySelector('.settings-model input[id$="-'+k+'"]').checked);
    })()""")
    record('reject', boot)

    for selector in reversed(changed):
        ui.click(selector)
    ui.select(profile, original)
    # Restoring the original controls may leave a clean draft; make a real edit before saving.
    ui.type(card + ' input[id$="-name"]', ' corrected')
    top = ui.set_settings_scroll(120)
    save('corrected default saves without a manual reload', boot)
    ui.check('corrected default save preserves settings layout', "!document.querySelector('.settings-provider-body').hidden"
             "&&document.querySelector('#settings-dialog[open] > .settings-body').scrollTop===" + json.dumps(top))

    ui.click(card + ' .settings-models-head button')
    added_model = ui.check('new default model has its own id', "document.querySelector('.settings-model:last-child input[id$=\"-id\"]').value")
    base.require(added_model != boot[1], 'expected a new model')
    ui.select('#settings-default-model', added_model)
    save('new default model survives save and fresh editable reload', [boot[0], added_model])
    ui.select('#settings-default-model', boot[1])
    save('default model can be changed back with the next fresh revision', boot)

    ui.click('#settings-add-provider')
    added = ui.check('new default Provider has its own model', """(() => {
      const card=document.querySelector('#settings-providers .settings-provider:last-child');
      const p=card.querySelector('input[id$="-id"]').value, m=card.querySelector('.settings-model input[id$="-id"]').value;
      return p && m && p!=='legacy' && [p,m];
    })()""")
    ui.select('#settings-default-provider', added[0])
    save('new default Provider survives save and fresh editable reload', added)
    ui.select('#settings-default-provider', boot[0])
    save('default Provider can be changed back with the next fresh revision', boot)

    with layout_frames(ui, output, narrow=True) as capture:
        ui.check('420px default Provider/model editor stays contained after consecutive saves', """(() => {
          const dialog=document.querySelector('#settings-dialog'), body=dialog.querySelector(':scope > .settings-body');
          return innerWidth===420 && dialog.open && dialog.getBoundingClientRect().width<=innerWidth
            && body.clientWidth>0 && [dialog,body,document.documentElement].every(e=>e.scrollWidth<=e.clientWidth+1)
            && document.querySelector('#settings-default-provider').value==='legacy'
            && document.querySelector('#settings-default-model').value==='default';
        })()""")
        capture('deep-provider-defaults-420')

    ui.schedule_click('#settings-reset')
    ui.take_alert(accept=True)
    ui.check('provider defaults reset restores the startup catalog', "document.querySelector('#settings-status').classList.contains('is-ok')"
             "&&document.querySelector('#settings-status').textContent.includes('已恢复服务端启动配置')"
             "&&document.querySelector('#settings-default-provider').value==='legacy' && document.querySelector('#settings-default-model').value==='default'")
    record('reset', boot)
    base.require(revision == initial, 'reset did not restore the startup Provider revision')
    return {'configuration_rejections': 1, 'successful_saves': 5, 'default_model_id': added_model, 'added_provider_id': added[0]}
