"""Owned Firefox/loopback fixture for durable DOCX/XLSX/PPTX/PDF uploads."""
import base64
import hashlib
import json
import os
import re
import uuid
from pathlib import Path

import browser_smoke as base
from browser_smoke_export_assets import archive_calls, verify_asset_pages
from browser_smoke_images import fixture_rpc, observe_uploads, png_bytes, replace_draft_text, upload_jpeg
from browser_smoke_session_controls import reload_selected_session

FORMATS = ('docx', 'xlsx', 'pptx', 'pdf')
DOC = 'session.document_upload.'
IMAGE = 'session.image_upload.'
PAGE = 'session.input.documents.page'
DOWNLOAD_RPCS = ('session.asset', 'session.input.documents.preview')
HOLD = 'Hold this fixture run at manual approval.'
MIXED = 'Inspect the original DOCX and XLSX and compare the two images.'
OTHER = 'Inspect the original PPTX and PDF.'
ATTACHMENT = re.compile(r'^- document_id=([0-9a-f-]{36}) format=(docx|xlsx|pptx|pdf)$', re.MULTILINE)
FINALS = ('MIXED DOCUMENT ORIGINALS READ', 'REMAINING DOCUMENT ORIGINALS READ')
APPROVE_NO = 'button[aria-label="拒绝当前待审批操作"]'


def asset(raw):
    return {'sha256': hashlib.sha256(raw).hexdigest(), 'bytes': len(raw)}


def model_call(label, name, arguments):
    return {'index': 0, 'id': label, 'type': 'function',
            'function': {'name': name, 'arguments': json.dumps(arguments)}}


def user_parts(body):
    last = [message for message in body.get('messages', []) if message.get('role') == 'user'][-1]['content']
    if isinstance(last, str):
        return last, []
    base.require(isinstance(last, list) and all(part['type'] in ('text', 'image_url') for part in last),
                 'document fixture saw an unexpected provider content block')
    return ('\n'.join(part['text'] for part in last if part['type'] == 'text'),
            [part['image_url']['url'] for part in last if part['type'] == 'image_url'])


def document_upload_reply(fixture, n, body):
    base.require(n in range(1, 7), 'unexpected document upload model request or retry')
    tools = {tool['function']['name']: tool['function'] for tool in body.get('tools', [])}
    text, images = user_parts(body)
    results = {item['tool_call_id']: json.loads(item['content']) for item in body['messages']
               if item.get('role') == 'tool'}
    if n == 1:
        base.require(HOLD in text and not images and 'document_id' not in tools['document_inspect']['parameters']['properties'],
                     'the first ordinary model request did not use the legacy tool contract')
        call = model_call('hold-document-fixture', 'command_execute', {
            'scripts': [{'executor': 'sh', 'args': ['-c', 'printf forbidden-fixture-effect > should-not-exist'],
                         'cwd': '.'}],
        })
        return n, {'role': 'assistant', 'tool_calls': [call]}, 'tool_calls'
    if n == 2:
        denied = results['hold-document-fixture']
        base.require(denied == {'status': 'interrupted', 'effect': 'none', 'artifacts': [],
                                'result': {'code': 'approval_denied', 'not_executed': True}}
                     and denied['result']['not_executed'] is True,
                     'document hold did not end through explicit denial')
        return n, {'role': 'assistant', 'content': 'DOCUMENT HOLD DENIED'}, 'stop'
    pair = FORMATS[:2] if n <= 4 else FORMATS[2:]
    label = MIXED if n <= 4 else OTHER
    actual = ATTACHMENT.findall(text)
    base.require(label in text and [fmt for _, fmt in actual] == list(pair)
                 and len({uuid.UUID(item) for item, _ in actual}) == 2,
                 'model attachment IDs or ordering differ')
    base.require('document_id' in tools['document_inspect']['parameters']['properties'],
                 'consumed attachment tool schema absent')
    expected_images = [f'data:{mime};base64,{base64.b64encode(raw).decode()}'
                       for mime, raw in (('image/png', png_bytes()), ('image/jpeg', upload_jpeg()))] if n <= 4 else []
    base.require(images == expected_images, 'mixed model request changed original images or inlined documents')
    base.require(all(ref['sha256'] not in text for ref in fixture.document_expected.values())
                 and all(('local-original.' + fmt) not in text for fmt in FORMATS),
                 'model attachment text exposed digest or local filename')
    if n in (3, 5):
        calls = [model_call('read-upload-' + fmt, 'document_inspect', {'document_id': item, 'format': fmt, 'limit': 1})
                 for item, fmt in actual]
        for index, call in enumerate(calls):
            call['index'] = index
        return n, {'role': 'assistant', 'tool_calls': calls}, 'tool_calls'
    read = []
    for item, fmt in actual:
        result = results['read-upload-' + fmt]
        source = result['result']['source']
        base.require(result['status'] == 'completed' and result['effect'] == 'none' and not result.get('artifacts')
                     and source['document_id'] == item and 'path' not in source
                     and {key: source[key] for key in ('sha256', 'bytes')} == fixture.document_expected[fmt],
                     'document.inspect did not read the consumed immutable source: ' + fmt)
        read.append({'document_id': item, 'format': fmt, **fixture.document_expected[fmt]})
    with fixture.lock:
        fixture.document_verified.extend(read)
    return n, {'role': 'assistant', 'content': FINALS[n == 6]}, 'stop'


