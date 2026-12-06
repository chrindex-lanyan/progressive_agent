"""Opt-in fault journey for two owned, real workbench workers (Linux only)."""

from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from threading import Event
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import select
import signal
import stat
from typing import Protocol
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener
from uuid import UUID, uuid4

import browser_smoke as base
from browser_smoke_api import Api
from browser_smoke_browser import Browser
from browser_smoke_workbench import NativeApi, click_session, condition, submit, workspaces

PROMPTS = {'A': 'synthetic worker fault A', 'B': 'synthetic worker fault B'}
B_REPLY = 'WORKER_B_FINISHED'


class ModelGates(Protocol):
    fault_arrivals: list[str | None]
    release_b: Event


class FaultModel(BaseHTTPRequestHandler):
    """Each synthetic POST waits independently; neither response times out into success."""

    def log_message(self, *_: object) -> None:
        pass

    def do_POST(self) -> None:
        name = None
        size = int(self.headers.get('Content-Length', '0'))
        if (self.path == '/chat/completions' and self.headers.get('Authorization') == 'Bearer ' + self.server.key
                and 0 < size < 512 * 1024):
            body = json.loads(self.rfile.read(size))
            messages = body.get('messages', [])
            if body.get('model') == 'fixture' and messages and messages[-1].get('role') == 'user':
                content = json.dumps(messages[-1].get('content'))
                matches = [key for key, prompt in PROMPTS.items() if prompt in content]
                if len(matches) == 1:
                    name = matches[0]
        # Count every inbound POST, before streaming, including invalid/replayed requests.
        self.server.fault_arrivals.append(name)
        if name is None:
            self.send_error(HTTPStatus.UNPROCESSABLE_ENTITY)
            return
        try:
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.chunk(name, {'role': 'assistant', 'content': f'worker {name} preview '})
            release = self.server.release if name == 'A' else self.server.release_b
            if not release.wait(28):
                self.server.fault_arrivals.append(f'{name} fixture wait expired')
                return
            # A is released only in cleanup and never gets a final model response.
            if name == 'B':
                self.chunk(name, {'content': B_REPLY})
                self.chunk(name, {}, 'stop')
                self.wfile.write(b'data: [DONE]\n\n')
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass  # Expected for a killed worker or fixture teardown.

    def chunk(self, name: str, delta: dict, finish: str | None = None) -> None:
        chunk = {'id': f'worker-fault-{name}', 'object': 'chat.completion.chunk', 'model': 'fixture',
                 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        self.wfile.write(('data: ' + json.dumps(chunk) + '\n\n').encode())
        self.wfile.flush()


@dataclass(frozen=True)
class ProcessIdentity:
    pid: int
    parent: int
    start: int
    uids: tuple[int, ...]
    exe: Path
    exe_file: tuple[int, int]
    cwd: Path
    argv: tuple[str, ...]


def read_identity(pid: int) -> ProcessIdentity:
    proc = Path('/proc') / str(pid)

    def stamp() -> tuple[int, int]:
        # /proc/stat comm is parenthesized and can contain spaces or ')'.
        raw = (proc / 'stat').read_bytes()
        prefix, separator, rest = raw.rpartition(b') ')
        base.require(separator and prefix.startswith(f'{pid} ('.encode()), 'invalid process stat')
        fields = rest.split()
        return int(fields[1]), int(fields[19])  # stat fields 4 (ppid) and 22 (starttime)

    parent, start = stamp()
    uid_line, = [line for line in (proc / 'status').read_text().splitlines() if line.startswith('Uid:')]
    uids = tuple(map(int, uid_line.split()[1:]))
    exe = proc / 'exe'
    executable = exe.readlink()
    info = exe.stat()
    cwd = (proc / 'cwd').readlink()
    cmd = (proc / 'cmdline').read_bytes()
    base.require(cmd.endswith(b'\0') and stamp() == (parent, start), 'process identity changed during procfs read')
    return ProcessIdentity(pid, parent, start, uids, executable, (info.st_dev, info.st_ino), cwd,
                           tuple(os.fsdecode(arg) for arg in cmd[:-1].split(b'\0')))


def owned_workers(host: ProcessIdentity, core: Path, root: Path, state: Path, config: Path,
                  workspace: Path, wid: str) -> list[ProcessIdentity]:
    """Inspect only the direct children of each thread of the authenticated Core."""
    worker_data = state / 'workers' / wid
    uid = os.geteuid()
    base.require(str(UUID(wid)) == wid and os.getuid() == uid and root.is_absolute()
                 and root.resolve(strict=True) == root and root.stat().st_uid == uid
                 and stat.S_IMODE(root.stat().st_mode) == 0o700,
                 'fault requires a canonical private fixture root and UID match')
    for path in (state, config, workspace, worker_data):
        base.require(path != root and path.is_relative_to(root) and path.resolve(strict=True) == path
                     and path.stat().st_uid == uid, 'worker path escaped the owned fixture')
    exe_stat = core.stat()
    base.require(read_identity(host.pid) == host and host.parent == os.getpid() and host.uids == (uid,) * 4
                 and host.exe == core and host.exe_file == (exe_stat.st_dev, exe_stat.st_ino)
                 and host.cwd == root and host.argv == (str(core), '--config', str(config), '--workspace-state', str(state),
                    '--workspace-allow-root', str(root / 'projects'), '--workspace-allow-root', str(root / 'extra-allowed'),
                    '--headless'), 'Core PID is not the owned, configured headless fixture')
    task = Path('/proc') / str(host.pid) / 'task'
    threads = sorted(task.iterdir())
    children = {int(pid) for thread in threads for pid in (thread / 'children').read_text().split()}
    expected = (str(core), '--config', str(config), '--worker-provider-data', str(state),
                '--worker-harness-data', str(state), '--workbench-worker', str(worker_data),
                '--worker-workspace', str(workspace), '--worker-protect', str(state),
                '--worker-global-settings-dir', str(state), '--worker-workspace-id', wid)
    matches = []
    for pid in sorted(children):
        observed = read_identity(pid)
        if observed.argv != expected:
            continue
        base.require(observed.parent == host.pid and observed.start >= host.start and observed.uids == host.uids
                     and observed.exe == host.exe and observed.exe_file == host.exe_file and observed.cwd == state,
                     'fixture worker argv matched but ownership or executable identity did not')
        matches.append(observed)
    base.require(read_identity(host.pid) == host and threads == sorted(task.iterdir()),
                 'Core identity or thread membership changed during child enumeration')
    return matches


def pidfd_ready(fd: int, seconds: float = 0) -> bool:
    poll = select.poll()
    poll.register(fd, select.POLLIN)
    return bool(poll.poll(int(seconds * 1000)))


class WorkerPins:
    """Retain authenticated worker pidfds through normal fixture shutdown."""

    def __init__(self) -> None:
        self.pins: dict[ProcessIdentity, int] = {}

    def track(self, target: ProcessIdentity, current_workers: Callable[[], list[ProcessIdentity]]) -> None:
        fd = os.pidfd_open(target.pid, 0)
        try:
            base.require(not pidfd_ready(fd) and current_workers() == [target]
                         and read_identity(target.pid) == target, 'worker changed while opening its pidfd')
            self.pins[target] = fd
        except BaseException:
            os.close(fd)
            raise

    def fault(self, target: ProcessIdentity, current_workers: Callable[[], list[ProcessIdentity]]) -> None:
        fd = self.pins[target]
        base.require(not pidfd_ready(fd) and current_workers() == [target] and read_identity(target.pid) == target,
                     'worker identity changed before pidfd signal')
        signal.pidfd_send_signal(fd, signal.SIGKILL)
        base.require(pidfd_ready(fd, 5), 'A worker did not exit after pidfd signal')

    def close(self) -> None:
        failed = False
        for fd in self.pins.values():
            try:
                if not pidfd_ready(fd, 1):
                    # Host cleanup has already run; never rediscover by numeric PID.
                    try:
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    failed |= not pidfd_ready(fd, 5)
            except OSError:
                failed = True
            finally:
                os.close(fd)
        self.pins.clear()
        base.require(not failed, 'pinned worker cleanup failed')


class BrowserTrace:
    """A separate, real Firefox WebSocket; no reconnection or HTTP-backed trace."""

    def __init__(self, ui: Browser, wid: str) -> None:
        self.js = partial(
            ui.driver.execute_script, sandbox='worker-fault-trace', new_sandbox=False, script_timeout=10000,
        )
        self.js('''
          const url = new URL('/ws', location.href);
          url.protocol = 'ws:';
          url.searchParams.set('workspace_id', arguments[0]);
          const socket = new WebSocket(url);
          const frames = [], life = [];
          socket.addEventListener('open', () => life.push('open'));
          socket.addEventListener('close', () => life.push('close'));
          socket.addEventListener('error', () => life.push('error'));
          socket.addEventListener('message', event => frames.push(event.data));
          Object.defineProperty(globalThis, 'workerFaultReceipt', {value: () => ({
            state: socket.readyState, life, frames,
          })});
        ''', script_args=[wid])
        base.wait_for(
            'real B observation socket opened',
            lambda: self.js('return globalThis.workerFaultReceipt().state === WebSocket.OPEN;'),
        )

    def frames(self, sid: str) -> list[str]:
        trace = self.js('return globalThis.workerFaultReceipt();')
        base.require(trace['state'] == 1 and trace['life'] == ['open'], 'the original B WebSocket disconnected')
        for raw in trace['frames']:
            frame = json.loads(raw)
            params = frame.get('params') or {}
            base.require(frame.get('method') != 'events.lagged'
                         and params.get('session_id', sid) == sid
                         and (params.get('session') or {}).get('id', sid) == sid
                         and (params.get('event') or {}).get('session_id', sid) == sid,
                         'B WebSocket lost events or delivered a foreign session')
        return trace['frames']


def require_b_frames(trace: list[str], sid: str, run_id: str, event_type: str) -> dict | None:
    for raw in trace:
        frame = json.loads(raw)
        params = frame.get('params') or {}
        event = params.get('event') or {}
        if (frame.get('method') == 'session.event' and params.get('session_id') == sid
                and event.get('type') == event_type and event.get('payload', {}).get('run_id') == run_id):
            return event
    return None


def journal(api: Api, wid: str, sid: str) -> list[dict]:
    page = api.rpc('session.events', {'session_id': sid, 'after_seq': '0', 'limit': 100, 'window': True}, wid)
    base.require(page['has_more'] is False and all(row['session_id'] == sid for row in page['events']),
                 'expected complete, workspace-local fixture journal')
    return page['events']


def check_requests(model: ModelGates, *, waiting: bool = False) -> bool:
    arrivals = list(model.fault_arrivals)
    base.require(all(name in PROMPTS for name in arrivals) and len(set(arrivals)) == len(arrivals),
                 f'fixture saw unexpected or repeated POSTs: {arrivals}')
    if waiting and len(arrivals) < 2:
        return False
    base.require(sorted(arrivals) == ['A', 'B'], 'fixture needs exactly one inbound POST per scope')
    return True


def exercise_worker_fault(driver, api: Api, native: NativeApi, endpoint: str, token: str, model: ModelGates,
                          core: Path, host_pid: int, root: Path, state_dir: Path, a: Path, b: Path,
                          config: Path, pins: WorkerPins) -> None:
    host = read_identity(host_pid)

    def register(path: Path, name: str) -> tuple[str, str]:
        wid = native.rpc('workbench.add', {'directory': str(path)})['workspace']['id']
        worker = native.rpc('workspace.get', workspace=wid)['workspace']
        base.require((worker['workspace_id'], worker['workspace_dir']) == (wid, str(path)),
                     'workspace worker has the wrong canonical project or UUID')
        session = native.rpc('session.create', {'title': f'Worker fault {name}', 'operation_id': str(uuid4())}, wid)
        base.require(session['workspace_id'] == wid, 'fixture session must be persisted in its own workspace')
        return wid, session['id']

    def workers(wid: str, path: Path) -> list[ProcessIdentity]:
        return owned_workers(host, core, root, state_dir, config, path, wid)

    def pin_worker(wid: str, path: Path) -> list[ProcessIdentity]:
        candidates = workers(wid, path)
        base.require(len(candidates) == 1, 'expected exactly one owned direct child for workspace')
        pins.track(candidates[0], lambda: workers(wid, path))
        return candidates

    aid, asid = register(a, 'A')
    a_workers = pin_worker(aid, a)
    bid, bsid = register(b, 'B')
    b_workers = pin_worker(bid, b)
    base.require(aid != bid and asid != bsid and a_workers[0].pid != b_workers[0].pid,
                 'fixture workspaces, sessions and workers must be distinct')

    ui = Browser(driver, {})
    driver.set_window_rect(x=0, y=0, width=1440, height=960)
    driver.navigate(endpoint + '/')
    ui.type('#token-input', token)
    ui.click('#login-btn')
    click_session(ui, bid, bsid)
    trace = BrowserTrace(ui, bid)

    def validate_scope() -> None:
        base.require([row['id'] for row in api.sessions(bid)] == [bsid], 'B session inventory changed')
        api.rpc('session.get', {'session_id': asid}, bid, denied=True)
        api.rpc('session.get', {'session_id': bsid}, str(uuid4()), denied=True)
        api.rpc('session.get', {'session_id': bsid}, denied=True)

    # No ambient cookies/proxies: sample the same scoped, real ingress without login.
    req = Request(endpoint + '/rpc', data=json.dumps({'jsonrpc': '2.0', 'id': 'no-auth', 'method': 'session.get',
                  'params': {'session_id': bsid}}).encode(), headers={
                      'Content-Type': 'application/json', 'Origin': endpoint, 'X-PA-Workspace': bid})
    try:
        with build_opener(ProxyHandler({})).open(req, timeout=8):
            raise base.Failure('unauthenticated scoped RPC unexpectedly succeeded')
    except HTTPError as error:
        with error:
            base.require(error.code == 401, 'workbench ingress did not require authentication')
    validate_scope()

    submit(api, aid, asid, PROMPTS['A'])
    submit(api, bid, bsid, PROMPTS['B'])
    base.wait_for('exactly one held POST for each worker', lambda: check_requests(model, waiting=True), seconds=10)

    def session(wid: str, sid: str) -> dict:
        result = api.rpc('session.state', {'session_id': sid}, wid)
        base.require((result['session']['workspace_id'], result['session']['id']) == (wid, sid)
                     and len(result['runs']) == len(result['inputs']) == 1,
                     'session state does not describe exactly its one local turn')
        return result

    old_a, old_b = session(aid, asid), session(bid, bsid)
    arun, brun = old_a['active_run_id'], old_b['active_run_id']
    base.require(arun and brun and arun != brun and old_a['runs'][0]['id'] == arun and old_b['runs'][0]['id'] == brun
                 and old_a['runs'][0]['status'] == old_b['runs'][0]['status'] == 'active',
                 'both durable sessions must have their original distinct active runs before fault')
    a_before = journal(api, aid, asid)
    attempts = [row for row in a_before if row['type'] == 'model.request.started']
    snapshots = [row for row in a_before if row['type'] == 'request.snapshot']
    base.require(len(attempts) == len(snapshots) == 1 and attempts[0]['payload']['run_id'] == arun
                 and attempts[0]['payload']['snapshot_event_id'] == snapshots[0]['event_id'],
                 'A must have one original durable request attempt and its audit snapshot')
    base.wait_for('raw B run.started frame before fault', lambda: require_b_frames(trace.frames(bsid), bsid, brun,
                                                                                   'run.started'), seconds=6)
    before = trace.frames(bsid)
    check_requests(model)
    pins.fault(a_workers[0], lambda: workers(aid, a))

    def ejected() -> bool:
        rows = {row['id']: row for row in workspaces(api)}
        base.require(set(rows) == {aid, bid} and rows[bid]['status'] == 'ready', 'B worker stopped or registry changed')
        return rows[aid]['status'] == 'failed'

    base.wait_for('Core reports A worker ejected', ejected, seconds=6)
    status, offline = api.post('/rpc', {'jsonrpc': '2.0', 'id': 'a-ejected', 'method': 'session.state',
                                      'params': {'session_id': asid}}, aid)
    base.require(status == 200 and isinstance(offline, dict) and offline.get('id') == 'a-ejected'
                 and offline.get('error', {}).get('code') == -32012, 'ejected A did not return worker unavailable')
    # The old PID may briefly remain visible as a zombie until Core reaps it.
    base.wait_for('Core reaped the killed A child', lambda: not (Path('/proc') / str(a_workers[0].pid)).exists(), seconds=5)
    base.require(ejected() and not workers(aid, a) and workers(bid, b) == b_workers
                 and session(bid, bsid)['active_run_id'] == brun,
                 'A relaunched implicitly or B lost its original worker or active run')
    validate_scope()
    barrier = trace.frames(bsid)
    base.require(barrier[:len(before)] == before and not require_b_frames(barrier, bsid, brun, 'run.finished'),
                 'B finished before its model response was released or lost the original socket trace')
    check_requests(model)
    model.release_b.set()

    def b_finished() -> dict | None:
        frames = trace.frames(bsid)
        base.require(frames[:len(barrier)] == barrier, 'the same B WebSocket trace must retain its prefix')
        return require_b_frames(frames[len(barrier):], bsid, brun, 'run.finished')

    finished_frame = base.wait_for('raw B run.finished frame after fault and release', b_finished, seconds=10)
    base.require(finished_frame['payload']['status'] == 'completed' and finished_frame in journal(api, bid, bsid),
                 'B completion frame must match the durable HTTP journal event')
    def b_committed() -> bool:
        current = session(bid, bsid)
        base.require(current['runs'][0]['id'] == brun, 'B replaced its original run')
        return current['active_run_id'] is None and current['runs'][0]['status'] == 'completed'

    # Core emits the journal event before committing terminal run state.
    base.wait_for('B durable original run completed', b_committed, seconds=5)
    base.require(workers(bid, b) == b_workers, 'B completed on a replacement worker')
    b_transcript = json.dumps(api.rpc('session.transcript', {'session_id': bsid}, bid))
    base.require(B_REPLY in b_transcript and PROMPTS['B'] in b_transcript and PROMPTS['A'] not in b_transcript,
                 'B transcript must contain its own successful turn only')
    condition(ui, 'B chat renders its successful response only',
              f"document.querySelector('#transcript-list').textContent.includes('{B_REPLY}') && "
              f"!document.querySelector('#transcript-list').textContent.includes('{PROMPTS['A']}')")
    base.require(ejected() and not workers(aid, a), 'A must stay ejected until explicit open')

    opened = api.rpc('workbench.open', {'workspace_id': aid})['workspace']
    base.require(opened['id'] == aid and opened['path'] == str(a)
                 and [row['id'] for row in api.sessions(aid)] == [asid], 'A explicit reopen replaced its durable identity')
    reopened = pin_worker(aid, a)
    base.require(len(reopened) == 1 and reopened != a_workers, 'A explicit reopen must launch a new owned worker')
    final_a = session(aid, asid)
    run = final_a['runs'][0]
    base.require(final_a['active_run_id'] is None and final_a['inputs'][0]['id'] == old_a['inputs'][0]['id']
                 and (run['id'], run['status'], run['reason']) == (arun, 'interrupted', 'process_restart'),
                 'A recovery must retain the original input and interrupt the original run, not replay it')
    a_after = journal(api, aid, asid)
    base.require(a_after[:len(a_before)] == a_before
                 and [row for row in a_after if row['type'] == 'model.request.started'] == attempts
                 and [row for row in a_after if row['type'] == 'request.snapshot'] == snapshots
                 and [row['payload'] for row in a_after if row['type'] == 'run.interrupted'] == [
                     {'run_id': arun, 'reason': 'process_restart', 'old_owner_not_restored': True}],
                 'A recovery replaced original audit evidence, added an attempt or did not journal interruption')
    original = [row for row in a_before if row['type'] == 'user.message']
    transcript = api.rpc('session.transcript', {'session_id': asid}, aid)
    inputs = [row for row in transcript['messages'] if row['type'] == 'user.message']
    # The canonical message includes the model's input envelope. Verify the
    # original text field, bound to the same committed event and input.
    base.require(transcript['has_more'] is False and len(original) == len(inputs) == 1
                 and inputs[0]['event_id'] == original[0]['event_id']
                 and inputs[0]['input_id'] == old_a['inputs'][0]['id']
                 and inputs[0]['display_content'] == PROMPTS['A'] and inputs[0]['display_truncated'] is False
                 and all(text not in json.dumps(transcript['messages']) for text in (PROMPTS['B'], B_REPLY)),
                 'A transcript must retain only its original submitted user message')
    api.rpc('session.get', {'session_id': bsid}, aid, denied=True)
    validate_scope()
    base.require(b_finished() == finished_frame, 'B socket lost original completion evidence after A reopen')
    check_requests(model)
    print('PASS: worker-fault A=ejected_no_autostart,interrupted:process_restart '
          'B=same_worker,same_run,same_browser_ws,completed model_posts=A:1,B:1', flush=True)
