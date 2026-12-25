"""Session history checks for the default, sidebar and workspace journeys."""

import hashlib
import json
from typing import TYPE_CHECKING, Any

import browser_smoke as base
from browser_smoke_session_controls import reload_session_document
from browser_smoke_viewport import capture_viewport_target, narrow_viewport

if TYPE_CHECKING:
    from browser_smoke_browser import Browser


_HISTORY_RPCS = ('session.search', 'session.search.page', 'session.event.get')


def _history_reply(call: dict[str, Any], method: str) -> tuple[dict[str, Any], dict[str, Any]]:
    params, result = call.get('params'), call.get('result')
    base.require(call.get('method') == method and call.get('http') == 200
                 and not call.get('error') and not call.get('transportError')
                 and isinstance(params, dict) and isinstance(result, dict),
                 f'{method}: expected a successful history reply')
    return params, result


def require_history_read(
    rpc: list[dict[str, Any] | None], marks: tuple[int, int, int], *,
    session_id: str, query: str, role: str, event_id: str, text: str,
    workspace_lifecycle: tuple[str, str] | None = None,
) -> dict[str, Any]:
    """Bind a visible result click to fresh RPCs; workspace supplies (filter, source lifecycle)."""
    search_start, read_start, end = marks
    base.require(0 <= search_start < read_start < end <= len(rpc), 'history click windows are out of order')
    searches = [c for c in rpc[search_start:read_start] if c is not None]
    reads = [c for c in rpc[read_start:end] if c is not None]
    base.require(len(searches) == len(reads) == 1, 'history click windows need one search and one read')
    method = 'session.search.page' if workspace_lifecycle is not None else 'session.search'
    search_params, search = _history_reply(searches[0], method)
    read_params, read = _history_reply(reads[0], 'session.event.get')
    if workspace_lifecycle is None:
        base.require(search_params.get('session_id') == search.get('session_id') == session_id,
                     'history search did not stay in the current session')
    else:
        base.require('session_id' not in search_params and search_params.get('lifecycle') == workspace_lifecycle[0],
                     'history search did not use the requested workspace lifecycle')
    matches = search.get('matches')
    base.require(search_params.get('query') == query and isinstance(matches, list) and len(matches) == 1,
                 'history search did not return one match for the submitted query')
    hit = matches[0]
    visible_bytes = text.encode('utf-8')
    sha = hashlib.sha256(visible_bytes).hexdigest()
    base.require(isinstance(hit, dict) and bool(event_id)
                 and hit.get('session_id') == read_params.get('session_id') == read.get('session_id') == session_id
                 and hit.get('event_id') == read_params.get('event_id') == read.get('event_id') == event_id
                 and hit.get('role') == read.get('role') == role
                 and hit.get('text_sha256') == read_params.get('expected_text_sha256') == read.get('text_sha256') == sha,
                 'history match, clicked result and read receipt disagree on source or fingerprint')
    if workspace_lifecycle is not None:
        base.require(hit.get('session_lifecycle') == workspace_lifecycle[1]
                     and bool(hit.get('seq')) and hit['seq'] == read.get('seq'),
                     'workspace history read disagrees with the source lifecycle or sequence')
        base.require(read_params.get('offset', 0) == read.get('start_offset') == 0
                     and read.get('next_offset') == len(visible_bytes) and read.get('truncated') is False,
                     'workspace history read did not cover the complete original byte range')
    base.require(read.get('text') == text and read.get('end_of_event') is True,
                 'history read receipt did not contain the complete displayed original')
    return read


def _read_history_match(ui: 'Browser', label: str, text: str, *, literal_html: bool = False) -> tuple[int, str]:
    read_at, event_id = ui.click_with_rpc_cursor('#history-results button[data-history-event]', data_key='historyEvent')
    if not event_id:
        raise base.Failure('history original click did not identify the event')
    ui.check(label, "document.querySelector('#history-matches').hidden"
             "&&document.querySelector('#history-back').checkVisibility()"
             "&&document.querySelector('#history-read-text')"
             ".checkVisibility({checkVisibilityCSS:true,checkOpacity:true})"
             "&&document.querySelector('#history-read-text').textContent===" + json.dumps(text)
             + ("&&!document.querySelector('#history-panel img,#history-panel script')" if literal_html else ''))
    return read_at, event_id