def observe_document_uploads(ui, observe):
    observe(ui)
    observe_uploads(ui)
    ui.js("""
      const page=window.wrappedJSObject||window,encode=page.JSON.stringify,observed=window.smokeObservations;
      const createURL=page.URL.createObjectURL;
      observed.documentBlobs={};
      page.URL.createObjectURL=function(blob){
        const url=createURL.apply(this,arguments);
        observed.documentBlobs[url]={type:blob.type,bytes:blob.size};
        return url;
      };
      page.JSON.stringify=function(value){
        const encoded=encode.apply(this,arguments);
        if(value?.method==='session.document_upload.chunk'){
          const entry=observed.rpc.findLast(row=>row.id===value.id);
          if(entry?.params){
            entry.params.encoded_bytes=entry.params.data_base64.length;
            delete entry.params.data_base64;
          }
        }
        return encoded;
      };
      // Preserve only the length in the observed copy; the actual response stays untouched.
      const decode=page.Response.prototype.json;
      page.Response.prototype.json=function(){
        const pending=decode.apply(this,arguments);
        pending.then(response=>{
          const entry=observed.rpc.findLast(row=>row.id===response?.id);
          if(entry?.method!=='session.asset'||!entry.result||typeof response.result?.data_base64!=='string')return;
          try{entry.result.decoded_bytes=window.atob(response.result.data_base64).length;}
          catch(error){entry.result.decoded_bytes=null;}
        },()=>{});
        return pending;
      };
    """)


def latest(ui, method):
    return ui.js("return window.smokeObservations.rpc.findLast(row=>row.method===arguments[0])||null;", method)


def ensure_ready(ui, selector, labels):
    ui.check('local attachments ready: ' + ', '.join(labels), """(() => {
      const rows=[...document.querySelectorAll(%s)];
      return rows.length===%d&&%s.every((label,index)=>rows[index].textContent.includes(label)
        &&rows[index].textContent.includes('等待发送'));
    })()""" % (json.dumps(selector), len(labels), json.dumps(labels)))


def assert_accepted(ui, session, docs, images, message, final):
    ui.check(final, """document.querySelector('#transcript-list').textContent.includes(%s)
      &&document.querySelector('#run-active').textContent==='—'""" % json.dumps(final))
    accepted = latest(ui, 'session.submit')
    record = accepted['result']['input']
    base.require(record['session_id'] == session and record['operation_id'] == accepted['params']['operation_id']
                 and record['content'] == message and accepted['params'].get('images', []) == images
                 and [entry['source'] for entry in record.get('images', [])] == images,
                 'mixed accepted input is inconsistent')
    base.require([entry['upload_id'] for entry in record['documents']] == [source['upload_id'] for source in docs]
                 and accepted['params']['documents'] == docs and len(record['documents']) == 2,
                 'durable document order differs')
    return record


