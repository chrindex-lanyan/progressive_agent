"""Real Firefox/Core/WebUI contract for visible Anthropic thinking, loopback only."""

import contextlib
import json
import os
import secrets
import threading
import time

import browser_smoke as base
from browser_smoke_session_controls import assert_model_calls, login_and_create


MODE = 'PA_SMOKE_ANTHROPIC_THINKING_DISPLAY'
MODEL = 'browser-fixture'
TITLE = 'Anthropic thinking display fixture'
PROMPT = 'Synthetic Anthropic display request'
FIRST = 'Visible thinking: first fragment.'
SECOND = '\nVisible thinking: second fragment.'
WINDOWS = os.environ.get('PA_LONG_THINKING_WINDOWS') == '1'
FILLER = 'Long reasoning fixture line.\n' * 3600 if WINDOWS else ''
ANSWER = 'Anthropic fixture final answer.'
SIGNATURE = 'U1lOVEhFVElDX1NJR05BVFVSRQ=='
REDACTED = 'U1lOVEhFVElDX1JFREFDVEVEX0RBVEE='


def write_config(original, temp, core, mock_port, ingress=None):
    path = original(temp, core, mock_port, ingress)
    text = path.read_text(encoding='utf-8')
    for old, new in (
        ('profile = "open_ai"', 'profile = "anthropic_messages"\n'
         'max_output_tokens = 4096\nanthropic_thinking = { type = "enabled", budget_tokens = 1024 }'),
        ('idle_timeout_ms = 5000', 'idle_timeout_ms = 35000'),
        ('total_timeout_ms = 10000', 'total_timeout_ms = 55000'),
    ):
        base.require(text.count(old) == 1, 'Anthropic display fixture config changed: ' + old)
        text = text.replace(old, new, 1)
    path.write_text(text + '\n[runtime.cumulative]\nmax_requests = 1000000\n', encoding='utf-8')
    return path


class AnthropicHandler(base.ModelHandler):
    def do_POST(self):
        fixture = self.server
        with fixture.lock:
            fixture.attempts += 1
        self.connection.settimeout(5)
        try:
            size = int(self.headers.get('Content-Length', '0'))
            base.require(self.path == '/v1/messages' and 0 < size <= 2_000_000, 'unexpected Anthropic request path or size')
            base.require(secrets.compare_digest(self.headers.get('x-api-key', ''), fixture.api_key)
                         and self.headers.get('anthropic-version') == '2023-06-01'
                         and not self.headers.get('Authorization'), 'unexpected Anthropic authentication headers')
            body = json.loads(self.rfile.read(size))
            base.require(body.get('model') == MODEL and body.get('stream') is True
                         and body.get('thinking') == {'type': 'enabled', 'budget_tokens': 1024},
                         'unexpected Anthropic model or thinking configuration')
            latest = body['messages'][-1]
            base.require(latest['role'] == 'user' and any(
                block['type'] == 'text' and PROMPT in block['text'] for block in latest['content']),
                'unexpected Anthropic user input')
            with fixture.lock:
                base.require(fixture.count == 0, 'unexpected extra Anthropic model request')
                fixture.count += 1
        except (base.Failure, KeyError, IndexError, ValueError, TypeError, OSError) as error:
            with fixture.lock:
                fixture.rejected += 1
                # Only fixed fixture labels or exception types; never request data.
                fixture.rejection = str(error) if isinstance(error, base.Failure) else type(error).__name__
            with contextlib.suppress(OSError):
                self.send_error(409, 'unexpected Anthropic fixture request')
            return

        def emit(kind, **payload):
            value = json.dumps({'type': kind, **payload})
            self.wfile.write(f'event: {kind}\ndata: {value}\n\n'.encode())
            self.wfile.flush()

        def delta(index, kind, **data):
            emit('content_block_delta', index=index, delta={'type': kind, **data})

        try:
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Cache-Control', 'no-cache')
            self.end_headers()
            emit('message_start', message={'id': 'fixture-display', 'type': 'message', 'role': 'assistant',
                 'content': [], 'model': MODEL, 'usage': {'input_tokens': 10}})
            # Core may discard early lossy previews before WebUI has observed the run.
            base.require(fixture.start_thinking.wait(25), 'browser did not observe the active run')
            emit('content_block_start', index=0, content_block={'type': 'thinking', 'thinking': '', 'signature': ''})
            delta(0, 'thinking_delta', thinking=FIRST)
            base.require(fixture.finish_thinking.wait(25), 'browser did not fold the first thought')
            for offset in range(0, len(FILLER), 8000):
                delta(0, 'thinking_delta', thinking=FILLER[offset:offset + 8000])
                # Leave room in the deliberately lossy preview queue for the
                # final fragment and text preview gated by this fixture.
                time.sleep(0.04)
            delta(0, 'thinking_delta', thinking=SECOND)
            if WINDOWS:
                time.sleep(0.15)
            delta(0, 'signature_delta', signature=SIGNATURE)
            emit('content_block_stop', index=0)
            emit('content_block_start', index=1, content_block={'type': 'redacted_thinking', 'data': REDACTED})
            emit('content_block_stop', index=1)
            emit('content_block_start', index=2, content_block={'type': 'text', 'text': ''})
            delta(2, 'text_delta', text=ANSWER)
            emit('content_block_stop', index=2)
            # This text preview acknowledges processing of the preceding opaque
            # blocks, but the browser still cannot receive a completed response.
            base.require(fixture.finish_response.wait(25), 'browser did not read the held thinking preview')
            emit('message_delta', delta={'stop_reason': 'end_turn', 'stop_sequence': None}, usage={'output_tokens': 14})
            emit('message_stop')
        except (OSError, base.Failure):
            with fixture.lock:
                fixture.errors += 1
        finally:
            self.close_connection = True