def exercise_current_session_history(ui: 'Browser', session_id: str) -> None:
    def search_and_read(query: str, search_check: tuple[str, str], read_label: str,
                        text: str, *, literal_html: bool = False) -> tuple[int, int, str]:
        ui.type('#history-query', query)
        start, _ = ui.click_with_rpc_cursor('#history-search')
        ui.check(*search_check)
        read_at, event_id = _read_history_match(ui, read_label, text, literal_html=literal_html)
        return start, read_at, event_id

    ui.panel('#history-panel')
    assistant_query, user_query = 'Browser smoke complete', 'Read doc.txt'
    assistant_start, assistant_read, assistant_event = search_and_read(
        assistant_query, ('history body search returns visible assistant source',
                          "document.querySelectorAll('#history-results li').length===1"
                          "&&document.querySelector('#history-results').textContent.includes('助手')"
                          "&&document.querySelector('#history-results mark')?.textContent==='Browser smoke complete'"
                          "&&document.querySelector('#history-reader').hidden"
                          "&&!document.querySelector('#history-results img,#history-results script')"
                          "&&document.querySelector('#history-results').scrollWidth<=document.querySelector('#history-results').clientWidth"),
        'history event read preserves exact raw assistant text safely', base.FINAL, literal_html=True)
    ui.js("const e=document.querySelector('#history-query');e.value='';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")
    user_start, user_read, user_event = search_and_read(
        user_query, ('history original user text excludes injection envelope',
                     "document.querySelectorAll('#history-results li').length===1"
                     "&&document.querySelector('#history-results').textContent.includes('用户')"
                     "&&!document.querySelector('#history-results').textContent.includes('Harness-added metadata')"),
        'history user event read preserves leading whitespace', base.FIRST_INPUT)

    label = 'history read RPC binds the search source fingerprint'
    ui.report['stage'] = label
    # Preserve emission indices without transferring unrelated RPC payloads.
    rpc = ui.js('return window.smokeObservations.rpc.map(c=>arguments[0].includes(c.method)?c:null);', list(_HISTORY_RPCS))
    require_history_read(rpc, (assistant_start, assistant_read, user_start), session_id=session_id,
                                 query=assistant_query, role='assistant', event_id=assistant_event, text=base.FINAL)
    require_history_read(rpc, (user_start, user_read, len(rpc)), session_id=session_id,
                                 query=user_query, role='user', event_id=user_event, text=base.FIRST_INPUT)
    ui.report['checks'].append(label)


def exercise_history_link_cancel(ui: 'Browser', current_id: str, destination_hash: str) -> dict[str, Any]:
    current_hash = '#session=' + current_id
    destination_id = destination_hash.removeprefix('#session=')
    base.require(bool(current_id and destination_hash.startswith('#session=') and destination_id != current_id
                      and destination_id), 'history switch needs a distinct session link')
    draft = 'synthetic unsaved prompt'
    ui.panel('#model-panel')
    ui.type('#prompt-override', draft)
    same_draft = """((id,hash,draft) => {
      const editor=document.querySelector('#prompt-override');
      return location.hash===hash && document.querySelector('#manage-session-id')?.value===id
        && document.querySelector('#session-list .is-selected')?.dataset.sessionId===id
        && document.querySelector('#chat-title')?.textContent==='History target 中文 100%_'
        && editor?.getClientRects().length>0 && editor.value===draft
        && document.querySelector('#prompt-dirty')?.textContent.includes('未保存');
    })(""" + ','.join(map(json.dumps, (current_id, current_hash, draft))) + ')'
    ui.check('history has an unsaved prompt in the current session', same_draft)

    label = 'following a history link opens the native prompt discard confirmation'
    ui.report['stage'] = label
    ui.js("""const hash=arguments[0], o=window.smokeObservations;
      // Schedule the real hash navigation after the Marionette command replies.
      setTimeout(()=>{o.historyLinkCursor=o.rpc.length;location.hash=hash;},60);""", destination_hash)
    message = ui.take_alert(accept=False)
    base.require(message == '当前系统提示尚未保存。切换会话并放弃这份提示草稿？', label)
    ui.check('cancelling history switch keeps the current link and prompt draft', same_draft)

    calls = ui.js("""const id=arguments[0], o=window.smokeObservations, start=o.historyLinkCursor;
      delete o.historyLinkCursor;
      if(!Number.isSafeInteger(start))return null;
      return o.rpc.slice(start).filter(c=>['session.get','session.prompt.set'].includes(c.method)
        || (c.method==='session.state' && c.params?.session_id===id))
        .map(c=>[c.method,c.params?.session_id,c.http,c.result?.id,Boolean(c.error||c.transportError)]);""", destination_id)
    base.require(calls == [['session.get', destination_id, 200, destination_id, False]],
                 'cancelled history link must only look up the target; no target state or prompt write')
    return {'source_session_id': current_id, 'requested_session_id': destination_id,
            'native_prompt_dismissed': True, 'target_lookups': 1, 'target_state_reads': 0, 'prompt_writes': 0}


