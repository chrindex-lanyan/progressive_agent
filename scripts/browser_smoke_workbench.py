#!/usr/bin/env python3
"""Linux acceptance for Core-native workspaces and the Firefox workbench.

This launches only processes it owns and a loopback-only synthetic model. The
base config, registry, workspaces, tokens and browser profile are temporary.
"""
import argparse
import contextlib
from collections import deque
from hashlib import sha256
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs
from uuid import UUID, uuid4

import browser_smoke as base
from browser_smoke_api import Api
from browser_smoke_browser import Browser, observe
from browser_smoke_session_controls import reload_session_document
from browser_smoke_session_model import model_binding_matches


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def parse_request(self):
        parsed = super().parse_request()
        if parsed:
            self.server.requests.append(self.command)
        return parsed

    def do_POST(self):
        if self.path != '/chat/completions' or self.headers.get('Authorization') != 'Bearer ' + self.server.key:
            self.server.rejections.append('route-or-auth')
            self.send_error(HTTPStatus.FORBIDDEN)
            return
        n = int(self.headers.get('Content-Length', '0'))
        if not 0 < n < 512 * 1024:
            self.server.rejections.append('body-size')
            self.send_error(HTTPStatus.BAD_REQUEST)
            return
        body = json.loads(self.rfile.read(n))
        messages = body.get('messages', [])
        user_content = json.dumps(messages[-1].get('content')) if messages and messages[-1].get('role') == 'user' else ''
        last_user = next((str(m.get('content','')) for m in reversed(messages) if m.get('role')=='user'), '')
        if 'synthetic read selected model text' in last_user:
            try:
                chunks = self.server.shared_text.reply(messages, body.get('tools',[]))
            except (AssertionError, KeyError, TypeError, ValueError) as error:
                self.server.rejections.append('shared text fixture: '+repr(error)[:350])
                self.send_error(HTTPStatus.UNPROCESSABLE_ENTITY)
                return
            pause = False
        elif 'local overlay primary probe' in user_content or 'local overlay alternate probe' in user_content:
            is_primary = 'local overlay primary probe' in user_content
            expected = 'overlay-primary-wire' if is_primary else 'overlay-alternate-wire'
            if body.get('model') != expected:
                self.server.rejections.append('unexpected local overlay wire model')
                self.send_error(HTTPStatus.UNPROCESSABLE_ENTITY)
                return
            marker = 'LOCAL_PRIMARY_CONFIRMED' if is_primary else 'LOCAL_ALTERNATE_CONFIRMED'
            chunks = [({'role': 'assistant', 'content': marker}, None), ({}, 'stop')]
            pause = False
        elif 'synthetic accepted document originals' in user_content:
            chunks = [({'role': 'assistant', 'content': 'DOCUMENT_ORIGINALS_ACCEPTED'}, None), ({}, 'stop')]
            pause = False
        elif 'synthetic A task' in user_content:
            chunks = [({'role': 'assistant', 'content': 'A reply in progress'}, None),
                      ({'content': ' … stream still active'}, None),
                      ({'content': ' — A_FINISHED'}, None), ({}, 'stop')]
            pause = True
        elif 'synthetic read scope' in user_content or 'synthetic read A scope' in user_content:
            chunks = [({'role': 'assistant', 'tool_calls': [{'index': 0, 'id': 'scope-read', 'type': 'function',
                        'function': {'name': 'file_read', 'arguments': json.dumps({'path': 'scope.txt', 'description': 'Read the workspace fixture marker'})}}]}, None),
                      ({}, 'tool_calls')]
            pause = False
        elif messages and messages[-1].get('role') == 'tool':
            evidence = json.dumps(messages[-1])
            want_a = any('synthetic read A scope' in json.dumps(message.get('content'))
                         for message in messages if message.get('role') == 'user')
            correct, foreign, confirmed = ('A_FILE_SENTINEL', 'B_FILE_SENTINEL', 'A_ROOT_CONFIRMED') if want_a else (
                'B_FILE_SENTINEL', 'A_FILE_SENTINEL', 'B_ROOT_CONFIRMED')
            marker = confirmed if correct in evidence and foreign not in evidence else 'WRONG_ROOT'
            chunks = [({'role': 'assistant', 'content': marker}, None), ({}, 'stop')]
            pause = False
        else:
            self.server.rejections.append('unexpected conversation roles:' + ','.join(str(m.get('role')) for m in messages[-4:]))
            self.send_error(HTTPStatus.UNPROCESSABLE_ENTITY)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for i, (delta, finish) in enumerate(chunks):
            chunk = {'id': 'workbench-fixture', 'object': 'chat.completion.chunk', 'model': 'fixture',
                     'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
            self.wfile.write(('data: ' + json.dumps(chunk) + '\n\n').encode())
            self.wfile.flush()
            if pause and i == 0:
                self.server.started.set()
                # The first preview may precede reconciliation of run.started.
                self.server.release.wait(timeout=1.0)
            elif pause and i == 1:
                self.server.release.wait(timeout=23)
        self.wfile.write(b'data: [DONE]\n\n')
        self.wfile.flush()


class NativeApi:
    """One trusted logical client, with responses and scoped events interleaved."""
    MAX_FRAME = 1024 * 1024

    def __init__(self, path, pid):
        self.stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.stream.settimeout(18)
        try:
            self.stream.connect(str(path))
            credentials = struct.Struct('3i')
            peer = self.stream.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, credentials.size)
            actual_pid, uid, _gid = credentials.unpack(peer)
            base.require((actual_pid, uid) == (pid, os.geteuid()), 'socket must belong to the owned Core')
        except BaseException:
            self.stream.close()
            raise
        self.buffer = bytearray()
        self.subscribed = set()
        self.events = deque(maxlen=256)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stream.close()

    def read(self, deadline):
        while (index := self.buffer.find(b'\n')) == -1:
            remaining = deadline - time.monotonic()
            base.require(remaining > 0, 'native RPC/event exceeded deadline')
            self.stream.settimeout(remaining)
            try:
                raw = self.stream.recv(65536)
            except TimeoutError:
                raise base.Failure('native RPC/event exceeded deadline') from None
            base.require(raw, 'owned Core socket closed before a reply')
            self.buffer.extend(raw)
            base.require(b'\n' in self.buffer or len(self.buffer) <= self.MAX_FRAME, 'native response exceeded frame limit')
        base.require(0 < index <= self.MAX_FRAME, 'invalid Core frame size')
        frame = json.loads(self.buffer[:index])
        del self.buffer[:index + 1]
        base.require(isinstance(frame, dict) and frame.get('jsonrpc') == '2.0', 'native endpoint must send JSON-RPC 2.0 frames')
        return frame

    def event(self, frame):
        base.require(frame.get('method') == 'workbench.event' and 'id' not in frame,
                     'unexpected message on native event stream')
        params = frame['params']
        wid, event = params.get('workspace_id'), params.get('event')
        base.require(wid in self.subscribed and isinstance(event, dict),
                     'the client must not receive events from an unsubscribed workspace')
        self.events.append((wid, event))

    def call(self, method, params):
        outer_id = uuid4().hex
        data = (json.dumps({'jsonrpc': '2.0', 'id': outer_id, 'method': method, 'params': params}) + '\n').encode()
        base.require(len(data) - 1 <= self.MAX_FRAME, 'test request must fit the native frame limit')
        self.stream.settimeout(18)
        self.stream.sendall(data)
        deadline = time.monotonic() + 18
        while True:
            frame = self.read(deadline)
            if frame.get('id') == outer_id:
                base.require(('result' in frame) != ('error' in frame), 'native reply must be a result or error')
                return frame
            self.event(frame)

    def rpc(self, method, params=None, workspace=None, *, denied=False):
        inner_id = uuid4().hex
        args = {'request': {'jsonrpc': '2.0', 'id': inner_id, 'method': method, 'params': params or {}}}
        if workspace is not None:
            args['workspace_id'] = workspace
        frame = self.call('workbench.request', args)
        reply = frame.get('result')
        if denied:
            base.require('error' in frame or isinstance(reply, dict) and reply.get('id') == inner_id and 'error' in reply,
                         f'Core-native {method} with invalid scope was not denied')
            return None
        error = frame.get('error') or (reply.get('error') if isinstance(reply, dict) else None) or {}
        base.require(isinstance(reply, dict) and reply.get('id') == inner_id and 'result' in reply,
                     f'Core-native {method} did not return a business result (RPC {error.get("code")})')
        return reply['result']

    def sessions(self, workspace):
        return self.rpc('session.list', workspace=workspace)['sessions']

    def subscribe(self, workspace):
        # The first notification may race its acknowledgement.
        self.subscribed.add(workspace)
        frame = self.call('workbench.subscribe', {'workspace_id': workspace})
        base.require(frame.get('result') == {}, 'Core should acknowledge a scoped subscription')

    def wait_event(self, predicate):
        deadline = time.monotonic() + 12
        while True:
            for wid, event in self.events:
                if predicate(wid, event):
                    return event
            self.event(self.read(deadline))


def check_native_endpoint(process, path):
    process.ready(True)
    try:
        mode = path.lstat()
    except FileNotFoundError:
        return False
    parent = path.parent.lstat()
    base.require(stat.S_ISDIR(parent.st_mode) and stat.S_IMODE(parent.st_mode) == 0o700 and parent.st_uid == os.geteuid(),
                 'Core-native endpoint must be within an owned 0700 state directory')
    base.require(stat.S_ISSOCK(mode.st_mode) and mode.st_uid == os.geteuid(), 'Core-native endpoint must be an owned Unix socket')
    try:
        with NativeApi(path, process.pid):
            return True
    except ConnectionRefusedError:
        return False


