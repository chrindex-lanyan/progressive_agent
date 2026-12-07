"""Workspace image input, preview and model-initiated image reads; loopback only."""
import base64
import hashlib
import json
import os
import random
import struct
import uuid
import zlib
from contextlib import contextmanager
from pathlib import Path

import browser_smoke as base
from browser_smoke_viewport import narrow_viewport


def png_bytes():
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    pixels = b''.join(b'\0' + b''.join(bytes((38, 125, 177) if (x // 20 + y // 16) % 2 else (240, 191, 72)) for x in range(160)) for y in range(96))
    return b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 160, 96, 8, 2, 0, 0, 0)) + chunk(b'IDAT', zlib.compress(pixels)) + chunk(b'IEND', b'')



def upload_fixture_enabled():
    return os.environ.get('PA_SMOKE_IMAGE_UPLOADS') == '1'


def upload_png(seed=1729):
    # More than one 48 KiB transport chunk, with deterministic incompressible pixels.
    width, height = 192, 128
    rng = random.Random(seed)
    raw = b''.join(b'\0' + rng.randbytes(width * 3) for _ in range(height))
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    return (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(raw)) + chunk(b'IEND', b''))


def upload_jpeg():
    # Generated 16 × 12 RGB gradient fixture. No runtime image dependencies.
    return base64.b64decode(
        '/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsLD'
        'hIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/2wBDAQMEBAUEBQkFBQkUDQsNFBQUFBQUFBQUFBQU'
        'FBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBT/wAARCAAMABADASIAAhEBAxEB/8QA'
        'FQABAQAAAAAAAAAAAAAAAAAABwj/xAAdEAABAwUBAAAAAAAAAAAAAAAGAAIjBAcRIaEy/8QAFAEBAAAAA'
        'AAAAAAAAAAAAAAABf/EABsRAAIBBQAAAAAAAAAAAAAAAAAGMQMEBSEi/9oADAMBAAIRAxEAPwCRhy0mm'
        'w8SmN2k8w8TCODdBhkSUxwboMNiQ2UaK+5DURzueJP/2Q==', validate=True)


def asset_ref(data):
    return {'sha256': hashlib.sha256(data).hexdigest(), 'bytes': len(data)}


def observe_uploads(ui):
    # Keep only transport metadata in browser-evidence.json. Hold an actual
    # reply, when explicitly armed, so cancel races are deterministic.
    ui.js("""
      const page=window.wrappedJSObject||window,observed=window.smokeObservations;
      const encode=page.JSON.stringify,decode=page.Response.prototype.json;
      page.JSON.stringify=function(value){
        const encoded=encode.apply(this,arguments);
        if(value?.method==='session.image_upload.chunk'){
          const entry=observed.rpc.findLast(row=>row.id===value.id);
          if(entry?.params){
            entry.params.encoded_bytes=entry.params.data_base64.length;
            delete entry.params.data_base64;
          }
        }
        return encoded;
      };
      page.Response.prototype.json=function(){
        return decode.apply(this,arguments).then(response=>{
          const entry=observed.rpc.findLast(row=>row.id===response?.id);
          if(entry?.method.startsWith('session.image_upload.')&&entry.result){
            // Preserve an unexpected payload field for shape validation, but
            // never write its value from the observer copy to smoke evidence.
            const mask=row=>{if(row&&Object.hasOwn(row,'data_base64'))row.data_base64='[temporary image bytes omitted]';};
            mask(entry.result);
            if(Array.isArray(entry.result.uploads))entry.result.uploads.forEach(mask);
          }
          if(window.smokeHoldUploadChunk&&entry?.method==='session.image_upload.chunk'&&response.result){
            window.smokeHoldUploadChunk=false;
            observed.heldUpload=entry.params.upload_id;
            return new Promise(resolve=>{window.smokeReleaseUploadChunk=()=>resolve(response);});
          }
          return response;
        });
      };
    """)


def fixture_exchange(ui, method, params):
    rpc_id = 'upload-fixture-' + str(uuid.uuid4())
    exchange = ui.driver.execute_async_script("""
      const done=arguments[arguments.length-1];
      fetch('/rpc',{method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json'},
        body:JSON.stringify(arguments[0])})
        .then(async r=>({http:r.status,reply:await r.json()})).then(done).catch(()=>done(null));
    """, script_args=[{'jsonrpc': '2.0', 'id': rpc_id, 'method': method, 'params': params}],
        sandbox=None, script_timeout=10000)
    return rpc_id, (exchange or {}).get('http'), (exchange or {}).get('reply')


def fixture_receipt(ui, method, params):
    rpc_id, http, reply = fixture_exchange(ui, method, params)
    base.require(isinstance(reply, dict) and reply.get('jsonrpc') == '2.0' and reply.get('id') == rpc_id
                 and successful_image_rpc({**reply, 'http': http})
                 and isinstance(reply.get('result'), dict), 'temporary upload fixture RPC failed: ' + method)
    return rpc_id, reply['result']


def fixture_rpc(ui, method, params):
    _, _, reply = fixture_exchange(ui, method, params)
    base.require(reply and isinstance(reply.get('result'), dict), 'temporary upload fixture RPC failed: ' + method)
    return reply['result']


def upload_calls(ui, method, upload_id=None):
    return ui.js("""
      return window.smokeObservations.rpc.filter(row=>row.method==='session.image_upload.'+arguments[0]
        &&(arguments[1]===null||row.params.upload_id===arguments[1]));
    """, method, upload_id)


def wait_upload(ui, method, upload_id):
    return base.wait_for('upload ' + method + ' response',
                         lambda: next((call for call in upload_calls(ui, method, upload_id) if call.get('result')), None))


def image_recovery_requests(ui, start):
    return ui.js("""
      const start=arguments[0], rpc=window.smokeObservations.rpc;
      return [rpc.length,rpc.slice(start).flatMap((call,i)=>
        call.method.startsWith('session.image_upload.')
          || ['session.submit','session.command','session.asset'].includes(call.method)
          ? [{...call,rpc_index:start+i}] : [])];
    """, start)


def image_receiving_status(status, receiving):
    expires = status.get('expires_in_ms') if isinstance(status, dict) else None
    return (type(expires) is int and expires > 0
            and type(status.get('received')) is int and type(status.get('bytes')) is int
            and {key: value for key, value in status.items() if key != 'expires_in_ms'} == receiving)


def image_recovery_listing(result, receiving=None):
    if not isinstance(result, dict) or result.keys() != {'uploads'} or not isinstance(result['uploads'], list):
        return False
    uploads = result['uploads']
    return uploads == [] if receiving is None else len(uploads) == 1 and image_receiving_status(uploads[0], receiving)


def successful_image_rpc(call):
    return call.get('http') == 200 and call.get('error') is None and call.get('transportError') is None


def require_receiving_setup(calls, binding, reference, first_bytes):
    base.require(len(calls) == 2, 'temporary setup must only begin and receive the first scoped image chunk')
    expected = [('begin', {**binding, **reference}, 0),
                ('chunk', {**binding, 'offset': 0, 'encoded_bytes': 4 * ((first_bytes + 2) // 3)}, first_bytes)]
    for call, (method, params, received) in zip(calls, expected):
        base.require(successful_image_rpc(call) and call.get('method') == 'session.image_upload.' + method
                     and call.get('params') == params
                     and image_receiving_status(call.get('result'), {**binding, **reference, 'state': 'receiving',
                                                                    'received': received}),
                     'temporary setup must only begin and receive the first scoped image chunk')
    return [call['id'] for call in calls]


def exercise_image_recovery_action(ui, selector, label, *, start, method, params, displayed, receiving=None):
    """Bind one scoped recovery action and its rendered state to the native button."""
    clicked_at, _ = ui.click_with_rpc_cursor(selector)
    ui.report['stage'] = label

    def receipt():
        end, calls = image_recovery_requests(ui, start)
        base.require(start <= clicked_at <= end, 'image recovery observation window changed')
        base.require(all(call['rpc_index'] >= clicked_at for call in calls),
                     'image recovery request preceded its trusted click')
        base.require(len(calls) <= 1, 'image recovery action issued extra upload, submit or asset requests')
        if calls:
            call = calls[0]
            base.require(call.get('method') == 'session.image_upload.' + method and call.get('params') == params,
                         'image recovery call has the wrong method or scope')
            if 'http' in call or call.get('transportError') is not None:
                return call, end
        return None

    call, _ = base.wait_for(label + ' receipt', receipt)
    result = call.get('result')
    base.require(successful_image_rpc(call)
                 and (image_recovery_listing(result, receiving) if method == 'list'
                      else result == {'cancelled': True, 'state': 'cancelled'} and result['cancelled'] is True),
                 'image recovery did not acknowledge the expected temporary upload state')
    base.wait_for(label, lambda: ui.js('return (' + displayed + ');'))
    final = receipt()
    base.require(final is not None and final[0] == call, 'image recovery receipt changed before it was painted')
    ui.report['checks'].append(label)
    evidence = {'method': method, 'params': params, 'rpc_id': call['id'], 'window': [start, clicked_at, final[1]]}
    if method == 'list':
        evidence['uploads'] = [] if receiving is None else [receiving]
    else:
        evidence['state'] = 'cancelled'
    return evidence


def stored_image(owned, asset):
    return list((owned / '.state' / 'assets').glob('*/' + asset['sha256']))


def check_unsubmitted(ui, fixture, owned, session_id, references):
    # Both business state and the owned test store must remain untouched.
    state = fixture_rpc(ui, 'session.state', {'session_id': session_id})
    base.require(state.get('session', {}).get('id') == session_id and state.get('inputs') == []
                 and state.get('runs') == [] and 'active_run_id' in state and state['active_run_id'] is None,
                 'an upload-only action changed the session input or run state')
    ui.check('temporary upload does not add a user transcript image',
             "!document.querySelector('#transcript-list .input-image')")
    for reference in references:
        base.require(not stored_image(owned, reference), 'temporary or rejected bytes entered durable assets')
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.probes, fixture.probe_rejected) == (0, 0, 0, 0),
                     'upload preparation attempted a model request or probe')


def replace_draft_text(ui, selector, text):
    ui.driver.find_element('css selector', selector).clear()
    ui.type(selector, text)


@contextmanager
def image_preview_frames(ui, output, preview, *, uploaded):
    """Capture both measured frames; keep the narrow viewport until the caller exits."""
    def capture(screen, width):
        name = ('image-upload-' if uploaded else 'image-input-') + screen
        label = (name + ' shows the complete original and both controls inside the conversation viewport'
                 if uploaded else 'image ' + screen + ' fits without overflow')
        measured = ui.check(label, """((selector,width) => {
          const panel=document.querySelector(selector), scroll=panel?.closest('#conversation-scroll');
          if(!scroll||innerWidth!==width||!matchMedia('(width: '+width+'px)').matches)return false;
          panel.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
          const frame=scroll.getBoundingClientRect();
          const left=frame.left+scroll.clientLeft, top=frame.top+scroll.clientTop;
          const clip={left:Math.max(0,left),top:Math.max(0,top),
            right:Math.min(innerWidth,left+scroll.clientWidth),bottom:Math.min(innerHeight,top+scroll.clientHeight)};
          const image=panel.querySelector('img'), download=panel.querySelector('a'), close=panel.querySelector('button');
          const visible=element=>{
            if(!element||element.disabled)return false;
            const box=element.getBoundingClientRect();
            return box.width>0&&box.height>0&&box.left>=clip.left&&box.right<=clip.right
              &&box.top>=clip.top&&box.bottom<=clip.bottom
              &&element.contains(document.elementFromPoint((box.left+box.right)/2,(box.top+box.bottom)/2));
          };
          return image?.complete&&image.naturalWidth>0&&download?.download&&[image,download,close].every(visible)
            &&document.documentElement.scrollWidth<=innerWidth+1&&scroll.scrollWidth<=scroll.clientWidth+1
            &&[innerWidth,innerHeight];
        })(%s,%d)""" % (json.dumps(preview), width))
        ui.snapshot(output, name, width, 1000, preserve_scroll=True, expected_size=measured)
        return name + '.png'

    ui.driver.set_window_rect(width=1440, height=1000)
    desktop = capture('desktop', 1440)
    with narrow_viewport(ui, 438):
        # Keep the original portrait window height without undoing width calibration.
        ui.driver.set_window_rect(height=1000)
        yield [desktop, capture('narrow', 438)]


def exercise_uploads(ui, owned, downloads, output, report, observe, fixture, original):
    prefix = 'session.image_upload.'
    upload_form = '#composer-image-files'
    rows = '#composer-image-upload-list'
    recovery = '#composer-upload-recovery-list'
    open_list = '#composer-upload-list-btn'
    expected_caps = ['session.input.image_uploads', *(prefix + name for name in
                     ('begin', 'chunk', 'finish', 'status', 'cancel', 'list'))]
    ui.check('image upload capabilities and enabled picker are present', """(() => {
      const caps=window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities;
      const file=document.querySelector('#composer-image-files:is(input[type=file]):enabled');
      return Array.isArray(caps)&&%s.every(cap=>caps.includes(cap))
        &&!!file&&file.getClientRects().length>0&&getComputedStyle(file).visibility==='visible';
    })()""" % json.dumps(expected_caps))
    main_window = ui.driver.current_window_handle
    session_id = ui.js("return document.querySelector('.session-item.is-selected')?.dataset.sessionId;")
    base.require(session_id, 'selected session id unavailable')
    files = owned.parent / 'local-image-fixtures'
    files.mkdir(mode=0o700)
    png, jpg, interrupted = upload_png(), upload_jpeg(), upload_png(1730)
    invalid, oversized, corrupt = b'not an image', b'\x00' * (1024 * 1024 + 1), png[:33]
    for name, data in [('local.png', png), ('local.jpg', jpg), ('cancelled.png', interrupted),
                       ('unsupported.txt', invalid), ('oversized.png', oversized), ('corrupt.png', corrupt)]:
        (files / name).write_bytes(data)
    refs = {name: asset_ref(data) for name, data in
            [('path', original), ('png', png), ('jpeg', jpg), ('cancelled', interrupted),
             ('invalid', invalid), ('oversized', oversized), ('corrupt', corrupt)]}

    for name in ('unsupported.txt', 'oversized.png'):
        ui.type(upload_form, str(files / name))
        ui.check(name + ' is rejected before RPC', """document.querySelector('#image-upload-status').classList.contains('is-error')
          &&document.querySelector('#image-upload-status').textContent.includes('最多')
          &&!window.smokeObservations.rpc.some(x=>x.method==='session.image_upload.begin')""")
    check_unsubmitted(ui, fixture, owned, session_id, refs.values())

    ui.type(upload_form, str(files / 'corrupt.png'))
    ui.check('corrupt PNG reaches Core validation and is rejected', """(() => {
      const finish=window.smokeObservations.rpc.find(x=>x.method==='session.image_upload.finish');
      return finish?.error?.data?.code==='image_upload_invalid'
        &&document.querySelector('#composer-image-upload-list li')?.textContent.includes('服务端拒绝');
    })()""")
    ui.click(rows + ' li button:last-of-type')
    ui.check('rejected PNG is removed from the draft', "!document.querySelector('#composer-image-upload-list li')")
    check_unsubmitted(ui, fixture, owned, session_id, refs.values())

    recovery_checks = report['image_recovery'] = {'before_reload': [], 'after_reload': []}
    empty_recovery = """(() => {
      const view=document.querySelector('#composer-upload-recovery');
      return !view.hidden && view.querySelector('#composer-upload-recovery-status').textContent==='没有未提交图片。'
        && !view.querySelector('#composer-upload-recovery-list li') && !document.querySelector('#composer-image-upload-list li');
    })()"""
    first_chunk = interrupted[:49152]
    selection_start = ui.js('return window.smokeObservations.rpc.length;')
    ui.js('window.smokeHoldUploadChunk=true;return true;')
    ui.type(upload_form, str(files / 'cancelled.png'))
    cancelled_id = base.wait_for('first real upload chunk reply held',
                                 lambda: ui.js('return window.smokeObservations.heldUpload;'))
    cancelled_binding = {'session_id': session_id, 'upload_id': cancelled_id}
    start, calls = image_recovery_requests(ui, selection_start)
    recovery_checks['receiving_selection'] = {
        'window': [selection_start, start],
        'rpc_ids': require_receiving_setup(calls, cancelled_binding, refs['cancelled'], len(first_chunk)),
    }
    cancelled = exercise_image_recovery_action(
        ui, rows + ' li button:last-of-type', 'only the receiving image is cancelled while its chunk reply is held',
        start=start, method='cancel', params=cancelled_binding,
        displayed="!document.querySelector('#composer-image-upload-list li')")
    recovery_checks['before_reload'].append(cancelled)
    ui.js('window.smokeReleaseUploadChunk();return true;')
    empty = exercise_image_recovery_action(
        ui, open_list, 'cancelled image is absent from an explicitly refreshed list',
        start=cancelled['window'][-1], method='list', params={}, displayed=empty_recovery)
    recovery_checks['before_reload'].append(empty)
    check_unsubmitted(ui, fixture, owned, session_id, refs.values())
    end, calls = image_recovery_requests(ui, start)
    base.require([c['id'] for c in calls] == [cancelled['rpc_id'], empty['rpc_id']],
                 'unexpected image request through the cancelled upload readback')
    recovery_checks['before_reload_end'] = end

    # Create a real receiving record on the same logical client outside this
    # page's draft manager. It models a previous page/tab whose cleanup never ran.
    orphan_id = str(uuid.uuid4())
    binding = {'session_id': session_id, 'upload_id': orphan_id}
    receiving = {**binding, **refs['cancelled'], 'state': 'receiving', 'received': len(first_chunk)}
    begin_id, begun = fixture_receipt(ui, prefix + 'begin', {**binding, **refs['cancelled']})
    base.require(image_receiving_status(begun, {**receiving, 'received': 0}), 'recovery fixture did not begin receiving')
    chunk_id, partial = fixture_receipt(ui, prefix + 'chunk', {**binding, 'offset': 0,
                                       'data_base64': base64.b64encode(first_chunk).decode()})
    base.require(image_receiving_status(partial, receiving), 'recovery fixture did not receive only its first chunk')
    # The driver sandbox's direct fetch is not an application RPC. Verify its
    # replies above, and separately forbid page upload/submit/asset calls during setup.
    handoff_end, calls = image_recovery_requests(ui, end)
    base.require(not calls, 'unexpected page image request during recovery fixture setup')
    recovery_checks['reload_fixture'] = {'window': [end, handoff_end], 'rpc_ids': [begin_id, chunk_id]}
    ui.driver.refresh()
    observe(ui)
    observe_uploads(ui)
    ui.check('reload reuses selected session with no automatic upload listing', """(() => {
      const selected=document.querySelector('.session-item.is-selected');
      return selected?.dataset.sessionId===%s&&!document.querySelector('#composer-input').disabled
        &&!window.smokeObservations.rpc.some(x=>x.method==='session.image_upload.list')
        &&!document.querySelector('#composer-image-upload-list li');
    })()""" % json.dumps(session_id))
    ui.click('#composer-attachment-toggle')
    ui.click('#composer-attachment-image')
    listed = exercise_image_recovery_action(
        ui, open_list, 'receiving image survives reload and can only be discarded explicitly',
        start=0, method='list', params={},
        receiving=receiving,
        displayed="""(() => {
          const row=document.querySelector('#composer-upload-recovery:not([hidden]) #composer-upload-recovery-list li:only-child');
          const buttons=row?.querySelectorAll('button'), button=buttons?.[0];
          return row?.checkVisibility() && row.textContent.includes('当前会话') && row.textContent.includes('已接收 49152')
            && buttons.length===1 && button.checkVisibility() && !button.disabled && button.textContent==='丢弃临时图片';
        })()""")
    recovery_checks['after_reload'].append(listed)
    orphan_cancel = exercise_image_recovery_action(
        ui, recovery + ' li button', 'native discard clears the same recovered temporary image',
        start=listed['window'][-1], method='cancel', params=binding,
        displayed="""document.querySelector('#composer-upload-recovery-status').textContent==='已移除临时图片。'
          && !document.querySelector('#composer-upload-recovery-list li')""")
    recovery_checks['after_reload'].append(orphan_cancel)
    cleared = exercise_image_recovery_action(
        ui, open_list, 'refresh confirms orphan upload removal',
        start=orphan_cancel['window'][-1], method='list', params={}, displayed=empty_recovery)
    recovery_checks['after_reload'].append(cleared)
    ui.click('#composer-upload-recovery-close')
    check_unsubmitted(ui, fixture, owned, session_id, refs.values())
    end, calls = image_recovery_requests(ui, 0)
    base.require([c['id'] for c in calls] == [listed['rpc_id'], orphan_cancel['rpc_id'], cleared['rpc_id']],
                 'unexpected image request through the recovered upload readback')
    recovery_checks['after_reload_end'] = end

    workspace_image = 'images/original.png'
    message = 'Describe the ordered original images.'
    replace_draft_text(ui, '#composer-images', workspace_image)
    replace_draft_text(ui, '#composer-input', message)
    for index, (name, label) in enumerate([('local.png', 'png'), ('local.jpg', 'jpeg')]):
        ui.type(upload_form, str(files / name))
        ui.check(label + ' upload ready without submitting', """(() => {
          const rows=[...document.querySelectorAll('#composer-image-upload-list li')];
          return rows.length===%d&&rows.at(-1).textContent.includes(%s)
            &&rows.at(-1).textContent.includes('等待发送')
            &&!window.smokeObservations.rpc.some(x=>x.method==='session.submit');
        })()""" % (index + 1, json.dumps(name)))
    begins = upload_calls(ui, 'begin')
    base.require(len(begins) == 2, 'local file choice issued unexpected begin requests')
    uploaded = []
    for label, begin, data in zip(('png', 'jpeg'), begins, (png, jpg)):
        request = begin['params']
        upload_id = request['upload_id']
        base.require(request == {'session_id': session_id, 'upload_id': upload_id, **refs[label]},
                     'begin changed original upload identity')
        chunks = upload_calls(ui, 'chunk', upload_id)
        base.require([chunk['params']['offset'] for chunk in chunks] == list(range(0, len(data), 49152)),
                     'upload chunks were not sent in order')
        base.require(all(chunk['params']['encoded_bytes'] == 4 * ((len(data[offset:offset + 49152]) + 2) // 3)
                         for chunk, offset in zip(chunks, range(0, len(data), 49152))), 'upload chunk size differs')
        finish = wait_upload(ui, 'finish', upload_id)
        base.require(finish['result']['state'] == 'ready' and finish['result']['sha256'] == refs[label]['sha256'],
                     'upload finish did not bind the original bytes')
        uploaded.append({'upload_id': upload_id, **refs[label],
                         'chunk_offsets': [chunk['params']['offset'] for chunk in chunks],
                         'begin_rpc_id': begin['id'], 'finish_rpc_id': finish['id']})
    check_unsubmitted(ui, fixture, owned, session_id, refs.values())

    sources = [{'path': workspace_image}, *({'upload_id': row['upload_id']} for row in uploaded)]
    expected_images = [{'source': source, 'asset': refs[label], 'media_type': mime,
                        'width': width, 'height': height}
                       for source, label, mime, width, height in zip(
                           sources, ('path', 'png', 'jpeg'), ('image/png', 'image/png', 'image/jpeg'),
                           (160, 192, 16), (96, 128, 12))]
    ui.check('mixed upload draft has exact replacement text and workspace path', """
      document.querySelector('#composer-input').value===%s
      &&document.querySelector('#composer-images').value===%s
    """ % (json.dumps(message), json.dumps(workspace_image)))
    ui.click('#send-btn')
    ui.check('mixed upload submission completes exactly one loopback model request', """document.querySelector('#transcript-list').textContent.includes('IMAGE UPLOAD ORIGINALS RECEIVED')
      &&document.querySelector('#run-active').textContent==='—'""")
    submitted = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='session.submit');")
    base.require(len(submitted) == 1 and submitted[0]['params']['text'] == message
                 and submitted[0]['params']['images'] == sources
                 and submitted[0]['result']['input']['images'] == expected_images,
                 'mixed ordered upload submission or durable image metadata differs')
    operation = submitted[0]['params']['operation_id']
    read = {'session_id': session_id, 'after_seq': '0', 'limit': 128}
    events = fixture_rpc(ui, 'session.events', read)['events']
    event = next((row for row in events if row['type'] == 'user.message'
                  and row['payload'].get('operation_id') == operation), None)
    base.require(event and event['payload']['images'] == expected_images, 'journal image source or digest differs')
    for label, data in [('path', original), ('png', png), ('jpeg', jpg)]:
        persisted = stored_image(owned, refs[label])
        base.require(len(persisted) == 1 and persisted[0].read_bytes() == data,
                     'accepted image differs from original persisted bytes: ' + label)
    for label in ('cancelled', 'invalid', 'oversized', 'corrupt'):
        base.require(not stored_image(owned, refs[label]), 'rejected or cancelled image became durable')

    for local in [files / 'local.png', files / 'local.jpg']:
        local.unlink()
    (owned / 'images' / 'original.png').write_bytes(b'changed after acceptance')
    ui.driver.refresh()
    observe(ui)
    observe_uploads(ui)
    ui.check('reload shows three immutable original images without fetching them', """document.querySelectorAll('#transcript-list .input-image').length===3
      &&!document.querySelector('#transcript-list .input-image img')
      &&!window.smokeObservations.rpc.some(x=>x.method==='session.asset'||x.method==='session.image_upload.list')""")
    transcript = fixture_rpc(ui, 'session.transcript', read)
    message = next((row for row in transcript['messages'] if row['event_id'] == event['event_id']), None)
    base.require(transcript['session_id'] == session_id and message and message['images'] == expected_images
                 and 'data_base64' not in json.dumps(message),
                 'reload changed source bindings or exposed inline image bytes')
    ui.check('composer attachment form is collapsed before original preview',
             "document.querySelector('#composer-attachment-area').hidden")
    card = '[data-event-id=' + json.dumps(event['event_id']) + '] .input-image'
    previewed, screenshots = [], []
    for index, label in [(1, 'png'), (2, 'jpeg')]:
        ui.js("""
          const card=document.querySelectorAll(arguments[0])[arguments[1]];
          card.dataset.smokeUploadOriginal=arguments[2];
          return true;
        """, card, index, label)
        selected = card + '[data-smoke-upload-original=' + json.dumps(label) + ']'
        ui.click(selected + ' > button')
        image = expected_images[index]
        ui.check(label + ' uploaded original remains viewable after reload and local deletion', """(() => {
          const image=document.querySelector(%s);
          return image?.complete&&image.naturalWidth===%d&&image.naturalHeight===%d&&image.src.startsWith('blob:');
        })()""" % (json.dumps(selected + ' img'), image['width'], image['height']))
        base.require(ui.js("""return window.smokeObservations.rpc.some(x=>x.method==='session.asset'
          &&x.params.reference?.sha256===arguments[0].sha256&&x.params.reference?.bytes===arguments[0].bytes);""",
                           refs[label]), 'preview did not read the saved upload digest')
        if label == 'png':
            with image_preview_frames(ui, output, selected + ' .image-preview', uploaded=True) as frames:
                screenshots.extend(frames)
        link = selected + ' .image-preview a'
        extension = '.png' if label == 'png' else '.jpg'
        filename = 'image-' + refs[label]['sha256'][:12] + extension
        base.require(ui.js('return document.querySelector(arguments[0]).download;', link) == filename,
                     'uploaded original download filename differs')
        ui.click(link)
        ui.driver.switch_to_window(main_window)
        download = Path(downloads) / filename
        original_bytes = png if label == 'png' else jpg
        base.wait_for(label + ' downloaded exact uploaded original',
                      lambda: download.is_file() and download.read_bytes() == original_bytes)
        ui.click(selected + ' .image-preview button')
        previewed.append(label)
    with fixture.lock:
        base.require(fixture.count == 1 and fixture.image_verified and not fixture.rejected and not fixture.errors,
                     'mixed image loopback fixture failed')
    base.require(ui.js('return window.smokeObservations.errors;') == 0, 'image upload browser error')
    report['image_upload'] = {'images': expected_images, 'uploads': uploaded, 'operation_id': operation,
                              'event_id': event['event_id'], 'submit_rpc_id': submitted[0]['id'],
                              'cancelled_upload_id': cancelled_id, 'cancel_rpc_id': cancelled['rpc_id'],
                              'orphan_upload_id': orphan_id, 'orphan_cancel_rpc_id': orphan_cancel['rpc_id'],
                              'reload_previewed': previewed, 'screenshots': screenshots,
                              'no_assets_before_submit': True,
                              'rejected_and_cancelled_not_durable': True, 'provider': 'loopback',
                              'real_provider_calls': 0, 'loopback_requests': 1}


def image_reply(fixture, n, body):
    base.require(n == 1, 'unexpected image model request or retry')
    images = [part for message in body.get('messages', []) if message.get('role') == 'user' and isinstance(message.get('content'), list)
              for part in message['content'] if part.get('type') == 'image_url']
    originals = [('image/png', png_bytes())]
    if upload_fixture_enabled():
        originals += [('image/png', upload_png()), ('image/jpeg', upload_jpeg())]
    expected = [{'type': 'image_url', 'image_url': {'url': 'data:' + mime + ';base64,' + base64.b64encode(data).decode()}}
                for mime, data in originals]
    base.require(images == expected, 'image model did not receive exact ordered original bytes')
    with fixture.lock:
        fixture.image_verified = True
    reply = 'IMAGE UPLOAD ORIGINALS RECEIVED' if upload_fixture_enabled() else 'IMAGE ORIGINAL RECEIVED'
    return n, {'role': 'assistant', 'content': reply}, 'stop'


def exercise_shared_original(ui, original, source, event_id, downloads, report):
    """The recipient uses the public workbench and receives the original accepted bytes."""
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.type('#session-title', 'Shared original recipient')
    ui.click('#create-session-btn')
    recipient = ui.check('second session exists for one original',
        "[...document.querySelectorAll('#session-list [data-session-id]')].find(x=>x.textContent.includes('Shared original recipient'))?.dataset.sessionId")
    def select(session):
        selector = '#session-list [data-session-id=' + json.dumps(session) + ']'
        ui.click(selector)
        ui.check('selected session for asset operation',
                 'document.querySelector(%s)?.getAttribute("aria-pressed")==="true"' % json.dumps(selector))
    def open_attachments():
        if ui.js("return document.querySelector('#composer-attachment-area').hidden;"):
            ui.click('#composer-attachment-toggle')
        if ui.js("return document.querySelector('#composer-attachment-session-documents-panel').hidden;"):
            ui.click('#composer-attachment-session-documents')
    def action(label):
        selector = "[...document.querySelectorAll('#session-documents button')].find(b=>b.textContent===" + json.dumps(label) + ")"
        ui.check('available workbench control ' + label, '(()=>{const b=' + selector + ';return !!b&&b.getClientRects().length>0&&!b.disabled})()')
        ui.js('(' + selector + ').click();')
    select(source)
    open_attachments()
    action('查看可共享原图和工具成果')
    action('选择接收会话与授权用途')
    ui.type('#session-documents input[aria-label="接收会话 UUID"]', recipient)
    action('仅授权下载')
    ui.check('original grant identifies the selected source and recipient',
             "document.querySelector('#session-documents').textContent.includes(" + json.dumps(recipient) + ")")
    select(recipient)
    open_attachments()
    action('查看共享授权')
    action('准备下载')
    action('保存到本地')
    target = Path(downloads) / ('shared-input_image-' + event_id + '-1.png')
    base.wait_for('shared original saved from recipient', target.is_file)
    base.require(target.read_bytes() == original, 'shared original bytes differ')
    [grant] = fixture_rpc(ui, 'session.asset_grant.list', {'session_id': recipient})['grants']
    base.require(grant['source'] == {'kind':'input_image','source_id':event_id,'ordinal':0}
                 and grant['reference']==asset_ref(original), 'shared original identity differs')
    action('撤销授权')
    ui.check('recipient revoke removes download from view',
             "![...document.querySelectorAll('#session-documents button')].some(b=>b.textContent==='准备下载'||b.textContent==='保存到本地')")
    _, _, result = fixture_exchange(ui, 'session.asset_grant.read', {'session_id': recipient, 'grant_id':grant['grant_id']})
    base.require(result.get('error',{}).get('code') == -32021, 'revoked original still available')
    report['shared_original']={'source_id':event_id,'ordinal':0,'sha256':asset_ref(original)['sha256'],
                               'download_bytes':len(original),'revoked':True}


def exercise_images(ui, endpoint, token, workspace, downloads, output, report, observe, fixture):
    owned = Path(workspace).resolve()
    base.require(owned.is_relative_to((base.ROOT / 'tmp').resolve()) and owned.name == 'workspace', 'image fixture ownership mismatch')
    images = owned / 'images'
    images.mkdir(exist_ok=False)
    original = png_bytes()
    (images / 'original.png').write_bytes(original)
    uploading = upload_fixture_enabled()
    report['boundaries'] = {'real_provider_calls': 0, 'provider': 'loopback',
                            'fixture': 'owned local and workspace images' if uploading else 'owned workspace image only'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    if uploading:
        observe_uploads(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('image input login ready', "!document.querySelector('#app-view').hidden")
    ui.type('#session-title', 'Original image input')
    ui.click('#create-session-btn')
    ui.check('image input session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('image input composer ready', "!document.querySelector('#composer-input').disabled&&!document.querySelector('#composer-image-options').hidden")
    ui.click('#composer-attachment-toggle')
    ui.click('#composer-attachment-image')
    ui.type('#composer-images', 'images/original.png')
    ui.js("document.querySelector('#composer-images').dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('Escape closes attachments, restores focus and keeps the selected path visible', "document.querySelector('#composer-attachment-area').hidden&&document.activeElement.id==='composer-attachment-toggle'&&document.querySelector('#composer-image-path-summary').textContent.includes('已选 1 张')")
    ui.click('#composer-attachment-toggle')
    ui.click('#composer-attachment-image')
    ui.type('#composer-input', 'Describe this original image.')
    ui.click('#send-btn')
    ui.check('image input requires explicit model activation and keeps draft', """(() => {
      const status=document.querySelector('#chat-status');
      const calls=window.smokeObservations.rpc.filter(x=>x.method==='session.submit');
      const submit=calls[0];
      return status.classList.contains('is-error')
        &&status.textContent==='操作未完成，请重试；若反复失败，请查看 Core 日志。；没有自动重试。'
        &&calls.length===1&&submit.http===200&&submit.error?.code===-32602
        &&submit.error.message==='selected model has not activated image input'&&submit.result===undefined
        &&submit.params.images?.length===1&&submit.params.images[0].path==='images/original.png'
        &&submit.params.text==='Describe this original image.'
        &&document.querySelector('#composer-images').value==='images/original.png'
        &&document.querySelector('#composer-input').value==='Describe this original image.';
    })()""")
    with fixture.lock:
        base.require(fixture.count == 0, 'inactive vision reached provider')
    ui.menu_click('#settings-btn')
    ui.click('#settings-tab-provider')
    ui.check('image model settings loaded', "!!document.querySelector('#settings-providers .settings-model')")
    ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
      if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
      const model=card.querySelector('.settings-model');
      for(const suffix of ['-vision','-vision_enabled']){const input=model.querySelector('input[id$="'+suffix+'"]');input.checked=true;input.dispatchEvent(new Event('change',{bubbles:true}));}
      return true;""")
    ui.click('#settings-save')
    ui.check('image explicit model activation saved', "document.querySelector('#settings-status').classList.contains('is-ok')&&document.querySelector('#settings-status').textContent.includes('已保存')")
    ui.click('#settings-close')
    if uploading:
        exercise_uploads(ui, owned, downloads, output, report, observe, fixture, original)
        return
    ui.click('#send-btn')
    ui.check('image original accepted and model completed', "document.querySelector('#transcript-list').textContent.includes('IMAGE ORIGINAL RECEIVED')&&document.querySelector('#run-active').textContent==='—'")
    event_id = ui.check('image original metadata displayed without automatic fetch', """(() => {
      const cards=document.querySelectorAll('#transcript-list .input-image'), card=cards[0];
      return cards.length===1&&card.textContent.includes('images/original.png')&&card.textContent.includes('160 × 96')
        &&!card.querySelector('img')&&!window.smokeObservations.rpc.some(x=>x.method==='session.asset')
        &&card.closest('[data-event-id]')?.dataset.eventId;
    })()""")
    card = '#transcript-list [data-event-id=' + json.dumps(event_id) + '] .input-image'
    ui.check('image retry keeps operation and clears acknowledged paths', """(() => {const calls=window.smokeObservations.rpc.filter(x=>x.method==='session.submit');return calls.length===2&&calls[0].params.operation_id===calls[1].params.operation_id&&calls[0].error&&calls[1].result&&calls[1].params.images.length===1&&calls[1].params.images[0].path==='images/original.png'&&document.querySelector('#composer-images').value==='';})()""")
    (images / 'original.png').write_bytes(b'changed after acceptance')
    ui.click(card + ' > button')
    filename = 'image-' + hashlib.sha256(original).hexdigest()[:12] + '.png'
    preview = card + ' .image-preview:has(img[alt="images/original.png"]):has(a[download=' + json.dumps(filename) + '])'
    ui.check('image original preview survives changed workspace file', """(() => {
      const panel=document.querySelector(%s), image=panel?.querySelector('img');
      return image?.complete&&image.naturalWidth===160&&image.naturalHeight===96&&image.src.startsWith('blob:')
        &&panel.closest('.input-image').textContent.includes('原图校验通过');
    })()""" % json.dumps(preview))
    ui.click(preview + ' a')
    target = Path(downloads) / filename
    base.wait_for('original image downloaded', lambda: target.is_file())
    base.require(target.read_bytes() == original, 'download changed original bytes')
    ui.check('image transcript never exposes inline base64', "window.smokeObservations.rpc.filter(x=>x.method==='session.transcript'&&x.result).every(x=>!JSON.stringify(x.result).includes('image_inputs')&&!JSON.stringify(x.result).includes('data_base64'))")
    if not ui.js("return document.querySelector('#composer-attachment-area').hidden;"):
        ui.click('#composer-attachment-toggle')
    with image_preview_frames(ui, output, preview, uploaded=False):
        ui.click(preview + ' button')
        ui.check('image preview closes without changing history', """innerWidth===438&&matchMedia('(width: 438px)').matches
          &&document.querySelector(%s)?.textContent.includes('images/original.png')&&!document.querySelector('#transcript-list .image-preview img')
          &&document.querySelector('#transcript-list').textContent.includes('IMAGE ORIGINAL RECEIVED')""" % json.dumps(card))
    with fixture.lock:
        base.require(fixture.count == 1 and fixture.image_verified and fixture.errors == 0, 'image loopback verification failed')
    base.require(ui.js('return window.smokeObservations.errors;') == 0, 'image browser error')
    report['image_input'] = {'original_sha256': hashlib.sha256(original).hexdigest(), 'original_bytes': len(original),
                             'explicit_activation': True, 'retry_operation_preserved': True, 'download_matches': True, 'loopback_requests': 1}
    source = ui.js("return document.querySelector('#session-list [aria-pressed=true]').dataset.sessionId;")
    exercise_shared_original(ui, original, source, event_id, downloads, report)


PRIMARY_IMAGE_PATH = 'model-read.png'
PRIMARY_IMAGE_PROMPT = 'Read the workspace image model-read.png using your image tool.'
PRIMARY_IMAGE_RESULT = 'PRIMARY WORKSPACE IMAGE RECEIVED'


def primary_image_reply(fixture, n, body):
    messages = body['messages']
    images = [part['image_url']['url'] for message in messages
              if isinstance(message.get('content'), list)
              for part in message['content'] if part['type'] == 'image_url']
    if n == 1:
        prompt = next((m.get('content') for m in reversed(messages) if m.get('role') == 'user'), None)
        base.require(not images and isinstance(prompt, str) and prompt.endswith(PRIMARY_IMAGE_PROMPT),
                     'expected a plain user prompt with no image')
        schemas = [tool['function']['parameters'] for tool in body.get('tools', [])
                   if tool.get('function', {}).get('name') == 'root_image_read']
        base.require(len(schemas) == 1 and 'path' in schemas[0].get('required', [])
                     and 'root_id' not in schemas[0]['required'] and 'root_id' in schemas[0]['properties'],
                     'primary image tool schema unavailable')
        call = {'index': 0, 'id': 'primary-image', 'type': 'function',
                'function': {'name': 'root_image_read', 'arguments': json.dumps({'path': PRIMARY_IMAGE_PATH})}}
        return n, {'role': 'assistant', 'tool_calls': [call]}, 'tool_calls'
    base.require(n == 2 and len(images) == 1 and images[0].startswith('data:image/png;base64,')
                 and any(m.get('role') == 'tool' and m.get('tool_call_id') == 'primary-image' for m in messages),
                 'expected one PNG from the real tool follow-up')
    original = base64.b64decode(images[0].split(',', 1)[1], validate=True)
    base.require(original.startswith(b'\x89PNG\r\n\x1a\n') and struct.unpack('>II', original[16:24]) == (160, 96),
                 'follow-up did not contain the normalized fixture image')
    tool = next(m for m in messages if m.get('role') == 'tool' and m.get('tool_call_id') == 'primary-image')
    outcome = json.loads(tool['content'])
    record = outcome.get('result', {}).get('root_image', {})
    base.require(outcome.get('status') == 'completed' and record.get('path') == PRIMARY_IMAGE_PATH
                 and record.get('source_sha256') == hashlib.sha256(png_bytes()).hexdigest()
                 and record.get('normalized_sha256') == hashlib.sha256(original).hexdigest(),
                 'the tool result does not bind the expected source to the transmitted PNG')
    with fixture.lock:
        fixture.image_verified = True
    return n, {'role': 'assistant', 'content': PRIMARY_IMAGE_RESULT}, 'stop'


def exercise_primary_image(ui, endpoint, token, workspace, report, observe, fixture):
    owned = Path(workspace).resolve()
    base.require(owned.is_relative_to((base.ROOT / 'tmp').resolve()) and owned.name == 'workspace',
                 'primary image fixture ownership mismatch')
    filename = owned / PRIMARY_IMAGE_PATH
    with filename.open('xb') as handle:
        handle.write(png_bytes())
    report['stage'] = 'primary workspace image'
    report['boundaries'] = {'real_provider_calls': 0, 'provider': 'loopback'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('primary image login ready', "!document.querySelector('#app-view').hidden")
    ui.menu_click('#settings-btn')
    ui.click('#settings-tab-provider')
    ui.check('primary image model settings loaded', "!!document.querySelector('#settings-providers .settings-model')")
    ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
      if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
      const model=card.querySelector('.settings-model');
      for(const suffix of ['-vision','-vision_enabled']){const input=model.querySelector('input[id$="'+suffix+'"]');input.checked=true;input.dispatchEvent(new Event('change',{bubbles:true}));}
      return true;""")
    ui.click('#settings-save')
    ui.check('primary image vision settings saved', "document.querySelector('#settings-status').classList.contains('is-ok')")
    ui.click('#settings-close')
    ui.type('#session-title', 'Model reads workspace image')
    ui.click('#create-session-btn')
    ui.check('primary image session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    session_id = ui.check('primary image session composer ready', "!document.querySelector('#composer-input').disabled&&document.querySelector('.session-item.is-selected')?.dataset.sessionId")
    ui.type('#composer-input', PRIMARY_IMAGE_PROMPT)
    ui.click('#send-btn')
    ui.check('model tool result reaches transcript without uploading', """(() => {
      const calls=window.smokeObservations.rpc;
      const submits=calls.filter(x=>x.method==='session.submit');
      return document.querySelector('#run-active').textContent==='—'
        &&document.querySelector('#transcript-list').textContent.includes(%s)
        &&submits.length===1&&submits[0].result&&!submits[0].params.images?.length
        &&!calls.some(x=>x.method.startsWith('session.image_upload.')||x.method==='grant.grant'||x.method==='approval.decide');
    })()""" % json.dumps(PRIMARY_IMAGE_RESULT))
    filename.unlink()
    replay = fixture_rpc(ui, 'session.replay', {'session_id': session_id})
    base.require(replay.get('replayable') is True, 'frozen primary image could not replay after source deletion')
    with fixture.lock:
        base.require(fixture.count == 2 and fixture.image_verified and not fixture.rejected and not fixture.errors,
                     'primary image loopback fixture failed')
    base.require(ui.js('return window.smokeObservations.errors;') == 0, 'primary image browser error')
    report['primary_image'] = {'path_only': True, 'no_upload_or_grant': True,
                               'replay_after_removal': True, 'loopback_requests': 2}
