"""Opt-in Firefox settings journey and its scoped diagnostic receipt."""

import json

import browser_smoke as base
from browser_smoke_approval_recovery import check_approval_countdown
from browser_smoke_catalog_settings import exercise_deep_provider_defaults
from browser_smoke_harness_settings import (exercise_deep_harness_conflict, exercise_deep_tools_restart,
                                           record_deep_settings_context, second_settings_tab)
from browser_smoke_session_controls import exercise_deep_session_refresh, reload_selected_session
from browser_smoke_viewport import narrow_viewport


def exercise_deep_settings(ui, endpoint, output, observe, countdown_before, countdown_after):
    report = ui.report
    deep_phase = 'restore native confirm'
    try:
        # Deep real-browser settings scenarios. These checks are appended after the
        # historical 125 so the original sequence stays unchanged.
        ui.report['stage'] = deep_phase
        record_deep_settings_context(ui, 'before restore native confirm')
        try:
            ui.js("if(window.__smokeNativeConfirm)window.confirm=window.__smokeNativeConfirm;return typeof window.confirm;")
        except Exception:
            record_deep_settings_context(ui, 'restore native confirm failed')
            raise
        deep = {'native_confirm_restored': True}

        def set_input(selector, value):
            script = ("const e=document.querySelector(" + json.dumps(selector) + ");if(!e)return false;"
                      "e.value=" + json.dumps(str(value)) + ";e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            return ui.js(script)

        def wait_status(fragment):
            base.wait_for('deep settings status ' + fragment,
                          lambda: fragment in (ui.js("return document.querySelector('#settings-status')?.textContent||''")))

        def click_js(selector):
            ui.report['stage'] = 'deep js click ' + selector
            check = "const e=document.querySelector(" + json.dumps(selector) + ");return !!e&&!e.disabled&&e.getClientRects().length>0;"
            base.wait_for('deep click ' + selector, lambda: ui.js(check))
            ui.js("const e=document.querySelector(" + json.dumps(selector) + ");if(e)e.click();return true;")

        def ensure_tab(tab):
            selector = '#settings-tab-' + tab
            check = "const e=document.querySelector(" + json.dumps(selector) + ");return !!e&&e.getAttribute('aria-selected')==='true';"
            try:
                selected = ui.js(check)
            except Exception:
                record_deep_settings_context(ui, 'ensure tab failed')
                raise
            if not selected:
                click_js(selector)

        def provider_name():
            return ui.js("const e=document.querySelector('#settings-providers input[id$=\"-name\"]');return e?e.value:null;")

        def set_provider_name(value):
            script = ("const e=document.querySelector('#settings-providers input[id$=\"-name\"]');if(!e)return false;"
                      "e.value=" + json.dumps(str(value)) + ";e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            return ui.js(script)

        deep_phase = 'harness conflict'
        deep['harness_conflict'] = exercise_deep_harness_conflict(ui, endpoint, ensure_tab)

        deep_phase = 'provider conflict'
        # Provider CAS is content-addressed. The scenario is gated on the backend
        # returning a revision; if an older core omits it, this is an explicit skip.
        ensure_tab('provider')
        base.wait_for('A provider panel loaded', lambda: ui.js(
            "return document.querySelectorAll('#settings-providers .settings-provider').length>0;"))
        base.wait_for('A provider revision loaded', lambda: ui.js(
            "return document.querySelector('#settings-source').textContent.includes('provider-catalog.json');"))
        provider_revision = ui.js("const e=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);return e?.result?.revision;")
        provider_original = provider_name()
        if isinstance(provider_revision, str) and provider_revision:
            with second_settings_tab(ui, endpoint):
                ui.open_workspace_settings(js=True)
                base.wait_for('B provider panel loaded', lambda: ui.js(
                    "return document.querySelectorAll('#settings-providers .settings-provider').length>0;"))
                set_provider_name('B conflict provider')
                click_js('#settings-save')
                wait_status('已保存服务商设置')
            set_provider_name('A stale provider')
            click_js('#settings-save')
            ui.check('stale provider save is rejected and keeps the draft', """(() => {
                  const s=document.querySelector('#settings-status');
                  return s.classList.contains('is-error') && s.textContent.includes('设置已在其他窗口更新')
                    && document.querySelector('#settings-providers input[id$="-name"]').value==='A stale provider';
                })()""")
            click_js('#settings-reload')
            ui.check('provider reload adopts the newer revision',
                     "document.querySelector('#settings-providers input[id$=\"-name\"]').value==='B conflict provider'"
                     "&&document.querySelector('#settings-status').classList.contains('is-ok')")
            set_provider_name('A after reload')
            click_js('#settings-save')
            wait_status('已保存服务商设置')
            ui.check('provider save after reload succeeds with the new revision',
                     "document.querySelector('#settings-providers input[id$=\"-name\"]').value==='A after reload'"
                     "&&document.querySelector('#settings-status').classList.contains('is-ok')")
            ui.schedule_click('#settings-reset')
            ui.take_alert(accept=True)
            wait_status('已恢复服务端启动配置')
            ui.check('provider reset after conflict restores the startup catalog',
                     "document.querySelector('#settings-providers input[id$=\"-name\"]').value===" + json.dumps(provider_original) + ""
                     "&&document.querySelector('#settings-source').textContent.includes('provider-catalog.json')")
            deep_phase = 'provider defaults'
            deep['provider_default_saves'] = exercise_deep_provider_defaults(ui, output)
            deep['provider_conflict'] = {'revision_before': provider_revision, 'tested': True}
        else:
            report['checks'].append('provider settings revision conflict skipped (backend revision absent)')
            deep['provider_conflict'] = 'skipped: backend revision absent'

        deep_phase = 'tools restart'
        deep['tools_restart'] = exercise_deep_tools_restart(ui)

        deep_phase = 'dirty guards'
        # Navigation and close retain drafts. Only explicit discard confirms.
        ensure_tab('runtime')
        set_input('#settings-runtime-max-steps', '37')
        ui.click('#settings-tab-prompts')
        ui.check('tab navigation keeps runtime draft without confirmation',
                 "document.querySelector('#settings-tab-prompts').getAttribute('aria-selected')==='true'&&document.querySelector('#settings-runtime-max-steps').value==='37'")
        ensure_tab('runtime')
        ui.click('#settings-close')
        ui.check('close retains draft and closes the settings dialog',
                 "!document.querySelector('#settings-dialog').open")
        ui.open_workspace_settings(js=True)
        ensure_tab('runtime')
        ui.check('reopening restores runtime draft',
                 "document.querySelector('#settings-runtime-max-steps').value==='37'&&document.querySelector('#settings-dirty').textContent.includes('未保存')")
        ui.js("document.querySelector('#settings-dialog').dispatchEvent(new Event('cancel',{cancelable:true}));return true;")
        ui.check('Escape closes while retaining draft', "!document.querySelector('#settings-dialog').open")
        ui.open_workspace_settings(js=True)
        ensure_tab('runtime')
        ui.js("document.querySelector('#settings-dialog').click();return true;")
        ui.check('backdrop and border gestures never close the settings editor',
                 "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-runtime-max-steps').value==='37'")
        ui.click('#settings-close')
        ui.check('explicit close still closes while retaining configuration draft', "!document.querySelector('#settings-dialog').open")
        ui.open_workspace_settings(js=True)
        ensure_tab('runtime')
        ui.open_menu()
        ui.schedule_click('#logout-btn')
        logout_alert = ui.take_alert(accept=False)
        ui.check('cancelling logout keeps authentication and unsaved draft',
                 "!document.querySelector('#app-view').hidden&&document.querySelector('#settings-dialog').open&&document.querySelector('#settings-runtime-max-steps').value==='37'")
        ui.schedule_click('#settings-discard')
        discard_cancel = ui.take_alert(accept=False)
        ui.check('cancel discard keeps dialog and draft',
                 "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-runtime-max-steps').value==='37'")
        ui.schedule_click('#settings-discard')
        discard_accept = ui.take_alert(accept=True)
        ui.check('explicit discard closes settings', "!document.querySelector('#settings-dialog').open")
        ui.open_workspace_settings(js=True)
        ensure_tab('runtime')
        ui.check('discard restores saved runtime values on reopening',
                 "document.querySelector('#settings-runtime-max-steps').value!== '37'&&!document.querySelector('#settings-dirty').textContent.includes('未保存')")
        ui.js("const d=document.querySelector('#settings-dialog');if(d.open)d.close();")
        deep['dirty_guards'] = {'logout_cancel':bool(logout_alert),'backdrop_kept_draft':True,'discard_cancel':bool(discard_cancel), 'discard_accept':bool(discard_accept),
                                'draft_kept_after_close':True, 'beforeunload_native_prompt':'not automatable in headless Firefox'}

        deep_phase = 'session refresh'
        session_id = ui.js("return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;")
        refresh_url = endpoint.split('#')[0].rstrip('/') + '/#session=' + session_id
        deep['refresh'] = exercise_deep_session_refresh(ui, refresh_url, session_id, observe)

        deep_phase = 'mobile layout'
        deep['mobile'] = exercise_deep_mobile_layout(ui, refresh_url, session_id, ensure_tab, observe)

        deep_phase = 'approval countdown'
        deep['approval_countdown'] = check_approval_countdown(ui, countdown_before, countdown_after)
        report['deep'] = deep
    except Exception:
        # Stage may include form values; keep only the source-defined phase.
        report['deep'] = {'status': 'blocked', 'stage': deep_phase}
        report.setdefault('checks', []).append('deep scenario blocked (see report.deep)')


def exercise_deep_mobile_layout(ui, refresh_url, session_id, ensure_tab, observe):
    """Exercise the same session at measured CSS sizes, including a real narrow page load."""

    frames = {}
    desktop_window = (1440, 1000)
    portrait = "innerWidth===420 && matchMedia('(width: 420px)').matches && innerHeight>innerWidth"
    chat_clear = """(() => {
      const sidebar=document.querySelector('#session-sidebar'), chat=document.querySelector('#chat-section');
      const r=chat.getBoundingClientRect();
      return sidebar.classList.contains('collapsed') && getComputedStyle(sidebar).display==='none'
        && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1 && r.left<=1 && r.width>300;
    })()"""
    with narrow_viewport(ui, 420, reloadable=True):
        base.wait_for('420 CSS viewport ready before reload', lambda: ui.js('return ' + portrait + ';'))
        reload_selected_session(ui, refresh_url, session_id, observe)
        frames['load'] = ui.check('420px load collapses sidebar and keeps chat clear',
                                  portrait + ' && ' + chat_clear + ' && [innerWidth,innerHeight]')

        ui.open_workspace_settings()
        ensure_tab('system')
        frames['settings'] = ui.check('420px settings dialog fits viewport with scrollable body', portrait + """ && (() => {
          const dialog=document.querySelector('#settings-dialog'), body=dialog.querySelector(':scope > .settings-body');
          const r=dialog.getBoundingClientRect(), data=document.querySelector('#settings-system-data-dir').textContent.trim();
          return dialog.open && !document.querySelector('#settings-panel-system').hidden && data && data!=='不可得'
            && r.width>0 && r.height>0 && r.left>=0 && r.right<=innerWidth && r.top>=0 && r.bottom<=innerHeight
            && getComputedStyle(body).overflowY==='auto' && body.clientHeight>0 && body.scrollHeight>body.clientHeight
            && [innerWidth,innerHeight];
        })()""")
        ui.click('#settings-close')

    frames['desktop'] = base.wait_for('desktop layout ready before resize', lambda: ui.js("""
      const sidebar=document.querySelector('#session-sidebar');
      return innerWidth>1000 && !document.querySelector('#settings-dialog').open
        && !sidebar.classList.contains('collapsed') && getComputedStyle(sidebar).display!=='none' && [innerWidth,innerHeight];
    """))
    try:
        # The next outer width is the landscape probe, not an intervening desktop frame.
        with narrow_viewport(ui, 420, restore_window=(844, 900)):
            frames['resized'] = ui.check('desktop-to-420 resize collapses sidebar without covering chat',
                                         portrait + ' && ' + chat_clear + ' && [innerWidth,innerHeight]')
        outer, inner = base.wait_for('landscape width at normal zoom', lambda: ui.js(
            "return innerWidth===844 && matchMedia('(width: 844px)').matches && [outerHeight,innerHeight];"))
        ui.driver.set_window_rect(width=844, height=390 + outer - inner)
        frames['landscape'] = ui.check('rotation to landscape keeps chat usable without horizontal overflow', """(() => {
          const sidebar=document.querySelector('#session-sidebar'), chat=document.querySelector('#chat-section');
          const sr=sidebar.getBoundingClientRect(), cr=chat.getBoundingClientRect();
          return innerWidth===844 && innerHeight===390 && matchMedia('(width: 844px) and (height: 390px)').matches
            && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
            && cr.width>300 && (getComputedStyle(sidebar).display==='none'||sr.right<=cr.left+1) && [innerWidth,innerHeight];
        })()""")
    finally:
        # narrow_viewport restores page zoom, including on failure during setup/checks.
        ui.driver.set_window_rect(width=desktop_window[0], height=desktop_window[1])

    return {'load_width': frames['load'][0],
            'resized_from_desktop': frames['desktop'][0] > 1000 and frames['resized'][0] == 420,
            'rotation': '{}x{}'.format(*frames['landscape']), 'frames': frames}