def snapshot_document_download(ui, output, card):
    screenshots = []
    for screen, width in [('desktop', 1440), ('narrow', 438)]:
        name = 'document-upload-' + screen
        ui.driver.set_window_rect(width=width, height=1000)
        ui.js('document.querySelector(arguments[0]).scrollIntoView({block:"center"});', card)
        ui.check(name + ' shows the complete document card and both controls inside the conversation viewport', """(() => {
          const card=document.querySelector(%s), scroll=card?.closest('#conversation-scroll');
          if(!scroll||!(%s))return false;
          const frame=scroll.getBoundingClientRect(),left=frame.left+scroll.clientLeft,top=frame.top+scroll.clientTop;
          const clip={left:Math.max(0,left),top:Math.max(0,top),
            right:Math.min(innerWidth,left+scroll.clientWidth),bottom:Math.min(innerHeight,top+scroll.clientHeight)};
          const link=card.querySelector('.artifact-actions a'),close=card.querySelector('.artifact-actions button');
          const visible=element=>{
            if(!element||element.disabled)return false;
            const box=element.getBoundingClientRect();
            return box.width>0&&box.height>0&&box.left>=clip.left&&box.right<=clip.right&&box.top>=clip.top&&box.bottom<=clip.bottom
              &&element.contains(document.elementFromPoint((box.left+box.right)/2,(box.top+box.bottom)/2));
          };
          return !!link?.download&&close?.textContent==='收起成果'&&[card,link,close].every(visible)
            &&document.documentElement.scrollWidth<=innerWidth+1&&scroll.scrollWidth<=scroll.clientWidth+1;
        })()""" % (json.dumps(card), 'innerWidth<=500' if screen == 'narrow' else 'innerWidth>=1200'))
        ui.snapshot(output, name, width, 1000, follow_bottom=False)
        screenshots.append(name + '.png')
    ui.driver.set_window_rect(width=1440, height=1000)
    return screenshots


def require_document_pages(calls, prepare_at, ready_at, *, session_id, reference, label):
    base.require(0 <= prepare_at < ready_at and all(type(c.get('rpc_index')) is int and c['rpc_index'] < ready_at
                                                    for c in calls),
                 label + ': asset request was not within the prepare-to-link window')
    base.require(all(c.get('method') == 'session.asset' and isinstance(c.get('params'), dict)
                     and 'export_id' not in c['params'] for c in calls),
                 label + ': preparing an original issued a preview or an export read')
    return verify_asset_pages(calls, prepare_at, {'session_id': session_id}, reference, label)


def download_names(directory):
    return {path.name for path in directory.iterdir()}


def require_download_baseline(directory, expected):
    base.require(download_names(directory) == expected, 'document download directory changed before the native save click')


