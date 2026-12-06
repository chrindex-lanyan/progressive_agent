"""Owned Firefox fixture for explicit previews of accepted input documents."""
import json
import os
from pathlib import Path
import re
import uuid

import browser_smoke as base
from browser_smoke_artifacts import observe_artifacts, preview_cancel_rpc, snapshot_page_preview
from browser_smoke_document_uploads import (
    ATTACHMENT, PAGE, asset, ensure_ready, latest, observe_document_uploads, user_parts,
)
from browser_smoke_images import fixture_rpc, replace_draft_text

PREVIEW = 'session.input.documents.preview'
CANCEL = 'session.artifact.preview.cancel'
ARTIFACT_METHODS = ('session.artifact.preview', 'session.artifact.office_preview')
FORMATS = ('pdf', 'docx')
CAP_FORMATS = ('pdf', 'docx', 'xlsx', 'pptx')
PROMPT = 'Keep these two original documents for explicit page previews.'
FINAL = 'INPUT DOCUMENT PREVIEW FIXTURE CONSUMED'
HASH = re.compile(r'[0-9a-f]{64}')


def preview_capability(info, expected, office):
    if not isinstance(info, dict) or not isinstance(info.get('capabilities'), list):
        return False
    if not expected:
        return PREVIEW not in info['capabilities'] and 'input_document_preview' not in info
    value = info.get('input_document_preview')
    return (info['capabilities'].count(PREVIEW) == 1
            and isinstance(value, dict) and set(value) == {'version', 'formats'}
            and type(value['version']) is int and value['version'] == 1
            and value['formats'] == list(CAP_FORMATS if office else ('pdf',)))


def input_document_preview_reply(fixture, n, body):
    base.require(n == 1, 'preview fixture received an extra model request')
    text, images = user_parts(body)
    expected = fixture.input_preview_documents
    base.require(text.endswith(PROMPT) and not images
                 and ATTACHMENT.findall(text) == [(row['document_id'], row['format']) for row in expected]
                 and all(row['asset']['sha256'] not in text for row in expected),
                 'consumption changed the frozen attachment list or inlined originals')
    return n, {'role': 'assistant', 'content': FINAL}, 'stop'


def counters(fixture):
    with fixture.lock:
        return {'attempts': fixture.attempts, 'requests': fixture.count, 'rejected': fixture.rejected,
                'stream_errors': fixture.errors, 'probes': fixture.probes, 'probe_rejected': fixture.probe_rejected}


def closed_preview_metadata(params, result, session, item, page):
    try:
        ident = uuid.UUID(params['preview_id'])
    except (KeyError, TypeError, ValueError, AttributeError):
        return False
    if (not ident.int or params != {
        'preview_id': str(ident), 'session_id': session, 'document_id': item['document_id'],
        'expected_sha256': item['asset']['sha256'], 'page': page,
    } or type(params.get('page')) is not int):
        return False
    if not isinstance(result, dict) or set(result) != {
        'preview_id', 'session_id', 'document_id', 'source_sha256', 'page', 'pages',
        'mime', 'width', 'height', 'bytes', 'sha256',
    }:
        return False
    return (all(result[key] == params[key] for key in ('preview_id', 'session_id', 'document_id', 'page'))
            and result['source_sha256'] == item['asset']['sha256'] and result['mime'] == 'image/png'
            and all(type(result[key]) is int for key in ('page', 'pages', 'width', 'height', 'bytes'))
            and page <= result['pages'] <= 1000
            and 1 <= result['width'] <= 1600 and 1 <= result['height'] <= 1600
            and result['width'] * result['height'] <= 1500000 and 1 <= result['bytes'] <= 512 * 1024
            and isinstance(result['sha256'], str) and HASH.fullmatch(result['sha256']) is not None)


def card_selector(scope, item):
    return f'#{scope} .input-document[data-document-id={json.dumps(item["document_id"])}]'


