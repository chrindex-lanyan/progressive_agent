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


def viewport_target_measurement(target_selector, section_selector, measurement, *, width, pane_selector='.settings-body'):
    """Evaluate a measurement only for an unobscured target in the exact CSS viewport."""
    return """((selector, sectionSelector, paneSelector, width) => {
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
        &&visibleInPane(target,targetRect)&&(""" + measurement + """);
    })(""" + ','.join(map(json.dumps, (target_selector, section_selector, pane_selector, width))) + ')'


def capture_viewport_target(ui, output, name, label, target_selector, section_selector, condition, *,
                            window_size=(438, 900), pane_selector='.settings-body', verify=False):
    """Measure the target at the requested CSS width and capture that frame without resizing."""
    width, height = window_size
    measured = ui.check(label, viewport_target_measurement(
        target_selector, section_selector, '(' + condition + ')&&[innerWidth,innerHeight]',
        width=width, pane_selector=pane_selector))
    ui.snapshot(output, name, width, height, verify=verify, preserve_scroll=True, expected_size=measured)
    return measured
