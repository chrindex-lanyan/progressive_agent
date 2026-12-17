"""Default settings dialog layout and opt-in form alignment checks in Firefox."""

import json
import time

import browser_smoke as base
from browser_smoke_session_controls import assert_model_calls, login_and_create
from browser_smoke_viewport import capture_viewport_target, layout_frames, narrow_viewport, viewport_target_measurement


FORM_ALIGNMENT_MODE = 'PA_SMOKE_FORM_ALIGNMENT'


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
            active_top = ui.js("""
              const button=document.querySelector('#settings-tab-""" + tab + """');
              const top=button.getAttribute('aria-selected')==='true'
                ? document.querySelector('#settings-dialog > .settings-body').scrollTop : null;
              button.click();
              return top;
            """)
            time.sleep(0.35)
            ui.check('active settings tab stays inside the horizontal strip (' + name + '-' + tab + ')', """(() => {
              const strip=document.querySelector('#settings-tabs').getBoundingClientRect();
              const button=document.querySelector('#settings-tab-""" + tab + """');
              const panel=document.getElementById(button.getAttribute('aria-controls'));
              const rect=button.getBoundingClientRect();
              return button.getAttribute('aria-selected')==='true' && panel?.hidden===false
                && rect.width>0 && rect.left>=strip.left-1 && rect.right<=strip.right+1;
            })()""")
            if active_top is None:
                label, expected_top = 'settings body scroll resets to top on tab switch', 0
            else:
                label, expected_top = 'settings body retains scroll on active tab', active_top
            ui.check(label + ' (' + name + '-' + tab + ')', """(() => {
              const body=document.querySelector('#settings-dialog > .settings-body');
              return body.clientHeight>0 && body.scrollTop===""" + json.dumps(expected_top) + """
                && !document.querySelector('#settings-center-note').textContent.includes('write-only')
                && !document.querySelector('#settings-center-note').textContent.includes('TOML/ENV');
            })()""")
        if tab == 'ingress' and 'ingress.settings.get' in caps_now:
            ui.check('plugin settings fold manual editing and diagnostics by default (' + name + ')', """(() => {
              const read=document.querySelector('#settings-ingress-readonly-details');
              const edit=document.querySelector('#settings-ingress-edit-details');
              const form=document.querySelector('#settings-ingress-name');
              return !!read && read.open===false && !!edit && edit.open===false
                && !!form && edit.contains(form);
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


def exercise_form_alignment(ui, endpoint, token, fixture, output, report, observe):
    login_and_create(ui, endpoint, token, observe, 'Form alignment')
    ui.open_workspace_settings()
    ui.click('#settings-tab-runtime')
    dimensions = []

    for width in (1280, 960, 790, 438, 360):
        with narrow_viewport(ui, width, restore_window=(790, 900)):
            measurement = viewport_target_measurement(
                '#settings-panel-runtime .settings-grid-aligned', '#settings-panel-runtime', """(() => {
                  const a=target.querySelector('#settings-runtime-max-turn-seconds');
                  const b=target.querySelector('#settings-runtime-context-budget');
                  if(![a,b].every(n=>n?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})&&visibleInPane(n)))return false;
                  const left=a.getBoundingClientRect(), right=b.getBoundingClientRect();
                  const columns=Math.abs(left.left-right.left)>10, dialog=target.closest('dialog');
                  const intact=dialog.scrollWidth<=dialog.clientWidth+1&&target.scrollWidth<=target.clientWidth+1;
                  const aligned=width>700 ? columns&&Math.abs(left.top-right.top)<=1 : !columns&&right.top>=left.bottom-1;
                  return intact&&aligned&&{width:innerWidth,height:innerHeight,left:left.top,right:right.top,columns,intact};
                })()""", width=width)
            dimensions.append(base.wait_for(f'visible aligned budget inputs at {width} CSS px',
                                            lambda: ui.js('return ' + measurement)))
    ui.click('#settings-runtime-context-budget-help-trigger')
    ui.check('opening help preserves same-row input alignment', """(() => {
      const left=document.querySelector('#settings-runtime-max-turn-seconds').getBoundingClientRect();
      const right=document.querySelector('#settings-runtime-context-budget').getBoundingClientRect();
      return !document.querySelector('#settings-runtime-context-budget-help').hidden&&Math.abs(left.top-right.top)<=1;
    })()""")
    ui.js("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('Escape dismisses field help without closing settings', "document.querySelector('#settings-runtime-context-budget-help').hidden&&document.querySelector('#settings-dialog').open")
    ui.js("document.querySelector('#settings-compaction-advanced').open=true;return true;")
    ui.check('advanced compaction checkboxes are grouped and keep native size', """(() => {
      const a=document.querySelector('#settings-compaction-l1-enabled'),b=document.querySelector('#settings-compaction-l2-enabled');
      const r=a.getBoundingClientRect();return a.closest('.settings-inline-checks')===b.closest('.settings-inline-checks')
        &&r.width>0&&Math.abs(r.width-r.height)<=1;
    })()""")
    ui.click('#settings-tab-kb')
    ui.js("document.querySelector('#settings-kb-audit-details').open=true;return true;")
    ui.check('audit inputs align even with a wrapping UUID label', """(() => {
      const actor=document.querySelector('#settings-kb-audit-actor'),item=document.querySelector('#settings-kb-audit-item-id');
      const a=actor.getBoundingClientRect(),b=item.getBoundingClientRect();
      return a.width>0&&b.width>0&&Math.abs(a.left-b.left)>10&&Math.abs(a.top-b.top)<=1;
    })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-tab-provider')
    ui.check('provider switches load from the settings tab',
             "!!document.querySelector('#settings-providers .settings-provider')")
    ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
      if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
      return true;""")
    def capture_switches(name, label, size):
        return capture_viewport_target(
            ui, output, name, label, '#settings-providers .settings-provider-body:not([hidden]) .settings-toggle-group',
            '#settings-panel-provider', """(() => {
              const rows=[...target.closest('.settings-provider-body').querySelectorAll('.settings-toggle-row')];
              const dialog=target.closest('dialog');
              if(!rows.length||dialog.scrollWidth>dialog.clientWidth+1||target.scrollWidth>target.clientWidth+1)return false;
              const first=rows[0].querySelector('input[type=checkbox]');
              return !!first&&rows.every(row=>{
                const input=row.querySelector('input[type=checkbox]'), copy=row.querySelector('.settings-toggle-copy');
                if(!target.contains(row)||![input,copy].every(n=>n?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})&&visibleInPane(n)))return false;
                const r=input.getBoundingClientRect(), c=copy.getBoundingClientRect();
                return Math.abs(r.right-first.getBoundingClientRect().right)<=1&&r.left>=c.right-1&&c.width>80;
              });
            })()""", window_size=size)

    desktop = capture_switches('provider-switches-desktop', 'provider switches share one aligned group', (1440, 1000))
    with narrow_viewport(ui, 450):
        narrow = capture_switches('provider-switches-narrow',
                                  'provider switches stay reachable without horizontal overflow at 450px', (450, 900))
    assert_model_calls(fixture, 0)
    report['form_alignment'] = {'budget_geometry': dimensions, 'provider_switch_viewports': {'desktop': desktop, 'narrow': narrow},
                                'audit_actor_and_item_aligned': True,
                                'checkbox_native_size': True, 'provider_requests': 0}