def check_card(ui, selector, fmt):
    ui.check(fmt + ' input card offers explicit preview and original download', """(() => {
      const card=document.querySelector(%s), buttons=card?.querySelectorAll(':scope > button');
      return buttons?.length===2&&buttons[0].textContent==='下载到本机打开'
        &&buttons[1].textContent===%s&&!buttons[1].disabled;
    })()""" % (json.dumps(selector), json.dumps('预览 ' + fmt.upper())))


def download_original(ui, downloads, window, selector, item, original):
    fmt = item['format']
    filename = 'document-' + item['asset']['sha256'][:12] + '.' + fmt
    file = Path(downloads) / filename
    base.require(not file.exists(), 'fixture download destination already exists')
    ui.click(selector + ' > button:first-of-type')
    ui.check(fmt + ' shows a verified original download', 'document.querySelector(%s)?.download===%s'
             % (json.dumps(selector + ' .artifact-actions a'), json.dumps(filename)))
    ui.click(selector + ' .artifact-actions a')
    ui.driver.switch_to_window(window)
    base.wait_for(fmt + ' original download retains exact bytes', lambda: file.is_file() and file.read_bytes() == original)
    base.require(asset(file.read_bytes()) == item['asset'], 'download identity differs from the accepted asset')
    file.unlink()
    ui.click(selector + ' .artifact-actions button')
    return {'document_id': item['document_id'], 'filename': filename, **item['asset']}


def preview_page(ui, selector, session, item, page=1, *, after_rpc_id=0):
    request = base.wait_for('input document preview replies', lambda: ui.js("""
      const request=window.smokeObservations.rpc.findLast(x=>x.method===arguments[0]
        &&x.params.document_id===arguments[1]&&x.params.page===arguments[2]&&x.id>arguments[3]);
      return request?.result||request?.error?request:null;
    """, PREVIEW, item['document_id'], page, after_rpc_id), seconds=46)
    result = request.get('result')
    base.require(not request.get('error') and closed_preview_metadata(request['params'], result, session, item, page),
                 'input preview returned unexpected closed source or PNG metadata: ' + str(request.get('error')))
    if item['format'] == 'pdf':
        base.require(result['pages'] == 2, 'the two-page fixture lost a PDF page')
    image_selector = selector + ' .artifact-preview-image img'
    ui.check(item['format'] + ' preview displays the returned PNG geometry', """(() => {
      const image=document.querySelector(%s);
      return image?.complete&&image.src.startsWith('blob:')&&image.naturalWidth===%d&&image.naturalHeight===%d;
    })()""" % (json.dumps(image_selector), result['width'], result['height']))
    blob = ui.driver.execute_async_script("""
      const done=arguments[arguments.length-1],image=document.querySelector(arguments[0]);
      fetch(image.src).then(response=>response.blob()).then(async blob=>{
        const png=new Uint8Array(await blob.arrayBuffer());
        const sha256=Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',png)),
          byte=>byte.toString(16).padStart(2,'0')).join('');
        const canvas=document.createElement('canvas');
        canvas.width=image.naturalWidth;canvas.height=image.naturalHeight;
        const context=canvas.getContext('2d',{willReadFrequently:true});
        context.drawImage(image,0,0);
        const data=context.getImageData(0,0,canvas.width,canvas.height).data;
        let ink=0;
        for(let index=0;index<data.length;index+=4){
          if(data[index]<224||data[index+1]<224||data[index+2]<224)ink++;
        }
        done({mime:blob.type,bytes:png.length,sha256,ink});
      }).catch(()=>done(null));
    """, script_args=[image_selector], sandbox=None, script_timeout=10000)
    base.require(blob and blob['mime'] == 'image/png' and blob['bytes'] == result['bytes']
                 and blob['sha256'] == result['sha256'] and blob['ink'] > 0,
                 'the visible page differs from the verified PNG reply')
    ui.check(item['format'] + ' input preview uses no embedded document viewer', """(() => {
      const card=document.querySelector(%s);return card&&!card.querySelector('iframe,object,embed');
    })()""" % json.dumps(selector))
    return {**result, 'rpc_id': request['id'], 'ink_pixels': blob['ink']}


