"""Measured narrow-viewport captures for settings dialogs, including workspace KB."""

from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def snapshot_settings_438(ui, output, name, label, target_selector, section_selector, condition, *, tab_selector=None, verify=False):
    """Capture a visible settings target without resizing or scrolling again after measurement."""
    with narrow_viewport(ui, 438):
        if tab_selector is not None:
            ui.navigate_panel(target_selector)
            ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'nearest',inline:'nearest',behavior:'instant'});", tab_selector)
        return capture_viewport_target(ui, output, name, label, target_selector, section_selector, condition,
                                  verify=verify)


def snapshot_kb_438(ui, output, name, label, target_selector, section_selector, condition, *, verify=False):
    return snapshot_settings_438(ui, output, name, label, target_selector, section_selector, condition,
                                 tab_selector='#settings-tab-kb', verify=verify)
