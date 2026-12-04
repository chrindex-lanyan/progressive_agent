"""Standalone Firefox blackboard smoke with an owned Core, WebUI and loopback mock."""

import json
from threading import Event
from uuid import uuid4

import browser_smoke as base
from browser_smoke_api import Api
from browser_smoke_browser import Browser

KEY = 'browser-notes'
TEXT = 'Synthetic board note\n<img src="not-loaded"> https://example.invalid/board\n'
PROMPT = 'Write a note and use the blackboard to read it back.'
ENTRY = {'key': KEY, 'text': TEXT, 'revision': 1}
FINAL = 'Synthetic blackboard check complete'
METHOD = 'session.blackboard.list'


class BlackboardFixture(base.Fixture):
    def __init__(self, key):
        super().__init__(key)
        self.panel_updated = Event()

    def reply(self, body):
        try:
            return self.blackboard_reply(body)
        except base.Failure as error:
            # Fixed assertions only: provider request bodies never go to logs.
            self.failure = str(error)
            raise

    def blackboard_reply(self, body):
        base.require(body.get('model') == 'browser-fixture' and body.get('stream') is True,
                     'unexpected model or non-stream request')
        with self.lock:
            self.count += 1
            step = self.count
        offered = {t['function']['name'] for t in body.get('tools', [])}
        base.require({'blackboard_put', 'blackboard_get'} <= offered,
                     'main request did not offer both blackboard tools')
        receipts = {m['tool_call_id']: json.loads(m['content']) for m in body['messages']
                    if m['role'] == 'tool'}

        def call(name, args):
            delta = {'role': 'assistant', 'tool_calls': [{'index': 0, 'id': name, 'type': 'function',
                      'function': {'name': name, 'arguments': json.dumps(args)}}]}
            return 1, delta, 'tool_calls'

        if step == 1:
            user = body['messages'][-1]
            base.require(not receipts and user['role'] == 'user' and str(user['content']).endswith(PROMPT),
                         'unexpected synthetic user input')
            return call('blackboard_put', {'key': KEY, 'text': TEXT, 'expected_revision': 0})
        base.require(receipts.get('blackboard_put', {}).get('result') == {'key': KEY, 'revision': 1},
                     'put receipt does not confirm revision 1')
        if step == 2:
            # The next reply cannot finish until Firefox observes the durable change.
            base.require(self.panel_updated.wait(8), 'open panel did not read the committed write')
            return call('blackboard_get', {'key': KEY})
        base.require(step == 3 and receipts.get('blackboard_get', {}).get('result') == {'entry': ENTRY},
                     'read-back differs from the text written by the model')
        # Number 1 selects the standard SSE envelope, not the base journey's staged stream.
        return 1, {'role': 'assistant', 'content': FINAL}, 'stop'


def exercise(driver, endpoint, token, _workspace, _downloads, _core, _temp, fixture, _output, report):
    ui = Browser(driver, report)
    report['boundaries'] = {'browser': 'owned headless Firefox', 'ingress': 'separate WebUI process',
                            'provider': 'owned loopback mock', 'workspace': 'temporary single workspace'}
    driver.set_window_rect(width=1440, height=1000)
    driver.navigate(endpoint)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('blackboard requires a selected session', "!document.querySelector('#app-view').hidden"
             " && document.querySelector('#blackboard-panel').hidden")
    api = Api(endpoint, token)
    base.require(METHOD in api.rpc('system.info')['capabilities'], 'Core did not advertise the read method')
    a, b = [api.rpc('session.create', {'operation_id': str(uuid4()), 'title': title})['id']
            for title in ('Blackboard A', 'Blackboard B')]
    ui.click('#refresh-sessions-btn')

    def select(sid):
        ui.click(f'#session-list .session-item[data-session-id="{sid}"]')
        ui.check('selected synthetic session',
                 "document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(sid))
        ui.panel('#blackboard-panel')

    empty = "document.querySelector('#blackboard-status').textContent.includes('暂无')"
    visible = "document.querySelector('#blackboard-panel').dataset.tabActive==='true'"
    literal = ("document.querySelector('#blackboard-entries li > strong')?.textContent===" + json.dumps(KEY)
               + " && document.querySelector('#blackboard-entries .task-plan-detail')?.textContent===" + json.dumps(TEXT)
               + " && document.querySelector('#blackboard-entries').textContent.includes('修订 1')"
                 " && !document.querySelector('#blackboard-panel img,#blackboard-panel a,#blackboard-panel input,#blackboard-panel button')")
    select(a)
    ui.check('open default tab shows the empty board', visible + ' && ' + empty)
    base.require(fixture.attempts == 0, 'initial blackboard read started a model')
    api.rpc('session.submit', {'session_id': a, 'operation_id': str(uuid4()), 'text': PROMPT})
    try:
        ui.check('durable write refreshes the open read-only panel during a live run', visible + ' && ' + literal)
        base.require(api.rpc(METHOD, {'session_id': a}) == {'session_id': a, 'entries': [ENTRY]},
                     'authenticated Core projection differs from the displayed entry')
    except base.Failure as error:
        raise base.Failure(getattr(fixture, 'failure', str(error))) from error
    finally:
        fixture.panel_updated.set()
    try:
        ui.check('model reads back the same entry and finishes',
                 "document.querySelector('#transcript-list').textContent.includes(" + json.dumps(FINAL) + ")")
    except base.Failure as error:
        raise base.Failure(getattr(fixture, 'failure', str(error))) from error
    select(b)
    ui.check('switching sessions clears the previous board', visible + ' && ' + empty
             + " && !document.querySelector('#blackboard-entries').childElementCount")
    base.require(api.rpc(METHOD, {'session_id': b}) == {'session_id': b, 'entries': []},
                 'board B inherited entries from A')
    select(a)
    ui.check('switching back reads the original session board', visible + ' && ' + literal)
    with fixture.lock:
        base.require(fixture.count == 3 and fixture.attempts == 3 and fixture.rejected == fixture.errors == 0,
                     'unexpected model request, retry, or stream failure')


if __name__ == '__main__':
    base.Fixture = BlackboardFixture
    base.exercise = exercise
    raise SystemExit(base.main())