QUEUED_PAGER_METRICS = """((selector, source, page, mode) => {
  const panel=document.querySelector(selector+' .artifact-preview');
  const pager=panel?.closest('#session-documents');
  const image=panel?.querySelector('.artifact-preview-image img');
  if(!pager||panel.hidden||!image?.complete||!image.naturalWidth||!image.src.startsWith('blob:')
    ||image.src!==source||innerWidth!==450||outerHeight!==900)return false;
  const box=pager.getBoundingClientRect();
  const left=box.left+pager.clientLeft,top=box.top+pager.clientTop;
  const sticky=pager.querySelector(':scope > .artifact-actions').getBoundingClientRect();
  const clip={left:Math.max(0,left),top:Math.max(0,top,sticky.bottom),
    right:Math.min(innerWidth,left+pager.clientWidth),bottom:Math.min(innerHeight,top+pager.clientHeight)};
  if(clip.right<=clip.left||clip.bottom<=clip.top||pager.scrollWidth>pager.clientWidth+1
    ||document.documentElement.scrollWidth>innerWidth+1)return false;
  const nav=panel.querySelector('.artifact-preview-navigation');
  const input=nav?.querySelector('input');
  if(!nav||nav.hidden||input?.value!==String(page))return false;
  if(mode==='controls'){
    const previous=nav.querySelector('button:first-of-type'),next=nav.querySelector('button:last-of-type');
    if(previous?.disabled!==(page===1)||next?.disabled!==(page===2))return false;
    const controls=[panel.querySelector(':scope > button'),input,
      nav.querySelector('[data-preview-jump]'),page===1?next:previous];
    return controls.every(control=>{
      if(!control||control.disabled)return false;
      const r=control.getBoundingClientRect();
      const hit=document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
      return r.width>0&&r.height>0&&r.left>=clip.left&&r.right<=clip.right
        &&r.top>=clip.top&&r.bottom<=clip.bottom&&control.contains(hit);
    })&&{visible_controls:controls.length};
  }
  const r=image.getBoundingClientRect();
  const shown={left:Math.max(r.left,clip.left),top:Math.max(r.top,clip.top),
    right:Math.min(r.right,clip.right),bottom:Math.min(r.bottom,clip.bottom)};
  const visible=shown.bottom-shown.top;
  if(visible<150||r.left<clip.left-1||r.right>clip.right+1
    ||shown.right<=shown.left||r.width<=0||r.height<=0)return false;
  const canvas=document.createElement('canvas');
  canvas.width=image.naturalWidth;canvas.height=image.naturalHeight;
  const context=canvas.getContext('2d',{willReadFrequently:true});
  context.drawImage(image,0,0);
  const firstX=Math.ceil((shown.left-r.left)*canvas.width/r.width);
  const firstY=Math.ceil((shown.top-r.top)*canvas.height/r.height);
  const lastX=Math.floor((shown.right-r.left)*canvas.width/r.width);
  const lastY=Math.floor((shown.bottom-r.top)*canvas.height/r.height);
  if(lastX<=firstX||lastY<=firstY)return false;
  const rgba=context.getImageData(firstX,firstY,lastX-firstX,lastY-firstY).data;
  let ink=0;
  for(let offset=0;offset<rgba.length;offset+=4){
    if(rgba[offset]<224||rgba[offset+1]<224||rgba[offset+2]<224)ink++;
  }
  return ink>0&&{visible_height:visible,ink_pixels:ink};
})"""