def exercise_document_uploads(ui, endpoint, token, workspace, downloads, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    downloads = Path(downloads).resolve()
    base.require(downloads.parent == owned.parent and downloads.name == 'downloads',
                 'document downloads must be in the owned fixture directory')
    source = Path(os.environ['PA_DOCUMENT_TEST_FIXTURES']).resolve()
    tmp = (base.ROOT / 'tmp').resolve()
    base.require(owned.name == 'workspace' and owned.is_relative_to(tmp) and source.is_relative_to(tmp),
                 'document upload fixture must use owned workspace and repo/tmp sources')
    local = owned.parent / 'document-upload-originals'
    local.mkdir(mode=0o700)
    raw = {fmt: (source / ('sample.' + fmt)).read_bytes() for fmt in FORMATS}
    for fmt, data in raw.items():
        (local / ('local-original.' + fmt)).write_bytes(data)
    (owned / 'images').mkdir()
    (owned / 'images/path.png').write_bytes(png_bytes())
    # The image upload specialty covers multichunk PNG. Keep this mixed
    # provider request within its unchanged conservative context budget.
    (local / 'local-image.jpg').write_bytes(upload_jpeg())
    with fixture.lock:
        fixture.document_expected = {fmt: asset(data) for fmt, data in raw.items()}
        fixture.document_verified = []
    report['boundaries'] = {'provider': 'loopback', 'real_provider_calls': 0}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    main_window = ui.driver.current_window_handle
    observe_document_uploads(ui, observe)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('document upload and durable paging advertised', """(() => {
      const info=window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.http===200&&!c.error)?.result;
      return !document.querySelector('#app-view').hidden&&Array.isArray(info?.capabilities)
        &&['session.input.document_uploads','session.input.documents.page',
          'session.document_upload.begin','session.document_upload.chunk','session.document_upload.finish',
          'session.document_upload.status','session.document_upload.list','session.document_upload.cancel']
          .every(name=>info.capabilities.includes(name));
    })()""")
    ui.type('#session-title', 'Uploaded document originals')
    ui.click('#create-session-btn')
    ui.check('document session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('document composer ready', "!document.querySelector('#composer-input').disabled")
    session = ui.js("return document.querySelector('.session-item.is-selected').dataset.sessionId;")
    ui.type('#composer-input', HOLD)
    ui.click('#send-btn')
    ui.panel('#approvals-panel')
    ui.check('first document fixture run is waiting for approval', '!!document.querySelector(' + json.dumps(APPROVE_NO) + ')')
    ui.close_inspector()
    ui.click('#composer-attachment-toggle')
    ui.click('#composer-attachment-image')
    ui.type('#composer-images', 'images/path.png')
    ui.type('#composer-image-files', str(local / 'local-image.jpg'))
    ensure_ready(ui, '#composer-image-upload-list li', ['local-image.jpg'])
    ui.click('#composer-attachment-document')

    def add_pair(pair):
        for fmt in pair:
            ui.type('#composer-document-files', str(local / ('local-original.' + fmt)))
            ensure_ready(ui, '#composer-document-upload-list li', ['local-original.' + entry for entry in pair[:pair.index(fmt)+1]])
        finishes = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='session.document_upload.finish'&&x.result).slice(-2);")
        for fmt, call in zip(pair, finishes, strict=True):
            row = call['result']
            base.require(row['format'] == fmt and row['state'] == 'ready'
                         and {key: row[key] for key in ('sha256', 'bytes')} == fixture.document_expected[fmt],
                         'ready document metadata differs: ' + fmt)
        return [{'upload_id': call['params']['upload_id']} for call in finishes]

    first = add_pair(FORMATS[:2])
    image_finish = latest(ui, IMAGE + 'finish')
    ready_image = image_finish['result']
    base.require(ready_image['state'] == 'ready' and ready_image['media_type'] == 'image/jpeg'
                 and {key: ready_image[key] for key in ('sha256', 'bytes')} == asset(upload_jpeg()),
                 'ready upload does not match the original JPEG')
    image = image_finish['params']['upload_id']
    image_sources = [{'path': 'images/path.png'}, {'upload_id': image}]
    replace_draft_text(ui, '#composer-input', MIXED)
    ui.click('#send-btn')
    rejection = base.wait_for('mixed first-document request explicitly rejected', lambda: ui.js("""
      return window.smokeObservations.rpc.findLast(x=>x.method==='session.submit'&&x.params.text===arguments[0]&&x.error)||null;
    """, MIXED))
    base.require(rejection['error']['data']['code'] == 'document_upload_submit_rejected'
                 and rejection['params']['images'] == image_sources and rejection['params']['documents'] == first,
                 'first-document rejection lost ordered source bindings')
    ensure_ready(ui, '#composer-image-upload-list li', ['local-image.jpg'])
    ensure_ready(ui, '#composer-document-upload-list li', ['local-original.docx', 'local-original.xlsx'])
    for prefix, upload_id in [(IMAGE, image), *[(DOC, row['upload_id']) for row in first]]:
        status = fixture_rpc(ui, prefix + 'status', {'session_id': session, 'upload_id': upload_id})
        base.require(status['state'] == 'ready', 'precommit refusal consumed a ready source')
    with fixture.lock:
        base.require(fixture.count == 1, 'rejected document submit reached the loopback provider')
    ui.panel('#approvals-panel')
    ui.type('.approval-actions textarea', 'Reject the isolated fixture command')
    ui.click(APPROVE_NO)
    ui.check('manual approval record remains denied', """(() => {
      const decision=window.smokeObservations.rpc.findLast(row=>row.method==='approval.decide'&&row.result);
      return decision?.params.session_id===%s&&decision.params.approved===false
        &&decision.result.approval?.id===decision.params.approval_id
        &&decision.result.approval.status==='denied';
    })()""" % json.dumps(session))
    ui.close_inspector()
    ui.check('held run ends after real approval denial', """document.querySelector('#transcript-list').textContent.includes('DOCUMENT HOLD DENIED')
      &&document.querySelector('#run-active').textContent==='—'""")
    ui.check('rejected draft keeps exact text and path and permits explicit resubmit', """(() => {
      return document.querySelector('#composer-input').value===%s&&document.querySelector('#composer-images').value==='images/path.png'
        &&document.querySelector('#composer-upload-pending').hidden&&!document.querySelector('#send-btn').disabled;
    })()""" % json.dumps(MIXED))
    ui.click('#send-btn')
    first_record = assert_accepted(ui, session, first, image_sources, MIXED, FINALS[0])
    base.require([(image['media_type'], image['asset'], image['width'], image['height'])
                  for image in first_record['images']] == [
                     ('image/png', asset(png_bytes()), 160, 96),
                     ('image/jpeg', asset(upload_jpeg()), 16, 12),
                 ], 'accepted mixed image MIME, digest or ordering differs')
    mixed_attempts = ui.js("""return window.smokeObservations.rpc.filter(
      x=>x.method==='session.submit'&&x.params.text===arguments[0]);""", MIXED)
    base.require(len(mixed_attempts) == 2 and mixed_attempts[0]['id'] == rejection['id']
                 and not mixed_attempts[0].get('result')
                 and mixed_attempts[1]['result']['input']['operation_id'] == first_record['operation_id']
                 and first_record['operation_id'] != rejection['params']['operation_id'],
                 'mixed draft must have exactly one rejected and one accepted operation')

    second = add_pair(FORMATS[2:])
    replace_draft_text(ui, '#composer-input', OTHER)
    ui.click('#send-btn')
    second_record = assert_accepted(ui, session, second, [], OTHER, FINALS[1])
    attachments = [*first_record['documents'], *second_record['documents']]
    base.require([entry['format'] for entry in attachments] == list(FORMATS)
                 and all(entry['asset'] == fixture.document_expected[entry['format']] for entry in attachments),
                 'accepted document references do not match four exact originals')
    for fmt in FORMATS:
        (local / ('local-original.' + fmt)).unlink()
    old_document = ui.js('return performance.timeOrigin;')
    reload_selected_session(ui, ui.js('return location.href;'), session,
                            lambda browser: observe_document_uploads(browser, observe))
    reloaded = ui.js("return {time_origin:performance.timeOrigin,type:performance.getEntriesByType('navigation')[0]?.type};")
    ui.check('reload shows four document attachments without fetching bytes', """document.querySelectorAll('#transcript-list .input-document').length===4
      &&!document.querySelector('#transcript-list .input-document a')
      &&!window.smokeObservations.rpc.some(row=>row.method==='session.asset'||row.method==='session.input.documents.page')""")
    ui.click('#composer-attachment-toggle')
    ui.click('#composer-attachment-session-documents')
    ui.check('durable document pager does not duplicate visible transcript documents', """document.querySelector('#session-documents').textContent.includes('已在对话记录中显示')
      &&!document.querySelector('#session-documents .input-document')""")
    ui.click('#session-documents .artifact-actions button:last-of-type')
    ui.check('attachment forms are collapsed before document download snapshots',
             "document.querySelector('#composer-attachment-area').hidden")
    saved, screenshots, transfers = [], [], []
    saved_names, observe_from = set(), 0
    for entry in attachments:
        fmt, reference = entry['format'], entry['asset']
        card = '#transcript-list [data-document-id=' + json.dumps(entry['document_id']) + ']'
        ui.check(fmt + ' user attachment offers original download without automatic preview', """(() => {
          const card=document.querySelector(%s);
          return !!card&&card.querySelector(':scope > button').textContent==='下载到本机打开'
            &&!card.querySelector('a')
            &&!window.smokeObservations.rpc.some(call=>call.method==='session.input.documents.preview');
        })()""" % json.dumps(card))
        require_download_baseline(downloads, saved_names)
        prepare_at, _ = ui.click_with_rpc_cursor(card + ' > button')
        filename = 'document-' + reference['sha256'][:12] + '.' + fmt
        link = card + ' .artifact-actions a'
        ui.check(fmt + ' document original is verified for download', """(() => {
          const link=document.querySelector(%s);
          return link?.download===%s&&link.href.startsWith('blob:');
        })()""" % (json.dumps(link), json.dumps(filename)))
        ready_at = ui.js('return window.smokeObservations.rpc.length;')
        ui.report['stage'] = fmt + ' bind asset pages to native prepare'
        pages = archive_calls(ui, *DOWNLOAD_RPCS, cursor=observe_from)
        lengths = require_document_pages(pages, prepare_at, ready_at, session_id=session,
                                         reference=reference, label=fmt)
        if fmt == 'docx':
            screenshots = snapshot_document_download(ui, output, card)
        blob = ui.js('return window.smokeObservations.documentBlobs[document.querySelector(arguments[0]).href];', link)
        base.require(blob == {'type': entry['media_type'], 'bytes': reference['bytes']},
                     f'local document MIME/size differ for {fmt}: {blob!r}')
        media_type = blob['type']
        ui.driver.switch_to_window(main_window)
        path = downloads / filename
        next_names = saved_names | {filename}
        base.wait_for(fmt + ' download preserves exact original bytes', lambda: path.is_file() and not path.is_symlink()
                      and path.read_bytes() == raw[fmt] and download_names(downloads) == next_names)
        ui.click(card + ' .artifact-actions button')
        ui.check(fmt + ' clear the downloaded document link', '!document.querySelector(' + json.dumps(link) + ')')
        base.require(not archive_calls(ui, *DOWNLOAD_RPCS, cursor=ready_at),
                     'saving or closing the document issued another asset request or preview')
        saved_names, observe_from = next_names, ready_at
        saved.append({'document_id': entry['document_id'], 'format': fmt, 'filename': filename, 'media_type': media_type, **reference})
        transfers.append({'document_id': entry['document_id'], 'format': fmt, 'page_bytes': lengths,
                          'asset_request_ids': [p['id'] for p in pages], 'prepare_cursor': prepare_at,
                          'ready_cursor': ready_at})
    with fixture.lock:
        read = list(fixture.document_verified)
        base.require(fixture.count == fixture.attempts == 6
                     and fixture.errors == fixture.rejected == fixture.probes == fixture.probe_rejected == 0,
                     'document loopback fixture failed')
    base.require(read == [{key: item[key] for key in ('document_id', 'format', 'sha256', 'bytes')} for item in saved],
                 'tool-read evidence does not match the downloaded four originals')
    base.require(not (owned / 'should-not-exist').exists(), 'denied tool executed')
    report['document_upload'] = {'downloads': saved, 'model_inspections': read, 'download_receipts': transfers,
                                 'mixed_operation_id': first_record['operation_id'],
                                 'rejected_operation_id': rejection['params']['operation_id'], 'both_ready_after_rejection': True,
                                 'reload_deduplicated': True, 'document_reload': {'before': old_document, **reloaded},
                                 'screenshots': screenshots, 'loopback_requests': 6, 'real_provider_calls': 0}
