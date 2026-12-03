"""Desktop and measured narrow frames for the default Firefox layout journeys."""

import json
from contextlib import contextmanager

import browser_smoke as base


@contextmanager
def layout_frames(ui, output, *, narrow):
    width, height = (420, 900) if narrow else (1440, 1000)

    def capture(name, *, verify=False):
        size = None
        if narrow:
            size = base.wait_for(name + ' exact CSS viewport', lambda: ui.js(
                "return innerWidth===420 && matchMedia('(width: 420px)').matches && [innerWidth,innerHeight];"))
        ui.snapshot(output, name, width, height, verify=verify, expected_size=size)
        return size

    if not narrow:
        ui.driver.set_window_rect(width=width, height=height)
        yield capture
        return

    with narrow_viewport(ui, width):
        yield capture


@contextmanager
def narrow_viewport(ui, width, *, restore_window=(1440, 1000), reloadable=False):
    """Reset zoom if needed and leave the requested outer window for the next step."""
    zoomed = True  # Setup may fail after changing Firefox's zoom.
    try:
        zoomed = ui.set_narrow_viewport(width, reloadable=True) if reloadable else ui.set_narrow_viewport(width)
        yield
    finally:
        try:
            if zoomed:
                (ui.set_site_zoom if reloadable else ui.set_page_zoom)(1)
        finally:
            ui.driver.set_window_rect(width=restore_window[0], height=restore_window[1])


def capture_viewport_target(ui, output, name, label, target_selector, section_selector, condition, *,
                            window_size=(438, 900), pane_selector='.settings-body', verify=False):
    """Measure the target at the requested CSS width and capture that frame without resizing."""
    width, height = window_size
    measured = ui.check(label, """((selector, sectionSelector, paneSelector, width) => {
      if(innerWidth!==width||!matchMedia('(width: '+width+'px)').matches)return false;
      const target=document.querySelector(selector), section=target?.closest(sectionSelector);
      const pane=section?.closest(paneSelector);
      if(!pane||!target.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}))return false;
      target.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
      const targetRect=target.getBoundingClientRect(), paneRect=pane.getBoundingClientRect();
      const visibleInPane=(node,r=node?.getBoundingClientRect())=>!!r&&r.width>0&&r.height>0
        &&r.left>=Math.max(0,paneRect.left)-1&&r.right<=Math.min(innerWidth,paneRect.left+pane.clientWidth)+1
        &&r.top>=Math.max(0,paneRect.top)-1&&r.bottom<=Math.min(innerHeight,paneRect.top+pane.clientHeight)+1
        &&node.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
      return [document.documentElement,pane,section].every(n=>n.scrollWidth<=n.clientWidth+1)
        &&visibleInPane(target,targetRect)&&(""" + condition + """)&&[innerWidth,innerHeight];
    })(""" + ','.join(map(json.dumps, (target_selector, section_selector, pane_selector, width))) + ')')
    ui.snapshot(output, name, width, height, verify=verify, preserve_scroll=True, expected_size=measured)
    return measured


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
        base.require(ui.js("return location.href===new URL(arguments[0],location.href).href && "
                           "location.hash==='#session='+arguments[1];", refresh_url, session_id),
                     'mobile reload must use the selected session URL')
        old_document = ui.js('return performance.timeOrigin;')
        # Re-navigating to the current fragment need not load a new document.
        ui.driver.refresh()
        base.wait_for('new mobile session document', lambda: ui.js(
            "return performance.timeOrigin!==arguments[0] && performance.getEntriesByType('navigation')[0]?.type==='reload';",
            old_document))
        observe(ui)
        base.wait_for('420 load restored selected session', lambda: ui.js(
            "return document.querySelector('#app-view')?.hidden===false && location.hash==='#session='+arguments[0] "
            "&& document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId===arguments[0];", session_id))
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
