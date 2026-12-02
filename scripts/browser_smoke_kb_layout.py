"""Measured narrow-viewport captures for settings dialogs, including workspace KB."""

import json


def snapshot_settings_438(ui, output, name, label, target_selector, section_selector, condition, *, tab_selector=None, verify=False):
    """Capture a visible settings target without resizing or scrolling again after measurement."""
    zoomed = True  # Setup may fail after changing the Firefox viewport.
    try:
        zoomed = ui.set_438px_viewport()
        if tab_selector is not None:
            ui.navigate_panel(target_selector)
            ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'nearest',inline:'nearest',behavior:'instant'});", tab_selector)
        measured = ui.check(label, """((selector, sectionSelector) => {
          if(innerWidth!==438||!matchMedia('(width: 438px)').matches)return false;
          const target=document.querySelector(selector), section=target?.closest(sectionSelector);
          const pane=section?.closest('.settings-body');
          if(!pane||!target.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}))return false;
          target.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
          const targetRect=target.getBoundingClientRect(), paneRect=pane.getBoundingClientRect();
          return [document.documentElement,pane,section].every(n=>n.scrollWidth<=n.clientWidth+1)
            &&targetRect.width>0&&targetRect.height>0
            &&targetRect.left>=Math.max(0,paneRect.left)-1&&targetRect.right<=Math.min(innerWidth,paneRect.left+pane.clientWidth)+1
            &&targetRect.top>=Math.max(0,paneRect.top)-1&&targetRect.bottom<=Math.min(innerHeight,paneRect.top+pane.clientHeight)+1
            &&target.contains(document.elementFromPoint(targetRect.x+targetRect.width/2,targetRect.y+targetRect.height/2))
            &&(""" + condition + """)&&[innerWidth,innerHeight];
        })(""" + json.dumps(target_selector) + ',' + json.dumps(section_selector) + ')')
        ui.snapshot(output, name, 438, 900, verify=verify, preserve_scroll=True, expected_size=measured)
        return measured
    finally:
        try:
            if zoomed:
                ui.set_page_zoom(1)
        finally:
            ui.driver.set_window_rect(width=1440, height=1000)


def snapshot_kb_438(ui, output, name, label, target_selector, section_selector, condition, *, verify=False):
    return snapshot_settings_438(ui, output, name, label, target_selector, section_selector, condition,
                                 tab_selector='#settings-tab-kb', verify=verify)