def queued_pdf_position(ui, card, page, mode, label, *, source=None):
    image_selector = card + ' .artifact-preview img'
    if source is None:
        source = ui.js('return document.querySelector(arguments[0]).src;', image_selector)
    target = card + ' .artifact-preview' + (' img' if mode == 'page' else ' > button')
    ui.js("""
      const element=document.querySelector(arguments[0]),pager=element.closest('#session-documents');
      pager.scrollIntoView({block:'nearest',inline:'nearest'});
      const sticky=pager.querySelector(':scope > .artifact-actions');
      const pagerTop=pager.getBoundingClientRect().top+pager.clientTop;
      const top=Math.max(0,pagerTop,sticky.getBoundingClientRect().bottom);
      const bottom=Math.min(innerHeight,pagerTop+pager.clientHeight);
      const rect=element.getBoundingClientRect();
      // The fixture places its text near the foot of the page.
      pager.scrollTop+=arguments[1]==='page'?rect.bottom-bottom+6:rect.top-top-6;
    """, target, mode)
    args = ','.join(json.dumps(value) for value in (card, source, page, mode))
    condition = QUEUED_PAGER_METRICS + '(' + args + ')'
    return ui.check(label, condition), condition


def snapshot_queued_pdf(ui, output, card, window):
    ui.driver.switch_to_window(window)
    ui.driver.set_window_rect(width=450, height=900)
    ui.check('queued PDF narrow actual viewport', 'innerWidth===450&&outerHeight===900')
    blob = ui.js("return document.querySelector(arguments[0]+' .artifact-preview img').src;", card)
    evidence = {'viewport': {'width': 450, 'height': 900}}
    for mode, label, name in (
        ('controls', 'queued PDF narrow controls are reachable', 'input-pdf-queued-narrow-controls'),
        ('page', 'queued PDF narrow rendered page is readable', 'input-pdf-queued-narrow'),
    ):
        measured, condition = queued_pdf_position(ui, card, 1, mode, label, source=blob)
        ui.snapshot(output, name, 450, 900, preserve_scroll=True)
        base.require(ui.js('return ' + condition) == measured, 'queued PDF changed during screenshot capture')
        evidence[mode] = {'page': 1, 'screenshot': name + '.png', **measured}
    queued_pdf_position(ui, card, 1, 'controls',
                        'queued PDF narrow controls are reachable after reading the page', source=blob)
    return evidence


def close_preview(ui, selector):
    image = ui.js("return document.querySelector(arguments[0]+' .artifact-preview img').src;", selector)
    ui.click(selector + ' .artifact-preview > button')
    ui.check('closing input preview removes the page and hides its panel', """(() => {
      const panel=document.querySelector(%s);return panel?.hidden&&!panel.querySelector('img');
    })()""" % json.dumps(selector + ' .artifact-preview'))
    revoked = ui.driver.execute_async_script("""
      const done=arguments[arguments.length-1];
      fetch(arguments[0]).then(()=>done(false),()=>done(true));
    """, script_args=[image], sandbox=None, script_timeout=10000)
    base.require(revoked, 'closed input preview left the prior Blob accessible')


def interrupt_preview(ui, source, replacement=None):
    return ui.driver.execute_async_script("""
      const done=arguments[arguments.length-1],rpc=window.smokeObservations.rpc,start=rpc.length;
      const source=document.querySelector(arguments[0]),replacement=arguments[1],method=arguments[2];
      source.querySelector(':scope > button:last-of-type').click();
      Promise.resolve().then(()=>{
        const request=rpc.slice(start).find(call=>call.method===method);
        if(!request)return done(null);
        if(replacement)document.querySelector(replacement+' > button:last-of-type').click();
        else source.querySelector('.artifact-preview > button').click();
        done({id:request.id,params:request.params});
      }).catch(()=>done(null));
    """, script_args=[source, replacement, PREVIEW], sandbox=None, script_timeout=10000)


def check_interrupted(ui, source, item, request, session):
    base.require(request and request['params'].get('document_id') == item['document_id']
                 and request['params'].get('session_id') == session
                 and request['params'].get('expected_sha256') == item['asset']['sha256'],
                 'could not interrupt a real input document preview')
    cancelled = preview_cancel_rpc(ui, request['params']['preview_id'], seconds=46)
    base.require(cancelled['cancelled'] and request['id'] < cancelled['id'],
                 'input document preview did not use the independent shared cancellation')
    base.wait_for('interrupted preview settles without restoring its page', lambda: ui.js("""
      const request=window.smokeObservations.rpc.find(call=>call.id===arguments[0]);
      const panel=document.querySelector(arguments[1]+' .artifact-preview');
      return !!((request?.result||request?.error)&&panel?.hidden&&!panel.querySelector('img'));
    """, request['id'], source), seconds=46)
    return cancelled


