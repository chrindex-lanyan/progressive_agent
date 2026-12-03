"""Browse, filter and reopen sessions in the opt-in history sidebar journey."""

import json

import browser_smoke as base
from browser_smoke_session_controls import reload_session_document


def exercise_history(ui, endpoint, token, fixture, output, report, observe):
    """Create and inspect history only through real UI actions; no inference."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'history': 'current workspace user history; no cross-scope grant'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('history login is for the local workspace, not the provider account', "!!document.querySelector('#token-input')&&document.querySelector('#login-view small').textContent.includes('不会登录模型服务商')")
    ui.snapshot(output, 'history-workspace-login', 1280, 820, follow_bottom=False)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('history pagination capability', "!document.querySelector('#app-view').hidden && (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.list.page')")
    for index in range(103):
        title = 'History target 中文 100%_' if index == 102 else f'History row {index:03d}'
        ui.type('#session-title', title)
        ui.click('#create-session-btn')
        ui.check('history created row ' + str(index), "document.querySelector('#chat-title').textContent===" + json.dumps(title) + "&&!document.querySelector('#create-session-btn').disabled")
        if index == 0:
            first_hash = ui.js('return location.hash;')
    # The open session is outside the list: identify it by the authenticated management field, not a row.
    off_page_session = """(endpoint => {
      const id=document.querySelector('#manage-session-id')?.value, url=new URL(endpoint);
      url.hash='session='+id;
      const rows=[...document.querySelectorAll('#session-list .session-item')];
      return id && location.href===url.href && document.querySelector('#app-view')?.hidden===false
        && document.querySelector('#chat-title')?.textContent==='History target 中文 100%_'
        && document.querySelector('#composer-input')?.disabled===false && document.querySelector('#sessions-more')?.hidden===false
        && rows.length===100 && rows.every(row=>row.dataset.sessionId && row.dataset.sessionId!==id)
        && !document.querySelector('#session-list .is-selected') && id;
    })(""" + json.dumps(endpoint) + ")"
    target_id = ui.check('history first page is bounded and offers continuation', off_page_session)
    target_hash = '#session=' + target_id
    reload_session_document(ui)
    ui.check('history reload restores selected session outside first page', off_page_session + '===' + json.dumps(target_id))
    ui.js('location.hash = arguments[0]', first_hash)
    ui.check('history same-page link opens first session', "document.querySelector('#chat-title').textContent==='History row 000'&&!document.querySelector('#composer-input').disabled")
    ui.js('location.hash = arguments[0]', target_hash)
    ui.check('history same-page link opens session outside first page', "document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&!document.querySelector('#composer-input').disabled&&document.querySelectorAll('#session-list .session-item').length===100")
    ui.click('#sidebar-close')
    ui.js("location.hash='#session=11111111-2222-4333-8444-555555555555'")
    ui.check('missing history link has visible feedback with the sidebar closed', "document.querySelector('#chat-status').textContent.includes('无法打开会话链接')&&document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&getComputedStyle(document.querySelector('#session-sidebar')).display==='none'")
    ui.click('#sidebar-toggle')
    ui.driver.set_window_rect(width=1200, height=620)
    base.wait_for('activity short landscape viewport', lambda: ui.js('return window.innerWidth>1000&&innerHeight<650;'))
    ui.panel('#activity-details')
    ui.js("""const inspector=document.querySelector('#inspector'),runs=document.querySelector('#runs-list');
      for(let i=0;i<80;i++){const row=document.createElement('li');row.textContent='Synthetic historical run '+i;runs.append(row);}
      inspector.scrollTop=inspector.scrollHeight;
    """)
    ui.snapshot(output, 'history-activity-landscape', 1200, 620, preserve_scroll=True)
    ui.check('activity has one scroll area; long history leaves the composer in place', """(() => {
      const inspector=document.querySelector('#inspector'),panel=document.querySelector('#activity-details');
      const send=document.querySelector('#send-btn').getBoundingClientRect();
      return panel.open && inspector.scrollTop>300 && getComputedStyle(inspector).overflowY==='auto'
        && ['#activity-content','#runs-list'].every(s=>getComputedStyle(document.querySelector(s)).overflowY!=='auto')
        && ['#stop-immediate-btn','#resume-btn'].every(s=>{const r=document.querySelector(s).getBoundingClientRect();
          return r.height>0 && r.top>=0 && r.bottom<=innerHeight+1;}) && send.bottom<=innerHeight+1 && send.height>0;
    })()""")
    ui.close_inspector()
    ui.check('activity can be closed after scrolling', "document.querySelector('#inspector').hidden&&!document.querySelector('#composer-input').disabled")
    ui.driver.set_window_rect(width=1440, height=1000)
    observe(ui)
    # Keep the opaque cursor in the page; compare only the ordered calls from this refresh.
    page_receipts = """(count => {
      const pages=window.smokeObservations.rpc.filter(r=>r.method==='session.list.page');
      if(pages.length!==count || !pages.every(r=>r.http===200 && !r.error && r.params?.lifecycle==='active'
        && r.params.query==='' && r.params.limit===100 && Array.isArray(r.result?.sessions))) return false;
      const [first,last]=pages, cursor=first.result.next_cursor;
      return !Object.hasOwn(first.params,'cursor') && first.result.sessions.length===100 && first.result.has_more===true
        && typeof cursor==='string' && cursor.length>0 && (count===1 || (last.params.cursor===cursor
          && last.result.sessions.length===3 && last.result.has_more===false && last.result.next_cursor===null));
    })"""
    ui.click('#refresh-sessions-btn')
    ui.check('history refreshed first page offers continuation', page_receipts + '(1)'
             + " && document.querySelectorAll('#session-list .session-item').length===100"
             + " && document.querySelector('#sessions-more:enabled')?.hidden===false")
    ui.click('#sessions-more')
    ui.check('history second page appends all rows and selection',
             "document.querySelectorAll('#session-list .session-item').length===103 && document.querySelector('#sessions-more').hidden"
             " && document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId===" + json.dumps(target_id))
    ui.check('history continuation uses returned server cursor', page_receipts + '(2)')
    ui.js("document.querySelector('#session-sidebar').scrollTop = 1000")
    ui.check('history long list keeps labeled actions visible while scrolling', """(() => {
      const sidebar=document.querySelector('#session-sidebar'),search=document.querySelector('#session-search-toggle');
      return sidebar.scrollTop>=500 && search.textContent.includes('搜索')
        && search.getBoundingClientRect().top>=sidebar.getBoundingClientRect().top;
    })()""")
    ui.type('#session-search', '中文 100%_')
    ui.check('history server title search finds row beyond first page', "document.querySelectorAll('#session-list .session-item').length===1&&document.querySelector('#session-list').textContent.includes('History target')&&window.smokeObservations.rpc.some(x=>x.method==='session.list.page'&&x.params.query==='中文 100%_'&&x.result?.sessions?.length===1)")
    ui.snapshot(output, 'history-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1100, height=700)
    base.wait_for('history compact desktop window', lambda: ui.js('return innerWidth>1000&&innerWidth<1150&&innerWidth>innerHeight;'))
    ui.check('history actions and search fit compact desktop window', "document.documentElement.scrollWidth<=innerWidth&&document.querySelector('#session-search').getBoundingClientRect().right<=document.querySelector('#session-sidebar').getBoundingClientRect().right")
    ui.click('#sidebar-close')
    ui.check('history close returns focus and preserves the composer', "getComputedStyle(document.querySelector('#session-sidebar')).display==='none'&&!document.querySelector('#composer-input').disabled&&document.activeElement.id==='sidebar-toggle'&&document.querySelector('#sidebar-toggle').getAttribute('aria-expanded')==='false'")
    ui.click('#sidebar-toggle')
    ui.check('history reopen keeps the search filter and its result', "document.querySelector('#sidebar-toggle').getAttribute('aria-expanded')==='true'&&document.querySelector('#session-search').value==='中文 100%_'&&document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#inspector-toggle')
    ui.check('history session tools open without horizontal overflow', "!document.querySelector('#inspector').hidden&&document.documentElement.scrollWidth<=innerWidth")
    ui.snapshot(output, 'history-tools-landscape', 1100, 700, follow_bottom=False)
    ui.click('#inspector-close')
    ui.check('history workbench menu is in the topbar outside of the scrolling list',
             "!!document.querySelector('.topbar #app-menu-btn')&&!document.querySelector('#session-sidebar').contains(document.querySelector('#app-menu-btn'))")
    ui.open_workspace_settings(js=True)
    ui.check('history settings show a provider configuration entry', "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-tab-provider').offsetWidth>0")
    ui.click('#settings-tab-provider')
    ui.check('history provider configuration separates credentials from workspace login', "!document.querySelector('#settings-panel-provider').hidden")
    ui.snapshot(output, 'history-provider-settings', 1100, 700, follow_bottom=False)
    ui.click('#settings-close')
    base.require(ui.js('return location.hash;') == target_hash, 'history filtering cleared the selected session link')
    ui.js("""window.confirm = () => false;
      const prompt = document.querySelector('#prompt-override');
      prompt.value = 'synthetic unsaved prompt'; prompt.dispatchEvent(new Event('input', {bubbles:true}));
      location.hash = arguments[0];""", first_hash)
    ui.check('cancelling history switch keeps the current link and prompt draft',
             "location.hash===" + json.dumps(target_hash) + "&&document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&document.querySelector('#prompt-override').value==='synthetic unsaved prompt'")
    base.require(fixture.count == 0, 'history reading made a model request')
    report['history'] = {'sessions': 103, 'pages': [100, 3], 'title_search': True,
                         'reload_outside_first_page': True, 'same_page_links': True,
                         'cancel_preserves_prompt_draft': True, 'sidebar_controls': True,
                         'activity_header_stays_visible': True, 'model_requests': fixture.count}