def workspaces(api):
    return api.rpc('workbench.list')['workspaces']


def put_core_config(path, model_port, private):
    path.write_text(f'''data_dir = {json.dumps(str(private / 'unused-legacy-data'))}
workspace_dir = {json.dumps(str(private))}
log_level = "warn"
[runtime]
max_turn_seconds = 75
context_budget_tokens = 262144
model_retry_limit = 0
[provider]
profile = "open_ai"
base_url = "http://127.0.0.1:{model_port}"
model = "fixture"
api_key_env = "PA_PROVIDER_API_KEY"
max_output_tokens = 4096
connect_timeout_ms = 2000
idle_timeout_ms = 30000
total_timeout_ms = 40000
''', encoding='utf-8')
    path.chmod(0o600)


LOCAL_PROVIDER = 'overlay-provider'
LOCAL_PRIMARY = 'saved-primary'
LOCAL_ALTERNATE = 'saved-alternate'


def put_local_overlay_fixture(parent, webui, model):
    """All files mirror a user's relative config layout but contain fixture data only."""
    project, sibling = parent / 'repo', parent / 'sibling'
    config = project / 'config' / 'local.toml'
    data = project / '.progressive-agent'
    key_dir = data / 'provider-keys'
    for directory in (config.parent, sibling, data, key_dir):
        directory.mkdir(mode=0o700, parents=True)
    config.write_text(f'''data_dir = "../.progressive-agent"
workspace_dir = ".."
log_level = "warn"
[ingress]
command = {json.dumps(str(webui))}
[ingress.config]
port = 0
bind = "127.0.0.1"
token_env = "PA_DEBUG_UI_TOKEN"
''', encoding='utf-8')
    config.chmod(0o600)
    key = key_dir / (sha256(LOCAL_PROVIDER.encode()).hexdigest() + '.key')
    key.write_text(model.key + '\n', encoding='utf-8')
    key.chmod(0o600)
    catalog = {
        'default': {'provider_id': LOCAL_PROVIDER, 'model_id': LOCAL_PRIMARY},
        'providers': {LOCAL_PROVIDER: {
            'name': 'Saved overlay provider', 'enabled': True, 'profile': 'open_ai',
            'base_url': f'http://127.0.0.1:{model.server_port}',
            'api_key_env': '', 'api_key_file': str(key),
            'connect_timeout_ms': 2000, 'idle_timeout_ms': 5000, 'total_timeout_ms': 8000,
            'models': {
                LOCAL_PRIMARY: {'wire_model': 'overlay-primary-wire', 'label': 'Saved primary',
                                'context_window': 1000000, 'max_output_tokens': 256000},
                LOCAL_ALTERNATE: {'wire_model': 'overlay-alternate-wire', 'label': 'Saved alternate',
                                  'context_window': 1000000, 'max_output_tokens': 256000},
            },
        }},
    }
    catalog_file = data / 'provider-catalog.json'
    catalog_file.write_text(json.dumps(catalog), encoding='utf-8')
    catalog_file.chmod(0o600)
    return project, sibling, config, data / 'workspaces' / 'workspaces.sock'


def assert_local_catalog(api, wid):
    settings = api.rpc('provider.settings.get', workspace=wid)
    runtime = api.rpc('harness.settings.get', workspace=wid)['effective']['runtime']
    base.require(runtime['context_budget_tokens'] is None,
                 'an unset Core cap must follow the selected model instead of inventing a fixed budget')
    catalog = settings['catalog']
    provider = catalog.get('providers', {}).get(LOCAL_PROVIDER, {})
    models = provider.get('models', {})
    default = catalog.get('default') or {}
    base.require(settings['source'] == 'settings' and provider.get('enabled') and set(models) == {LOCAL_PRIMARY, LOCAL_ALTERNATE}
                 and (default.get('provider_id'), default.get('model_id')) == (LOCAL_PROVIDER, LOCAL_PRIMARY),
                 'the workspace must see exactly the saved Provider models and its default, not the TOML fallback')
    base.require(models[LOCAL_PRIMARY]['wire_model'] == 'overlay-primary-wire'
                 and models[LOCAL_ALTERNATE]['wire_model'] == 'overlay-alternate-wire',
                 'saved model definitions changed when read by the workspace')
    return settings['revision']


def route(ui):
    hash_value = ui.js('return location.hash')
    # Marionette may see no result during the SPA's scoped navigation.
    params = parse_qs(hash_value[1:]) if isinstance(hash_value, str) else {}
    return (params.get('workspace', [None])[0], params.get('session', [None])[0])


def observe_scope(ui, wid, sid):
    base.wait_for('opened workspace and session', lambda: route(ui) == (wid, sid))


def condition(ui, label, js):
    base.wait_for(label, lambda: ui.js('return (' + js + ');'))


def workspace_row(wid):
    return '#workbench-list li[data-workspace-id=' + json.dumps(wid) + ']'


def branch(ui, wid):
    base.wait_for('workspaces show their sessions directly', lambda: ui.js(
        "const row=document.querySelector(arguments[0]);"
        "return !!row?.querySelector('[data-workspace-sessions]')?.getClientRects().length"
        " && !row.querySelector('[data-workspace-toggle]');", workspace_row(wid)))


def assert_no_flat_sessions(ui):
    base.require(ui.js("return Array.from(document.querySelectorAll("
                       "'#create-session-toggle,#create-session-form,#session-list,#workbench-sessions,"
                       "#session-sidebar button[data-session-id]')).every(node=>"
                       "!node.getClientRects().length || !!node.closest('#workbench-list [data-workspace-sessions]'))"),
                 'managed mode must not expose a separate session list or create-session form')


def browse_project(ui, parent, path):
    ui.click('#workbench-add')
    ui.click('#workbench-directory-list button[data-directory=' + json.dumps(str(parent)) + ']')
    candidate = parent
    for component in path.relative_to(parent).parts:
        candidate /= component
        ui.click('#workbench-directory-list button[data-directory=' + json.dumps(str(candidate)) + ']')
    condition(ui, 'current directory selectable',
              "!document.querySelector('#workbench-directory-confirm').disabled")


def choose_project(ui, parent, path):
    browse_project(ui, parent, path)
    ui.click('#workbench-directory-confirm')


def new_session(ui, api, wid, *, expect_timestamped_title=False):
    previous = {row['id'] for row in api.sessions(wid)}
    ui.click(workspace_row(wid) + ' button[data-workspace-new-session]')

    def created():
        scope, sid = route(ui)
        return sid if scope == wid and sid and sid not in previous else None

    sid = base.wait_for('one row-plus click creates and opens its workspace session', created)
    # A known model can name the session; the empty Workbench's first row-plus
    # uses a local timestamp instead. Check the expected path, not either title.
    title = base.wait_for('new session shows its default title and ready composer', lambda: ui.js(
        "const title=document.querySelector('#chat-title').textContent;"
        "const expected=arguments[1] ? /^新会话 (?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]$/.test(title) : title==='Untitled';"
        "return expected && document.querySelector('#workbench-current')?.dataset.workspaceId===arguments[0] && "
        "!document.querySelector('#composer-input').disabled && title;", wid, expect_timestamped_title))
    rows = {row['id']: row for row in api.sessions(wid)}
    base.require(set(rows) - previous == {sid} and rows[sid]['title'] == title,
                 'row plus must create exactly one default-title session in the clicked workspace')
    assert_no_flat_sessions(ui)
    return sid


def click_session(ui, wid, sid):
    ui.click(workspace_row(wid) + ' [data-workspace-sessions] button[data-session-id=' + json.dumps(sid) + ']')
    observe_scope(ui, wid, sid)


def assert_sessions_in_branch(ui, wid, ids):
    panel = workspace_row(wid) + ' [data-workspace-sessions]'
    base.wait_for('workspace branch directly shows only its own sessions', lambda: ui.js(
        "const panel=document.querySelector(arguments[0]);"
        "if (!panel?.getClientRects().length) return null;"
        "return Array.from(panel.querySelectorAll('button[data-session-id]'), e => e.dataset.sessionId).sort().join(',');",
        panel) == ','.join(sorted(ids)))


def workspace_reload_checkpoint(api, scope):
    wid, sid = scope
    params = {'session_id': sid}
    state = api.rpc('session.state', params, wid)
    session = state['session']
    base.require((session['workspace_id'], session['id']) == scope and state['active_run_id'] is None
                 and len(state['inputs']) == len(state['runs']) == 1 and state['runs'][0]['status'] == 'completed',
                 'workbench reload must read the original workspace and its one completed turn')
    page = api.rpc('session.transcript', {**params, 'after_seq': '0', 'limit': 128}, wid)
    base.require(page['session_id'] == sid and page['has_more'] is False and page['late_messages'] == []
                 and page['late_messages_truncated'] is False and bool(page['messages']),
                 'workbench reload needs the complete original session transcript')
    return {key: state[key] for key in ('session', 'inputs', 'runs')} | {'messages': page['messages']}


