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
def narrow_viewport(ui, width, *, restore_window=(1440, 1000)):
    """Reset zoom if needed and leave the requested outer window for the next step."""
    zoomed = True  # Setup may fail after changing Firefox's zoom.
    try:
        zoomed = ui.set_narrow_viewport(width)
        yield
    finally:
        try:
            if zoomed:
                ui.set_page_zoom(1)
        finally:
            ui.driver.set_window_rect(width=restore_window[0], height=restore_window[1])


def capture_438_target(ui, output, name, label, target_selector, section_selector, condition, *,
                       pane_selector='.settings-body', verify=False):
    """Measure a visible target, then capture that same frame in an already narrow viewport."""
    measured = ui.check(label, """((selector, sectionSelector, paneSelector) => {
      if(innerWidth!==438||!matchMedia('(width: 438px)').matches)return false;
      const target=document.querySelector(selector), section=target?.closest(sectionSelector);
      const pane=section?.closest(paneSelector);
      if(!pane||!target.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}))return false;
      target.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
      const targetRect=target.getBoundingClientRect(), paneRect=pane.getBoundingClientRect();
      return [document.documentElement,pane,section].every(n=>n.scrollWidth<=n.clientWidth+1)
        &&targetRect.width>0&&targetRect.height>0
        &&targetRect.left>=Math.max(0,paneRect.left)-1&&targetRect.right<=Math.min(innerWidth,paneRect.left+pane.clientWidth)+1
        &&targetRect.top>=Math.max(0,paneRect.top)-1&&targetRect.bottom<=Math.min(innerHeight,paneRect.top+pane.clientHeight)+1
        &&target.contains(document.elementFromPoint(targetRect.x+targetRect.width/2,targetRect.y+targetRect.height/2))
        &&(""" + condition + """)&&[innerWidth,innerHeight];
    })(""" + json.dumps(target_selector) + ',' + json.dumps(section_selector) + ',' + json.dumps(pane_selector) + ')')
    ui.snapshot(output, name, 438, 900, verify=verify, preserve_scroll=True, expected_size=measured)
    return measured
