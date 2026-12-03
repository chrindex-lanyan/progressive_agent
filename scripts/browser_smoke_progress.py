"""Opt-in browser journey for main-session progress checkpoints."""

import json
from uuid import uuid4

import browser_smoke as base
from browser_smoke_session_controls import reload_selected_session
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_progress(ui, endpoint, token, fixture, output, report, observe):
    """Real forms and ordinary model tool requests; no summary side model."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'progress': 'session-main artifact; no member scope or additional model producer'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('progress login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('progress capabilities', "!document.querySelector('#app-view').hidden && (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.progress.save')")
    ui.type('#session-title', 'Progress browser acceptance')
    ui.click('#create-session-btn')
    ui.check('progress session created', "!!document.querySelector('#session-list .is-selected')")
    ui.panel('#progress-panel')
    ui.check('progress empty state with no editorial controls', "document.querySelector('#progress-overview').textContent.includes('还没有进展汇报') && !document.querySelector('#progress-maintenance,#progress-provenance,#progress-history')")
    from browser_smoke_workbench import Api
    api = Api(endpoint, token)
    scope = {'session_id': ui.js("return document.querySelector('#session-list .is-selected')?.dataset.sessionId;")}

    def seed_progress(text, enabled):
        current = api.rpc('session.progress.get', scope)
        fields = ['goals', 'constraints', 'established_facts', 'hypotheses', 'unknowns', 'completed_operations', 'pending', 'blockers', 'next_actions']
        doc = {field: [] for field in fields}
        doc['pending'] = [text]
        update = {name: current[name] for name in ('source_cutoff', 'source_digest')}
        update.update(expected_revision=current['revision'], enabled=enabled, document=doc)
        return api.rpc('session.progress.save', {**scope, 'operation_id': str(uuid4()), 'update': update})

    title = "document.querySelector('#progress-overview .progress-card > summary > strong')?.textContent"
    base.require(seed_progress('<img src=x> User checkpoint', True)['revision'] == 1, 'legacy progress save must remain available')
    ui.check('an open panel reads a saved checkpoint safely', f"{title}.includes('User checkpoint') && !document.querySelector('#progress-overview img')")
    base.require(fixture.count == 0, 'reading or saving progress started a model')
    ui.close_inspector()
    ui.type('#composer-input', 'Browser progress checkpoint')
    ui.click('#send-btn')
    ui.check('progress model tool loop completed', "document.querySelector('#transcript-list').textContent.includes('PROGRESS CHECKPOINT RECORDED') && document.querySelector('#run-active').textContent==='—'")
    ui.panel('#progress-panel')
    ui.check('model checkpoint appears as a title, content and time', f"{title}==='Review the next result' && document.querySelector('#progress-overview .progress-content')?.textContent.includes('Model checkpoint') && !!document.querySelector('#progress-overview time[datetime]')")
    saved = seed_progress('User revised checkpoint', False)
    base.require(saved['revision'] == 3, 'legacy CAS disable must remain compatible')
    ui.check('window refreshes the latest checkpoint without reading history', "document.querySelector('#progress-overview').textContent.includes('User revised checkpoint') && !window.smokeObservations.rpc.some(r=>['session.progress.history','session.progress.save'].includes(r.method))")
    ui.close_inspector()
    ui.type('#composer-input', 'Browser progress disabled check')
    ui.click('#send-btn')
    ui.check('disabled progress absent from next injection', "document.querySelector('#transcript-list').textContent.includes('PROGRESS DISABLED CHECK COMPLETE') && document.querySelector('#run-active').textContent==='—'")
    lazy = '#transcript-list .transcript-long-body'
    ui.check('long reply does not fetch or retain its large text before expansion',
             f"!!document.querySelector('{lazy} > summary') && !document.querySelector('{lazy} > pre').textContent && !window.smokeObservations.rpc.some(r=>r.method==='session.transcript.preview')")
    ui.click(lazy + ' > summary')
    reads = "window.smokeObservations.rpc.filter(r=>r.method==='session.transcript.preview')"
    ui.check('an explicit disclosure reads only the first window',
             f"document.querySelector('{lazy} > pre')?.textContent.startsWith('PROGRESS DISABLED CHECK COMPLETE') && !document.querySelector('{lazy} > pre').textContent.includes('LAZY PREVIEW TAIL SENTINEL') && {reads}.length===1")
    for count in range(2, 6):
        ui.js(f"const box=document.querySelector('{lazy} > pre');box.scrollTop=box.scrollHeight;")
        ui.check(f'inner scrolling reads durable window {count}',
                 f"{reads}.length==={count} && {reads}.at(-1)?.result?.start_byte==={reads}.at(-2)?.result?.end_byte && document.querySelectorAll('{lazy} > pre > .transcript-window-part').length==={min(count, 3)} && document.querySelector('{lazy}').getAttribute('aria-busy')==='false'")
    ui.check('final window arrives without retaining the beginning',
             f"document.querySelector('{lazy} > pre')?.textContent.endsWith('LAZY PREVIEW TAIL SENTINEL') && !document.querySelector('{lazy} > pre').textContent.includes('PROGRESS CHECKPOINT RECORDED')")
    ui.js(f"document.querySelector('{lazy} > pre').scrollTop=0;")
    ui.check('scrolling upward reloads the evicted previous window',
             f"{reads}.length===6 && {reads}.at(-1)?.params?.before_byte>0 && {reads}.at(-1)?.result?.end_byte==={reads}.at(-1)?.params?.before_byte && document.querySelectorAll('{lazy} > pre > .transcript-window-part').length===3")
    ui.click(lazy + ' > summary')
    ui.check('collapse releases the long text',
             f"document.querySelector('{lazy}')?.open===false && document.querySelector('{lazy} > pre')?.textContent==='' ")
    reload_selected_session(ui, ui.js('return location.href;'), scope['session_id'], observe)
    ui.check('progress reload restores session',
             f"document.querySelector('{lazy}')?.open===false && document.querySelector('{lazy} > pre')?.textContent===''"
             f" && {reads}.length===0")
    ui.panel('#progress-panel')
    summary = '#progress-overview > details.progress-card > summary'
    restored = f"""(target => {{
      const session={json.dumps(scope['session_id'])};
      const call=window.smokeObservations.rpc.findLast(c=>c.method==='session.progress.get' && c.params?.session_id===session);
      const read=call?.result, row=read?.summary, time=target?.querySelector(':scope > time');
      return document.querySelector('#session-list .is-selected')?.dataset.sessionId===session
        && call?.http===200 && !call.error && read?.session_id===session && read.scope==='session_main' && read.revision===3
        && row?.event_id==={json.dumps(saved['event_id'])} && row.revision===3 && row.enabled===false && row.generated_by?.kind==='user'
        && target?.parentElement.dataset.revision==='3' && target.querySelector(':scope > strong')?.textContent==='User revised checkpoint'
        && time?.getAttribute('datetime')===row.created_at && !!time?.textContent.trim();
    }})"""
    ui.check('progress reload restores the latest report', restored + f"(document.querySelector({json.dumps(summary)}))"
             + " && !document.querySelector('#progress-maintenance,#progress-provenance,#progress-history')")
    ui.snapshot(output, 'progress-desktop', 1440, 1000, follow_bottom=False)
    with narrow_viewport(ui, 438):
        narrow_size = capture_viewport_target(
            ui, output, 'progress-narrow', 'progress narrow layout and XSS safety',
            summary, '#progress-panel', restored + """(target)
              && section.dataset.tabActive==='true' && !target.parentElement.open
              && [target.querySelector(':scope > strong'),target.querySelector(':scope > time')].every(
                n=>n.checkVisibility({checkOpacity:true,checkVisibilityCSS:true}) && visibleInPane(n))
              && document.documentElement.scrollWidth<=innerWidth && !section.querySelector('#progress-overview img')""",
            pane_selector='#inspector')
    base.require(fixture.count == 4 and fixture.rejected == 0 and fixture.errors == 0,
                 'progress model count or fixture validation differs')
    report['progress'] = {'model_requests': fixture.count, 'user_and_model_updates': True,
                          'page_reload': True, 'disabled_injection': True, 'actual_width': narrow_size[0]}