class AnthropicFixture(base.Fixture):
    def __init__(self, api_key):
        super().__init__(api_key)
        self.RequestHandlerClass = AnthropicHandler
        self.rejection = None
        self.start_thinking = threading.Event()
        self.finish_thinking = threading.Event()
        self.finish_response = threading.Event()


def exercise_thinking_display(ui, endpoint, token, fixture, report, observe):
    from marionette_driver.by import By
    from marionette_driver.keys import Keys

    live = '#live-reasoning'
    historic = '#transcript-list details.message-reasoning'
    complete_thought = FIRST + FILLER + SECOND
    # The fixture is ASCII; the wire's 32,000-byte live suffix fits exactly.
    full_thought = json.dumps(complete_thought[-32000:])
    no_opaque_text = f"![{json.dumps(SIGNATURE)}, {json.dumps(REDACTED)}].some(x=>document.body.textContent.includes(x))"

    def check_fold(label, selector, *, opened, thought):
        ui.check(label, f"""(() => {{
          const fold=document.querySelector({json.dumps(selector)});
          const summary=fold?.querySelector('summary'), body=fold?.querySelector('.reasoning-viewport');
          return fold?.open==={json.dumps(opened)} && summary?.getBoundingClientRect().height>0
            && body?.textContent==={thought} && body.checkVisibility()==={json.dumps(opened)}
            && {no_opaque_text};
        }})()""")

    try:
        session = login_and_create(ui, endpoint, token, observe, TITLE)
        ui.type('#composer-input', PROMPT)
        ui.click('#send-btn')

        def accepted_request():
            with fixture.lock:
                base.require(fixture.rejection is None, 'loopback rejected Anthropic request: ' + str(fixture.rejection))
                return fixture.count == 1

        base.wait_for('loopback received the Anthropic Messages request', accepted_request)
        ui.check('Anthropic run is active before releasing first SSE thought',
                 "!!document.querySelector('#run-active').textContent && document.querySelector('#run-active').textContent!=='—'")
        fixture.start_thinking.set()
        check_fold('Anthropic thought appears in Firefox before completion, open by default', live,
                   opened=True, thought=json.dumps(FIRST))
        ui.check('Anthropic first thought has not entered history or the reply preview',
                 "document.querySelector('#preview-text').hidden && !document.querySelector(" + json.dumps(historic) + ')')
        ui.click(live + ' > summary')
        check_fold('Firefox can fold the running thought', live, opened=False, thought=json.dumps(FIRST))
        fixture.finish_thinking.set()
        ui.check('answer preview after signature and redacted blocks, still no completion',
                 f"document.querySelector('#preview-text').textContent==={json.dumps(ANSWER)}"
                 f" && !document.querySelector({json.dumps(historic)}) && {no_opaque_text}")
        check_fold('later SSE thought arrives while the same preview stays folded', live,
                   opened=False, thought=full_thought)
        ui.driver.find_element(By.CSS_SELECTOR, live + ' > summary').send_keys(Keys.ENTER)
        check_fold('keyboard reopens the live thought without opaque data', live, opened=True, thought=full_thought)
        ui.check('Anthropic completion remains blocked after reopening the signed thought',
                 f"!document.querySelector({json.dumps(historic)}) && document.querySelector('#run-active').textContent!=='—'")
    finally:
        fixture.start_thinking.set()
        fixture.finish_thinking.set()
        fixture.finish_response.set()

    answer_in_history = f"document.querySelector('#transcript-list').textContent.includes({json.dumps(ANSWER)})"
    ui.check('Anthropic completed response replaces the live preview',
             answer_in_history + " && document.querySelector('#preview-box').hidden && document.querySelector('#run-active').textContent==='—'")
    check_fold('persisted Anthropic thought defaults to folded', historic, opened=False,
               thought=json.dumps('') if WINDOWS else full_thought)
    if not WINDOWS:
        ui.check('omitted continuation internals do not label the short answer truncated',
                 f"!document.querySelector({json.dumps(historic)})?.closest('article')?.textContent.includes('服务端预览已截断')")
    ui.click(historic + ' > summary')
    if WINDOWS:
        pre = historic + ' > pre'
        reads = "window.smokeObservations.rpc.filter(r=>r.method==='session.transcript.preview')"
        ui.check('long thinking opens at its tail in one window without opaque data',
                 f"document.querySelector('{pre}')?.textContent.endsWith({json.dumps(SECOND)}) && {reads}.length===1 && {reads}[0]?.result?.start_byte>0 && {no_opaque_text}")
        for count in range(2, 5):
            ui.js(f"document.querySelector('{pre}').scrollTop=0;")
            ui.check(f'upward inner scroll reads older thinking window {count}',
                     f"{reads}.length==={count} && {reads}.at(-1)?.result?.end_byte==={reads}.at(-2)?.result?.start_byte && document.querySelectorAll('{pre} > span').length==={min(count, 3)} && document.querySelector('{historic}').getAttribute('aria-busy')==='false'")
        ui.check('thinking reaches the beginning while the last window is evicted',
                 f"document.querySelector('{pre}')?.textContent.startsWith({json.dumps(FIRST)}) && !document.querySelector('{pre}').textContent.includes({json.dumps(SECOND)})")
        ui.click(historic + ' > summary')
        ui.check('closing thinking frees every window', f"document.querySelector('{pre}')?.textContent==='' ")
    else:
        check_fold('Firefox reopens the persisted Anthropic thought without opaque data', historic,
                   opened=True, thought=full_thought)

    # Leave the document, then bootstrap from a fresh one. Cookies remain valid;
    # the transcript must come from Core, not an in-memory preview or open state.
    ui.driver.navigate('about:blank')
    ui.driver.navigate(endpoint + '#session=' + session)
    observe(ui)
    ui.check('cold navigation rehydrates the same Anthropic conversation',
             f"document.querySelector('#chat-title')?.textContent==={json.dumps(TITLE)} && " + answer_in_history)
    check_fold('cold history defaults to folded again', historic,
               opened=False, thought=json.dumps('') if WINDOWS else full_thought)
    ui.click(historic + ' > summary')
    if WINDOWS:
        ui.check('cold history reopens at the tail, not the previous scroll offset',
                 f"document.querySelector('{historic} > pre')?.textContent.endsWith({json.dumps(SECOND)}) && {no_opaque_text}")
    else:
        check_fold('cold history thought is readable without signature or redacted data', historic,
                   opened=True, thought=full_thought)
    assert_model_calls(fixture, 1)
    report['anthropic_thinking_display'] = {
        'loopback_requests': 1, 'real_provider_calls': 0, 'live_default_open': True,
        'live_fold_preserved': True, 'live_keyboard_reopen': True,
        'durable_default_folded': True, 'cold_history_reopen': True, 'opaque_data_visible': False,
    }
