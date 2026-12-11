"""Firefox model discovery: saved and draft targets, explicit candidates, and cancellation."""

import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
import secrets
import threading
import time

import browser_smoke as base
def snapshot_settings_438(ui, output, name):
    ui.snapshot(output, name, 438, 1000, follow_bottom=False)


def exercise_model_discovery(ui, workspace, output, fixture, discovery_server):
    """Exercise the open Provider page; return only the saved target's probe delta."""
    discovery_key = 'fake-discovery-' + secrets.token_hex(18)
    state_root = workspace / '.state'

    def provider_state_digest():
        digest = {}
        keys_root = state_root / 'provider-keys'
        paths = [state_root / 'provider-catalog.json']
        if keys_root.exists():
            paths.extend(sorted(path for path in keys_root.rglob('*') if path.is_file()))
        for path in paths:
            if path.is_file():
                digest[str(path.relative_to(state_root))] = \
                    hashlib.sha256(path.read_bytes()).hexdigest()
        return digest

    def discovery_rpc_count():
        return ui.js("return window.smokeObservations.rpc"
                     ".filter(x=>x.method==='provider.models.discover').length;")

    def discovery_result_count():
        return ui.js("return document.querySelectorAll("
                     "'#settings-discovery-list .settings-discovery-item').length;")

    def set_last_provider_base(base_url):
        ui.js("const cards=[...document.querySelectorAll('#settings-providers .settings-provider')];"
              "const card=cards.at(-1);if(!card)return false;"
              "const input=card.querySelector('input[id$=\"-base_url\"]');"
              "if(!input)return false;input.value=" + json.dumps(base_url) + ";"
              "input.dispatchEvent(new Event('input',{bubbles:true}));return true;")
        ui.check('discovery draft target set', "(()=>{"
                 "const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);"
                 "return !!card&&card.querySelector('input[id$=\"-base_url\"]').value==="
                 + json.dumps(base_url) + ";})()")

    def set_last_provider_profile(profile):
        ui.js("const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);"
              "if(!card)return false;const select=card.querySelector('select[id$=\"-profile\"]');"
              "if(!select)return false;select.value=" + json.dumps(profile) + ";"
              "select.dispatchEvent(new Event('change',{bubbles:true}));return true;")

    def open_last_provider_discovery():
        return ui.js("const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);"
                     "if(!card)return false;const button=card.querySelector('.settings-discovery-open');"
                     "if(!button||button.disabled)return false;button.click();return true;")

    def cancel_last_new_provider():
        ui.js("const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);"
              "if(!card)return false;const button=card.querySelector('.settings-cancel-new');"
              "if(!button)return false;button.click();return true;")

    def add_new_provider(expected):
        ui.click('#settings-add-provider')
        ui.check('new provider card is ready for discovery',
                 "document.querySelectorAll('#settings-providers .settings-provider').length==="
                 + str(expected + 1))

    providers_before = ui.js(
        "return document.querySelectorAll('#settings-providers .settings-provider').length;")
    default_before = ui.js(
        "return document.querySelector('#settings-default-provider').value+'/'"
        "+document.querySelector('#settings-default-model').value;")
    save_calls_before = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save').length;")
    get_calls_before = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.get').length;")
    provider_test_calls_before = ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='provider.test').length;")
    revision_before = ui.js(
        "const e=[...window.smokeObservations.rpc].reverse()"
        ".find(x=>x.method==='provider.settings.get'&&x.result);"
        "return e?.result?.revision??null;")
    state_before = provider_state_digest()
    with fixture.lock:
        probes_before = fixture.probes
        posts_before = fixture.count

    ui.check('per-provider discovery is capability-gated and explicit', """(() => {
      const buttons=[...document.querySelectorAll('#settings-providers .settings-discovery-open')];
      return buttons.length>0
        && buttons.every(button=>button.disabled===false && button.textContent==='发现模型'
          && button.getAttribute('aria-haspopup')==='dialog')
        && !window.smokeObservations.rpc.some(x=>x.method==='provider.models.discover');
    })()""")
    ui.check('no discovery RPC before the explicit provider button action',
             "!window.smokeObservations.rpc.some(x=>x.method==='provider.models.discover')")

    # 1) Exact saved target: no key field, reuse the saved env credential.
    ui.click('#settings-providers .settings-provider .settings-discovery-open')
    ui.check('saved-target discovery opens without displaying a key', """(() => {
      const dialog=document.querySelector('#settings-discovery-dialog');
      return !!dialog && dialog.open
        && document.querySelector('#settings-discovery-key-wrap').hidden
        && document.querySelector('#settings-discovery-key').value===''
        && document.querySelector('#settings-discovery-target-note').textContent.includes('复用已保存凭据');
    })()""")
    base.require(discovery_rpc_count() == 0, 'opening discovery issued RPC')
    ui.click('#settings-discovery-start')
    base.wait_for('saved-target discovery candidates', lambda: discovery_result_count() == 1)
    ui.check('saved-target discovery sent provider_id only and showed the management model', """(() => {
      const call=[...window.smokeObservations.rpc]
        .filter(x=>x.method==='provider.models.discover').at(-1);
      const get=[...window.smokeObservations.rpc].reverse()
        .find(x=>x.method==='provider.settings.get'&&x.result);
      const catalog=get?.result?.catalog?.providers||{};
      return !!call && Object.keys(call.params).join(',')==='provider_id'
        && typeof call.params.provider_id==='string'
        && !!catalog[call.params.provider_id]
        && document.querySelector('#settings-discovery-list').textContent.includes('browser-fixture')
        && document.querySelector('#settings-discovery-key').value==='';
    })()""")
    ui.check('saved-target discovery reports bounded pages and no truncation', """(() => {
      const call=[...window.smokeObservations.rpc]
        .filter(x=>x.method==='provider.models.discover').at(-1);
      return !!call && !!call.result
        && typeof call.result.pages==='number'
        && document.querySelector('#settings-discovery-meta').textContent
          .includes('页数：'+call.result.pages)
        && document.querySelector('#settings-discovery-truncated').hidden===true;
    })()""")
    with fixture.lock:
        saved_management_gets = fixture.probes - probes_before
        saved_inference_posts = fixture.count - posts_before
    base.require(saved_management_gets == 1 and saved_inference_posts == 0,
                 'saved-target discovery did not issue exactly one management GET')
    ui.click('#settings-discovery-cancel')
    ui.check('closing saved-target discovery never saves the provider', """(() => {
      return !document.querySelector('#settings-discovery-dialog').open
        && window.smokeObservations.rpc
          .filter(x=>x.method==='provider.settings.save').length===""" + str(save_calls_before) + """;
    })()""")

    # 2) New target: explicit one-time password, request-only key, local merge only.
    port = discovery_server.server_port
    add_new_provider(providers_before)
    set_last_provider_profile('open_ai')
    set_last_provider_base('http://127.0.0.1:' + str(port) + '/v1')
    base.require(open_last_provider_discovery() is True,
                 'new provider discovery button was not clickable')
    ui.check('changed target requires a one-time password marked as not saved', """(() => {
      const dialog=document.querySelector('#settings-discovery-dialog');
      const key=document.querySelector('#settings-discovery-key');
      const note=document.querySelector('#settings-discovery-target-note').textContent;
      return dialog.open && !document.querySelector('#settings-discovery-key-wrap').hidden
        && key.type==='password' && key.value===''
        && note.includes('一次性 API 密钥') && note.includes('不会保存');
    })()""")
    ui.type('#settings-discovery-key', discovery_key)
    ui.click('#settings-discovery-start')
    base.wait_for('draft-target discovery candidates', lambda: discovery_result_count() == 2)
    ui.check('draft-target request carries exactly target plus the redacted one-time key', """(() => {
      const call=[...window.smokeObservations.rpc]
        .filter(x=>x.method==='provider.models.discover').at(-1);
      return !!call
        && Object.keys(call.params).sort().join(',')==='api_key,base_url,profile,provider_id'
        && call.params.api_key==='[one-time key omitted]'
        && call.params.profile==='open_ai'
        && call.params.base_url.startsWith('http://127.0.0.1:')
        && call.params.base_url.endsWith('/v1');
    })()""")
    ui.check('one-time key is cleared and absent from the live DOM', """(() => {
      const key=""" + json.dumps(discovery_key) + """;
      return document.querySelector('#settings-discovery-key').value===''
        && !document.body.textContent.includes(key)
        && [...document.querySelectorAll('input')].every(input=>input.value!==key);
    })()""")
    with discovery_server.lock:
        draft_paths = [path for path, _ in discovery_server.requests]
        draft_auths = [auth for _, auth in discovery_server.requests]
        draft_posts = discovery_server.media_calls
    base.require(draft_paths and draft_paths[-1] == '/v1/models',
                 'draft discovery did not use the loopback management path')
    base.require(draft_auths and draft_auths[-1] == 'Bearer ' + discovery_key,
                 'draft discovery did not send the one-time Bearer key')
    base.require(draft_posts == 0, 'draft discovery called an inference endpoint')
    ui.check('candidate labels stay text-only with no injected HTML', """(() => {
      const list=document.querySelector('#settings-discovery-list');
      return list.querySelectorAll('img,script').length===0
        && window.__smokeDiscoveryXss===undefined
        && list.textContent.includes('wire_model');
    })()""")
    discovery_size = snapshot_settings_438(
        ui, output, 'narrow-dialog-provider-discovery', '438px discovery dialog contains long candidates without overflow',
        '#settings-discovery-dialog[open] .settings-discovery-item:first-child', '#settings-discovery-list',
        """(() => {
          const dialog=pane.closest('dialog'), list=section.getBoundingClientRect();
          const items=[...section.querySelectorAll('.settings-discovery-item')];
          return target.querySelector('.settings-discovery-fact code')?.textContent==='long-model-'+'x'.repeat(90)
            && items.length===2 && items.every(item=>item.scrollWidth<=item.clientWidth+1)
            && dialog.getBoundingClientRect().width<=innerWidth && dialog.scrollWidth<=dialog.clientWidth+1
            && targetRect.top>=list.top-1 && targetRect.bottom<=list.top+section.clientHeight+1;
        })()""")
    ui.snapshot(output, 'desktop-dialog-provider-discovery', 1440, 1000, verify=False)
    selected_candidates = ui.js(
        "const boxes=[...document.querySelectorAll("
        "'#settings-discovery-list input[type=checkbox]:not(:disabled)')];"
        "boxes.forEach(box=>{box.checked=true;"
        "box.dispatchEvent(new Event('change',{bubbles:true}));});"
        "return boxes.length;")
    base.require(selected_candidates == 2, 'expected two selectable loopback candidates')
    ui.check('selection enables the explicit add-to-draft action', """(() => {
      const add=document.querySelector('#settings-discovery-add');
      return !add.disabled && add.textContent.includes('2');
    })()""")
    ui.click('#settings-discovery-add')
    ui.check('add-to-draft changes only the local draft and never auto-saves', """(() => {
      const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);
      const wires=[...card.querySelectorAll('input[id$="-wire_model"]')].map(input=>input.value);
      const status=document.querySelector('#settings-status').textContent;
      return !document.querySelector('#settings-discovery-dialog').open
        && status.includes('加入本地草稿') && status.includes('未保存')
        && wires.includes('long-model-'+'x'.repeat(90))
        && wires.includes('second-model')
        && window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save').length===""" + str(save_calls_before) + """
    })()""")
    ui.check('discovered models did not change the default selection', """(() => {
      return document.querySelector('#settings-default-provider').value+'/'+
        document.querySelector('#settings-default-model').value===""" + json.dumps(default_before) + """;
    })()""")
    cancel_last_new_provider()
    ui.check('cancelling the unsaved provider discards discovered models', """(() => {
      return document.querySelectorAll('#settings-providers .settings-provider').length==="""
               + str(providers_before) + """;
    })()""")

    # 3) Empty result.
    add_new_provider(providers_before)
    set_last_provider_base('http://127.0.0.1:' + str(port) + '/empty')
    base.require(open_last_provider_discovery() is True, 'empty-result dialog did not open')
    ui.type('#settings-discovery-key', discovery_key)
    empty_rpc_before = discovery_rpc_count()
    ui.click('#settings-discovery-start')
    base.wait_for('empty discovery result', lambda: ui.js(
        "return document.querySelector('#settings-discovery-empty').hidden===false;"))
    ui.check('empty discovery is explicit and add stays disabled', """(() => {
      const empty=document.querySelector('#settings-discovery-empty');
      return !empty.hidden
        && empty.textContent.includes('没有返回可加入的模型候选')
        && document.querySelector('#settings-discovery-add').disabled
        && document.querySelector('#settings-discovery-list').children.length===0;
    })()""")
    base.require(discovery_rpc_count() == empty_rpc_before + 1,
                 'empty discovery did not send exactly one request')
    ui.click('#settings-discovery-cancel')
    cancel_last_new_provider()

    # 4) Management HTTP error: readable, redacted, one request, no retry.
    add_new_provider(providers_before)
    set_last_provider_base('http://127.0.0.1:' + str(port) + '/error')
    base.require(open_last_provider_discovery() is True, 'error-case dialog did not open')
    ui.type('#settings-discovery-key', discovery_key)
    error_rpc_before = discovery_rpc_count()
    ui.click('#settings-discovery-start')
    base.wait_for('management error reported', lambda: ui.js(
        "return document.querySelector('#settings-discovery-status')"
        ".classList.contains('is-error');"))
    ui.check('management error is readable, redacted, key-cleared and not retried', """(() => {
      const status=document.querySelector('#settings-discovery-status');
      return status.textContent.includes('模型发现失败')
        && status.textContent.includes('没有自动重试')
        && document.querySelector('#settings-discovery-key').value===''
        && document.querySelector('#settings-discovery-dialog').open
        && window.smokeObservations.rpc
          .filter(x=>x.method==='provider.models.discover').length==="""
               + str(error_rpc_before + 1) + """;
    })()""")
    base.require(discovery_rpc_count() == error_rpc_before + 1,
                 'management error was retried automatically')
    ui.click('#settings-discovery-cancel')
    cancel_last_new_provider()

    # 5) Local-only cancellation while the provider is slow.
    add_new_provider(providers_before)
    set_last_provider_base('http://127.0.0.1:' + str(port) + '/slow')
    base.require(open_last_provider_discovery() is True, 'slow-case dialog did not open')
    ui.type('#settings-discovery-key', discovery_key)
    slow_rpc_before = discovery_rpc_count()
    ui.click('#settings-discovery-start')
    ui.click('#settings-discovery-cancel')
    ui.check('local cancel closes the dialog and reports only local waiting', """(() => {
      return !document.querySelector('#settings-discovery-dialog').open
        && document.querySelector('#settings-status').textContent.includes('已取消模型发现的本地等待');
    })()""")

    def slow_request_seen():
        with discovery_server.lock:
            return any(path.endswith('/slow/models')
                       for path, _ in discovery_server.requests)

    base.wait_for('slow discovery reached the loopback management fixture', slow_request_seen)
    time.sleep(1.8)
    ui.check('late slow result stays ignored and is not retried', """(() => {
      return !document.querySelector('#settings-discovery-dialog').open
        && document.querySelector('#settings-discovery-list').children.length===0
        && window.smokeObservations.rpc
          .filter(x=>x.method==='provider.models.discover').length==="""
               + str(slow_rpc_before + 1) + """;
    })()""")
    base.require(discovery_rpc_count() == slow_rpc_before + 1,
                 'local cancel triggered an extra discovery request')
    cancel_last_new_provider()

    # Optional cross-layer P2 acceptance: a valid >30 s paginated request
    # and a near-1-MiB provider body must both survive the official bridge.
    stress_enabled = os.environ.get('PA_SMOKE_DISCOVERY_STRESS') == '1'
    stress_report = {'enabled': stress_enabled}
    if stress_enabled:
        add_new_provider(providers_before)
        set_last_provider_profile('anthropic_messages')
        set_last_provider_base('http://127.0.0.1:' + str(port) + '/slow-pages')
        base.require(open_last_provider_discovery() is True,
                     'slow-pagination dialog did not open')
        ui.type('#settings-discovery-key', discovery_key)
        slow_started = time.monotonic()
        ui.click('#settings-discovery-start')
        slow_deadline = slow_started + 55
        while time.monotonic() < slow_deadline:
            if discovery_result_count() == 7:
                break
            if ui.js("return document.querySelector('#settings-discovery-status').classList.contains('is-error');"):
                break
            time.sleep(0.2)
        slow_elapsed = time.monotonic() - slow_started
        base.require(discovery_result_count() == 7 and slow_elapsed >= 30,
                     'valid slow pagination did not cross the old 30 s Bridge timeout')
        ui.check('seven slow Anthropic pages complete without Bridge timeout or retry', """(() => {
          const call=[...window.smokeObservations.rpc]
            .filter(x=>x.method==='provider.models.discover').at(-1);
          return !!call && !!call.result && call.result.pages===7
            && call.result.truncated===false && call.result.models.length===7
            && document.querySelector('#settings-discovery-key').value==='';
        })()""")
        with discovery_server.lock:
            slow_gets = sum(path.startswith('/slow-pages/models')
                            for path, _ in discovery_server.requests)
        base.require(slow_gets == 7, 'slow pagination was retried or truncated by the Bridge')
        stress_report['slow_pages'] = slow_gets
        stress_report['slow_elapsed_seconds'] = round(slow_elapsed, 3)
        ui.click('#settings-discovery-cancel')
        cancel_last_new_provider()

        add_new_provider(providers_before)
        set_last_provider_profile('open_ai')
        set_last_provider_base('http://127.0.0.1:' + str(port) + '/near-limit')
        base.require(open_last_provider_discovery() is True,
                     'near-limit discovery dialog did not open')
        ui.type('#settings-discovery-key', discovery_key)
        ui.click('#settings-discovery-start')
        base.wait_for('near-limit report rendered through the managed frame', lambda: ui.js(
            "const call=[...window.smokeObservations.rpc].filter(x=>x.method==='provider.models.discover').at(-1);"
            "return !!call&&!!call.result&&call.result.models.length>0;"))
        near_limit = ui.js("""const call=[...window.smokeObservations.rpc]
          .filter(x=>x.method==='provider.models.discover').at(-1);
          return {models:call.result.models.length,truncated:call.result.truncated,
            report_bytes:new TextEncoder().encode(JSON.stringify(call.result)).length};""")
        with discovery_server.lock:
            provider_body_bytes = discovery_server.near_limit_body_bytes
        base.require(0 < provider_body_bytes < 1024 * 1024,
                     'near-limit provider body did not stay below the input budget')
        base.require(0 < near_limit['models'] < 858
                     and near_limit['truncated'] is True
                     and near_limit['report_bytes'] <= 1024 * 1024 - 64 * 1024,
                     'near-limit report was not explicitly truncated inside the output budget')
        ui.check('near-limit report shows truncation instead of a managed-frame error', """(() => {
          return document.querySelector('#settings-discovery-truncated').hidden===false
            && !document.querySelector('#settings-discovery-status').classList.contains('is-error')
            && document.querySelector('#settings-discovery-key').value==='';
        })()""")
        stress_report['near_limit_provider_body_bytes'] = provider_body_bytes
        stress_report['near_limit_report_bytes'] = near_limit['report_bytes']
        stress_report['near_limit_models'] = near_limit['models']
        ui.click('#settings-discovery-cancel')
        cancel_last_new_provider()

    # Final invariants: no save/get/test, no revision or file mutation.
    with fixture.lock:
        base.require(fixture.probes == probes_before + 1,
                     'saved-target management GET count mismatch')
        base.require(fixture.count == posts_before,
                     'discovery reached the primary inference fixture')
        base.require(fixture.probe_rejected == 0,
                     'saved-target discovery credential was rejected')
    ui.check('discovery sent no provider.settings.save',
             "window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save').length==="
             + str(save_calls_before))
    ui.check('discovery sent no provider.test or extra provider.settings.get', """(() => {
      return window.smokeObservations.rpc.filter(x=>x.method==='provider.test').length===""" + str(provider_test_calls_before) + """
        && window.smokeObservations.rpc
          .filter(x=>x.method==='provider.settings.get').length==="""
               + str(get_calls_before) + """;
    })()""")
    revision_after = ui.js(
        "const e=[...window.smokeObservations.rpc].reverse()"
        ".find(x=>x.method==='provider.settings.get'&&x.result);"
        "return e?.result?.revision??null;")
    base.require(revision_after == revision_before,
                 'discovery changed the provider settings revision')
    base.require(provider_state_digest() == state_before,
                 'discovery changed provider catalog/credential files')
    with discovery_server.lock:
        loopback_management_gets = len(discovery_server.requests)
        loopback_inference_posts = discovery_server.media_calls
    expected_loopback_gets = 12 if stress_enabled else 4
    base.require(loopback_management_gets == expected_loopback_gets,
                 'unexpected loopback discovery management GET count: '
                 + str(loopback_management_gets))
    base.require(loopback_inference_posts == 0,
                 'unexpected loopback discovery inference POST')
    ui.check('all discovery assertions used loopback management GETs only', """(() => {
      const calls=window.smokeObservations.rpc
        .filter(x=>x.method==='provider.models.discover');
      return calls.length===""" + str(7 if stress_enabled else 5) + """
        && calls.every(call=>call.params
          && Object.keys(call.params).every(key=>
            ['provider_id','profile','base_url','api_key'].includes(key)));
    })()""")
    ui.js("const dialog=document.querySelector('#settings-dialog');"
          "if(dialog&&dialog.open)dialog.close();return true;")
    ui.check('discovery scenario closed settings without any save', """(() => {
      return !document.querySelector('#settings-dialog').open
        && window.smokeObservations.rpc
          .filter(x=>x.method==='provider.settings.save').length==="""
               + str(save_calls_before) + """;
    })()""")
    ui.report['provider_model_discovery'] = {
        'capability': 'provider.models.discover',
        'saved_target': {
            'request_keys': ['provider_id'],
            'management_get_delta': saved_management_gets,
            'inference_post_delta': saved_inference_posts,
            'credential_source': 'saved env; value never displayed',
        },
        'draft_target': {
            'password_field': True,
            'request_keys': ['api_key', 'base_url', 'profile', 'provider_id'],
            'bearer_key_used': True,
            'evidence_redacted': True,
            'key_cleared_after_request': True,
        },
        'candidates_rendered': 2,
        'selected_and_added': 2,
        'auto_save_calls': 0,
        'auto_provider_get_delta': 0,
        'catalog_and_credential_files_unchanged': True,
        'revision_unchanged': True,
        'default_selection_unchanged': True,
        'empty_result': True,
        'management_error': True,
        'local_cancel_late_ignored': True,
        'stress': stress_report,
        'narrow_438': discovery_size[0] == 438,
        'narrow_viewport_css_px': discovery_size,
        'xss_elements': 0,
        'explicit_discovery_rpcs': 7 if stress_enabled else 5,
        'loopback_management_gets': loopback_management_gets,
        'loopback_inference_posts': loopback_inference_posts,
        'real_provider_calls': 0,
    }
    return saved_management_gets