def exercise_history(ui, endpoint, token, fixture, output, report, observe):
    """Create and inspect history only through real UI actions; no inference."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'history': 'current workspace user history; no cross-scope grant'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('history login is for the local workspace, not the provider account', "!!document.querySelector('#token-input')&&document.querySelector('label[for=\"token-input\"]').textContent==='登录令牌'")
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
    ui.click('#sidebar-toggle')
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
    ui.click('#run-actions-toggle')
    ui.check('activity has one scroll area; long history leaves composer run actions reachable', """(() => {
      const inspector=document.querySelector('#inspector'),panel=document.querySelector('#activity-details'),menu=document.querySelector('#run-actions-menu');
      const send=document.querySelector('#send-btn').getBoundingClientRect();
      return panel.open && inspector.scrollTop>300 && getComputedStyle(inspector).overflowY==='auto'
        && ['#activity-content','#runs-list'].every(s=>getComputedStyle(document.querySelector(s)).overflowY!=='auto')
        && !menu.hidden && ['#stop-immediate-btn','#resume-btn'].every(s=>{const r=document.querySelector(s).getBoundingClientRect();
          return r.height>0 && r.top>=0 && r.bottom<=innerHeight+1;}) && send.bottom<=innerHeight+1 && send.height>0;
    })()""")
    ui.js("document.querySelector('#run-actions-toggle').click();return true;")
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
    ui.click('#sidebar-toggle')
    ui.check('history toggle closes sidebar and preserves the composer', "getComputedStyle(document.querySelector('#session-sidebar')).display==='none'&&!document.querySelector('#composer-input').disabled&&document.activeElement.id==='sidebar-toggle'&&document.querySelector('#sidebar-toggle').getAttribute('aria-expanded')==='false'")
    ui.click('#sidebar-toggle')
    ui.check('history reopen keeps the search filter and its result', "document.querySelector('#sidebar-toggle').getAttribute('aria-expanded')==='true'&&document.querySelector('#session-search').value==='中文 100%_'&&document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#inspector-toggle')
    ui.check('history session tools open without horizontal overflow', "!document.querySelector('#inspector').hidden&&document.documentElement.scrollWidth<=innerWidth")
    ui.snapshot(output, 'history-tools-landscape', 1100, 700, follow_bottom=False)
    ui.click('#inspector-toggle')
    ui.check('history workbench menu is in the sidebar footer outside of the scrolling list',
             "!!document.querySelector('.sidebar-footer #app-menu-btn')&&document.querySelector('#session-sidebar').contains(document.querySelector('#app-menu-btn'))")
    ui.open_workspace_settings(js=True)
    ui.check('history settings show a provider configuration entry', "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-tab-provider').offsetWidth>0")
    ui.click('#settings-tab-provider')
    ui.check('history provider configuration separates credentials from workspace login', "!document.querySelector('#settings-panel-provider').hidden")
    ui.snapshot(output, 'history-provider-settings', 1100, 700, follow_bottom=False)
    ui.click('#settings-close')
    cancelled_link = exercise_history_link_cancel(ui, target_id, first_hash)
    base.require(fixture.count == 0 and fixture.probes == 0, 'history reading made a model request or probe')
    report['history'] = {'sessions': 103, 'pages': [100, 3], 'title_search': True,
                         'reload_outside_first_page': True, 'same_page_links': True,
                         'cancel_preserves_prompt_draft': True, 'cancelled_link': cancelled_link, 'sidebar_controls': True,
                         'activity_header_stays_visible': True, 'model_requests': fixture.count}


def exercise_workspace_history(ui, endpoint, token, fixture, output, report, observe):
    """Search another session through UI, with lifecycle changes from a peer tab."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'history': 'current workspace user search; model Grants unchanged'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('workspace search login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('workspace search capability', "!document.querySelector('#app-view').hidden&&(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.search.page')")
    ui.type('#session-title', 'Workspace history source')
    ui.click('#create-session-btn')
    ui.check('workspace source ready', "document.querySelector('#chat-title').textContent==='Workspace history source'&&!document.querySelector('#composer-input').disabled")
    source = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    ui.type('#composer-input', base.FIRST_INPUT)
    ui.click('#send-btn')
    ui.check('workspace source contains durable visible body', "document.querySelector('#transcript-list').textContent.includes('Browser smoke complete')&&document.querySelector('#run-active').textContent==='—'")
    from browser_smoke_api import Api
    state = Api(endpoint, token).rpc('session.state', {'session_id': source})
    evaluations = state['approval_state']['evaluations']
    base.require(state['session']['id'] == source and state['configuration']['permission_mode'] == 'workspace-write'
                 and state['pending_approval_id'] is None and len(evaluations) == 1
                 and evaluations[0]['tool'] == 'file.write' and evaluations[0]['source'] == 'policy'
                 and evaluations[0]['category'] == 'workspace_builtin_policy' and evaluations[0]['outcome'] == 'allowed',
                 'workspace history fixture write lacks its source session policy receipt')
    with fixture.lock:
        base.require(fixture.count == 3, 'workspace history source fixture request count')
    ui.type('#session-title', 'Workspace history reader')
    ui.click('#create-session-btn')
    ui.check('workspace reader is selected without a run', "document.querySelector('#chat-title').textContent==='Workspace history reader'&&!document.querySelector('#composer-input').disabled")
    consumer = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    reader_start = ui.js('return window.smokeObservations.rpc.length;')
    query = 'Browser smoke complete'

    def search_and_read(lifecycle: tuple[str, str], search_check: tuple[str, str],
                        read_label: str, receipt_label: str) -> dict[str, Any]:
        search_at, _ = ui.click_with_rpc_cursor('#history-search')
        ui.check(*search_check)
        read_at, event_id = _read_history_match(ui, read_label, base.FINAL)
        ui.report['stage'] = receipt_label
        # Retain only history calls in the click windows, not source metadata lookups.
        rpc = ui.js('return window.smokeObservations.rpc.slice(arguments[0])'
                    '.map(c=>arguments[1].includes(c.method)?c:null);', search_at, list(_HISTORY_RPCS))
        read = require_history_read(rpc, (0, read_at - search_at, len(rpc)), session_id=source,
                                    query=query, role='assistant', event_id=event_id, text=base.FINAL,
                                    workspace_lifecycle=lifecycle)
        ui.report['checks'].append(receipt_label)
        return {key: read[key] for key in ('event_id', 'seq', 'text_sha256')}

    ui.panel('#history-panel')
    ui.select('#history-scope', 'workspace')
    ui.type('#history-query', query)
    active_read = search_and_read(
        ('all', 'active'),
        ('workspace query finds another session with original reference',
         "document.querySelectorAll('#history-results li').length===1"
         "&&document.querySelector('#history-results').textContent.includes('Workspace history source')"
         "&&document.querySelector('#history-results').textContent.includes(" + json.dumps(source) + ")"
         "&&document.querySelector('#chat-title').textContent==='Workspace history reader'"),
        'workspace read returns the source event body', 'workspace event read keeps source identity and fingerprint')
    ui.snapshot(output, 'workspace-history-desktop', 1440, 1000, follow_bottom=False)
    with narrow_viewport(ui, 438):
        measured = capture_viewport_target(
            ui, output, 'workspace-history-narrow', 'workspace query controls fit narrow viewport',
            '#history-query', '#history-panel', """(() => {
              const scope=section.querySelector('#history-scope'), lifecycle=section.querySelector('#history-lifecycle');
              const search=section.querySelector('#history-search');
              return !pane.hidden && !section.hidden && scope.value==='workspace' && lifecycle.value==='all'
                && target.value==='Browser smoke complete' && !target.readOnly
                && [scope,lifecycle,target,search].every(node=>node.matches(':enabled')
                  && node.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}) && visibleInPane(node));
            })()""", pane_selector='#inspector')
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint + '#session=' + source])
    base.wait_for('workspace source peer tab', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('workspace peer restores source', "document.querySelector('#chat-title').textContent==='Workspace history source'")
    observe(ui)
    ui.panel('#management-panel')
    ui.click('#archive-btn')
    ui.check('workspace source archived', "document.querySelector('#manage-lifecycle').textContent==='已归档'")
    ui.driver.switch_to_window(first)
    ui.check('workspace unselected lifecycle clears cached body and snippets', "document.querySelectorAll('#history-results li').length===0&&document.querySelector('#history-read-text').textContent===''")
    ui.select('#history-lifecycle', 'active')
    ui.click('#history-search')
    ui.check('workspace active filter excludes archive', "document.querySelector('#history-status').textContent.includes('本页找到 0 处')&&document.querySelector('#history-more').hidden")
    ui.select('#history-lifecycle', 'archived')
    archived_read = search_and_read(
        ('archived', 'archived'),
        ('workspace archive filter can explicitly read preserved history',
         "document.querySelectorAll('#history-results li').length===1"
         "&&document.querySelector('#history-results').textContent.includes(" + json.dumps(source) + ")"),
        'workspace archived body remains original', 'workspace archived original has a fresh read receipt')
    base.require(archived_read == active_read, 'workspace archive read did not return the same original event')
    ui.driver.switch_to_window(second)
    ui.click('#delete-btn')
    ui.check('workspace source delete needs confirmation', "!document.querySelector('#delete-confirm').hidden")
    ui.click('#delete-confirm-btn')
    ui.check('workspace source marked deleted', "document.querySelector('#manage-lifecycle').textContent==='已删除'")
    ui.driver.switch_to_window(first)
    ui.check('workspace deleted source clears unselected cached history', "document.querySelectorAll('#history-results li').length===0&&document.querySelector('#history-read-text').textContent===''")
    ui.select('#history-lifecycle', 'all')
    ui.click('#history-search')
    ui.check('workspace all filter never returns deleted body', "document.querySelector('#history-status').textContent.includes('本页找到 0 处')&&document.querySelector('#history-more').hidden")
    ui.driver.switch_to_window(second)
    ui.click('#restore-btn')
    ui.check('workspace explicit source restore keeps it stopped', "document.querySelector('#manage-lifecycle').textContent==='活跃'&&document.querySelector('#control-chips').textContent.includes('用户停止：是')")
    ui.driver.close()
    ui.driver.switch_to_window(first)
    ui.click('#history-search')
    ui.check('workspace fresh search sees explicitly restored source', "document.querySelectorAll('#history-results li').length===1&&document.querySelector('#history-results').textContent.includes(" + json.dumps(source) + ")")
    ui.check('workspace UI keeps HTML literal and has no script errors', "window.smokeObservations.errors===0&&!document.querySelector('#history-panel img,#history-panel script')&&document.querySelector('#chat-title').textContent==='Workspace history reader'")
    base.require(ui.js('return location.hash;') == '#session=' + consumer, 'workspace query changed selected conversation')
    base.require(ui.js("const rpc=window.smokeObservations.rpc;"
                       "return !rpc.some(c=>['grant.grant','grant.revoke'].includes(c.method))"
                       "&&!rpc.slice(arguments[0]).some(c=>c.method==='session.submit');", reader_start),
                 'workspace history reader wrote a grant or submitted model input')
    with fixture.lock:
        base.require(fixture.count == 3 and fixture.probes == 0 and fixture.rejected == 0 and fixture.errors == 0,
                     'workspace user history introduced unexpected model requests or probes')
    report['workspace_history'] = {'source': source, 'consumer': consumer, 'cross_session': True,
        'source_fingerprint': True, 'original_reads': {'active': active_read, 'archived': archived_read},
        'peer_lifecycle_invalidation': True, 'archive_filter': True,
        'deleted_excluded': True, 'restored_source': True, 'model_requests': 3,
        'history_request_delta': 0, 'real_provider_calls': 0, 'narrow_viewport_width': measured[0]}