def workspace_reload_view(ui, scope, url, checkpoint):
    # The selected fixture is one plain user/assistant turn. Use the scoped
    # API receipt, not a screenshot or a transcript captured only from the DOM.
    messages = checkpoint['messages']
    base.require([m['message']['role'] for m in messages] == ['user', 'assistant'],
                 'expected the original two text messages for the selected workspace')
    base.require(not any(m.get(key) for m in messages for key in ('display_truncated', 'body_truncated', 'truncated')),
                 'workbench reload cannot compare truncated text')
    expected = [[m['message']['role'], m['event_id'], str(m['seq']), m['created_at'],
                 m.get('display_content', m['message']['content'])] for m in messages]
    return base.wait_for('original workbench scope and exact durable messages rendered', lambda: ui.js("""
      const [[wid,sid],url,title,expected]=arguments;
      const selected=[...document.querySelectorAll('#workbench-list button[data-session-id][aria-current=page]')];
      if(location.href!==url||document.querySelector('#workbench-current')?.dataset.workspaceId!==wid
        || selected.length!==1||selected[0].dataset.sessionId!==sid
        || selected[0].closest('li[data-workspace-id]')?.dataset.workspaceId!==wid
        || document.querySelector('#composer-input').disabled||document.querySelector('#chat-title').textContent!==title)
        return null;
      const rows=[...document.querySelector('#transcript-list').children];
      if(rows.length!==expected.length)return null;
      const stamps=rows.map((row,i)=>{
        if(!row.matches('article.msg-row.msg-'+expected[i][0]))return null;
        const time=row.querySelector('.msg-head time[datetime]'),label=time?.parentElement.textContent;
        const sequence=label?.match(/^序号 ([1-9][0-9]*) · /)?.[1];
        const body=row.querySelector('.message-text,.markdown');
        const actual=[row.dataset.eventId,sequence,time?.dateTime,body?.textContent];
        return row.getClientRects().length&&label?.includes(' UTC')&&actual.every((value,j)=>value===expected[i][j+1])
          ? label : null;
      });
      return stamps.every(Boolean)?stamps:null;
    """, scope, url, checkpoint['session']['title'], expected))


def reload_workbench_session(ui, api, model, scope, peer):
    base.require(route(ui) == scope, 'workbench reload must start on the selected workspace/session URL')
    url = ui.js('return location.href;')
    attempts = len(model.requests)
    opened, other = (workspace_reload_checkpoint(api, item) for item in (scope, peer))
    stamps = workspace_reload_view(ui, scope, url, opened)
    reload_session_document(ui)
    base.require(workspace_reload_view(ui, scope, url, opened) == stamps,
                 'workbench reload changed the original timestamp or sequence labels')
    base.require([workspace_reload_checkpoint(api, item) for item in (scope, peer)] == [opened, other],
                 'workbench reload changed a workspace transcript, session or turn')
    base.require(len(model.requests) == attempts, 'workbench reload attempted a model request or probe')
    print(f'PASS: real workbench reload restores {len(stamps)} messages with the peer workspace unchanged', flush=True)
    return opened['messages'], stamps, other


def exercise_local_overlay(driver, api, endpoint, token, parent, project, sibling):
    ui = Browser(driver, {'checks': []})
    driver.navigate(endpoint + '/')
    ui.type('#token-input', token)
    ui.click('#login-btn')
    rows = workspaces(api)
    base.require(len(rows) == 1 and rows[0].get('default') and rows[0]['path'] == str(project),
                 'project-relative local.toml must register the existing default directory')
    wid = rows[0]['id']
    opened = api.rpc('workbench.open', {'workspace_id': wid})['workspace']
    base.require(opened['id'] == wid and opened['status'] == 'ready', 'default project workspace must become ready')
    default_revision = assert_local_catalog(api, wid)
    ui.click(workspace_row(wid) + ' button[data-workspace-manage]')
    base.wait_for('default project can open the workspace management dialog', lambda: ui.js(
        "return document.querySelector('#workbench-management-dialog')?.open && "
        "document.querySelector('#workspace-lifecycle-path')?.textContent === arguments[0];", str(project)))
    ui.click('#workbench-management-close')
    default_sid = new_session(ui, api, wid)
    budget = api.rpc('session.state', {'session_id': default_sid}, wid)['usage']['budget']
    base.require(budget['context_budget_tokens'] == 1000000 and budget['configured_context_budget_tokens'] is None
                 and budget['context_budget_source'] == 'model_window' and budget['context_window'] == 1000000
                 and budget['context_window_source'] == 'declared'
                 and budget['max_output_tokens'] == 256000 and budget['max_output_source'] == 'declared',
                 'with no redundant Core setting, live limits and provenance must come from the selected model')
    provider_diagnostic = f'服务商：Saved overlay provider（{LOCAL_PROVIDER}）'
    condition(ui, 'default workspace binds its on-disk default model',
              model_binding_matches('Saved primary',
                                    f'{provider_diagnostic} · 请求模型：overlay-primary-wire · 模型 ID：{LOCAL_PRIMARY}'))
    ui.panel('#usage-panel')
    condition(ui, 'usage translates effective limits and provenance without exposing wire enums',
              "document.querySelector('#usage-source').textContent.includes('预算来源：跟随模型') && "
              "document.querySelector('#usage-source').textContent.includes('人工输入上限：未设置') && "
              "document.querySelector('#usage-source').textContent.includes('上下文窗口：模型声明') && "
              "document.querySelector('#usage-source').textContent.includes('最大输出 25.6万（256,000）（模型声明）') && "
              "!/model_window|declared|default_fallback/.test(document.querySelector('#usage-source').textContent)")
    ui.panel('#model-panel')
    ui.type('#composer-input', 'local overlay primary probe')
    ui.click('#send-btn')
    condition(ui, 'default workspace authenticates using the saved file key',
              "document.querySelector('#transcript-list').textContent.includes('LOCAL_PRIMARY_CONFIRMED')")

    choose_project(ui, parent, sibling)
    rows = base.wait_for('sibling is registered from the real directory picker', lambda: [
        row for row in workspaces(api) if row['path'] == str(sibling) and row['status'] == 'ready'])
    base.require(len(rows) == 1 and rows[0]['id'] != wid, 'sibling must open as a distinct workspace')
    sid_workspace = rows[0]['id']
    base.require(assert_local_catalog(api, sid_workspace) == default_revision,
                 'sibling must use the same saved Provider catalog revision as the default workspace')
    sid = new_session(ui, api, sid_workspace)
    budget = api.rpc('session.state', {'session_id': sid}, sid_workspace)['usage']['budget']
    base.require(budget['context_budget_tokens'] == 1000000 and budget['context_budget_source'] == 'model_window',
                 'the sibling must also derive its effective budget from the selected model')
    ui.panel('#model-panel')
    base.wait_for('new sibling session displays enabled saved options and the configured default', lambda: ui.js(
        "const provider=document.querySelector('#model-provider'), model=document.querySelector('#model-select');"
        "return provider?.value===arguments[0] && model?.value===arguments[1] && !model.disabled && "
        "[...model.options].some(o=>o.value===arguments[2]&&!o.disabled&&o.textContent==='Saved alternate');",
        LOCAL_PROVIDER, LOCAL_PRIMARY, LOCAL_ALTERNATE))
    ui.select('#model-select', LOCAL_ALTERNATE)
    ui.click('#model-save-btn')
    condition(ui, 'sibling session visibly binds the selected overlay model',
              model_binding_matches('Saved alternate',
                                    f'{provider_diagnostic} · 请求模型：overlay-alternate-wire · 模型 ID：{LOCAL_ALTERNATE}'))
    state = api.rpc('session.state', {'session_id': sid}, sid_workspace)
    selection = state['metadata']['selection']
    base.require((selection['provider_id'], selection['model_id']) == (LOCAL_PROVIDER, LOCAL_ALTERNATE),
                 'sibling model selection must also be persisted by the Core')
    ui.close_inspector()
    ui.type('#composer-input', 'local overlay alternate probe')
    ui.click('#send-btn')
    condition(ui, 'selected sibling model authenticates with the shared file key',
              "document.querySelector('#transcript-list').textContent.includes('LOCAL_ALTERNATE_CONFIRMED')")
    base.require([row['id'] for row in api.sessions(wid)] == [default_sid],
                 'sharing the Provider catalog must not share workspace sessions')


def open_global_team_default(ui, enabled, workspace_path=None, revision=None):
    if not ui.js("return !!window.smokeObservations"):
        observe(ui)
    ui.menu_click('#settings-btn')
    condition(ui, 'settings has no cross-page global KB entry',
              "!document.querySelector('#settings-global-kb')")
    if workspace_path is None:
        condition(ui, 'empty workbench exposes global settings and the shared library',
                  "document.querySelector('#settings-dialog').open && "
                  "document.querySelectorAll('#settings-btn').length === 1 && "
                  "document.querySelector('.sidebar-footer #settings-btn') && "
                  "!document.querySelector('#session-sidebar #settings-btn,#global-settings-btn,#global-settings-dialog') && "
                  "!document.querySelector('#settings-no-workspace').hidden && "
                  "['global','provider','ingress','runtime','prompts','tools','archive','system'].every(tab => {"
                  "const button = document.querySelector('#settings-tab-' + tab); return !!button && !button.hidden && !button.disabled;"
                  "}) && !document.querySelector('#settings-tab-kb').hidden && !document.querySelector('#settings-tab-kb').disabled")
    else:
        condition(ui, 'workspace settings become editable when a worker is selected',
                  "document.querySelector('#settings-no-workspace').hidden && "
                  "['provider','runtime','system','kb'].every(tab => !document.querySelector('#settings-tab-' + tab).disabled)")
        ui.click('#settings-tab-system')
        condition(ui, 'ordinary settings read from the selected workspace',
                  "document.querySelector('#settings-system-workspace-dir').textContent === " + json.dumps(str(workspace_path)))
    ui.click('#settings-tab-global')
    field = "document.querySelector('#global-settings-team-default')"
    condition(ui, 'global team default loaded in the settings dialog',
              f"!{field}.disabled && {field}.checked === {json.dumps(enabled)} && "
              f"{field}.closest('dialog').id === 'settings-dialog'")
    if revision is not None:
        condition(ui, 'this workspace reads the saved host revision',
                  f"window.smokeObservations.rpc.findLast(r => r.method === 'workbench.settings.get' && r.result)?.result.revision === {revision}")
    condition(ui, 'global checkbox remains aligned with its label', f"""(() => {{
      const checkbox = {field};
      const label = checkbox.labels[0].getBoundingClientRect(), input = checkbox.getBoundingClientRect();
      return input.width > 0 && input.width < label.width / 3 &&
        Math.abs((input.top + input.bottom) - (label.top + label.bottom)) <= 2;
    }})()""")


