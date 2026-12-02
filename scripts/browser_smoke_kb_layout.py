"""Measured narrow-viewport captures for settings dialogs, including workspace KB."""

from browser_smoke_viewport import capture_438_target


def snapshot_settings_438(ui, output, name, label, target_selector, section_selector, condition, *, tab_selector=None, verify=False):
    """Capture a visible settings target without resizing or scrolling again after measurement."""
    zoomed = True  # Setup may fail after changing the Firefox viewport.
    try:
        zoomed = ui.set_438px_viewport()
        if tab_selector is not None:
            ui.navigate_panel(target_selector)
            ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'nearest',inline:'nearest',behavior:'instant'});", tab_selector)
        return capture_438_target(ui, output, name, label, target_selector, section_selector, condition,
                                  verify=verify)
    finally:
        try:
            if zoomed:
                ui.set_page_zoom(1)
        finally:
            ui.driver.set_window_rect(width=1440, height=1000)


def snapshot_kb_438(ui, output, name, label, target_selector, section_selector, condition, *, verify=False):
    return snapshot_settings_438(ui, output, name, label, target_selector, section_selector, condition,
                                 tab_selector='#settings-tab-kb', verify=verify)
