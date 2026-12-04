"""Opt-in two-tab WebUI journey for local session authorization controls."""

import json
from pathlib import Path

import browser_smoke as base
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def capture_narrow_grant(ui, output, name, label, target, section, condition):
    with narrow_viewport(ui, 438):
        return capture_viewport_target(ui, output, name, label, target, section, condition,
                                       pane_selector='#inspector')


def exercise_root_document_grant(ui, output, consumer, attached):
    choice = '#root-grant-document-read'
    ui.check('root document grant defaults off for ordinary read', """(() => {
      const calls=window.smokeObservations.rpc;
      const read=calls.findLast(x=>x.method==='grant.grant'&&x.params.target==='workspace_root');
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      return list?.version===4&&read?.result?.grants?.[0]?.document_read===false
        &&!Object.hasOwn(read.params,'document_read')
        &&document.querySelector('#root-grant-list li').textContent.includes('文档解析：未授权')
        &&!document.querySelector('#root-grant-document-option').hidden
        &&!document.querySelector('#root-grant-document-read').checked
        &&!document.querySelector('#root-grant-document-read').disabled;
    })()""")
    ui.driver.set_window_rect(width=450, height=900)
    ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'center',inline:'nearest'});", choice)
    visible = """(() => {
      const input=document.querySelector('#root-grant-document-read'),dialog=input.closest('#inspector');
      const r=input.getBoundingClientRect(),d=dialog.getBoundingClientRect();
      return innerWidth>=450&&innerWidth<=500&&outerHeight===900&&r.width>0&&r.height>0
        &&r.left>=Math.max(0,d.left)&&r.right<=Math.min(innerWidth,d.right)
        &&r.top>=Math.max(0,d.top)&&r.bottom<=Math.min(innerHeight,d.bottom)
        &&document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)===input
        &&dialog.scrollWidth<=dialog.clientWidth+1;
    })()"""
    try:
        ui.check('root document grant control is reachable in a narrow window', visible)
    except Exception:
        ui.report['root_document_grant_geometry'] = ui.js("""const input=document.querySelector('#root-grant-document-read');
          const d=input.closest('#inspector'), r=input.getBoundingClientRect();
          const hit=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
          return {width:innerWidth,height:outerHeight,rect:r.toJSON(),inspector:d.getBoundingClientRect().toJSON(),
            scroll:[d.scrollWidth,d.clientWidth],hit:{tag:hit?.tagName,id:hit?.id},scrollTop:d.scrollTop};""")
        raise
    ui.snapshot(output, 'root-document-grant-narrow', 450, 900, preserve_scroll=True)
    base.require(ui.js('return ' + visible), 'root document grant control moved during screenshot')
    ui.click(choice)
    ui.click('#root-grant-create')
    selected = ui.check('root document grant is explicit and separate from plain read', """(() => {
      const calls=window.smokeObservations.rpc;
      const grant=calls.findLast(x=>x.method==='grant.grant'&&x.params.target==='workspace_root');
      const row=grant?.result?.grants?.[0];
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      if(!row||row.document_read!==true||grant.params.document_read!==true
        ||grant.params.consumer_session_id!==%s||grant.params.root_path!==%s
        ||JSON.stringify(grant.params.scopes)!=='["read"]'||list?.version!==4)return false;
      const rows=list.grants.filter(g=>g.root_id===row.root_id);
      if(rows.length!==2||rows.find(g=>g.document_read)?.grant_id!==row.grant_id
        ||document.querySelectorAll('#root-grant-list li').length!==2
        ||document.querySelector('#root-grant-document-read').checked)return false;
      return row.grant_id;
    })()""" % (json.dumps(consumer), json.dumps(str(attached))))
    ui.click('#root-grant-list [data-root-grant=' + json.dumps(selected) + ']')
    ui.check('root document grant revoke leaves ordinary read in place', """(() => {
      const calls=window.smokeObservations.rpc;
      const revoke=calls.findLast(x=>x.method==='grant.revoke');
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      return revoke?.params.grant_id===%s&&list?.version===4
        &&list.grants.length===1&&list.grants[0].document_read===false
        &&list.history.events.some(e=>e.action==='revoked'&&e.grant.grant_id===%s&&e.grant.document_read===true)
        &&document.querySelectorAll('#root-grant-list li').length===1;
    })()""" % (json.dumps(selected), json.dumps(selected)))
    ui.driver.set_window_rect(width=1440, height=1000)