def set_global_team_default(ui, api, before, after, workspace_path=None):
    open_global_team_default(ui, before, workspace_path)
    ui.click('#global-settings-team-default')
    if workspace_path is None:
        # Keyboard navigation into the host library preserves the pending settings edit.
        for source, target, key in [('archive', 'kb', 'ArrowRight'), ('kb', 'archive', 'ArrowLeft')]:
            ui.js("const tab = document.querySelector('#settings-tab-' + arguments[0]); tab.focus();"
                  "tab.dispatchEvent(new KeyboardEvent('keydown',{key:arguments[1],bubbles:true,cancelable:true}));", source, key)
            base.wait_for('settings keyboard reaches the host library', lambda: ui.js(
                "const tab = document.querySelector('#settings-tab-' + arguments[0]);"
                "return document.activeElement === tab && tab.getAttribute('aria-selected') === 'true';", target))
        ui.click('#settings-tab-global')
        condition(ui, 'the global draft survives switching tabs',
                  f"document.querySelector('#global-settings-team-default').checked === {json.dumps(after)}")
    ui.click('#global-settings-save')
    condition(ui, 'global team default saved',
              "document.querySelector('#global-settings-status').textContent.includes('通用设置已保存')")
    base.require(api.rpc('workbench.settings.get')['team_enabled_by_default'] is after,
                 'the checkbox must update the host setting, not a scoped setting')
    ui.click('#settings-close')
    condition(ui, 'settings closes and restores focus to the top-right menu',
              "!document.querySelector('#settings-dialog').open && document.activeElement.id === 'app-menu-btn'")


def check_global_kb_entry(ui, *, write: bool, host: bool = False) -> None:
    prefix = 'workbench.' if host else ''
    category = 'Host category from an empty workbench' if host else 'Global entry permission check'
    start = ui.js('return window.smokeObservations.rpc.length')
    ui.click('#settings-tab-kb')
    condition(ui, 'settings library tab opens global KB by default without granting itself access',
              "document.querySelector('#settings-tab-kb').getAttribute('aria-selected') === 'true' && "
              "document.querySelector('#settings-kb-scope').value === 'global' && "
              "!document.querySelector('#settings-kb-refresh').disabled && "
              "document.querySelector('#settings-kb-grants').textContent.includes('没有 global grant') && "
              f"window.smokeObservations.rpc.slice({start}).some(r => r.method==='{prefix}grant.list' && r.result) && "
              f"!window.smokeObservations.rpc.slice({start}).some(r => r.method==='{prefix}grant.grant')")
    ui.click('#settings-kb-grant-write' if write else '#settings-kb-grant-read')
    condition(ui, 'explicit user grant is confirmed',
              f"window.smokeObservations.rpc.slice({start}).some(r => r.method==='{prefix}grant.grant' && r.result) && "
              "document.querySelector('#settings-kb-status').textContent.includes('已授予全局资料') && "
              "!document.querySelector('#settings-kb-refresh').disabled")
    ui.click('#settings-kb-refresh')
    condition(ui, 'explicit refresh reads authorized global metadata',
              "document.querySelector('#settings-kb-summary').textContent.includes('global') && "
              "!document.querySelector('#settings-kb-refresh').disabled")
    if not host:
        condition(ui, 'worker reads the category created before any workspace existed',
                  f"window.smokeObservations.rpc.slice({start}).some(r => r.method==='kb.category.list' && "
                  "r.result?.categories?.some(c => c.name==='Host category from an empty workbench'))")
    ui.type('#settings-kb-category-name', category)
    ui.click('#settings-kb-category-create')
    if write:
        condition(ui, 'write-authorized workspace can create a global category',
                  f"window.smokeObservations.rpc.slice({start}).some(r => r.method==='{prefix}kb.category.create' && "
                  "r.params.scope==='global' && r.result)")
    else:
        condition(ui, 'read-only global grant rejects the write and preserves the draft',
                  "document.querySelector('#settings-kb-category-name').value === 'Global entry permission check' && "
                  f"window.smokeObservations.rpc.slice({start}).some(r => r.method==='{prefix}kb.category.create' && "
                  "r.params.scope==='global' && r.error?.data?.code==='kb_grant_denied')")


def check_session_disk_usage(ui, state_dir, wid, sid, asset_bytes, control):
    cursor, _ = ui.click_with_rpc_cursor(control)
    response = base.wait_for('selected session storage response', lambda: ui.js(
        "return window.smokeObservations.rpc.slice(arguments[0]).find(q => "
        "q.method === 'session.disk_usage' && (q.result || q.error));", cursor))
    usage = response.get('result', {})
    journal_bytes = (state_dir / 'workers' / wid / 'sessions' / sid / 'events.jsonl').stat().st_size
    expected = {'session_id': sid, 'journal_bytes': journal_bytes, 'referenced_asset_bytes': asset_bytes,
                'referenced_asset_count': int(bool(asset_bytes)), 'referenced_assets_complete': True,
                'runtime_assets_complete': True}
    base.require(response['params']['session_id'] == sid and all(usage.get(k) == v for k, v in expected.items()),
                 f'storage estimate must match the selected journal and original file: {usage} vs {expected}')
    base.require(usage['runtime_asset_count'] > 0 and usage['runtime_asset_bytes'] > 0,
                 'completed model turns must have directly stored assets')
    base.require(usage['estimated_bytes'] == journal_bytes + asset_bytes + usage['runtime_asset_bytes']
                 and 0 < usage['estimated_bytes'] < 1024 * 1024, 'sub-MiB total must include all three components')
    asset_label = '不足 1 MiB' if asset_bytes else '0 MiB'
    labels = ('估算合计 不足 1 MiB', '日志 不足 1 MiB',
              f"附件与工具成果 {asset_label}（{expected['referenced_asset_count']} 个文件）",
              f"模型与运行资产 不足 1 MiB（{usage['runtime_asset_count']} 个文件）")
    base.wait_for('visible session storage estimate', lambda: ui.js(
        "const status = document.querySelector('#session-disk-status');"
        "return status.getClientRects().length > 0 && arguments[0].every(label => status.innerText.includes(label));", labels))
    return usage


