"""Login and create the first idle session in the default Firefox journey."""

from __future__ import annotations

from collections.abc import Callable
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from browser_smoke_webui import Browser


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
    ui.check('topbar workbench menu owns the single settings entry', """(() => {
      const menu=document.querySelector('#app-menu'), button=document.querySelector('#app-menu-btn');
      return button?.getAttribute('aria-label')==='工作台菜单' && button.getAttribute('aria-expanded')==='true'
        && menu && !menu.hidden && button.getAttribute('aria-controls')==='app-menu'
        && !!document.querySelector('#reconnect-btn') && !!document.querySelector('#logout-btn')
        && button.closest('.topbar') && menu.contains(document.querySelector('#settings-btn'))
        && document.querySelectorAll('#settings-btn').length===1
        && !document.querySelector('#global-settings-btn,#global-settings-dialog')
        && menu.contains(document.querySelector('#reconnect-btn')) && menu.contains(document.querySelector('#logout-btn'));
    })()""")
    ui.js("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('topbar workbench menu closes on Escape', "document.querySelector('#app-menu').hidden===true&&document.querySelector('#app-menu-btn').getAttribute('aria-expanded')==='false'")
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
    ui.js("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('Escape collapses search and restores icon focus', "document.querySelector('#session-search-panel').hidden&&document.activeElement.id==='session-search-toggle'&&document.querySelector('#session-title').value==='draft-to-clear'")
    ui.js("document.querySelector('#session-title').value='';return true;")
    ui.type('#session-title', 'Browser smoke fixture')
    ui.click('#create-session-btn')
    ui.check('first session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.check('passive RPC observation active', "window.smokeObservations.rpc.some(x=>x.method==='session.create'&&x.result)")
    ui.click('#session-list .session-item')
    ui.check('first session selected and ready', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    session_id = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    ui.check('activity details and controls start folded with a compact normal state', """(() => {
      const button=document.querySelector('#stop-boundary-btn');
      const hidden=typeof button.checkVisibility==='function'?!button.checkVisibility({checkVisibilityCSS:true,checkOpacity:true}):button.getClientRects().length===0;
      return document.querySelector('#activity-details').open===false&&document.querySelector('#activity-state').textContent==='空闲'&&hidden&&document.querySelector('#control-chips').textContent.includes('用户停止：否');
    })()""")
    ui.panel('#activity-details')
    ui.check('expanded activity exposes real queue run and control state', "document.querySelector('#activity-details').open&&document.querySelector('#queue-count').textContent.includes('待处理 0')&&document.querySelector('#queue-count').textContent.includes('运行 0')&&document.querySelector('#stop-boundary-btn').getClientRects().length>0&&document.querySelector('#control-chips').getClientRects().length>0")
    ui.check('activity input queue visible and empty', "document.querySelector('#queue-empty').getClientRects().length>0&&!document.querySelector('#queue-empty').hidden&&document.querySelector('#queue-list').children.length===0")
    return session_id