def exercise_input_document_previews(ui, endpoint, token, workspace, downloads, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    fixture_dir = Path(os.environ['PA_DOCUMENT_TEST_FIXTURES']).resolve(strict=True)
    tmp = (base.ROOT / 'tmp').resolve()
    base.require(owned.name == 'workspace' and owned.is_relative_to(tmp) and fixture_dir.is_relative_to(tmp),
                 'input preview requires owned repository tmp fixtures')
    local = owned.parent / 'input-preview-originals'
    local.mkdir(mode=0o700)
    originals = {fmt: (fixture_dir / ('sample.' + fmt)).read_bytes() for fmt in FORMATS}
    for fmt, data in originals.items():
        (local / ('input-preview.' + fmt)).write_bytes(data)
    initial = counters(fixture)
    base.require(not any(initial.values()), 'fixture received an unexpected initial Provider request')
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    window = ui.driver.current_window_handle
    observe_artifacts(ui, lambda driver: observe_document_uploads(driver, observe), preview_methods=(PREVIEW,))
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('input document preview and shared cancel are advertised', """(() => {
      const caps=[...document.querySelectorAll('#capabilities-chips .badge')].map(node=>node.textContent);
      return ['session.input.documents.preview','session.artifact.preview.cancel',
        'session.input.documents.page','session.input.document_uploads'].every(name=>caps.includes(name));
    })()""")
    info = latest(ui, 'system.info')['result']
    base.require(preview_capability(info, True, True), 'the independent preview fixture requires PDF and Office')
    ui.type('#session-title', 'Accepted input previews')
    ui.click('#create-session-btn')
    ui.check('input preview session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('input preview composer ready', "!document.querySelector('#composer-input').disabled")
    session = ui.js("return document.querySelector('.session-item.is-selected').dataset.sessionId;")
    fixture_rpc(ui, 'session.stop', {'session_id': session, 'mode': 'immediate'})
    ui.click('#composer-attachment-toggle')
    ui.click('#composer-attachment-document')
    for index, fmt in enumerate(FORMATS):
        ui.type('#composer-document-files', str(local / ('input-preview.' + fmt)))
        ensure_ready(ui, '#composer-document-upload-list li',
                     ['input-preview.' + entry for entry in FORMATS[:index+1]])
    finished = ui.js("""return window.smokeObservations.rpc.filter(row=>
      row.method==='session.document_upload.finish'&&row.result);""")
    base.require(len(finished) == 2 and all(call['result']['state'] == 'ready'
                 and call['result']['format'] == fmt
                 and {key: call['result'][key] for key in ('bytes', 'sha256')} == asset(originals[fmt])
                 for call, fmt in zip(finished, FORMATS, strict=True)), 'ready original identity differs')
    base.require(fixture_rpc(ui, PAGE, {'session_id': session}) == {'items': [], 'next_cursor': None},
                 'FINISH made an unaccepted draft visible in the input document pager')
    ui.check('uploading originals does not create automatic preview or download RPCs', """!window.smokeObservations.rpc.some(
      row=>['session.asset','session.input.documents.preview','session.artifact.preview.cancel'].includes(row.method))""")
    ui.type('#composer-input', PROMPT)
    ui.click('#send-btn')
    accepted = base.wait_for('input document batch accepted', lambda: ui.js("""
      return window.smokeObservations.rpc.findLast(row=>row.method==='session.submit'&&row.result)?.result.input||null;
    """))
    documents = accepted['documents']
    base.require(accepted['session_id'] == session and accepted['consumed_by'] is None
                 and [item['format'] for item in documents] == list(FORMATS)
                 and [item['upload_id'] for item in documents] == [call['params']['upload_id'] for call in finished]
                 and all(item['asset'] == asset(originals[item['format']]) for item in documents),
                 'accepted input does not reference the two queued originals')
    fixture.input_preview_documents = documents
    for fmt in FORMATS:
        (local / ('input-preview.' + fmt)).unlink()
    ui.click('#composer-attachment-session-documents')
    ui.check('pending inputs appear only in the operator pager', """document.querySelectorAll('#session-documents .input-document').length===2
      &&document.querySelector('#session-documents').textContent.includes('待处理输入')
      &&!document.querySelector('#transcript-list .input-document')""")
    paged = latest(ui, PAGE)['result']['items']
    base.require(len(paged) == 2 and all(row['input_id'] == accepted['id'] and row['consumed_by'] is None
                 for row in paged) and [row['document'] for row in paged] == documents,
                 'accepted original pager lost queued identity')
    ui.check('opening pager still does not render or download originals automatically', """!window.smokeObservations.rpc.some(
      row=>['session.asset','session.input.documents.preview','session.artifact.preview.cancel'].includes(row.method))""")
    queued_downloads, queued_pages = [], []
    queued_narrow = None
    for item in documents:
        fmt = item['format']
        card = card_selector('session-documents', item)
        check_card(ui, card, fmt)
        queued_downloads.append(download_original(ui, downloads, window, card, item, originals[fmt]))
        ui.click(card + ' > button:last-of-type')
        queued_pages.append(preview_page(ui, card, session, item))
        if fmt == 'pdf':
            # The queued card sits inside the composer. Page navigation
            # must not submit a separate draft in the enclosing form.
            draft = 'Keep this unrelated composer draft unsent.'
            replace_draft_text(ui, '#composer-input', draft)
            queued_narrow = snapshot_queued_pdf(ui, output, card, window)
            page_input = card + ' .artifact-preview-navigation input'
            for page, action in ((2, 'jump button'), (1, 'Enter key')):
                queued_pdf_position(ui, card, 3 - page, 'controls',
                                    'queued PDF narrow ' + action + ' controls are reachable')
                ui.js('document.querySelector(arguments[0]).value=arguments[1];', page_input, str(page))
                if action == 'jump button':
                    ui.click(card + ' .artifact-preview-navigation button[data-preview-jump]')
                else:
                    ui.type(page_input, '\ue007')  # WebDriver Enter
                queued_pages.append(preview_page(ui, card, session, item, page,
                                                 after_rpc_id=queued_pages[-1]['rpc_id']))
                ui.check('queued preview ' + action + ' does not send the enclosing composer draft', """(() => {
                  const rpc=window.smokeObservations.rpc;
                  return rpc.filter(row=>row.method==='session.submit').length===1
                    &&document.querySelector('#composer-input').value===%s;
                })()""" % json.dumps(draft))
            replace_draft_text(ui, '#composer-input', '')
            queued_pdf_position(ui, card, 1, 'controls', 'queued PDF narrow close controls are reachable')
        close_preview(ui, card)
        if fmt == 'pdf':
            ui.driver.set_window_rect(width=1440, height=1000)
    base.require(queued_narrow is not None, 'queued PDF narrow evidence was not captured')
    ui.click('#session-documents > .artifact-actions button:last-of-type')
    ui.check('session document pager is collapsed before opening transcript previews', """(() => {
      const pager=document.querySelector('#session-documents');
      return pager.children.length===1&&pager.firstElementChild.matches('button')
        &&pager.firstElementChild.textContent==='会话文档';
    })()""")
    before_resume = counters(fixture)
    base.require(before_resume == initial, 'queued downloads or renders contacted the loopback Provider')

    fixture_rpc(ui, 'session.resume', {'session_id': session})
    ui.check('explicit resume consumes the original queued input once', """document.querySelector('#transcript-list').textContent.includes(%s)
      &&document.querySelectorAll('#transcript-list .input-document').length===2
      &&document.querySelector('#run-active').textContent==='—'""" % json.dumps(FINAL))
    state = fixture_rpc(ui, 'session.state', {'session_id': session})
    consumed, = [item for item in state['inputs'] if item['id'] == accepted['id']]
    base.require(consumed['consumed_by'] and consumed['documents'] == documents,
                 'consumption changed input document identities')
    consumed_baseline = counters(fixture)
    base.require(consumed_baseline == {**initial, 'attempts': 1, 'requests': 1},
                 'resume did not cause exactly one explicit successful loopback request')
    ui.check('consumption causes no new preview RPC', """window.smokeObservations.rpc
      .filter(row=>row.method==='session.input.documents.preview').length===%d""" % len(queued_pages))

    pdf, office = documents
    pdf_card, office_card = (card_selector('transcript-list', item) for item in documents)
    pages, screenshots, consumed_downloads = [], {}, []
    for item, card in zip(documents, (pdf_card, office_card), strict=True):
        fmt = item['format']
        check_card(ui, card, fmt)
        ui.click(card + ' > button:last-of-type')
        page = preview_page(ui, card, session, item, after_rpc_id=queued_pages[-1]['rpc_id'])
        pages.append(page)
        screenshots[fmt] = snapshot_page_preview(ui, output, card, window, kind='Input-' + fmt.upper(),
                                                 has_next=page['pages'] > 1,
                                                 page_block='end' if fmt == 'pdf' else 'start')
        ui.driver.set_window_rect(width=1440, height=1000)
        if fmt == 'pdf':
            ui.click(card + ' .artifact-preview-navigation button:last-of-type')
            pages.append(preview_page(ui, card, session, item, 2, after_rpc_id=page['rpc_id']))
        close_preview(ui, card)
        consumed_downloads.append(download_original(ui, downloads, window, card, item, originals[fmt]))
    base.require(consumed_downloads == queued_downloads, 'download identity changed after consumption')

    closed = interrupt_preview(ui, pdf_card)
    cancelled = [check_interrupted(ui, pdf_card, pdf, closed, session)]
    switched = interrupt_preview(ui, office_card, pdf_card)
    cancelled.append(check_interrupted(ui, office_card, office, switched, session))
    replacement = preview_page(ui, pdf_card, session, pdf, after_rpc_id=cancelled[-1]['id'])
    base.require(cancelled[-1]['id'] < replacement['rpc_id'], 'replacement started before shared cancellation')
    close_preview(ui, pdf_card)
    observed = ui.js("""return window.smokeObservations.rpc.filter(row=>%s.includes(row.method));"""
                     % json.dumps([PREVIEW, CANCEL, *ARTIFACT_METHODS]))
    expected = [row['rpc_id'] for row in queued_pages + pages] + [closed['id'], switched['id'], replacement['rpc_id']]
    base.require([row['id'] for row in observed if row['method'] == PREVIEW] == expected
                 and [row['id'] for row in observed if row['method'] == CANCEL] == [row['id'] for row in cancelled]
                 and not any(row['method'] in ARTIFACT_METHODS for row in observed),
                 'preview was automatic, retried or routed through the artifact source API')
    final = counters(fixture)
    base.require(final == consumed_baseline, 'consumed downloads, rendering or cancellation contacted the Provider')
    report['boundaries'] = {'provider': 'loopback', 'real_provider_calls': 0,
                            'input_document_preview': 'explicit PNG for accepted input originals'}
    report['input_document_preview'] = {
        'queued': queued_pages, 'consumed': pages, 'original_downloads': queued_downloads,
        'cancellations': cancelled, 'replacement': replacement, 'screenshots': screenshots,
        'provider_counters': {'initial': initial, 'before_resume': before_resume,
                              'after_resume': consumed_baseline, 'final': final},
        'automatic_requests': 0, 'real_provider_calls': 0, 'queued_narrow': queued_narrow,
    }