def exercise(driver, api, endpoint, token, projects, a, b, model, config, state_dir):
    ui = Browser(driver, {})
    driver.set_window_rect(x=0, y=0, width=1440, height=960)
    driver.navigate(endpoint + '/')
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.click('#workbench-add')
    condition(ui, 'directory dialog opened', "document.querySelector('#workbench-directory-dialog')?.open")
    ui.click('#workbench-directory-cancel')
    condition(ui, 'dialog closed and focus restored',
              "!document.querySelector('#workbench-directory-dialog').open && document.activeElement.id==='workbench-add'")
    base.require(workspaces(api) == [], 'cancel must not register anything')
    assert_no_flat_sessions(ui)
    base.require(ui.js("return !document.querySelector('#workbench-list button[data-workspace-new-session]')"),
                 'empty workbench must not expose a create-session action')
    api.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'unscoped'}, denied=True)
    api.rpc('workbench.add', {'directory': str(projects.parent / 'elsewhere')}, denied=True)
    api.rpc('workbench.add', {'directory': str(projects / 'escape')}, denied=True)

    empty_route = route(ui)
    set_global_team_default(ui, api, False, True)
    condition(ui, 'empty workspace settings use only host RPCs and CAS save', """(() => {
      const settings = window.smokeObservations.rpc.filter(row => row.method.includes('.settings.'));
      const gets = settings.filter(row => row.method === 'workbench.settings.get');
      const saves = settings.filter(row => row.method === 'workbench.settings.save');
      const [get] = gets, [save] = saves;
      return settings.length >= 2 && settings.every(row => row.method.startsWith('workbench.')) &&
        gets.length === 1 && saves.length === 1 &&
        get.result.team_enabled_by_default === false && get.result.ai_approval === false &&
        save.params.expected_revision === get.result.revision && save.result.team_enabled_by_default === true &&
        save.result.ai_approval === false;
    })()""")
    base.require(not workspaces(api) and route(ui) == empty_route,
                 'global settings must work before any workspace is registered')
    ui.menu_click('#settings-btn')
    check_global_kb_entry(ui, write=True, host=True)
    ui.click('#settings-close')
    base.require(not workspaces(api) and route(ui) == empty_route,
                 'using the shared library must not create a workspace')
    choose_project(ui, projects, a)
    base.wait_for('workspace A registered', lambda: len(workspaces(api)) == 1)
    aid = workspaces(api)[0]['id']
    branch(ui, aid)
    base.require(route(ui) == empty_route and api.sessions(aid) == [],
                 'the top-level plus must leave the active route alone and create zero sessions')
    assert_sessions_in_branch(ui, aid, [])
    wa = api.rpc('workspace.get', workspace=aid)['workspace']
    a_session = new_session(ui, api, aid, expect_timestamped_title=True)
    assert_sessions_in_branch(ui, aid, [a_session])
    base.require(route(ui) == (aid, a_session), 'deep link must carry both IDs')
    browse_project(ui, projects, b)
    temporary = projects.parent / 'elsewhere' / 'project-temporary'
    base.require(b.is_dir() and not temporary.exists(), 'fixture rename must use only its own directories')
    b.rename(temporary)
    try:
        ui.click('#workbench-directory-confirm')
        condition(ui, 'failed directory reports error without switching',
                  "document.querySelector('#workbench-directory-status').classList.contains('is-error')")
        observe_scope(ui, aid, a_session)
        base.require(len(workspaces(api)) == 1,
                     'failed directory selection must not pollute the registry or view')
    finally:
        temporary.rename(b)
    ui.click('#workbench-directory-cancel')
    browse_project(ui, projects, b)
    original_config = config.read_bytes()
    config.write_bytes(b'invalid fixture config [')
    try:
        ui.click('#workbench-directory-confirm')
        condition(ui, 'worker failure leaves current workspace intact',
                  "document.querySelector('#workbench-directory-status').classList.contains('is-error')")
        observe_scope(ui, aid, a_session)
        pending_b = next(row for row in workspaces(api) if row['path'] == str(b))
        base.require(pending_b['status'] == 'failed', 'failed worker must remain retryable under same ID')
    finally:
        config.write_bytes(original_config)
    ui.click('#workbench-directory-cancel')
    ui.type('#composer-input', 'synthetic A task')
    ui.click('#send-btn')
    if not model.started.wait(12):
        state = api.rpc('session.state', {'session_id': a_session}, aid)
        safe_runs = [(run.get('status'), run.get('reason'), run.get('requests')) for run in state.get('runs', [])]
        safe_events = api.rpc('session.events', {'session_id': a_session}, aid).get('events', [])
        failures = [(event.get('type'), (event.get('payload') or {}).get('http_status')) for event in safe_events]
        raise base.Failure(f'A model request missing; runs={safe_runs}, events={failures}, fixture={model.rejections}')
    condition(ui, 'A preview arrived on scoped socket',
              "document.querySelector('#preview-text').textContent.includes('A reply in progress')")
    ui.type('#composer-input', 'A isolated draft')

    choose_project(ui, projects, b)
    rows = {row['path']: row for row in workspaces(api)}
    bid = rows[str(b)]['id']
    branch(ui, bid)
    base.require(str(UUID(aid)) == aid and str(UUID(bid)) == bid and aid != bid and bid == pending_b['id']
                 and rows[str(a)]['name'] == rows[str(b)]['name'] == a.name and api.sessions(bid) == [],
                 'equal display names must keep distinct UUIDs; B retry must reuse its empty workspace')
    base.require(route(ui) == (aid, a_session), 'top-level add B must not leave the selected A session')
    branch(ui, aid)
    branch(ui, bid)
    assert_sessions_in_branch(ui, aid, [a_session])
    assert_sessions_in_branch(ui, bid, [])
    base.require(route(ui) == (aid, a_session), 'loading the B list must not change the A chat')
    wb = api.rpc('workspace.get', workspace=bid)['workspace']
    base.require(wb['workspace_id'] != wa['workspace_id'] and wa['workspace_dir'] == str(a)
                 and wb['workspace_dir'] == str(b), 'each worker must bind its own durable identity and tool root')
    b_session = new_session(ui, api, bid)
    for wid, sid in [(aid, a_session), (bid, b_session)]:
        base.require(api.rpc('team.get', {'session_id': sid}, wid)['enabled'] is True,
                     'new sessions in both workspaces inherit the host team default')
    base.require(api.rpc('session.state', {'session_id': a_session}, aid).get('active_run_id'),
                 'opening a session in B must not stop the running A turn')
    set_global_team_default(ui, api, True, False, b)
    host_revision = api.rpc('workbench.settings.get')['revision']
    open_global_team_default(ui, False, b, revision=host_revision)
    check_global_kb_entry(ui, write=True)
    ui.click('#settings-close')
    base.require(api.rpc('team.get', {'session_id': b_session}, bid)['enabled'] is True,
                 'changing the host default must not change an existing session')
    api.rpc('session.get', {'session_id': a_session}, bid, denied=True)
    api.rpc('approval.list', {'session_id': a_session}, bid, denied=True)
    api.rpc('session.events', {'session_id': a_session}, str(uuid4()), denied=True)
    base.require(ui.js("return !document.body.textContent.includes('A reply in progress') && "
                       "document.querySelector('#composer-input').value !== 'A isolated draft'"),
                 'B must not present A preview or draft')
    model.release.set()
    branch(ui, aid)
    branch(ui, bid)
    assert_sessions_in_branch(ui, aid, [a_session])
    assert_sessions_in_branch(ui, bid, [b_session])
    assert_no_flat_sessions(ui)
    # Let the existing file.read produce one stored artifact in B.
    scope_file = b / 'scope.txt'
    scope_file.write_bytes(b'B_FILE_SENTINEL\n' * 2048)
    ui.type('#composer-input', 'synthetic read scope')
    ui.click('#send-btn')
    condition(ui, 'B tool reads only its own root',
              "document.querySelector('#transcript-list').textContent.includes('B_ROOT_CONFIRMED')")
    base.require(a_session != b_session and len(api.sessions(aid)) == len(api.sessions(bid)) == 1,
                 'the two session lists must not be joined')
    disk_calls = "window.smokeObservations.rpc.filter(q => q.method === 'session.disk_usage')"
    base.require(ui.js("return window.smokeObservations.rpc.some(q => q.method === 'session.submit') && "
                       + disk_calls + ".length === 0;"), 'ordinary work must leave disk totals unread')
    ui.panel('#management-panel')
    source_bytes = scope_file.stat().st_size
    check_session_disk_usage(ui, state_dir, bid, b_session, source_bytes, '#session-disk-usage > summary')
    b_usage = check_session_disk_usage(ui, state_dir, bid, b_session, source_bytes, '#session-disk-refresh')
    base.require(ui.js('return ' + disk_calls + '.map(q => q.params.session_id);') == [b_session, b_session],
                 'opening and refreshing must make one request apiece for B')
    click_session(ui, aid, a_session)
    condition(ui, 'A draft restored', "document.querySelector('#composer-input').value === 'A isolated draft'")
    condition(ui, 'A final reply persisted and restored',
              "document.querySelector('#transcript-list').textContent.includes('A_FINISHED')")
    ui.panel('#management-panel')
    condition(ui, 'switch clears prior storage estimate', "!document.querySelector('#session-disk-usage').open && "
              "document.querySelector('#session-disk-status').textContent === ''")
    # Changing workers can navigate to a fresh document.
    if not ui.js('return !!window.smokeObservations;'):
        observe(ui)
    a_usage = check_session_disk_usage(ui, state_dir, aid, a_session, 0, '#session-disk-usage > summary')
    print(f"PASS: Firefox disk usage matched A and B journals ({a_usage['journal_bytes']}, {b_usage['journal_bytes']} B)"
          f", B's {source_bytes} B file.read artifact and direct runtime assets "
          f"({a_usage['runtime_asset_bytes']}, {b_usage['runtime_asset_bytes']} B)", flush=True)
    ui.close_inspector()
    open_global_team_default(ui, False, a, revision=host_revision)
    check_global_kb_entry(ui, write=False)
    ui.click('#settings-close')
    member = api.rpc('team.member.create', {'session_id': a_session, 'name': 'Native link',
                                            'context': 'Read-only observation fixture.'}, aid)['id']
    api.rpc('team.member.observe', {'session_id': b_session, 'member_id': member}, bid, denied=True)
    ui.panel('#session-team-panel')
    entry = f'.team-member-observe[data-member-id="{member}"]'
    condition(ui, 'A exposes its registered member', f'!!document.querySelector({json.dumps(entry)})')
    ui.click(entry)
    member_hash = f'#workspace={aid}&session={a_session}&member={member}'
    condition(ui, 'opening a member writes its scoped link', 'location.hash === ' + json.dumps(member_hash))
    reload_session_document(ui)
    condition(ui, 'workspace member link reloads the same read-only view and parent draft',
              'location.hash === ' + json.dumps(member_hash)
              + " && !!document.querySelector('#team-member-observer[open]')"
              + " && document.querySelector('#team-observer-member').value === " + json.dumps(member)
              + " && document.querySelector('#team-observer-status').textContent.includes('最新一页')"
              + " && document.querySelector('#composer-input').value === 'A isolated draft'")
    ui.click('#team-observer-close')
    ui.click('#inspector-close')
    ui.click(workspace_row(aid) + ' button[data-workspace-manage]')
    base.wait_for('current branch management opens for A', lambda: ui.js(
        "return document.querySelector('#workbench-management-dialog')?.open && "
        "document.querySelector('#workspace-lifecycle-id')?.textContent === arguments[0];", wa['workspace_id']))
    base.require(route(ui) == (aid, a_session), 'managing the current workspace must not change its selected session')
    ui.click('#workbench-management-close')
    ui.click(workspace_row(bid) + ' button[data-workspace-manage]')
    observe_scope(ui, bid, b_session)
    base.wait_for('management for a previously visited workspace opens for B', lambda: ui.js(
        "return document.querySelector('#workbench-management-dialog')?.open && "
        "document.querySelector('#workspace-lifecycle-id')?.textContent === arguments[0];", wb['workspace_id']))
    ui.click('#workspace-lifecycle-kb')
    condition(ui, 'B management opens its workspace knowledge base',
              "document.querySelector('#settings-dialog').open && !document.querySelector('#settings-panel-kb').hidden"
              " && document.querySelector('#settings-kb-scope').value === 'workspace' && !document.querySelector('#settings-kb-refresh').disabled")
    base.require(route(ui) == (bid, b_session), 'reading B knowledge must preserve the selected workspace and session')
    ui.click('#settings-close')
    ui.click('#workbench-management-close')
    click_session(ui, aid, a_session)
    condition(ui, 'A draft survives opening another branch management',
              "document.querySelector('#composer-input').value === 'A isolated draft'")
    base.require(len(workspaces(api)) == 2, 'switching views must not create workspaces')
    first = driver.current_window_handle
    peer_url = f'{endpoint}/#workspace={bid}&session={b_session}'
    driver.execute_script("window.open(arguments[0], '_blank', 'noopener');", script_args=[peer_url])
    base.wait_for('second independent workbench tab', lambda: len(driver.window_handles) == 2)
    second = next(handle for handle in driver.window_handles if handle != first)
    driver.switch_to_window(second)
    observe_scope(ui, bid, b_session)
    condition(ui, 'B opens its own transcript in peer tab',
              "document.querySelector('#transcript-list').textContent.includes('B_ROOT_CONFIRMED')")
    ui.js("location.hash='workspace='+arguments[0]+'&session='+arguments[1];return true;", bid, a_session)
    condition(ui, 'cross-workspace session link gives visible error',
              "document.querySelector('#chat-status').textContent.includes('无法打开会话链接') || "
              "document.querySelector('#workbench-status').classList.contains('is-error')")
    observe_scope(ui, bid, b_session)
    driver.close()
    driver.switch_to_window(first)
    observe_scope(ui, aid, a_session)

    peer_reload = reload_workbench_session(ui, api, model, (aid, a_session), (bid, b_session))
    if ui.js("return document.querySelector('#inspector-toggle').getAttribute('aria-expanded') !== 'true'"):
        ui.click('#inspector-toggle')
    manage = '[data-panel-target=management-panel]'
    if not ui.js("return !!document.querySelector(arguments[0])?.getClientRects().length;", manage):
        ui.click('#inspector-more')
    ui.click(manage)
    from marionette_driver.by import By
    title_input = '#manage-session-title'
    driver.find_element(By.CSS_SELECTOR, title_input).clear()
    ui.type(title_input, '人工核对标题')
    ui.click(title_input + ' + button[type=submit]')
    condition(ui, 'operator rename commits',
              "document.querySelector('#manage-title-status').textContent.includes('已保存会话标题')")
    edited = api.rpc('session.state', {'session_id': a_session}, aid)['session']['title']
    base.require(edited == '人工核对标题', 'the edited title must be durable and scoped to A')
    row = '[data-session-id=' + json.dumps(a_session) + ']'
    condition(ui, 'edited title is visible on both chat and workspace session row',
              "document.querySelector('#chat-title').textContent === '人工核对标题' && "
              f"document.querySelector({json.dumps(row)})?.textContent.includes('人工核对标题')")
    renamed_reload = reload_workbench_session(ui, api, model, (aid, a_session), (bid, b_session))
    base.require(renamed_reload == peer_reload,
                 'renaming the selected session changed its transcript, stamps or peer workspace')
    base.require(ui.js("return !document.querySelector('#settings-workspace-dir, #workspace-dir-input, #workspace-settings-form') && "
                       "!Array.from(document.querySelectorAll('button')).some(b=>b.textContent.includes('下次启动目录'));"),
                 'legacy settings and top bar must not allow directory selection')
    base.require(api.rpc('workbench.add', {'directory': str(a)})['workspace']['id'] == aid and
                 len(workspaces(api)) == 2, 'same directory must reopen the same workspace')
    exported = api.rpc('session.export', {'session_id': a_session, 'operation_id': str(uuid4()),
                                         'redaction': 'metadata_only'}, aid)
    asset = {'session_id': a_session, 'export_id': exported['export_id'], 'reference': exported['archive'],
             'offset': 0, 'limit': 64}
    base.require(api.rpc('session.asset', asset, aid)['data_base64'], 'owner can download archive data')
    api.rpc('session.asset', asset, bid, denied=True)
    wb = api.rpc('workspace.get', workspace=bid)['workspace']
    api.rpc('workspace.archive', {'workspace_id': wb['workspace_id'], 'expected_revision': wb['revision'],
                                  'operation_id': str(uuid4()), 'confirm': True}, bid)
    api.rpc('workbench.add', {'directory': str(b)}, denied=True)
    api.rpc('workbench.open', {'workspace_id': bid})
    base.require(len(api.sessions(bid)) == 1, 'archived workbench preserves session history')
    api.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'archived'}, bid, denied=True)
    archived = api.rpc('workspace.get', workspace=bid)['workspace']
    api.rpc('workspace.restore', {'workspace_id': archived['workspace_id'], 'expected_revision': archived['revision'],
                                  'operation_id': str(uuid4()), 'confirm': True}, bid)
    return {aid: a_session, bid: b_session}


