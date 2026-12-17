"""Login and create the first idle session in the default Firefox journey."""

from __future__ import annotations

from collections.abc import Callable
from contextlib import suppress
import json
from typing import TYPE_CHECKING, TypedDict

import browser_smoke as base

if TYPE_CHECKING:
    from browser_smoke_browser import Browser


class _EscapeEvidence(TypedDict):
    target: str
    trusted: bool
    restored_focus: str


def _dismiss_with_native_escape(ui: Browser, *, surface: str, focus: str, restore: str,
                                label: str, dismissed: str) -> _EscapeEvidence:
    from marionette_driver.keys import Keys

    ui.report['stage'] = label
    take = 'return window.__smokeTakeEntryEscape?.()??null;'
    try:
        # Observe before the product's document handlers can close the surface or stop propagation.
        target = ui.js("""
          const surface=document.querySelector(arguments[0]), target=surface?.querySelector(arguments[1]);
          if (!surface || surface.hidden || !target?.id || document.activeElement!==target) return null;
          const events=[];
          const capture=event=>{
            if (event.key==='Escape') events.push([event.isTrusted,
              event.target===target && document.activeElement===target && surface.contains(target) && !surface.hidden,
              event.target?.id??null]);
          };
          window.addEventListener('keydown',capture,true);
          window.__smokeTakeEntryEscape=()=>{
            window.removeEventListener('keydown',capture,true);
            delete window.__smokeTakeEntryEscape;
            return events;
          };
          return target.id;
        """, surface, focus)
        base.require(target is not None, label + ': open surface lacks expected focus')
        # A key action at the current focus, not element.send_keys which can retarget it.
        ui.driver.actions.sequence('key', 'default-entry-escape').key_down(Keys.ESCAPE).key_up(Keys.ESCAPE).perform()
        events = ui.js(take)
    except BaseException:
        # A failed reply can leave a listener installed. Cleanup never retries the key.
        with suppress(Exception):
            ui.js(take)
        raise
    base.require(events is not None and len(events) == 1 and events[0][0] is True
                 and events[0][1] is True and events[0][2] == target,
                 label + ': expected one trusted Escape at the open surface focus')
    restored = ui.check(label, '(' + dismissed + ') && document.activeElement?.id===' + json.dumps(restore)
                        + ' ? document.activeElement.id : null')
    return {'target': target, 'trusted': True, 'restored_focus': restored}


def exercise_default_entry(ui: Browser, endpoint: str, token: str,
                           observe: Callable[[Browser], None], count: Callable[[int, str, int], None]) -> str:
    """Return the selected session after the entry and empty activity checks."""
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('login clears token', "!document.querySelector('#app-view').hidden&&document.querySelector('#token-input').value===''")
    ui.check('capabilities loaded', "(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.export')")
    ui.open_menu()
    ui.check('sidebar footer workbench menu owns the single settings entry', """(() => {
      const menu=document.querySelector('#app-menu'), button=document.querySelector('#app-menu-btn');
      return button?.getAttribute('aria-label')==='工作台菜单' && button.getAttribute('aria-expanded')==='true'
        && menu && !menu.hidden && button.getAttribute('aria-controls')==='app-menu'
        && !!document.querySelector('#reconnect-btn') && !!document.querySelector('#logout-btn')
        && button.closest('.sidebar-footer')&&document.querySelector('#session-sidebar').contains(button) && menu.contains(document.querySelector('#settings-btn'))
        && document.querySelectorAll('#settings-btn').length===1
        && !document.querySelector('#global-settings-btn,#global-settings-dialog')
        && menu.contains(document.querySelector('#reconnect-btn')) && menu.contains(document.querySelector('#logout-btn'));
    })()""")
    menu_escape = _dismiss_with_native_escape(
        ui, surface='#app-menu', focus='button:not([hidden]):not([disabled])', restore='app-menu-btn',
        label='sidebar footer workbench menu closes on Escape',
        dismissed="document.querySelector('#app-menu').hidden===true"
                  "&&document.querySelector('#app-menu-btn').getAttribute('aria-expanded')==='false'",
    )
    count(0, 'boot performs no provider calls', 0)
    ui.check('create and search start collapsed', """(() => {
      const create=document.querySelector('#create-session-form'),search=document.querySelector('#session-search-panel');
      return create.hidden && search.hidden
        && document.querySelector('#create-session-toggle').getAttribute('aria-expanded')==='false'
        && document.querySelector('#session-search-toggle').getAttribute('aria-expanded')==='false'
        && document.querySelector('#create-session-toggle').getClientRects().length>0
        && document.querySelector('#session-search-toggle').getClientRects().length>0;
    })()""")
    ui.click('#create-session-toggle')
    ui.check('plus expands create without opening search', "!document.querySelector('#create-session-form').hidden&&document.querySelector('#session-search-panel').hidden&&document.activeElement.id==='session-title'")
    ui.type('#session-title', 'draft-to-clear')
    ui.click('#session-search-toggle')
    ui.check('search expands while preserving the collapsed create draft', "document.querySelector('#create-session-form').hidden&&!document.querySelector('#session-search-panel').hidden&&document.querySelector('#session-title').value==='draft-to-clear'&&document.activeElement.id==='session-search'")
    search_escape = _dismiss_with_native_escape(
        ui, surface='#session-search-panel', focus='#session-search', restore='session-search-toggle',
        label='Escape collapses search and restores icon focus',
        dismissed="document.querySelector('#session-search-panel').hidden"
                  "&&document.querySelector('#session-search-toggle').getAttribute('aria-expanded')==='false'"
                  "&&document.querySelector('#create-session-form').hidden"
                  "&&document.querySelector('#session-title').value==='draft-to-clear'",
    )
    ui.report['default_entry_escape'] = {'menu': menu_escape, 'search': search_escape}
    ui.js("document.querySelector('#session-title').value='';return true;")
    ui.type('#session-title', 'Browser smoke fixture')
    ui.click('#create-session-btn')
    ui.check('first session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.check('passive RPC observation active', "window.smokeObservations.rpc.some(x=>x.method==='session.create'&&x.result)")
    ui.click('#session-list .session-item')
    ui.check('first session selected and ready', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    session_id = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    ui.check('activity details and composer run menu start folded with a compact normal state', """(() => {
      const menu=document.querySelector('#run-actions-menu'),toggle=document.querySelector('#run-actions-toggle');
      return document.querySelector('#activity-details').open===false&&document.querySelector('#activity-state').textContent==='空闲'&&menu.hidden&&toggle.getClientRects().length>0&&toggle.getAttribute('aria-expanded')==='false'&&document.querySelector('#control-chips').textContent.includes('用户停止：否');
    })()""")
    ui.panel('#activity-details')
    ui.check('expanded activity exposes real queue run state and composer exposes run actions', "document.querySelector('#activity-details').open&&document.querySelector('#queue-count').textContent.includes('待处理 0')&&document.querySelector('#queue-count').textContent.includes('运行 0')&&document.querySelector('#run-actions-toggle').getClientRects().length>0&&document.querySelector('#run-actions-menu').hidden&&document.querySelector('#control-chips').getClientRects().length>0")
    ui.check('activity input queue visible and empty', "document.querySelector('#queue-empty').getClientRects().length>0&&!document.querySelector('#queue-empty').hidden&&document.querySelector('#queue-list').children.length===0")
    return session_id