def near_limit_discovery_models():
    """858 valid rows whose bounded input produces an oversized untrimmed report."""
    return [
        {'id': '"' * 128 + 'a' * 124 + f'{index:04d}',
         'display_name': '"' * 256 + 'b' * 252 + f'{index:04d}'}
        for index in range(858)
    ]


class DiscoveryFixture(ThreadingHTTPServer):
    """Ephemeral loopback management endpoint for provider.models.discover.

    It records separate management GET and inference POST counts, so the smoke
    can prove discovery never falls back to provider.test or inference. All
    requests are 127.0.0.1 only; no external provider or DNS is used.
    """

    daemon_threads = True
    block_on_close = False

    def __init__(self):
        super().__init__(("127.0.0.1", 0), DiscoveryHandler)
        self.lock = threading.Lock()
        self.requests = []
        self.media_calls = 0
        self.near_limit_body_bytes = 0


class DiscoveryHandler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        with self.server.lock:
            self.server.media_calls += 1
        self.send_response(405)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self):
        self.connection.settimeout(5)
        with self.server.lock:
            self.server.requests.append(
                (self.path, self.headers.get("Authorization", "")))
        if self.path.endswith("/slow/models"):
            time.sleep(1.5)
        slow_page = None
        if self.path.startswith("/slow-pages/models"):
            match = re.search(r'[?&]after_id=([0-9]+)(?:&|$)', self.path)
            slow_page = int(match.group(1)) + 1 if match else 1
            # Seven responsive pages exceed the old 30 s Bridge timeout while
            # remaining below Core's 30 s idle and 120 s total discovery bounds.
            time.sleep(5)
        if self.path.endswith("/error/models"):
            self.send_response(500)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if slow_page is not None:
            payload = {'data': [{'id': f'slow-page-model-{slow_page}'}],
                       'has_more': slow_page < 7}
            if slow_page < 7:
                payload['last_id'] = str(slow_page)
        elif self.path.endswith("/near-limit/models"):
            payload = {'object': 'list', 'data': near_limit_discovery_models()}
        elif self.path.endswith("/empty/models"):
            payload = {"object": "list", "data": []}
        else:
            payload = {"object": "list", "data": [
                {"id": "long-model-" + "x" * 90,
                 "display_name": "<img src=x onerror=window.__smokeDiscoveryXss=1>"},
                {"id": "second-model",
                 "display_name": "<script>alert(1)</script>"},
            ]}
        body = json.dumps(payload, separators=(',', ':')).encode()
        if self.path.endswith("/near-limit/models"):
            with self.server.lock:
                self.server.near_limit_body_bytes = len(body)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(body)
