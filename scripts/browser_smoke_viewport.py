"""Desktop and measured narrow frames for the default Firefox layout journeys."""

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
def narrow_viewport(ui, width):
    zoomed = True  # Setup may fail after changing Firefox's zoom.
    try:
        zoomed = ui.set_narrow_viewport(width)
        yield
    finally:
        try:
            if zoomed:
                ui.set_page_zoom(1)
        finally:
            ui.driver.set_window_rect(width=1440, height=1000)