def exercise_root_image_grant(ui, output, consumer, attached):
    ui.check('root image grant v4 defaults off independently from document read', """(() => {
      const calls=window.smokeObservations.rpc;
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      const row=list?.grants?.[0];
      const choice=document.querySelector('#root-grant-image-read');
      return list?.version===4&&list.grants.length===1&&row.image_read===false
        &&row.document_read===false&&!choice.checked&&!choice.disabled
        &&!document.querySelector('#root-grant-image-option').hidden
        &&document.querySelector('#root-grant-image-option').textContent.includes('规范化副本');
    })()""")
    screenshot_geometry = {}
    def capture_narrow(name, geometry, label):
        sample = 'return {innerWidth:window.innerWidth,innerHeight:window.innerHeight,outerHeight:window.outerHeight};'
        before = ui.js(sample)
        base.require(450 <= before['innerWidth'] <= 500 and before['outerHeight'] == 900,
                     'root image screenshot window must be 450–500x900')
        ui.snapshot(output, name, before['innerWidth'], 900, preserve_scroll=True)
        after = ui.js(sample)
        ui.check(label, geometry)
        base.require(before == after, 'root image screenshot viewport changed')
        png = (output / (name + '.png')).read_bytes()
        base.require(png[:8] == b'\x89PNG\r\n\x1a\n' and png[12:16] == b'IHDR',
                     'root image screenshot is not PNG')
        width, height = int.from_bytes(png[16:20], 'big'), int.from_bytes(png[20:24], 'big')
        base.require((width, height) == (before['innerWidth'], before['innerHeight']),
                     'root image screenshot dimensions differ from viewport')
        screenshot_geometry[name + '.png'] = {**before, 'png_width': width, 'png_height': height}

    ui.driver.set_window_rect(width=450, height=900)
    ui.js("document.querySelector('#root-grant-image-option').scrollIntoView({block:'center',inline:'nearest'});")
    # Measure every clipping ancestor and the actual hit target, preserving the
    # natural settings-dialog scroll for both screenshots.
    geometry = """(() => {
      const visible=element=>{
        const r=element.getBoundingClientRect();
        let clip={left:0,top:0,right:innerWidth,bottom:innerHeight};
        for(let parent=element.parentElement;parent;parent=parent.parentElement){
          const style=getComputedStyle(parent),p=parent.getBoundingClientRect();
          if(/auto|scroll|hidden|clip/.test(style.overflowX)){
            clip.left=Math.max(clip.left,p.left+parent.clientLeft);
            clip.right=Math.min(clip.right,p.left+parent.clientLeft+parent.clientWidth);
          }
          if(/auto|scroll|hidden|clip/.test(style.overflowY)){
            clip.top=Math.max(clip.top,p.top+parent.clientTop);
            clip.bottom=Math.min(clip.bottom,p.top+parent.clientTop+parent.clientHeight);
          }
        }
        const hit=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
        return r.width>0&&r.height>0&&r.left>=clip.left-1&&r.right<=clip.right+1
          &&r.top>=clip.top-1&&r.bottom<=clip.bottom+1&&!!hit&&(hit===element||element.contains(hit));
      };
      const elements=SELECTORS.map(selector=>document.querySelector(selector));
      return innerWidth>=450&&innerWidth<=500&&outerHeight===900&&elements.every(e=>e&&visible(e))
        &&document.documentElement.scrollWidth<=innerWidth+1
        &&document.querySelector('#inspector').scrollWidth<=document.querySelector('#inspector').clientWidth+1;
    })()"""
    controls = geometry.replace('SELECTORS', json.dumps([
        '#root-grant-image-read', '#root-grant-image-option', '#root-grant-create']))
    ui.check('root image checkbox explanation and grant button are reachable in a narrow window', controls)
    capture_narrow('root-image-grant-narrow', controls,
                   'root image grant controls remain reachable after screenshot')
    ui.click('#root-grant-image-read')
    ui.click('#root-grant-create')
    image = ui.check('root image grant is explicit and does not grant document parsing', """(() => {
      const calls=window.smokeObservations.rpc;
      const request=calls.findLast(x=>x.method==='grant.grant'&&x.params.target==='workspace_root');
      const row=request?.result?.grants?.[0];
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      return row?.image_read===true&&row.document_read===false&&list?.version===4
        &&request.params.image_read===true&&!Object.hasOwn(request.params,'document_read')
        &&request.params.consumer_session_id===%s&&request.params.root_path===%s
        &&JSON.stringify(request.params.scopes)==='["read"]'
        &&list.grants.length===2&&new Set(list.grants.map(g=>g.grant_id)).size===2
        &&!document.querySelector('#root-grant-image-read').checked&&row.grant_id;
    })()""" % (json.dumps(consumer), json.dumps(str(attached))))
    ui.click('#root-grant-document-read')
    ui.click('#root-grant-create')
    document = ui.check('root image and document permissions coexist as independent grants', """(() => {
      const calls=window.smokeObservations.rpc;
      const request=calls.findLast(x=>x.method==='grant.grant'&&x.params.target==='workspace_root');
      const row=request?.result?.grants?.[0];
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      return row?.document_read===true&&row.image_read===false
        &&request.params.document_read===true&&!Object.hasOwn(request.params,'image_read')
        &&list?.version===4&&list.grants.length===3
        &&list.grants.filter(g=>g.image_read===true).length===1
        &&list.grants.find(g=>g.image_read===true).grant_id===%s
        &&row.grant_id!==%s&&row.grant_id;
    })()""" % (json.dumps(image), json.dumps(image)))
    selector = '#root-grant-list [data-root-grant=' + json.dumps(image) + ']'
    ui.js("document.querySelector(arguments[0]).closest('li').scrollIntoView({block:'center',inline:'nearest'});", selector)
    revoke = geometry.replace('SELECTORS', json.dumps([selector]))
    revoke = revoke.replace(
        'return innerWidth>=450',
        "elements.push(elements[0]?.closest('li'));return innerWidth>=450")
    ui.check('root image revoke button is reachable in a narrow window', revoke)
    capture_narrow('root-image-grant-revoke-narrow', revoke,
                   'root image revoke remains reachable after screenshot')
    ui.click(selector)
    ui.check('revoking image permission preserves the separate document and ordinary grants', """(() => {
      const calls=window.smokeObservations.rpc;
      const request=calls.findLast(x=>x.method==='grant.revoke');
      const list=calls.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      return request?.params.grant_id===%s&&list?.version===4&&list.grants.length===2
        &&list.grants.every(g=>g.image_read===false)
        &&list.grants.some(g=>g.grant_id===%s&&g.document_read===true)
        &&list.history.events.some(e=>e.action==='revoked'&&e.grant.grant_id===%s
          &&e.grant.image_read===true&&e.grant.document_read===false);
    })()""" % (json.dumps(image), json.dumps(document), json.dumps(image)))
    ui.click('#root-grant-list [data-root-grant=' + json.dumps(document) + ']')
    ui.check('root image scenario leaves only the original ordinary read grant', """(() => {
      const list=window.smokeObservations.rpc.findLast(x=>x.method==='grant.list')?.result?.workspace_roots;
      return list?.version===4&&list.grants.length===1&&list.grants[0].image_read===false
        &&list.grants[0].document_read===false&&!document.querySelector('#root-grant-image-read').checked;
    })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    return {'version': 4, 'explicit_image_grants': 1, 'independent_document_grants': 1,
            'explicit_revocations': 2, 'window_width': screenshot_geometry['root-image-grant-narrow.png']['innerWidth'], 'window_height': 900,
            'screenshot_geometry': screenshot_geometry,
            'screenshots': ['root-image-grant-narrow.png', 'root-image-grant-revoke-narrow.png']}


def exercise_history_grants(ui, endpoint, token, workspace, fixture, output, report, observe):
    """Actual UI and private two-tab events; no model or source-content reads."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'grants': 'same-workspace session main history'}
    narrow = report['grant_viewport_css_px'] = {}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('history Grant login ready', "!document.querySelector('#app-view').hidden && document.querySelector('#sessions-status').textContent.includes('已加载')")
    ids = []
    for title in ['History source', 'History consumer']:
        ui.type('#session-title', title)
        ui.click('#create-session-btn')
        ui.check('created ' + title, "document.querySelector('#chat-title').textContent===" + json.dumps(title))
        ids.append(ui.js("return document.querySelector('#session-list .session-item.is-selected').dataset.sessionId;"))
    source, consumer = ids
    ui.panel('#authorization-panel')
    ui.check('authorization opens only the active outer disclosure', "document.querySelector('#authorization-panel').open&&document.querySelectorAll('#inspector > details[open]').length===1&&!document.querySelector('#authorization-panel details[open]')")
    ui.click('#root-grants > summary')
    ui.type('#root-grant-path', '/unsubmitted-ux-draft')
    ui.click('#root-grant-refresh')
    ui.check('manual authorization disclosure and draft survive reconciliation', "document.querySelector('#root-grants').open&&!document.querySelector('#root-grant-refresh').disabled&&document.querySelector('#root-grant-path').value==='/unsubmitted-ux-draft'")
    for session_id in (source, consumer):
        ui.click('#session-list [data-session-id=' + json.dumps(session_id) + ']')
        ui.check('session selection completes', "document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(session_id))
        ui.panel('#authorization-panel')
        ui.check('new session starts with collapsed authorization controls and no old draft', "!document.querySelector('#authorization-panel details[open]')&&document.querySelector('#root-grant-path').value===''")
    ui.js("document.querySelector('#history-grants').open=true;return true;")
    ui.check('history Grant capability and receiver shown', "!document.querySelector('#history-grants').hidden && document.querySelector('#history-grant-consumer').textContent.includes(" + json.dumps(consumer) + ")")
    ui.type('#history-grant-source', source)
    ui.js("const b=document.querySelector('#history-grant-create');b.click();b.click();return true;")
    ui.check('one explicit session history Grant with creator', "(()=>{const r=window.smokeObservations.rpc.filter(c=>c.method==='grant.grant'&&c.params.target==='session_history');return r.length===1&&r[0].result?.grants?.length===1&&r[0].result.grants[0].created_by&&document.querySelectorAll('#history-grant-list li').length===1&&!document.querySelector('#history-grant-refresh').disabled;})()")
    ui.select('#history-grant-target', 'session_artifacts')
    ui.check('artifact scope starts with no inherited history authority', "document.querySelectorAll('#history-grant-list li').length===0&&document.querySelector('#history-grant-source').value===" + json.dumps(source))
    ui.click('#history-grant-refresh')
    ui.check('artifact snapshot is independently empty', "document.querySelectorAll('#history-grant-list li').length===0&&!document.querySelector('#history-grant-refresh').disabled")
    ui.click('#history-grant-create')
    ui.check('artifact Grant created separately', "(()=>{const r=window.smokeObservations.rpc.filter(c=>c.method==='grant.grant'&&c.params.target==='session_artifacts');return r.length===1&&r[0].result?.grants?.[0]?.target==='session_artifacts'&&document.querySelectorAll('#history-grant-list li').length===1&&!document.querySelector('#history-grant-refresh').disabled;})()")
    ui.check('history Grant creation does not submit or read private content', "!window.smokeObservations.rpc.some(c=>['session.submit','session.resume','session.search','session.event.get'].includes(c.method))")
    ui.js("document.querySelector('#history-grant-records').parentElement.open=true;return true;")
    ui.js("document.querySelector('#history-grants').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'history-grants-desktop', 1440, 1000, follow_bottom=False)
    narrow['history-grants-narrow'] = capture_narrow_grant(
        ui, output, 'history-grants-narrow', 'history Grant narrow layout',
        '#history-grant-create', '#history-grants', """!target.disabled
          &&visibleInPane(section.querySelector('#history-grant-source'))
          &&visibleInPane(section.querySelector('#history-grant-target'))
          &&section.querySelector('#history-grant-target').value==='session_artifacts'""")
    attached = Path(workspace).parent / 'attached-reference'
    attached.mkdir()
    (attached / 'evidence.txt').write_text('read-only attached evidence', encoding='utf-8')
    ui.close_inspector()
    ui.open_workspace_settings(js=True)
    ui.check('global settings contain no current session authorization entry', "document.querySelector('#settings-dialog').open&&!document.querySelector('#settings-open-session-permissions')&&!document.querySelector('#settings-dialog #authorization-panel')")
    ui.click('#settings-close')
    ui.panel('#authorization-panel')
    ui.check('direct authorization tab belongs to session tools', "document.querySelector('#inspector-nav-authorization-panel')?.getAttribute('aria-selected')==='true'&&!document.querySelector('#settings-dialog').open")
    ui.check('root Grant capability and current receiver shown', "!document.querySelector('#root-grants').hidden&&document.querySelector('#root-grant-consumer').textContent.includes(" + json.dumps(consumer) + ")")
    ui.click('#root-grants > summary')
    ui.type('#root-grant-path', str(attached))
    ui.check('root advanced effects start collapsed and unchecked', "!document.querySelector('#root-grant-advanced').open&&['execute','document-read','image-read'].every(effect=>!document.querySelector('#root-grant-'+effect).checked)")
    ui.js("const b=document.querySelector('#root-grant-create');b.click();b.click();return true;")
    ui.check('root Grant is explicitly read-only and duplicate clicks coalesce', "(()=>{const r=window.smokeObservations.rpc.filter(c=>c.method==='grant.grant'&&c.params.target==='workspace_root');return r.length===1&&r[0].result?.grants?.[0]?.scope==='read'&&document.querySelectorAll('#root-grant-list li').length===1&&!document.querySelector('#root-grant-refresh').disabled;})()")
    ui.js("document.querySelector('#root-grants').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'root-grants-desktop', 1440, 1000, follow_bottom=False)
    narrow['root-grants-narrow'] = capture_narrow_grant(
        ui, output, 'root-grants-narrow', 'root Grant narrow layout has no horizontal overflow',
        '#root-grant-create', '#root-grants', """!target.disabled
          &&visibleInPane(section.querySelector('#root-grant-path'))
          &&visibleInPane(section.querySelector('#root-grant-mode'))
          &&section.querySelector('#root-grant-mode').value==='read'""")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#history-grants').open=true;return true;")
    ui.select('#history-grant-target', 'session_history')
    ui.click('#history-grant-refresh')
    ui.check('history scope remains independently granted', "document.querySelectorAll('#history-grant-list li').length===1&&!document.querySelector('#history-grant-refresh').disabled")
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint + '#session=' + consumer])
    base.wait_for('history Grant peer tab', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('history Grant peer restores consumer', "!document.querySelector('#app-view').hidden && document.querySelector('#chat-title').textContent==='History consumer'")
    observe(ui)
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#history-grants').open=true;return true;")
    ui.click('#history-grant-refresh')
    ui.check('history Grant peer sees current authority', "document.querySelectorAll('#history-grant-list li').length===1&&!document.querySelector('#history-grant-refresh').disabled")
    ui.type('#history-grant-source', source)
    ui.driver.switch_to_window(first)
    ui.js("document.querySelector('#history-grant-list button').click();return true;")
    ui.check('history Grant own revoke settles once', "document.querySelectorAll('#history-grant-list li').length===0&&!document.querySelector('#history-grant-create').disabled")
    ui.driver.switch_to_window(second)
    ui.check('history Grant private revoke reaches peer and preserves draft', "window.smokeObservations.grantEvents.some(e=>e.target==='session_history')&&document.querySelectorAll('#history-grant-list li').length===0&&document.querySelector('#history-grant-source').value===" + json.dumps(source))
    ui.click('#history-grant-refresh')
    ui.check('history Grant revoked record is factual', "document.querySelector('#history-grant-records').textContent.includes('撤销历史读取')&&!document.querySelector('#history-grant-refresh').disabled")
    ui.select('#history-grant-target', 'session_artifacts')
    ui.click('#history-grant-refresh')
    ui.check('history revoke leaves artifact permission current', "document.querySelectorAll('#history-grant-list li').length===1&&!document.querySelector('#history-grant-refresh').disabled")
    ui.driver.switch_to_window(first)
    ui.select('#history-grant-target', 'session_artifacts')
    ui.click('#history-grant-refresh')
    ui.check('artifact creator sees current authority', "document.querySelectorAll('#history-grant-list li').length===1&&!document.querySelector('#history-grant-refresh').disabled")
    ui.js("document.querySelector('#history-grant-list button').click();return true;")
    ui.check('artifact own revoke settles once', "document.querySelectorAll('#history-grant-list li').length===0&&!document.querySelector('#history-grant-create').disabled")
    ui.driver.switch_to_window(second)
    ui.check('artifact private revoke reaches peer preserving source draft', "window.smokeObservations.grantEvents.some(e=>e.target==='session_artifacts')&&document.querySelectorAll('#history-grant-list li').length===0&&document.querySelector('#history-grant-source').value===" + json.dumps(source))
    ui.click('#history-grant-refresh')
    ui.check('artifact revoke record retains its own scope', "document.querySelector('#history-grant-records').textContent.includes('撤销工具文本产物读取')&&!document.querySelector('#history-grant-refresh').disabled")
    ui.close_inspector()
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('root Grant peer sees same-client authority', "document.querySelectorAll('#root-grant-list li').length===1&&!document.querySelector('#root-grant-refresh').disabled")
    ui.type('#root-grant-path', str(attached))
    ui.driver.switch_to_window(first)
    ui.close_inspector()
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('root Grant creator has current revoke control', "document.querySelectorAll('#root-grant-list li').length===1&&!document.querySelector('#root-grant-list button').disabled")
    ui.js("document.querySelector('#root-grant-list button').click();return true;")
    ui.check('root Grant creator revoke settles', "document.querySelectorAll('#root-grant-list li').length===0&&!document.querySelector('#root-grant-create').disabled")
    ui.driver.switch_to_window(second)
    ui.check('root Grant private revoke reaches peer preserving path draft', "window.smokeObservations.grantEvents.some(e=>e.target==='workspace_root')&&document.querySelectorAll('#root-grant-list li').length===0&&document.querySelector('#root-grant-path').value==="+json.dumps(str(attached)))
    ui.click('#root-grant-refresh')
    ui.check('root Grant history shows actual revoke', "document.querySelector('#root-grant-records').textContent.includes('撤销只读附加根')&&!document.querySelector('#root-grant-refresh').disabled")
    report['grant_peer'] = ui.check('history Grant peer issued no mutations', """(() => {
      const {rpc, grantEvents}=window.smokeObservations;
      const mutations=rpc.filter(c=>c.method==='grant.grant'||c.method==='grant.revoke').length;
      return mutations===0&&{mutations, revocations:grantEvents.map(
        ({target,grant_id,consumer_session_id})=>({target,grant_id,consumer_session_id}))};
    })()""")
    ui.driver.close()
    ui.driver.switch_to_window(first)
    ui.js("document.querySelector('#root-grant-form details').open=true;return true;")
    for mode, execute, expected, label in [
            ('read_write', False, 'read_write', '读写'),
            ('read', True, 'read_execute', '读取与执行命令'),
            ('read_write', True, 'read_write_execute', '读写与执行命令')]:
        ui.select('#root-grant-mode', mode)
        if bool(ui.js("return document.querySelector('#root-grant-execute').checked;")) != execute:
            ui.click('#root-grant-execute')
        ui.click('#root-grant-create')
        ui.check('root Grant explicit effect mode ' + expected,
                 "(()=>{const calls=window.smokeObservations.rpc.filter(c=>c.method==='grant.grant'&&c.params.target==='workspace_root');const last=calls.at(-1);return last?.result?.grants?.[0]?.scope===" + json.dumps(expected) +
                 "&&document.querySelectorAll('#root-grant-list li').length===1&&document.querySelector('#root-grant-list').textContent.includes(" + json.dumps(label) + ")&&!document.querySelector('#root-grant-create').disabled;})()")
        if expected == 'read_write_execute':
            ui.js("document.querySelector('#root-grants').scrollIntoView({block:'start'});return true;")
            ui.snapshot(output, 'root-effects-desktop', 1440, 1100, follow_bottom=False)
            narrow['root-effects-narrow'] = capture_narrow_grant(
                ui, output, 'root-effects-narrow', 'root Grant effect controls fit narrow layout',
                '#root-grant-execute', '#root-grants', """target.checked&&!target.disabled
                  &&visibleInPane(section.querySelector('#root-grant-mode'))
                  &&visibleInPane(section.querySelector('#root-grant-create'))
                  &&!section.querySelector('#root-grant-create').disabled
                  &&section.querySelector('#root-grant-mode').value==='read_write'""")
        ui.js("document.querySelector('#root-grant-list button').click();return true;")
        ui.check('root Grant effect mode revoked ' + expected, "document.querySelectorAll('#root-grant-list li').length===0&&!document.querySelector('#root-grant-create').disabled")
    ui.select('#root-grant-mode', 'read')
    ui.click('#root-grant-execute')
    ui.check('root Grant effect selection reset explicitly to read', "document.querySelector('#root-grant-mode').value==='read'&&!document.querySelector('#root-grant-execute').checked")
    ui.check('root Grant creator retains original path for explicit regrant', "document.querySelector('#root-grant-path').value===" + json.dumps(str(attached)))
    ui.click('#root-grant-create')
    ui.check('root Grant regranted before logout', "document.querySelectorAll('#root-grant-list li').length===1&&!document.querySelector('#root-grant-create').disabled")
    exercise_root_document_grant(ui, output, consumer, attached)
    report['root_image_grants'] = exercise_root_image_grant(ui, output, consumer, attached)
    ui.close_inspector()
    ui.menu_click_js('#logout-btn')
    ui.check('root Grant logout clears paths authority and records', "document.querySelector('#root-grant-mode').value==='read'&&!document.querySelector('#root-grant-execute').checked&&!document.querySelector('#root-grant-document-read').checked&&!document.querySelector('#root-grant-image-read').checked&&document.querySelector('#root-grant-path').value===''&&document.querySelectorAll('#root-grant-list li').length===0&&document.querySelectorAll('#root-grant-records li').length===0")
    ui.check('history Grant logout', "!document.querySelector('#login-view').hidden&&document.querySelectorAll('#history-grant-list li').length===0&&document.querySelectorAll('#history-grant-records li').length===0&&document.querySelector('#history-grant-source').value===''")
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('history Grant relogin lists sessions without selecting one', "!document.querySelector('#app-view').hidden && document.querySelectorAll('#session-list .session-item').length===2&&!document.querySelector('#session-list .is-selected')")
    ui.js("document.querySelector('#session-list [data-session-id=\"" + consumer + "\"]').click();return true;")
    ui.check('history Grant consumer explicitly selected after relogin', "document.querySelector('#chat-title').textContent==='History consumer'")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#history-grants').open=true;return true;")
    ui.click('#history-grant-refresh')
    ui.check('history Grant relogin inherits neither authority nor records', "document.querySelectorAll('#history-grant-list li').length===0&&document.querySelectorAll('#history-grant-records li').length===0&&!document.querySelector('#history-grant-refresh').disabled")
    ui.select('#history-grant-target', 'session_artifacts')
    ui.click('#history-grant-refresh')
    ui.check('artifact relogin inherits neither authority nor records', "document.querySelectorAll('#history-grant-list li').length===0&&document.querySelectorAll('#history-grant-records li').length===0&&!document.querySelector('#history-grant-refresh').disabled")
    ui.close_inspector()
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('root Grant relogin inherits neither authority nor records', "document.querySelectorAll('#root-grant-list li').length===0&&document.querySelectorAll('#root-grant-records li').length===0&&!document.querySelector('#root-grant-refresh').disabled")
    report['workspace_roots'] = {'explicit_read_only_grants': 2, 'explicit_effect_grants': 3, 'explicit_revocations': 4, 'logout_revokes': True,
        'private_peer_notification': True, 'draft_preserved': True, 'relogin_empty': True, 'provider_requests': 0}
    base.require(not any((fixture.count, fixture.attempts, fixture.rejected, fixture.errors, fixture.probes, fixture.probe_rejected)), 'history Grant UI unexpectedly contacted the fixture')
    report['session_history_grants'] = {'explicit_grants': 2, 'revocations': 2, 'artifact_scope_independent': True, 'private_peer_notification': True,
        'draft_preserved': True, 'relogin_empty': True, 'provider_requests': 0, 'real_provider_calls': 0}