def assert_native_inventory(api, inventory):
    rows = {row['id']: row for row in workspaces(api)}
    base.require(set(rows) == set(inventory), 'Core restart must preserve exactly the registered workspace IDs')
    for wid, info in inventory.items():
        base.require(rows[wid]['path'] == str(info['path']), 'workspace path changed across restart')
        opened = api.rpc('workbench.open', {'workspace_id': wid})['workspace']
        workspace = api.rpc('workspace.get', workspace=wid)['workspace']
        base.require(opened['id'] == wid and workspace['workspace_id'] == info['core_id']
                     and workspace['workspace_dir'] == str(info['path']), 'worker identity must remain bound to its original directory')
        sessions = api.sessions(wid)
        base.require([(row['id'], row['title']) for row in sessions] == [(info['session'], info['title'])],
                     'registered Core must reopen only its own persistent session')


def submit(api, wid, sid, text):
    return api.rpc('session.submit', {'session_id': sid, 'operation_id': str(uuid4()), 'text': text}, wid)


def expect_transcript(api, wid, sid, marker):
    def contains():
        result = api.rpc('session.transcript', {'session_id': sid}, wid)
        return marker in json.dumps(result, ensure_ascii=False)
    base.wait_for(f'Core-native transcript contains {marker}', contains, seconds=16)


def exercise_native(socket_path, pid, projects, extra_root, a, b):
    inventory = {}
    with NativeApi(socket_path, pid) as api:
        base.require(workspaces(api) == [], 'headless Core should start with an empty workspace registry')
        visible = {row['path'] for row in api.rpc('workbench.browse')['directories']}
        base.require(visible == {str(projects), str(extra_root)}, 'Core must expose only its configured allowed roots')
        api.rpc('workbench.add', {'directory': str(projects / 'escape')}, denied=True)
        api.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'no scope'}, denied=True)
        for path, title, marker in ((a, 'Native session A', 'A_ROOT_CONFIRMED'), (b, 'Native session B', 'B_ROOT_CONFIRMED')):
            wid = api.rpc('workbench.add', {'directory': str(path)})['workspace']['id']
            base.require(str(UUID(wid)) == wid and wid not in inventory and api.sessions(wid) == [],
                         'Core must register an empty workspace with its own UUID')
            base.require(api.rpc('workbench.add', {'directory': str(path)})['workspace']['id'] == wid,
                         'Core must deduplicate the same active directory')
            core_workspace = api.rpc('workspace.get', workspace=wid)['workspace']
            base.require(core_workspace['workspace_dir'] == str(path) and core_workspace['workspace_id'] == wid,
                         'new workspaces must use one authoritative UUID bound to the requested project root')
            session = api.rpc('session.create', {'operation_id': str(uuid4()), 'title': title}, wid)
            base.require(session.get('workspace_id') == wid, 'Core must persist the creating workspace UUID on the session')
            inventory[wid] = {'path': path, 'core_id': core_workspace['workspace_id'], 'session': session['id'],
                              'title': title, 'marker': marker}
        (aid, wa), (bid, wb) = inventory.items()
        api.rpc('workbench.list', workspace=aid, denied=True)
        api.rpc('session.get', {'session_id': wa['session']}, bid, denied=True)
        api.rpc('session.get', {'session_id': wb['session']}, aid, denied=True)
        api.rpc('session.list', workspace=str(uuid4()), denied=True)
        base.require(wa['session'] != wb['session'] and wa['core_id'] != wb['core_id'],
                     'two workers must keep distinct durable workspace and session identities')
        with NativeApi(socket_path, pid) as a_events, NativeApi(socket_path, pid) as b_events:
            a_events.subscribe(aid)
            b_events.subscribe(bid)
            submit(api, aid, wa['session'], 'synthetic read A scope')
            submit(api, bid, wb['session'], 'synthetic read scope')
            for wid, info, watcher in ((aid, wa, a_events), (bid, wb, b_events)):
                watcher.wait_event(lambda scope, event: scope == wid and event.get('method') == 'session.event'
                                   and event.get('params', {}).get('session_id') == info['session'])
                expect_transcript(api, wid, info['session'], info['marker'])
                watcher.rpc('session.get', {'session_id': info['session']}, wid)
                base.require(all(event.get('params', {}).get('session_id', info['session']) == info['session']
                                 for _, event in watcher.events), 'native stream received another workspace session event')
        assert_native_inventory(api, inventory)
    return inventory


def see_native_workspaces(driver, endpoint, token, inventory):
    ui = Browser(driver, {})
    driver.set_window_rect(x=0, y=0, width=1440, height=960)
    driver.navigate(endpoint + '/')
    if ui.js("return !document.querySelector('#login-view').hidden;"):
        ui.type('#token-input', token)
        ui.click('#login-btn')
    condition(ui, 'browser attached to Core workspaces', "!document.querySelector('#workbench-managed').hidden")
    assert_no_flat_sessions(ui)
    base.require(ui.js("return document.querySelectorAll('#workbench-list li[data-workspace-id]').length;") == len(inventory),
                 'browser must show exactly the Core registry, not a new registry')
    for wid, info in inventory.items():
        branch(ui, wid)
        assert_sessions_in_branch(ui, wid, [info['session']])
        click_session(ui, wid, info['session'])
        base.wait_for('Core-native session title and transcript rendered', lambda: ui.js(
            "return document.querySelector('#chat-title').textContent === arguments[0] && "
            "document.querySelector('#transcript-list').textContent.includes(arguments[1]);", info['title'], info['marker']))


class OwnedManagedCore(base.OwnedProcess):
    def read_output(self):
        # The ordinary Core reports an embedded ingress readiness line rather than
        # WebUI's endpoint= line. Keep only the synthetic loopback address.
        import re
        try:
            for raw in self.process.stdout:
                match = re.search(rb'WebUI ready at (http://127\.0\.0\.1:[1-9][0-9]*)', raw[:8192])
                if match:
                    self.endpoint = match.group(1).decode('ascii')
        except (OSError, ValueError):
            pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--core', type=Path,
                        default=base.ROOT / 'target/x86_64-unknown-linux-musl/debug/progressive-agent')
    parser.add_argument('--webui', type=Path)
    parser.add_argument('--firefox', type=Path, default=Path('/usr/bin/firefox'))
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--asset-sharing', action='store_true', help='exercise one-login asset sharing between two real workspace workers')
    mode.add_argument('--worker-fault', action='store_true', help='only exercise isolation and recovery after an owned worker fault')
    mode.add_argument('--headless-only', action='store_true', help='validate Native Core without WebUI or Firefox binaries')
    parser.add_argument('--fixture-root', type=Path,
                        help='create the isolated fixture under this existing directory inside the real home')
    args = parser.parse_args()
    if not sys.platform.startswith('linux'):
        parser.exit(2, 'The native workbench acceptance requires Linux. Run scripts/verify_local.py --profile portable for shared checks.\n')
    if args.worker_fault:
        from browser_smoke_workbench_worker_fault import FaultModel, WorkerPins, exercise_worker_fault
        base.require(sys.platform == 'linux' and hasattr(os, 'pidfd_open') and hasattr(signal, 'pidfd_send_signal'),
                     'worker fault mode requires Linux pidfd support')
    core = args.core.resolve(strict=True)
    if args.headless_only:
        executables = (core,)
    else:
        from marionette_driver.marionette import Marionette
        firefox = args.firefox.absolute()
        webui = (args.webui or core.with_name('webui')).resolve(strict=True)
        executables = (core, firefox, webui)
    for executable in executables:
        base.require(os.access(executable, os.X_OK), 'test binary must be executable')
    signal.signal(signal.SIGINT, base.interrupted)
    signal.signal(signal.SIGTERM, base.interrupted)
    signal.signal(signal.SIGALRM, base.interrupted)
    signal.setitimer(signal.ITIMER_REAL, base.TOTAL_DEADLINE)
    # The real account home, not the child HOME environment, is the default picker boundary.
    import pwd

    home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve(strict=True)
    fixture_root = args.fixture_root.resolve(strict=True) if args.fixture_root else home
    base.require(fixture_root.is_dir() and fixture_root.is_relative_to(home),
                 'fixture root must be a directory inside the real home')
    # Keep default Unix socket paths below sockaddr_un.sun_path even from a workspace fixture root.
    with tempfile.TemporaryDirectory(prefix='p-', dir=fixture_root) as tmp:
        root = Path(tmp)
        projects, private, profile, downloads = (root / name for name in ('projects', 'private', 'profile', 'downloads'))
        a, b = projects / 'alpha' / 'project', projects / 'beta' / 'project'
        extra_root = root / 'extra-allowed'
        for directory in (projects, private, profile, downloads, a, b, extra_root, root / 'elsewhere'):
            directory.mkdir(mode=0o700, parents=True)
        (a / 'scope.txt').write_text('A_FILE_SENTINEL', encoding='utf-8')
        (b / 'scope.txt').write_text('B_FILE_SENTINEL', encoding='utf-8')
        (projects / 'escape').symlink_to(root / 'elsewhere', target_is_directory=True)
        processes, browser_session, api, model_server = [], None, None, None
        release = threading.Event()
        worker_pins = WorkerPins() if args.worker_fault else None
        try:
            model_server = base.FixtureServer(ThreadingHTTPServer(('127.0.0.1', 0), FaultModel if args.worker_fault else Model))
            model = model_server.server
            model.key = 'fixture-' + secrets.token_hex(12)
            model.started, model.release = threading.Event(), release
            model.rejections, model.requests = [], []
            if args.worker_fault:
                model.fault_arrivals = []
                model.release_b = threading.Event()
            model_server.start()
            token = 'workbench-' + secrets.token_hex(15)
            config = private / 'base.toml'
            put_core_config(config, model.server_port, private)
            if args.asset_sharing:
                config.write_text(config.read_text().replace('profile = "open_ai"', 'profile = "open_ai"\nvision_enabled = true'), encoding='utf-8')
                python=os.environ.get('PA_DOCUMENT_TEST_PYTHON')
                if bool(python)!=bool(os.environ.get('PA_DOCUMENT_TEST_FIXTURES')):
                    raise base.Failure('set both optional document fixture paths to test original PDF and Office uploads')
                if python:
                    with config.open('a',encoding='utf-8') as output:
                        output.write('\n[tools]\ndocument_python = '+json.dumps(str(Path(python).absolute()))+'\n')
            const_env = {'PATH': base.PATH, 'HOME': str(private), 'TMPDIR': str(root)}
            core_env = {**const_env, 'PA_PROVIDER_API_KEY': model.key}
            gui_env = {**const_env, 'PA_DEBUG_UI_TOKEN': token}

            def stop_owned(instance):
                instance.stop()
                processes.remove(instance)

            def launch_core(state):
                instance = base.OwnedProcess([str(core), '--config', str(config), '--workspace-state', str(state),
                                              '--workspace-allow-root', str(projects), '--workspace-allow-root', str(extra_root),
                                              '--headless'], root, core_env, owned=processes)
                endpoint = state / 'workspaces.sock'
                base.wait_for('owned headless Core socket', lambda: check_native_endpoint(instance, endpoint))
                base.require(instance.endpoint is None, 'headless Core must not start a WebUI listener')
                return instance, endpoint

            def launch_gui(core_socket):
                instance = base.OwnedProcess([str(webui), '--workbench-connect', str(core_socket), '--port', '0'],
                                             root, gui_env, owned=processes)
                endpoint = base.wait_for('owned workbench listener', lambda: instance.ready(instance.endpoint))
                return instance, endpoint, Api(endpoint, token)

            def launch_browser():
                with socket.socket() as reserved:
                    reserved.bind(('127.0.0.1', 0))
                    port = reserved.getsockname()[1]
                base.write_profile(profile, downloads, port)
                browser = base.OwnedProcess([str(firefox), '--headless', '--no-remote', '--profile', str(profile),
                                             '--marionette'], root, {**const_env, 'MOZ_HEADLESS': '1'}, owned=processes)
                base.wait_for('owned Firefox listener', lambda: browser.ready(browser.listening_port == port))
                return browser, port

            def browser_connection(port):
                return base.MarionetteSession(Marionette(host='127.0.0.1', port=port, socket_timeout=12, startup_timeout=15))

            if args.asset_sharing:
                from browser_smoke_asset_download import exercise_asset_download
                native, native_socket = launch_core(private / 'asset-state')
                host, endpoint, api = launch_gui(native_socket)
                browser, port = launch_browser()
                browser_session = browser_connection(port)
                driver = browser_session.start(pid=browser.pid, profile=profile)
                result = exercise_asset_download(driver, api, endpoint, token, a, b, downloads, model)
                print(json.dumps(result, ensure_ascii=False, indent=2))
                return

            if args.worker_fault:
                state = private / 'fault'
                native, native_socket = launch_core(state)
                host, endpoint, api = launch_gui(native_socket)
                browser, port = launch_browser()
                browser_session = browser_connection(port)
                driver = browser_session.start(pid=browser.pid, profile=profile)
                with NativeApi(native_socket, native.pid) as native_api:
                    exercise_worker_fault(driver, api, native_api, endpoint, token, model, core, native.pid,
                                          root, state, a, b, config, worker_pins)
                return

            defaults = root / 'd'
            defaults.mkdir()
            launcher = defaults / 'l'
            launcher.mkdir()
            default_project = defaults / 'first'
            sibling_project = defaults / 'second'
            default_project.mkdir()
            sibling_project.mkdir()
            default_data = private / '.local' / 'state' / 'progressive-agent'
            default_socket = default_data / 'workspaces' / 'workspaces.sock'

            def start_default(headless):
                if headless:
                    instance = base.OwnedProcess([str(core), '--headless'], launcher, const_env, owned=processes)
                else:
                    ingress = json.dumps({'port': 0, 'bind': '127.0.0.1', 'token_env': 'PA_DEBUG_UI_TOKEN'})
                    instance = OwnedManagedCore([str(core)], launcher,
                                                {**gui_env, 'PA_INGRESS_CONFIG_JSON': ingress}, owned=processes)
                base.wait_for('default Core socket', lambda: check_native_endpoint(instance, default_socket))
                return instance

            default_native = start_default(True)
            with NativeApi(default_socket, default_native.pid) as client:
                base.require(not workspaces(client) and not (default_data / 'storage.sqlite3').exists(),
                             'a fresh no-config start must not bind its cwd or create a standalone database')
                client.rpc('workbench.browse', {})
                base.require(not workspaces(client), 'browsing cannot register a directory implicitly')
                first = client.rpc('workbench.add', {'directory': str(default_project)})['workspace']
                base.require(first['path'] == str(default_project) and not first.get('default'),
                             'the first workspace requires explicit registration')
                did = first['id']
                client.rpc('workbench.open', {'workspace_id': did})
                runtime = client.rpc('harness.settings.get', workspace=did)['effective']['runtime']
                base.require(runtime['context_budget_tokens'] is None,
                             'no-config Core must leave the optional operator cap unset')
                old_session = client.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'Default session'}, did)
                dsid = old_session['id']
                client.rpc('workbench.add', {'directory': str(default_data)}, denied=True)
                sibling = client.rpc('workbench.add', {'directory': str(sibling_project)})['workspace']
                base.require(sibling['id'] != did, 'no-config setup must be able to add a sibling project')
                sid2 = client.rpc('session.create', {'operation_id': str(uuid4()), 'title': 'Sibling session'}, sibling['id'])['id']
                client.rpc('session.get', {'session_id': dsid}, sibling['id'], denied=True)
            stop_owned(default_native)
            default_native = start_default(True)
            default_inventory = {
                did: {'path': default_project, 'session': dsid, 'title': 'Default session'},
                sibling['id']: {'path': sibling_project, 'session': sid2, 'title': 'Sibling session'},
            }
            with NativeApi(default_socket, default_native.pid) as client:
                base.require({row['id'] for row in workspaces(client)} == set(default_inventory),
                             'explicitly registered workspaces must retain UUIDs after restart')
                for wid, row in default_inventory.items():
                    client.rpc('workbench.open', {'workspace_id': wid})
                    base.require([s['id'] for s in client.sessions(wid)] == [row['session']],
                                 'no-config restart must preserve session assignment')
            stop_owned(default_native)
            print('PASS: no-config Core starts empty and reopens both explicitly added workspaces', flush=True)

            native_state = private / 'native'
            native, native_socket = launch_core(native_state)
            inventory = exercise_native(native_socket, native.pid, projects, extra_root, a, b)
            original_pid = native.pid
            stop_owned(native)
            native, native_socket = launch_core(native_state)
            base.require(native.pid != original_pid, 'headless persistence must be checked after a Core restart')
            with NativeApi(native_socket, native.pid) as native_api:
                assert_native_inventory(native_api, inventory)
            cli_request = {'jsonrpc': '2.0', 'id': 1, 'method': 'workbench.request',
                           'params': {'request': {'jsonrpc': '2.0', 'id': 2, 'method': 'workbench.list', 'params': {}}}}
            cli = subprocess.run([str(core), '--workspace-rpc', str(native_socket)],
                                 input=json.dumps(cli_request) + '\n', text=True, capture_output=True, env=const_env,
                                 timeout=8, check=True)
            cli_rows = json.loads(cli.stdout)['result']['result']['workspaces']
            base.require({row['id'] for row in cli_rows} == set(inventory), 'native Core CLI must reach the same registry')
            print('PASS: headless Core socket and CLI, workspace/session persistence, native scope and tools', flush=True)
            if args.headless_only:
                return

            host, endpoint, api = launch_gui(native_socket)
            browser, port = launch_browser()
            browser_session = browser_connection(port)
            driver = browser_session.start(pid=browser.pid, profile=profile)
            default_managed = start_default(False)
            default_http = base.wait_for('ordinary no-config WebUI', lambda: default_managed.ready(default_managed.endpoint))
            driver.navigate(default_http + '/')
            view = Browser(driver, {})
            view.type('#token-input', token)
            view.click('#login-btn')
            for wid, record in default_inventory.items():
                branch(view, wid)
                assert_sessions_in_branch(view, wid, [record['session']])
            driver.navigate(f'{default_http}/#workspace={did}&session={dsid}')
            observe_scope(view, did, dsid)
            stop_owned(default_managed)
            print('PASS: normal no-config startup restores the manually registered tree and scoped links', flush=True)

            local_parent = root / 'o'
            local_project, local_sibling, local_config, local_socket = put_local_overlay_fixture(local_parent, webui, model)
            # Deliberately omit PA_PROVIDER_API_KEY and other provider inputs.
            # The default data directory is the fixture's only Provider source.
            local_core = OwnedManagedCore([str(core), '--config', 'config/local.toml'],
                                          local_project, gui_env, owned=processes)
            base.require(local_config.is_file(), 'the local layout must have a project-relative TOML')
            base.wait_for('local-layout Core socket', lambda: check_native_endpoint(local_core, local_socket))
            local_endpoint = base.wait_for('local-layout Core-managed Firefox endpoint', lambda: local_core.ready(local_core.endpoint))
            local_api = Api(local_endpoint, token)
            exercise_local_overlay(driver, local_api, local_endpoint, token, home, local_project, local_sibling)
            local_api.post('/api/logout', {})
            stop_owned(local_core)
            print('PASS: config/local.toml default and sibling share saved Provider, selectable model and file key', flush=True)

            see_native_workspaces(driver, endpoint, token, inventory)
            with NativeApi(native_socket, native.pid) as native_api:
                aid, info = next(iter(inventory.items()))
                sid = info['session']
                submit(native_api, aid, sid, 'synthetic A task')
                base.require(model.started.wait(12), 'headless turn must be active before shutting down only the GUI')
                active = native_api.rpc('session.state', {'session_id': sid}, aid)['active_run_id']
                api.post('/api/logout', {})
                api = None
                stop_owned(host)
                with NativeApi(native_socket, native.pid) as attached:
                    base.require(active and attached.rpc('session.state', {'session_id': sid}, aid)['active_run_id'] == active,
                                 'losing the GUI must not terminate the Core or interrupt a running turn')
                model.release.set()
                expect_transcript(native_api, aid, sid, 'A_FINISHED')
            print('PASS: Firefox sees the same headless Core data, and GUI detach does not stop the Core', flush=True)

            # Standard configured startup (no special WebUI command or headless
            # flag) must attach its managed ingress to the same persisted Core.
            stop_owned(native)
            transport = 'transport = "loopback"\n' if os.environ.get('PA_SMOKE_INGRESS_LOOPBACK') == '1' else ''
            with config.open('a', encoding='utf-8') as out:
                out.write(f'\n[workspaces]\ndata_dir = {json.dumps(str(native_state))}\n'
                          f'allowed_roots = {json.dumps([str(projects), str(extra_root)])}\n'
                          f'[ingress]\ncommand = {json.dumps(str(webui))}\n{transport}'
                          '[ingress.config]\nport = 0\nbind = "127.0.0.1"\ntoken_env = "PA_DEBUG_UI_TOKEN"\n')
            managed = OwnedManagedCore([str(core), '--config', str(config)], root,
                                       {**core_env, **gui_env}, owned=processes)
            base.wait_for('configured Core socket', lambda: check_native_endpoint(managed, native_socket))
            endpoint = base.wait_for('configured Core-managed WebUI listener', lambda: managed.ready(managed.endpoint))
            with NativeApi(native_socket, managed.pid) as native_api:
                assert_native_inventory(native_api, inventory)
            see_native_workspaces(driver, endpoint, token, inventory)
            stop_owned(managed)
            print('PASS: ordinary configured Core starts managed WebUI against the same workspaces', flush=True)

            # A different state exercises adding both workspaces in Firefox,
            # including failed worker start, retry, subscriptions and archive.
            put_core_config(config, model.server_port, private)
            model.started.clear()
            model.release.clear()
            fresh, fresh_socket = launch_core(private / 'fresh')
            host, endpoint, api = launch_gui(fresh_socket)
            owned_sessions = exercise(driver, api, endpoint, token, projects, a, b, model, config, fresh_socket.parent)
            with NativeApi(fresh_socket, fresh.pid) as native_api:
                base.require({row['id'] for row in workspaces(native_api)} == set(owned_sessions),
                             'workspaces added in Firefox must be registered by the Core')
                for wid, sid in owned_sessions.items():
                    base.require([row['id'] for row in native_api.sessions(wid)] == [sid],
                                 'a Firefox-created session must appear in the same scoped headless API')
            print('PASS: Firefox empty workspace tree, row-plus sessions, retries, tool scope and archive')
        finally:
            previous_handlers = base.begin_smoke_cleanup()
            try:
                release.set()
                if args.worker_fault and model_server is not None:
                    model_server.server.release_b.set()
                if api:
                    with contextlib.suppress(Exception):
                        api.post('/api/logout', {})
                if browser_session is not None:
                    with contextlib.suppress(Exception):
                        browser_session.close()
                try:
                    cleanup_errors = base.stop_owned_processes(processes)
                finally:
                    try:
                        if worker_pins is not None:
                            worker_pins.close()
                    finally:
                        model_errors = model_server.close(join_timeout=3) if model_server is not None else []
                if model_errors:
                    diagnostic = 'workbench model fixture cleanup failed: ' + ', '.join(model_errors)
                    if sys.exc_info()[0] is None and not cleanup_errors:
                        raise base.Failure(diagnostic)
                    print(diagnostic, file=sys.stderr)
                base.require(not cleanup_errors, 'workbench owned process cleanup failed')
            finally:
                for sig, handler in previous_handlers.items():
                    signal.signal(sig, handler)


if __name__ == '__main__':
    main()
