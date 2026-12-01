#!/usr/bin/env python3
"""Production Web UI smoke using browser_smoke's isolated fixture (five historical
requests plus real auto-success and expected-503 failure terminal requests gated by
the team v10 UI).

No build, install, real account or provider. Temporary state and evidence stay
under tmp/ui-smoke-webui-*. Direct RPC only prepares or verifies fixture state.
"""

import argparse
import base64
import contextlib
import hashlib
import json
import os
import re
import secrets
import sys
import tempfile
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import browser_smoke as base
from browser_smoke_anthropic_thinking import (MODE as ANTHROPIC_THINKING_DISPLAY_MODE, AnthropicFixture,
                                              exercise_thinking_display, write_config as write_anthropic_display_config)
from browser_smoke_provider_continuation import (
    MODES as PROVIDER_CONTINUATION_MODES,
    exercise_dynamic_tools_settings,
    exercise_provider_continuation_settings,
)
from browser_smoke_search_allow import exercise_search_allow
from browser_smoke_session_controls import (APPROVAL_DOCK_MODE, AUTO_TITLE_MODE, CHROME_PRUNE_MODE, GOAL_MODE, THINKING_MODE,
                                            exercise_approval_dock, exercise_automatic_title, exercise_chrome_prune,
                                            exercise_goal, exercise_thinking,
                                            assert_model_calls, login_and_create, mock_replies, wait_idle)

# Required operator capabilities for this fixture; unrelated additions are allowed.
FULL_WIRING_REQUIRED_CAPABILITIES = (
    'session.create', 'session.list', 'session.get', 'session.events',
    'session.submit', 'session.command', 'session.stop', 'session.resume',
    'session.state', 'session.metadata', 'session.archive', 'session.delete',
    'session.restore', 'tool.verification.list', 'tool.verification.submit',
    'session.transcript', 'session.replay', 'session.export',
    'session.export.options', 'session.export.cancel', 'session.export.status',
    'session.asset', 'approval.list', 'approval.decide', 'provider.info',
    'provider.catalog', 'provider.test', 'provider.settings.get',
    'provider.settings.save', 'provider.settings.reset', 'session.configuration',
    'session.model.select', 'session.prompt.set', 'team.get', 'team.member.create',
    'team.member.list', 'team.member.stop', 'team.member.invoke',
    'team.message.send', 'team.message.list', 'team.task.save', 'team.task.list',
    'team.task.claim_next', 'team.board.list', 'team.board.acquire',
    'team.board.put', 'team.board.release', 'team.board.history', 'session.plan.get',
    'tasknode.list', 'tasknode.reminder.configure', 'team.task.redispatch',
    'provider.settings.credentials', 'team.member.tools', 'team.member.kb_proposal',
    'provider.models.discover',
    'tool.executors.discover', 'plugin.status', 'plugin.restart',
    'team.completion.list', 'ingress.info', 'ingress.settings.get',
    'ingress.settings.save', 'ingress.settings.reset', 'workspace.settings.get',
    'workspace.settings.save', 'workspace.settings.reset', 'kb.observe',
    'kb.categories', 'kb.tags', 'kb.items', 'kb.evidence', 'kb.relations',
    'kb.revisions', 'kb.search', 'kb.proposals', 'kb.review', 'kb.merge',
    'kb.merge.apply', 'grant.manage', 'kb.relation.incidents', 'kb.audit.list',
    'kb.scope.archive', 'kb.export', 'kb.audit.get', 'harness.settings.get',
    'harness.settings.save', 'harness.settings.reset',
    'approval.inspect', 'approval.window',
    'automation.delete', 'automation.list', 'automation.runs',
    'automation.save', 'automation.set_enabled',
    'grant.cross_workspace', 'grant.model_global_kb', 'grant.model_global_kb.write',
    'grant.session_artifacts', 'grant.session_history', 'grant.session_history.session_lifetime',
    'grant.workspace_roots',
    'job.cancel', 'job.list', 'job.output', 'job.status', 'job.wait',
    'kb.audit.actor_filter',
    'kb.merge.candidate.active', 'kb.merge.candidate.apply', 'kb.merge.candidate.content',
    'kb.merge.candidate.edits', 'kb.merge.candidate.list', 'kb.merge.candidate.organize',
    'kb.merge.candidate.organize.cancel', 'kb.merge.candidate.organize.get',
    'kb.merge.candidate.organize.list', 'kb.merge.candidate.plan', 'kb.merge.candidate.preview',
    'kb.merge.candidate.review', 'kb.merge.candidate.review.content',
    'kb.merge.collection.query', 'kb.merge.source.items', 'kb.merge.sources',
    'kb.model_global.implicit_read', 'kb.relation.graph', 'kb.relation.query',
    'kb.revision.content', 'kb.revision.get', 'kb.revision.query',
    'question.answer', 'question.cancel', 'question.list',
    'session.document_grant', 'session.event.get',
    'session.goal.create', 'session.goal.get', 'session.goal.update',
    'session.input.images', 'session.list.page', 'session.permission.set',
    'session.progress.get', 'session.progress.history', 'session.progress.save',
    'session.search', 'session.search.page', 'session.settings.live',
    'session.skills', 'session.skills.read', 'session.state.window',
    'session.thinking.set', 'session.title.set',
    'session.transcript.artifacts', 'session.transcript.preview', 'session.transcript.window',
    'team.completion.wake', 'team.manual_completion.wake', 'team.member.observe',
    'team.member.task_invoke', 'team.message.wake', 'team.mode.set',
    'tool.verification.acknowledge',
    'workspace.archive', 'workspace.get', 'workspace.list', 'workspace.restore',
)

SSH_OPTIONAL_CAPABILITIES = (
    ('ssh.exec', 'PA_SMOKE_EXPECT_SSH_EXEC'),
    ('ssh.write', 'PA_SMOKE_EXPECT_SSH_WRITE'),
)


def full_wiring_ssh_optional_capabilities(env=None):
    source_env = os.environ if env is None else env
    return {
        cap for cap, env_name in SSH_OPTIONAL_CAPABILITIES
        if source_env.get(env_name) == '1'
    }

# Focused, opt-in H-02 acceptance: no effect on the default full smoke.
SKILLS_ENV = 'PA_SMOKE_SKILLS'
JOBS_ENV = 'PA_SMOKE_JOBS'
QUESTIONS_ENV = 'PA_SMOKE_QUESTIONS'
ACTIVITY_STATUS_MODE = 'PA_SMOKE_ACTIVITY_STATUS'
FORM_ALIGNMENT_MODE = 'PA_SMOKE_FORM_ALIGNMENT'
SEARCH_ALLOW_MODE = 'PA_SMOKE_SEARCH_ALLOW'
SKILLS_PROJECT_BODY_V1 = 'PROJECT-BODY-V1 browser fixture'
SKILLS_PROJECT_BODY_V2 = 'PROJECT-BODY-V2 browser fixture'
SKILLS_USER_BODY = 'USER-BODY browser fixture'
SKILLS_EXTRA_BODY = 'EXTRA-BODY browser fixture'


def skills_manifest(description, body, name='demo'):
    return (
        '---\n'
        'name: ' + name + '\n'
        'description: ' + json.dumps(description) + '\n'
        '---\n'
        + body + '\n'
    )


def install_skills_fixture(temp):
    """Create only temporary user/project/extra skills roots and return paths."""
    home = Path(temp) / 'home'
    workspace = Path(temp) / 'workspace'
    project_root = workspace / '.agents' / 'skills'
    user_root = home / '.agents' / 'skills'
    extra_root = Path(temp) / 'extra-skills'
    for root in (project_root, user_root, extra_root):
        (root / 'demo' / 'references').mkdir(parents=True, exist_ok=True)
        (root / 'hidden').mkdir(parents=True, exist_ok=True)
    (project_root / 'demo' / 'SKILL.md').write_text(
        skills_manifest('PROJECT-INDEX-V1', SKILLS_PROJECT_BODY_V1), encoding='utf-8')
    (project_root / 'demo' / 'references' / 'example.md').write_text(
        'PROJECT-RESOURCE-V1', encoding='utf-8')
    (project_root / 'demo' / 'scripts').mkdir(parents=True, exist_ok=True)
    (project_root / 'demo' / 'scripts' / 'run.sh').write_text(
        '#!/bin/sh\nprintf executed > ../../../skill-executed\n', encoding='utf-8')
    (user_root / 'demo' / 'SKILL.md').write_text(
        skills_manifest('USER-INDEX <img src=x onerror=window.__smokeSkillsXss=1>', SKILLS_USER_BODY),
        encoding='utf-8')
    (extra_root / 'demo' / 'SKILL.md').write_text(
        skills_manifest('EXTRA-INDEX', SKILLS_EXTRA_BODY), encoding='utf-8')
    (extra_root / 'hidden' / 'SKILL.md').write_text(
        skills_manifest('HIDDEN-INDEX', 'HIDDEN-BODY', 'hidden'), encoding='utf-8')
    return {'home': home, 'workspace': workspace, 'project': project_root,
            'user': user_root, 'extra': extra_root}


def append_skills_config(path, roots):
    disabled = json.dumps(['extra.team:hidden'])
    extra = json.dumps(str(roots['extra']))
    with Path(path).open('a', encoding='utf-8') as stream:
        stream.write('\n[runtime.skills]\n')
        stream.write('disabled = ' + disabled + '\n')
        stream.write('\n[runtime.skills.extra_dirs]\n')
        stream.write('team = ' + extra + '\n')


def skills_fixture_enabled():
    return os.environ.get(SKILLS_ENV) == '1'


def jobs_fixture_enabled():
    return os.environ.get(JOBS_ENV) == '1'


def questions_fixture_enabled():
    return os.environ.get(QUESTIONS_ENV) == '1'




def model_binding_matches(label, diagnostic):
    return ("(() => {const binding=document.querySelector('#model-binding');"
            f"return binding?.textContent==={json.dumps(label)}&&binding.title==={json.dumps(diagnostic)};"
            "})()")


class Browser:
    def __init__(self, driver, report):
        self.driver, self.report = driver, report

    def js(self, script, *args):
        return self.driver.execute_script(script, script_args=args, sandbox=None, script_timeout=10000)

    def static_resources(self, view_prefix):
        return self.js("""
          const resources=performance.getEntriesByType('resource').filter(entry=>{
            const url=new URL(entry.name);
            return url.origin===location.origin&&url.pathname.startsWith('/static/');
          });
          return {requests:resources.length,
            decoded_bytes:resources.reduce((sum,entry)=>sum+entry.decodedBodySize,0),
            modules:resources.map(entry=>new URL(entry.name).pathname)
              .filter(path=>path.startsWith(arguments[0])&&path.endsWith('.mjs')).sort()};
        """, view_prefix)

    def set_page_zoom(self, scale):
        with self.driver.using_context(self.driver.CONTEXT_CHROME):
            self.driver.execute_script("window.gBrowser.selectedBrowser.browsingContext.fullZoom = arguments[0];",
                                       script_args=[scale])

    def check(self, label, expression):
        self.report['stage'] = label
        result = base.wait_for(label, lambda: self.js('return (' + expression + ');'))
        self.report['checks'].append(label)
        return result

    def navigate_panel(self, selector):
        # Compact sidebar disclosures are opened through their real icon first.
        disclosure = self.js("const e=document.querySelector(arguments[0]);const p=e?.closest('#create-session-form,#session-search-panel');return p&&p.hidden?p.id:null;", selector)
        if disclosure == 'create-session-form':
            self.click('#create-session-toggle')
        elif disclosure == 'session-search-panel':
            self.click('#session-search-toggle')
        # Controls moved into the inspector must be reached through the visible drawer and tab.
        if self.js("return document.querySelector(arguments[0])?.closest('#inspector')?.hidden===true;", selector):
            self.click('#inspector-toggle')
        # A control in an inactive subtab is reached through its real tab button.
        panel = self.js("const e=document.querySelector(arguments[0]);const p=e?.closest('[data-tab-panel]');return p&&!p.hidden&&p.dataset.tabActive!=='true'?p.id:null;", selector)
        if panel:
            self.click('[data-panel-target=' + json.dumps(panel) + ']')
        # Advanced settings and diagnostics remain available through their real
        # disclosures. Open ancestors outside-in instead of bypassing the UI
        # with a synthetic click on an invisible control.
        disclosures = self.js("""const e=document.querySelector(arguments[0]);
          const ids=[];let d=e?.closest('details:not([open])');
          const summary=e?.closest('summary');
          if(summary&&d===summary.parentElement)d=d.parentElement?.closest('details:not([open])');
          while(d){if(d.id)ids.unshift(d.id);d=d.parentElement?.closest('details:not([open])');}
          return ids;""", selector)
        from marionette_driver.by import By
        for disclosure in disclosures:
            summary = '#' + disclosure + ' > summary'
            self.report['stage'] = 'open disclosure ' + disclosure
            base.wait_for(self.report['stage'], lambda: self.js(
                'const e=document.querySelector(arguments[0]);return !!e&&e.getClientRects().length>0;', summary))
            self.driver.find_element(By.CSS_SELECTOR, summary).click()

    def reveal_extra_tab(self, selector):
        if self.js("return document.querySelector(arguments[0])?.closest('#inspector-extra-tabs')?.hidden === true;", selector):
            self.click('#inspector-more')

    def click(self, selector):
        self.navigate_panel(selector)
        if selector.endswith(' > summary'):
            panel_id = selector.removesuffix(' > summary').removeprefix('#')
            tab_selector = '[data-panel-target=' + json.dumps(panel_id) + ']'
            if self.js('return !!document.querySelector(arguments[0]);', tab_selector):
                selector = tab_selector
        self.reveal_extra_tab(selector)
        from marionette_driver.by import By
        self.report['stage'] = 'click ' + selector
        try:
            base.wait_for(self.report['stage'], lambda: self.js(
                'const e=document.querySelector(arguments[0]);return !!e&&!e.disabled&&e.getClientRects().length>0;', selector))
            self.driver.find_element(By.CSS_SELECTOR, selector).click()
        except Exception as error:
            raise RuntimeError('click ' + selector + ' failed: ' + type(error).__name__ + ': ' + str(error)) from error

    def js_click(self, selector):
        # Dynamic lists may rerender between find_element and click; click the
        # current node atomically inside the page after visibility is proven.
        self.navigate_panel(selector)
        self.reveal_extra_tab(selector)
        self.report['stage'] = 'js click ' + selector
        base.wait_for(self.report['stage'], lambda: self.js(
            'const e=document.querySelector(arguments[0]);return !!e&&!e.disabled&&e.getClientRects().length>0;',
            selector))
        self.js('const e=document.querySelector(arguments[0]);if(!e)return false;e.click();return true;', selector)

    def open_menu(self):
        self.report['stage'] = 'open app menu'
        if not self.js("return document.querySelector('#app-menu')&&document.querySelector('#app-menu').hidden===false;"):
            self.js("document.querySelector('#app-menu-btn').click();return true;")
        base.wait_for('app menu open', lambda: self.js(
            "return document.querySelector('#app-menu')&&document.querySelector('#app-menu').hidden===false;"))

    def open_workspace_management(self):
        if self.js("return document.querySelector('#session-sidebar').classList.contains('collapsed');"):
            self.click('#sidebar-toggle')
        if not self.js("return document.querySelector('#workbench-management').open;"):
            self.click('#workbench-management > summary')

    def close_workspace_management(self):
        if self.js("return document.querySelector('#workbench-management').open;"):
            self.click('#workbench-management > summary')

    def open_workspace_settings(self, *, js=False):
        (self.menu_click_js if js else self.menu_click)('#settings-btn')

    def set_settings_scroll(self, top):
        actual = self.js("""const body=document.querySelector('#settings-dialog > .settings-body');
          body.scrollTop=arguments[0];return body.scrollTop;""", top)
        base.require(abs(actual - top) < 1, f'settings body did not scroll to {top}: {actual}')
        return actual

    def menu_click(self, selector):
        self.report['stage'] = 'menu click ' + selector
        self.open_menu()
        self.click(selector)

    def menu_click_js(self, selector):
        self.report['stage'] = 'menu js click ' + selector
        self.open_menu()
        self.js("const e=document.querySelector(" + json.dumps(selector) + ");if(e)e.click();return true;")

    def schedule_click(self, selector):
        """Click after the WebDriver script reply, so a native confirm/beforeunload
        dialog does not deadlock the command that triggers it."""
        self.report['stage'] = 'scheduled click ' + selector
        self.js("setTimeout(()=>{const e=document.querySelector(" + json.dumps(selector) + ");if(e)e.click();},60);")

    def take_alert(self, accept=False, timeout=10):
        from marionette_driver.errors import NoAlertPresentException
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                alert = self.driver.switch_to_alert()
                text = alert.text
                if accept:
                    alert.accept()
                else:
                    alert.dismiss()
                time.sleep(0.15)
                return text
            except NoAlertPresentException:
                time.sleep(0.05)
        raise RuntimeError('expected native alert did not appear')

    def type(self, selector, text):
        self.navigate_panel(selector)
        from marionette_driver.by import By
        self.report['stage'] = 'type ' + selector
        # A restored session may render before the action releases its controls.
        # Native file selection may send keys to a file input without a layout box.
        base.wait_for(self.report['stage'], lambda: self.js(
            'const e=document.querySelector(arguments[0]);return !!e&&!e.disabled;', selector))
        self.driver.find_element(By.CSS_SELECTOR, selector).send_keys(text)

    def select(self, selector, value):
        self.navigate_panel(selector)
        # WebDriver handles native option activation specially: only the parent
        # select needs a layout box, not the collapsed popup's option node.
        from marionette_driver.by import By
        self.report['stage'] = 'select ' + selector + ' ' + value
        base.wait_for(self.report['stage'], lambda: self.js('const e=document.querySelector(arguments[0]);return e&&!e.disabled&&e.getClientRects().length>0;', selector))
        self.driver.find_element(By.CSS_SELECTOR, selector + ' option[value=' + json.dumps(value) + ']').click()
        self.check('selected ' + selector + ' ' + value,
                   'document.querySelector(' + json.dumps(selector) + ').value===' + json.dumps(value))

    def panel(self, selector):
        if self.js("return document.querySelector('#inspector').hidden;"):
            self.click('#inspector-toggle')
        if not self.js('return document.querySelector(arguments[0]).open;', selector):
            # The target may live in the primary navigation or under More tools.
            self.click('[data-panel-target=' + json.dumps(selector[1:]) + ']')

    def inspect_pending_approval(self):
        def inspect():
            return self.js("""
              const dock=document.querySelector('#pending-approval-dock');
              const allow=dock?.querySelector('button[data-decision="allow"]');
              if(dock?.hidden||!allow)return false;
              if(!allow.disabled)return true;
              const inspect=[...dock.querySelectorAll('button')].find(b=>b.textContent==='查看本条审批详情');
              if(inspect&&!inspect.disabled)inspect.click();
              return false;
            """)
        base.wait_for('explicit approval inspection enables Allow', inspect)

    def close_inspector(self):
        if not self.js("return document.querySelector('#inspector').hidden;"):
            self.click('#inspector-close')

    def text(self, selector):
        return self.js('return document.querySelector(arguments[0]).textContent;', selector)

    def snapshot(self, output, name, width, height, verify=False, follow_bottom=True, *, preserve_scroll=False):
        if not preserve_scroll:
            self.driver.set_window_rect(width=width, height=height)
            self.js("window.scrollTo(0,0); const e=document.querySelector('#conversation-scroll');if(e&&arguments[0])e.scrollTop=e.scrollHeight;", follow_bottom)
        if verify:
            self.check(name + ' no horizontal overflow',
                       'document.documentElement.scrollWidth<=document.documentElement.clientWidth+1')
            self.report.setdefault('viewport', {})[name + ' width'] = self.js('return window.innerWidth;')
            self.check(name + ' readable conversation and composer', "['#chat-title','#composer-input','#chat-meta'].every(s=>{const e=document.querySelector(s),r=e.getBoundingClientRect();return r.width>=160&&r.height>=16&&getComputedStyle(e).fontSize!=='0px';})")
            if width == 420:
                self.check('narrow viewport', 'window.innerWidth<=500')
                self.report.setdefault('viewport', {})[name] = self.js('return window.innerWidth;')
        data = base64.b64decode(self.driver.screenshot(format='base64', full=not preserve_scroll), validate=True)
        base.require(data.startswith(b'\x89PNG\r\n\x1a\n'), 'screenshot is not PNG')
        path = output / (name + '.png')
        path.write_bytes(data)
        self.report['screenshots'].append(str(path.relative_to(base.ROOT)))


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


def observe(ui):
    ui.js(r"""
      window.__smokeNativeConfirm=window.__smokeNativeConfirm||window.confirm;
      window.smokeObservations={preview:false,previewSeparated:false,queue:false,errors:0,
        scripts:document.scripts.length,images:document.images.length,rpc:[],
        teamActivity:[],jobEvents:[],grantEvents:[],teamActivityHook:false};
      const o=window.smokeObservations;
      window.addEventListener('error',()=>o.errors++);
      window.addEventListener('unhandledrejection',()=>o.errors++);
      const page=window.wrappedJSObject || window;
      const oldError=page.console.error;
      page.console.error=function(){o.errors++;return oldError.apply(this,arguments);};
      // Observe websocket-delivered team.activity frames at the app's JSON parse
      // boundary. This is Core broadcast evidence; the app handler and RPC calls
      // are untouched, and nothing is fabricated.
      try{
        const parseJson=page.JSON.parse;
        page.JSON.parse=function(text,reviver){
          const value=parseJson.apply(this,arguments);
          try{
            if(value&&value.method==="team.activity"&&value.params)o.teamActivity.push(value.params);
            if(value&&value.method==="grant.revoked"&&value.params)o.grantEvents.push(value.params);
            if(value&&(value.method==="job.started"||value.method==="job.finished")&&value.params){
              o.jobEvents.push({method:value.method,params:value.params});
            }
          }catch(error){}
          return value;
        };
        if(page.JSON.parse===parseJson)throw new Error("JSON.parse is not writable");
        o.teamActivityHook=true;
      }catch(error){o.teamActivityHookError=String(error&&error.message||error).slice(0,200);}
      // createRpc captures fetch at boot. Observe its serialization/decode boundary
      // without replacing requests, responses, application state, or UI actions.
      const stringify=page.JSON.stringify, decode=page.Response.prototype.json;
      const pendingRequests=new Map();
      page.JSON.stringify=function(value){
        const encoded=stringify.apply(this,arguments);
        if(value?.jsonrpc==='2.0'&&typeof value.method==='string'){
          const q=JSON.parse(encoded);
          // Evidence must never retain the one-time discovery key. The actual
          // request below is untouched; this only redacts the observed copy.
          const params=q.method==='provider.models.discover'&&q.params&&typeof q.params.api_key==='string'
            ?{...q.params,api_key:'[one-time key omitted]'}:q.params;
          const entry={id:q.id,method:q.method,params};
          o.rpc.push(entry);pendingRequests.set(q.id,entry);
        }
        return encoded;
      };
      page.Response.prototype.json=function(){
        const pending=decode.apply(this,arguments),http=this.status;
        pending.then(r=>{if(r?.jsonrpc==='2.0'){
          const entry=pendingRequests.get(r.id);
          if(entry){
            const snapshot=r.result===undefined?undefined:page.JSON.parse(stringify(r.result));
            entry.http=http;
            entry.result=entry.method==='session.asset'&&snapshot
              ?{...snapshot,data_base64:'[temporary archive bytes omitted]'}:snapshot;
            entry.error=r.error;pendingRequests.delete(r.id);
          }
        }},()=>{});
        return pending;
      };
      new MutationObserver(()=>{
        const p=document.querySelector('#preview-box'),t=document.querySelector('#preview-text');
        if(p&&!p.hidden&&t?.textContent.length){
          o.preview=true;
          if(t.textContent.includes('Browser smoke complete')&&
             !document.querySelector('#transcript-list').textContent.includes('Browser smoke complete'))o.previewSeparated=true;
        }
        if(document.querySelector('#queue-list li'))o.queue=true;
      }).observe(document.body,{subtree:true,childList:true,attributes:true,characterData:true});
    """)


SSH_HUMAN_CAPABILITIES = ('grant.remote_ssh', 'ssh.connections.list')

# The full-wiring gate tracks the live Core schema instead of a historical
# baseline. Keep this single value in lockstep with src/storage.rs
# DATABASE_SCHEMA_VERSION: the gate rejects an old Core and an unreviewed
# future schema alike, and reports both actual and expected.
FULL_WIRING_STORAGE_SCHEMA = 36


def full_wiring_storage_contract(info):
    """Require the live Core storage schema and its exact R08 SSH grant contract."""
    if not isinstance(info, dict):
        raise ValueError('full wiring requires a system.info object; actual ' + repr(info))
    schema = info.get('schema_version')
    if type(schema) is not int:
        raise ValueError('full wiring requires an integer storage schema; actual '
                         + repr(schema) + ', expected integer ' + str(FULL_WIRING_STORAGE_SCHEMA))
    caps = info.get('capabilities')
    if not isinstance(caps, list) or any(not isinstance(cap, str) for cap in caps):
        raise ValueError('full wiring requires a capability string list')
    if schema != FULL_WIRING_STORAGE_SCHEMA:
        raise ValueError('unsupported full wiring storage schema; actual ' + str(schema)
                         + ', expected ' + str(FULL_WIRING_STORAGE_SCHEMA) + ' (current Core schema)')
    if any(caps.count(cap) != 1 for cap in SSH_HUMAN_CAPABILITIES):
        raise ValueError('schema ' + str(schema)
                         + ' requires both exact SSH human capabilities once; actual ' + repr(caps))
    return schema, SSH_HUMAN_CAPABILITIES


def full_wiring_capability_contract(info: dict[str, Any], env: dict[str, str] | None = None) -> None:
    """Check the observed operator response, including opt-in capability groups."""
    from browser_smoke_input_document_previews import PREVIEW, preview_capability

    _, ssh_human_caps = full_wiring_storage_contract(info)
    caps = set(info['capabilities'])
    base.require(len(caps) == len(info['capabilities']), 'duplicate full wiring capabilities')
    settings = os.environ if env is None else env
    ssh_optional = full_wiring_ssh_optional_capabilities(settings)
    unexpected_ssh = (caps & {cap for cap, _ in SSH_OPTIONAL_CAPABILITIES}) - ssh_optional
    base.require(not unexpected_ssh, f'unexpected optional SSH capabilities: {sorted(unexpected_ssh)}')
    required = {*FULL_WIRING_REQUIRED_CAPABILITIES, *ssh_human_caps, *ssh_optional}

    office = 'session.artifact.office_preview'
    office_expected = settings.get('PA_SMOKE_EXPECT_OFFICE_PREVIEW') == '1' or office in caps
    if office_expected:
        required.add(office)
    pdf = {'session.artifact.preview', 'session.artifact.preview.cancel'}
    pdf_expected = office_expected or settings.get('PA_SMOKE_EXPECT_PDF_PREVIEW') == '1' or bool(pdf & caps)
    if pdf_expected:
        required.update(pdf)

    upload_actions = ('begin', 'chunk', 'finish', 'status', 'cancel', 'list')
    images = {'session.input.image_uploads', *('session.image_upload.' + method for method in upload_actions)}
    if settings.get('PA_SMOKE_EXPECT_IMAGE_UPLOADS') == '1' or images & caps:
        required.update(images)
    documents = {'session.input.document_uploads', *('session.document_upload.' + method for method in upload_actions)}
    if settings.get('PA_SMOKE_EXPECT_DOCUMENT_UPLOADS') == '1' or documents & caps:
        required.update(documents)
        required.add('session.input.documents.page')

    input_preview_expected = settings.get('PA_SMOKE_EXPECT_INPUT_DOCUMENT_PREVIEWS') == '1' or PREVIEW in caps
    base.require(not input_preview_expected or pdf_expected, 'input document previews require the PDF renderer')
    missing = required - caps
    base.require(not missing, f'missing full wiring capabilities: {sorted(missing)}')
    base.require(preview_capability(info, input_preview_expected, office_expected),
                 'input document preview capability payload differs')


def ssh_grants_fixture_enabled():
    return os.environ.get('PA_SMOKE_SSH_GRANTS') == '1'


def install_ssh_grants_fixture(temp, config):
    """Safe public metadata only; any unexpected SSH launch leaves a marker."""
    root = Path(temp)
    program = root / 'ssh-must-not-run'
    marker = root / 'unexpected-ssh-launch'
    program.write_text('#!/bin/sh\ntouch "$(dirname "$0")/unexpected-ssh-launch"\nexit 97\n', encoding='utf-8')
    program.chmod(0o700)
    kind = b'ssh-ed25519'
    blob = len(kind).to_bytes(4, 'big') + kind + (32).to_bytes(4, 'big') + bytes(32)
    key = base64.b64encode(blob).decode('ascii')
    fingerprint = 'SHA256:' + base64.b64encode(hashlib.sha256(blob).digest()).decode('ascii').rstrip('=')
    text = ('\n[ssh]\nssh_program = ' + json.dumps(str(program))
            + '\n[ssh.connections.smoke_reader]\nhost = "ssh.invalid"\nport = 22\nuser = "reader"'
            + '\nidentity_file = ' + json.dumps(str(root / 'credential-must-not-be-read'))
            + '\nhost_key_type = "ssh-ed25519"\nhost_key_base64 = ' + json.dumps(key)
            + '\nhost_key_sha256 = ' + json.dumps(fingerprint)
            + '\nauthorization_scope = "account_readonly"\n')
    with Path(config).open('a', encoding='utf-8') as output:
        output.write(text)
    return fingerprint


def exercise_ssh_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Real Core grant RPC and production UI; never submit a model or SSH call."""
    report['stage'] = 'SSH account read grants'
    with fixture.lock:
        before = (fixture.count, fixture.probes)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('SSH login ready', "!document.querySelector('#app-view').hidden")
    ssh_info = ui.js("return window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result??null;")
    ssh_schema, ssh_caps = full_wiring_storage_contract(ssh_info)
    base.require(ssh_schema == FULL_WIRING_STORAGE_SCHEMA and ssh_caps == SSH_HUMAN_CAPABILITIES,
                 'SSH grant mode requires the current supported schema and both exact capabilities')
    ui.type('#session-title', 'SSH consumer')
    ui.click('#create-session-btn')
    ui.check('SSH consumer created', "document.querySelector('#chat-title').textContent==='SSH consumer'")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#ssh-grants').open=true;return true;")
    ui.check('SSH metadata refresh available', "!document.querySelector('#ssh-grants').hidden&&!document.querySelector('#ssh-grant-refresh').disabled")
    ui.click('#ssh-grant-refresh')
    ui.check('SSH starts ungranted with full safe target and unchecked confirmation', """(() => {
      const row=document.querySelector('#ssh-grant-connections .card');
      const source=window.smokeObservations.rpc.findLast(c=>c.method==='ssh.connections.list')?.result?.connections?.[0];
      return source&&row&&['smoke_reader','ssh.invalid','reader','22',source.host_key_sha256,'该远端账号全部可读路径'].every(s=>row.textContent.includes(s))
        &&!row.querySelector('input').checked&&row.querySelector('button').disabled
        &&!document.querySelector('#ssh-grant-list li')&&!document.body.textContent.includes('credential-must-not-be-read');
    })()""")
    ui.driver.set_window_rect(width=450, height=900)
    ui.js("document.querySelector('[data-ssh-confirm]').scrollIntoView({block:'center'});return true;")
    ui.check('SSH narrow confirmation is visible and clickable', """(() => {
      const e=document.querySelector('[data-ssh-confirm]'),r=e.getBoundingClientRect();
      return innerWidth===450&&document.documentElement.scrollWidth<=innerWidth+1
        &&r.left>=0&&r.right<=innerWidth&&r.top>=0&&r.bottom<=innerHeight
        &&document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)===e;
    })()""")
    ui.click('[data-ssh-confirm]')
    ui.js("document.querySelector('[data-ssh-grant]').scrollIntoView({block:'center'});return true;")
    ui.check('SSH narrow grant is visible and clickable', """(() => {
      const e=document.querySelector('[data-ssh-grant]'),r=e.getBoundingClientRect();
      return !e.disabled&&r.left>=0&&r.right<=innerWidth&&r.top>=0&&r.bottom<=innerHeight
        &&document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)===e;
    })()""")
    ui.snapshot(output, 'ssh-grant-narrow', 450, 900, preserve_scroll=True)
    ui.click('[data-ssh-grant]')
    ui.check('SSH explicit grant binds current configuration and account read scope', """(() => {
      const c=window.smokeObservations.rpc.findLast(c=>c.method==='grant.grant'&&c.params.target==='remote_ssh');
      return c?.params.confirm===true&&c.params.connection_id==='smoke_reader'&&c.params.scopes.join(',')==='read'
        &&c.params.expected_configuration_sha256===c.result?.grants?.[0]?.source?.configuration_sha256
        &&document.querySelectorAll('#ssh-grant-list li').length===1&&!document.querySelector('[data-ssh-revoke]').disabled;
    })()""")
    ui.js("document.querySelector('[data-ssh-revoke]').scrollIntoView({block:'center'});return true;")
    ui.check('SSH narrow revoke is visible and clickable', """(() => {
      const e=document.querySelector('[data-ssh-revoke]'),r=e.getBoundingClientRect();
      return !e.disabled&&r.left>=0&&r.right<=innerWidth&&r.top>=0&&r.bottom<=innerHeight
        &&document.elementFromPoint(r.x+r.width/2,r.y+r.height/2)===e;
    })()""")
    ui.snapshot(output, 'ssh-revoke-narrow', 450, 900, preserve_scroll=True)
    ui.click('[data-ssh-revoke]')
    ui.check('SSH revoke clears effective grant and resets confirmation', "!document.querySelector('#ssh-grant-list li')&&!document.querySelector('#ssh-grant-refresh').disabled&&!document.querySelector('[data-ssh-confirm]').checked")
    ui.check('SSH mode never invokes a model or SSH operation', "!window.smokeObservations.rpc.some(c=>['session.submit','session.resume','session.command','ssh.sources','ssh.read','ssh.list'].includes(c.method))")
    with fixture.lock:
        base.require((fixture.count, fixture.probes) == before, 'SSH grants issued provider HTTP requests')
    base.require(not (Path(temp) / 'unexpected-ssh-launch').exists(), 'SSH grant mode launched SSH')
    report['ssh_grants'] = {'explicit_grant': True, 'explicit_revoke': True, 'model_requests': 0,
                            'ssh_launches': 0, 'window_width': 450,
                            'screenshots': ['ssh-grant-narrow.png', 'ssh-revoke-narrow.png']}


def check_activity_status(ui, state, text, *, in_tools=False, reduced_motion=False):
    expected = json.dumps({'state': state, 'text': text, 'inTools': in_tools, 'reduced': reduced_motion})
    ui.check(f'activity {state}: main status and tools visibility', """((expected) => {
      const header=document.querySelector('#chat-meta'),status=document.querySelector('#activity-state');
      const inspector=document.querySelector('#inspector'),panel=document.querySelector('#activity-details');
      const shown=e=>!!e?.getClientRects().length;
      return shown(header) && (expected.state==='idle'||header.textContent.includes(expected.text))
        && status?.dataset.state===expected.state && status.textContent===expected.text && inspector.contains(panel)
        && (shown(status)===expected.inTools) && (!expected.inTools || panel.dataset.tabActive==='true')
        && matchMedia('(prefers-reduced-motion: reduce)').matches===expected.reduced
        && getComputedStyle(header).animationName==='none';
    })(""" + expected + ')')


def exercise_activity_status(ui, endpoint, token, fixture, report):
    release = threading.Event()
    prompt = 'Activity status browser fixture'
    mock_replies(fixture, [((prompt,), None)], release)
    login_and_create(ui, endpoint, token, observe, 'Activity status')
    motion_pref = 'ui.prefersReducedMotion'
    ui.driver.set_pref(motion_pref, 0)
    check_activity_status(ui, 'idle', '空闲')
    ui.panel('#activity-details')
    check_activity_status(ui, 'idle', '空闲', in_tools=True)
    ui.close_inspector()

    try:
        ui.type('#composer-input', prompt)
        ui.click('#send-btn')
        base.wait_for('active run reached the held loopback reply', lambda: fixture.count == 1)
        check_activity_status(ui, 'running', '运行中')
        ui.panel('#activity-details')
        check_activity_status(ui, 'running', '运行中', in_tools=True)
        ui.close_inspector()
        ui.driver.set_pref(motion_pref, 1)
        check_activity_status(ui, 'running', '运行中', reduced_motion=True)
    finally:
        release.set()
    ui.driver.set_pref(motion_pref, 0)
    wait_idle(ui, 1)

    ui.panel('#activity-details')
    ui.click('#stop-immediate-btn')
    check_activity_status(ui, 'stopped', '已停止', in_tools=True)
    ui.close_inspector()
    check_activity_status(ui, 'stopped', '已停止')
    assert_model_calls(fixture, 1)
    report['activity_status'] = {'source': 'real Core/UI with loopback model', 'loopback_requests': 1,
                                 'reduced_motion': 'Firefox preference, while the same run was active'}


def exercise_form_alignment(ui, endpoint, token, fixture, output, report):
    login_and_create(ui, endpoint, token, observe, 'Form alignment')
    ui.open_workspace_settings()
    ui.click('#settings-tab-runtime')
    dimensions = []

    def budget_geometry():
        return ui.js("""const dialog=document.querySelector('#settings-dialog');
          const left=document.querySelector('#settings-runtime-max-turn-seconds').getBoundingClientRect();
          const right=document.querySelector('#settings-runtime-context-budget').getBoundingClientRect();
          return {width:innerWidth,left:left.top,right:right.top,columns:Math.abs(left.left-right.left)>10,
            intact:dialog.scrollWidth<=dialog.clientWidth+1&&document.documentElement.scrollWidth<=innerWidth+1};""")

    for width in (1280, 960, 790, 438):
        ui.driver.set_window_rect(width=width, height=900)
        values = budget_geometry()
        base.require(values['intact'], f'settings horizontally overflow at {values}')
        if width > 700:
            base.require(values['columns'] and abs(values['left'] - values['right']) <= 1,
                         f'budget inputs are not aligned at {values}')
        else:
            base.require(not values['columns'] and values['right'] > values['left'],
                         f'budget inputs should stack at {values}')
        dimensions.append(values)
    # Firefox enforces a minimum window width. Browser full-page zoom
    # changes the CSS layout viewport without resizing the host window.
    ui.set_page_zoom(ui.js("return innerWidth;") / 360)
    try:
        base.wait_for('phone-sized CSS viewport', lambda: ui.js('return innerWidth >= 320 && innerWidth < 400;'))
        values = budget_geometry()
        base.require(values['intact'] and not values['columns'] and values['right'] > values['left'],
                     f'budget inputs must stack without overflow at phone size: {values}')
        dimensions.append(values)
    finally:
        ui.set_page_zoom(1)
    ui.driver.set_window_rect(width=790, height=900)
    ui.click('#settings-runtime-context-budget-help-trigger')
    ui.check('opening help preserves same-row input alignment', """(() => {
      const left=document.querySelector('#settings-runtime-max-turn-seconds').getBoundingClientRect();
      const right=document.querySelector('#settings-runtime-context-budget').getBoundingClientRect();
      return !document.querySelector('#settings-runtime-context-budget-help').hidden&&Math.abs(left.top-right.top)<=1;
    })()""")
    ui.js("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('Escape dismisses field help without closing settings', "document.querySelector('#settings-runtime-context-budget-help').hidden&&document.querySelector('#settings-dialog').open")
    ui.js("document.querySelector('#settings-compaction-advanced').open=true;return true;")
    ui.check('advanced compaction checkboxes are grouped and keep native size', """(() => {
      const a=document.querySelector('#settings-compaction-l1-enabled'),b=document.querySelector('#settings-compaction-l2-enabled');
      const r=a.getBoundingClientRect();return a.closest('.settings-inline-checks')===b.closest('.settings-inline-checks')
        &&r.width>0&&Math.abs(r.width-r.height)<=1;
    })()""")
    ui.click('#settings-tab-kb')
    ui.js("document.querySelector('#settings-kb-audit-details').open=true;return true;")
    ui.check('audit inputs align even with a wrapping UUID label', """(() => {
      const actor=document.querySelector('#settings-kb-audit-actor'),item=document.querySelector('#settings-kb-audit-item-id');
      const a=actor.getBoundingClientRect(),b=item.getBoundingClientRect();
      return a.width>0&&b.width>0&&Math.abs(a.left-b.left)>10&&Math.abs(a.top-b.top)<=1;
    })()""")
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.click('#settings-tab-provider')
    ui.check('provider switches load from the settings tab',
             "!!document.querySelector('#settings-providers .settings-provider')")
    ui.js("""const card=document.querySelector('#settings-providers .settings-provider');
      if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
      return true;""")
    ui.check('provider switches share one aligned group', """(() => {
      const group=document.querySelector('#settings-providers .settings-toggle-group');
      const rows=[...document.querySelectorAll('#settings-providers .settings-toggle-row')];
      const switches=rows.map(row=>row.querySelector('input[type=checkbox]'));
      if(!group||rows.length<1||switches.some(input=>!input))return false;
      const right=switches[0].getBoundingClientRect().right;
      return switches.every(input=>Math.abs(input.getBoundingClientRect().right-right)<=1)
        && rows.every(row=>{
          const copy=row.querySelector('.settings-toggle-copy').getBoundingClientRect();
          const input=row.querySelector('input[type=checkbox]').getBoundingClientRect();
          return input.left>copy.left&&copy.width>80;
        });
    })()""")
    ui.js("document.querySelector('#settings-providers .settings-toggle-group').scrollIntoView({block:'center'});return true;")
    ui.snapshot(output, 'provider-switches-desktop', 1440, 1000, preserve_scroll=True)
    ui.driver.set_window_rect(width=450, height=900)
    ui.js("document.querySelector('#settings-providers .settings-toggle-group').scrollIntoView({block:'center'});return true;")
    ui.check('provider switches stay reachable without horizontal overflow at 450px', """(() => {
      const dialog=document.querySelector('#settings-dialog');
      const group=document.querySelector('#settings-providers .settings-toggle-group');
      const input=group.querySelector('input[type=checkbox]');
      const r=input.getBoundingClientRect(), d=dialog.getBoundingClientRect();
      return innerWidth<=520&&dialog.scrollWidth<=dialog.clientWidth+1
        &&r.width>0&&r.left>=d.left&&r.right<=Math.min(innerWidth,d.right);
    })()""")
    ui.snapshot(output, 'provider-switches-narrow', 450, 900, preserve_scroll=True)
    ui.driver.set_window_rect(width=1440, height=1000)
    assert_model_calls(fixture, 0)
    report['form_alignment'] = {'budget_geometry': dimensions, 'audit_actor_and_item_aligned': True,
                                'checkbox_native_size': True, 'provider_requests': 0}


def exercise(driver, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    base.reject_retired_kb_delete_modes()
    ui = Browser(driver, report)
    try:
        if ssh_grants_fixture_enabled():
            exercise_ssh_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get(SEARCH_ALLOW_MODE) == '1':
            exercise_search_allow(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get(FORM_ALIGNMENT_MODE) == '1':
            exercise_form_alignment(ui, endpoint, token, fixture, output, report)
        elif os.environ.get(ANTHROPIC_THINKING_DISPLAY_MODE) == '1':
            exercise_thinking_display(ui, endpoint, token, fixture, report, observe)
        elif any(os.environ.get(key) == '1' for key in PROVIDER_CONTINUATION_MODES):
            exercise_provider_continuation_settings(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_INPUT_DOCUMENT_PREVIEWS') == '1':
            from browser_smoke_input_document_previews import exercise_input_document_previews
            exercise_input_document_previews(ui, endpoint, token, workspace, downloads, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_DOCUMENT_UPLOADS') == '1':
            from browser_smoke_document_uploads import exercise_document_uploads
            exercise_document_uploads(ui, endpoint, token, workspace, downloads, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_ARTIFACTS') == '1':
            from browser_smoke_artifacts import exercise_artifacts
            exercise_artifacts(ui, endpoint, token, workspace, downloads, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_PRIMARY_IMAGE') == '1':
            from browser_smoke_images import exercise_primary_image
            exercise_primary_image(ui, endpoint, token, workspace, report, observe, fixture)
        elif any(os.environ.get(mode) == '1' for mode in ('PA_SMOKE_IMAGES', 'PA_SMOKE_IMAGE_UPLOADS')):
            from browser_smoke_images import exercise_images
            exercise_images(ui, endpoint, token, workspace, downloads, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_KB_GLOBAL_WRITE') == '1':
            from browser_smoke_kb_model_global_write import exercise_kb_model_global_write
            exercise_kb_model_global_write(ui, endpoint, token, workspace, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_KB_GLOBAL_READ') == '1':
            from browser_smoke_kb_model_global import exercise_kb_model_global
            exercise_kb_model_global(ui, endpoint, token, workspace, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_KB_MODEL_NEW') == '1':
            from browser_smoke_kb_model_new import exercise_kb_model_new
            exercise_kb_model_new(ui, endpoint, token, workspace, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_KB_ORGANIZATION') == '1':
            from browser_smoke_kb_organization import exercise_kb_organization
            exercise_kb_organization(ui, endpoint, token, workspace, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_KB_CROSS_WORKSPACE') == '1':
            from browser_smoke_kb_cross_workspace import exercise_kb_cross_workspace
            exercise_kb_cross_workspace(ui, endpoint, token, workspace, output, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_KB_ARCHIVE_MERGE') == '1':
            from browser_smoke_kb_archive_merge import exercise_kb_archive_merge
            exercise_kb_archive_merge(ui, endpoint, token, workspace, output, report, observe)
        elif os.environ.get('PA_SMOKE_KB_MERGE') == '1':
            from browser_smoke_kb_merge import exercise_kb_merge
            exercise_kb_merge(ui, endpoint, token, workspace, output, report, observe)
        elif os.environ.get('PA_SMOKE_KB_HISTORY') == '1':
            from browser_smoke_kb_history import exercise_kb_history
            exercise_kb_history(ui, endpoint, token, workspace, output, report, observe)
        elif skills_fixture_enabled():
            exercise_skills(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif jobs_fixture_enabled():
            exercise_jobs(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif questions_fixture_enabled():
            exercise_questions(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get(ACTIVITY_STATUS_MODE) == '1':
            exercise_activity_status(ui, endpoint, token, fixture, report)
        elif os.environ.get(CHROME_PRUNE_MODE) == '1':
            exercise_chrome_prune(ui, endpoint, token, Path(workspace), downloads, fixture, report, observe)
        elif os.environ.get(APPROVAL_DOCK_MODE) == '1':
            exercise_approval_dock(ui, endpoint, token, Path(workspace), fixture, report, observe, output)
        elif os.environ.get(GOAL_MODE) == '1':
            exercise_goal(ui, endpoint, token, fixture, report, observe)
        elif os.environ.get(THINKING_MODE) == '1':
            exercise_thinking(ui, endpoint, token, fixture, report, observe)
        elif os.environ.get(AUTO_TITLE_MODE) == '1':
            exercise_automatic_title(ui, endpoint, token, fixture, report, observe)
        elif os.environ.get('PA_SMOKE_PROGRESS') == '1':
            exercise_progress(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get('PA_SMOKE_AUTOMATIONS') == '1':
            exercise_automations(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get('PA_SMOKE_MEMBER_OBSERVATION') == '1':
            from browser_smoke_member_observation import exercise_member_observation
            exercise_member_observation(ui, endpoint, token, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_SESSION_GRANTS') == '1':
            exercise_history_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get('PA_SMOKE_WORKSPACE_LIFECYCLE') == '1':
            exercise_workspace_lifecycle(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get('PA_SMOKE_GRANTS') == '1':
            exercise_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get('PA_SMOKE_WORKSPACE_HISTORY') == '1':
            exercise_workspace_history(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get('PA_SMOKE_SEND_FAILURE') == '1':
            exercise_send_failure(ui, endpoint, token, workspace, fixture, output, report)
        elif os.environ.get('PA_SMOKE_HISTORY') == '1':
            exercise_history(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        else:
            exercise_ui(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
    except Exception:
        failed_stage = report['stage']
        report['traceback'] = traceback.format_exc()[-12000:]
        print(traceback.format_exc(), file=sys.stderr)
        # Capture current failure without altering session state or issuing RPC.
        with contextlib.suppress(Exception):
            report['dom'] = ui.js("""return Object.fromEntries(['chat-status','control-chips','run-active','runs-list','activity-state','run-failure-notice',
              'approvals-note','approvals-list','tool-outcome-notice',
              'audit-export-status','model-state','model-status','prompt-dirty','prompt-status','export-status',
              'goal-status','goal-phase','goal-used','goal-draft-note','thinking-status','thinking-note','thinking-effective',
              'settings-source','settings-status','settings-dirty','usage-empty','usage-body','usage-warning',
              'usage-remaining','transcript-list']
              .map(id=>[id,document.getElementById(id)?.textContent?.slice(0,20000)]));""")
        for name, width, height in [('failure-desktop',1440,1000),('failure-narrow',420,900)]:
            with contextlib.suppress(Exception):
                ui.snapshot(output, name, width, height)
        report['stage'] = failed_stage
        raise
    finally:
        with contextlib.suppress(Exception):
            evidence = ui.js('return window.smokeObservations;')
            (output / 'browser-evidence.json').write_text(json.dumps(evidence, ensure_ascii=False, indent=2)+'\n', encoding='utf-8')
            report['evidence'] = str((output / 'browser-evidence.json').relative_to(base.ROOT))



def exercise_skills(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Focused real-Core/Firefox H-02 acceptance. Never touches a real provider."""
    report['boundaries'] = {
        'provider': 'local loopback mock', 'real_s1': False, 'full_m5': False,
        'skills_fixture': 'temporary workspace + HOME + extra roots',
        'old_core_browser': False,
    }
    report['stage'] = 'skills: login'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('skills login and capability', "!document.querySelector('#app-view').hidden && (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.skills')")
    ui.type('#session-title', 'Skills browser acceptance')
    ui.click('#create-session-btn')
    ui.check('skills session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('skills session selected', "!!document.querySelector('#session-list .is-selected') && !document.querySelector('#composer-input').disabled")
    sid = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    base.require(isinstance(sid, str) and sid, 'skills session id missing')
    report['skills'] = {'session_id': sid}

    # Live catalog, source-qualified same-name entries and disabled filtering.
    from browser_smoke_workbench import Api
    api = Api(endpoint, token)
    scope = {'session_id': sid}

    def catalog():
        return api.rpc('session.skills', scope)

    def frozen_skills():
        return api.rpc('session.state', scope)['skills']

    def type_skill(command):
        ui.type('#composer-input', command)
        ui.click('#send-btn')

    ui.check('session has no skills panel or catalog request',
             "!document.querySelector('#skills-panel,[data-panel-target=skills-panel]')"
             "&&!window.smokeObservations.rpc.some(x=>x.method==='session.skills')")
    live = catalog()
    live_entries = live.get('catalog', {}).get('entries', [])
    by_id = {entry.get('id'): entry for entry in live_entries}
    base.require(set(by_id) == {'user:demo', 'project:demo', 'extra.team:demo'},
                 'live source-qualified ids differ')
    base.require(all(entry.get('name') == 'demo' for entry in live_entries),
                 'same-name fixture names differ')
    base.require('extra.team:hidden' in live['catalog'].get('disabled', []),
                 'disabled extra skill missing')
    base.require(not any(entry.get('id') == 'extra.team:hidden' for entry in live_entries),
                 'disabled extra skill leaked into entries')
    report['skills']['live_entries'] = [entry.get('id') for entry in live_entries]
    report['skills']['disabled'] = live['catalog'].get('disabled', [])
    count_before = fixture.count

    # Before any main request the frozen snapshot is explicitly unavailable.
    initial = frozen_skills()
    base.require(initial.get('available') is False and initial.get('reason') == 'no_main_request',
                 'skills snapshot must be unavailable before a main request')

    # Ambiguous bare name is a server refusal; it must not submit or start a run.
    ui.type('#composer-input', '/skill demo')
    ui.click('#send-btn')
    base.wait_for('ambiguous skill command observed', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='session.command'&&x.error);"))
    ambiguous = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.command'&&x.error);")
    base.require(ambiguous.get('error', {}).get('data', {}).get('code') == 'ambiguous',
                 'ambiguous skill refusal code differs')
    base.require(fixture.count == count_before, 'ambiguous skill invoked the provider')
    ui.check('ambiguous skill keeps the session and never becomes submit', """(() => {
      return window.smokeObservations.rpc.filter(x=>x.method==='session.submit').length===0
        && document.querySelector('#session-list .is-selected')?.dataset.sessionId===""" + json.dumps(sid) + """
        && !document.querySelector('#composer-input').disabled;
    })()""")
    ui.js("const e=document.querySelector('#composer-input');e.value='';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")

    # Canonical selection through the composer.
    type_skill('/skill project:demo')
    base.wait_for('canonical skill selection observed', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='session.command'&&x.result&&x.params.command==='/skill project:demo');"))
    selected = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.command'&&x.result&&x.params.command==='/skill project:demo');")
    base.require(selected.get('result', {}).get('selected_id') == 'project:demo', 'canonical selected_id differs')
    base.require(selected.get('result', {}).get('selection_only') is True
                 and selected.get('result', {}).get('queued') is True
                 and selected.get('result', {}).get('applies') == 'next_step',
                 'canonical selection response differs')
    base.require(selected.get('result', {}).get('command') == '/skill', 'canonical command marker differs')
    ui.check('canonical selection does not submit a model request',
             "!window.smokeObservations.rpc.some(x=>x.method==='session.submit')")
    base.require(fixture.count == count_before, 'canonical selection invoked the provider')

    base.require(catalog().get('selected_id') == 'project:demo', 'Core catalog lost selection')
    type_skill('/skill clear')
    base.wait_for('skills clear observed', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='session.command'&&x.result&&x.params.command==='/skill clear');"))
    cleared = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.command'&&x.result&&x.params.command==='/skill clear');")
    base.require(cleared['result'].get('selected_id') is None, 'clear selected_id differs')
    base.require(catalog().get('selected_id') is None, 'clear did not remove live selection')
    base.require(fixture.count == count_before, 'clear invoked the provider')

    # Select project again; the first main request must freeze current skills.
    type_skill('/skill project:demo')
    base.wait_for('second canonical selection observed', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='session.command'&&x.result&&x.params.command==='/skill project:demo').length>=2;"))
    ui.type('#composer-input', base.FIRST_INPUT)
    ui.click('#send-btn')
    base.wait_for('skills first main request approval', lambda: ui.js(
        "return !!document.querySelector('button[aria-label=\"允许当前待审批操作\"]');"))
    ui.type('.approval-actions textarea', 'Allow fixture write after skill snapshot')
    ui.inspect_pending_approval()
    ui.click('button[aria-label="允许当前待审批操作"]')
    base.wait_for('skills first main request completed', lambda: ui.js(
        "return document.querySelector('#run-active').textContent==='—';"))
    base.require(fixture.count == 3, 'skills selected main request provider count differs')
    report['checks'].append('skills selected main request uses exactly the fixture provider')

    frozen = frozen_skills()
    snapshot = frozen.get('rendered', '')
    base.require(frozen.get('available') is True and frozen.get('source') == 'last_main_request_snapshot'
                 and frozen.get('snapshot_event_id') and frozen.get('selection_event_id')
                 and frozen.get('rendered_sha256') == hashlib.sha256(snapshot.encode()).hexdigest()
                 and 'project:demo' in snapshot and SKILLS_PROJECT_BODY_V1 in snapshot,
                 'Core frozen snapshot metadata or rendered skill differs')
    report['skills']['snapshot_v1'] = {
        'contains_selected_probe': SKILLS_PROJECT_BODY_V1 in snapshot,
        'selection_event_id': frozen['selection_event_id'],
        'rendered_chars': len(snapshot),
    }

    project_manifest = Path(workspace) / '.agents' / 'skills' / 'demo' / 'SKILL.md'
    project_manifest.write_text(skills_manifest('PROJECT-INDEX-V2', SKILLS_PROJECT_BODY_V2), encoding='utf-8')
    base.require(any(e['id'] == 'project:demo' and e['description'] == 'PROJECT-INDEX-V2'
                     for e in catalog()['catalog']['entries']) and frozen_skills() == frozen,
                 'Core live metadata should change without changing frozen snapshot')
    base.require(not (Path(workspace) / 'skill-executed').exists(), 'skill script executed during UI flow')
    report['skills']['snapshot_frozen_after_live_edit'] = True

    # Settings/session surfaces are still intact after skills operations.
    ui.open_workspace_settings(js=True)
    base.wait_for('skills settings opens', lambda: ui.js("return document.querySelector('#settings-dialog')?.open===true;"))
    ui.click('#settings-tab-runtime')
    ui.navigate_panel('#settings-skills-disabled')
    ui.check('runtime settings exposes configured skills', """(() => {
      const fields=document.querySelector('#settings-skills-fields');
      return fields?.getClientRects().length>0
        && document.querySelector('#settings-skills-disabled').value.includes('extra.team:hidden')
        && [...document.querySelectorAll('#settings-skills-extra-list input')].some(e=>e.value==='team');
    })()""")
    ui.click('#settings-skills-advanced details > summary')
    ui.check('runtime diagnostics scope is visible',
             "document.querySelector('#settings-skills-diagnostic-scope').getClientRects().length>0"
             "&&document.querySelector('#settings-skills-diagnostic-scope').textContent.trim().length>0"
             "&&!document.querySelector('#settings-skills-diagnostics img, #settings-skills-diagnostics script')")
    ui.click('#settings-close')
    base.wait_for('skills settings closes', lambda: ui.js("return document.querySelector('#settings-dialog')?.open!==true;"))
    ui.check('skills operations preserve selected session', "document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(sid))

    # The contract itself is already in the session.state response; no new RPC.
    state_call = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.state'&&x.result);")
    contract = state_call['result']['configuration']
    for key in ('available', 'recovered', 'settings_valid', 'prompt_source', 'prompt_bytes', 'unavailable_reason'):
        base.require(key in contract, 'session.state.configuration missing ' + key)
    for key in ('context_window', 'context_window_source', 'max_output_tokens', 'vision', 'thinking', 'thinking_levels', 'default_thinking_level', 'tools'):
        base.require(key in contract['capabilities'], 'configuration.capabilities missing ' + key)
    report['skills']['configuration_contract'] = {
        'available': contract['available'], 'recovered': contract['recovered'],
        'settings_valid': contract['settings_valid'],
        'prompt_source': contract['prompt_source'], 'prompt_bytes': contract['prompt_bytes'],
        'unavailable_reason': contract['unavailable_reason'],
        'capabilities': sorted(contract['capabilities']),
    }

    # Current-session computed configuration comes only from the already loaded
    # session.state.configuration; opening this inspector panel sends no RPC.
    rpc_count_before = ui.js("return window.smokeObservations.rpc.length;")
    ui.panel('#model-panel')
    base.wait_for('computed configuration diagnostics loaded', lambda: ui.js(
        "return document.querySelector('#model-config-source').textContent.includes('session.state.configuration');"))
    ui.check('computed configuration fields are complete and text-only', """(() => {
      const byId=id=>document.querySelector('#model-config-'+id)?.textContent??'';
      return byId('available')==='true' && byId('recovered')==='true'
        && byId('settings_valid')==='true'
        && byId('prompt_source')!=='缺失' && byId('prompt_source').length>0
        && byId('prompt_bytes')!=='缺失' && /^\\d+$/.test(byId('prompt_bytes'))
        && (byId('unavailable_reason')==='null（无）'||byId('unavailable_reason')==='缺失')
        && ['context_window','context_window_source','max_output_tokens','vision','thinking','thinking_levels','default_thinking_level','tools']
          .every(k=>!!document.querySelector('#model-capabilities [data-capability="'+k+'"]'))
        && document.querySelectorAll('#model-capabilities [data-capability]').length>=8
        && !document.querySelector('#model-config-diagnostics img, #model-capabilities img');
    })()""")
    configuration = ui.js("""return (() => {
      const caps={};
      for(const row of document.querySelectorAll('#model-capabilities [data-capability]'))
        caps[row.dataset.capability]={text:row.querySelector('dd')?.textContent??'',label:row.querySelector('dt')?.textContent??'',missing:row.dataset.missing};
      return {source:document.querySelector('#model-config-source').textContent,
        available:document.querySelector('#model-config-available').textContent,
        recovered:document.querySelector('#model-config-recovered').textContent,
        settings_valid:document.querySelector('#model-config-settings_valid').textContent,
        prompt_source:document.querySelector('#model-config-prompt_source').textContent,
        prompt_bytes:document.querySelector('#model-config-prompt_bytes').textContent,
        unavailable_reason:document.querySelector('#model-config-unavailable_reason').textContent,
        caps};
    })()""")
    report['skills']['configuration'] = configuration
    base.require(configuration['prompt_bytes'].isdigit(), 'prompt_bytes is not a number')
    base.require(configuration['caps']['context_window']['text'].isdigit(), 'context_window is not shown')
    base.require(configuration['caps']['tools']['text'] in ('true','false'), 'tools is not shown')
    base.require(all(value['missing']=='false' for value in configuration['caps'].values()), 'known capability field missing')
    base.require(ui.js("return window.smokeObservations.rpc.length;") == rpc_count_before,
                 'computed configuration diagnostics issued a new RPC')
    report['checks'].append('computed configuration fields and capabilities')
    if not ui.js("return document.querySelector('#model-diagnostics').open;"):
        ui.click('#model-diagnostics > summary')
    ui.js("document.querySelector('#model-diagnostics').scrollIntoView({block:'start'});return true;")

    ui.driver.set_window_rect(width=438, height=900)
    base.wait_for('diagnostics narrow viewport', lambda: ui.js("return window.innerWidth<=500;"))
    ui.snapshot(output, 'narrow-dialog-configuration', 438, 900, verify=False)
    narrow_metrics = ui.js("""return (() => {
      const panel=document.querySelector('#model-config-diagnostics');
      return {innerWidth:window.innerWidth, docScroll:document.documentElement.scrollWidth,
        docClient:document.documentElement.clientWidth, configScroll:panel?.scrollWidth,
        configClient:panel?.clientWidth, source:document.querySelector('#model-config-source').textContent};
    })()""")
    report['skills']['narrow_metrics'] = narrow_metrics
    ui.check('configuration diagnostics at 438 has no horizontal overflow', """(() => {
      const panel=document.querySelector('#model-config-diagnostics');
      return window.innerWidth<=500 && !!panel
        && panel.scrollWidth<=panel.clientWidth+1
        && document.documentElement.scrollWidth<=window.innerWidth+1
        && document.querySelector('#model-config-source').textContent.includes('session.state.configuration');
    })()""")
    ui.close_inspector()
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-runtime')
    ui.navigate_panel('#settings-skills-disabled')
    ui.snapshot(output, 'narrow-dialog-skills', 438, 900, verify=False)
    ui.check('runtime skills form at 438 has no horizontal overflow', """(() => {
      const panel=document.querySelector('#settings-skills-advanced');
      return panel.open && panel.clientWidth>0 && panel.scrollWidth<=panel.clientWidth+1
        && document.documentElement.scrollWidth<=window.innerWidth+1;
    })()""")
    ui.snapshot(output, 'desktop-dialog-skills', 1440, 1000, verify=False)
    # Opening the runtime skills panel may read the live catalog, but it must
    # never select a skill, read a body eagerly, execute a script or submit work.
    ui.check('skills panel only reads the catalog and never selects or executes', """(() => {
      const rpc=window.smokeObservations.rpc;
      const reads=rpc.filter(x=>x.method==='session.skills');
      return reads.length<=1
        && !rpc.some(x=>x.method==='session.skills.read')
        && !rpc.some(x=>x.method==='session.command'||x.method==='session.submit');
    })()""")
    report['skills']['narrow_438'] = True
    report['skills']['script_executed'] = False
    report['skills']['model_requests'] = fixture.count
    base.require(fixture.rejected == 0 and fixture.errors == 0, 'skills fixture rejected/stream-error')
    report['checks'].extend([
        'skills live source-qualified metadata',
        'skills disabled list',
        'skills ambiguous refusal',
        'skills canonical select',
        'skills clear',
        'skills refresh',
        'skills frozen snapshot',
        'skills settings/session preserved',
    ])

def exercise_questions(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Focused real-Core/Firefox H-10 acceptance; loopback model only."""
    report['boundaries'] = {
        'provider': 'local loopback mock', 'real_s1': False, 'full_m5': False,
        'questions_fixture': 'temporary Core session; no real provider or approval permit',
        'old_core_browser': False,
    }
    report['stage'] = 'questions: login'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('questions login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('questions login and three capabilities', """(() => {
      const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
      return !document.querySelector('#app-view').hidden
        && ['question.list','question.answer','question.cancel'].every(c=>caps.includes(c));
    })()""")
    ui.type('#session-title', 'Structured questions browser acceptance')
    ui.click('#create-session-btn')
    ui.check('questions session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('questions session selected', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    sid = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    report['questions'] = {'session_id': sid}

    ui.type('#composer-input', 'Browser structured questions')
    ui.click('#send-btn')
    ui.check('multi-choice card is pending safe and has no default', """(() => {
      const card=document.querySelector('#questions-list .question-card');
      if(!card)return false;
      const options=[...card.querySelectorAll('input[type=checkbox]')];
      const area=document.querySelector('#conversation-scroll').getBoundingClientRect();
      const title=card.querySelector('.question-title').getBoundingClientRect(),first=options[0].getBoundingClientRect();
      return card.querySelector('.badge')?.textContent==='待回答'&&options.length===4
        &&title.top>=area.top-1&&title.top<area.bottom&&first.top>=area.top-1&&first.top<area.bottom
        &&document.querySelector('#questions-announcement').textContent.includes('新的结构化问题')
        &&options.every(input=>!input.checked)
        &&card.querySelector('fieldset legend')&&card.querySelector('textarea[aria-label]')
        &&document.querySelector('#question-chip').textContent.includes('等待回答')
        &&document.querySelector('#chat-meta').textContent.includes('等待回答')
        &&!card.querySelector('img,script,iframe,object,embed')
        &&typeof window.__smokeQuestionXss==='undefined';
    })()""")
    multi_id = ui.js("return document.querySelector('#questions-list .question-card').dataset.questionId;")
    base.require(isinstance(multi_id, str) and multi_id, 'multi question id missing')
    multi_card = '#questions-list .question-card[data-question-id=' + json.dumps(multi_id) + ']'
    ui.snapshot(output, 'desktop-questions-multi', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=900)
    base.wait_for('questions narrow viewport', lambda: ui.js('return window.innerWidth<=500;'))
    narrow_width = ui.js('return window.innerWidth;')
    base.require(isinstance(narrow_width, int) and 0 < narrow_width <= 500,
                 'questions narrow viewport width unavailable: ' + repr(narrow_width))
    ui.js('document.querySelector(arguments[0]).scrollIntoView({block:"start"});return true;', multi_card + ' .question-title')
    ui.check('question card at measured narrow viewport has no horizontal overflow', """(() => {
      const card=document.querySelector(""" + json.dumps(multi_card) + """);
      const area=document.querySelector('#conversation-scroll').getBoundingClientRect();
      const title=card?.querySelector('.question-title')?.getBoundingClientRect();
      const first=card?.querySelector('input[type=checkbox]')?.getBoundingClientRect();
      return window.innerWidth<=500&&!!card&&!!title&&!!first
        &&title.top>=area.top-1&&title.top<area.bottom&&first.top>=area.top-1&&first.top<area.bottom
        &&document.documentElement.scrollWidth<=window.innerWidth+1
        &&card.scrollWidth<=card.clientWidth+1
        &&[...card.querySelectorAll('button,input,textarea')].every(e=>e.getBoundingClientRect().left>=0
          &&e.getBoundingClientRect().right<=window.innerWidth+1);
    })()""")
    ui.snapshot(output, 'narrow-questions-multi', 438, 900, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    base.wait_for('questions desktop restored', lambda: ui.js('return window.innerWidth>1000;'))

    # Native keyboard activation for one checkbox and pointer activation for another.
    ui.type(multi_card + ' input[value="opt_1"]', ' ')
    ui.click(multi_card + ' input[value="opt_3"]')
    ui.check('native checkbox choices are explicit', """(() => {
      const card=document.querySelector(""" + json.dumps(multi_card) + """);
      return card.querySelector('input[value="opt_1"]').checked
        &&card.querySelector('input[value="opt_3"]').checked
        &&!card.querySelector('input[value="opt_2"]').checked;
    })()""")
    # Two synchronous clicks exercise the real busy gate; only one RPC may escape.
    ui.js("const b=document.querySelector(" + json.dumps(multi_card + ' button.primary') + ");b.click();b.click();return true;")
    base.wait_for('multi answer accepted exactly once', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='question.answer'&&x.params.question_id==="
        + json.dumps(multi_id) + "&&x.result).length===1;"))
    ui.check('multi answer is not approval or ordinary submit', """(() => {
      const calls=window.smokeObservations.rpc;
      const answer=calls.find(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(multi_id) + """);
      return calls.filter(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(multi_id) + """).length===1
        &&answer?.result?.accepted===true&&answer?.result?.effective===true
        &&answer?.params?.option_ids?.join(',')==='opt_1,opt_3'
        &&calls.filter(x=>x.method==='session.submit').length===1
        &&!calls.some(x=>x.method==='approval.decide');
    })()""")
    multi_answer_id = ui.js("return window.smokeObservations.rpc.find(x=>x.method==='question.answer'&&x.params.question_id==="
                            + json.dumps(multi_id) + ")?.result?.answer?.answer_id;")
    base.require(isinstance(multi_answer_id, str) and multi_answer_id, 'multi answer id missing')

    ui.check('custom question arrives after answer', """(() => {
      const cards=[...document.querySelectorAll('#questions-list .question-card')];
      return cards.some(card=>card.dataset.questionId!==""" + json.dumps(multi_id) + """
        &&card.querySelector('.badge')?.textContent==='待回答'&&card.querySelectorAll('input[type=radio]').length===3);
    })()""")
    custom_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>card.dataset.questionId!=="
                      + json.dumps(multi_id) + "&&card.querySelector('.badge')?.textContent==='待回答')?.dataset.questionId;")
    base.require(isinstance(custom_id, str) and custom_id, 'custom question id missing')

    # Reload the exact session URL; navigating to the root would discard #session=<id>.
    ui.driver.navigate(ui.js('return location.href;'))
    observe(ui)
    ui.check('refresh restores session and stable answered question', """(() => {
      const answered=document.querySelector(""" + json.dumps(multi_card) + """);
      return !document.querySelector('#app-view').hidden&&!!answered
        &&answered.querySelector('.badge')?.textContent==='已回答'&&answered.textContent.includes(""" + json.dumps(multi_answer_id) + """);
    })()""")
    custom_card = '#questions-list .question-card[data-question-id=' + json.dumps(custom_id) + ']'
    ui.check('refresh reassociates pending custom question', "!!document.querySelector(" + json.dumps(custom_card) + ")")
    ui.check('refreshed custom answer is actionable', """(() => {
      const card=document.querySelector(""" + json.dumps(custom_card) + """),text=card?.querySelector('textarea');
      return card?.querySelector('.badge')?.textContent==='待回答'&&!!text&&!text.disabled&&text.getClientRects().length>0;
    })()""")
    ui.type(custom_card + ' textarea', '<script>window.__smokeQuestionXss=1</script>')
    ui.check('custom text clears native option selection and stays literal', """(() => {
      const card=document.querySelector(""" + json.dumps(custom_card) + """);
      return card.querySelector('input[value="__custom_text__"]').checked
        &&[...card.querySelectorAll('input[value^="opt_"]')].every(input=>!input.checked)
        &&card.querySelector('textarea').value==='<script>window.__smokeQuestionXss=1</script>'
        &&!card.querySelector('script')&&typeof window.__smokeQuestionXss==='undefined';
    })()""")
    ui.click(custom_card + ' button.primary')
    ui.check('cancel question follows custom answer', """(() => {
      const answer=window.smokeObservations.rpc.find(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(custom_id) + """);
      return answer?.result?.accepted===true
        &&[...document.querySelectorAll('#questions-list .question-card')].some(card=>
          ![""" + json.dumps(multi_id) + """,""" + json.dumps(custom_id) + """].includes(card.dataset.questionId)
          &&card.querySelector('.badge')?.textContent==='待回答');
    })()""")
    cancel_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>!["
                      + json.dumps(multi_id) + "," + json.dumps(custom_id) + "].includes(card.dataset.questionId)&&card.querySelector('.badge')?.textContent==='待回答')?.dataset.questionId;")
    base.require(isinstance(cancel_id, str) and cancel_id, 'cancel question id missing')
    cancel_card = '#questions-list .question-card[data-question-id=' + json.dumps(cancel_id) + ']'
    ui.click(cancel_card + ' .question-cancel')
    ui.check('timeout question follows explicit cancel without an answer', """(() => {
      const cancel=window.smokeObservations.rpc.find(x=>x.method==='question.cancel'&&x.params.question_id===""" + json.dumps(cancel_id) + """);
      return cancel?.result?.effective===true
        &&[...document.querySelectorAll('#questions-list .question-card')].some(card=>card.querySelector('.badge')?.textContent==='待回答'
          &&card.textContent.includes('Expire without a default'));
    })()""")
    timeout_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>card.textContent.includes('Expire without a default'))?.dataset.questionId;")
    base.require(isinstance(timeout_id, str) and timeout_id, 'timeout question id missing')

    # No response: Core expires after one second and the model emits a stop fixture.
    ui.check('timeout becomes needs_input and stop question arrives', """(() => {
      const cards=[...document.querySelectorAll('#questions-list .question-card')];
      const expired=cards.find(card=>card.dataset.questionId===""" + json.dumps(timeout_id) + """);
      return expired?.querySelector('.badge')?.textContent==='已过期'
        &&cards.some(card=>card.textContent.includes('Stop before answering')&&card.querySelector('.badge')?.textContent==='待回答');
    })()""")
    stop_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>card.textContent.includes('Stop before answering'))?.dataset.questionId;")
    base.require(isinstance(stop_id, str) and stop_id, 'stop question id missing')
    ui.panel('#activity-details')
    ui.click('#stop-immediate-btn')
    ui.check('immediate stop closes question and disables late answer', """(() => {
      const card=document.querySelector('#questions-list .question-card[data-question-id=' + CSS.escape(""" + json.dumps(stop_id) + """) + ']');
      return document.querySelector('#run-active').textContent==='—'
        &&document.querySelector('#question-chip').textContent.includes('无待回答')
        &&!!card&&card.querySelector('.badge')?.textContent==='已中断'&&!card.querySelector('button.primary')
        &&!window.smokeObservations.rpc.some(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(stop_id) + """);
    })()""")
    ui.check('question.list preserves terminal RPC status enums', """(() => {
      const list=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='question.list'&&x.result);
      const expected=""" + json.dumps({multi_id: 'answered', custom_id: 'answered', cancel_id: 'cancelled',
                                     timeout_id: 'expired', stop_id: 'interrupted'}) + """;
      return Object.entries(expected).every(([id,status])=>list?.result.questions.some(q=>q.id===id&&q.status===status));
    })()""")
    ui.check('question browser has no errors approvals composer answers or XSS', """(() => {
      const calls=window.smokeObservations.rpc;
      return window.smokeObservations.errors===0
        &&document.scripts.length===window.smokeObservations.scripts
        &&document.images.length===window.smokeObservations.images
        &&typeof window.__smokeQuestionXss==='undefined'
        &&!calls.some(x=>x.error||x.transportError||x.method==='approval.decide')
        &&!calls.some(x=>x.method==='session.submit');
    })()""")
    base.require(fixture.count == 5, 'questions fixture model request count differs')
    base.require(fixture.rejected == 0 and fixture.errors == 0,
                 'questions fixture rejected/stream-error')
    report['questions'].update({
        'multi_question_id': multi_id, 'multi_answer_id': multi_answer_id,
        'custom_question_id': custom_id, 'cancel_question_id': cancel_id,
        'timeout_question_id': timeout_id, 'stop_question_id': stop_id,
        'model_requests': fixture.count, 'duplicate_clicks': 1,
        'refresh_reassociated': True, 'late_answer_after_stop_rpc': False,
        'late_and_conflict_coverage': 'Rust storage/runtime; no cross-tab browser claim',
        'approval_rpc': False, 'narrow_requested_px': 438,
        'narrow_actual_px': narrow_width, 'xss': False,
    })
    report['checks'].extend([
        'questions native no-default choices', 'questions duplicate click idempotence',
        'questions refresh stable answer', 'questions custom text safe',
        'questions cancel and timeout needs_input', 'questions immediate stop late disabled',
        'questions measured narrow viewport and no approval',
    ])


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


def exercise_history_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Actual UI and private two-tab events; no model or source-content reads."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'grants': 'same-workspace session main history'}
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
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('#history-grants').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'history-grants-narrow', 438, 1000, follow_bottom=False)
    ui.check('history Grant narrow layout', "document.documentElement.scrollWidth<=window.innerWidth+1")
    ui.driver.set_window_rect(width=1440, height=1000)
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
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('#root-grants').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'root-grants-narrow', 438, 1000, follow_bottom=False)
    ui.check('root Grant narrow layout has no horizontal overflow', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#inspector').scrollWidth<=document.querySelector('#inspector').clientWidth+1")
    ui.driver.set_window_rect(width=1440, height=1000)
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
    ui.check('history Grant peer issued no mutations', "!window.smokeObservations.rpc.some(c=>c.method==='grant.grant'||c.method==='grant.revoke')")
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
            ui.driver.set_window_rect(width=438, height=1100)
            ui.js("document.querySelector('#root-grants').scrollIntoView({block:'start'});return true;")
            ui.snapshot(output, 'root-effects-narrow', 438, 1100, follow_bottom=False)
            ui.check('root Grant effect controls fit narrow layout', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#inspector').scrollWidth<=document.querySelector('#inspector').clientWidth+1")
            ui.driver.set_window_rect(width=1440, height=1000)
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


def exercise_workspace_lifecycle(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Current-identity lifecycle through production UI; no inference or HTTP bypass."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'workspace_lifecycle': 'current identity, original directory and history'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('workspace lifecycle login ready', "!document.querySelector('#app-view').hidden&&!document.querySelector('#create-session-btn').disabled")
    ui.type('#session-title', 'Workspace retained session')
    ui.click('#create-session-btn')
    ui.check('workspace lifecycle session created', "document.querySelector('#chat-title').textContent==='Workspace retained session'")
    session_id = ui.js("return document.querySelector('#session-list .session-item.is-selected').dataset.sessionId;")
    note = Path(workspace) / 'retained-project.txt'
    note.write_text('project remains unchanged', encoding='utf-8')
    attached = Path(workspace).parent / 'lifecycle-attached'
    attached.mkdir()
    ui.open_workspace_management()
    ui.check('workspace current identity and active revision loaded', "!document.querySelector('#workspace-lifecycle').hidden&&!document.querySelector('#workspace-lifecycle-archive').disabled&&document.querySelector('#workspace-lifecycle-revision').textContent==='1'")
    workspace_id = ui.text('#workspace-lifecycle-id')
    ui.check('optional prearchive merge entry is available', "!document.querySelector('#workspace-lifecycle-merge').hidden&&!document.querySelector('#workspace-lifecycle-merge').disabled&&document.querySelector('#workspace-lifecycle-merge-help').textContent.includes('也可直接归档')")
    ui.js("document.querySelector('#workspace-lifecycle').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'workspace-prearchive-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'workspace-prearchive-narrow', 438, 1000, follow_bottom=False)
    ui.check('optional prearchive actions fit narrow layout', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#session-sidebar').scrollWidth<=document.querySelector('#session-sidebar').clientWidth+1")
    ui.driver.set_window_rect(width=1440, height=1000)
    before_merge = ui.js("return window.smokeObservations.rpc.length;")
    ui.click('#workspace-lifecycle-merge')
    ui.check('optional entry opens source merge choices', "!document.querySelector('#settings-panel-kb').hidden&&document.querySelector('#settings-kb-merge-details').dataset.tabActive==='true'&&!document.querySelector('#settings-kb-refresh').disabled")
    ui.check('opening merge choices neither reads global nor writes', "!window.smokeObservations.rpc.slice(" + str(before_merge) + ").some(c=>c.params?.scope==='global'||c.method.startsWith('kb.merge.')||c.method==='workspace.archive'||c.method==='grant.grant')")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('direct archive remains available after opening merge choices', "!document.querySelector('#workspace-lifecycle-archive').disabled&&document.querySelector('#workspace-lifecycle-revision').textContent==='1'")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.type('#root-grant-path', str(attached))
    ui.click('#root-grant-create')
    ui.check('workspace attached root explicitly granted', "document.querySelectorAll('#root-grant-list li').length===1&&!document.querySelector('#root-grant-create').disabled")
    ui.close_inspector()
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('workspace KB available before archive', "!document.querySelector('#settings-kb-category-create').disabled")
    ui.type('#settings-kb-category-name', 'Lifecycle retained category')
    ui.click('#settings-kb-category-create')
    ui.check('workspace KB category persisted', "window.smokeObservations.rpc.some(c=>c.method==='kb.category.create'&&c.result?.category?.name==='Lifecycle retained category')")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('workspace archive ready after KB write', "!document.querySelector('#workspace-lifecycle-archive').disabled")
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
    base.wait_for('workspace lifecycle peer window', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('workspace peer has no selected session', "!document.querySelector('#app-view').hidden&&!document.querySelector('#create-session-btn').disabled&&!document.querySelector('#session-list .is-selected')")
    observe(ui)
    ui.driver.switch_to_window(first)
    ui.schedule_click('#workspace-lifecycle-archive')
    base.require('归档' in ui.take_alert(accept=False), 'workspace archive confirmation missing')
    ui.check('workspace archive cancellation sends no mutation', "!window.smokeObservations.rpc.some(c=>c.method==='workspace.archive')&&!document.querySelector('#workspace-lifecycle-archive').disabled")
    ui.schedule_click('#workspace-lifecycle-archive')
    ui.take_alert(accept=True)
    ui.check('workspace archive confirmed with CAS and durable receipt', "(()=>{const r=window.smokeObservations.rpc.find(c=>c.method==='workspace.archive');return r?.params?.confirm===true&&r.params.expected_revision===1&&r.result?.operation_id===r.params.operation_id&&r.result?.workspace?.lifecycle==='archived'&&!document.querySelector('#workspace-lifecycle-restore').disabled;})()")
    ui.check('workspace archive disables new sessions and root grants', "document.querySelector('#create-session-btn').disabled&&document.querySelector('#root-grant-create').disabled&&document.querySelector('#send-btn').disabled&&document.querySelector('#resume-btn').disabled")
    ui.check('archived workspace disables prearchive entry', "document.querySelector('#workspace-lifecycle-merge').disabled")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('workspace archive clears attached grants but retains revoke record', "document.querySelectorAll('#root-grant-list li').length===0&&document.querySelector('#root-grant-records').textContent.includes('撤销')")
    ui.close_inspector()
    ui.open_workspace_management()
    ui.js("document.querySelector('#workspace-lifecycle details').open=true;return true;")
    ui.select('#workspace-lifecycle-filter', 'archived')
    ui.check('workspace archived filter retains original identity', "document.querySelectorAll('#workspace-lifecycle-list li').length===1&&document.querySelector('#workspace-lifecycle-list').textContent.includes("+json.dumps(workspace_id)+")")
    ui.snapshot(output, 'workspace-archived-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=438, height=1000)
    ui.js("document.querySelector('#workspace-lifecycle').scrollIntoView({block:'start'});return true;")
    ui.check('workspace lifecycle narrow layout fits', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#session-sidebar').scrollWidth<=document.querySelector('#session-sidebar').clientWidth+1")
    ui.snapshot(output, 'workspace-archived-narrow', 438, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.switch_to_window(second)
    ui.check('workspace archive reaches peer without a selected session', "document.querySelector('#create-session-btn').disabled&&document.querySelector('#runtime-notice').textContent.includes('工作区已归档')")
    ui.driver.switch_to_window(first)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.click('#settings-kb-refresh')
    ui.check('workspace archive preserves KB category and blocks write', "document.querySelector('#settings-kb-categories').textContent.includes('Lifecycle retained category')&&document.querySelector('#settings-kb-category-create').disabled")
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('workspace restore ready', "!document.querySelector('#workspace-lifecycle-restore').disabled")
    ui.schedule_click('#workspace-lifecycle-restore')
    base.require('恢复' in ui.take_alert(accept=True), 'workspace restore confirmation missing')
    ui.check('workspace restored with original identity and new revision', "document.querySelector('#workspace-lifecycle-id').textContent==="+json.dumps(workspace_id)+"&&document.querySelector('#workspace-lifecycle-revision').textContent==='3'&&!document.querySelector('#workspace-lifecycle-archive').disabled")
    ui.panel('#authorization-panel')
    ui.js("document.querySelector('#root-grants').open=true;return true;")
    ui.click('#root-grant-refresh')
    ui.check('workspace restore does not restore attached authority', "document.querySelectorAll('#root-grant-list li').length===0&&!document.querySelector('#root-grant-create').disabled")
    ui.close_inspector()
    ui.check('workspace restored session remains stopped and idle', "document.querySelector('#control-chips').textContent.includes('用户停止：是')&&document.querySelector('#run-active').textContent==='—'&&!document.querySelector('#resume-btn').disabled")
    ui.panel('#export-panel')
    ui.click('#replay-btn')
    ui.check('workspace preserved history remains replayable', "window.smokeObservations.rpc.some(c=>c.method==='session.replay'&&c.result)")
    ui.driver.switch_to_window(second)
    ui.check('workspace restore reaches peer without choosing a session', "!document.querySelector('#create-session-btn').disabled&&!document.querySelector('#session-list .is-selected')")
    ui.driver.close()
    ui.driver.switch_to_window(first)
    base.require(note.read_text(encoding='utf-8') == 'project remains unchanged', 'workspace lifecycle changed a project file')
    base.require(fixture.count == 0, 'workspace lifecycle UI started inference')
    report['workspace_lifecycle'] = {'workspace_id':workspace_id,'session_id':session_id,'revision':3,
        'project_unchanged':True,'kb_retained':True,'peer_without_session':True,'grants_revoked':True,
        'restored_session_stopped':True,'provider_requests':0,'optional_merge_entry':True,
        'entry_global_reads':0,'entry_mutations':0,'direct_archive_without_merge':True}


def exercise_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Real two-tab Grant lifecycle with no selected session or model request."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'grants': 'same authenticated client; KB global only'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('Grant fixture login without any session', "!document.querySelector('#app-view').hidden && document.querySelectorAll('#session-list .session-item').length===0&&document.querySelector('#sessions-status').textContent.includes('已加载')")
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('workspace KB loaded without session', "document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-refresh').disabled")
    ui.click('#settings-kb-grant-write')
    ui.check('explicit read and write Grants created', "window.smokeObservations.rpc.some(c=>c.method==='grant.grant'&&c.result?.grants?.length===2)&&!document.querySelector('#settings-kb-refresh').disabled")
    grant_ids = ui.js("return Object.fromEntries([...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result).result.grants.map(g=>[g.scope,g.grant_id]));")
    ui.check('Grant records show actual creator and two distinct creations', "(()=>{const r=[...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result)?.result;return r?.history?.events?.length===2&&r.history.retention==='current_client_memory'&&r.history.events.every(e=>e.action==='granted'&&e.actor===e.grant.subject&&e.grant.created_by===e.actor&&e.occurred_at===e.grant.created_at)&&document.querySelectorAll('.settings-kb-grant-event').length===2&&document.querySelector('#settings-kb-grants').textContent.includes('创建者');})()")
    ui.select('#settings-kb-scope', 'global')
    ui.check('global KB loaded with explicit Grants', "document.querySelector('#settings-kb-summary').textContent.includes('global')&&!document.querySelector('#settings-kb-category-create').disabled")
    ui.type('#settings-kb-category-name', 'Grant fixture')
    ui.click('#settings-kb-category-create')
    ui.check('global fixture category created', "window.smokeObservations.rpc.some(c=>c.method==='kb.category.create'&&c.result)&&!document.querySelector('#settings-kb-item-create').disabled")
    category = ui.js("return [...window.smokeObservations.rpc].reverse().find(c=>c.method==='kb.category.create'&&c.result).result.category.id;")
    ui.select('#settings-kb-item-category', category)
    for selector, value in [('#settings-kb-item-title', 'Grant boundary item'),
                            ('#settings-kb-item-body', 'Grant boundary body'),
                            ('#settings-kb-item-process', 'Read only with a Grant'),
                            ('#settings-kb-item-structure', 'Two tabs'),
                            ('#settings-kb-item-relation', 'One authenticated client')]:
        ui.type(selector, value)
    ui.select('#settings-kb-item-status', 'active')
    ui.click('#settings-kb-item-create')
    ui.check('global fixture item created', "document.querySelector('#settings-kb-items').textContent.includes('Grant boundary item')&&!document.querySelector('#settings-kb-refresh').disabled")
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
    base.wait_for('Grant fixture second tab', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('peer login shared without session', "!document.querySelector('#app-view').hidden && document.querySelectorAll('#session-list .session-item').length===0&&document.querySelector('#sessions-status').textContent.includes('已加载')")
    observe(ui)
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('peer workspace ready', "document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-refresh').disabled")
    ui.select('#settings-kb-scope', 'global')
    ui.check('peer global item listed', "document.querySelector('#settings-kb-items').textContent.includes('Grant boundary item')")
    ui.js("const row=[...document.querySelectorAll('#settings-kb-items li')].find(e=>e.textContent.includes('Grant boundary item'));[...row.querySelectorAll('button')].find(e=>e.textContent==='打开详情').click();return true;")
    ui.check('peer global body loaded', "document.querySelector('#settings-kb-item-body').value==='Grant boundary body'")
    ui.type('#settings-kb-item-body', ' unsaved')
    ui.driver.switch_to_window(first)
    ui.select('#settings-kb-grant-select', grant_ids['write'])
    ui.click('#settings-kb-grant-revoke')
    ui.driver.switch_to_window(second)
    ui.check('peer receives write revocation without losing draft', "window.smokeObservations.grantEvents.some(e=>e.scope==='write')&&document.querySelector('#settings-kb-item-body').value==='Grant boundary body unsaved'")
    before = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length;")
    ui.check('periodic Grant read preserves the unsaved body', "window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length>" + str(before) + "&&document.querySelector('#settings-kb-item-body').value==='Grant boundary body unsaved'")
    before = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length;")
    ui.click('#settings-kb-grants-refresh')
    ui.check('explicit Grant-only refresh preserves unsaved body and loads revoke record', "window.smokeObservations.rpc.filter(c=>c.method==='grant.list'&&c.result).length>" + str(before) + "&&document.querySelector('#settings-kb-item-body').value==='Grant boundary body unsaved'&&document.querySelector('#settings-kb-grant-history-list').textContent.includes('撤销全局写入')&&!document.querySelector('#settings-kb-grants-refresh').disabled")
    ui.driver.switch_to_window(first)
    ui.select('#settings-kb-grant-select', grant_ids['read'])
    ui.click('#settings-kb-grant-revoke')
    ui.driver.switch_to_window(second)
    ui.check('peer receives read revocation without a selected session', "window.smokeObservations.grantEvents.some(e=>e.grant_id===" + json.dumps(grant_ids['read']) + "&&e.scope==='read')")
    ui.check('peer read revocation clears global content and draft', "document.querySelector('#settings-kb-summary').textContent==='尚未读取。'&&document.querySelector('#settings-kb-item-body').value===''&&document.querySelector('#settings-kb-item-detail-json').textContent===''&&!document.querySelector('#settings-kb-items').textContent.includes('Grant boundary item')")
    ui.check('peer did not repeat grant mutations', "!window.smokeObservations.rpc.some(c=>c.method==='grant.grant'||c.method==='grant.revoke')")
    before = ui.js("return window.smokeObservations.rpc.length;")
    ui.click('#settings-kb-grants-refresh')
    ui.check('Grant history can be read after all global permissions are revoked', "(()=>{const r=[...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result)?.result;return r?.grants?.length===0&&r?.history?.events?.length===4&&r.history.events[0].action==='revoked'&&r.history.events[0].grant.scope==='read'&&document.querySelectorAll('.settings-kb-grant-event').length===4&&document.querySelector('#settings-kb-item-body').value===''&&!document.querySelector('#settings-kb-grants-refresh').disabled;})()")
    ui.check('history refresh does not read global content or recreate authority', "!window.smokeObservations.rpc.slice(" + str(before) + ").some(c=>c.method.startsWith('kb.')||c.method==='grant.grant'||c.method==='grant.revoke')")
    ui.js("document.querySelector('#settings-kb-grants-details').open=true;document.querySelector('#settings-kb-grant-history').open=true;document.querySelector('#settings-kb-grant-history').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'grants-history-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'grants-history-narrow', 438, 900, follow_bottom=False)
    ui.check('Grant history fits a narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth&&document.querySelector('#settings-kb-grant-history-list').scrollWidth<=document.querySelector('#settings-kb-grant-history-list').clientWidth")
    ui.js("document.querySelector('#settings-kb-summary').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'grants-peer-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'grants-peer-narrow', 438, 900, follow_bottom=False)
    ui.driver.close()
    ui.driver.switch_to_window(first)
    ui.click('#settings-close')
    ui.menu_click_js('#logout-btn')
    ui.check('explicit logout closes the client', "!document.querySelector('#login-view').hidden")
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('new login has a fresh client', "!document.querySelector('#app-view').hidden&&document.querySelector('#sessions-status').textContent.includes('已加载')")
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    ui.check('new client has no inherited global Grants', "document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&document.querySelector('#settings-kb-grants').textContent.includes('没有 global grant')")
    ui.check('new login has no records from the previous client', "document.querySelector('#settings-kb-grant-history-list').textContent.includes('暂无授权变更')&&[...window.smokeObservations.rpc].reverse().find(c=>c.method==='grant.list'&&c.result)?.result.history.events.length===0")
    with fixture.lock:
        base.require(fixture.count == 0, 'Grant management invoked a model')
    report['grants'] = {'tabs':2, 'selected_sessions':0, 'peer_read_invalidation':True,
                        'write_revoke_preserves_draft':True, 'periodic_read_preserves_draft':True,
                        'logout_relogin_has_no_grants':True, 'bounded_history_records':4,
                        'explicit_refresh_preserves_draft':True, 'history_without_global_permission':True,
                        'logout_relogin_has_no_history':True, 'model_requests':0}



def exercise_workspace_history(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Search another session through UI, with lifecycle changes from a peer tab."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'history': 'current workspace user search; model Grants unchanged'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('workspace search login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('workspace search capability', "!document.querySelector('#app-view').hidden&&(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.search.page')")
    ui.type('#session-title', 'Workspace history source')
    ui.click('#create-session-btn')
    ui.check('workspace source ready', "document.querySelector('#chat-title').textContent==='Workspace history source'&&!document.querySelector('#composer-input').disabled")
    source = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    ui.type('#composer-input', base.FIRST_INPUT)
    ui.click('#send-btn')
    ui.panel('#approvals-panel')
    ui.inspect_pending_approval()
    ui.check('workspace fixture write awaits explicit approval', "!!document.querySelector('button[aria-label=\"允许当前待审批操作\"]')&&!document.querySelector('button[aria-label=\"允许当前待审批操作\"]').disabled")
    ui.type('.approval-actions textarea', 'Allow this isolated history fixture write')
    ui.inspect_pending_approval()
    ui.click('button[aria-label="允许当前待审批操作"]')
    ui.check('workspace source contains durable visible body', "document.querySelector('#transcript-list').textContent.includes('Browser smoke complete')&&document.querySelector('#run-active').textContent==='—'")
    with fixture.lock:
        base.require(fixture.count == 3, 'workspace history source fixture request count')
    ui.close_inspector()
    ui.type('#session-title', 'Workspace history reader')
    ui.click('#create-session-btn')
    ui.check('workspace reader is selected without a run', "document.querySelector('#chat-title').textContent==='Workspace history reader'&&!document.querySelector('#composer-input').disabled")
    consumer = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    ui.panel('#history-panel')
    ui.select('#history-scope', 'workspace')
    ui.type('#history-query', 'Browser smoke complete')
    ui.click('#history-search')
    ui.check('workspace query finds another session with original reference', "document.querySelectorAll('#history-results li').length===1&&document.querySelector('#history-results').textContent.includes('Workspace history source')&&document.querySelector('#history-results').textContent.includes(" + json.dumps(source) + ")&&document.querySelector('#chat-title').textContent==='Workspace history reader'")
    ui.click('#history-results button[data-history-event]')
    ui.check('workspace read returns the source event body', "document.querySelector('#history-read-text').textContent===" + json.dumps(base.FINAL))
    ui.check('workspace event read keeps source identity and fingerprint', """(() => {
      const search=[...window.smokeObservations.rpc].reverse().find(c=>c.method==='session.search.page'&&c.result);
      const read=[...window.smokeObservations.rpc].reverse().find(c=>c.method==='session.event.get'&&c.result);
      const hit=search?.result?.matches?.[0];
      return !!hit&&read.params.session_id===hit.session_id&&read.params.expected_text_sha256===hit.text_sha256
        &&search.params.session_id===undefined&&!window.smokeObservations.rpc.some(c=>c.method==='grant.grant');
    })()""")
    ui.snapshot(output, 'workspace-history-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'workspace-history-narrow', 438, 900, follow_bottom=False)
    ui.check('workspace query controls fit narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#history-scope').getBoundingClientRect().right<=window.innerWidth")
    ui.driver.set_window_rect(width=1440, height=1000)
    first = ui.driver.current_window_handle
    ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint + '#session=' + source])
    base.wait_for('workspace source peer tab', lambda: len(ui.driver.window_handles) == 2)
    second = next(handle for handle in ui.driver.window_handles if handle != first)
    ui.driver.switch_to_window(second)
    ui.check('workspace peer restores source', "document.querySelector('#chat-title').textContent==='Workspace history source'")
    observe(ui)
    ui.panel('#management-panel')
    ui.click('#archive-btn')
    ui.check('workspace source archived', "document.querySelector('#manage-lifecycle').textContent==='已归档'")
    ui.driver.switch_to_window(first)
    ui.check('workspace unselected lifecycle clears cached body and snippets', "document.querySelectorAll('#history-results li').length===0&&document.querySelector('#history-read-text').textContent===''")
    ui.select('#history-lifecycle', 'active')
    ui.click('#history-search')
    ui.check('workspace active filter excludes archive', "document.querySelector('#history-status').textContent.includes('本页找到 0 处')&&document.querySelector('#history-more').hidden")
    ui.select('#history-lifecycle', 'archived')
    ui.click('#history-search')
    ui.check('workspace archive filter can explicitly read preserved history', "document.querySelectorAll('#history-results li').length===1&&document.querySelector('#history-results').textContent.includes(" + json.dumps(source) + ")")
    ui.click('#history-results button[data-history-event]')
    ui.check('workspace archived body remains original', "document.querySelector('#history-read-text').textContent===" + json.dumps(base.FINAL))
    ui.driver.switch_to_window(second)
    ui.click('#delete-btn')
    ui.check('workspace source delete needs confirmation', "!document.querySelector('#delete-confirm').hidden")
    ui.click('#delete-confirm-btn')
    ui.check('workspace source marked deleted', "document.querySelector('#manage-lifecycle').textContent==='已删除'")
    ui.driver.switch_to_window(first)
    ui.check('workspace deleted source clears unselected cached history', "document.querySelectorAll('#history-results li').length===0&&document.querySelector('#history-read-text').textContent===''")
    ui.select('#history-lifecycle', 'all')
    ui.click('#history-search')
    ui.check('workspace all filter never returns deleted body', "document.querySelector('#history-status').textContent.includes('本页找到 0 处')&&document.querySelector('#history-more').hidden")
    ui.driver.switch_to_window(second)
    ui.click('#restore-btn')
    ui.check('workspace explicit source restore keeps it stopped', "document.querySelector('#manage-lifecycle').textContent==='活跃'&&document.querySelector('#control-chips').textContent.includes('用户停止：是')")
    ui.driver.close()
    ui.driver.switch_to_window(first)
    ui.click('#history-search')
    ui.check('workspace fresh search sees explicitly restored source', "document.querySelectorAll('#history-results li').length===1&&document.querySelector('#history-results').textContent.includes(" + json.dumps(source) + ")")
    ui.check('workspace UI keeps HTML literal and has no script errors', "window.smokeObservations.errors===0&&!document.querySelector('#history-panel img,#history-panel script')&&document.querySelector('#chat-title').textContent==='Workspace history reader'")
    base.require(ui.js('return location.hash;') == '#session=' + consumer, 'workspace query changed selected conversation')
    with fixture.lock:
        base.require(fixture.count == 3 and fixture.rejected == 0 and fixture.errors == 0,
                     'workspace user history introduced unexpected model requests')
    report['workspace_history'] = {'source': source, 'consumer': consumer, 'cross_session': True,
        'source_fingerprint': True, 'peer_lifecycle_invalidation': True, 'archive_filter': True,
        'deleted_excluded': True, 'restored_source': True, 'model_requests': 3,
        'history_request_delta': 0, 'real_provider_calls': 0}


def exercise_send_failure(ui, endpoint, token, workspace, fixture, output, report):
    report['boundaries'] = {'provider': 'local loopback HTTP 401 fixture', 'real_s1': False}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('independent Core retains sessions without a browser directory override',
             "!document.querySelector('#app-view').hidden&&!document.querySelector('#workbench-legacy-note').hidden&&"
             "!document.querySelector('#workspace-entry')&&!document.querySelector('#settings-workspace-dir')")
    ui.type('#session-title','Send diagnostics')
    ui.click('#create-session-btn')
    ui.check('session model ready', "!document.querySelector('#send-btn').disabled")
    ui.click('#inspector-toggle')
    ui.check('right sidebar exposes primary tools and collapses extras', "[...document.querySelectorAll('#inspector-nav > [role=tab]')].map(b=>b.textContent).join('、')==='模型、团队、目标、任务、授权'&&document.querySelector('#inspector-nav-task-panel').getClientRects().length>0&&document.querySelector('#inspector-extra-tabs').hidden&&['approvals-panel','activity-details'].every(id=>document.querySelector('#inspector-extra-tabs [aria-controls='+id+']'))")
    ui.snapshot(output,'session-tools-primary',1440,1000,preserve_scroll=True)
    ui.click('#inspector-more')
    ui.check('an extra tool is visible after opening more', "document.querySelector('[data-panel-target=export-panel]').getClientRects().length>0")
    ui.click('[data-panel-target=export-panel]')
    ui.check('audit export is in the export panel', "!!document.querySelector('#export-panel #audit-export-btn')&&!document.querySelector('#audit-panel')")
    ui.click('#inspector-more')
    ui.check('collapsing extra tools returns to the primary tab', "document.querySelector('#inspector-extra-tabs').hidden&&document.querySelector('#model-panel').dataset.tabActive==='true'")
    ui.click('#inspector-close')
    ui.type('#composer-input','Synthetic send diagnostic')
    ui.click('#send-btn')
    ui.check('provider failure is visible without opening activities or audit', "!document.querySelector('#activity-details').open&&!document.querySelector('#run-failure-notice').hidden&&document.querySelector('#run-failure-notice').textContent.includes('HTTP 401')&&document.querySelector('#run-failure-notice').textContent.includes('模型服务商拒绝了认证')&&document.querySelector('#chat-meta').textContent.includes('最近运行失败')")
    ui.check('literal provider response body is not exposed in the failure notice', "!document.querySelector('#run-failure-notice').textContent.includes('SYNTHETIC_PROVIDER_BODY_NOT_FOR_UI')")
    ui.check('failed send has no stale success and no phantom pending input', "!document.querySelector('#chat-status').textContent.includes('已接受')&&document.querySelector('#queue-count').textContent.includes('待处理 0')")
    ui.snapshot(output,'send-failure-http-401',1440,1000,preserve_scroll=True)
    base.require((fixture.attempts,fixture.count,fixture.rejected)==(1,1,0),'unexpected send diagnostic model request count')


def exercise_history(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Create and inspect history only through real UI actions; no inference."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'history': 'current workspace user history; no cross-scope grant'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('history login is for the local workspace, not the provider account', "!!document.querySelector('#token-input')&&document.querySelector('#login-view small').textContent.includes('不会登录模型服务商')")
    ui.snapshot(output, 'history-workspace-login', 1280, 820, follow_bottom=False)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('history pagination capability', "!document.querySelector('#app-view').hidden && (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.list.page')")
    for index in range(103):
        title = 'History target 中文 100%_' if index == 102 else f'History row {index:03d}'
        ui.type('#session-title', title)
        ui.click('#create-session-btn')
        ui.check('history created row ' + str(index), "document.querySelector('#chat-title').textContent===" + json.dumps(title) + "&&!document.querySelector('#create-session-btn').disabled")
        if index == 0:
            first_hash = ui.js('return location.hash;')
    target_hash = ui.js('return location.hash;')
    ui.check('history first page is bounded and offers continuation', "document.querySelectorAll('#session-list .session-item').length===100&&!document.querySelector('#sessions-more').hidden&&!document.querySelector('#session-list .is-selected')")
    ui.driver.navigate(ui.js('return location.href;'))
    ui.check('history reload restores selected session outside first page', "document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&!document.querySelector('#composer-input').disabled&&document.querySelectorAll('#session-list .session-item').length===100")
    ui.js('location.hash = arguments[0]', first_hash)
    ui.check('history same-page link opens first session', "document.querySelector('#chat-title').textContent==='History row 000'&&!document.querySelector('#composer-input').disabled")
    ui.js('location.hash = arguments[0]', target_hash)
    ui.check('history same-page link opens session outside first page', "document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&!document.querySelector('#composer-input').disabled&&document.querySelectorAll('#session-list .session-item').length===100")
    ui.click('#sidebar-close')
    ui.js("location.hash='#session=11111111-2222-4333-8444-555555555555'")
    ui.check('missing history link has visible feedback with the sidebar closed', "document.querySelector('#chat-status').textContent.includes('无法打开会话链接')&&document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&getComputedStyle(document.querySelector('#session-sidebar')).display==='none'")
    ui.click('#sidebar-toggle')
    ui.driver.set_window_rect(width=1200, height=620)
    base.wait_for('activity short landscape viewport', lambda: ui.js('return window.innerWidth>1000&&innerHeight<650;'))
    ui.panel('#activity-details')
    ui.js("""const inspector=document.querySelector('#inspector'),runs=document.querySelector('#runs-list');
      for(let i=0;i<80;i++){const row=document.createElement('li');row.textContent='Synthetic historical run '+i;runs.append(row);}
      inspector.scrollTop=inspector.scrollHeight;
    """)
    ui.snapshot(output, 'history-activity-landscape', 1200, 620, preserve_scroll=True)
    ui.check('activity has one scroll area; long history leaves the composer in place', """(() => {
      const inspector=document.querySelector('#inspector'),panel=document.querySelector('#activity-details');
      const send=document.querySelector('#send-btn').getBoundingClientRect();
      return panel.open && inspector.scrollTop>300 && getComputedStyle(inspector).overflowY==='auto'
        && ['#activity-content','#runs-list'].every(s=>getComputedStyle(document.querySelector(s)).overflowY!=='auto')
        && ['#stop-immediate-btn','#resume-btn'].every(s=>{const r=document.querySelector(s).getBoundingClientRect();
          return r.height>0 && r.top>=0 && r.bottom<=innerHeight+1;}) && send.bottom<=innerHeight+1 && send.height>0;
    })()""")
    ui.close_inspector()
    ui.check('activity can be closed after scrolling', "document.querySelector('#inspector').hidden&&!document.querySelector('#composer-input').disabled")
    ui.driver.set_window_rect(width=1440, height=1000)
    observe(ui)
    ui.click('#sessions-more')
    ui.check('history second page appends all rows and selection', "document.querySelectorAll('#session-list .session-item').length===103&&document.querySelector('#sessions-more').hidden&&!!document.querySelector('#session-list .is-selected')")
    ui.check('history continuation uses returned server cursor', "window.smokeObservations.rpc.some(x=>x.method==='session.list.page'&&typeof x.params.cursor==='string'&&x.result?.sessions?.length===3)")
    ui.js("document.querySelector('#session-sidebar').scrollTop = 1000")
    ui.check('history long list keeps labeled actions visible while scrolling', """(() => {
      const sidebar=document.querySelector('#session-sidebar'),search=document.querySelector('#session-search-toggle');
      return sidebar.scrollTop>=500 && search.textContent.includes('搜索')
        && search.getBoundingClientRect().top>=sidebar.getBoundingClientRect().top;
    })()""")
    ui.type('#session-search', '中文 100%_')
    ui.check('history server title search finds row beyond first page', "document.querySelectorAll('#session-list .session-item').length===1&&document.querySelector('#session-list').textContent.includes('History target')&&window.smokeObservations.rpc.some(x=>x.method==='session.list.page'&&x.params.query==='中文 100%_'&&x.result?.sessions?.length===1)")
    ui.snapshot(output, 'history-desktop', 1440, 1000, follow_bottom=False)
    ui.driver.set_window_rect(width=1100, height=700)
    base.wait_for('history compact desktop window', lambda: ui.js('return innerWidth>1000&&innerWidth<1150&&innerWidth>innerHeight;'))
    ui.check('history actions and search fit compact desktop window', "document.documentElement.scrollWidth<=innerWidth&&document.querySelector('#session-search').getBoundingClientRect().right<=document.querySelector('#session-sidebar').getBoundingClientRect().right")
    ui.click('#sidebar-close')
    ui.check('history close returns focus and preserves the composer', "getComputedStyle(document.querySelector('#session-sidebar')).display==='none'&&!document.querySelector('#composer-input').disabled&&document.activeElement.id==='sidebar-toggle'&&document.querySelector('#sidebar-toggle').getAttribute('aria-expanded')==='false'")
    ui.click('#sidebar-toggle')
    ui.check('history reopen keeps the search filter and its result', "document.querySelector('#sidebar-toggle').getAttribute('aria-expanded')==='true'&&document.querySelector('#session-search').value==='中文 100%_'&&document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#inspector-toggle')
    ui.check('history session tools open without horizontal overflow', "!document.querySelector('#inspector').hidden&&document.documentElement.scrollWidth<=innerWidth")
    ui.snapshot(output, 'history-tools-landscape', 1100, 700, follow_bottom=False)
    ui.click('#inspector-close')
    ui.check('history workbench menu is in the topbar outside of the scrolling list',
             "!!document.querySelector('.topbar #app-menu-btn')&&!document.querySelector('#session-sidebar').contains(document.querySelector('#app-menu-btn'))")
    ui.open_workspace_settings(js=True)
    ui.check('history settings show a provider configuration entry', "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-tab-provider').offsetWidth>0")
    ui.click('#settings-tab-provider')
    ui.check('history provider configuration separates credentials from workspace login', "!document.querySelector('#settings-panel-provider').hidden")
    ui.snapshot(output, 'history-provider-settings', 1100, 700, follow_bottom=False)
    ui.click('#settings-close')
    base.require(ui.js('return location.hash;') == target_hash, 'history filtering cleared the selected session link')
    ui.js("""window.confirm = () => false;
      const prompt = document.querySelector('#prompt-override');
      prompt.value = 'synthetic unsaved prompt'; prompt.dispatchEvent(new Event('input', {bubbles:true}));
      location.hash = arguments[0];""", first_hash)
    ui.check('cancelling history switch keeps the current link and prompt draft',
             "location.hash===" + json.dumps(target_hash) + "&&document.querySelector('#chat-title').textContent==='History target 中文 100%_'&&document.querySelector('#prompt-override').value==='synthetic unsaved prompt'")
    base.require(fixture.count == 0, 'history reading made a model request')
    report['history'] = {'sessions': 103, 'pages': [100, 3], 'title_search': True,
                         'reload_outside_first_page': True, 'same_page_links': True,
                         'cancel_preserves_prompt_draft': True, 'sidebar_controls': True,
                         'activity_header_stays_visible': True, 'model_requests': fixture.count}


def exercise_progress(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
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

    base.require(seed_progress('<img src=x> User checkpoint', True)['revision'] == 1, 'legacy progress save must remain available')
    ui.check('an open panel reads a saved checkpoint safely', "document.querySelector('#progress-overview h4')?.textContent.includes('User checkpoint') && !document.querySelector('#progress-overview img')")
    base.require(fixture.count == 0, 'reading or saving progress started a model')
    ui.close_inspector()
    ui.type('#composer-input', 'Browser progress checkpoint')
    ui.click('#send-btn')
    ui.check('progress model tool loop completed', "document.querySelector('#transcript-list').textContent.includes('PROGRESS CHECKPOINT RECORDED') && document.querySelector('#run-active').textContent==='—'")
    ui.panel('#progress-panel')
    ui.check('model checkpoint appears as a title, content and time', "document.querySelector('#progress-overview h4')?.textContent==='Review the next result' && document.querySelector('#progress-overview .progress-content')?.textContent.includes('Model checkpoint') && !!document.querySelector('#progress-overview time[datetime]')")
    base.require(seed_progress('User revised checkpoint', False)['revision'] == 3, 'legacy CAS disable must remain compatible')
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
    ui.driver.navigate(ui.js('return location.href;'))
    ui.check('progress reload restores session', "!document.querySelector('#app-view').hidden && !!document.querySelector('#session-list .is-selected')")
    observe(ui)
    ui.panel('#progress-panel')
    ui.check('progress reload restores the latest report', "document.querySelector('#progress-overview h4')?.textContent==='User revised checkpoint' && !!document.querySelector('#progress-overview time[datetime]') && !document.querySelector('#progress-maintenance,#progress-provenance,#progress-history')")
    ui.snapshot(output, 'progress-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'progress-narrow', 438, 1000, follow_bottom=False)
    ui.check('progress narrow layout and XSS safety', "document.documentElement.scrollWidth<=window.innerWidth && !document.querySelector('#progress-overview img')")
    base.require(fixture.count == 4 and fixture.rejected == 0 and fixture.errors == 0,
                 'progress model count or fixture validation differs')
    report['progress'] = {'model_requests': fixture.count, 'user_and_model_updates': True,
                          'page_reload': True, 'disabled_injection': True, 'actual_width': ui.js('return window.innerWidth;')}


def exercise_automations(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Actual Firefox form actions, real Core scheduler and loopback model."""
    report['boundaries'] = {'provider': 'local loopback mock', 'real_s1': False,
                            'automation': 'UTC once/elapsed interval; existing session budget and permissions'}
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('automations login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('automations capabilities', "!document.querySelector('#app-view').hidden && (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('automation.save')")
    ui.type('#session-title', 'Automations browser acceptance')
    ui.click('#create-session-btn')
    ui.check('automation session created', "!!document.querySelector('#session-list .is-selected')")
    ui.panel('#automations-panel')
    ui.type('#automation-title', '<img src=x> once')
    ui.type('#automation-prompt', 'Browser scheduled check')
    ui.js("document.querySelector('#automation-due_at').value='2026-01-01T00:00:00Z'; document.querySelector('#automation-timezone').value='Asia/Shanghai';")
    ui.click('#automation-save')
    ui.check('one-shot saved through real RPC', "document.querySelector('#automations-list').children.length===1 && !document.querySelector('#automation-save').disabled")
    first = ui.js("return document.querySelector('#automations-list li').dataset.automationId;")
    card = '#automations-list [data-automation-id="' + first + '"]'
    ui.check('one-shot model result persisted', "document.querySelector('#transcript-list').textContent.includes('Automation browser result 1') && document.querySelector('#run-active').textContent==='—'")
    ui.click(card + ' button:nth-child(3)')
    ui.check('one-shot result is completed', "document.querySelector('#automation-results').textContent.includes('运行已完成')")
    ui.check('automation title is safe text', "!document.querySelector('#automations-list img') && document.querySelector('#automations-list').textContent.includes('<img src=x>')")
    ui.driver.navigate(ui.js('return location.href;'))
    ui.check('reload restores selected session', "!document.querySelector('#app-view').hidden && !!document.querySelector('#session-list .is-selected')")
    observe(ui)
    ui.panel('#automations-panel')
    ui.click('#automations-refresh')
    ui.check('reload reconciles one-shot without reexecution', "document.querySelector('#automations-list').children.length===1")
    base.require(fixture.count == 1, 'one-shot executed again after reload')
    ui.click('#automation-new')
    ui.type('#automation-title', 'periodic')
    ui.type('#automation-prompt', 'Browser scheduled check periodic')
    ui.js("document.querySelector('#automation-due_at').value='2026-01-01T00:00:00Z';")
    ui.type('#automation-interval_seconds', '60')
    ui.click('#automation-enabled')
    ui.click('#automation-save')
    ui.check('paused periodic saved', "document.querySelector('#automations-list').children.length===2 && !document.querySelector('#automation-save').disabled")
    periodic = ui.js("return [...document.querySelectorAll('#automations-list li')].find(n=>n.querySelector('strong')?.textContent==='periodic').dataset.automationId;")
    card2 = '#automations-list [data-automation-id="' + periodic + '"]'
    base.require(fixture.count == 1, 'paused definition dispatched')
    ui.click(card2 + ' button:nth-child(2)')
    ui.check('resume coalesces missed periods', "document.querySelector('#transcript-list').textContent.includes('Automation browser result 2') && document.querySelector('#run-active').textContent==='—'")
    ui.click('#automations-refresh')
    ui.check('periodic refresh reconciled revision', "!document.querySelector('#automation-save').disabled && document.querySelector('#automations-status').textContent.includes('2 个任务')")
    ui.click(card2 + ' button:nth-child(2)')
    ui.check('periodic pause accepted', "document.querySelector('" + card2 + " button:nth-child(2)').textContent==='恢复' && !document.querySelector('#automation-save').disabled")
    ui.click(card2 + ' button:nth-child(1)')
    ui.js("document.querySelector('#automation-title').value='periodic edited';")
    ui.click('#automation-save')
    ui.check('edit persists through CAS', "document.querySelector('#automations-list').textContent.includes('periodic edited') && !document.querySelector('#automation-save').disabled")
    ui.schedule_click(card + ' button:nth-child(4)')
    ui.take_alert(accept=True)
    ui.check('delete hides definition and preserves other schedule', "document.querySelector('#automations-list').children.length===1 && !document.querySelector('#automation-save').disabled")
    ui.click(card2 + ' button:nth-child(3)')
    ui.check('periodic has exactly one catch-up receipt', "[...document.querySelectorAll('#automation-results p')].filter(n=>n.textContent.includes('运行已完成')).length===1")
    ui.snapshot(output, 'automations-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'automations-narrow', 438, 1000, follow_bottom=False)
    ui.check('automation panel narrow layout', "document.documentElement.scrollWidth<=window.innerWidth && !document.querySelector('#automations-list img')")
    base.require(fixture.count == 2 and fixture.rejected == 0 and fixture.errors == 0,
                 'automation provider count or fixture errors differ')
    report['automations'] = {'once_id': first, 'periodic_id': periodic, 'model_requests': fixture.count,
                              'crud': True, 'page_reload': True, 'missed_periods_coalesced': True}


def exercise_jobs(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    """Focused real-Core/Firefox H-05 acceptance with a loopback model only."""
    report['boundaries'] = {
        'provider': 'local loopback mock', 'real_s1': False, 'full_m5': False,
        'jobs_fixture': 'temporary workspace; noninteractive argv; no PTY/stdin',
        'old_core_browser': False,
    }
    report['stage'] = 'jobs: login'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('jobs login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('jobs login and five operator capabilities', """(() => {
      const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
      return !document.querySelector('#app-view').hidden
        && ['job.list','job.status','job.output','job.wait','job.cancel'].every(c=>caps.includes(c));
    })()""")
    ui.type('#session-title', 'Background jobs browser acceptance')
    ui.click('#create-session-btn')
    ui.check('jobs session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('jobs session selected', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    sid = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    base.require(isinstance(sid, str) and sid, 'jobs session id missing')
    report['jobs'] = {'session_id': sid, 'pty_stdin': False}

    ui.type('#composer-input', 'Browser background start')
    ui.click('#send-btn')
    ui.panel('#approvals-panel')
    ui.inspect_pending_approval()
    ui.check('job.start requires exact manual approval and shows the real bound directory', """(() => {
      const b=document.querySelector('button[aria-label="允许当前待审批操作"]');
      const a=b?.closest('.approval-item');
      return !!b&&!b.disabled&&a?.textContent.includes('job.start')
        &&a.querySelector('.approval-command')?.textContent.includes('browser-job-runs')
        &&[...a.querySelectorAll('.approval-facts')].some(row=>row.textContent==='工作目录（cwd，宿主路径）：'+JSON.stringify(""" + json.dumps(str(Path(workspace).resolve())) + """));
    })()""")
    base.require(not (Path(workspace) / 'browser-job-runs').exists(),
                 'background command ran before approval')
    ui.type('.approval-actions textarea', 'Allow this isolated background fixture once')
    ui.inspect_pending_approval()
    ui.click('button[aria-label="允许当前待审批操作"]')
    ui.close_inspector()
    ui.check('model continues after durable job acceptance', """(() => {
      return document.querySelector('#transcript-list').textContent.includes('JOB MODEL CONTINUE')
        &&document.querySelector('#run-active').textContent==='—'
        &&[...document.querySelectorAll('#jobs-list .job-item')].some(x=>x.querySelector('.badge')?.textContent==='运行中');
    })()""")
    job_id = ui.js("return document.querySelector('#jobs-list .job-item')?.dataset.jobId||null;")
    base.require(isinstance(job_id, str) and job_id, 'running browser job id missing')
    report['jobs']['read_job_id'] = job_id
    card = '#jobs-list .job-item[data-job-id="' + job_id + '"]'
    ui.click(card + ' .job-output-details > summary')
    ui.check('running job incremental stdout is safe and incomplete', """(() => {
      const card=document.querySelector(""" + json.dumps(card) + """);
      return card?.querySelector('.job-output')?.textContent.includes('FIRST <img src=x onerror=window.__smokeJobXss=1>')
        &&!card.querySelector('.job-output')?.textContent.includes('SECOND')
        &&!card.querySelector('img,script,iframe,object,embed')
        &&typeof window.__smokeJobXss==='undefined'
        &&document.querySelector('#jobs-refresh-note').textContent.includes('按已保存的序号增量读取输出');
    })()""")
    base.require((Path(workspace) / 'browser-job-runs').read_text() == 'run\n',
                 'background command executed more than once while reading output')
    output_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='job.output'&&x.result).length;")
    time.sleep(1.2)
    output_calls_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='job.output'&&x.result).length;")
    base.require(output_calls_after <= output_calls + 4,
                 'job output details caused an unbounded render/refresh loop')
    report['jobs']['idle_output_rpc_delta'] = output_calls_after - output_calls

    ui.click(card + ' .job-actions button[data-cap="job.wait"]')
    ui.check('bounded wait expires without reexecution', """(() => {
      return document.querySelector('#jobs-status').textContent.includes('等待到期')
        &&document.querySelector('#jobs-status').textContent.includes('未重新执行')
        &&document.querySelector(""" + json.dumps(card) + """)?.querySelector('.badge')?.textContent==='运行中';
    })()""")
    base.require((Path(workspace) / 'browser-job-runs').read_text() == 'run\n',
                 'bounded wait reran the background command')
    list_request_ok = ui.js("""return (() => {
      const lists=window.smokeObservations.rpc.filter(x=>x.method==='job.list'&&x.result);
      return lists.length>0&&lists.every(entry=>entry.result.jobs.every(job=>{
        const keys=Object.keys(job.request||{});
        return keys.every(key=>['name','summary','plan_hash'].includes(key))
          &&!Object.hasOwn(job.request||{},'arguments')&&!Object.hasOwn(job.request||{},'env');
      }));
    })();""")
    base.require(list_request_ok, 'job.list leaked full argv/env instead of a summary')
    ui.check('jobs desktop layout has no horizontal overflow', """(() => {
      const list=document.querySelector('#jobs-list');
      return document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
        &&list.scrollWidth<=list.clientWidth+1;
    })()""")
    ui.js("const d=document.querySelector('#inspector');d.scrollTop=d.scrollHeight;return true;")
    ui.snapshot(output, 'desktop-jobs-running', 1440, 1000)
    ui.driver.set_window_rect(width=438, height=900)
    base.wait_for('jobs narrow viewport', lambda: ui.js('return window.innerWidth<=500;'))
    ui.check('jobs narrow layout and controls stay contained', """(() => {
      const list=document.querySelector('#jobs-list'),card=document.querySelector(""" + json.dumps(card) + """);
      return document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
        &&list.scrollWidth<=list.clientWidth+1
        &&[...card.querySelectorAll('button,summary')].every(e=>e.getBoundingClientRect().width>0);
    })()""")
    ui.js("const d=document.querySelector('#inspector');d.scrollTop=d.scrollHeight;return true;")
    ui.snapshot(output, 'narrow-jobs-running', 438, 900)
    ui.driver.set_window_rect(width=1440, height=1000)
    base.wait_for('jobs desktop restored', lambda: ui.js('return window.innerWidth>1000;'))

    ui.js("const title=document.querySelector(arguments[0]+' .job-output-details summary');window.smokeJobFocus=title;title.focus();", card)
    # Let the durable job_completion, not an extra human prompt, trigger job_read.
    (Path(workspace) / 'continue-job').write_text('release exactly once\n', encoding='utf-8')
    ui.check('model job_read observes completed reaped output', """(() => {
      const card=document.querySelector(""" + json.dumps(card) + """);
      return document.querySelector('#transcript-list').textContent.includes('JOB MODEL READ COMPLETE')
        &&document.querySelector('#run-active').textContent==='—'
        &&card?.querySelector('.badge')?.textContent==='已完成'&&card?.textContent.includes('进程已回收：是')
        &&card?.querySelector('.job-output')?.textContent.includes('SECOND');
    })()""")
    ui.check('reading job output keeps the same focus across completion and output reconciliation', "document.activeElement===window.smokeJobFocus&&window.smokeJobFocus.parentElement.open")
    base.require((Path(workspace) / 'browser-job-runs').read_text() == 'run\n',
                 'job_read or job.finished reran the background command')
    ui.check('job.started/job.finished websocket evidence observed', """(() => {
      const events=window.smokeObservations.jobEvents;
      return events.some(x=>x.method==='job.started'&&x.params.id===""" + json.dumps(job_id) + """)
        &&events.some(x=>x.method==='job.finished'&&x.params.id===""" + json.dumps(job_id) + """
          &&x.params.status==='completed'&&x.params.result?.reaped===true);
    })()""")
    ui.js("const d=document.querySelector('#inspector');d.scrollTop=d.scrollHeight;return true;")
    ui.snapshot(output, 'desktop-jobs-completed', 1440, 1000)

    ui.type('#composer-input', 'Browser background cancel')
    ui.click('#send-btn')
    ui.panel('#approvals-panel')
    ui.check('second job.start approval is pending', """!!document.querySelector('button[aria-label="允许当前待审批操作"]')""")
    ui.type('.approval-actions textarea', 'Allow the second isolated job so cancel can be verified')
    ui.inspect_pending_approval()
    ui.click('button[aria-label="允许当前待审批操作"]')
    ui.close_inspector()
    ui.check('second background job accepted and running', """(() => {
      return document.querySelector('#transcript-list').textContent.includes('JOB MODEL CANCEL ACCEPTED')
        &&document.querySelector('#run-active').textContent==='—'
        &&[...document.querySelectorAll('#jobs-list .job-item')].some(x=>x.dataset.jobId!==""" + json.dumps(job_id) + """
          &&x.querySelector('.badge')?.textContent==='运行中');
    })()""")
    cancel_id = ui.js("return [...document.querySelectorAll('#jobs-list .job-item')].find(x=>x.dataset.jobId!==" + json.dumps(job_id) + ")?.dataset.jobId||null;")
    base.require(isinstance(cancel_id, str) and cancel_id, 'cancel browser job id missing')
    report['jobs']['cancel_job_id'] = cancel_id
    cancel_card = '#jobs-list .job-item[data-job-id="' + cancel_id + '"]'
    ui.click(cancel_card + ' .job-actions button[data-cap="job.cancel"]')
    ui.check('cancel returns terminal and reaped evidence', """(() => {
      const card=document.querySelector(""" + json.dumps(cancel_card) + """);
      return card?.querySelector('.badge')?.textContent==='已取消'&&card?.textContent.includes('进程已回收：是')
        &&document.querySelector('#jobs-status').textContent.includes('取消已结束')
        &&document.querySelector('#jobs-status').textContent.includes('进程已回收：是');
    })()""")
    ui.check('job.cancel preserves terminal RPC status and reaping evidence', """(() => {
      const cancel=window.smokeObservations.rpc.find(x=>x.method==='job.cancel'&&x.params.job_id===""" + json.dumps(cancel_id) + """&&x.result);
      return cancel?.result.timed_out===false&&cancel.result.job?.status==='cancelled'&&cancel.result.job.result?.reaped===true;
    })()""")
    base.require((Path(workspace) / 'browser-job-cancel-runs').read_text() == 'cancel\n',
                 'cancel fixture execution count differs')
    ui.check('jobs browser has no script errors or RPC failures', """(() => {
      return window.smokeObservations.errors===0
        &&document.scripts.length===window.smokeObservations.scripts
        &&document.images.length===window.smokeObservations.images
        &&typeof window.__smokeJobXss==='undefined'
        &&!window.smokeObservations.rpc.some(x=>x.error||x.transportError);
    })()""")
    ui.check('cancel notice turn finished without another human prompt', "document.querySelector('#transcript-list').textContent.includes('JOB MODEL CANCEL NOTICE CONSUMED')&&document.querySelector('#run-active').textContent==='—'")
    from browser_smoke_workbench import Api
    api = Api(endpoint, token)

    def settled_state():
        state = api.rpc('session.state', {'session_id': sid})
        return state if state['active_run_id'] is None else None

    settled = base.wait_for('job notice run durably settled', settled_state)
    notices = [row for row in settled['inputs'] if row.get('origin') == 'job_completion']
    base.require(sorted(row['id'] for row in notices) == sorted([job_id, cancel_id])
                 and all(isinstance(row.get('consumed_by'), str) and row['consumed_by'] for row in notices),
                 'each terminal job must have exactly one consumed job_completion input')
    base.require(fixture.count == 7, 'jobs fixture model request count differs')
    base.require(fixture.rejected == 0 and fixture.errors == 0,
                 'jobs fixture rejected/stream-error')
    report['jobs'].update({
        'model_requests': fixture.count, 'incremental_output': True,
        'model_read_completed': True, 'bounded_wait_no_rerun': True,
        'cancel_reaped': True, 'cancel_notice_consumed_once': True, 'narrow_438': True,
        'render_refresh_bounded': True, 'xss': False,
        'operator_rpc_count': 5,
    })
    report['checks'].extend([
        'jobs exact approval', 'jobs model continues after acceptance',
        'jobs incremental safe output', 'jobs bounded wait no rerun',
        'jobs model read terminal result', 'jobs websocket reconciliation',
        'jobs cancel reaped', 'jobs narrow 438', 'jobs list summary only',
    ])


def exercise_ui(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    countdown_before = countdown_after = None
    expected_requests = 5
    # This slice runs only the isolated local mock provider. Keep the report
    # explicit about the coverage it does not claim: no real S1, no legacy
    # Core/Firefox compatibility claim, and no full M5.
    boundaries = {'provider': 'local mock', 'real_s1': False,
                  'old_core_firefox': False, 'full_m5': False}
    report['boundaries'] = boundaries
    auto_evidence_ref = str((output / 'team-auto-evidence.json').relative_to(base.ROOT))

    def count(expected, label, probes=None):
        report['stage'] = label
        with fixture.lock:
            base.require(fixture.count == expected, label + ': unexpected model POST count')
            if probes is not None:
                base.require(fixture.probes == probes, label + ': unexpected GET count')
        report['checks'].append(label)

    def stopped(label):
        ui.check(label, "document.querySelector('#control-chips').textContent.includes('用户停止：是')")

    def lifecycle(value):
        ui.check('lifecycle ' + value, "document.querySelector('#manage-lifecycle').textContent===" + json.dumps({'active': '活跃', 'archived': '已归档', 'deleted': '已删除'}[value]))

    def reselect(sid):
        ui.close_inspector()
        ui.click('#session-list .session-item[data-session-id="' + sid + '"]')
        ui.check('selected session ' + sid, "document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(sid))

    def replay(n, requests):
        ui.panel('#export-panel')
        before = (workspace / 'doc.txt').stat().st_mtime_ns
        ui.click('#replay-btn')
        ui.check(str(n) + ' matching read-only replay snapshots', "(()=>{const r=document.querySelector('#replay-result'),items=[...r.querySelectorAll('.replay-item')];return items.length===" + str(n) + "&&items.every(x=>x.querySelector('.badge')?.textContent==='匹配：是')&&['可回放：是','已访问网络：否','已调用工具：否'].every(t=>[...r.querySelectorAll('.replay-summary .badge')].some(b=>b.textContent===t));})()")
        ui.check('replay RPC preserves boolean evidence', """(() => {
          const replay=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.replay'&&x.result)?.result;
          return replay?.replayable===true&&replay.network_called===false&&replay.tools_called===false
            &&replay.requests?.length===""" + str(n) + """&&replay.requests.every(x=>x.matches===true);
        })()""")
        count(requests, 'replay has no model side effects')
        base.require((workspace / 'doc.txt').stat().st_mtime_ns == before, 'replay modified fixture')

    def export(mode):
        ui.panel('#export-panel')
        ui.click('#export-btn')
        ui.check('export options available', "!document.querySelector('#export-options').hidden&&!document.querySelector('#export-start-btn').disabled")
        ui.select('#export-mode', mode)
        existing = set(downloads.glob('*.zip'))
        ui.click('#export-start-btn')
        ui.check(mode + ' browser digest verified', "document.querySelector('#export-status').classList.contains('is-ok')&&document.querySelector('#export-status').textContent.includes('sha256 校验通过')")
        archive = base.wait_for(mode + ' ZIP downloaded', lambda: next((p for p in downloads.glob('*.zip') if p not in existing and base.zipfile.is_zipfile(p) and not list(downloads.glob('*.part'))), None))
        result = base.verify_archive(core, temp, archive)
        base.require(result.get('verified') is True and result.get('execution_authority') is False, 'offline verification or authority mismatch')
        report.setdefault('offline', {})[mode] = result
        return archive, result

    def refresh():
        n = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='session.state'&&x.result).length;")
        ui.close_inspector()
        ui.menu_click('#reconnect-btn')
        ui.check('real reconnect reconciled session', "window.smokeObservations.rpc.filter(x=>x.method==='session.state'&&x.result).length>" + str(n))

    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('login clears token', "!document.querySelector('#app-view').hidden&&document.querySelector('#token-input').value===''")
    ui.check('capabilities loaded', "(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('session.export')")
    ui.open_menu()
    ui.check('topbar workbench menu owns the single settings entry', """(() => {
      const menu=document.querySelector('#app-menu'), button=document.querySelector('#app-menu-btn');
      return button?.getAttribute('aria-label')==='工作台菜单' && button.getAttribute('aria-expanded')==='true'
        && menu && !menu.hidden && button.getAttribute('aria-controls')==='app-menu'
        && !!document.querySelector('#reconnect-btn') && !!document.querySelector('#logout-btn')
        && button.closest('.topbar') && menu.contains(document.querySelector('#settings-btn'))
        && document.querySelectorAll('#settings-btn').length===1
        && !document.querySelector('#global-settings-btn,#global-settings-dialog')
        && menu.contains(document.querySelector('#reconnect-btn')) && menu.contains(document.querySelector('#logout-btn'));
    })()""")
    ui.js("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('topbar workbench menu closes on Escape', "document.querySelector('#app-menu').hidden===true&&document.querySelector('#app-menu-btn').getAttribute('aria-expanded')==='false'")
    count(0, 'boot performs no provider calls', 0)
    ui.check('create and search start collapsed', """(() => {
      const create=document.querySelector('#create-session-form'),search=document.querySelector('#session-search-panel');
      return create.hidden && search.hidden
        && document.querySelector('#create-session-toggle').getAttribute('aria-expanded')==='false'
        && document.querySelector('#session-search-toggle').getAttribute('aria-expanded')==='false'
        && document.querySelector('#create-session-toggle').getClientRects().length>0
        && document.querySelector('#session-search-toggle').getClientRects().length>0;
    })()""")
    ui.click('#create-session-toggle')
    ui.check('plus expands create without opening search', "!document.querySelector('#create-session-form').hidden&&document.querySelector('#session-search-panel').hidden&&document.activeElement.id==='session-title'")
    ui.type('#session-title', 'draft-to-clear')
    ui.click('#session-search-toggle')
    ui.check('search expands while preserving the collapsed create draft', "document.querySelector('#create-session-form').hidden&&!document.querySelector('#session-search-panel').hidden&&document.querySelector('#session-title').value==='draft-to-clear'&&document.activeElement.id==='session-search'")
    ui.js("document.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true,cancelable:true}));return true;")
    ui.check('Escape collapses search and restores icon focus', "document.querySelector('#session-search-panel').hidden&&document.activeElement.id==='session-search-toggle'&&document.querySelector('#session-title').value==='draft-to-clear'")
    ui.js("document.querySelector('#session-title').value='';return true;")
    ui.type('#session-title', 'Browser smoke fixture')
    ui.click('#create-session-btn')
    ui.check('first session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.check('passive RPC observation active', "window.smokeObservations.rpc.some(x=>x.method==='session.create'&&x.result)")
    ui.click('#session-list .session-item')
    ui.check('first session selected and ready', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    sid1 = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    ui.check('activity details and controls start folded with a compact normal state', """(() => {
      const button=document.querySelector('#stop-boundary-btn');
      const hidden=typeof button.checkVisibility==='function'?!button.checkVisibility({checkVisibilityCSS:true,checkOpacity:true}):button.getClientRects().length===0;
      return document.querySelector('#activity-details').open===false&&document.querySelector('#activity-state').textContent==='空闲'&&hidden&&document.querySelector('#control-chips').textContent.includes('用户停止：否');
    })()""")
    ui.panel('#activity-details')
    ui.check('expanded activity exposes real queue run and control state', "document.querySelector('#activity-details').open&&document.querySelector('#queue-count').textContent.includes('待处理 0')&&document.querySelector('#queue-count').textContent.includes('运行 0')&&document.querySelector('#stop-boundary-btn').getClientRects().length>0&&document.querySelector('#control-chips').getClientRects().length>0")
    ui.check('activity input queue visible and empty', "document.querySelector('#queue-empty').getClientRects().length>0&&!document.querySelector('#queue-empty').hidden&&document.querySelector('#queue-list').children.length===0")
    ui.type('#composer-input', base.FIRST_INPUT)
    ui.click('#send-btn')
    from browser_smoke_workbench import Api
    api = Api(endpoint, token)
    scope_one = {'session_id': sid1}
    configuration = api.rpc('session.configuration', scope_one)
    base.require(configuration['permission_mode'] == 'workspace-write', 'default session permission is not workspace-write')
    ui.check('temporary stream separate from durable history', 'window.smokeObservations.previewSeparated')
    ui.check('first run completed and preview retired', "[...document.querySelectorAll('.msg-assistant h4')].some(x=>x.textContent==='Browser smoke complete')&&document.querySelector('#run-active').textContent==='—'&&document.querySelector('#runs-list').textContent.includes('已完成')&&document.querySelector('#preview-box').hidden")
    base.require((workspace / 'doc.txt').read_text() == 'after', 'workspace-policy write missing')
    state = api.rpc('session.state', scope_one)
    evaluations = state['approval_state']['evaluations']
    base.require(state.get('pending_approval_id') is None and len(evaluations) == 1
                 and evaluations[0]['source'] == 'policy' and evaluations[0]['category'] == 'workspace_builtin_policy'
                 and evaluations[0]['outcome'] == 'allowed', 'primary-root write did not use policy admission')
    ui.check('two durable tool results and no user approval',
             "document.querySelectorAll('.msg-tool').length===2"
             "&&!window.smokeObservations.rpc.some(x=>x.method==='approval.decide')")
    count(3, 'default primary-root write did not request AI approval')
    ui.check('raw input whitespace exact in DOM', "[...document.querySelectorAll('.msg-user .message-text')].some(e=>e.textContent===" + json.dumps(base.FIRST_INPUT) + ')')
    ui.check('safe Markdown literal HTML and safe links', r"""(()=>{const r=document.querySelector('#transcript-list'),o=window.smokeObservations;return document.scripts.length===o.scripts&&document.images.length===o.images&&!r.querySelector('script,img,iframe,object,embed')&&![...document.querySelectorAll('[href]')].some(e=>/^\s*javascript:/i.test(e.getAttribute('href')))&&typeof window.smokeInjected==='undefined'&&r.textContent.includes('<img src="invalid"')&&r.textContent.includes('<script>window.smokeInjected=1</script>')&&r.textContent.includes('javascript:window.smokeInjected=1');})()""")
    ui.check('highlight keeps exact code text', "document.querySelector('.msg-assistant pre code')?.textContent===" + json.dumps(base.CODE) + "&&document.querySelectorAll('.code-keyword').length>0")
    ui.panel('#history-panel')
    ui.type('#history-query', 'Browser smoke complete')
    ui.click('#history-search')
    ui.check('history body search returns visible assistant source', "document.querySelectorAll('#history-results li').length===1&&document.querySelector('#history-results').textContent.includes('助手')&&document.querySelector('#history-results').textContent.includes('<img src=')")
    ui.click('#history-results button[data-history-event]')
    ui.check('history event read preserves exact raw assistant text safely', "document.querySelector('#history-read-text').textContent===" + json.dumps(base.FINAL) + "&&!document.querySelector('#history-panel img,#history-panel script')")
    ui.js("const e=document.querySelector('#history-query');e.value='';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")
    ui.type('#history-query', 'Read doc.txt')
    ui.click('#history-search')
    ui.check('history original user text excludes injection envelope', "document.querySelectorAll('#history-results li').length===1&&document.querySelector('#history-results').textContent.includes('用户')&&!document.querySelector('#history-results').textContent.includes('Harness-added metadata')")
    ui.click('#history-results button[data-history-event]')
    ui.check('history user event read preserves leading whitespace', "document.querySelector('#history-read-text').textContent===" + json.dumps(base.FIRST_INPUT))
    ui.check('history read RPC binds the search source fingerprint', """(() => {
      const search=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.search'&&x.result);
      const read=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='session.event.get'&&x.result);
      const hit=search?.result?.matches?.[0];
      return !!hit&&read?.params?.event_id===hit.event_id&&read.params.expected_text_sha256===hit.text_sha256;
    })()""")
    ui.snapshot(output, 'history-body-desktop', 1440, 1000, follow_bottom=False)
    ui.snapshot(output, 'history-body-narrow', 438, 900, follow_bottom=False)
    ui.check('history body panel fits narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth&&document.querySelector('#history-query').getBoundingClientRect().right<=window.innerWidth")
    ui.driver.set_window_rect(width=1440, height=1000)
    count(3, 'history search and read make no model requests')
    ui.panel('#model-panel')
    ui.check('highlight stays enabled without a redundant local switch', "!document.querySelector('#code-highlight')&&document.querySelector('.msg-assistant pre code')?.textContent===" + json.dumps(base.CODE) + "&&document.querySelectorAll('.code-keyword').length>0")
    doc_bytes, doc_mtime = (workspace / 'doc.txt').read_bytes(), (workspace / 'doc.txt').stat().st_mtime_ns
    replay(3, 3)
    full, result = export('full')
    rr = result.get('replay', {})
    base.require(rr.get('network_called') is False and rr.get('tools_called') is False and len(rr.get('requests', [])) == 3 and all(x.get('matches') is True for x in rr['requests']), 'full offline replay mismatch')
    full_bytes = full.read_bytes()
    report['checks'].append('full download and offline three matches')

    ui.close_inspector()
    inputs = ui.js("return document.querySelectorAll('.msg-user').length;")
    submitted = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='session.submit').length;")
    queued_ids = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='session.state'&&x.result).at(-1).result.inputs.map(x=>x.id).sort();")
    ui.type('#composer-input', '  /stop\n')
    ui.click('#send-btn')
    stopped('slash stop leaves user stopped')
    ui.check('slash stop independent of ordinary input', "(()=>{const r=window.smokeObservations.rpc.find(x=>x.method==='session.command')?.result;return r?.control_only===true&&r.queued===false&&JSON.stringify(r.state.inputs.map(x=>x.id).sort())===" + json.dumps(json.dumps(queued_ids, separators=(',', ':'))) + "&&r.state.inputs.every(x=>x.consumed_by!==null)&&window.smokeObservations.rpc.filter(x=>x.method==='session.submit').length===" + str(submitted) + "&&document.querySelectorAll('.msg-user').length===" + str(inputs) + ";})()")
    count(3, 'slash stop no model request')
    ui.click('#stop-immediate-btn')
    stopped('immediate stop idle')
    ui.panel('#management-panel')
    ui.click('#archive-btn')
    lifecycle('archived')
    ui.check('archived read-only', "document.querySelector('#composer-input').disabled&&document.querySelector('#send-btn').disabled")
    ui.close_inspector()
    ui.select('#session-lifecycle-filter', 'archived')
    reselect(sid1)
    ui.panel('#management-panel')
    lifecycle('archived')
    ui.click('#restore-btn')
    lifecycle('active')
    stopped('archive restore does not resume')
    ui.click('#delete-btn')
    ui.check('delete requires confirmation', "!document.querySelector('#delete-confirm').hidden&&document.querySelector('#manage-lifecycle').textContent==='活跃'")
    ui.click('#delete-cancel-btn')
    ui.check('delete cancellation unchanged', "document.querySelector('#delete-confirm').hidden&&document.querySelector('#manage-lifecycle').textContent==='活跃'")
    ui.click('#delete-btn')
    ui.click('#delete-confirm-btn')
    lifecycle('deleted')
    ui.check('deleted read-only', "document.querySelector('#composer-input').disabled")
    ui.click('#restore-btn')
    lifecycle('active')
    stopped('delete restore does not resume')
    count(3, 'lifecycle operations no model request')

    ui.panel('#model-panel')
    binding_matches = model_binding_matches(
        'browser-fixture', '服务商：Legacy provider（legacy） · 请求模型：browser-fixture · 模型 ID：default')
    ui.check('legacy binding and model readiness',
             "document.querySelector('#model-provider').value==='legacy'&&"
             "document.querySelector('#model-select').value==='default'&&"
             f"{binding_matches}&&document.querySelector('#model-state').textContent.includes('就绪：是')")
    ui.check('single workspace shown', "document.querySelector('#model-workspace').textContent!=='—'&&document.querySelector('#model-workspace-line').textContent.includes('唯一当前工作区')")
    ui.check('legacy harness budget note explicit', "!document.querySelector('#model-context-note').hidden&&document.querySelector('#model-context-note').textContent.includes('不是模型的真实上下文能力')")
    ui.type('#prompt-override', base.PROMPT_TEXT)
    ui.check('prompt dirty exact draft', "document.querySelector('#prompt-override').value===" + json.dumps(base.PROMPT_TEXT) + "&&document.querySelector('#prompt-dirty').textContent.includes('未保存')")
    refresh()
    ui.panel('#model-panel')
    ui.check('dirty prompt survives reconciliation', "document.querySelector('#prompt-override').value===" + json.dumps(base.PROMPT_TEXT) + "&&document.querySelector('#prompt-dirty').textContent.includes('未保存')")
    ui.click('#prompt-save-btn')
    ui.check('prompt save sends exact original and persists', "window.smokeObservations.rpc.some(x=>x.method==='session.prompt.set'&&x.params.prompt===" + json.dumps(base.PROMPT_TEXT) + "&&!Object.hasOwn(x.params,'mode')&&x.result?.metadata?.system_prompt===" + json.dumps(base.PROMPT_TEXT) + ")&&document.querySelector('#prompt-dirty').textContent.includes('已保存')")
    refresh()
    ui.panel('#model-panel')
    ui.check('saved prompt survives server reconciliation', "document.querySelector('#prompt-override').value===" + json.dumps(base.PROMPT_TEXT))
    append_extra = '\nBROWSER-APPEND 原文  '
    append_prompt = base.PROMPT_TEXT + append_extra
    ui.select('#prompt-mode', 'append')
    ui.type('#prompt-override', append_extra)
    refresh()
    ui.panel('#model-panel')
    ui.check('append mode and exact body survive reconciliation as dirty drafts', "document.querySelector('#prompt-mode').value==='append'&&document.querySelector('#prompt-override').value===" + json.dumps(append_prompt) + "&&document.querySelector('#prompt-dirty').textContent.includes('未保存')")
    ui.click('#prompt-save-btn')
    ui.check('prompt append persists server mode body and effective source without inference', "window.smokeObservations.rpc.some(x=>x.method==='session.prompt.set'&&x.params.mode==='append'&&x.params.prompt===" + json.dumps(append_prompt) + "&&x.result?.metadata?.prompt_mode==='append'&&x.result?.metadata?.system_prompt===" + json.dumps(append_prompt) + ")&&document.querySelector('#prompt-mode').value==='append'&&document.querySelector('#prompt-dirty').textContent.includes('追加')&&document.querySelector('#model-config-prompt_source').textContent==='会话追加'")
    refresh()
    ui.panel('#model-panel')
    ui.check('saved append mode and body survive server reconciliation', "document.querySelector('#prompt-mode').value==='append'&&document.querySelector('#prompt-override').value===" + json.dumps(append_prompt) + "&&document.querySelector('#model-config-prompt_source').textContent==='会话追加'")
    ui.snapshot(output, 'desktop-prompt-append', 1440, 1000)
    ui.driver.set_window_rect(width=420, height=900)
    base.wait_for('append panel narrow viewport', lambda: ui.js('return window.innerWidth<=500;'))
    ui.check('420px prompt append controls remain contained', "document.querySelector('#prompt-mode').getBoundingClientRect().width>0&&document.querySelector('#prompt-override').getBoundingClientRect().width>0&&document.querySelector('#model-panel').scrollWidth<=document.querySelector('#model-panel').clientWidth+1&&document.documentElement.scrollWidth<=window.innerWidth+1")
    ui.snapshot(output, 'narrow-prompt-append', 420, 900)
    ui.driver.set_window_rect(width=1440, height=1000)
    base.wait_for('append panel desktop viewport restored', lambda: ui.js('return window.innerWidth>1000;'))
    ui.click('#prompt-clear-btn')
    ui.check('prompt clear null restores inheritance', "window.smokeObservations.rpc.some(x=>x.method==='session.prompt.set'&&x.params.prompt===null&&x.result?.metadata?.system_prompt===null&&x.result?.metadata?.prompt_mode==='override')&&document.querySelector('#prompt-override').value===''&&document.querySelector('#prompt-dirty').textContent.includes('继承')")
    ui.click('#model-save-btn')
    ui.check('model selection persisted', "window.smokeObservations.rpc.some(x=>x.method==='session.model.select'&&x.params.selection.provider_id==='legacy'&&x.params.selection.model_id==='default'&&x.result)&&document.querySelector('#model-status').classList.contains('is-ok')")
    stopped('model and prompt settings keep stopped')
    count(3, 'settings do not resume or infer', 0)
    ui.click('#model-probe-btn')
    ui.check('manual GET probe JSON confirms no inference', "(()=>{try{const r=JSON.parse(document.querySelector('#model-probe-result').textContent);return r.reachable===true&&r.inference_called===false&&JSON.stringify(r).includes('browser-fixture');}catch{return false;}})()")
    count(3, 'probe exactly one GET no POST', 1)
    stopped('probe keeps stopped')
    replay(3, 3)
    metadata, mr = export('metadata_only')
    base.assert_metadata_layout(metadata, sid1)
    mrr = mr.get('replay', {})
    base.require(metadata.name.endswith('-redacted.zip') and mr.get('redacted') is True and mr.get('network_called') is False and mr.get('tools_called') is False, 'metadata export identity or side effects')
    base.require(mrr.get('replayable') is False and mrr.get('redacted') is True and mrr.get('network_called') is False and mrr.get('tools_called') is False and mrr.get('execution_authority') is False, 'metadata-only must not replay')
    base.require(full.read_bytes() == full_bytes, 'metadata export changed full archive')
    report['checks'].append('metadata-only decoded layout and offline non-replayability')
    replay(3, 3)

    ui.close_inspector()
    ui.select('#session-lifecycle-filter', 'active')
    ui.type('#session-title', 'Browser unknown fixture')
    ui.click('#create-session-btn')
    ui.check('second session created and selected', "document.querySelectorAll('#session-list .session-item').length===2&&document.querySelector('#chat-title').textContent==='Browser unknown fixture'&&!document.querySelector('#composer-input').disabled")
    ui.check('composer advertises typed /compact without a persistent compact button', """(() => {
      const composer=document.querySelector('#composer-input');
      const note=document.querySelector('#composer-note')?.textContent||'';
      return !document.querySelector('#compact-btn') && !document.querySelector('#compact-status')
        && composer?.getAttribute('aria-describedby')?.split(/\\s+/).includes('composer-note')
        && note.includes('/compact') && note.includes('下一次发送前执行');
    })()""")
    report['compact'] = {'path': 'typed /compact', 'status': 'deferred until all fixture model requests are observed'}
    sid2 = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    base.require(sid1 != sid2, 'second session id not distinct')
    ui.type('#composer-input', base.SESSION_TWO_INPUT)
    ui.click('#send-btn')
    ui.check('chat names the blocking approval before opening tools', "!document.querySelector('#handle-approval').hidden&&document.querySelector('#chat-meta').textContent.includes('等待审批')")
    ui.click('#handle-approval')
    ui.check('approval focuses the pending dock without opening inspector', "document.querySelector('#inspector').hidden&&document.activeElement.id==='pending-approval-dock'")
    ui.panel('#approvals-panel')
    ui.check('inspector tabs keep one active pane, including a repeated click', """(() => {
      const nav=document.querySelector('#inspector-nav');
      const approvals=document.querySelector('#approvals-panel');
      const model=document.querySelector('#model-panel');
      const approvalTab=nav?.querySelector('#inspector-extra-tabs [aria-controls=approvals-panel]');
      if(!approvalTab?.getClientRects().length||!approvals?.open||model?.open)return false;
      const button=nav.querySelector('[data-panel-target="model-panel"]');
      button.click(); button.click();
      const selected=model.open&&!approvals.open&&button.getAttribute('aria-selected')==='true';
      approvalTab.click();
      return selected&&approvals.open&&!model.open;
    })()""")
    ui.check('inspector nav reflects exactly one visible pane', """(() => {
      const visible=[...document.querySelectorAll('#inspector > [data-tab-panel]')].filter(d=>d.getClientRects().length);
      const selected=[...document.querySelectorAll('#inspector-nav [data-panel-target]')]
        .filter(b=>b.getAttribute('aria-selected')==='true');
      return visible.length===1 && selected.length===1
        && visible[0].id===selected[0].dataset.panelTarget;
    })()""")
    ui.inspect_pending_approval()
    ui.check('command approval pending', "(()=>{const b=document.querySelector('button[aria-label=\"允许当前待审批操作\"]');return b&&!b.disabled&&b.closest('.approval-item').textContent.includes('unknown-started');})()")
    marker = workspace / base.UNKNOWN_MARKER
    base.require(not marker.exists(), 'command executed before approval')
    count(4, 'command approval fourth request')
    countdown_before = ui.js("const e=document.querySelector('.approval-item .approval-remaining');return e?e.textContent:null;")
    time.sleep(2.2)
    countdown_after = ui.js("const e=document.querySelector('.approval-item .approval-remaining');return e?e.textContent:null;")
    reason = 'Allow only this fake fixture command'
    ui.type('.approval-actions textarea', reason)
    ui.inspect_pending_approval()
    decision_mark = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('button[aria-label="允许当前待审批操作"]')
    base.wait_for('unknown marker exists', lambda: marker.is_file() and marker.stat().st_size > 0)
    marker_bytes, marker_mtime = marker.read_bytes(), marker.stat().st_mtime_ns
    ui.check('unknown run needs review and is idle', "document.querySelector('#control-chips').textContent.includes('未知结果待处理：是')&&document.querySelector('#run-active').textContent==='—'&&document.querySelector('#runs-list').textContent.includes('needs_review')")
    unknown = """(() => {
      const results=[...document.querySelectorAll('.tool-card details')]
        .filter(details=>details.querySelector('summary')?.textContent==='结果');
      if(results.length!==1)return false;
      const r=JSON.parse(results[0].querySelector('pre')?.textContent||'null');
      return r?.status==='unknown'&&r.effect==='unknown'&&r.result?.code==='timeout'
        &&r.result.scripts?.length===1&&r.result.scripts[0].reaped===true;
    })()"""
    ui.check('original unknown timeout result is reaped', unknown)
    manual = api.rpc('session.state', {'session_id': sid2})['approval_state']['evaluations']
    base.require(any(row['source'] == 'human' for row in manual), 'command did not record the human approval source')
    # Check public history facts during the existing visit, before inspecting sensitive detail.
    approved_id = ui.check('human command approval has a matching settled Core receipt', """(() => {
      const sid=""" + json.dumps(sid2) + """;
      const calls=window.smokeObservations.rpc.slice(""" + str(decision_mark) + """).filter(c=>c.method==='approval.decide');
      const get=calls[0], a=get?.result?.approval;
      return calls.length===1 && get.http===200 && get.params?.approved===true && get.params.session_id===sid
        && a?.id && a.id===get.params.approval_id && a.session_id===sid && a.source==='human' && a.status==='approved'
        && a.request?.risk==='manual' && a.request.tool==='command.execute' ? a.id : false;
    })()""")
    history_review = '#approvals-list details[data-approval-key=' + json.dumps('history:' + approved_id) + ']'
    history_record = 'const d=document.querySelector(' + json.dumps(history_review) + ');'
    history_mark = ui.js('return window.smokeObservations.rpc.length;')
    history_reads = 'const calls=window.smokeObservations.rpc.slice(' + str(history_mark) + ');'
    ui.check('matching approval history starts collapsed with a public summary', '(() => {' + history_record + """
      const summary=d?.querySelector(':scope > summary');
      const selected=document.querySelector('#session-list .session-item.is-selected');
      return selected?.dataset.sessionId===""" + json.dumps(sid2) + """ && d?.open===false
        && summary?.getClientRects().length>0 && getComputedStyle(summary).visibility==='visible'
        && summary.textContent==='运行命令 · 人工审批 · 已允许'
        && !document.querySelector('#approvals-list').textContent.includes(""" + json.dumps(reason) + """);
    })()""")
    ui.click(history_review + ' > summary')
    ui.check('native approval history disclosure shows public facts without inspecting', '(() => {' + history_record + history_reads + """
      const facts=[...(d?.querySelectorAll(':scope > .approval-facts')??[])];
      return d?.open===true && facts.some(row=>row.getClientRects().length>0 && getComputedStyle(row).visibility==='visible'
          && row.textContent==='风险：仅人工 · 来源：人工审批 · 状态：已允许 · 工具：command.execute')
        && d.querySelector('.approval-operation')?.childElementCount===0
        && !d.querySelector('pre,textarea,[data-decision]') && !document.querySelector('#approvals-list .approval-json')
        && !calls.some(c=>c.method==='approval.inspect'||c.method==='approval.decide');
    })()""")
    ui.click(history_review + ' > button')
    ui.check('explicit history inspection only reads the matching decision note', '(() => {' + history_record + history_reads + """
      const ids=""" + json.dumps({'session_id': sid2, 'approval_id': approved_id}) + """;
      const reads=calls.filter(c=>c.method==='approval.inspect');
      const get=reads[0], result=get?.result, reason=""" + json.dumps(reason) + """;
      const note=[...(d?.querySelectorAll('.approval-operation > .approval-facts')??[])].find(row=>row.textContent==='审批备注：'+reason);
      return d?.open===true && reads.length===1 && get.http===200 && result?.can_allow===false
        && Object.entries(ids).every(([key,value])=>get.params?.[key]===value&&result[key]===value)
        && result.display?.decision_note===reason && note?.getClientRects().length>0 && getComputedStyle(note).visibility==='visible'
        && !d.querySelector('pre:not(.approval-command),textarea,[data-decision]') && !document.querySelector('#approvals-list .approval-json')
        && !calls.some(c=>c.method==='approval.decide');
    })()""")
    report['approval_history'] = {'session_id': sid2, 'approval_id': approved_id, 'explicit_inspections': 1}
    no_review_rpc = "!window.smokeObservations.rpc.some(x=>x.method?.startsWith('tool.verification.'))"
    review_writes = "window.smokeObservations.rpc.filter(x=>x.method==='tool.verification.acknowledge'||x.method==='tool.verification.submit')"
    acknowledge = '#tool-outcome-acknowledge-btn'
    ui.check('unknown outcome blocks send and resume pending explicit action',
             "!document.querySelector('#tool-outcome-notice').hidden"
             "&&document.querySelector('#send-btn').disabled&&document.querySelector('#resume-btn').disabled"
             "&&!document.querySelector('#verification-section,.verification-submit')&&" + no_review_rpc)
    count(4, 'unknown does not auto resume')
    scope = {'session_id': sid2}
    pending = api.rpc('tool.verification.list', scope)
    call, = pending['unresolved']
    base.require(pending['unresolved_total'] == 1 and pending['verifications_total'] == 0
                 and call['tool'] == 'command.execute' and call['status'] == 'unknown'
                 and 'unknown-started' in call['arguments_preview'], 'unexpected unresolved fixture call')
    ui.close_inspector()
    ui.schedule_click(acknowledge)
    dismissed = ui.take_alert(accept=False)
    base.require('command.execute #' + call['primary_seq'] in dismissed and '不认定成功' in dismissed,
                 'acknowledgement prompt did not identify the unknown result')
    ui.check('dismissal records nothing', review_writes + ".length===0&&document.querySelector('#send-btn').disabled")
    ui.schedule_click(acknowledge)
    ui.take_alert(accept=True)
    ui.check('review cleared but remains stopped', "document.querySelector('#control-chips').textContent.includes('未知结果待处理：否')&&document.querySelector('#control-chips').textContent.includes('用户停止：是')&&!document.querySelector('#resume-btn').disabled")
    reviewed = api.rpc('tool.verification.list', scope)
    record, = reviewed['verifications']
    base.require(reviewed['unresolved_total'] == 0 and record['call_id'] == call['call_id']
                 and record['primary_event_id'] == call['primary_event_id']
                 and record['resolution'] == 'acknowledged_unknown', 'Core did not preserve the unknown result')
    count(4, 'acknowledgement alone no model request')
    time.sleep(0.4)
    count(4, 'still idle before explicit resume')
    ui.close_inspector()
    ui.click('#composer-resume-btn')
    base.wait_for('fifth request after explicit resume', lambda: fixture.count == 5)
    ui.check('final answer after explicit resume', "document.querySelector('#transcript-list').textContent.includes(" + json.dumps(base.FINAL_TWO) + ")&&document.querySelector('#run-active').textContent==='—'")
    ui.check('original tool result remains unknown after verification', unknown)
    ui.check('resume does not submit another effect review', review_writes + ".length===1")
    ui.check('acknowledgement origin and unknown conclusion visible', "document.querySelector('[data-input-origin=operator_verification] .message-text')?.textContent.includes('Resolution: acknowledged_unknown')")
    base.require(fixture.final_body_verified, 'fifth request missing original unknown result or injected verification with timing')
    base.require(marker.read_bytes() == marker_bytes and marker.stat().st_mtime_ns == marker_mtime, 'unknown command was retried or marker rewritten')
    report['checks'].append('fifth request exact fixture contract and marker unchanged')
    reselect(sid1)
    stopped('first session still stopped')
    ui.check('first session tool history intact', "document.querySelectorAll('.msg-tool').length===2")
    base.require((workspace / 'doc.txt').read_bytes() == doc_bytes and (workspace / 'doc.txt').stat().st_mtime_ns == doc_mtime, 'first session file changed')
    reselect(sid2)
    replay(2, 5)
    ui.close_inspector()
    count(5, 'final exactly five POST and one GET', 1)
    with fixture.lock:
        base.require(fixture.rejected == 0 and fixture.errors == 0 and fixture.probe_rejected == 0, 'fixture errors or rejected requests')
    ui.check('page and observed RPC errors zero', "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>x.error||x.transportError)")
    # The shell shares a gutter, but prose is centered inside the scrollport
    # and limited to the visual guide's 47rem reading measure.
    measure_alignment = """(() => {
      const scroll=document.querySelector('#conversation-scroll');
      const reader=document.querySelector('#transcript-list')?.getBoundingClientRect();
      if(!scroll||!reader)return null;
      const style=getComputedStyle(scroll), paddingLeft=parseFloat(style.paddingLeft);
      const contentLeft=scroll.getBoundingClientRect().left+scroll.clientLeft+paddingLeft;
      const contentWidth=scroll.clientWidth-paddingLeft-parseFloat(style.paddingRight);
      const expectedWidth=Math.min(contentWidth,47*parseFloat(getComputedStyle(document.documentElement).fontSize));
      const expectedLeft=contentLeft+(contentWidth-expectedWidth)/2;
      const shell=Object.fromEntries(['.chat-header > div','#composer-input','.composer-controls']
        .map(s=>[s,document.querySelector(s)?.getBoundingClientRect().left??null]));
      const lefts=[contentLeft,...Object.values(shell)];
      const aligned=expectedWidth>0&&lefts.every(Number.isFinite)&&Math.max(...lefts)-Math.min(...lefts)<=1
        &&Math.abs(reader.left-expectedLeft)<=1&&Math.abs(reader.width-expectedWidth)<=1;
      return {...shell,'#transcript-list':reader.left,content_left:contentLeft,content_width:contentWidth,
        reading_width:reader.width,expected_reading_left:expectedLeft,expected_reading_width:expectedWidth,aligned};
    })()"""
    for name, width, height in [('desktop',1440,1000),('narrow',420,900)]:
        ui.snapshot(output, name, width, height, verify=True)
        ui.report.setdefault('alignment', {})[name] = ui.js('return ' + measure_alignment + ';')
        ui.check(name + ' uses one horizontal spacing rhythm', measure_alignment + '?.aligned===true')
        ui.panel('#activity-details')
        ui.report.setdefault('session_pulse_probe', {})[name] = ui.js("""return (()=>{
          const pulse=document.querySelector('#session-pulse'), composer=document.querySelector('#composer-form');
          if(!pulse||!composer)return null;
          const footer=composer.querySelector('.composer-footer'), send=footer?.querySelector('#send-btn');
          const box=node=>{if(!node)return null;const r=node.getBoundingClientRect();return {left:r.left,right:r.right,top:r.top,bottom:r.bottom,width:r.width,height:r.height};};
          return {viewport:[innerWidth,innerHeight],pulse:box(pulse),shown:!pulse.hidden,composer:box(composer),
            footer:box(footer),send:box(send),footer_scroll:footer?[footer.clientWidth,footer.scrollWidth]:null,
            metrics:[...pulse.querySelectorAll('.pulse-metric')].map(n=>({box:box(n),value:n.textContent.trim()})),
            runs:document.querySelector('#activity-details').querySelectorAll('#runs-list .run-item').length,
            scroll:[pulse.clientWidth,pulse.scrollWidth],
            tps:document.querySelector('#pulse-tps-metric')?.title, context:document.querySelector('#pulse-context-metric')?.title};
        })()""")
        ui.check(name + ' session metrics fit the composer footer beside send without horizontal overflow', """(() => {
          const footer=document.querySelector('#composer-form .composer-footer');
          const pulse=footer?.querySelector(':scope > #session-pulse'), send=footer?.querySelector('#send-btn');
          const panel=document.querySelector('#activity-details');
          if(!pulse||pulse.hidden||!send||!panel?.open)return false;
          const pr=pulse.getBoundingClientRect(),fr=footer.getBoundingClientRect(),sr=send.getBoundingClientRect();
          const metrics=[...pulse.querySelectorAll('.pulse-metric')];
          const values=['pulse-rounds','pulse-steps','pulse-tps','pulse-total-tokens','pulse-cache-rate','pulse-context']
            .map(id=>pulse.querySelector('#'+id)?.textContent?.trim());
          const runs=panel.querySelectorAll('#runs-list .run-item').length;
          const rects=metrics.map(e=>e.getBoundingClientRect());
          const rows=new Set(rects.map(r=>Math.round(r.top)));
          // Measure the wrapped metrics rather than require a particular CSS layout implementation.
          return pr.width>0 && pr.left>=fr.left-1 && pr.right<=fr.right+1 && pr.top>=fr.top-1 && pr.bottom<=fr.bottom+1
            && sr.width>0 && pr.right<=sr.left+1 && footer.scrollWidth<=footer.clientWidth+1
            && pulse.scrollWidth<=pulse.clientWidth+1 && metrics.length===6
            && rects.every(r=>r.width>0&&r.height>=12&&r.left>=pr.left-1&&r.right<=pr.right+1&&r.top>=pr.top-1&&r.bottom<=pr.bottom+1)
            && rows.size<=4
            && values.every(Boolean) && Number(values[0].replaceAll(',',''))===runs && /^[0-9]+$/.test(values[1].replaceAll(',',''))
            && /TPS|输出速率/.test(pulse.querySelector('#pulse-tps-metric')?.title)
            && pulse.querySelector('#pulse-context-metric')?.title.includes('上下文');
        })()""")
        ui.report.setdefault('session_pulse', {})[name] = ui.js("""return (() => {
          const pulse=document.querySelector('#session-pulse'),r=pulse.getBoundingClientRect();
          return {top:r.top,bottom:r.bottom,viewport:window.innerWidth,
            columns:getComputedStyle(pulse).gridTemplateColumns,
            values:Object.fromEntries(['pulse-rounds','pulse-steps','pulse-tps','pulse-total-tokens','pulse-cache-rate','pulse-context']
              .map(id=>[id,document.querySelector('#'+id).textContent]))};
        })()""")
        ui.panel('#model-panel')
        ui.check(name + ' readable model controls', "['#model-provider','#model-select','#prompt-override'].every(s=>{const r=document.querySelector(s).getBoundingClientRect();return r.width>=160&&r.height>=20;})")
        ui.check(name + ' readable model binding text', "(()=>{const e=document.querySelector('#model-binding'),r=e.getBoundingClientRect();return r.width>0&&r.height>=12&&getComputedStyle(e).fontSize!=='0px'&&e.textContent.trim().length>0;})()")
        if name == 'narrow':
            ui.check('narrow workbench gear sits in the topbar and covers no inspector field', """(() => {
              const b=document.querySelector('#app-menu-btn').getBoundingClientRect();
              const bar=document.querySelector('.topbar').getBoundingClientRect();
              const overlaps=[...document.querySelectorAll('#inspector input,#inspector select,#inspector textarea')]
                .some(e=>{const r=e.getBoundingClientRect();return b.left<r.right&&b.right>r.left&&b.top<r.bottom&&b.bottom>r.top;});
              return b.top>=bar.top-1 && b.bottom<=bar.bottom+1 && b.right<=window.innerWidth+1 && !overlaps;
            })()""")
            ui.report['inspector_metrics'] = ui.js("""return (() => {
              const box=s=>{const e=document.querySelector(s);if(!e)return null;const r=e.getBoundingClientRect();return {left:Math.round(r.left*10)/10,width:Math.round(r.width*10)/10};};
              const inspector=document.querySelector('#inspector');
              return {viewport:window.innerWidth, inspector:box('#inspector'), padding:getComputedStyle(inspector).paddingLeft,
                nav:box('#inspector-nav'), heading:box('#inspector > .section-heading h2'),
                summary:box('#model-panel > summary'), content:box('#model-panel > #model-state')};
            })()""")
        ui.snapshot(output, name + '-settings', width, height, verify=False)
        ui.close_inspector()
    for name, width, height in [('desktop-dialog',1440,1000),('narrow-dialog',420,900)]:
        ui.driver.set_window_rect(width=width, height=height)
        time.sleep(0.2)
        ui.open_workspace_settings()
        time.sleep(0.5)
        ui.snapshot(output, name, width, height, verify=False)
        for tab in ('provider', 'runtime', 'kb', 'ingress'):
            ui.check('settings tab is available (' + tab + ')', "(()=>{const tab=document.querySelector('#settings-tab-" + tab + "');return !!tab&&!tab.hidden&&!tab.disabled;})()")
            ui.js("document.querySelector('#settings-tab-" + tab + "').click(); return true;")
            time.sleep(0.35)
            ui.check('active settings tab stays inside the horizontal strip (' + name + '-' + tab + ')', """(() => {
              const strip=document.querySelector('#settings-tabs').getBoundingClientRect();
              const tab=document.querySelector('#settings-tab-""" + tab + """').getBoundingClientRect();
              return tab.width>0 && tab.left>=strip.left-1 && tab.right<=strip.right+1;
            })()""")
            ui.check('settings body scroll resets to top on tab switch (' + name + '-' + tab + ')', """(() => {
              const body=document.querySelector('#settings-dialog > .settings-body');
              return body.clientHeight>0 && body.scrollTop===0
                && !document.querySelector('#settings-center-note').textContent.includes('write-only')
                && !document.querySelector('#settings-center-note').textContent.includes('TOML/ENV');
            })()""")
            if tab == 'ingress':
                ui.check('plugin editable form is reachable while read-only details are folded (' + name + ')', """(() => {
                  const read=document.querySelector('#settings-ingress-readonly-details');
                  const form=document.querySelector('#settings-ingress-name');
                  return !!read && read.open===false && !!form && form.getBoundingClientRect().height>0;
                })()""")
            ui.snapshot(output, name + '-' + tab, width, height, verify=False)
        ui.click('#settings-close')
    ui.driver.set_window_rect(width=420, height=900)
    time.sleep(0.3)
    ui.check('narrow app menu does not cover the composer', """(() => {
      const b=document.querySelector('#app-menu-btn').getBoundingClientRect();
      const c=document.querySelector('#composer-form').getBoundingClientRect();
      return b.height>0 && (b.bottom<=c.top+1 || b.right<=c.left+1);
    })()""")

    # Provider settings are a separate, capability-gated surface. These checks
    # run after every historical assertion so the original 99-check contract is
    # unchanged. They never save a credential and never call a provider.
    settings_capable = ui.js(
        "return ['provider.settings.get','provider.settings.save','provider.settings.reset']"
        ".every(c=>(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes(c));")
    if not settings_capable:
        ui.check('provider settings entry hidden without capability',
                 "!document.querySelector('#settings-btn')||document.querySelector('#settings-btn').hidden")
        report['provider_settings'] = 'capabilities not advertised; skipped'
    else:
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.open_menu()
        ui.check('provider settings entry visible and accessible', """(() => {
          const b=document.querySelector('#settings-btn');
          return !!b && !b.hidden && !b.disabled && b.getClientRects().length>0 &&
            b.getAttribute('aria-controls')==='settings-dialog' &&
            b.textContent.trim()==='设置' &&
            b.getAttribute('aria-expanded')==='false';
        })()""")
        models_before = ui.js("return document.querySelector('#model-provider').options.length;")
        ui.open_menu()
        ui.open_workspace_settings()
        ui.js("document.querySelector('#settings-tab-provider').click();return true;")
        ui.check('provider settings dialog loaded editable catalog', """(() => {
          const d=document.querySelector('#settings-dialog');
          const source=document.querySelector('#settings-source').textContent;
          return !!d && d.open &&
            document.querySelectorAll('#settings-providers .settings-provider').length>=1 &&
            source.includes('provider-catalog.json') &&
            document.querySelector('#settings-default-provider').value==='legacy' &&
            document.querySelector('#settings-default-model').value==='default';
        })()""")
        ui.check('settings advanced details start folded until requested', """(() => {
          const details=[...document.querySelectorAll('#settings-dialog details:not([data-tab-panel])')];
          return details.length>0 && details.every(item=>item.open===false);
        })()""")
        providers_before = ui.js("return document.querySelectorAll('#settings-providers .settings-provider').length;")
        ui.check('provider cards default collapsed and fold with a clear toggle', """(() => {
          const pick=()=>({toggle:document.querySelector('#settings-providers .settings-provider-toggle'),
            body:document.querySelector('#settings-providers .settings-provider-body')});
          let item=pick(); if(!item.toggle||!item.body)return false;
          const initial=item.body.hidden===true&&item.toggle.getAttribute('aria-expanded')==='false';
          item.toggle.click();
          item=pick();
          const expanded=item.body.hidden===false&&item.toggle.getAttribute('aria-expanded')==='true';
          item.toggle.click();
          item=pick();
          return initial&&expanded&&item.body.hidden===true&&item.toggle.getAttribute('aria-expanded')==='false';
        })()""")
        ui.check('provider labels are Chinese business names and direct key is write-only', """(() => {
          const labels=[...document.querySelectorAll('#settings-providers label')].map(x=>x.textContent).join(' ');
          const input=document.querySelector('#settings-providers input[type=password]');
          const note=document.querySelector('#settings-note').textContent;
          return labels.includes('服务商 ID') && labels.includes('协议类型') && labels.includes('接口地址') &&
            !labels.includes('Provider ID') && !labels.includes('Base URL') &&
            !!input && input.getAttribute('autocomplete')==='new-password' && input.value==='' &&
            input.placeholder.includes('服务端私有文件 0600，不回显') &&
            note.includes('只写') && note.includes('不回显');
        })()""")
        ui.check('provider profile choices include OpenAI Responses without changing the draft', """(() => {
          const select=document.querySelector('#settings-providers select[id$="-profile"]');
          const values=[...select.options].map(option=>option.value);
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const current=get?.result?.catalog?.providers?.legacy?.profile;
          return values.includes('deep_seek') && values.includes('open_ai') &&
            values.includes('open_ai_responses') && select.value===current;
        })()""")
        ui.check('provider profile choices include Anthropic Messages without changing the draft', """(() => {
          const select=document.querySelector('#settings-providers select[id$="-profile"]');
          const values=[...select.options].map(option=>option.value);
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const current=get?.result?.catalog?.providers?.legacy?.profile;
          return values.includes('anthropic_messages') && select.value===current;
        })()""")
        ui.check('direct API key input matches the core credentials capability', """(() => {
          const input=document.querySelector('#settings-providers input[type=password]');
          const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
          const supported=caps.includes('provider.settings.credentials');
          return !!input && input.disabled!==supported;
        })()""")
        ui.report['provider_probe'] = ui.js("""return (() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const limits=get?.result?.limits, defs=get?.result?.defaults;
          const card=document.querySelector('#settings-providers .settings-provider');
          const timeout=card?.querySelector('input[id$="-connect_timeout_ms"]');
          const context=card?.querySelector('input[id$="-context_window"]');
          return {hasDefaults:!!defs?.provider,hasModel:!!defs?.model,hasLimits:!!limits,
            disabled:document.querySelector('#settings-add-provider')?.disabled,
            note:document.querySelector('#settings-provider-template-note')?.textContent,
            timeoutMax:timeout?.max,contextMax:context?.max,limits,activeTab:document.querySelector('.settings-tab[aria-selected="true"]')?.id};
        })()""")
        ui.check('provider defaults/limits are consumed from Core for new templates and bounds', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
          const defs=get?.result?.defaults, limits=get?.result?.limits;
          const card=document.querySelector('#settings-providers .settings-provider');
          const timeout=card?.querySelector('input[id$="-connect_timeout_ms"]');
          const context=card?.querySelector('input[id$="-context_window"]');
          return !!defs?.provider && !!defs?.model && !!limits
            && document.querySelector('#settings-add-provider').disabled===false
            && document.querySelector('#settings-provider-template-note').textContent.includes('Core')
            && Number(timeout?.max)===limits.max_timeout_ms
            && Number(context?.max)===limits.max_tokens;
        })()""")
        ui.check('provider settings controls have labels', """(() => {
          const controls=[...document.querySelectorAll('#settings-dialog input,#settings-dialog select,#settings-dialog textarea')];
          return controls.length>0 && controls.every(e=>e.id && document.querySelector('label[for="'+e.id+'"]'));
        })()""")
        ui.driver.set_window_rect(width=420, height=900)
        ui.check('420px settings dialog has no horizontal overflow', """(() => {
          const dialog=document.querySelector('#settings-dialog');
          const body=dialog.querySelector(':scope > .settings-body');
          return dialog.getBoundingClientRect().width<=window.innerWidth
            && dialog.scrollWidth<=dialog.clientWidth+1
            && body.clientWidth>0 && body.scrollWidth<=body.clientWidth+1
            && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1;
        })()""")
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.check('provider diagnostics expose credential state without secret values', """(() => {
          const badges=[...document.querySelectorAll('#settings-providers .settings-provider .badge')]
            .map(x=>x.textContent);
          const text=document.querySelector('#settings-dialog').textContent;
          return badges.some(x=>x.includes('读取时凭据')) &&
            !/sk-[A-Za-z0-9]{8,}/.test(text) &&
            !/api[_-]?key\\s*[:=]\\s*[^\\s]/.test(text);
        })()""")
        ui.check('provider settings get carries environment names only', """(() => {
          const e=window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.get'&&x.result).at(-1);
          if(!e)return false;
          const providers=Object.values(e.result.catalog?.providers||{});
          return providers.length===""" + str(providers_before) + """ &&
            providers.every(p=>typeof p.api_key_env==='string' &&
              !('api_key' in p) && !('apiKey' in p));
        })()""")
        ui.click('#settings-add-provider')
        ui.check('new provider expands and offers cancel without delete', """(() => {
          const cards=[...document.querySelectorAll('#settings-providers .settings-provider')];
          const card=cards.at(-1);
          return cards.length===""" + str(providers_before + 1) + """
            && !!card.querySelector('.settings-cancel-new')
            && card.querySelector('.settings-provider-toggle').getAttribute('aria-expanded')==='true'
            && !card.querySelector('.settings-provider-head .settings-delete');
        })()""")
        # Exercise actual navigation/close without persisting this throwaway draft.
        ui.check('new DeepSeek preset exposes independent model and search controls', """(() => {
          const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);
          return !!card.querySelector('[id$="-plugin"]') && !!card.querySelector('[id$="-web_search"]');
        })()""")
        ui.js("const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);window.__presetDraftId=card.querySelector('[id$=\"-plugin\"]').id;const key=card.querySelector('[id$=\"-api-key\"]');key.value='fake-browser-unsaved-key';key.dispatchEvent(new Event('input',{bubbles:true}));return true;")
        preset_id = ui.js("return window.__presetDraftId;")
        ui.select('#' + preset_id, 'deepseek')
        ui.click('#' + preset_id.removesuffix('-plugin') + '-web_search')
        ui.click('#settings-tab-runtime')
        ui.click('#settings-tab-provider')
        provider_scroll_top = ui.set_settings_scroll(120)
        ui.click('#settings-close')
        ui.check('close keeps configuration draft without a confirmation', "!document.querySelector('#settings-dialog').open")
        ui.open_workspace_settings()
        ui.check('reopen keeps preset choices and clears the unsaved key', """(() => {
          const select=document.getElementById(window.__presetDraftId);
          const prefix=window.__presetDraftId.replace(/-plugin$/,'');
          return select?.value==='deepseek' && document.getElementById(prefix+'-web_search').checked
            && document.getElementById(prefix+'-api-key').value===''
            && document.querySelector('#settings-dirty').textContent.includes('未保存');
        })()""")
        ui.check('reopen preserves real provider expansion and scroll position', """(() => {
          const card=[...document.querySelectorAll('#settings-providers .settings-provider')].at(-1);
          return !!card && !card.querySelector('.settings-provider-body').hidden
            && document.querySelector('#settings-dialog > .settings-body').scrollTop===""" + json.dumps(provider_scroll_top) + """
            && document.querySelector('#settings-dialog').open;
        })()""")
        ui.schedule_click('#settings-discard')
        ui.take_alert(accept=False)
        ui.check('cancelling discard keeps settings and draft', "document.querySelector('#settings-dialog').open&&!!document.getElementById(window.__presetDraftId)")
        ui.schedule_click('#settings-discard')
        ui.take_alert(accept=True)
        ui.check('confirming discard closes without saving', "!document.querySelector('#settings-dialog').open&&!window.smokeObservations.rpc.some(x=>x.method==='provider.settings.save')")
        ui.open_workspace_settings()
        ui.check('discarded new provider is absent after reload', "document.querySelectorAll('#settings-providers .settings-provider').length===" + str(providers_before))
        ui.click('#settings-add-provider')
        ui.click('#settings-providers .settings-cancel-new')
        ui.check('cancel new provider restores the unsaved card count', "document.querySelectorAll('#settings-providers .settings-provider').length===" + str(providers_before))
        ui.click('#settings-add-provider')
        ui.check('provider settings added throwaway provider', "document.querySelectorAll('#settings-providers .settings-provider').length==="
                 + str(providers_before + 1) + "&&document.querySelectorAll('#settings-providers .settings-model').length>="
                 + str(providers_before + 1))
        ui.click('#settings-collapse-all')
        ui.check('settings collapse-all closes provider bodies and advanced details', """(() => {
          const cards=[...document.querySelectorAll('#settings-providers .settings-provider')];
          return cards.every(card=>card.querySelector('.settings-provider-body').hidden===true)
            && [...document.querySelectorAll('#settings-dialog details:not([data-tab-panel])')].every(d=>d.open===false)
            && document.querySelector('#settings-status').textContent.includes('已收起');
        })()""")
        ui.click('#settings-save')
        ui.check('provider settings save refreshed model selectors', """(() => {
          const s=document.querySelector('#settings-status');
          return s.classList.contains('is-ok') && s.textContent.includes('已保存') &&
            document.querySelector('#model-provider').options.length===""" + str(models_before + 1) + """;
        })()""")
        ui.check('provider save re-reads full catalog before reporting success', """(() => {
          const calls=window.smokeObservations.rpc;
          const saveIndex=calls.map(x=>x.method).lastIndexOf('provider.settings.save');
          const getAfter=calls.findIndex((x,index)=>index>saveIndex&&x.method==='provider.settings.get'&&x.result);
          const s=document.querySelector('#settings-status');
          return saveIndex>=0 && getAfter>saveIndex && s.classList.contains('is-ok')
            && s.textContent.includes('已重新读取服务端目录')
            && document.querySelector('#settings-source').textContent.includes('provider-catalog.json');
        })()""")
        ui.check('provider settings save sent only catalog and env names', """(() => {
          const e=window.smokeObservations.rpc.filter(x=>x.method==='provider.settings.save'&&x.result).at(-1);
          if(!e)return false;
          const params=e.params||{};
          const providers=Object.values(params.catalog?.providers||{});
          const keys=Object.keys(params);
          return keys.every(k=>['catalog','expected_revision','credentials','clear_credentials'].includes(k)) && !!params.catalog &&
            (params.expected_revision===undefined||(typeof params.expected_revision==='string'?/^[A-Za-z0-9:_-]{8,256}$/.test(params.expected_revision):Number.isSafeInteger(params.expected_revision))) &&
            providers.length===""" + str(providers_before + 1) + """ &&
            providers.every(p=>typeof p.api_key_env==='string' &&
              !('api_key' in p) && !('apiKey' in p) && !('secret' in p) && !('token' in p));
        })()""")
        ui.js("window.confirm=()=>true;return true;")
        ui.click('#settings-reset')
        ui.check('provider settings reset restored server catalog', """(() => {
          const s=document.querySelector('#settings-status');
          return s.classList.contains('is-ok') && s.textContent.includes('已恢复') &&
            document.querySelector('#model-provider').options.length===""" + str(models_before) + """ &&
            document.querySelector('#settings-source').textContent.includes('provider-catalog.json');
        })()""")
        exercise_dynamic_tools_settings(ui, report)
        caps_now = ui.js("return (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);")
        if 'ingress.settings.get' in caps_now:
            ui.click('#settings-tab-ingress')
            base.wait_for('ingress settings current card loaded', lambda: ui.js(
                "return document.querySelector('#settings-ingress-current-name').textContent!=='不可得';"))
            ui.check('plugin settings tab shows read-only current and editable full ingress', """(() => {
              const panel=document.querySelector('#settings-panel-ingress');
              const current=panel.querySelector('section[aria-labelledby="settings-ingress-current-title"]')?.textContent||'';
              const controls=[...panel.querySelectorAll('input[id],textarea[id],select[id]')];
              const labels=[...panel.querySelectorAll('label')].map(x=>x.textContent).join(' ');
              return !panel.hidden && current.includes('当前进程信息（只读）')
                && /\\d+/.test(document.querySelector('#settings-ingress-current-args-count').textContent)
                && !document.querySelector('#settings-ingress-current-args')
                && controls.every(control => document.querySelector('label[for="'+control.id+'"]'))
                && labels.includes('启动参数（JSON 字符串数组，原样传递）')
                && (() => { try { const args=JSON.parse(document.querySelector('#settings-ingress-args').value); return Array.isArray(args)&&args.every(item=>typeof item==='string'); } catch { return false; } })()
                && labels.includes('环境变量白名单（一行一个变量名）')
                && document.querySelector('#settings-save').textContent==='保存插件'
                && document.querySelector('#settings-reset').textContent==='恢复启动配置'
                && !!document.querySelector('#settings-ingress-config')
                && !window.smokeObservations.rpc.some(x=>x.method==='ingress.settings.save'||x.method==='ingress.settings.reset');
            })()""")
            ui.driver.set_window_rect(width=420, height=900)
            ui.check('420px plugin form has no horizontal overflow', """(() => {
              const panel=document.querySelector('#settings-panel-ingress');
              const dialog=document.querySelector('#settings-dialog');
              return panel.scrollWidth<=panel.clientWidth+1
                && dialog.scrollWidth<=dialog.clientWidth+1
                && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1;
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            report['ingress_settings'] = {'tab': 'loaded read-only current + editable form', 'write': 'none'}
        else:
            report['checks'].append('plugin settings tab skipped (ingress.settings.get not advertised)')
        ui.click('#settings-close')
        ui.check('provider settings closed and collapsed', """(() => {
          const d=document.querySelector('#settings-dialog');
          const b=document.querySelector('#settings-btn');
          return !d.open && b.getAttribute('aria-expanded')==='false' && document.activeElement.id==='app-menu-btn';
        })()""")
        count(5, 'provider settings did not call model or probe', 1)
        with fixture.lock:
            base.require(fixture.rejected == 0 and fixture.errors == 0 and fixture.probe_rejected == 0,
                         'provider settings fixture side effects')
        report['checks'].append('provider settings fixture side effects zero')
        ui.check('provider settings page and observed RPC errors zero',
                 "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>x.error||x.transportError)")
        report['provider_settings'] = {
            'models_options_before': models_before,
            'models_options_after_save': models_before + 1,
            'providers_before': providers_before,
            'providers_after_save': providers_before + 1,
            'source': 'config then settings then config; reset restored selectors',
        }

    ui.check('history keeps event reading without the retired selection reader', """(() => {
      const read=document.querySelector('#history-panel #history-read-text');
      return read?.tagName==='PRE'
        && !document.querySelector('#reader-text,#reader-load-btn,#reader-clear-btn,[data-panel-target=reader-panel]');
    })()""")
    # This remains valid when usage is unavailable. The local estimate help
    # is the only allowed control; it is not a setting or submit action.
    ui.check('usage panel is present, read-only and non-blocking', """(() => {
      const panel=document.querySelector('#usage-panel');
      if(!panel || panel.tagName!=='DETAILS') return false;
      const body=panel.querySelector('#usage-body'),empty=panel.querySelector('#usage-empty');
      const warning=panel.querySelector('#usage-warning');
      const trigger=panel.querySelector('#usage-estimate-help-trigger'),help=panel.querySelector('#usage-estimate-help');
      const visible=(body && !body.hidden) || (empty && !empty.hidden);
      return visible && warning?.getAttribute('role')==='status'
        && trigger?.tagName==='BUTTON' && trigger.type==='button' && trigger.hasAttribute('data-field-help')
        && trigger.getAttribute('aria-controls')===help?.id && help?.getAttribute('role')==='note'
        && [...panel.querySelectorAll('form,button,input,select,textarea')].every(control=>control===trigger);
    })()""")
    count(5, 'usage panel did not call model or probe', 1)
    ui.check('usage compaction projection is present and safely degrades', """(() => {
      const section=document.querySelector('#usage-compaction');
      const oldCopy=document.body.textContent.includes('L2 摘要与手动 /compact 尚未实现');
      const hidden=section?.hidden===true;
      return !!section && section.tagName==='SECTION' && !oldCopy
        && (hidden || ['usage-compaction-mode','usage-compaction-covered','usage-compaction-l1','usage-compaction-l2','usage-compaction-keep']
          .every(id=>document.querySelector('#'+id)?.textContent?.length>0));
    })()""")
    # All scripted model/probe requests are done. Type /compact through the
    # ordinary composer; it must queue control-only, not send inference or remain
    # as a persistent button, and no later send occurs.
    with fixture.lock:
        requests_before_compact = (fixture.count, fixture.probes)
    ui.type('#composer-input', '/compact')
    ui.click('#send-btn')
    base.wait_for('typed /compact settled', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='session.command'&&x.params?.command==='/compact'&&(x.result||x.error));"))
    ui.check('typed /compact queues control-only without auto-send or model request', """(() => {
      const cmd=window.smokeObservations.rpc.filter(x=>x.method==='session.command'&&x.params?.command==='/compact').at(-1);
      return !!cmd?.result && cmd.result.control_only===true && cmd.result.queued===true
        && cmd.params?.session_id && document.querySelector('#composer-input').value===''
        && !document.querySelector('#compact-btn') && window.smokeObservations.errors===0;
    })()""")
    with fixture.lock:
        base.require((fixture.count, fixture.probes) == requests_before_compact,
                     'typed /compact sent a model/probe request')
    report['compact'] = {'path': 'typed /compact', 'status': 'queued', 'model_requests': 0}
    current_usage = """(() => {
      const sid=document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;
      return sid&&window.smokeObservations.rpc.findLast(x=>x.method==='session.state'&&x.result?.session?.id===sid)?.result.usage;
    })()"""
    usage_observed = ui.js("return !document.querySelector('#usage-body').hidden || Boolean(" + current_usage + ");")
    if not usage_observed:
        report['checks'].append('usage panel values not advertised (skipped)')
        report['usage'] = 'session.state.usage not advertised; skipped'
    else:
        ui.check('usage panel reflects observed session.state usage', """(() => {
          const body=document.querySelector('#usage-body'),usage=""" + current_usage + """;
          if(body.hidden||!usage)return false;
          const countMatches=(selector,label,value)=>{
            if(!Number.isSafeInteger(value)||value<0)return false;
            const formatted=value<10000 ? String(value) :
              value.toLocaleString('zh-CN',{notation:'compact',maximumFractionDigits:2})+'（'+value.toLocaleString('en-US')+'）';
            return body.querySelector(selector)?.textContent===label+formatted;
          };
          return countMatches('#usage-requests','模型响应：',usage.requests)
            && countMatches('#usage-missing','缺少可用用量数据 的响应：',usage.missing_usage)
            && ['#usage-last-input','#usage-estimated-input','#usage-remaining','#usage-total']
              .every(s=>body.querySelector(s)?.textContent?.length>0);
        })()""")
        ui.panel('#usage-panel')
        ui.check('usage panel metrics readable', "['#usage-last-input','#usage-estimated-input','#usage-remaining','#usage-total'].every(s=>{const e=document.querySelector(s);if(!e)return false;const r=e.getBoundingClientRect();return r.width>=40&&r.height>=12&&getComputedStyle(e).fontSize!=='0px';})")
        ui.close_inspector()
        ui.check('usage panel page and observed RPC errors zero',
                 "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>x.error||x.transportError)")
        report['usage'] = 'rendered observed session.state usage'
        ui.check('cumulative usage distinguishes reported reserved and unknown cost', """(() => {
          const c=document.querySelector('#usage-cumulative');
          return !!c && !c.hidden && document.querySelector('#usage-cumulative-counts').textContent.includes('含重试、摘要、审批及成员')
            && document.querySelector('#usage-cumulative-tokens').textContent.includes('预留/估算')
            && document.querySelector('#usage-cumulative-cost').textContent.includes('费用未知');
        })()""")

    def read_fixture_team_member(label, session_id, member_id, spec, *, idle=False):
        ui.navigate_panel('#settings-team-members')
        refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#settings-team-refresh')
        return ui.check(label, """(() => {
          const expected=""" + json.dumps({'id': member_id, 'session_id': session_id, **spec, 'idle': idle}) + """;
          const rpc=window.smokeObservations.rpc;
          const calls=rpc.slice(""" + str(refresh_mark) + """).filter(c=>c.method.startsWith('team.'));
          const get=calls.findLast(c=>c.method==='team.get'&&c.result), data=get?.result;
          const member=data?.members?.find(m=>m.id===expected.id);
          const panel=document.querySelector('#settings-team-members-details');
          const row=[...(panel?.querySelectorAll('#settings-team-members > .settings-team-member')||[])]
            .find(row=>[...row.querySelectorAll(':scope > p.hint')].some(meta=>
              meta.textContent==='id：'+expected.id+' · revision：'+member?.revision));
          if (get?.http!==200 || get.params.session_id!==expected.session_id || data?.session_id!==expected.session_id
              || data.team?.root_session_id!==expected.session_id || member?.role!=='member'
              || member.team_id!==data.team.id || member.name!==expected.name || member.context!==expected.context
              || !panel?.open || panel.hidden || !row?.getClientRects().length
              || row.querySelector('strong')?.textContent!==member.name
              || row.querySelector('.settings-team-context')?.textContent!==member.context
              || panel.querySelector('#settings-team-member-name,#settings-team-member-context,#settings-team-member-create')
              || rpc.some(c=>c.method==='team.member.create')
              || !calls.every(c=>c.params?.session_id===expected.session_id
                && ['team.get','team.message.list'].includes(c.method))) return false;
          if (expected.idle) {
            const activity=data.activity?.members?.find(m=>m.member_id===expected.id);
            const badge=row.querySelector('.settings-team-member-activity');
            if (member.status!=='active' || activity?.state!=='idle'
                || activity.active_dispatch_id!==null || activity.active_run_id!==null
                || ![...row.querySelectorAll('.settings-team-member-head > .badge')].some(b=>b.textContent==='活跃')
                || badge?.textContent!=='活动：空闲' || !badge.getClientRects().length) return false;
          }
          return data;
        })()""")

    def check_team_queue_task(label, session_id, receipt, expected, status_label, *, later=()):
        base.require(receipt is not None and all(receipt[k] == v for k, v in expected.items()),
                     label + ': unexpected Team task receipt')
        expected = dict(expected, id=receipt['id'], team_id=receipt['team_id'], revision=receipt['revision'])
        views = [(expected, status_label)] + [(dict(expected, **changes), badge) for changes, badge in later]
        ui.navigate_panel('#settings-team-tasks')
        refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#settings-team-refresh')
        return ui.check(label, """(() => {
          const views=""" + json.dumps(views) + """, [initial]=views[0];
          const session=""" + json.dumps(session_id) + """;
          const showAssignment=""" + json.dumps('team.completion.list' in caps_now) + """;
          const rpc=window.smokeObservations.rpc;
          const reads=rpc.slice(""" + str(refresh_mark) + """).filter(c=>c.method.startsWith('team.'));
          const get=reads.findLast(c=>c.method==='team.get'&&c.result), team=get?.result;
          const task=Array.isArray(team?.tasks) && team.tasks.find(t=>t.id===initial.id);
          const view=task && views.find(([fields])=>Object.entries(fields).every(([k,v])=>Array.isArray(v)
            ? Array.isArray(task[k]) && task[k].length===v.length && v.every((x,i)=>task[k][i]===x)
            : task[k]===v));
          const list=document.querySelector('#settings-team-tasks'), panel=list?.closest('details');
          const row=[...(list?.querySelectorAll(':scope > [data-task-id]')||[])].find(r=>r.dataset.taskId===initial.id);
          const owner=team?.members?.find(m=>m.id===task?.owner_member_id);
          const hint=row?.querySelector(':scope > p.hint'), description=row?.querySelector('.settings-team-task-description');
          return (get?.http===200 && get.params?.session_id===session && team?.session_id===session
            && team.team?.id===initial.team_id && team.team?.root_session_id===session && view
            && panel?.open===true && !panel.hidden && row?.getClientRects().length>0
            && row.querySelector('strong')?.textContent===task.subject
            && description?.getClientRects().length>0 && description.textContent===task.description
            && row.querySelector('.settings-team-task-head > .badge')?.textContent===view[1]
            && (!showAssignment || row.querySelector('.settings-team-task-assignment')?.textContent==='assignment '+task.assignment_mode)
            && hint?.getClientRects().length>0 && (!task.owner_member_id || owner)
            && hint.textContent==='id：'+task.id+' · revision：'+task.revision+' · owner：'+(owner?.name ?? '未指定')
            && !row.querySelector('button,input,select,textarea')
            && !panel.querySelector('#settings-team-task-subject,#settings-team-task-description,#settings-team-task-save,'
                +'#settings-team-task-assignment-mode,#settings-team-claim-member,#settings-team-claim-next')
            && reads.every(c=>c.params?.session_id===session && ['team.get','team.message.list'].includes(c.method))
            && !rpc.some(c=>['team.task.save','team.task.claim_next','team.member.invoke'].includes(c.method))) ? team : false;
        })()""")

    # Harness settings center is only exercised against a real core that advertises
    # all three harness.settings capabilities. Without it this is an explicit skip,
    # not a fake pass. The block reads first, then saves one harmless runtime value
    # in this smoke's temporary data dir and resets to the startup config. It never
    # changes tools, prompts, provider credentials or the live session.
    harness_available = ui.js("return ['harness.settings.get','harness.settings.save','harness.settings.reset'].every(c=>(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes(c))")
    if not harness_available:
        report['checks'].append('harness settings browser check skipped (capabilities not advertised)')
        report['harness_settings'] = 'capabilities not advertised; skipped'
    else:
        ui.open_workspace_settings()
        ui.check('harness settings center exposes capability-gated tabs', """(() => {
          const dialog=document.querySelector('#settings-dialog');
          const nav=dialog?.querySelector('#settings-tabs');
          if(!dialog?.open||!nav||nav.hidden)return false;
          // The default smoke connects directly to Core, not to a Workbench host.
          const caps=new Set(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities);
          const hasAll=(...required)=>required.every(cap=>caps.has(cap));
          const expected=['runtime','prompts','tools','system'];
          if(hasAll('provider.settings.get','provider.settings.save','provider.settings.reset'))expected.push('provider');
          if(caps.has('ingress.settings.get')||caps.has('plugin.status'))expected.push('ingress');
          if(hasAll('workspace.get','workspace.list','workspace.archive','workspace.restore'))expected.push('archive');
          if(hasAll('kb.observe','kb.categories','kb.tags','kb.items','kb.evidence','kb.relations','kb.revisions','kb.search','grant.manage'))expected.push('kb');
          const tabs=[...nav.querySelectorAll('.settings-tab')], visible=tabs.filter(tab=>!tab.hidden);
          const selected=visible.map(tab=>tab.getAttribute('aria-selected'));
          return visible.length===expected.length &&
            expected.every(name=>visible.some(tab=>tab.id==='settings-tab-'+name)) &&
            tabs.every(tab=>tab.disabled===tab.hidden) &&
            selected.every(value=>value==='true'||value==='false') && selected.filter(value=>value==='true').length===1 &&
            !dialog.querySelector('#settings-panel-runtime input[type=password],#settings-panel-approval input[type=password],#settings-panel-prompts input[type=password],#settings-panel-tools input[type=password],#settings-panel-system input[type=password]');
        })()""")
        runtime_locked = (
            "!document.querySelector('#settings-panel-runtime').hidden && "
            "document.querySelector('#settings-runtime-max-steps').readOnly && "
            "document.querySelector('#settings-policy-scenario').disabled && "
            "document.querySelector('#settings-save').disabled && document.querySelector('#settings-reset').disabled"
        )
        ui.js("window.confirm=()=>true;return true;")
        ui.click('#settings-tab-runtime')
        ui.check('harness settings get loads runtime without writes', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.get'&&x.result);
          const writes=window.smokeObservations.rpc.filter(x=>x.method==='harness.settings.save'||x.method==='harness.settings.reset');
          return !!get && get.result.effective && (""" + runtime_locked + """) &&
            document.querySelector('#settings-runtime-max-steps').value.length>0 &&
            writes.length===0 && window.smokeObservations.errors===0 &&
            !window.smokeObservations.rpc.some(x=>x.error||x.transportError);
        })()""")
        ui.check('harness settings exposes the independent L2 toggle', """(() => {
          const toggle=document.querySelector('#settings-compaction-l2-enabled');
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.get'&&x.result);
          const effective=get?.result?.effective?.runtime?.compaction?.l2_enabled;
          const expected=typeof effective==='boolean'?effective:true;
          return !!toggle && toggle.type==='checkbox' && toggle.checked===expected
            && !!document.querySelector('label[for="settings-compaction-l2-enabled"]')
            && document.querySelector('label[for="settings-compaction-l2-enabled"]').textContent.includes('L2');
        })()""")
        runtime_original = ui.js("return document.querySelector('#settings-runtime-max-steps').value;")
        ui.check('failure help threshold follows Core defaults and bounds', """(() => {
          const threshold=document.querySelector('#settings-failure-help-threshold');
          return !document.querySelector('#settings-failure-help').hidden && threshold.value==='5'
            && threshold.min==='1' && threshold.max==='100';
        })()""")
        ui.check('context scenario controls follow defaults and Core bounds', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.get'&&x.result);
          const policy=get?.result?.effective?.runtime?.context_policy;
          const threshold=document.querySelector('#settings-policy-threshold');
          return !document.querySelector('#settings-context-policy').hidden && policy?.scenario==='off'
            && document.querySelector('#settings-policy-scenario').value==='off'
            && document.querySelector('#settings-policy-explain').checked && threshold.value===''
            && threshold.min==='1024' && threshold.max==='16777216';
        })()""")
        ui.check('cumulative budget form follows Core schema and fixture limits', """(() => {
          const section=document.querySelector('#settings-cumulative');
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.get'&&x.result);
          const budget=get?.result?.effective?.runtime?.cumulative;
          return !!section && !section.hidden && budget?.max_requests===1000000 && budget?.max_tokens===null
            && document.querySelector('#settings-cumulative-requests').value==='1000000'
            && document.querySelector('#settings-cumulative-tokens').value===''
            && JSON.parse(document.querySelector('#settings-cumulative-prices').value).length===0;
        })()""")
        ui.snapshot(output, 'desktop-cumulative-budget', 1440, 1000, follow_bottom=False)
        ui.driver.set_window_rect(width=438, height=900)
        base.wait_for('cumulative budget narrow viewport', lambda: ui.js('return window.innerWidth<=500;'))
        ui.js("document.querySelector('#settings-cumulative').scrollIntoView({block:'start'});return true;")
        ui.check('cumulative budget limits are visible and contained at measured narrow viewport', """(() => {
          const section=document.querySelector('#settings-cumulative');
          const area=section.closest('.settings-body').getBoundingClientRect();
          return window.innerWidth<=500 && section.scrollWidth<=section.clientWidth+1
            && document.documentElement.scrollWidth<=window.innerWidth+1
            && ['#settings-cumulative-requests','#settings-cumulative-tokens'].every(s=>{
              const r=document.querySelector(s).getBoundingClientRect();
              return r.width>=160 && r.left>=area.left && r.right<=area.right+1
                && r.top>=area.top && r.bottom<=area.bottom;
            });
        })()""")
        report['cumulative_budget'] = {'narrow_inner_width': ui.js('return window.innerWidth;'),
                                       'real_provider_calls': 0}
        ui.snapshot(output, 'narrow-cumulative-budget', 438, 900, follow_bottom=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        revision_before = ui.js("return document.querySelector('#settings-system-revision').textContent;")
        ui.click('#settings-tab-system')
        ui.check('harness settings system shows revision and read-only facts', """(() => {
          const revision=document.querySelector('#settings-system-revision').textContent;
          const data=document.querySelector('#settings-system-data-dir').textContent;
          const workspace=document.querySelector('#settings-system-workspace-dir').textContent;
          return /^\\d+$/.test(revision) && data!=='不可得' && workspace!=='不可得' &&
            document.querySelector('#settings-system-source').textContent!=='不可得';
        })()""")
        ui.check('harness settings system shows baseline/override semantics', """(() => {
          const panel=document.querySelector('#settings-panel-system');
          const get=window.smokeObservations.rpc.findLast(x=>x.method==='harness.settings.get'&&x.result)?.result;
          if(!panel||panel.hidden||get?.semantics?.save!=='full_replace'||get.semantics.reset!=='restore_startup_baseline'
            ||!Array.isArray(get.overridden))return false;
          const labels={runtime:'运行参数',prompts:'系统提示',tools:'工具'};
          if(!get.overridden.every(section=>Object.hasOwn(labels,section)))return false;
          const overridden=get.overridden.length ? get.overridden.map(section=>labels[section]).join(' · ')
            : '无（当前设置与启动配置一致）';
          return panel.querySelector('#settings-system-overridden')?.textContent.trim()==='相对启动基线已覆盖：'+overridden
            && panel.querySelector('#settings-system-semantics')?.textContent.trim()===
              '保存会完整替换运行参数、系统提示和工具设置；恢复会重新使用启动时的 TOML 和环境变量配置。';
        })()""")
        ui.click('#settings-tab-tools')
        ui.check('executor cards default collapsed and fold independently', """(() => {
          const card=document.querySelector('#settings-tools-executors .settings-executor');
          if(!card)return false;
          const pick=()=>({toggle:document.querySelector('#settings-tools-executors .settings-executor-toggle'),
            body:document.querySelector('#settings-tools-executors .settings-executor-body')});
          let item=pick();
          const initial=item.body.hidden===true&&item.toggle.getAttribute('aria-expanded')==='false';
          item.toggle.click();
          item=pick();
          const expanded=item.body.hidden===false&&item.toggle.getAttribute('aria-expanded')==='true';
          item.toggle.click();
          item=pick();
          return initial&&expanded&&item.body.hidden===true;
        })()""")
        if 'tool.executors.discover' in caps_now:
            base.wait_for('detected executors listed', lambda: ui.js(
                "return document.querySelectorAll('#settings-detected-executors-list .settings-detected-item').length>0;"))
            ui.check('tools page shows read-only detected executors without overwriting explicit settings', """(() => {
              const section=document.querySelector('#settings-detected-executors');
              const items=[...section.querySelectorAll('.settings-detected-item')];
              return !section.hidden && items.length>0
                && items.every(item=>!!item.querySelector('strong')?.textContent
                  && !!item.querySelector('.settings-detected-program')?.textContent
                  && /运行时检测|显式配置/.test(item.textContent))
                && section.querySelectorAll('input,textarea,select').length===0;
            })()""")
            report['detected_executors'] = {'rows': ui.js("return document.querySelectorAll('#settings-detected-executors-list .settings-detected-item').length;"), 'write': 'none'}
        else:
            report['checks'].append('detected executors skipped (tool.executors.discover not advertised)')
        if 'tool.executors.discover' in caps_now:
            ui.click('#settings-add-executor')
            base.wait_for('new executor form rendered', lambda: ui.js(
                "return document.querySelectorAll('#settings-tools-executors .settings-executor').length>0;"))
            ui.check('new executor comes from discovery (python3 preferred), not hardcoded PATH', """(() => {
              const discover=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='tool.executors.discover'&&x.result);
              const items=discover?.result?.executors||[];
              const preferred=items.find(x=>x.name==='python3')||items[0]||{};
              const cards=[...document.querySelectorAll('#settings-tools-executors .settings-executor')];
              const card=cards.at(-1);
              const name=card?.querySelector('input[id$="-name"]');
              const program=card?.querySelector('input[id$="-program"]');
              const env=card?.querySelector('textarea[id$="-env"]');
              return !!card && name?.value===(preferred.name??'')
                && program?.value===(preferred.program??'')
                && env?.value==='';
            })()""")
            ui.js("const cards=[...document.querySelectorAll('#settings-tools-executors .settings-executor')];cards.at(-1).querySelector('.settings-delete').click();return true;")
        ui.click('#settings-collapse-all')
        ui.check('settings collapse-all also closes executor bodies', """(() => {
          const cards=[...document.querySelectorAll('#settings-tools-executors .settings-executor')];
          return cards.every(card=>card.querySelector('.settings-executor-body').hidden===true)
            && [...document.querySelectorAll('#settings-dialog details:not([data-tab-panel])')].every(d=>d.open===false);
        })()""")
        ui.click('#settings-tab-runtime')
        ui.check('server schema drives numeric input bounds', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.get'&&x.result);
          const fields=get?.result?.schema?.fields||{};
          const maxSteps=document.querySelector('#settings-runtime-max-steps');
          const timeout=document.querySelector('#settings-tools-timeout-ms');
          return !!fields['runtime.max_steps'] && !!fields['tools.timeout_ms']
            && maxSteps.min===String(fields['runtime.max_steps'].min)
            && maxSteps.max===String(fields['runtime.max_steps'].max)
            && timeout.max===String(fields['tools.timeout_ms'].max)
            && maxSteps.title.length>0;
        })()""")
        ui.check('runtime is locked before Harness save', runtime_locked)
        ui.click('#settings-runtime-edit-toggle')
        ui.check('explicit unlock enables runtime editing',
                 "!document.querySelector('#settings-runtime-max-steps').readOnly && "
                 "!document.querySelector('#settings-runtime-max-steps').disabled && "
                 "!document.querySelector('#settings-policy-scenario').disabled")
        ui.js("const e=document.querySelector('#settings-runtime-max-steps');e.value='34';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
        ui.select('#settings-policy-scenario', 'document')
        ui.js("const e=document.querySelector('#settings-failure-help-threshold');e.value='2';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")
        ui.js("const e=document.querySelector('#settings-policy-threshold');e.value='8192';e.dispatchEvent(new Event('input',{bubbles:true}));const c=document.querySelector('#settings-policy-explain');c.checked=false;c.dispatchEvent(new Event('change',{bubbles:true}));return true;")
        ui.js("for (const [id,value] of [['settings-cumulative-requests','100000'],['settings-cumulative-tokens','1000000000']]) { const e=document.getElementById(id); e.value=value; e.dispatchEvent(new Event('input',{bubbles:true})); } return true;")
        ui.click('#settings-save')
        ui.check('harness settings save sends expected_revision without secrets', """(() => {
          const save=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.save'&&x.result);
          const s=save?.params?.settings;
          return !!save && Number.isSafeInteger(save.params.expected_revision) && save.params.expected_revision>=0 &&
            !!s && Object.keys(s).sort().join(',')==='prompts,runtime,tools' &&
            s.runtime?.max_steps===34 && s.runtime?.cumulative?.max_requests===100000 && s.runtime?.cumulative?.max_tokens===1000000000 && Array.isArray(s.tools?.executors)===false &&
            !JSON.stringify(s).match(/api_key|secret|password/i) &&
            document.querySelector('#settings-status').classList.contains('is-ok') &&
            document.querySelector('#settings-status').textContent.includes('已保存');
        })()""")
        ui.check('scenario settings save preserves typed values and reloaded form', """(() => {
          const save=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.save'&&x.result);
          const p=save?.params?.settings?.runtime?.context_policy;
          return p?.scenario==='document' && p.explain_read_scope===false && p.inspection_reasoning_bytes===8192
            && document.querySelector('#settings-policy-scenario').value==='document'
            && document.querySelector('#settings-policy-threshold').value==='8192';
        })()""")
        ui.check('failure help threshold saves an integer and reloads', """(() => {
          const save=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.save'&&x.result);
          return save?.params?.settings?.runtime?.tool_failure_help_threshold===2
            && document.querySelector('#settings-failure-help-threshold').value==='2';
        })()""")
        ui.js("document.querySelector('#settings-context-policy').scrollIntoView({block:'start'});return true;")
        ui.snapshot(output, 'desktop-context-policy', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        base.wait_for('context policy narrow viewport', lambda: ui.js('return window.innerWidth<=500;'))
        ui.js("document.querySelector('#settings-context-policy').scrollIntoView({block:'start'});return true;")
        ui.check('scenario controls fit narrow settings panel', """(() => {
          const area=document.querySelector('#settings-context-policy').closest('.settings-body').getBoundingClientRect();
          return ['settings-policy-scenario','settings-policy-threshold'].every(id=>{
            const r=document.getElementById(id).getBoundingClientRect();return r.width>0&&r.left>=area.left&&r.right<=area.right;
          });
        })()""")
        ui.snapshot(output, 'narrow-context-policy', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.click('#settings-tab-prompts')
        ui.navigate_panel('#settings-builtin-prompt')
        ui.check('prompt tab shows Core builtin prompt and injection facts', r"""(() => {
          const response=window.smokeObservations.rpc.findLast(call=>call.result &&
            ['harness.settings.get','harness.settings.save','harness.settings.reset'].includes(call.method))?.result;
          const panel=document.querySelector('#settings-panel-prompts');
          const details=panel?.querySelector('#settings-builtin-prompt-details');
          const pre=details?.querySelector('#settings-builtin-prompt');
          const facts=details?.querySelector('#settings-builtin-prompt-capabilities');
          const note=facts?.textContent||'';
          const caps=response?.prompt_capabilities, shownCaps=note.split(/[^a-z0-9_]+/i);
          return panel?.hidden===false && details?.open===true
            && pre?.getClientRects().length>0 && facts?.getClientRects().length>0
            && typeof response?.builtin_prompt==='string' && response.builtin_prompt.trim().length>0
            && pre.textContent===response.builtin_prompt
            && Array.isArray(caps) && ['tool_schemas','system_context_v1'].every(cap=>caps.includes(cap)&&shownCaps.includes(cap))
            && /工具定义\s*与当前上下文由 Core 在每次请求中注入/.test(note)
            && note.includes('本页不编辑、重建或授权工具')
            && !!panel.querySelector('#settings-prompt-global-builtin')
            && !!panel.querySelector('#settings-prompt-workspace-builtin');
        })()""")
        ui.check('settings does not expose or call a legacy workspace selector', """(() => {
          const retired=['#workspace-entry','#settings-workspace-dir','#settings-workspace-save'];
          return retired.every(selector=>!document.querySelector(selector)) &&
            !window.smokeObservations.rpc.some(x=>x.method?.startsWith('workspace.settings.'));
        })()""")
        ui.check('settings contains no team tab or team panel',
                 "!document.querySelector('#settings-tab-team,#settings-panel-team,#settings-dialog #session-team-panel') && !document.querySelector('#settings-team-tabs')")
        ui.click('#settings-close')
        ui.panel('#session-team-panel')
        base.wait_for('team panel loaded', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result);"))
        team_help = '#session-team-panel > details.settings-help'
        if ui.js('return document.querySelector(arguments[0])?.open===false;', team_help):
            ui.click(team_help + ' > summary')
        team_tools_capability = 'team.member.tools' in caps_now
        ui.check('team panel exposes explicit capabilities and queue semantics', """(() => {
          const get=window.smokeObservations.rpc.findLast(x=>x.method==='team.get'&&x.result);
          const caps=get?.result?.capabilities||{};
          const completionAdvertised=""" + json.dumps('team.completion.wake' in caps_now) + """;
          const panel=document.querySelector('#session-team-panel');
          const note=panel?.querySelector('#settings-team-capabilities');
          const facts=(note?.textContent||'').split(' · ');
          const completion=facts.find(fact=>fact.startsWith('完成通知唤醒 '))||'';
          return !!get && panel?.open===true && !panel.hidden
            && note?.closest('details')?.open===true && note.getClientRects().length>0
            && caps.single_turn===true && caps.tools===""" + json.dumps(team_tools_capability) + """
            && caps.auto_dispatch===""" + json.dumps('team.completion.list' in caps_now) + """ && caps.queue_stealing===true
            && caps.await===false && caps.auto_wake===false
            && caps.completion_wake===completionAdvertised
            && caps.task_invoke===""" + json.dumps('team.member.task_invoke' in caps_now) + """
            && facts.includes('await 否') && facts.some(fact=>fact.startsWith('自动唤醒 否（通用 auto_wake'))
            && (completionAdvertised
              ? completion.startsWith('完成通知唤醒 是（')
                && completion.includes('仅自动派发的 completed/failed 终态通知')
                && completion.includes('不保证 runtime 激活或立即执行') && completion.includes('不保证 Provider 执行')
                && completion.includes('与通用 auto_wake 独立')
              : completion.startsWith('完成通知唤醒 否（') && completion.includes('不声称完成通知唤醒'))
            && !panel.querySelector('#task-plan-items,#task-plan-bar') && !!document.querySelector('#task-panel')
            && !!panel.querySelector('#settings-team-tasks-details #settings-team-tasks')
            && !!panel.querySelector('#settings-team-board-details #settings-team-board')
            && !panel.querySelector('#settings-team-task-save,#settings-team-claim-next');
        })()""")
        if 'team.completion.list' in caps_now:
            ui.navigate_panel('#settings-team-activity-note')
            ui.check('v10 activity and assignment labels are read-only', """(() => {
              const rpc=window.smokeObservations.rpc;
              const snapshot=rpc.findLast(c=>c.method==='team.get'&&c.result)?.result;
              const details=document.querySelector('#settings-team-activity-details');
              const note=details?.querySelector('#settings-team-activity-note');
              const read=details?.querySelector('#settings-team-completion-refresh');
              const list=document.querySelector('#settings-team-tasks');
              const tasks=snapshot?.tasks;
              if (!details?.open || details.hidden || !note?.getClientRects().length
                  || !read?.getClientRects().length || read.hidden || read.disabled
                  || !list || !Array.isArray(tasks)) return false;
              const rows=[...list.querySelectorAll(':scope > [data-task-id]')];
              const assignmentsMatch=rows.length===tasks.length && tasks.every(task=>{
                const row=rows.find(r=>r.dataset.taskId===task.id);
                if (!row) return false;
                const badge=row.querySelector('.settings-team-task-assignment');
                if (!Object.hasOwn(task,'assignment_mode')) return !badge;
                return ['manual','auto'].includes(task.assignment_mode)
                  ? badge?.textContent==='assignment '+task.assignment_mode
                  : badge?.textContent==='assignment_mode 不可识别';
              });
              const auto=snapshot.capabilities?.auto_dispatch===true;
              return assignmentsMatch
                && (tasks.length>0 || (!!list.querySelector(':scope > .empty') && !list.querySelector('.settings-team-task-assignment')))
                && !document.querySelector('#settings-team-task-assignment-field,#settings-team-task-assignment-mode')
                && ['只读','team.get.activity','team.completion.list','auto_dispatch='+auto+'；',
                    auto?'由 Core coordinator 决定':'不会立即自动执行'].every(fact=>note.textContent.includes(fact))
                && !rpc.some(c=>c.method==='team.completion.list');
            })()""")
        # Create only fixture data; the Team member list has no creation form.
        report['stage'] = 'seed Team member in the isolated Core fixture'
        member_spec = {'name': 'Smoke member', 'context': 'Smoke single-turn member; no automatic dispatch.'}
        member_id = api.rpc('team.member.create', {**scope, **member_spec})['id']
        read_fixture_team_member('fixture member is read back in the read-only Team panel',
                                 scope['session_id'], member_id, member_spec)
        if 'team.completion.list' in caps_now:
            ui.click('#settings-team-completion-refresh')
            base.wait_for('v10 completion list empty state', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='team.completion.list'&&x.result);"))
            ui.check('v10 completion list is exact read-only and starts with an honest empty state', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result);
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result);
              return !!call && Object.keys(call.params).sort().join(',')==='limit,session_id'
                && call.params.session_id===get.result.session_id && call.params.limit===50
                && Array.isArray(call.result) && call.result.length===0
                && document.querySelector('#settings-team-completion-status').textContent.includes('已读取 0 条')
                && document.querySelector('#settings-team-completion-list').textContent.includes('当前没有持久 completion')
                && !window.smokeObservations.rpc.some(x=>['team.member.invoke','team.task.claim_next','team.task.save','team.member.stop'].includes(x.method));
            })()""")
        # Sending into this live fixture could wake a member; only read here.
        message_reads_before = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='team.message.list').length;")
        ui.navigate_panel('#settings-team-messages')
        ui.click('#settings-team-refresh')
        ui.check('Team messages reload from a scoped read-only array', """(() => {
          const rpc=window.smokeObservations.rpc;
          const reads=rpc.filter(c=>c.method==='team.message.list');
          const last=reads.at(-1), rows=last?.result;
          const list=document.querySelector('#settings-team-messages');
          const panel=list?.closest('details');
          if (reads.length<=""" + str(message_reads_before) + """ || !Array.isArray(rows)
              || last.params?.session_id!==""" + json.dumps(scope['session_id']) + """ || last.params.limit!==100
              || !panel?.open || panel.hidden || !list.getClientRects().length) return false;
          const cards=[...list.querySelectorAll(':scope > .settings-team-message')];
          return cards.length===rows.length
            && (rows.length===0 ? list.querySelector(':scope > .empty')?.textContent==='暂无团队消息。'
              : cards.every((card,i)=>card.querySelector(':scope > p:not(.hint)')?.textContent===rows.at(-1-i).content))
            && !panel.querySelector('#settings-team-message-sender,#settings-team-message-content,#settings-team-message-send')
            && !rpc.some(c=>['team.message.send','team.member.invoke'].includes(c.method));
        })()""")
        # Omit dispatch/owner fields so the real Core applies its manual queue defaults.
        report['stage'] = 'seed a basic Team queue task in the isolated Core fixture'
        queue_task_spec = {'subject': 'Smoke team task', 'description': 'Smoke durable queue task; no automatic claim.'}
        queued_task = api.rpc('team.task.save', {**scope, 'task': queue_task_spec})
        expected_queue_task = dict(queue_task_spec, status='pending', assignment_mode='manual', priority=0, owner_member_id=None)
        check_team_queue_task('fixture task stays pending and manual in the read-only Team queue',
                              scope['session_id'], queued_task, expected_queue_task, '待处理')
        base.require(fixture.count == expected_requests, 'basic Team queue task unexpectedly called the model provider')

        def check_idle_team_queue_task(label, receipt, expected, status_label):
            snapshot = check_team_queue_task(label, scope['session_id'], receipt, expected, status_label)
            if 'team.completion.list' in caps_now:
                base.require(snapshot['capabilities']['auto_dispatch'] is True, label + ': auto dispatch is unavailable')
            base.require(all(snapshot['activity'][key] == []
                             for key in ('active_dispatches', 'active_runs', 'recent_completions')),
                         label + ': unexpectedly started Team activity')
            with fixture.lock:
                base.require(fixture.count == fixture.attempts == expected_requests,
                             label + ': unexpectedly called the model provider')
            return snapshot

        if 'team.completion.list' in caps_now:
            team_model_before = fixture.count
            report['stage'] = 'seed an already blocked auto Team task in the isolated Core fixture'
            blocked_task_spec = {
                'subject': 'Smoke auto blocked task',
                'description': 'Explicit auto eligibility only; blocked prevents admission and real provider use.',
                'status': 'blocked', 'assignment_mode': 'auto',
            }
            blocked_task = api.rpc('team.task.save', {**scope, 'task': blocked_task_spec})
            expected_blocked_task = dict(blocked_task_spec, owner_member_id=None)
            check_idle_team_queue_task('explicit auto eligibility stays blocked in the read-only Team queue',
                                       blocked_task, expected_blocked_task, '阻塞')

            # Update the same task without replaying its stored assignment_mode.
            report['stage'] = 'edit the blocked Team task without an assignment field'
            edited_task = api.rpc('team.task.save', {
                **scope, 'expected_revision': blocked_task['revision'],
                'task': {'id': blocked_task['id'], 'subject': blocked_task_spec['subject'],
                         'description': blocked_task_spec['description'], 'status': 'blocked'},
            })
            expected_edited_task = dict(expected_blocked_task, id=blocked_task['id'], team_id=blocked_task['team_id'],
                                       revision=blocked_task['revision'] + 1)
            check_idle_team_queue_task('auto edit omits assignment and preserves blocked eligibility',
                                       edited_task, expected_edited_task, '阻塞')
        if 'team.task.claim_next' in caps_now:
            report['stage'] = 'claim the manual Team queue task once in the isolated Core fixture'
            claim_params = {**scope, 'member_id': member_id}
            claimed_task = api.rpc('team.task.claim_next', claim_params)
            expected_claim = dict(expected_queue_task, id=queued_task['id'], team_id=queued_task['team_id'],
                                  revision=queued_task['revision'] + 1, status='in_progress', owner_member_id=member_id)
            claim_snapshot = check_idle_team_queue_task('queue claim is explicit and never starts a member or tool loop',
                                                        claimed_task, expected_claim, '进行中')
            if 'team.completion.list' in caps_now:
                base.require(edited_task in claim_snapshot['tasks'], 'manual queue claim changed the blocked auto task')
            report['stage'] = 'reject a second Team queue claim for the same member'
            busy_id = uuid4().hex
            busy_http, busy_reply = api.post('/rpc', {
                'jsonrpc': '2.0', 'id': busy_id, 'method': 'team.task.claim_next', 'params': claim_params,
            })
            busy_error = busy_reply.get('error') if isinstance(busy_reply, dict) else None
            # Wire CONFLICT (-32020) also covers other refusals; require the in-progress-task reason.
            base.require(busy_http == 200 and isinstance(busy_error, dict)
                         and busy_reply.get('jsonrpc') == '2.0' and busy_reply.get('id') == busy_id
                         and 'result' not in busy_reply and busy_error.get('code') == -32020
                         and busy_error.get('message') == 'team member already has an in-progress task',
                         'second Team queue claim did not return the in-progress-task conflict')
            busy_snapshot = check_idle_team_queue_task('second queue claim is rejected and the read-only queue stays unchanged',
                                                       claimed_task, expected_claim, '进行中')
            base.require(busy_snapshot['tasks'] == claim_snapshot['tasks'], 'rejected Team queue claim changed tasks')
        # M5 redispatch is a capability for team.task.save, not a separate RPC.
        redispatch_capable = 'team.task.redispatch' in caps_now

        def create_smoke_redispatch_task(subject, status):
            ui.type('#settings-team-task-subject', subject)
            if status:
                ui.js("const s=document.querySelector('#settings-team-task-status');s.value=" + json.dumps(status) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
            ui.click('#settings-team-task-save')
            base.wait_for('redispatch task listed: ' + subject, lambda: ui.js(
                "return document.querySelector('#settings-team-tasks').textContent.includes(" + json.dumps(subject) + ");"))

        def open_smoke_redispatch_task(subject):
            ui.js("const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')].find(x=>x.textContent.includes(" + json.dumps(subject) + "));const b=card?.querySelector('button');b?.click();return !!b;")

        if redispatch_capable:
            report['stage'] = 'seed a fresh blocked manual Team task for admission'
            redispatch_task_spec = {
                'subject': 'Smoke redispatch blocked',
                'description': 'Manual queue admission without execution history.',
                'status': 'blocked',
            }
            redispatch_task = api.rpc('team.task.save', {**scope, 'task': redispatch_task_spec})
            expected_redispatch = dict(redispatch_task_spec, assignment_mode='manual', owner_member_id=None)
            check_idle_team_queue_task('fresh manual redispatch task starts blocked and unowned',
                                       redispatch_task, expected_redispatch, '阻塞')

            # Request admission, not execution; there is no confirm proof or force field.
            report['stage'] = 'admit the same blocked manual Team task back to pending'
            pending_task = api.rpc('team.task.save', {
                **scope, 'expected_revision': redispatch_task['revision'],
                'task': {'id': redispatch_task['id'], 'subject': redispatch_task_spec['subject'], 'status': 'pending'},
            })
            expected_pending = dict(expected_redispatch, id=redispatch_task['id'], team_id=redispatch_task['team_id'],
                                    revision=redispatch_task['revision'] + 1, status='pending')
            check_idle_team_queue_task('blocked manual task returns to pending without starting execution',
                                       pending_task, expected_pending, '待处理')
            report['task_redispatch'] = 'blocked→pending via revision-checked team.task.save; read-only refresh without execution'
        else:
            create_smoke_redispatch_task('Smoke redispatch old core', 'blocked')
            open_smoke_redispatch_task('Smoke redispatch old core')
            ui.js("const s=document.querySelector('#settings-team-task-status');s.value='pending';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
            old_core_saves = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='team.task.save').length;")
            ui.click('#settings-team-task-save')
            base.wait_for('old Core local redispatch block copy', lambda: ui.js(
                "return document.querySelector('#settings-team-status').textContent.includes('升级 Core');"))
            ui.check('old Core blocks blocked to pending locally and asks for an upgrade', """(() => {
              const pending=document.querySelector('#settings-team-task-status-pending');
              return pending.disabled
                && document.querySelector('#settings-team-task-redispatch-note').textContent.includes('未声明 team.task.redispatch')
                && document.querySelector('#settings-team-status').textContent.includes('升级 Core')
                && window.smokeObservations.rpc.filter(x=>x.method==='team.task.save').length===""" + str(old_core_saves) + """;
            })()""")
            ui.click('#settings-team-task-cancel')
            report['task_redispatch'] = 'old Core blocked locally; no team.task.save and no provider call'

        for forbidden_status, status_label in (('completed', '已完成'), ('cancelled', '取消'), ('in_progress', '进行中')):
            report['stage'] = f'prepare isolated {forbidden_status} Team task'
            if forbidden_status == 'in_progress' and 'team.task.claim_next' in caps_now:
                # Reuse the owned claim: a member cannot hold two in-progress tasks.
                source_task, expected_source = claimed_task, expected_claim
            else:
                source_spec = {
                    'subject': 'Smoke forbidden ' + forbidden_status,
                    'description': 'Manual queue fixture for the status transition guard.',
                    'status': forbidden_status,
                    'owner_member_id': member_id if forbidden_status == 'in_progress' else None,
                }
                source_task = api.rpc('team.task.save', {**scope, 'task': source_spec})
                expected_source = dict(source_spec, assignment_mode='manual')
            before_forbidden = api.rpc('team.task.list', scope)
            for forbidden_target in ('pending', 'blocked'):
                transition = f'{forbidden_status} to {forbidden_target}'
                report['stage'] = f'reject Team task transition {transition}'
                request_id = uuid4().hex
                http, reply = api.post('/rpc', {
                    'jsonrpc': '2.0', 'id': request_id, 'method': 'team.task.save',
                    'params': {**scope, 'expected_revision': source_task['revision'],
                               'task': {'id': source_task['id'], 'subject': source_task['subject'],
                                        'status': forbidden_target}},
                })
                error = reply.get('error') if isinstance(reply, dict) else None
                data = error.get('data') if isinstance(error, dict) else None
                base.require(http == 200 and isinstance(data, dict)
                             and reply.get('jsonrpc') == '2.0' and reply.get('id') == request_id and 'result' not in reply
                             and error.get('code') == -32020 and data.get('code') == 'team_task_redispatch_denied'
                             and data.get('reasons') == ['status_not_blocked'],
                             f'{transition} did not return the Team task status conflict')
            snapshot = check_idle_team_queue_task(f'{forbidden_status} stays unchanged after both forbidden transitions',
                                                  source_task, expected_source, status_label)
            base.require(snapshot['tasks'] == before_forbidden, f'rejected {forbidden_status} transitions changed the queue')
        report['task_redispatch_forbidden'] = 'six Core status_not_blocked refusals; read-only queue unchanged'

        def set_narrow_team_viewport():
            ui.driver.set_window_rect(width=438, height=900)
            # Headless Firefox may clamp the window; exercise the actual CSS viewport.
            zoomed = ui.js('return window.innerWidth;') != 438
            if zoomed:
                # Gecko quantizes zoom; 584px at 4/3 yields an exact 438 CSS px.
                ui.driver.set_window_rect(width=584, height=900)
                ui.set_page_zoom(4 / 3)
            return zoomed

        # Render an existing blocked row, not the retired task editor.
        report['stage'] = 'read the existing Team queue for the 438px view'
        before_narrow = api.rpc('team.task.list', scope)
        narrow_task = next((task for task in before_narrow if task['status'] == 'blocked'), None)
        base.require(narrow_task is not None, 'no existing blocked Team task for the narrow view')
        zoomed = set_narrow_team_viewport()
        after_narrow = check_idle_team_queue_task('narrow blocked Team task is read back without writing',
                                                  narrow_task, {'status': 'blocked'}, '阻塞')
        base.require(after_narrow['tasks'] == before_narrow, 'narrow Team refresh changed the queue')
        row_selector = '#settings-team-tasks > [data-task-id=' + json.dumps(narrow_task['id']) + ']'
        ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'center',inline:'nearest'});", row_selector)
        identity = f'id：{narrow_task["id"]} · revision：{narrow_task["revision"]} · owner：'
        ui.check('438px read-only Team card fits without horizontal overflow', """(() => {
          const row=document.querySelector(""" + json.dumps(row_selector) + """);
          const drawer=row?.closest('#inspector'), bounds=drawer?.getBoundingClientRect();
          const rect=row?.getBoundingClientRect(), page=document.documentElement;
          const hint=row?.querySelector(':scope > .hint');
          return innerWidth===438 && bounds && rect?.width>0 && rect.height>0
            && rect.left>=bounds.left-1 && rect.right<=Math.min(bounds.right,page.clientWidth)+1
            && rect.top>=Math.max(0,bounds.top)-1 && rect.bottom<=Math.min(innerHeight,bounds.bottom)+1
            && row.scrollWidth<=row.clientWidth+1 && drawer.scrollWidth<=drawer.clientWidth+1
            && page.scrollWidth<=page.clientWidth+1
            && hint?.getClientRects().length>0 && getComputedStyle(hint).visibility==='visible'
            && hint.textContent.startsWith(""" + json.dumps(identity) + """)
            && !row.querySelector('button,input,select,textarea');
        })()""")
        ui.snapshot(output, 'narrow-dialog-team-redispatch', 438, 900, preserve_scroll=True)
        if zoomed:
            ui.set_page_zoom(1)
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.panel('#task-panel')
        ui.check('the personal plan is separate, read-only and does not write reminder settings', """(() => {
          const panel=document.querySelector('#task-panel'),team=document.querySelector('#session-team-panel');
          return panel.open && !team.contains(panel) && panel.textContent.includes('主模型维护')
            && !panel.querySelector('input,button,textarea,select')
            && !window.smokeObservations.rpc.some(x=>['session.plan.set','tasknode.set','task.plan.set','tasknode.reminder.configure'].includes(x.method));
        })()""")
        if 'session.plan.get' in caps_now:
            ui.check('task page and bar reflect the same scoped durable snapshot', """(() => {
              const session=document.querySelector('#session-list .is-selected')?.dataset.sessionId;
              const get=window.smokeObservations.rpc.findLast(x=>x.method==='session.plan.get'&&x.params.session_id===session&&x.result);
              const plan=get?.result,items=document.querySelector('#task-plan-items'),bar=document.querySelector('#task-plan-bar');
              return plan?.session_id===session && Array.isArray(plan.items) && items.children.length===plan.items.length
                && document.querySelector('#task-plan-rows').children.length===plan.items.length && bar.hidden===(plan.items.length===0)
                && !document.querySelector('#task-plan-metadata').hidden;
            })()""")
            ui.click('#task-plan-metadata > summary')
            ui.check('reminder metadata is read-only', "document.querySelector('#task-plan-metadata').open&&document.querySelector('#task-plan-interval').textContent.includes('提醒周期：')")
        else:
            ui.check('old Core does not request the unavailable personal plan', "document.querySelector('#task-plan-bar').hidden&&document.querySelector('#task-plan-status').textContent.includes('未提供')&&!window.smokeObservations.rpc.some(x=>x.method==='session.plan.get')")
        ui.snapshot(output, 'desktop-session-personal-plan', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.check('narrow personal task page has no horizontal overflow', """(() => {
          const panel=document.querySelector('#task-panel'),inspector=document.querySelector('#inspector');
          return innerWidth<=500 && panel.getClientRects().length && panel.scrollWidth<=panel.clientWidth+1
            && inspector.scrollWidth<=inspector.clientWidth+1 && document.documentElement.scrollWidth<=innerWidth+1;
        })()""")
        ui.snapshot(output, 'narrow-session-personal-plan', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        # Only the isolated client writes the fixture; the browser reads a live lease.
        report['stage'] = 'seed the isolated Team blackboard fixture'
        board_scope = {**scope, 'key': 'smoke-board'}
        board_link = 'smoke-board-reference.txt'
        board_lock = api.rpc('team.board.acquire', board_scope)
        board_write = {**board_scope, 'lock_token': board_lock['lock_token']}
        first = api.rpc('team.board.put', {**board_write, 'expected_revision': 0, 'text': 'Smoke board text'})
        entry = api.rpc('team.board.put', {**board_write, 'expected_revision': first['revision'], 'relative_link': board_link})
        before_board = api.rpc('team.get', scope)
        # The durable entry keeps its original creation timestamp on update.
        stored_entry = {**entry, 'created_at': first['created_at']}
        base.require(first['id'] == entry['id'] and (first['revision'], entry['revision']) == (1, 2)
                     and entry['text'] is None and entry['relative_link'] == board_link
                     and stored_entry in before_board['board']['entries'] and board_lock in before_board['board']['locks'],
                     'blackboard fixture did not preserve its entry and live lease')
        history_supported = 'team.board.history' in caps_now
        before_history = api.rpc('team.board.history', board_scope) if history_supported else None
        if history_supported:
            base.require([(h['revision'], h['operation'], h['text'], h['relative_link']) for h in before_history]
                         == [(1, 'created', 'Smoke board text', None), (2, 'updated', None, board_link)],
                         'blackboard fixture did not retain both historical readings')
        # Reset test telemetry, not the page state, so resource timing covers this interaction.
        board_mark = ui.js('performance.clearResourceTimings();return window.smokeObservations.rpc.length;')
        ui.navigate_panel('#settings-team-board')
        ui.click('#settings-team-refresh')
        displayed_board = ui.check('Team blackboard displays the scoped entry and lock without write controls', """(() => {
          const expected=""" + json.dumps(board_scope) + """;
          const reads=window.smokeObservations.rpc.slice(""" + str(board_mark) + """);
          const get=reads.findLast(c=>c.method==='team.get'&&c.result), data=get?.result;
          const board=data?.board, entry=board?.entries?.find(e=>e.key===expected.key);
          const list=document.querySelector('#settings-team-board'), details=list.closest('details');
          const row=[...list.querySelectorAll('.settings-team-board-entry')]
            .find(e=>e.querySelector('strong')?.textContent===expected.key);
          const lock=[...list.querySelectorAll('.settings-team-board-lock > strong')]
            .find(e=>e.textContent==='锁：'+expected.key);
          const link=[...(row?.querySelectorAll('p.hint')||[])]
            .find(e=>e.textContent==='link：'+entry?.relative_link);
          const controls=[...details.querySelectorAll('button,input,textarea,select,a[href]')].map(e=>e.id).sort();
          return (get?.http===200 && get.params.session_id===expected.session_id && data?.session_id===expected.session_id
            && details.open && row?.getClientRects().length>0 && lock?.getClientRects().length>0 && entry
            && row.querySelector('p.hint')?.textContent.startsWith('revision '+entry.revision+' · ')
            && (row.querySelector('p:not(.hint)')?.textContent??null)===entry.text && link?.getClientRects().length>0
            && controls.join(',')==='settings-team-board-history,settings-team-board-key') ? board : false;
        })()""")
        base.require(displayed_board == before_board['board'], 'browser read a different blackboard snapshot')
        if history_supported:
            ui.type('#settings-team-board-key', board_scope['key'])
            ui.click('#settings-team-board-history')
            displayed_history = ui.check('Team blackboard history renders the exact scoped read', """(() => {
              const expected=""" + json.dumps(board_scope) + """;
              const calls=window.smokeObservations.rpc.slice(""" + str(board_mark) + """).filter(c=>c.method==='team.board.history');
              const call=calls[0], out=document.querySelector('#settings-team-board-history-result');
              return (calls.length===1 && call.http===200 && Object.keys(call.params).sort().join(',')==='key,session_id'
                && call.params.session_id===expected.session_id && call.params.key===expected.key
                && Array.isArray(call.result) && !out.hidden && out.getClientRects().length>0
                && out.textContent===JSON.stringify(call.result,null,2)
                && document.querySelector('#settings-team-status').classList.contains('is-ok')) ? call.result : false;
            })()""")
            base.require(displayed_history == before_history == api.rpc('team.board.history', board_scope),
                         'blackboard history changed or did not match the independent read')
        else:
            ui.check('Team blackboard history is disabled when not advertised',
                     "document.querySelector('#settings-team-board-history').disabled&&document.querySelector('#settings-team-board-history-result').hidden")
        allowed_reads = ['team.get', 'team.message.list'] + (['team.board.history'] if history_supported else [])
        ui.check('Team blackboard only reads and never loads the relative link', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(board_mark) + """);
          const resources=performance.getEntriesByType('resource');
          return calls.every(c=>""" + json.dumps(allowed_reads) + """.includes(c.method))
            && resources.some(e=>new URL(e.name).pathname==='/rpc')
            && !resources.some(e=>e.name.includes(""" + json.dumps(board_link) + """));
        })()""")
        after_board = api.rpc('team.get', scope)
        base.require(all(after_board.get(k) == before_board.get(k) for k in ('board', 'tasks', 'activity')),
                     'blackboard queries changed the board, Team queue or activity')
        with fixture.lock:
            base.require(fixture.count == fixture.attempts == expected_requests, 'blackboard queries called the model provider')
        api.rpc('team.board.release', {**board_scope, 'lock_token': board_lock['lock_token']})
        if 'team.completion.list' in caps_now:
            base.require({'team.task.claim_next', 'team.member.stop'} <= set(caps_now),
                         'the idle-stop fixture requires manual claim and member stop')
            ui.navigate_panel('#settings-team-completion-refresh')
            base.require(ui.js('return window.smokeObservations.teamActivityHook===true'),
                         'team.activity JSON observer is unavailable')
            report['stage'] = 'check the idle member and its claim before stopping'
            stop_scope = {**scope, 'member_id': member_id}
            completion_scope = {**scope, 'limit': 50}
            before_stop = api.rpc('team.get', scope)
            before_member = next(m for m in before_stop['members'] if m['id'] == member_id)
            activity_keys = ('active_dispatches', 'active_runs', 'recent_completions')
            base.require(before_member['status'] == 'active'
                         and any(m['member_id'] == member_id and m['state'] == 'idle' for m in before_stop['activity']['members'])
                         and all(before_stop['activity'][k] == [] for k in activity_keys)
                         and claimed_task in before_stop['tasks'] and edited_task in before_stop['tasks']
                         and api.rpc('team.completion.list', completion_scope) == [],
                         'the fixture member must have only a manual claim and no run or completion')
            rpc_mark, event_mark = ui.js('const o=window.smokeObservations;return [o.rpc.length,o.teamActivity.length];')
            report['stage'] = 'stop the idle Team member once in the isolated Core fixture'
            stopped = api.rpc('team.member.stop', stop_scope)
            base.require(stopped['id'] == member_id and stopped['team_id'] == before_member['team_id']
                         and stopped['status'] == 'stopped' and stopped['revision'] == before_member['revision'] + 1,
                         'idle stop did not stop the same member at the next revision')
            released_task = dict(claimed_task, status='pending', owner_member_id=None, revision=claimed_task['revision'] + 1)
            after_stop = ui.check('idle Team stop invalidates and reads back the scoped activity', """(() => {
              const expected=""" + json.dumps({**stop_scope, 'member_revision': stopped['revision'],
                                                   'released_id': released_task['id'], 'released_revision': released_task['revision'],
                                                   'blocked_id': edited_task['id'], 'blocked_revision': edited_task['revision']}) + """;
              const observations=window.smokeObservations;
              const events=observations.teamActivity.slice(""" + str(event_mark) + """).filter(e=>
                e.session_id===expected.session_id&&e.member_id===expected.member_id&&e.kind==='completion');
              const event=events[0];
              const calls=observations.rpc.slice(""" + str(rpc_mark) + """);
              const get=calls.findLast(c=>c.method==='team.get'&&c.result), data=get?.result, activity=data?.activity;
              const member=data?.members?.find(m=>m.id===expected.member_id);
              const memberRow=[...document.querySelectorAll('#settings-team-members > .settings-team-member')].find(row=>
                [...row.querySelectorAll('p.hint')].some(h=>h.textContent==='id：'+expected.member_id+' · revision：'+expected.member_revision));
              const panel=document.querySelector('#settings-team-activity-details'), note=panel.querySelector('#settings-team-activity-event');
              const tasks=[...document.querySelectorAll('#settings-team-tasks > [data-task-id]')];
              const taskRead=(id,revision,status)=>{
                const row=tasks.find(e=>e.dataset.taskId===id);
                return row?.getClientRects().length>0 && row.querySelector('.settings-team-task-head > .badge')?.textContent===status
                  && row.querySelector('p.hint')?.textContent==='id：'+id+' · revision：'+revision+' · owner：未指定';
              };
              return (events.length===1 && event.status==='stopped' && event.run_id===null && event.task_id===null && event.dispatch_id===null
                && get?.http===200 && get.params.session_id===expected.session_id && data?.session_id===expected.session_id
                && member?.status==='stopped' && member.revision===expected.member_revision && memberRow?.getClientRects().length>0
                && memberRow.querySelector('.settings-team-member-activity')?.textContent==='活动：已停止'
                && panel.open && !note.hidden && note.textContent.includes('kind=completion，status=stopped')
                && note.textContent.includes('仅作失效通知') && note.textContent.includes('不把事件内容当业务真源')
                && ['active_dispatches','active_runs','recent_completions'].every(k=>Array.isArray(activity?.[k])&&activity[k].length===0)
                && taskRead(expected.released_id,expected.released_revision,'待处理')
                && taskRead(expected.blocked_id,expected.blocked_revision,'阻塞')) ? data : false;
            })()""")
            durable_tasks = api.rpc('team.task.list', scope)
            released = next((t for t in durable_tasks if t['id'] == claimed_task['id']), None)
            base.require(released is not None and released == dict(released_task, updated_at=released['updated_at'])
                         and [t for t in durable_tasks if t['id'] != claimed_task['id']]
                         == [t for t in before_stop['tasks'] if t['id'] != claimed_task['id']]
                         and after_stop['tasks'] == durable_tasks
                         and stopped in after_stop['members'] and stopped in api.rpc('team.member.list', scope),
                         'idle stop did not release just the manual claim or the read-back disagreed')
            messages = api.rpc('team.message.list', {**scope, 'limit': 100})
            release_messages = [m for m in messages if m['member_id'] == member_id and m['role'] == 'system'
                                and claimed_task['id'] in m['content'] and 'returned to pending by member stop' in m['content']]
            base.require(len(release_messages) == 1 and release_messages[0]['status'] == 'delivered',
                         'idle stop did not persist its claim-return reason')
            ui.click('#settings-team-completion-refresh')
            ui.check('idle Team stop has no durable completion and the browser only reads', """(() => {
              const session=""" + json.dumps(scope['session_id']) + """;
              const calls=window.smokeObservations.rpc.slice(""" + str(rpc_mark) + """);
              const reads=calls.filter(c=>c.method==='team.completion.list');
              const call=reads[0];
              return reads.length===1 && call.http===200 && call.params.limit===50
                && Array.isArray(call.result) && call.result.length===0
                && document.querySelector('#settings-team-completion-status').classList.contains('is-ok')
                && document.querySelector('#settings-team-completion-list').textContent.includes('当前没有持久 completion')
                && calls.filter(c=>c.method.startsWith('team.')).every(c=>c.params.session_id===session
                  && ['team.get','team.message.list','team.completion.list'].includes(c.method));
            })()""")
            base.require(api.rpc('team.completion.list', completion_scope) == [], 'idle stop persisted a completion without a run')
            with fixture.lock:
                base.require(fixture.count == fixture.attempts == team_model_before, 'idle stop called the model provider')
            layout_mark = ui.js('return window.smokeObservations.rpc.length;')
            ui.navigate_panel('#settings-team-completion-list')
            ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
            ui.snapshot(output, 'desktop-dialog-team-activity', 1440, 1000, verify=False)
            zoomed = set_narrow_team_viewport()
            ui.navigate_panel('#settings-team-tasks')
            assignments = {task['id']: task['assignment_mode'] for task in (released, edited_task)}
            ui.check('438px Team activity, completion empty state and assignment badges fit', """(() => {
              const expected=""" + json.dumps({**scope, 'assignments': assignments}) + """;
              const calls=window.smokeObservations.rpc;
              const get=calls.findLast(c=>c.method==='team.get'&&c.result);
              const completion=calls.findLast(c=>c.method==='team.completion.list');
              const page=document.documentElement, drawer=document.querySelector('#inspector');
              const details=document.querySelector('#settings-team-activity-details');
              const tasks=document.querySelector('#settings-team-tasks-details');
              const empty=details?.querySelector('#settings-team-completion-list > .empty:only-child');
              const note=details?.querySelector('#settings-team-activity-note');
              const fits=e=>e?.clientWidth>0 && e.scrollWidth<=e.clientWidth+1;
              const readable=e=>{
                if (!fits(e) || getComputedStyle(e).visibility!=='visible') return false;
                e.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
                const r=e.getBoundingClientRect(), d=drawer.getBoundingClientRect();
                return r.width>0 && r.height>0 && r.left>=d.left+drawer.clientLeft-1
                  && r.right<=Math.min(d.left+drawer.clientLeft+drawer.clientWidth,page.clientWidth)+1
                  && r.top>=Math.max(0,d.top)-1 && r.bottom<=Math.min(innerHeight,d.bottom)+1;
              };
              return innerWidth===438 && matchMedia('(width: 438px)').matches && details?.open && tasks?.open
                && [page,drawer,details,tasks].every(fits)
                && get?.params.session_id===expected.session_id && get.result.session_id===expected.session_id
                && completion?.http===200 && completion.params.session_id===expected.session_id
                && Array.isArray(completion.result) && completion.result.length===0
                && details.querySelector('#settings-team-completion-status').classList.contains('is-ok')
                && note?.textContent.startsWith('只读：') && readable(note)
                && Object.entries(expected.assignments).every(([id,mode])=>{
                  const task=get.result.tasks.find(t=>t.id===id);
                  const row=[...tasks.querySelectorAll('[data-task-id]')].find(e=>e.dataset.taskId===id);
                  const badge=row?.querySelector('.settings-team-task-assignment');
                  return task?.assignment_mode===mode && fits(row) && !row.querySelector('button,input,select,textarea')
                    && badge?.textContent==='assignment '+mode && readable(badge);
                })
                && empty?.textContent.startsWith('当前没有持久 completion') && readable(empty);
            })()""")
            ui.snapshot(output, 'narrow-dialog-team-activity', 438, 900, preserve_scroll=True)
            if zoomed:
                ui.set_page_zoom(1)
            ui.driver.set_window_rect(width=1440, height=1000)
            layout_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));", layout_mark)
            base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                             and c['params']['session_id'] == scope['session_id'] for c in layout_calls),
                         'Team layout emitted a write or an unscoped read')
            after_layout = api.rpc('team.get', scope)
            base.require(after_layout['tasks'] == durable_tasks and after_layout['activity'] == after_stop['activity'],
                         'Team layout changed its durable queue or activity')
            with fixture.lock:
                base.require(fixture.count == fixture.attempts == team_model_before, 'Team layout called the model provider')
        if 'team.completion.list' in caps_now:
            base.require(ui.js("return window.smokeObservations.teamActivityHook===true"),
                         'team.activity JSON observer is unavailable')
            # Real auto-dispatch terminal loop: the coordinator must admit this
            # unblocked auto task, issue the sixth (member) Provider request with
            # member persona + task input and no tool data, followed by the seventh
            # (leader completion notice), then atomically move
            # the task to completed/owner NULL and publish one additive
            # task_status=completed activity frame.
            report['stage'] = 'seed the idle auto terminal member in the isolated Core fixture'
            before_auto_member = api.rpc('team.get', scope)
            auto_member_spec = {'name': base.AUTO_MEMBER_NAME, 'context': base.AUTO_MEMBER_CONTEXT}
            auto_member = api.rpc('team.member.create', {**scope, **auto_member_spec})
            auto_member_id = auto_member['id']
            auto_member_view = read_fixture_team_member('auto terminal fixture member is active and idle',
                                                        scope['session_id'], auto_member_id, auto_member_spec, idle=True)
            durable_members = api.rpc('team.member.list', scope)
            base.require(auto_member in durable_members and auto_member_view['members'] == durable_members
                         and [m for m in durable_members if m['id'] != auto_member_id] == before_auto_member['members']
                         and auto_member_view['tasks'] == before_auto_member['tasks']
                         and all(auto_member_view['activity'][k] == before_auto_member['activity'][k] == []
                                 for k in ('active_dispatches', 'active_runs', 'recent_completions'))
                         and api.rpc('team.completion.list', {**scope, 'limit': 50}) == [],
                         'auto member preparation changed more than the isolated idle member')
            with fixture.lock:
                base.require(fixture.count == fixture.attempts == expected_requests,
                             'auto member preparation unexpectedly called the model provider')

            def save_ready_auto_task(label, subject, description, before_tasks, *, terminal_status, terminal_label):
                task_spec = {'subject': subject, 'description': description, 'assignment_mode': 'auto', 'blocked_by': []}
                task_save = {'jsonrpc': '2.0', 'id': uuid4().hex, 'method': 'team.task.save',
                             'params': {**scope, 'task': task_spec}}
                read_mark = ui.js('return window.smokeObservations.rpc.length;')
                http, reply = api.post('/rpc', task_save)
                base.require(http == 200 and isinstance(reply, dict) and reply.get('jsonrpc') == '2.0'
                             and reply.get('id') == task_save['id'] and 'error' not in reply
                             and isinstance(reply.get('result'), dict),
                             label + ': save did not return a correlated success')
                task = reply['result']
                task_id, revision = task['id'], task['revision']
                expected = dict(task_spec, status='pending', owner_member_id=None, revision=0, tools=False,
                                team_id=auto_member['team_id'])
                # The coordinator may claim or settle the task before a browser read returns.
                view = check_team_queue_task(label, scope['session_id'], task, expected, '待处理', later=(
                    ({'status': 'in_progress', 'owner_member_id': auto_member_id, 'revision': revision + 1}, '进行中'),
                    ({'status': terminal_status, 'revision': revision + 2}, terminal_label),
                ))
                base.require([t for t in view['tasks'] if t['id'] != task_id] == before_tasks
                             and ui.js("return window.smokeObservations.rpc.slice(arguments[0])"
                                       ".filter(c=>c.method.startsWith('team.')).every(c=>c.params?.session_id===arguments[1]"
                                       "&&['team.get','team.message.list'].includes(c.method));", read_mark, scope['session_id']),
                             label + ': changed another task or the browser wrote to the Team queue')
                return {
                    'task_save_rpc': {**task_save, **reply, 'http': http, 'source': 'isolated_fixture'},
                    'observed_task': next(t for t in view['tasks'] if t['id'] == task_id),
                }

            with fixture.lock:
                fixture.auto_member_context = base.AUTO_MEMBER_CONTEXT
                fixture.auto_task_input = base.AUTO_TASK_SUBJECT + "\n\n" + base.AUTO_TASK_DESCRIPTION
            report['stage'] = 'save the first ready auto task in the isolated Core fixture'
            success_admission = save_ready_auto_task(
                'ready auto task saves unowned and reads back by id in the Team queue',
                base.AUTO_TASK_SUBJECT, base.AUTO_TASK_DESCRIPTION, auto_member_view['tasks'],
                terminal_status='completed', terminal_label='已完成')
            auto_success_task_save = success_admission['task_save_rpc']
            auto_task = auto_success_task_save['result']
            auto_task_id, auto_task_revision = auto_task['id'], auto_task['revision']
            report['auto_terminal_admission'] = success_admission

            base.wait_for('auto terminal member provider request',
                          lambda: fixture.count >= 6 and fixture.auto_body_verified)
            base.require(fixture.count >= 6, 'auto terminal task did not produce its member provider request')
            base.require(fixture.auto_body_verified, 'auto terminal member request did not match the persona/task contract')

            completed_query = ("return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result"
                               "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_task_id)
                               + "&&t.status==='completed'&&t.owner_member_id===null));")
            if not ui.js(completed_query):
                ui.click('#settings-team-refresh')
            base.wait_for('auto terminal task terminal state reloaded', lambda: ui.js(completed_query))
            base.wait_for('auto terminal additive task_status completion event', lambda: ui.js(
                "return window.smokeObservations.teamActivityHook===true"
                "&&window.smokeObservations.teamActivity.some(x=>x.kind==='completion'&&x.status==='completed'"
                "&&x.task_status==='completed'&&x.task_id===" + json.dumps(auto_task_id) + ");"))
            base.wait_for('auto success leader completion notice provider request', lambda: (
                fixture.count == 7 and fixture.auto_completion_body_verified))
            base.require(fixture.auto_completion_body_verified,
                         'auto success did not produce a verified read-only leader completion request')

            completion_reads_before = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
            ui.click('#settings-team-completion-refresh')
            base.wait_for('auto terminal completion list read', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length>"
                + str(completion_reads_before)
                + "&&window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result)"
                ".at(-1).result.some(r=>r.task_id===" + json.dumps(auto_task_id) + ");"))
            if not ui.js("return document.querySelector('#settings-team-messages').textContent.includes("
                         + json.dumps(base.AUTO_FINAL) + ");"):
                ui.click('#settings-team-refresh')
            base.wait_for('auto terminal non-empty member response visible', lambda: ui.js(
                "return document.querySelector('#settings-team-messages').textContent.includes("
                + json.dumps(base.AUTO_FINAL) + ");"))

            expected_revision = int(auto_task_revision) + 2
            ui.check('auto terminal task completed with owner cleared and one completion row', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result)?.result||[];
              const row=rows.find(r=>r.task_id===id);
              const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')].find(x=>x.dataset.taskId===id);
              return !!task && task.status==='completed' && task.owner_member_id===null
                && task.revision===""" + str(expected_revision) + """
                && !!row && row.status==='completed' && row.summary===""" + json.dumps(base.AUTO_FINAL) + """
                && row.notice_input_id===row.id
                && rows.filter(r=>r.task_id===id).length===1
                && !!card && card.textContent.includes('已完成') && card.textContent.includes('owner：未指定')
                && document.querySelector('#settings-team-completion-list').textContent.includes(""" + json.dumps(base.AUTO_FINAL) + """)
                && document.querySelector('#settings-team-completion-list').textContent.includes('通知入队登记')
                && document.querySelector('#settings-team-messages').textContent.includes(""" + json.dumps(base.AUTO_FINAL) + """)
                && document.querySelector('#settings-team-activity-event').textContent.includes('kind=completion')
                && document.querySelector('#settings-team-activity-event').textContent.includes('status=completed');
            })()""")
            ui.check('auto terminal activity has one dispatch and one additive task_status completion', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return window.smokeObservations.teamActivityHook===true
                && dispatch.length===1 && dispatch[0].status==='running' && dispatch[0].task_id===id
                && completion.length===1 && completion[0].status==='completed'
                && completion[0].task_status==='completed'
                && completion[0].task_id===id && completion[0].run_id===dispatch[0].run_id
                && completion[0].member_id===member
                && completion[0].dispatch_id===dispatch[0].dispatch_id;
            })()""")
            time.sleep(0.8)
            base.require(fixture.count == 7 and fixture.auto_body_verified
                         and fixture.auto_completion_body_verified,
                         'auto terminal task redispatched or its member/leader completion requests changed')
            ui.check('auto terminal task has no duplicate dispatch or completion', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result)?.result||[];
              return window.smokeObservations.teamActivityHook===true
                && events.filter(x=>x.kind==='dispatch').length===1
                && events.filter(x=>x.kind==='completion').length===1
                && rows.filter(r=>r.task_id===id).length===1
                && !window.smokeObservations.rpc.some(x=>x.method==='team.member.invoke');
            })()""")
            ui.check('auto terminal completion is bound in team.get activity and no run remains active', """(() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const activity=get?.result?.activity||{};
              const recent=Array.isArray(activity.recent_completions)?activity.recent_completions:[];
              const row=recent.find(r=>r.task_id===id);
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return !!task && task.status==='completed' && task.owner_member_id===null
                && Array.isArray(activity.active_dispatches) && activity.active_dispatches.length===0
                && Array.isArray(activity.active_runs) && activity.active_runs.length===0
                && recent.length===1 && !!row && row.status==='completed'
                && row.member_id===member && row.task_id===id
                && dispatch.length===1 && completion.length===1
                && row.run_id===dispatch[0].run_id
                && completion[0].run_id===row.run_id
                && completion[0].dispatch_id===dispatch[0].dispatch_id
                && document.querySelector('#settings-team-activity-completions').textContent.includes(""" + json.dumps(base.AUTO_FINAL) + """);
            })()""")
            auto_success_counts = ui.js("""return (() => {
              const id=""" + json.dumps(auto_task_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(
                x=>x.method==='team.completion.list'&&x.result)?.result||[];
              return {dispatch:events.filter(x=>x.kind==='dispatch').length,
                completion:events.filter(x=>x.kind==='completion').length,
                completion_rows:rows.filter(r=>r.task_id===id).length,
                total_rows:rows.length,
                claim_next:window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length,
                member_invoke:window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length};
            })()""")
            base.require(isinstance(auto_success_counts, dict)
                         and auto_success_counts.get('dispatch') == 1
                         and auto_success_counts.get('completion') == 1
                         and auto_success_counts.get('completion_rows') == 1
                         and auto_success_counts.get('total_rows') == 1
                         and auto_success_counts.get('member_invoke') == 0,
                         'auto terminal observed counters differ from one completion')
            auto_success_run_id = ui.js(
                "return window.smokeObservations.teamActivity.filter(x=>x.kind==='dispatch'"
                "&&x.task_id===" + json.dumps(auto_task_id) + ")[0]?.run_id;")
            base.require(isinstance(auto_success_run_id, str) and bool(auto_success_run_id),
                         'auto terminal dispatch run id missing')
            # Capture raw browser reads/activity now, alongside the fixture save
            # already recorded above, before a later observe() resets the browser log.
            auto_success_team_get = ui.js(
                "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result"
                "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_task_id) + "));")
            auto_success_completion_list = ui.js(
                "return [...window.smokeObservations.rpc].reverse().find("
                "x=>x.method==='team.completion.list'&&x.result);")
            base.require(all(isinstance(item, dict) for item in
                             (auto_success_task_save, auto_success_team_get, auto_success_completion_list)),
                         'auto terminal raw RPC evidence capture missing')
            ui.navigate_panel('#settings-team-tasks-details')
            ui.js("document.querySelector('#settings-team-tasks-details').open=true;"
                  "document.querySelector('#settings-team-activity-details').open=true;"
                  "document.querySelector('#settings-team-tasks-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-team-auto-terminal-task', 1440, 1000, verify=False)
            ui.navigate_panel('#settings-team-activity-details')
            ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-team-auto-terminal', 1440, 1000, verify=False)
            def check_narrow_team_terminal_cards(name, task, completion, task_label):
                task_selector = '[data-task-id=' + json.dumps(task['id']) + ']'
                completion_selector = '[data-notice-input-id=' + json.dumps(completion['id']) + ']'
                task_text = {
                    '.settings-team-task-head > strong': task['subject'],
                    '.settings-team-task-head > .badge': task_label,
                    '.settings-team-task-assignment': 'assignment auto',
                    ':scope > .hint': f'id：{task["id"]} · revision：{task["revision"]} · owner：未指定',
                }
                completion_text = {
                    '.settings-team-activity-head > .badge': completion['status'],
                    ':scope > .hint': f' · run：{completion["run_id"]} · task：{task["id"]} · created：',
                    '.settings-team-activity-summary': completion['summary'],
                    '.settings-team-completion-notice': f'通知入队登记 notice_input_id={completion["id"]}'
                        '（仅证明通知已保存并排队；不代表已注入、已消费或服务商已执行',
                }
                desktop_width = ui.js('return innerWidth;')
                zoomed = set_narrow_team_viewport()
                cards = {}
                try:
                    for role, host, row, text in (
                        ('task', '#settings-team-tasks', task_selector, task_text),
                        ('activity', '#settings-team-activity-completions', completion_selector, completion_text),
                        ('completion', '#settings-team-completion-list', completion_selector, completion_text),
                    ):
                        ui.navigate_panel(host)
                        expected = {'selector': host + ' > ' + row, 'text': text}
                        geometry = ui.check(f'438px {completion["status"]} Team {role} card is visible and contained', """(() => {
                          const expected=""" + json.dumps(expected) + """;
                          const card=document.querySelector(expected.selector), list=card?.parentElement;
                          const pane=list?.closest('details'), drawer=card?.closest('#inspector'), page=document.documentElement;
                          const fits=e=>e?.clientWidth>0 && e.scrollWidth<=e.clientWidth+1;
                          if (innerWidth!==438 || !matchMedia('(width: 438px)').matches || !pane?.open
                              || ![page,drawer,pane,list,card].every(fits) || card.matches('.is-stale')
                              || card.querySelector('button,input,select,textarea')) return false;
                          if (!Object.entries(expected.text).every(([selector,value])=>{
                            const e=card.querySelector(selector);
                            return e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible'
                              && e.textContent.includes(value);
                          })) return false;
                          card.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
                          const r=card.getBoundingClientRect(), h=list.getBoundingClientRect(), d=drawer.getBoundingClientRect();
                          if (!(r.width>0 && r.height>0 && r.left>=Math.max(h.left,d.left+drawer.clientLeft,0)-1
                              && r.right<=Math.min(h.right,d.left+drawer.clientLeft+drawer.clientWidth,page.clientWidth)+1
                              && r.top>=Math.max(0,d.top)-1 && r.bottom<=Math.min(innerHeight,d.bottom)+1)) return false;
                          const widths=e=>[e.clientWidth,e.scrollWidth];
                          return {viewport:[innerWidth,innerHeight], page:widths(page), drawer:widths(drawer), card:widths(card)};
                        })()""")
                        image = f'{name}-{role}'
                        ui.snapshot(output, image, 438, 900, preserve_scroll=True)
                        png = (output / (image + '.png')).read_bytes()
                        size = [int.from_bytes(png[i:i + 4], 'big') for i in (16, 20)]
                        base.require(png[12:16] == b'IHDR' and size == geometry['viewport'],
                                     image + ': PNG dimensions differ from measured viewport')
                        cards[role] = {**geometry, 'png': size}
                finally:
                    if zoomed:
                        ui.set_page_zoom(1)
                    ui.driver.set_window_rect(width=1440, height=1000)
                base.require(ui.js('return innerWidth;') == desktop_width, 'Team narrow layout did not restore desktop width')
                return cards

            auto_success_task_after = next(
                task for task in auto_success_team_get['result']['tasks']
                if task['id'] == auto_task_id)
            auto_success_completion_row = next(
                row for row in auto_success_completion_list['result']
                if row['task_id'] == auto_task_id)
            observed_team = auto_success_team_get['result']
            base.require(auto_success_team_get['http'] == auto_success_completion_list['http'] == 200
                         and auto_success_team_get['params']['session_id'] == auto_success_completion_list['params']['session_id']
                         == observed_team['session_id'] == scope['session_id']
                         and auto_success_completion_row['run_id'] == auto_success_run_id
                         and auto_success_completion_row in observed_team['activity']['recent_completions'],
                         'successful Team cards do not share the scoped run and durable completion')
            narrow_mark = ui.js('return window.smokeObservations.rpc.length;')
            narrow_cards = check_narrow_team_terminal_cards('narrow-dialog-team-auto-terminal', auto_success_task_after,
                                                             auto_success_completion_row, '已完成')
            narrow_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));",
                                 narrow_mark)
            base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                             and c['params']['session_id'] == scope['session_id'] for c in narrow_calls),
                         'narrow terminal cards caused a Team write or an unscoped read')
            after_narrow_terminal = api.rpc('team.get', scope)
            base.require(all(after_narrow_terminal[k] == observed_team[k] for k in ('tasks', 'activity'))
                         and api.rpc('team.completion.list', {**scope, 'limit': 50}) == auto_success_completion_list['result'],
                         'narrow terminal cards changed the durable queue, activity or completion list')
            report['auto_terminal_narrow'] = {'cards': narrow_cards, 'team_reads': [c['method'] for c in narrow_calls]}
            time.sleep(0.2)
            expected_requests = 7
            count(7, 'auto terminal member and leader completion exactly seven POST and one GET', 1)
            auto_events = ui.js(
                "return window.smokeObservations.teamActivity.filter(x=>x.task_id==="
                + json.dumps(auto_task_id) + ");")
            with fixture.lock:
                auto_success_model_requests = fixture.count
                auto_success_probes = fixture.probes
            base.require(auto_success_model_requests == 7 and auto_success_probes == 1,
                         'auto terminal fixture counters changed')
            auto_success_completion_event = next(
                event for event in auto_events if event['kind'] == 'completion')
            report['auto_terminal'] = {
                'member': base.AUTO_MEMBER_NAME, 'member_id': auto_member_id,
                'task_id': auto_task_id,
                'task_status': auto_success_task_after['status'],
                'owner_member_id': auto_success_task_after['owner_member_id'],
                'task_revision_initial': auto_task_revision,
                'task_revision_final': auto_success_task_after['revision'],
                'revision_delta': int(auto_success_task_after['revision']) - int(auto_task_revision),
                'completion_status': auto_success_completion_row['status'],
                'completion_id': auto_success_completion_row['id'],
                'notice_input_id': auto_success_completion_row.get('notice_input_id'),
                'completion_notice': {
                  'provider_request': 7,
                  'status': 'completed',
                  'summary': base.AUTO_FINAL,
                  'read_only_registry': fixture.auto_completion_body_verified,
                  'leader_response': base.AUTO_COMPLETION_LEADER_FINAL,
                },
                'activity_task_status': auto_success_completion_event['task_status'],
                'events': auto_events,
                'model_requests': auto_success_model_requests,
                'probes': auto_success_probes,
                'dispatch_events': auto_success_counts['dispatch'],
                'completion_events': auto_success_counts['completion'],
                'completion_rows': auto_success_counts['completion_rows'],
                'completion_list_rows_total': auto_success_counts['total_rows'],
                'claim_next_calls_before_failure': auto_success_counts['claim_next'],
                'member_invoke_calls': auto_success_counts['member_invoke'],
                'duplicate_dispatch': not (auto_success_counts['dispatch'] == 1
                                           and auto_success_counts['completion'] == 1
                                           and auto_success_counts['completion_rows'] == 1),
                'evidence': auto_evidence_ref,
                'boundaries': boundaries,
            }
            # Arm the same member's second task before saving; request eight gets one 503.
            with fixture.lock:
                fixture.auto_failure_task_input = base.AUTO_FAILURE_TASK_INPUT
            # Keep the before/after counters for the existing failure terminal evidence.
            failure_claim_next_before = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length;")
            failure_member_invoke_before = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length;")
            base.require(isinstance(failure_claim_next_before, int)
                         and isinstance(failure_member_invoke_before, int),
                         'auto failure RPC baseline counters missing')
            report['stage'] = 'save the second ready auto task in the isolated 503 fixture'
            failure_admission = save_ready_auto_task(
                '503 auto task saves unowned and reads back by id in the Team queue',
                base.AUTO_FAILURE_TASK_SUBJECT, base.AUTO_FAILURE_TASK_DESCRIPTION,
                auto_success_team_get['result']['tasks'], terminal_status='blocked', terminal_label='阻塞')
            auto_failure_task_save = failure_admission['task_save_rpc']
            auto_failure_task = auto_failure_task_save['result']
            auto_failure_task_id, auto_failure_task_revision = auto_failure_task['id'], auto_failure_task['revision']
            report['auto_failure_admission'] = failure_admission
            base.wait_for('auto failure member provider request', lambda: fixture.count >= 8
                          and fixture.auto_failure_body_verified and fixture.auto_failure_sent == 1)
            base.require(fixture.count >= 8, 'auto failure task did not produce its member provider request')
            base.require(fixture.auto_failure_body_verified and fixture.auto_failure_sent == 1,
                         'eighth request did not match the failure contract or 503 count')
            failure_expected_revision = int(auto_failure_task_revision) + 2
            blocked_query = ("return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result"
                             "&&x.result.tasks.some(t=>t.id==" + json.dumps(auto_failure_task_id)
                             + "&&t.status==='blocked'&&t.owner_member_id===null));")
            if not ui.js(blocked_query):
                ui.click('#settings-team-refresh')
            base.wait_for('auto failure task blocked state reloaded', lambda: ui.js(blocked_query))
            base.wait_for('auto failure failed completion activity event', lambda: ui.js(
                "return window.smokeObservations.teamActivityHook===true"
                "&&window.smokeObservations.teamActivity.some(x=>x.kind==='completion'&&x.status==='failed'"
                "&&x.task_status==='blocked'&&x.task_id===" + json.dumps(auto_failure_task_id) + ");"))
            base.wait_for('auto failure leader completion notice provider request', lambda: (
                fixture.count == 9 and fixture.auto_failure_completion_body_verified))
            base.require(fixture.auto_failure_completion_body_verified,
                         'auto failure did not produce a verified read-only leader completion request')
            completion_reads_before_failure = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
            ui.click('#settings-team-completion-refresh')
            base.wait_for('auto failure completion list read', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length>"
                + str(completion_reads_before_failure)
                + "&&window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result)"
                ".at(-1).result.some(r=>r.task_id===" + json.dumps(auto_failure_task_id) + ");"))
            failure_team_get_before_settle = ui.js(
                "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result"
                "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_failure_task_id) + "));")
            failure_completion_before_settle = ui.js(
                "return [...window.smokeObservations.rpc].reverse().find("
                "x=>x.method==='team.completion.list'&&x.result);")
            failure_completion_row_before_settle = ui.js(
                "return ([...window.smokeObservations.rpc].reverse().find("
                "x=>x.method==='team.completion.list'&&x.result)?.result||[])"
                ".find(r=>r.task_id===" + json.dumps(auto_failure_task_id) + ");")
            failure_run_id = ui.js(
                "return window.smokeObservations.teamActivity.filter(x=>x.kind==='dispatch'"
                "&&x.task_id===" + json.dumps(auto_failure_task_id) + ")[0]?.run_id;")
            failure_dispatch_id = ui.js(
                "return window.smokeObservations.teamActivity.filter(x=>x.kind==='dispatch'"
                "&&x.task_id===" + json.dumps(auto_failure_task_id) + ")[0]?.dispatch_id;")
            base.require(isinstance(failure_team_get_before_settle, dict)
                         and isinstance(failure_completion_before_settle, dict)
                         and isinstance(failure_completion_row_before_settle, dict)
                         and isinstance(failure_completion_row_before_settle.get('id'), str)
                         and isinstance(failure_run_id, str) and bool(failure_run_id)
                         and isinstance(failure_dispatch_id, str) and bool(failure_dispatch_id),
                         'auto failure raw RPC/activity evidence capture missing')
            ui.check('auto failure task is blocked, unowned and has one failed completion row', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const success=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result)?.result||[];
              const row=rows.find(r=>r.task_id===id);
              const failed=rows.filter(r=>r.task_id===id);
              const earlier=rows.find(r=>r.task_id===success);
              const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')].find(x=>x.dataset.taskId===id);
              const list=document.querySelector('#settings-team-completion-list').textContent;
              const event=document.querySelector('#settings-team-activity-event').textContent;
              return !!task && task.status==='blocked' && task.owner_member_id===null
                && task.revision===""" + str(failure_expected_revision) + """
                && !!row && row.status==='failed' && row.member_id===member
                && row.notice_input_id===row.id
                && row.summary==='member run failed'
                && row.error_kind==='http' && row.error_code==='http_status'
                && failed.length===1
                && !!earlier && earlier.status==='completed' && earlier.summary===""" + json.dumps(base.AUTO_FINAL) + """
                && !!card && card.textContent.includes('阻塞') && card.textContent.includes('owner：未指定')
                && list.includes('失败') && list.includes('member run failed')
                && list.includes('通知入队登记') && list.includes('仅证明通知已保存并排队')
                && list.includes('error kind：http') && list.includes('code：http_status')
                && event.includes('kind=completion') && event.includes('status=failed');
            })()""")
            ui.check('auto failure activity has one dispatch and one failed completion', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return window.smokeObservations.teamActivityHook===true
                && dispatch.length===1 && dispatch[0].status==='running'
                && dispatch[0].task_id===id && dispatch[0].member_id===member
                && completion.length===1 && completion[0].status==='failed'
                && completion[0].task_status==='blocked'
                && completion[0].task_id===id && completion[0].run_id===dispatch[0].run_id
                && completion[0].member_id===member
                && completion[0].dispatch_id===dispatch[0].dispatch_id;
            })()""")
            ui.check('auto failure completion is bound in team.get activity with no active run', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const success=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const run=""" + json.dumps(failure_run_id) + """;
              const dispatchId=""" + json.dumps(failure_dispatch_id) + """;
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const activity=get?.result?.activity||{};
              const recent=Array.isArray(activity.recent_completions)?activity.recent_completions:[];
              const row=recent.find(r=>r.task_id===id);
              const earlier=recent.find(r=>r.task_id===success);
              const rows=[...window.smokeObservations.rpc].reverse().find(
                x=>x.method==='team.completion.list'&&x.result)?.result||[];
              const completionRow=rows.find(r=>r.task_id===id);
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              return !!task && task.status==='blocked' && task.owner_member_id===null
                && Array.isArray(activity.active_dispatches) && activity.active_dispatches.length===0
                && Array.isArray(activity.active_runs) && activity.active_runs.length===0
                && recent.length===2 && !!row && row.status==='failed'
                && row.member_id===member && row.task_id===id && row.run_id===run
                && !!earlier && earlier.status==='completed'
                && !!completionRow && completionRow.run_id===run && completionRow.member_id===member
                && completionRow.task_id===id
                && dispatch.length===1 && dispatch[0].run_id===run
                && row.run_id===dispatch[0].run_id
                && dispatch[0].dispatch_id===dispatchId
                && completion.length===1 && completion[0].run_id===run
                && completion[0].dispatch_id===dispatchId
                && completion[0].task_status==='blocked'
                && document.querySelector('#settings-team-activity-completions').textContent.includes('member run failed');
            })()""")
            time.sleep(0.9)
            with fixture.lock:
                base.require(fixture.count == 9 and fixture.auto_failure_body_verified
                             and fixture.auto_failure_sent == 1
                             and fixture.auto_failure_completion_body_verified,
                             'auto failure task redispatched or its member/leader completion requests changed')
            team_reads_before_settle = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result).length;")
            ui.click('#settings-team-refresh')
            base.wait_for('auto failure task remains blocked after settle', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result).length>"
                + str(team_reads_before_settle)
                + "&&window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result)"
                ".at(-1).result.tasks.some(t=>t.id===" + json.dumps(auto_failure_task_id)
                + "&&t.status==='blocked'&&t.owner_member_id===null&&t.revision==="
                + str(failure_expected_revision) + ");"))
            failure_team_get_after_settle = ui.js(
                "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result"
                "&&x.result.tasks.some(t=>t.id===" + json.dumps(auto_failure_task_id) + "));")
            # Explicitly refresh completion.list once more after settle: a
            # duplicate persisted finalize would surface as a second row or a
            # changed completion id here.
            completion_reads_before_settle = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
            ui.click('#settings-team-completion-refresh')
            base.wait_for('auto failure completion list refreshed after settle', lambda: ui.js(
                "const calls=window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result);"
                "return calls.length>" + str(completion_reads_before_settle)
                + "&&calls.at(-1).result.filter(r=>r.task_id===" + json.dumps(auto_failure_task_id) + ").length===1;"))
            failure_completion_after_settle = ui.js(
                "return [...window.smokeObservations.rpc].reverse().find("
                "x=>x.method==='team.completion.list'&&x.result);")
            failure_claim_next_after = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length;")
            failure_member_invoke_after = ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length;")
            base.require(isinstance(failure_team_get_after_settle, dict)
                         and isinstance(failure_completion_after_settle, dict),
                         'auto failure settle raw evidence capture missing')
            base.require(failure_claim_next_after == failure_claim_next_before,
                         'auto failure scenario triggered a new team.task.claim_next call')
            base.require(failure_member_invoke_after == failure_member_invoke_before,
                         'auto failure scenario triggered a team.member.invoke call')
            with fixture.lock:
                base.require(fixture.count == 9 and fixture.auto_failure_sent == 1
                             and fixture.auto_failure_completion_body_verified,
                             'auto failure settle refresh caused a new provider request')
            ui.check('auto failure has exactly one persisted failed completion after settle', """(() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const success=""" + json.dumps(auto_task_id) + """;
              const member=""" + json.dumps(auto_member_id) + """;
              const run=""" + json.dumps(failure_run_id) + """;
              const dispatchId=""" + json.dumps(failure_dispatch_id) + """;
              const rowId=""" + json.dumps(failure_completion_row_before_settle['id']) + """;
              const claimBefore=""" + str(failure_claim_next_before) + """;
              const calls=window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result);
              const rows=calls.at(-1).result;
              const failed=rows.filter(r=>r.task_id===id);
              const earlier=rows.filter(r=>r.task_id===success);
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result
                &&x.result.tasks.some(t=>t.id===id));
              const task=get?.result?.tasks?.find(t=>t.id===id);
              const activity=get?.result?.activity||{};
              const recent=Array.isArray(activity.recent_completions)?activity.recent_completions:[];
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const dispatch=events.filter(x=>x.kind==='dispatch');
              const completion=events.filter(x=>x.kind==='completion');
              const claims=window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length;
              return window.smokeObservations.teamActivityHook===true
                && rows.length===2 && failed.length===1 && earlier.length===1
                && failed[0].id===rowId && failed[0].run_id===run
                && failed[0].member_id===member && failed[0].task_id===id
                && failed[0].status==='failed' && failed[0].summary==='member run failed'
                && failed[0].error_kind==='http' && failed[0].error_code==='http_status'
                && earlier[0].status==='completed'
                && recent.length===2 && recent.filter(r=>r.task_id===id).length===1
                && recent.some(r=>r.task_id===id&&r.run_id===run)
                && !!task && task.status==='blocked' && task.owner_member_id===null
                && task.revision===""" + str(failure_expected_revision) + """
                && Array.isArray(activity.active_dispatches) && activity.active_dispatches.length===0
                && Array.isArray(activity.active_runs) && activity.active_runs.length===0
                && dispatch.length===1 && completion.length===1
                && dispatch[0].run_id===run && dispatch[0].dispatch_id===dispatchId
                && failed[0].run_id===dispatch[0].run_id
                && completion[0].run_id===run && completion[0].dispatch_id===dispatchId
                && claims===claimBefore;
            })()""")
            ui.navigate_panel('#settings-team-tasks-details')
            ui.js("document.querySelector('#settings-team-tasks-details').open=true;"
                  "document.querySelector('#settings-team-activity-details').open=true;"
                  "document.querySelector('#settings-team-tasks-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.check('desktop auto failure task completion and activity have no horizontal overflow', """(() => {
              const details=document.querySelector('#settings-team-activity-details');
              const tasks=document.querySelector('#settings-team-tasks-details');
              return details.scrollWidth<=details.clientWidth+1 && tasks.scrollWidth<=tasks.clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1
                && tasks.textContent.includes(""" + json.dumps(base.AUTO_FAILURE_TASK_SUBJECT) + """)
                && document.querySelector('#settings-team-completion-list').textContent.includes('error kind：http')
                && document.querySelector('#settings-team-activity-event').textContent.includes('status=failed');
            })()""")
            ui.snapshot(output, 'desktop-dialog-team-auto-failure-task', 1440, 1000, verify=False)
            ui.navigate_panel('#settings-team-activity-details')
            ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-team-auto-failure', 1440, 1000, verify=False)
            ui.navigate_panel('#settings-team-completion-list')
            ui.js("document.querySelector('#settings-team-completion-list').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-team-auto-failure-completion', 1440, 1000, verify=False)
            ui.driver.set_window_rect(width=438, height=900)
            ui.navigate_panel('#settings-team-tasks-details')
            ui.js("const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')]"
                  ".find(x=>x.dataset.taskId==="+json.dumps(auto_failure_task_id)+");if(card)card.scrollIntoView({block:'center'});return !!card;")
            time.sleep(0.2)
            ui.snapshot(output, 'narrow-dialog-team-auto-failure-task', 438, 900, verify=False)
            ui.check('438px auto failure task card is vertically visible', """(() => {
              const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')]
                .find(x=>x.dataset.taskId===""" + json.dumps(auto_failure_task_id) + """);
              if(!card)return false;const r=card.getBoundingClientRect();
              return window.innerWidth<=500 && r.top<window.innerHeight && r.bottom>0
                && r.left>=-1 && r.right<=window.innerWidth+1;
            })()""")
            ui.navigate_panel('#settings-team-activity-details')
            ui.js("document.querySelector('#settings-team-activity-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'narrow-dialog-team-auto-failure', 438, 900, verify=False)
            ui.check('438px auto failure activity completion is vertically visible', """(() => {
              const run=""" + json.dumps(failure_run_id) + """;
              const card=[...document.querySelectorAll('#settings-team-activity-completions .settings-team-completion')]
                .find(x=>(x.textContent||'').includes(run));
              if(!card)return false;const r=card.getBoundingClientRect();
              return window.innerWidth<=500 && r.top<window.innerHeight && r.bottom>0
                && r.left>=-1 && r.right<=window.innerWidth+1;
            })()""")
            ui.navigate_panel('#settings-team-completion-list')
            ui.js("document.querySelector('#settings-team-completion-list').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'narrow-dialog-team-auto-failure-completion', 438, 900, verify=False)
            ui.check('438px auto failure completion card is vertically visible', """(() => {
              const run=""" + json.dumps(failure_run_id) + """;
              const card=[...document.querySelectorAll('#settings-team-completion-list .settings-team-completion')]
                .find(x=>(x.textContent||'').includes(run));
              if(!card)return false;const r=card.getBoundingClientRect();
              return window.innerWidth<=500 && r.top<window.innerHeight && r.bottom>0
                && r.left>=-1 && r.right<=window.innerWidth+1;
            })()""")
            ui.check('438px auto failure task and completion cards are present and contained', """(() => {
              const viewport=window.innerWidth;
              const details=document.querySelector('#settings-team-activity-details');
              const tasks=document.querySelector('#settings-team-tasks-details');
              const taskList=document.querySelector('#settings-team-tasks');
              const completionList=document.querySelector('#settings-team-completion-list');
              const activityList=document.querySelector('#settings-team-activity-completions');
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const run=""" + json.dumps(failure_run_id) + """;
              const taskCard=[...taskList.querySelectorAll('.settings-team-task')]
                .find(x=>x.dataset.taskId===id);
              const completionCard=[...completionList.querySelectorAll('.settings-team-completion')]
                .find(x=>(x.textContent||'').includes(run));
              const activityCard=[...activityList.querySelectorAll('.settings-team-completion')]
                .find(x=>(x.textContent||'').includes(run));
              const reveal=card=>{
                const pane=card.closest('details');
                if(pane && !pane.open) pane.querySelector(':scope > summary').click();
              };
              const within=(card,host)=>{
                reveal(card);
                const r=card.getBoundingClientRect(), h=host.getBoundingClientRect();
                return card.getClientRects().length>0 && r.width>0 && r.height>0
                  && r.left>=h.left-1 && r.right<=h.right+1;
              };
              return viewport<=500
                && !!taskCard && !!completionCard && !!activityCard
                && within(taskCard,taskList) && within(completionCard,completionList)
                && within(activityCard,activityList)
                && [taskCard,completionCard,activityCard].every(card=>{
                  reveal(card);
                  const r=card.getBoundingClientRect();
                  return r.left>=-1 && r.right<=viewport+1;
                })
                && details.scrollWidth<=details.clientWidth+1
                && tasks.scrollWidth<=tasks.clientWidth+1
                && document.documentElement.scrollWidth<=viewport+1
                && (tasks.textContent||'').includes(""" + json.dumps(base.AUTO_FAILURE_TASK_SUBJECT) + """)
                && (taskCard.textContent||'').includes('阻塞')
                && (taskCard.textContent||'').includes('owner：未指定')
                && (completionList.textContent||'').includes('member run failed')
                && (activityList.textContent||'').includes('member run failed')
                && (document.querySelector('#settings-team-activity-event').textContent||'').includes('kind=completion')
                && (document.querySelector('#settings-team-activity-event').textContent||'').includes('status=failed');
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            time.sleep(0.2)
            expected_requests = 9
            count(9, 'auto failure member and both completion notices exactly nine POST and one GET', 1)
            with fixture.lock:
                base.require(fixture.auto_failure_sent == 1 and fixture.auto_failure_body_verified
                             and fixture.rejected == 0 and fixture.errors == 0
                             and fixture.probe_rejected == 0,
                             'auto failure fixture counters or expected 503 changed')
            auto_failure_events = ui.js(
                "return window.smokeObservations.teamActivity.filter(x=>x.task_id==="
                + json.dumps(auto_failure_task_id) + ");")
            auto_failure_counts = ui.js("""return (() => {
              const id=""" + json.dumps(auto_failure_task_id) + """;
              const events=window.smokeObservations.teamActivity.filter(x=>x.task_id===id);
              const rows=[...window.smokeObservations.rpc].reverse().find(
                x=>x.method==='team.completion.list'&&x.result)?.result||[];
              return {dispatch:events.filter(x=>x.kind==='dispatch').length,
                completion:events.filter(x=>x.kind==='completion').length,
                completion_rows:rows.filter(r=>r.task_id===id).length,
                total_rows:rows.length,
                claim_next:window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length,
                member_invoke:window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length};
            })()""")
            with fixture.lock:
                auto_failure_model_requests = fixture.count
                auto_failure_probes = fixture.probes
                auto_failure_sent = fixture.auto_failure_sent
                auto_failure_body_verified = fixture.auto_failure_body_verified
                auto_failure_completion_body_verified = fixture.auto_failure_completion_body_verified
            base.require(isinstance(auto_failure_counts, dict)
                         and auto_failure_counts.get('dispatch') == 1
                         and auto_failure_counts.get('completion') == 1
                         and auto_failure_counts.get('completion_rows') == 1
                         and auto_failure_counts.get('total_rows') == 2
                         and auto_failure_counts.get('claim_next') == failure_claim_next_before
                         and auto_failure_counts.get('member_invoke') == failure_member_invoke_before
                         and auto_failure_model_requests == 9
                         and auto_failure_probes == 1
                         and auto_failure_sent == 1 and auto_failure_body_verified is True
                         and auto_failure_completion_body_verified is True,
                         'auto failure observed counters differ from one failed completion')
            completion_rows_before_settle = len(failure_completion_before_settle['result'])
            auto_rpc_summary = ui.js("""return {
              member_invoke:window.smokeObservations.rpc.filter(x=>x.method==='team.member.invoke').length,
              claim_next:window.smokeObservations.rpc.filter(x=>x.method==='team.task.claim_next').length,
              task_save:window.smokeObservations.rpc.filter(x=>x.method==='team.task.save').length,
              completion_list:window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length,
              member_create:window.smokeObservations.rpc.filter(x=>x.method==='team.member.create'&&x.result).length
            };""")
            base.require(isinstance(auto_rpc_summary, dict)
                         and auto_rpc_summary.get('member_invoke') == failure_member_invoke_before
                         and auto_rpc_summary.get('member_invoke') == auto_failure_counts['member_invoke']
                         and auto_rpc_summary.get('claim_next') == failure_claim_next_before
                         and auto_rpc_summary.get('claim_next') == auto_failure_counts['claim_next'],
                         'auto raw RPC summary counters changed')
            auto_evidence = {
                'format': 'team-auto-evidence-v1',
                'scope': 'auto success terminal + expected-provider-503 failure terminal',
                'captured_before': ('plugin restart / observe() reset; this artifact, not the '
                                    'final report summary, is the raw early-scenario evidence'),
                'boundaries': boundaries,
                'rpc_summary': auto_rpc_summary,
                'success': {
                    'member_name': base.AUTO_MEMBER_NAME,
                    'member_id': auto_member_id,
                    'task_subject': base.AUTO_TASK_SUBJECT,
                    'task_id': auto_task_id,
                    'task_revision_initial': auto_task_revision,
                    'task_revision_final': expected_revision,
                    'completion_status': 'completed',
                    'task_save_rpc': auto_success_task_save,
                    'team_get_rpc': auto_success_team_get,
                    'completion_list_rpc': auto_success_completion_list,
                    'completion_notice': {
                        'provider_request': 7,
                        'notice_input_id': auto_success_completion_row.get('notice_input_id'),
                        'read_only_registry': fixture.auto_completion_body_verified,
                        'leader_response': base.AUTO_COMPLETION_LEADER_FINAL,
                    },
                    'team_activity': auto_events,
                },
                'failure': {
                    'member_name': base.AUTO_MEMBER_NAME,
                    'member_id': auto_member_id,
                    'task_subject': base.AUTO_FAILURE_TASK_SUBJECT,
                    'task_id': auto_failure_task_id,
                    'task_revision_initial': auto_failure_task_revision,
                    'task_revision_final': failure_expected_revision,
                    'expected_http_status': 503,
                    'auto_failure_sent': auto_failure_sent,
                    'auto_failure_body_verified': auto_failure_body_verified,
                    'completion_id': failure_completion_row_before_settle['id'],
                    'notice_input_id': failure_completion_row_before_settle.get('notice_input_id'),
                    'completion_notice': {
                        'provider_request': 9,
                        'read_only_registry': auto_failure_completion_body_verified,
                        'leader_response': base.AUTO_FAILURE_COMPLETION_LEADER_FINAL,
                    },
                    'completion_run_id': failure_run_id,
                    'dispatch_id': failure_dispatch_id,
                    'task_save_rpc': auto_failure_task_save,
                    'team_get_before_settle_rpc': failure_team_get_before_settle,
                    'team_get_after_settle_rpc': failure_team_get_after_settle,
                    'completion_list_before_settle_rpc': failure_completion_before_settle,
                    'completion_list_after_settle_rpc': failure_completion_after_settle,
                    'team_activity': auto_failure_events,
                },
            }
            evidence_path = output / 'team-auto-evidence.json'
            evidence_path.write_text(
                json.dumps(auto_evidence, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
            base.require(evidence_path.is_file() and evidence_path.stat().st_size > 0,
                         'auto evidence artifact was not persisted before plugin restart')
            persisted = json.loads(evidence_path.read_text(encoding='utf-8'))
            persisted_failure_rows = persisted['failure']['completion_list_after_settle_rpc']['result']
            persisted_failure_activity = persisted['failure']['team_get_after_settle_rpc']['result']['activity']
            persisted_success_row = next(
                row for row in persisted['success']['completion_list_rpc']['result']
                if row['task_id'] == auto_task_id)
            persisted_failure_before_row = next(
                row for row in persisted['failure']['completion_list_before_settle_rpc']['result']
                if row['task_id'] == auto_failure_task_id)
            persisted_failure_after_row = next(
                row for row in persisted_failure_rows if row['task_id'] == auto_failure_task_id)
            persisted_failure_task = next(
                task for task in persisted['failure']['team_get_after_settle_rpc']['result']['tasks']
                if task['id'] == auto_failure_task_id)
            persisted_failure_completion_event = next(
                event for event in persisted['failure']['team_activity']
                if event['kind'] == 'completion')
            persisted_success_task = next(
                task for task in persisted['success']['team_get_rpc']['result']['tasks']
                if task['id'] == auto_task_id)
            base.require(persisted.get('format') == 'team-auto-evidence-v1'
                         and persisted['success']['task_save_rpc']['result']['id'] == auto_task_id
                         and any(t.get('id') == auto_task_id
                                 for t in persisted['success']['team_get_rpc']['result']['tasks'])
                         and persisted['failure']['task_save_rpc']['result']['id'] == auto_failure_task_id
                         and persisted['failure']['task_save_rpc']['result']['status'] == 'pending'
                         and persisted['failure']['task_save_rpc']['result']['owner_member_id'] is None
                         and persisted_success_task['status'] == 'completed'
                         and persisted_success_task['owner_member_id'] is None
                         and persisted_success_task['revision'] == expected_revision
                         and persisted_success_row['member_id'] == auto_member_id
                         and persisted_success_row['run_id'] == auto_success_run_id
                         and persisted_success_row['status'] == 'completed'
                         and persisted_success_row['notice_input_id'] == persisted_success_row['id']
                         and persisted['success']['completion_notice']['notice_input_id'] == persisted_success_row['id']
                         and persisted_failure_before_row['id'] == persisted_failure_after_row['id']
                         and persisted_failure_before_row['run_id'] == persisted_failure_after_row['run_id']
                         and persisted_failure_after_row['member_id'] == auto_member_id
                         and persisted_failure_after_row['run_id'] == failure_run_id
                         and persisted_failure_after_row['status'] == 'failed'
                         and persisted_failure_after_row['notice_input_id'] == persisted_failure_after_row['id']
                         and persisted['failure']['notice_input_id'] == persisted_failure_after_row['id']
                         and persisted_failure_task['status'] == 'blocked'
                         and persisted_failure_task['owner_member_id'] is None
                         and persisted_failure_task['revision'] == failure_expected_revision
                         and persisted_failure_completion_event['dispatch_id'] == failure_dispatch_id
                         and persisted_failure_completion_event['run_id'] == failure_run_id
                         and persisted_failure_completion_event['task_id'] == auto_failure_task_id
                         and persisted_failure_completion_event['member_id'] == auto_member_id
                         and persisted_failure_completion_event['task_status'] == 'blocked'
                         and persisted['rpc_summary']['member_invoke'] == failure_member_invoke_before
                         and persisted['rpc_summary']['member_invoke'] == auto_failure_counts['member_invoke']
                         and persisted['rpc_summary']['claim_next'] == failure_claim_next_before
                         and persisted['rpc_summary']['claim_next'] == auto_failure_counts['claim_next']
                         and persisted_failure_activity['active_dispatches'] == []
                         and persisted_failure_activity['active_runs'] == []
                         and len(persisted_failure_activity['recent_completions']) == 2,
                         'auto evidence artifact does not contain the raw success/failure observations')
            report['auto_evidence'] = auto_evidence_ref
            report['auto_evidence_bytes'] = evidence_path.stat().st_size
            report['auto_failure'] = {
                'member': base.AUTO_MEMBER_NAME, 'member_id': auto_member_id,
                'task_id': auto_failure_task_id,
                'task_status': persisted_failure_task['status'],
                'owner_member_id': persisted_failure_task['owner_member_id'],
                'task_revision_initial': auto_failure_task_revision,
                'task_revision_final': persisted_failure_task['revision'],
                'revision_delta': int(persisted_failure_task['revision']) - int(auto_failure_task_revision),
                'completion_status': persisted_failure_after_row['status'],
                'activity_task_status': persisted_failure_completion_event['task_status'],
                'completion_id': persisted_failure_after_row['id'],
                'notice_input_id': persisted_failure_after_row.get('notice_input_id'),
                'completion_notice': {
                  'provider_request': 9,
                  'status': 'failed',
                  'summary': persisted_failure_after_row['summary'],
                  'read_only_registry': auto_failure_completion_body_verified,
                  'leader_response': base.AUTO_FAILURE_COMPLETION_LEADER_FINAL,
                },
                'completion_run_id': failure_run_id,
                'completion_dispatch_id': failure_dispatch_id,
                'completion_summary': persisted_failure_after_row['summary'],
                'completion_error_kind': persisted_failure_after_row['error_kind'],
                'completion_error_code': persisted_failure_after_row['error_code'],
                'expected_http_status': base.AUTO_FAILURE_HTTP_STATUS,
                'auto_failure_sent': auto_failure_sent,
                'auto_failure_body_verified': auto_failure_body_verified,
                'events': auto_failure_events,
                'dispatch_events': auto_failure_counts['dispatch'],
                'completion_events': auto_failure_counts['completion'],
                'completion_rows': auto_failure_counts['completion_rows'],
                'completion_list_rows_before_settle': completion_rows_before_settle,
                'completion_list_rows_after_settle': auto_failure_counts['total_rows'],
                'no_duplicate_persisted_completion': (auto_failure_counts['completion_rows'] == 1
                                                      and completion_rows_before_settle == 2),
                'claim_next_calls_before': failure_claim_next_before,
                'claim_next_calls_after': auto_failure_counts['claim_next'],
                'claim_next_delta': auto_failure_counts['claim_next'] - failure_claim_next_before,
                'member_invoke_calls_before': failure_member_invoke_before,
                'member_invoke_calls_after': auto_failure_counts['member_invoke'],
                'member_invoke_delta': auto_failure_counts['member_invoke'] - failure_member_invoke_before,
                'provider_requests_after_settle': auto_failure_model_requests,
                'model_requests': auto_failure_model_requests,
                'probes': auto_failure_probes,
                'duplicate_dispatch': not (auto_failure_counts['dispatch'] == 1
                                           and auto_failure_counts['completion'] == 1
                                           and auto_failure_counts['completion_rows'] == 1),
                'evidence': auto_evidence_ref,
                'boundaries': boundaries,
            }
            base.require(
                report['auto_terminal']['completion_id'] == report['auto_terminal']['notice_input_id']
                and report['auto_terminal']['completion_notice']['provider_request'] == 7
                and report['auto_failure']['completion_id'] == report['auto_failure']['notice_input_id']
                and report['auto_failure']['completion_notice']['provider_request'] == 9
                and report['auto_failure']['completion_notice']['read_only_registry'] is True,
                'main report does not bind both completion IDs, notice inputs and request stages')
        if 'team.member.tools' in caps_now and 'team.completion.list' in caps_now:
            ui.panel('#session-team-panel')
            if ui.js('return document.querySelector(arguments[0])?.open===false;', team_help):
                ui.click(team_help + ' > summary')
            tools_mark = ui.js('return window.smokeObservations.rpc.length;')
            ui.click('#settings-team-refresh')
            member_tool_scope = {**scope, 'member_id': auto_member_id, 'team_id': auto_member['team_id']}
            before_tools = ui.check('Team has a scoped tool-capable member and the panel only observes', """(() => {
              const expected=""" + json.dumps(member_tool_scope) + """;
              const proposal=""" + json.dumps('team.member.kb_proposal' in caps_now) + """;
              const get=window.smokeObservations.rpc.slice(""" + str(tools_mark) + """).findLast(c=>c.method==='team.get'&&c.result);
              const team=get?.result, caps=team?.capabilities, panel=document.querySelector('#session-team-panel');
              const note=panel?.querySelector('#settings-team-capabilities');
              const member=team?.members?.find(m=>m.id===expected.member_id);
              const activity=team?.activity?.members?.find(m=>m.member_id===expected.member_id);
              return get?.http===200 && get.params?.session_id===expected.session_id && team?.session_id===expected.session_id
                && team.team?.id===expected.team_id && team.team.root_session_id===expected.session_id
                && member?.team_id===expected.team_id && member.role==='member' && member.status==='active' && activity?.state==='idle'
                && caps?.tools===true && note?.getClientRects().length>0 && getComputedStyle(note).visibility==='visible'
                && note.textContent.includes('工具 是（仅展示运行记录）') && note.textContent.endsWith('本页仅供观察。')
                && (!proposal || (caps.kb_proposal===true && note.textContent.includes(
                    'KB 待审核提案 是（仅 pending_review；active 知识不变；无成员审批工具）')))
                && !panel.querySelector('#settings-team-invoke,#settings-team-invoke-tools,#settings-team-invoke-summary') ? team : false;
            })()""")
            # Explicitly drive the existing Core RPC from the isolated fixture, not the observer UI.
            member_tool_input = 'Browser member read-only tool request'
            tool_requests_before = expected_requests
            with fixture.lock:
                base.require(fixture.count == tool_requests_before, 'member tool fixture started at the wrong Provider stage')
                tool_attempts_before = fixture.attempts
                fixture.member_tool_input = member_tool_input
            report['stage'] = 'explicitly invoke the isolated Team member with tools'
            tool_params = {**scope, 'member_id': auto_member_id, 'input': member_tool_input, 'tools': True}
            invocation = api.rpc('team.member.invoke', tool_params)
            run = invocation['run']
            run_id, completion_id = run['id'], invocation['completion_id']
            base.require(isinstance(run_id, str) and bool(run_id) and invocation['invocation_id'] == run_id
                         and isinstance(completion_id, str) and bool(completion_id)
                         and invocation['member_id'] == run['member_id'] == auto_member_id
                         and run['team_id'] == member_tool_scope['team_id'] and run['input'] == member_tool_input
                         and run['task_id'] is None and run['dispatch_id'] is None
                         and run['status'] == invocation['outcome'] == 'completed' and invocation['mode'] == 'tool_loop'
                         and invocation['content'] == 'Browser member tool complete'
                         and invocation['tools'] is run['tools'] is True
                         and (run['steps_used'], run['requests_used'], run['tools_used']) == (2, 2, 1),
                         'member tool invocation did not return the scoped, completed 2/2/1 run')
            expected_requests += 2
            count(expected_requests, 'member read-only tools add exactly two provider requests', 1)
            with fixture.lock:
                base.require(fixture.attempts == tool_attempts_before + 2 and fixture.member_tool_first_body_verified
                             and fixture.member_tool_second_body_verified and fixture.rejected == fixture.errors == 0,
                             'member tool request evidence or fixture errors differ')

            ui.navigate_panel('#settings-team-activity-tools-section')
            activity_mark = ui.js('return window.smokeObservations.rpc.length;')
            ui.click('#settings-team-activity-refresh')
            tool_get = ui.check('fresh Team tool activity shows only metadata for the same read-only run', """(() => {
              const expected=""" + json.dumps({**member_tool_scope, 'run_id': run_id}) + """;
              const get=window.smokeObservations.rpc.slice(""" + str(activity_mark) + """)
                .findLast(c=>c.method==='team.get'&&c.result);
              const team=get?.result, rows=team?.activity?.recent_tools, tool=rows?.[0];
              const member=team?.members?.find(m=>m.id===expected.member_id);
              const section=document.querySelector('#settings-team-activity-tools-section');
              const cards=section?.querySelectorAll('#settings-team-activity-tools > .settings-team-tool-row');
              const card=cards?.[0], head=card?.querySelector('.settings-team-activity-head');
              const meta=card?.querySelector(':scope > p.hint');
              const visible=e=>e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible';
              const metadataKeys=['id','team_id','member_id','run_id','step_index','provider_tool_id','tool_name',
                'status','risk','effect','format_error','created_at','started_at','finished_at'];
              return get?.http===200 && get.params?.session_id===expected.session_id && team?.session_id===expected.session_id
                && team.team?.id===expected.team_id && team.team.root_session_id===expected.session_id && member?.team_id===expected.team_id
                && rows?.length===1 && tool.team_id===expected.team_id && tool.member_id===expected.member_id
                && tool.run_id===expected.run_id && tool.tool_name==='file.read' && tool.status==='result' && tool.effect==='none'
                && Number.isSafeInteger(tool.step_index) && Object.keys(tool).every(k=>metadataKeys.includes(k))
                && !/doc[.]txt|after/.test(JSON.stringify(rows)) && section?.closest('details')?.open===true
                && cards?.length===1 && visible(card) && visible(head) && visible(meta)
                && head.querySelector('strong')?.textContent==='工具 '+tool.tool_name
                && head.querySelector('.badge')?.textContent===tool.status
                && meta.textContent==='member：'+member.name+' · run：'+tool.run_id+' · step：'+tool.step_index+' · effect：'+tool.effect
                && !/doc[.]txt|after/.test(card.textContent) && !card.querySelector('button,input,select,textarea') ? get : false;
            })()""")
            browser_tool_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));",
                                       tools_mark)
            after_tools = tool_get['result']
            completions = after_tools['activity']['recent_completions']
            own_completion = [row for row in completions if row['id'] == completion_id]
            expected_completion = dict(run_id=run_id, member_id=auto_member_id, task_id=None, notice_input_id=None,
                                       status='completed', summary=invocation['content'])
            base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                             and c['params']['session_id'] == scope['session_id'] for c in browser_tool_calls)
                         and after_tools['tasks'] == before_tools['tasks']
                         and all(after_tools['activity'][key] == before_tools['activity'][key]
                                 for key in ('active_dispatches', 'active_runs'))
                         and len(own_completion) == 1 and all(own_completion[0].get(k) == v for k, v in expected_completion.items())
                         and [row for row in completions if row['id'] != completion_id] == before_tools['activity']['recent_completions'],
                         'member tool observation changed other task activity, wrote Team state, or lost the scoped completion')
            report['member_tools'] = {
                'capability': 'team.member.tools', 'explicit_tools': tool_params['tools'],
                'invocation_source': 'isolated_fixture', 'session_id': scope['session_id'], 'member_id': auto_member_id,
                'provider_requests': expected_requests - tool_requests_before, 'run_id': run_id, 'completion_id': completion_id,
                'steps_used': run['steps_used'], 'requests_used': run['requests_used'], 'tools_used': run['tools_used'],
                'kb_registry_only_in_firefox': True,
                'kb_execution_evidence': 'Rust team_tools integration; no browser-only execution claim',
                'proposal_registry': 'pending_review only; active unchanged; no member approve/reject',
                'activity_content_free': True, 'activity_tool': after_tools['activity']['recent_tools'][0],
                'browser_team_reads': [c['method'] for c in browser_tool_calls], 'real_provider_calls': 0,
            }
            # This legacy geometry check is not a calibrated 438px acceptance.
            ui.js("document.querySelector('#settings-team-activity-tools-section').scrollIntoView({block:'start'});return true;")
            ui.snapshot(output, 'desktop-dialog-team-member-tools', 1440, 1000, verify=False)
            ui.driver.set_window_rect(width=438, height=900)
            time.sleep(0.2)
            ui.snapshot(output, 'narrow-dialog-team-member-tools', 438, 900, verify=False)
            report['member_tools']['legacy_activity_viewport_width'] = ui.js('return innerWidth;')
            ui.check('legacy narrow member tool activity stays contained', """(() => {
              const section=document.querySelector('#settings-team-activity-tools-section');
              const list=document.querySelector('#settings-team-activity-tools');
              return window.innerWidth<=500 && !!section && !section.hidden && !!list
                && list.getBoundingClientRect().width>0
                && section.scrollWidth<=section.clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1;
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            time.sleep(0.2)
        ui.close_inspector()
        ui.open_workspace_settings(js=True)
        ui.click('#settings-tab-kb')
        base.wait_for('kb workspace loaded', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.observe.summary'&&x.result);"))
        ui.check('kb panel loads summary, categories, tags and items via RPC', """(() => {
          const summary=document.querySelector('#settings-kb-summary').textContent;
          const methods=window.smokeObservations.rpc.map(x=>x.method);
          return summary.includes('范围：workspace') && summary.includes('条目')
            && methods.includes('kb.category.list') && methods.includes('kb.tag.list') && methods.includes('kb.item.list')
            && document.querySelector('#settings-kb-grants').textContent.length>0
            && document.querySelector('#settings-panel-kb').textContent.includes('不直接访问数据库');
        })()""")
        ui.js("document.querySelector('#settings-kb-categories-details').open=true;return true;")
        ui.type('#settings-kb-category-name', 'Smoke category')
        ui.click('#settings-kb-category-create')
        base.wait_for('kb category listed', lambda: ui.js(
            "return document.querySelector('#settings-kb-categories').textContent.includes('Smoke category');"))
        category_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.create'&&x.result)?.result?.category?.id;")
        ui.js("document.querySelector('#settings-kb-categories-details').open=true;const s=document.querySelector('#settings-kb-category-select');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.js("const e=document.querySelector('#settings-kb-category-rename-name');e.value='Smoke category renamed';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
        ui.click('#settings-kb-category-rename')
        base.wait_for('kb category renamed via CAS', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.rename'&&x.result)&&document.querySelector('#settings-kb-categories').textContent.includes('Smoke category renamed');"))
        ui.check('kb category rename sends id and expected revision', """(() => {
          const rename=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.rename'&&x.result);
          return !!rename && rename.params.id===""" + json.dumps(category_id) + """
            && rename.params.name==='Smoke category renamed' && Number.isInteger(rename.params.expected_revision);
        })()""")
        ui.js("const s=document.querySelector('#settings-kb-category-select');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.js("const s=document.querySelector('#settings-kb-category-move-parent');s.value='';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.click('#settings-kb-category-move')
        base.wait_for('kb category move sent', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.move'&&x.result);"))
        ui.check('kb category move sends parent and expected revision', """(() => {
          const move=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.move'&&x.result);
          return !!move && move.params.id===""" + json.dumps(category_id) + """
            && move.params.parent_id===null && Number.isInteger(move.params.expected_revision);
        })()""")
        ui.js("document.querySelector('#settings-kb-tags-details').open=true;return true;")
        ui.type('#settings-kb-tag-name', 'smoke-tag')
        ui.click('#settings-kb-tag-create')
        base.wait_for('kb tag listed', lambda: ui.js(
            "return document.querySelector('#settings-kb-tags').textContent.includes('smoke-tag');"))
        tag_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.tag.create'&&x.result)?.result?.tag?.id;")
        ui.js("document.querySelector('#settings-kb-items-details').open=true;return true;")
        ui.js("const s=document.querySelector('#settings-kb-item-category');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.type('#settings-kb-item-title', 'Smoke knowledge item')
        ui.type('#settings-kb-item-body', 'Smoke KB body for search.')
        ui.js("const s=document.querySelector('#settings-kb-item-status');s.value='active';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.type('#settings-kb-item-process', 'Smoke process note')
        ui.type('#settings-kb-item-structure', 'Smoke structure note')
        ui.type('#settings-kb-item-relation', 'Smoke relation summary')
        ui.type('#settings-kb-item-tags', 'smoke-tag')
        ui.click('#settings-kb-item-create')
        base.wait_for('kb item created', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.create'&&x.result);"))
        ui.check('kb item create maps tag name to UUID and omits default confidence', """(() => {
          const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.create'&&x.result);
          return !!create && create.params.scope==='workspace' && create.params.status==='active'
            && create.params.category_id===""" + json.dumps(category_id) + """
            && JSON.stringify(create.params.tags)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && !Object.hasOwn(create.params,'confidence')
            && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item');
        })()""")
        ui.js("const b=[...document.querySelectorAll('#settings-kb-items button')].find(x=>x.textContent==='打开详情');b.click();return true;")
        base.wait_for('kb tagged item detail resolves tag names to IDs', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.get'&&x.result)&&document.querySelector('#settings-kb-item-tags').value===" + json.dumps(tag_id) + "&&document.querySelector('#settings-kb-items').textContent.includes('smoke-tag');"))
        ui.check('kb opened item keeps tag name visible and UUID in edit field', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result);
          return !!get && document.querySelector('#settings-kb-item-tags').value===""" + json.dumps(tag_id) + """
            && document.querySelector('#settings-kb-items').textContent.includes('smoke-tag')
            && get.result.item.tags.includes('smoke-tag');
        })()""")
        ui.click('#settings-kb-item-update')
        base.wait_for('kb tagged item updates successfully', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result);"))
        ui.check('kb update submits tag UUID and keeps the tag name after reload', """(() => {
          const update=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.update'&&x.result);
          return !!update && JSON.stringify(update.params.tags)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && document.querySelector('#settings-kb-items').textContent.includes('smoke-tag');
        })()""")
        base.wait_for('kb tagged item update completed', lambda: ui.js(
            "return document.querySelector('#settings-kb-status').textContent.includes('条目已更新');"))
        ui.js("document.querySelector('#settings-kb-review-details').open=true;return true;")
        item_updates_before_review = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length;")
        if 'kb.proposals' in caps_now:
            base.wait_for('kb proposal queue loaded', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.list'&&x.result);"))
            ui.check('kb review capability is independent and queue is available', """(() => {
              const note=document.querySelector('#settings-kb-review-capability-note').textContent;
              return note.includes('kb.proposals') && note.includes('kb.review')
                && document.querySelector('#settings-kb-review-details').hidden===false
                && !document.querySelector('#settings-kb-review-list').textContent.includes('localStorage');
            })()""")
            item_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result)?.result?.item?.id;")
            item_revision = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result)?.result?.item?.revision;")
            ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Smoke KB body candidate approved.';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            ui.type('#settings-kb-proposal-reason', 'Smoke review reason')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('kb pending proposal created', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result);"))
            ui.check('kb proposal create sends only changed candidate fields without digest', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result);
              const candidate=call?.params?.candidate||{};
              return !!call && call.params.scope==='workspace'
                && call.params.target_item_id===""" + json.dumps(item_id) + """
                && call.params.base_revision===""" + str(item_revision) + """
                && JSON.stringify(Object.keys(candidate).sort())==='["body"]'
                && candidate.body==='Smoke KB body candidate approved.'
                && call.params.reason==='Smoke review reason';
            })()""")
            ui.check('kb proposal create omits expected revision and digest', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result);
              return !!call && !Object.hasOwn(call.params,'expected_revision') && !Object.hasOwn(call.params,'candidate_digest');
            })()""")
            ui.check('kb proposal create leaves active item JSON unchanged', """(() => {
              return document.querySelector('#settings-kb-item-detail-json').textContent.includes('Smoke KB body for search.');
            })()""")
            ui.check('kb proposal create does not call kb.item.update', """(() => {
              return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review) + """;
            })()""")
            ui.check('pending proposal leaves active item and search data readable', """(() => {
              const panel=document.querySelector('#settings-panel-kb');
              return panel.textContent.includes('Smoke knowledge item')
                && document.querySelector('#settings-kb-review-list').textContent.includes('待审')
                && document.querySelector('#settings-kb-review-detail').hidden===false;
            })()""")
            ui.check('review detail shows candidate diff against current active value', """(() => {
              const diff=document.querySelector('#settings-kb-review-diff').textContent;
              return diff.includes('正文') && diff.includes('当前：Smoke KB body for search.')
                && diff.includes('候选：Smoke KB body candidate approved.');
            })()""")
            ui.click('#settings-kb-review-approve')
            base.wait_for('kb proposal approved', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result);"))
            ui.check('kb approve uses proposal revision and refreshes active without item.update', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result);
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result);
              return !!call && call.params.scope==='workspace'
                && call.params.proposal_id===create.result.proposal.id
                && call.params.expected_revision===create.result.proposal.revision
                && call.result.item.body==='Smoke KB body candidate approved.'
                && document.querySelector('#settings-kb-item-body').value==='Smoke KB body candidate approved.'
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review) + """;
            })()""")
            ui.check('saved revision detail starts idle after an approval', "document.querySelector('#settings-kb-revision-detail').hidden&&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get').length===0")
            ui.js("const b=[...document.querySelectorAll('#settings-kb-confidence-rows [data-revision-detail-id]')].at(-1);if(b)b.click();return !!b;")
            base.wait_for('approved saved revision detail', lambda: ui.js(
                "return !document.querySelector('#settings-kb-revision-detail').hidden&&document.querySelector('#settings-kb-revision-detail-changes').textContent.includes('Smoke KB body candidate approved.');"))
            ui.check('saved approval detail uses recorded before and after with an applied-version reference', """(() => {
              const detail=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1).result;
              const approval=window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result).at(-1).result;
              return detail.coverage==='recorded_changes'&&detail.changes.state==='inline'
                &&detail.changes.value.body.before==='Smoke KB body for search.'
                &&detail.changes.value.body.after==='Smoke KB body candidate approved.'
                &&detail.reviews.relationship==='applied_version_reference'
                &&detail.reviews.entries.some(r=>r.proposal_id===approval.proposal.id&&r.applied_revision===detail.revision.seq)
                &&document.querySelector('#settings-kb-revision-detail-reviews').textContent.includes('不能据此认定')
                &&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.content').length===0;
            })()""")
            ui.click('#settings-kb-revision-detail-read')
            base.wait_for('approved revision original text fragment', lambda: ui.js(
                "return document.querySelector('#settings-kb-revision-detail-content').textContent.includes('Smoke KB body candidate approved.');"))
            ui.check('saved revision original text binds the exact record fingerprint and byte range', """(() => {
              const get=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1);
              const part=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.content'&&x.result).at(-1);
              return part.params.revision_id===get.result.revision.id&&part.params.fingerprint.sha256===get.result.changes.fingerprint.sha256
                &&part.result.eof&&part.result.next_offset===new TextEncoder().encode(part.result.text).length
                &&JSON.parse(part.result.text).body.after==='Smoke KB body candidate approved.'
                &&document.querySelector('#settings-kb-revision-detail-next').disabled;
            })()""")
            ui.driver.set_window_rect(width=438, height=900)
            ui.navigate_panel('#settings-kb-revision-detail')
            ui.js("document.querySelector('#settings-kb-revision-detail').scrollIntoView({block:'start'});return true;")
            ui.check('saved revision detail fits a narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-kb-revision-detail').scrollWidth<=document.querySelector('#settings-kb-revision-detail').clientWidth+1")
            ui.snapshot(output, 'narrow-dialog-kb-saved-revision', 438, 900, verify=False)
            ui.driver.set_window_rect(width=1440, height=1000)
            ui.click('#settings-kb-revision-detail-close')
            ui.check('closing saved revision detail clears rendered content', "document.querySelector('#settings-kb-revision-detail').hidden&&document.querySelector('#settings-kb-revision-detail-changes').textContent===''&&document.querySelector('#settings-kb-revision-detail-content').textContent===''")
            ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Smoke KB body rejected.';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            ui.type('#settings-kb-proposal-reason', 'Smoke review reject reason')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('kb reject candidate created', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result).length>=2;"))
            base.wait_for('kb review idle after reject candidate create', lambda: ui.js(
                "return !document.querySelector('#settings-kb-review-refresh').disabled;"))
            ui.click('#settings-kb-review-refresh')
            base.wait_for('kb reject pending card listed', lambda: ui.js(
                "return !!document.querySelector('#settings-kb-review-list') && document.querySelector('#settings-kb-review-list').textContent.includes('Smoke review reject reason');"))
            ui.js("const card=[...document.querySelectorAll('#settings-kb-review-list li')].find(li=>li.textContent.includes('Smoke review reject reason'));if(card)card.querySelector('button').click();return !!card;")
            base.wait_for('kb reject proposal selected and enabled', lambda: ui.js(
                "const b=document.querySelector('#settings-kb-review-reject');const e=document.querySelector('#settings-kb-review-reject-reason');return !!b&&!b.hidden&&!b.disabled&&!!e&&e.getClientRects().length>0;"))
            ui.type('#settings-kb-review-reject-reason', 'Smoke review rejected')
            ui.click('#settings-kb-review-reject')
            base.wait_for('kb proposal rejected', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.reject'&&x.result);"))
            ui.check('kb reject uses proposal CAS and leaves active unchanged', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.reject'&&x.result);
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.params.reason==='Smoke review reject reason');
              return !!call && call.params.scope==='workspace'
                && call.params.proposal_id===create.result.proposal.id
                && call.params.expected_revision===create.result.proposal.revision
                && call.params.reason==='Smoke review rejected'
                && call.result.proposal.status==='rejected'
                && document.querySelector('#settings-kb-item-detail-json').textContent.includes('Smoke KB body candidate approved.')
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review) + """;
            })()""")
            ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Smoke KB body external pending.';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            ui.type('#settings-kb-proposal-reason', 'Smoke review external CAS')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('kb external candidate created', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result).length>=3;"))
            ui.js("const t=document.querySelector('#settings-kb-item-title');t.value='Smoke knowledge item external';t.dispatchEvent(new Event('input',{bubbles:true}));const e=document.querySelector('#settings-kb-item-body');e.value='External active body';e.dispatchEvent(new Event('input',{bubbles:true}));return true;")
            ui.click('#settings-kb-item-update')
            base.wait_for('external active edit bumps item revision', lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update'&&x.result).length===" + str(item_updates_before_review + 1) + ";"))
            base.wait_for('external active edit completed', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.title==='Smoke knowledge item external');"))
            ui.check('external active edit is a real base revision change', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.update'&&x.result);
              const approved=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result);
              return !!call && !!approved && call.result.item.title==='Smoke knowledge item external'
                && call.params.expected_revision===approved.result.item.revision
                && call.result.item.revision===approved.result.item.revision+1;
            })()""")
            ui.click('#settings-kb-review-approve')
            base.wait_for('kb stale proposal approve rejected', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.error);"))
            for _ in range(40):
                if ui.js("return document.querySelector('#settings-kb-review-approve').disabled===true;"):
                    break
                time.sleep(0.05)
            ui.check('stale proposal CAS blocks approval, keeps active and requires reread', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.error);
              return !!call && call.error.data?.code==='kb_proposal_base_mismatch'
                && document.querySelector('#settings-kb-status').textContent.includes('revision')
                && document.querySelector('#settings-kb-review-detail-status').textContent.includes('重新读取')
                && document.querySelector('#settings-kb-review-approve').disabled===true
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review + 1) + """;
            })()""")
            ui.check('kb evidence candidate editor is exactly gated by summary proposal_candidate_fields', """(() => {
              const summary=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.observe.summary'&&x.result);
              const supported=!!summary&&Array.isArray(summary.result.proposal_candidate_fields)&&summary.result.proposal_candidate_fields.includes('evidence');
              const box=document.querySelector('#settings-kb-candidate-evidence');
              return !!box && (supported ? box.hidden===false : box.hidden===true);
            })()""")
            if ui.js("const s=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.observe.summary'&&x.result);return !!s&&Array.isArray(s.result.proposal_candidate_fields)&&s.result.proposal_candidate_fields.includes('evidence');"):
                pending_gets = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.get'&&x.result).length;")
                ui.click('#settings-kb-review-reload-proposal')
                base.wait_for('kb evidence scenario reloads stale pending proposal', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.get'&&x.result).length>" + str(pending_gets) + ";"))
                ui.type('#settings-kb-review-reject-reason', 'Smoke evidence pending cleanup')
                ui.click('#settings-kb-review-reject')
                base.wait_for('kb evidence scenario clears stale pending proposal', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.reject'&&x.result&&x.params.reason==='Smoke evidence pending cleanup');"))
                ui.js("const c=document.querySelector('#settings-kb-candidate-evidence-enable');c.checked=true;c.dispatchEvent(new Event('change',{bubbles:true}));return c.checked;")
                ui.js("document.querySelector('#settings-kb-candidate-evidence-add').click();const row=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows li')].at(-1);const set=(f,v)=>{const e=row.querySelector('[data-evidence-field=\\\"'+f+'\\\"]');e.value=v;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};set('kind','url');set('locator','https://example.test/smoke-evidence');set('excerpt','Smoke evidence excerpt');set('captured_at','2026-11-03T12:00:00Z');return row.textContent;")
                ui.type('#settings-kb-proposal-reason', 'Smoke evidence candidate')
                ui.click('#settings-kb-proposal-create')
                base.wait_for('kb evidence candidate created', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.candidate&&Array.isArray(x.result.proposal.candidate.evidence)&&x.result.proposal.candidate.evidence.length===1);"))
                ui.check('kb evidence candidate sends new row without browser ID', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence));
                  const row=call&&call.params.candidate.evidence[0];
                  return !!row && !Object.hasOwn(row,'id') && row.kind==='url' && row.locator==='https://example.test/smoke-evidence'
                    && row.captured_at==='2026-11-03T12:00:00Z'
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review + 1) + """;
                })()""")
                ui.click('#settings-kb-review-approve')
                base.wait_for('kb evidence candidate approved', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.id===[...window.smokeObservations.rpc].reverse().find(y=>y.method==='kb.proposal.create'&&y.result&&Array.isArray(y.result.proposal.candidate?.evidence))?.result?.proposal?.id);"))
                ui.check('kb evidence approve applies active evidence without direct evidence RPC', """(() => {
                  const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result);
                  return !!approve && Array.isArray(approve.result.item?.evidence) && approve.result.item.evidence.length===1
                    && approve.result.item.evidence[0].locator==='https://example.test/smoke-evidence'
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0;
                })()""")
                ui.js("const e=document.querySelector('#settings-kb-candidate-evidence-enable');e.checked=true;e.dispatchEvent(new Event('change',{bubbles:true}));return true;")
                ui.js("const row=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows li')][0];const e=row.querySelector('[data-evidence-field=\\\"locator\\\"]');e.value='https://example.test/smoke-evidence-modified';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
                ui.navigate_panel('#settings-kb-candidate-evidence')
                ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-evidence').scrollIntoView({block:'start'});return true;")
                time.sleep(0.2)
                ui.snapshot(output, 'desktop-dialog-kb-evidence-editor', 1440, 1000, verify=False)
                ui.snapshot(output, 'narrow-dialog-kb-evidence-editor', 438, 900, verify=False)
                ui.check('438px populated evidence rows contain all fields without overflow', """(() => {
                  const box=document.querySelector('#settings-kb-candidate-evidence');
                  const rows=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows li')];
                  const fields=rows.flatMap(row=>[...row.querySelectorAll('input,select,textarea')]);
                  return !box.hidden && rows.length===1 && fields.length===4
                    && fields.every(node=>{const r=node.getBoundingClientRect();return r.width>0&&r.left>=-1&&r.right<=window.innerWidth+1;})
                    && box.scrollWidth<=box.clientWidth+1 && document.documentElement.scrollWidth<=window.innerWidth+1;
                })()""")
                ui.driver.set_window_rect(width=1440, height=1000)
                time.sleep(0.2)
                ui.type('#settings-kb-proposal-reason', 'Smoke evidence modify')
                ui.click('#settings-kb-proposal-create')
                base.wait_for('kb evidence modify candidate created', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence)&&x.result.proposal.candidate.evidence.length===1).length>=2;"))
                ui.check('kb evidence modify keeps the Core-assigned ID', """(() => {
                  const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence)&&x.result.proposal.candidate.evidence.length===1);
                  const previous=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence));
                  const row=calls.at(-1)?.params.candidate.evidence[0];
                  return !!row && !!row.id && row.id===previous?.result?.item?.evidence?.[0]?.id
                    && row.locator==='https://example.test/smoke-evidence-modified';
                })()""")
                ui.click('#settings-kb-review-approve')
                base.wait_for('kb evidence modify approved', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence)).length>=2;"))
                ui.check('kb evidence modify approval increments item revision once', """(() => {
                  const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence));
                  return calls.length>=2 && calls.at(-1).result.item.evidence[0].locator==='https://example.test/smoke-evidence-modified'
                    && calls.at(-1).result.item.revision===calls.at(-2).result.item.revision+1;
                })()""")
                ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke evidence omission';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
                ui.type('#settings-kb-proposal-reason', 'Smoke evidence omission')
                ui.click('#settings-kb-proposal-create')
                base.wait_for('kb evidence omission candidate created', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');"))
                ui.check('kb evidence omission never sends candidate evidence', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');
                  return !!call && !Object.hasOwn(call.params.candidate,'evidence');
                })()""")
                ui.click('#settings-kb-review-approve')
                base.wait_for('kb evidence omission approved', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');"))
                ui.check('kb evidence omission approval preserves active evidence', """(() => {
                  const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke evidence omission');
                  return !!approve && Array.isArray(approve.result.item?.evidence) && approve.result.item.evidence.length===1
                    && approve.result.item.evidence[0].locator==='https://example.test/smoke-evidence-modified';
                })()""")
                ui.js("const e=document.querySelector('#settings-kb-candidate-evidence-enable');e.checked=true;e.dispatchEvent(new Event('change',{bubbles:true}));const buttons=[...document.querySelectorAll('#settings-kb-candidate-evidence-rows button')].filter(b=>b.textContent==='移除该证据行');buttons[0]?.click();return true;")
                ui.type('#settings-kb-proposal-reason', 'Smoke evidence clear all')
                ui.click('#settings-kb-proposal-create')
                base.wait_for('kb evidence clear candidate created', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence)&&x.result.proposal.candidate.evidence.length===0);"))
                ui.check('kb evidence clear-all sends explicit empty array', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&Array.isArray(x.result.proposal.candidate?.evidence));
                  return !!call && Array.isArray(call.params.candidate.evidence) && call.params.candidate.evidence.length===0
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0;
                })()""")
                ui.click('#settings-kb-review-approve')
                base.wait_for('kb evidence clear approved', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence)&&x.result.item.evidence.length===0).length>=1;"))
                ui.check('kb evidence clear approval leaves no active evidence and still no direct write', """(() => {
                  const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&Array.isArray(x.result.item?.evidence)&&x.result.item.evidence.length===0);
                  return !!call && window.smokeObservations.rpc.filter(x=>x.method==='kb.evidence.add'||x.method==='kb.evidence.remove').length===0
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.item.update').length===""" + str(item_updates_before_review + 1) + """;
                })()""")
                ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke knowledge item external';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
                ui.click('#settings-kb-item-update')
                base.wait_for('evidence scenario restores searchable active title', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.title==='Smoke knowledge item external'&&Array.isArray(x.result.item.evidence)&&x.result.item.evidence.length===0);"))
                ui.js("const c=document.querySelector('#settings-kb-candidate-evidence-enable');if(c&&!c.checked){c.checked=true;c.dispatchEvent(new Event('change',{bubbles:true}));}return true;")
                ui.navigate_panel('#settings-kb-candidate-evidence')
                ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-evidence').scrollIntoView({block:'start'});return true;")
                time.sleep(0.2)
                ui.snapshot(output, 'desktop-dialog-kb-evidence', 1440, 1000, verify=False)
                # The stale pending proposal was rejected to unblock evidence creates.
                # Re-select its durable rejected record for the existing narrow
                # detail checks instead of expecting the old pending selection.
                ui.js("const s=document.querySelector('#settings-kb-review-status-filter');s.value='rejected';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
                base.wait_for('evidence scenario lists rejected external proposal', lambda: ui.js(
                    "return document.querySelector('#settings-kb-review-list').textContent.includes('Smoke review external CAS');"))
                ui.js("const card=[...document.querySelectorAll('#settings-kb-review-list li')].find(li=>li.textContent.includes('Smoke review external CAS'));if(card)card.querySelector('button').click();return !!card;")
                base.wait_for('evidence scenario restores rejected external proposal detail', lambda: ui.js(
                    "return document.querySelector('#settings-kb-review-detail').hidden===false&&document.querySelector('#settings-kb-review-diff').textContent.includes('候选：Smoke KB body external pending.');"))
            else:
                ui.check('old Core without evidence candidate field hides editor and base KB remains usable', """(() => {
                  return document.querySelector('#settings-kb-candidate-evidence').hidden===true
                    && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item')
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create').every(x=>!Object.hasOwn(x.params?.candidate??{},'evidence'));
                })()""")
        else:
            ui.check('old Core hides KB review without disabling base KB', """(() => {
              return document.querySelector('#settings-kb-review-details').hidden===true
                && document.querySelector('#settings-kb-proposal-from-item').hidden===true
                && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item')
                && !window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.list');
            })()""")
        ui.navigate_panel('#settings-kb-review-details')
        ui.js("document.querySelector('#settings-kb-review-details').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-review', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-review-details')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-review-details').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-review', 438, 900, verify=False)
        ui.check('narrow review queue/detail has no horizontal overflow', """(() => {
          const details=document.querySelector('#settings-kb-review-details');
          const viewport=window.innerWidth;
          const contained=[...details.querySelectorAll('p,pre,button,ul,li,input,textarea')].every(node=>{
            const r=node.getBoundingClientRect(); return r.width===0 || (r.left>=-1 && r.right<=viewport+1);
          });
          return details.scrollWidth<=details.clientWidth+1
            && document.documentElement.scrollWidth<=viewport+1 && contained;
        })()""")
        ui.navigate_panel('#settings-kb-review-diff')
        ui.js("document.querySelector('#settings-kb-review-diff').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-review-detail', 438, 900, verify=False)
        ui.check('narrow selected review detail/diff is visible and reachable', """(() => {
          const detail=document.querySelector('#settings-kb-review-detail');
          const diff=document.querySelector('#settings-kb-review-diff');
          const rect=diff.getBoundingClientRect();
          return detail.hidden===false && diff.textContent.includes('候选：Smoke KB body external pending.')
            && rect.top < window.innerHeight && rect.bottom > 0 && rect.left>=-1 && rect.right<=window.innerWidth+1;
        })()""")
        ui.check('narrow evidence candidate editor has no horizontal overflow', """(() => {
          const box=document.querySelector('#settings-kb-candidate-evidence');
          if(!box || box.hidden) return true;
          const viewport=window.innerWidth;
          const contained=[...box.querySelectorAll('p,button,ul,li,input,textarea,select,label')].every(node=>{
            const r=node.getBoundingClientRect(); return r.width===0 || (r.left>=-1 && r.right<=viewport+1);
          });
          return box.scrollWidth<=box.clientWidth+1 && contained && document.documentElement.scrollWidth<=viewport+1;
        })()""")
        ui.navigate_panel('#settings-kb-candidate-evidence')
        ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-evidence').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-evidence', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-tagged', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-tagged', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.navigate_panel('#settings-kb-items')
        ui.js("document.querySelector('#settings-kb-items').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-tagged-list', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-items')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-items').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-tagged-list', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.js("const s=document.querySelector('#settings-kb-item-page-size');s.value='10';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('kb item page size applied', lambda: ui.js(
            "return [...window.smokeObservations.rpc].some(x=>x.method==='kb.item.list'&&x.params.limit===10);"))
        ui.check('kb item page size and boundaries come from response total', """(() => {
          const list=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.list'&&x.result);
          const info=document.querySelector('#settings-kb-item-page-info').textContent;
          return !!list && list.result.total>=1 && list.params.limit===10
            && /1–1/.test(info) && document.querySelector('#settings-kb-item-prev').disabled
            && document.querySelector('#settings-kb-item-next').disabled;
        })()""")
        ui.type('#settings-kb-item-tag-filter', 'smoke-tag')
        ui.click('#settings-kb-item-filter-apply')
        base.wait_for('kb item tag filter applies UUID', lambda: ui.js(
            "return [...window.smokeObservations.rpc].some(x=>x.method==='kb.item.list'&&x.params.tag_ids?.length);"))
        ui.check('kb item tag filter submits the selected tag UUID', """(() => {
          const list=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.list'&&x.result);
          return !!list && JSON.stringify(list.params.tag_ids)===JSON.stringify([""" + json.dumps(tag_id) + """]);
        })()""")
        ui.js("const s=document.querySelector('#settings-kb-item-filter-category');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('kb item category filter applies', lambda: ui.js(
            "return [...window.smokeObservations.rpc].some(x=>x.method==='kb.item.list'&&x.params.category_id);"))
        ui.check('kb item category filter is explicit and keeps the current item usable', """(() => {
          const list=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.list'&&x.result);
          return !!list && list.params.category_id===""" + json.dumps(category_id) + """
            && document.querySelector('#settings-kb-item-detail').hidden===false;
        })()""")
        base.wait_for('kb item filters settled', lambda: ui.js(
            "return document.querySelector('#settings-kb-status').textContent.includes('条目页已读取');"))
        ui.js("document.querySelector('#settings-kb-search-details').open=true;return true;")
        ui.type('#settings-kb-search-query', 'Smoke knowledge')
        ui.type('#settings-kb-search-tag-filter', 'smoke-tag')
        ui.js("const s=document.querySelector('#settings-kb-search-page-size');s.value='10';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.click('#settings-kb-search')
        base.wait_for('kb search results appear', lambda: ui.js(
            "return document.querySelector('#settings-kb-search-results').textContent.includes('Smoke knowledge item');"))
        ui.check('kb search uses UUID tag filter, page size and returns a hit', """(() => {
          const search=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.search'&&x.result);
          return !!search && search.params.scope==='workspace' && search.result.hits.length>0
            && JSON.stringify(search.params.tag_ids)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && search.params.limit===10
            && document.querySelector('#settings-kb-search-page-info').textContent.includes('共 1 条')
            && document.querySelector('#settings-kb-search-prev').disabled
            && document.querySelector('#settings-kb-search-next').disabled
            && !document.querySelector('#settings-panel-kb').textContent.includes('localStorage');
        })()""")
        def graph_create_item(title):
            ui.js("""(() => {
              const set=(id,value)=>{const e=document.querySelector(id);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));}};
              set('#settings-kb-item-title', TITLE);
              set('#settings-kb-item-body', 'Graph body for ' + TITLE);
              set('#settings-kb-item-process', 'Graph process');
              set('#settings-kb-item-structure', 'Graph structure');
              set('#settings-kb-item-relation', 'Graph relation summary');
              set('#settings-kb-item-tags', 'smoke-tag');
              set('#settings-kb-item-labels', '');
              const s=document.querySelector('#settings-kb-item-status');if(s){s.value='active';s.dispatchEvent(new Event('change',{bubbles:true}));}
              const c=document.querySelector('#settings-kb-item-category');if(c){c.value=CATEGORY;c.dispatchEvent(new Event('change',{bubbles:true}));}
              return true;
            })()""".replace('TITLE', json.dumps(title)).replace('CATEGORY', json.dumps(category_id)))
            before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).length;")
            ui.click('#settings-kb-item-create')
            base.wait_for('graph item created ' + title, lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.create'&&x.result).length>" + str(before) + ";"))
            item_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.create'&&x.result)?.result?.item?.id;")
            base.wait_for('graph item listed ' + title, lambda: ui.js(
                "return document.querySelector('#settings-kb-items').textContent.includes(" + json.dumps(title) + ");"))
            return item_id
        def graph_select_item(title):
            base.wait_for('graph item list idle before ' + title, lambda: ui.js(
                "return document.querySelector('#settings-kb-item-create').disabled===false;"))
            before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
            ui.js("""(() => {
              const cards=[...document.querySelectorAll('#settings-kb-items li')];
              const card=cards.find(li=>li.textContent.includes(TITLE));
              const button=card?[...card.querySelectorAll('button')].find(x=>x.textContent==='打开详情'):null;
              if(button)button.click();
              return !!button;
            })()""".replace('TITLE', json.dumps(title)))
            base.wait_for('graph item selected ' + title, lambda: ui.js("""return (() => {
              const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result);
              const get=calls[BEFORE];
              let selected=null;
              try { selected=JSON.parse(document.querySelector('#settings-kb-item-detail-json').textContent); } catch {}
              return calls.length>BEFORE && !!get && !!selected && get.result.item.title===TITLE
                && get.params.scope===document.querySelector('#settings-kb-scope').value
                && selected.id===get.result.item.id && selected.revision===get.result.item.revision
                && document.querySelector('#settings-kb-item-title').value===TITLE;
            })()""".replace('TITLE', json.dumps(title)).replace('BEFORE', str(before))))
        def graph_create_relation(source, target_id, relation_type, direction):
            graph_select_item(source)
            ui.js("""(() => {
              const target=document.querySelector('#settings-kb-relation-to');target.value=TARGET;target.dispatchEvent(new Event('change',{bubbles:true}));
              const type=document.querySelector('#settings-kb-relation-type');type.value=TYPE;type.dispatchEvent(new Event('change',{bubbles:true}));
              const dir=document.querySelector('#settings-kb-relation-direction');dir.value=DIR;dir.dispatchEvent(new Event('change',{bubbles:true}));
              const p=document.querySelector('#settings-kb-relation-process');p.value='Graph relation process';p.dispatchEvent(new Event('input',{bubbles:true}));
              const s=document.querySelector('#settings-kb-relation-structure');s.value='Graph relation structure';s.dispatchEvent(new Event('input',{bubbles:true}));
              return true;
            })()""".replace('TARGET', json.dumps(target_id)).replace('TYPE', json.dumps(relation_type)).replace('DIR', json.dumps(direction)))
            before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'&&x.result).length;")
            ui.click('#settings-kb-relation-create')
            base.wait_for('graph relation created ' + source + ' ' + relation_type, lambda: ui.js(
                "return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'&&x.result).length>" + str(before) + ";"))
            return ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.relation.create'&&x.result)?.result?.relation?.id;")
        graph_root_id = graph_create_item('Graph root')
        graph_child_id = graph_create_item('Graph child')
        graph_grand_id = graph_create_item('Graph grand')
        graph_root_child_relation = graph_create_relation('Graph root', graph_child_id, 'causal', 'forward')
        graph_create_relation('Graph child', graph_grand_id, 'causal', 'forward')
        graph_child_root_relation = graph_create_relation('Graph child', graph_root_id, 'association', 'bidirectional')
        graph_grand_root_relation = graph_create_relation('Graph grand', graph_root_id, 'association', 'forward')
        graph_create_relation('Graph grand', graph_child_id, 'association', 'reverse')
        incident_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
        incident_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
        graph_select_item('Graph root')
        base.wait_for('incident root rows rendered', lambda: ui.js(
            "return document.querySelector('#settings-kb-relations').children.length===3;"))
        incident_item_get_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
        incident_relation_list_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
        ui.check('kb incident list maps all three direct item.get relations and no extra RPC', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const byId=Object.fromEntries(rows.map(row=>[row.getAttribute('data-relation-id'),row]));
          const outgoing=byId[""" + json.dumps(graph_root_child_relation) + """];
          const bidirectional=byId[""" + json.dumps(graph_child_root_relation) + """];
          const incoming=byId[""" + json.dumps(graph_grand_root_relation) + """];
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.id===""" + json.dumps(graph_root_id) + """)?.result?.item;
          const expectedOrder=(get?.relations||[]).map(r=>r.id);
          return rows.length===3 && !!outgoing && !!bidirectional && !!incoming
            && JSON.stringify(rows.map(row=>row.getAttribute('data-relation-id')))===JSON.stringify(expectedOrder)
            && outgoing.getAttribute('data-stored-from')===""" + json.dumps(graph_root_id) + """
            && outgoing.getAttribute('data-stored-to')===""" + json.dumps(graph_child_id) + """
            && outgoing.getAttribute('data-direction')==='forward'
            && outgoing.getAttribute('data-storage-role')==='outgoing'
            && outgoing.getAttribute('data-logical-role')==='outgoing'
            && outgoing.getAttribute('data-other-item-id')===""" + json.dumps(graph_child_id) + """
            && bidirectional.getAttribute('data-stored-from')===""" + json.dumps(graph_child_id) + """
            && bidirectional.getAttribute('data-stored-to')===""" + json.dumps(graph_root_id) + """
            && bidirectional.getAttribute('data-direction')==='bidirectional'
            && bidirectional.getAttribute('data-storage-role')==='incoming'
            && bidirectional.getAttribute('data-logical-role')==='bidirectional'
            && bidirectional.getAttribute('data-other-item-id')===""" + json.dumps(graph_child_id) + """
            && incoming.getAttribute('data-stored-from')===""" + json.dumps(graph_grand_id) + """
            && incoming.getAttribute('data-stored-to')===""" + json.dumps(graph_root_id) + """
            && incoming.getAttribute('data-direction')==='forward'
            && incoming.getAttribute('data-storage-role')==='incoming'
            && incoming.getAttribute('data-logical-role')==='incoming'
            && incoming.getAttribute('data-other-item-id')===""" + json.dumps(graph_grand_id) + """
            && inc.getAttribute('data-incident-source')==='kb.item.get'
            && inc.getAttribute('data-incident-returned')==='3'
            && inc.getAttribute('data-incident-complete')==='snapshot'
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('3 条关系')
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('存储：出边 1 · 入边 2')
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('逻辑：出边 1 · 入边 1 · 双向 1')
            && document.querySelector('#settings-kb-relations').textContent.includes('grand')
            && document.querySelector('#settings-kb-relations').textContent.includes('→');
        })()""")
        ui.check('incident projection added no item.get or relation.list RPC', str(incident_item_get_after) + "===" + str(incident_item_get_before) + "+1 && " + str(incident_relation_list_after) + "===" + str(incident_relation_list_before))
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-incidents', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-incidents', 438, 900, verify=False)
        ui.check('narrow incident list has no horizontal overflow', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return document.documentElement.scrollWidth<=window.innerWidth+1
            && inc.scrollWidth<=inc.clientWidth+1
            && document.querySelector('#settings-kb-relations').children.length===3;
        })()""")
        incident_paged_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        incident_paged_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
        incident_paged_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
        ui.click('#settings-kb-incident-read')
        base.wait_for('incident paged rows rendered', lambda: ui.js(
            "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.relation.query' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===3;"))
        ui.check('incident pager sends exactly one explicit query with scope/item/offset/limit and shows exact total/roles', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const byId=Object.fromEntries(rows.map(row=>[row.getAttribute('data-relation-id'),row]));
          const outgoing=byId[""" + json.dumps(graph_root_child_relation) + """];
          const bidirectional=byId[""" + json.dumps(graph_child_root_relation) + """];
          const incoming=byId[""" + json.dumps(graph_grand_root_relation) + """];
          const queries=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result);
          const q=queries.at(-1);
          const expectedOrder=(q?.result?.relations||[]).map(r=>r.id);
          return !!q && rows.length===3 && !!outgoing && !!bidirectional && !!incoming
            && JSON.stringify(rows.map(row=>row.getAttribute('data-relation-id')))===JSON.stringify(expectedOrder)
            && q.result.scope===document.querySelector('#settings-kb-scope').value
            && q.result.item_id===""" + json.dumps(graph_root_id) + """
            && q.result.total===3 && q.result.offset===0 && q.result.limit===50
            && q.result.relations.length===3
            && q.result.relations.every(r=>typeof r.created_at==='string' && typeof r.id==='string')
            && outgoing.getAttribute('data-logical-role')==='outgoing'
            && bidirectional.getAttribute('data-logical-role')==='bidirectional'
            && incoming.getAttribute('data-logical-role')==='incoming'
            && outgoing.getAttribute('data-storage-role')==='outgoing'
            && bidirectional.getAttribute('data-storage-role')==='incoming'
            && incoming.getAttribute('data-storage-role')==='incoming'
            && !!q && Object.keys(q.params).sort().join(',')==='direction,item_id,limit,offset,relation_type,scope'
            && q.params.direction==='all' && q.params.relation_type===null
            && q.result.consistency==='scope_revision' && typeof q.result.snapshot==='string'
            && q.params.scope===document.querySelector('#settings-kb-scope').value
            && q.params.item_id===""" + json.dumps(graph_root_id) + """
            && q.params.offset===0 && q.params.limit===50
            && inc.getAttribute('data-incident-mode')==='paged'
            && inc.getAttribute('data-incident-source')==='kb.relation.query'
            && inc.getAttribute('data-incident-returned')==='3'
            && inc.getAttribute('data-incident-total')==='3'
            && inc.getAttribute('data-incident-offset')==='0'
            && inc.getAttribute('data-incident-limit')==='50'
            && inc.getAttribute('data-incident-complete')==='paged'
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('1–3 / 共 3 条')
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('第 1/1 页')
            && document.querySelector('#settings-kb-incident-summary').textContent.includes('当前筛选共 3 条关系')
            && document.querySelector('#settings-kb-incident-refresh').disabled===false
            && document.querySelector('#settings-kb-incident-return').disabled===false
            && document.querySelector('#settings-kb-incident-read').disabled===true
            && document.querySelector('#settings-kb-incident-prev').disabled===true
            && document.querySelector('#settings-kb-incident-next').disabled===true
            && document.querySelector('#settings-kb-incident-page-size').value==='50';
        })()""")
        incident_paged_query_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        incident_paged_item_get_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
        incident_paged_relation_list_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
        ui.check('incident pager added exactly one query and no item.get or relation.list RPC', str(incident_paged_query_after) + "===" + str(incident_paged_query_before) + "+1 && " + str(incident_paged_item_get_after) + "===" + str(incident_paged_item_get_before) + " && " + str(incident_paged_relation_list_after) + "===" + str(incident_paged_relation_list_before))
        ui.check('narrow paged incident list has no horizontal overflow', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return document.documentElement.scrollWidth<=window.innerWidth+1
            && inc.scrollWidth<=inc.clientWidth+1
            && document.querySelector('#settings-kb-relations').children.length===3
            && document.querySelector('#settings-kb-incident-pager').scrollWidth<=document.querySelector('#settings-kb-incident-pager').clientWidth+1;
        })()""")
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-incidents-paged', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-incidents-paged', 1440, 1000, verify=False)
        incident_return_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        ui.click('#settings-kb-incident-return')
        base.wait_for('incident snapshot restored after pager', lambda: ui.js(
            "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.item.get' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===3;"))
        incident_return_query_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        ui.check('returning to snapshot does not call kb.relation.query', str(incident_return_query_before) + "===" + str(incident_return_query_after))
        ui.js("const s=document.querySelector('#settings-kb-item-page-size');s.value='50';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('pager item list idle after page size 50', lambda: ui.js(
            "return document.querySelector('#settings-kb-item-create').disabled===false;"))
        # >200 and 1e6 boundary remain Rust/controller-only; this browser path is 21 rows with 20/1 pages.
        pager_root_id = graph_create_item('Pager root')
        pager_target_ids = [graph_create_item('Pager target 1'), graph_create_item('Pager target 2'),
            graph_create_item('Pager target 3'), graph_create_item('Pager target 4'),
            graph_create_item('Pager target 5'), graph_create_item('Pager target 6'),
            graph_create_item('Pager target 7')]
        for pager_target in pager_target_ids:
            for pager_direction in ('forward', 'reverse', 'bidirectional'):
                graph_create_relation('Pager root', pager_target, 'association', pager_direction)
        graph_select_item('Pager root')
        base.wait_for('pager root snapshot has 21 rows', lambda: ui.js(
            "return document.querySelector('#settings-kb-relations').children.length===21;"))
        pager_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        pager_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
        pager_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
        ui.check('pager root snapshot has 21 rows and page-size change stays snapshot with zero query', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return inc.getAttribute('data-incident-mode')==='snapshot'
            && inc.getAttribute('data-incident-source')==='kb.item.get'
            && inc.getAttribute('data-incident-returned')==='21'
            && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length===""" + str(pager_query_before) + """;
        })()""")
        ui.js("const s=document.querySelector('#settings-kb-incident-page-size');s.value='20';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.check('pager snapshot page-size change issues no query and keeps 21 rows', """(() => {
          return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.item.get'
            && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length===""" + str(pager_query_before) + """;
        })()""")
        ui.click('#settings-kb-incident-read')
        base.wait_for('pager page1 rendered', lambda: ui.js(
            "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.relation.query' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20;"))
        pager_query_after_page1 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        ui.check('pager page1 has 20 rows, total21, offset0, limit20 and q.result order', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          const expected=(q?.result?.relations||[]).map(r=>r.id);
          return !!q && rows.length===20 && q.result.total===21 && q.result.offset===0 && q.result.limit===20
            && q.result.relations.length===20
            && q.result.scope===document.querySelector('#settings-kb-scope').value
            && q.result.item_id===""" + json.dumps(pager_root_id) + """
            && JSON.stringify(rows.map(row=>row.getAttribute('data-relation-id')))===JSON.stringify(expected)
            && inc.getAttribute('data-incident-returned')==='20'
            && inc.getAttribute('data-incident-total')==='21'
            && inc.getAttribute('data-incident-offset')==='0'
            && inc.getAttribute('data-incident-limit')==='20'
            && inc.getAttribute('data-incident-complete')==='paged'
            && document.querySelector('#settings-kb-incident-next').disabled===false
            && document.querySelector('#settings-kb-incident-prev').disabled===true
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('1–20');
        })()""")
        ui.check('pager page1 added no item.get or relation.list RPC', str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(pager_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(pager_relation_list_before))
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-pager-incidents', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.check('narrow pager page1 has no horizontal overflow', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          return document.documentElement.scrollWidth<=window.innerWidth+1
            && inc.scrollWidth<=inc.clientWidth+1
            && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20;
        })()""")
        ui.snapshot(output, 'narrow-dialog-kb-pager-incidents', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.click('#settings-kb-incident-next')
        base.wait_for('pager page2 rendered', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===1;"))
        pager_query_after_page2 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        ui.check('pager page2 has one row, total21, offset20, limit20, next disabled/prev enabled and direct q.result row', """(() => {
          const inc=document.querySelector('#settings-kb-incidents');
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          const rel=q?.result?.relations?.[0];
          return !!q && !!rel && rows.length===1
            && q.result.total===21 && q.result.offset===20 && q.result.limit===20
            && q.result.relations.length===1
            && q.params.snapshot===q.result.snapshot
            && q.params.snapshot===window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result&&x.params.item_id===q.params.item_id&&x.params.offset===0).at(-1).result.snapshot
            && q.result.scope===document.querySelector('#settings-kb-scope').value
            && q.result.item_id===""" + json.dumps(pager_root_id) + """
            && rows[0].getAttribute('data-relation-id')===rel.id
            && rows[0].getAttribute('data-stored-from')===rel.from_item_id
            && rows[0].getAttribute('data-stored-to')===rel.to_item_id
            && rows[0].getAttribute('data-direction')===rel.direction
            && inc.getAttribute('data-incident-returned')==='1'
            && inc.getAttribute('data-incident-total')==='21'
            && inc.getAttribute('data-incident-offset')==='20'
            && inc.getAttribute('data-incident-limit')==='20'
            && document.querySelector('#settings-kb-incident-next').disabled===true
            && document.querySelector('#settings-kb-incident-prev').disabled===false
            && document.querySelector('#settings-kb-incident-page-info').textContent.includes('第 2/2 页');
        })()""")
        ui.check('pager page1/page2 added exactly two incident queries and no item.get or relation.list', str(pager_query_after_page2) + "===" + str(pager_query_before) + "+2 && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(pager_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(pager_relation_list_before))
        pager_return_query_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        ui.click('#settings-kb-incident-return')
        base.wait_for('pager snapshot restored with 21 rows', lambda: ui.js(
            "return document.querySelector('#settings-kb-incidents').getAttribute('data-incident-source')==='kb.item.get' && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21;"))
        pager_return_query_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).length;")
        ui.check('pager return restores 21 snapshot rows with zero additional incident query', str(pager_return_query_before) + "===" + str(pager_return_query_after))
        filter_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query').length;")
        ui.select('#settings-kb-incident-type', 'association')
        ui.select('#settings-kb-incident-direction', 'incoming')
        ui.check('relation filters clear old rows and wait for explicit query', "document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===0 && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query').length===" + str(filter_calls_before))
        ui.click('#settings-kb-incident-read')
        base.wait_for('filtered logical incoming relations', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===14;"))
        ui.check('relation filter includes reverse and bidirectional edges with exact total', """(() => {
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          const rows=[...document.querySelectorAll('#settings-kb-relations > li[data-relation-id]')];
          return q.params.relation_type==='association' && q.params.direction==='incoming'
            && !Object.hasOwn(q.params,'snapshot') && q.result.total===14 && rows.length===14
            && q.result.relations.every(r=>r.relation_type==='association'&&r.direction!=='forward')
            && rows.filter(r=>r.dataset.logicalRole==='incoming').length===7
            && rows.filter(r=>r.dataset.logicalRole==='bidirectional').length===7;
        })()""")
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-incidents')
        ui.js("document.querySelector('#settings-kb-incidents').scrollIntoView({block:'start'});return true;")
        ui.check('relation filter controls fit narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-kb-incident-filters').scrollWidth<=document.querySelector('#settings-kb-incident-filters').clientWidth+1")
        ui.snapshot(output, 'narrow-dialog-kb-relation-query', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.select('#settings-kb-incident-type', '')
        ui.select('#settings-kb-incident-direction', 'all')
        ui.click('#settings-kb-incident-read')
        base.wait_for('unfiltered page ready before peer write', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20&&!document.querySelector('#settings-kb-incident-next').disabled;"))
        query_primary = ui.driver.current_window_handle
        query_handles = set(ui.driver.window_handles)
        ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
        base.wait_for('relation query peer tab created', lambda: len(set(ui.driver.window_handles)-query_handles) == 1)
        query_peer = next(iter(set(ui.driver.window_handles)-query_handles))
        ui.driver.switch_to_window(query_peer)
        base.wait_for('relation query peer authenticated', lambda: ui.js(
            "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
        observe(ui)
        ui.open_workspace_settings(js=True)
        ui.click('#settings-tab-kb')
        base.wait_for('relation query peer KB ready', lambda: ui.js(
            "return document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-category-create').disabled;"))
        ui.type('#settings-kb-category-name', 'Relation query revision marker')
        ui.click('#settings-kb-category-create')
        base.wait_for('relation query peer write committed', lambda: ui.js(
            "return document.querySelector('#settings-kb-categories').textContent.includes('Relation query revision marker');"))
        ui.driver.close()
        ui.driver.switch_to_window(query_primary)
        ui.click('#settings-kb-incident-next')
        base.wait_for('stale relation page rejected', lambda: ui.js(
            "return document.querySelector('#settings-kb-incident-page-status').textContent.includes('资料库已变化');"))
        ui.check('peer write clears stale relations and disables navigation', "document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===0&&document.querySelector('#settings-kb-incident-next').disabled&&document.querySelector('#settings-kb-incident-prev').disabled")
        ui.click('#settings-kb-incident-refresh')
        base.wait_for('relation query explicitly restarted after peer write', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===20;"))
        ui.check('relation query refresh restarts first page without old snapshot', """(() => {
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.query'&&x.result).at(-1);
          return q.params.offset===0 && !Object.hasOwn(q.params,'snapshot') && q.result.total===21;
        })()""")
        ui.click('#settings-kb-incident-return')
        base.wait_for('relation query returns to item snapshot', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21;"))
        history_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query').length;")
        ui.check('retained revision controls start on the twenty-row detail snapshot without a query', "document.querySelectorAll('#settings-kb-confidence-rows > li').length===20&&document.querySelector('#settings-kb-confidence-history').getAttribute('data-history-source')==='kb.item.get'&&" + str(history_calls_before) + "===0")
        ui.click('#settings-kb-revision-read')
        base.wait_for('retained revision first page', lambda: ui.js(
            "return document.querySelector('#settings-kb-confidence-history').getAttribute('data-history-source')==='kb.revision.query'&&document.querySelectorAll('#settings-kb-confidence-rows > li').length===20&&!document.querySelector('#settings-kb-revision-next').disabled;"))
        history_total = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query'&&x.result).at(-1).result.total;")
        base.require(20 < history_total < 40, 'real relation edits must produce more than twenty retained revisions')
        ui.check('retained history exposes range, exact total and confidence metadata without historical bodies', """(() => {
          const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query'&&x.result).at(-1);
          const rows=[...document.querySelectorAll('#settings-kb-confidence-rows > li')];
          return q.params.offset===0&&!Object.hasOwn(q.params,'expected_item_revision')
            &&q.result.projection==='revision_metadata'&&q.result.consistency==='item_revision'
            &&q.result.retention.complete_from_creation===true&&q.result.retention.oldest_seq===1
            &&q.result.retention.newest_seq===q.result.item_revision&&q.result.total===q.result.item_revision
            &&q.result.revisions.every(r=>!Object.hasOwn(r,'changed'))
            &&JSON.stringify(rows.map(r=>Number(r.dataset.revSeq)))===JSON.stringify(q.result.revisions.map(r=>r.seq).sort((a,b)=>a-b))
            &&document.querySelector('#settings-kb-revision-page-info').textContent.includes('当前保留 '+q.result.total+' 条')
            &&document.querySelector('#settings-kb-confidence-summary').textContent.includes('仅汇总本页');
        })()""")
        ui.click('#settings-kb-revision-next')
        base.wait_for('retained revision second page', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-confidence-rows > li').length===" + str(history_total-20) + ";"))
        ui.check('retained history continuation binds the same item version and exposes the oldest revisions', """(() => {
          const queries=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query'&&x.result);
          const first=queries.at(-2),next=queries.at(-1);
          return next.params.offset===20&&next.params.expected_item_revision===first.result.item_revision
            &&next.result.revisions.at(-1).seq===1&&next.result.total===first.result.total
            &&document.querySelector('#settings-kb-revision-next').disabled
            &&!document.querySelector('#settings-kb-revision-prev').disabled;
        })()""")
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-confidence-history')
        ui.js("document.querySelector('#settings-kb-confidence-history').scrollIntoView({block:'start'});return true;")
        ui.check('retained history page fits the measured narrow viewport', "document.documentElement.scrollWidth<=window.innerWidth+1&&document.querySelector('#settings-kb-revision-pager').scrollWidth<=document.querySelector('#settings-kb-revision-pager').clientWidth+1")
        ui.snapshot(output, 'narrow-dialog-kb-retained-history', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        ui.click('#settings-kb-confidence-rows > li[data-rev-seq="1"] [data-revision-detail-id]')
        base.wait_for('creation saved revision detail', lambda: ui.js(
            "return document.querySelector('#settings-kb-revision-detail-summary').textContent.includes('版本 1')&&!document.querySelector('#settings-kb-revision-detail-reload').disabled;"))
        ui.check('creation revision does not reconstruct missing historical body from the current item', """(() => {
          const detail=window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.get'&&x.result).at(-1).result;
          return detail.revision.seq===1&&detail.revision.change_summary==='item.created'
            &&!Object.hasOwn(detail.changes.value,'body')
            &&document.querySelector('#settings-kb-revision-detail-summary').textContent.includes('缺失字段不代表当时为空');
        })()""")
        ui.click('#settings-kb-revision-return')
        ui.check('history page change clears saved detail', "document.querySelector('#settings-kb-revision-detail').hidden&&document.querySelector('#settings-kb-revision-detail-changes').textContent===''")
        ui.check('retained history return restores the original snapshot without another query', "document.querySelectorAll('#settings-kb-confidence-rows > li').length===20&&document.querySelector('#settings-kb-confidence-history').getAttribute('data-history-source')==='kb.item.get'&&window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.query').length===" + str(history_calls_before+2))
        # Audit metadata is independent: only an advertised kb.audit.list may show
        # the section, and even then it stays behind explicit Read/Refresh/Prev/Next.
        audit_capable = ui.js("return (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]).includes('kb.audit.list');")
        audit_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
        if not audit_capable:
            ui.js("document.querySelector('#settings-kb-audit-read')?.click();return true;")
            time.sleep(0.15)
            ui.check('kb audit hidden without capability and sends zero RPC even on a hidden click', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              return !!sec && sec.hidden===true
                && !document.querySelector('#settings-tab-kb-audit')
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length===0;
            })()""")
            report['kb_audit'] = 'capability not advertised; section hidden and zero audit RPC checked'
        else:
            ui.check('kb audit starts idle with zero automatic queries', str(audit_calls_before) + "===0 && document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='idle'")
            ui.check('kb audit capability exposes the independent section without a tab', """(() => {
              const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
              const sec=document.querySelector('#settings-kb-audit-details');
              return caps.includes('kb.audit.list') && !!sec && sec.hidden===false
                && !document.querySelector('#settings-tab-kb-audit')
                && document.querySelector('#settings-kb-audit-page-size').value==='20';
            })()""")
            audit_item_get_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")
            audit_relation_list_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")
            ui.js("""(() => {
              const set=(selector,value)=>{const e=document.querySelector(selector);if(!e)return;e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};
              document.querySelector('#settings-kb-audit-details').open=true;
              set('#settings-kb-audit-item-id', PAGER_ROOT);
              set('#settings-kb-audit-action', 'relation.create');
              set('#settings-kb-audit-page-size', '20');
              return true;
            })()""".replace('PAGER_ROOT', json.dumps(pager_root_id)))
            time.sleep(0.2)
            audit_calls_after_filters = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
            ui.check('kb audit filter edits issue no query and stay idle', str(audit_calls_after_filters) + "===" + str(audit_calls_before) + " && document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='idle'")
            ui.navigate_panel('#settings-kb-audit-details')
            ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-kb-audit-filters', 1440, 1000, verify=False)
            ui.click('#settings-kb-audit-read')
            base.wait_for('kb audit page1 rendered', lambda: ui.js(
                "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='paged' && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===20;"))
            ui.check('kb audit page1 uses explicit Pager root/item action/limit and matches observed RPC row order', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
              const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
              const audits=q?.result?.audits||[];
              const keys=o=>Object.keys(o).sort().join(',');
              return !!q && rows.length===20
                && keys(q.params)==='action,item_id,limit,offset,scope'
                && q.params.scope===document.querySelector('#settings-kb-scope').value
                && q.params.item_id===PAGER_ROOT
                && q.params.action==='relation.create'
                && q.params.offset===0 && q.params.limit===20
                && keys(q.result)==='audits,limit,offset,scope,total'
                && q.result.scope===document.querySelector('#settings-kb-scope').value
                && q.result.total===21 && q.result.offset===0 && q.result.limit===20
                && q.result.audits.length===20
                && audits.every(r=>keys(r)==='action,actor,created_at,id,item_id,operation_id')
                && audits.every(r=>r.item_id===PAGER_ROOT && r.action==='relation.create')
                && audits.every((row,index)=>index===0
                    || audits[index-1].created_at>row.created_at
                    || (audits[index-1].created_at===row.created_at && audits[index-1].id>row.id))
                && document.querySelectorAll('#settings-kb-relations > li[data-relation-id]').length===21
                && JSON.stringify(rows.map(r=>r.getAttribute('data-audit-id')))===JSON.stringify(audits.map(r=>r.id))
                && rows.every((row,index)=>row.getAttribute('data-audit-action')===audits[index].action
                    && row.getAttribute('data-audit-created-at')===audits[index].created_at
                    && (audits[index].operation_id===null ? !row.hasAttribute('data-audit-operation-id') : row.getAttribute('data-audit-operation-id')===audits[index].operation_id)
                    && (audits[index].item_id===null ? !row.hasAttribute('data-audit-item-id') : row.getAttribute('data-audit-item-id')===audits[index].item_id))
                && sec.getAttribute('data-audit-mode')==='paged'
                && sec.getAttribute('data-audit-source')==='kb.audit.list'
                && sec.getAttribute('data-audit-returned')==='20'
                && sec.getAttribute('data-audit-total')==='21'
                && sec.getAttribute('data-audit-offset')==='0'
                && sec.getAttribute('data-audit-limit')==='20'
                && sec.getAttribute('data-audit-complete')==='paged'
                && sec.getAttribute('data-audit-filter-item-id')===PAGER_ROOT
                && sec.getAttribute('data-audit-filter-action')==='relation.create'
                && document.querySelector('#settings-kb-audit-refresh').disabled===false
                && document.querySelector('#settings-kb-audit-prev').disabled===true
                && document.querySelector('#settings-kb-audit-next').disabled===false
                && document.querySelector('#settings-kb-audit-page-info').textContent.includes('1–20 / 共 21 条')
                && document.querySelector('#settings-kb-audit-page-info').textContent.includes('第 1/2 页')
                && document.querySelector('#settings-kb-audit-summary').textContent.includes('审计来源 kb.audit.list')
                && !/result_json|digest|SECRET|scope_id/.test(document.querySelector('#settings-kb-audits').textContent)
                && !document.querySelector('#settings-kb-audits').querySelector('script,img,iframe,object,embed');
            })()""".replace('PAGER_ROOT', json.dumps(pager_root_id)))
            audit_calls_page1 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
            ui.check('kb audit page1 added exactly one query and no item.get/relation.list RPC', str(audit_calls_page1) + "===1 && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(audit_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(audit_relation_list_before))
            ui.driver.set_window_rect(width=438, height=900)
            ui.navigate_panel('#settings-kb-audit-details')
            ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.check('narrow audit page1 has no horizontal overflow', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              return document.documentElement.scrollWidth<=window.innerWidth+1
                && sec.scrollWidth<=sec.clientWidth+1
                && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===20;
            })()""")
            ui.snapshot(output, 'narrow-dialog-kb-audit-paged', 438, 900, verify=False)
            ui.driver.set_window_rect(width=1440, height=1000)
            time.sleep(0.2)
            ui.click('#settings-kb-audit-next')
            base.wait_for('kb audit page2 rendered', lambda: ui.js(
                "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-offset')==='20' && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===1;"))
            ui.check('kb audit page2 uses the same filters, shows one row and matches the observed RPC', """(() => {
              const sec=document.querySelector('#settings-kb-audit-details');
              const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
              const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
              const audits=q?.result?.audits||[];
              const keys=o=>Object.keys(o).sort().join(',');
              return !!q && rows.length===1 && audits.length===1
                && keys(q.params)==='action,item_id,limit,offset,scope'
                && q.params.scope===document.querySelector('#settings-kb-scope').value
                && q.params.item_id===PAGER_ROOT && q.params.action==='relation.create'
                && q.params.offset===20 && q.params.limit===20
                && keys(q.result)==='audits,limit,offset,scope,total'
                && q.result.scope===document.querySelector('#settings-kb-scope').value
                && q.result.total===21 && q.result.offset===20 && q.result.limit===20
                && rows[0].getAttribute('data-audit-id')===audits[0].id
                && rows[0].getAttribute('data-audit-action')===audits[0].action
                && sec.getAttribute('data-audit-returned')==='1'
                && sec.getAttribute('data-audit-total')==='21'
                && sec.getAttribute('data-audit-offset')==='20'
                && sec.getAttribute('data-audit-limit')==='20'
                && sec.getAttribute('data-audit-filter-item-id')===PAGER_ROOT
                && sec.getAttribute('data-audit-filter-action')==='relation.create'
                && document.querySelector('#settings-kb-audit-next').disabled===true
                && document.querySelector('#settings-kb-audit-prev').disabled===false
                && document.querySelector('#settings-kb-audit-page-info').textContent.includes('第 2/2 页')
                && !/result_json|digest|SECRET|scope_id/.test(document.querySelector('#settings-kb-audits').textContent)
                && !rows[0].textContent.includes('打开审核记录')
                && !document.querySelector('#settings-kb-audits').querySelector('script,img,iframe,object,embed');
            })()""".replace('PAGER_ROOT', json.dumps(pager_root_id)))
            audit_calls_page2 = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
            ui.check('kb audit page1/page2 added exactly two queries and no item.get/relation.list RPC', str(audit_calls_page2) + "===2 && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result).length;")) + "===" + str(audit_item_get_before) + " && " + str(ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.list'&&x.result).length;")) + "===" + str(audit_relation_list_before))
            ui.navigate_panel('#settings-kb-audit-details')
            ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-kb-audit-paged', 1440, 1000, verify=False)
            ui.js("""(() => {
              const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('change',{bubbles:true}));}};
              set('#settings-kb-audit-item-id', '');
              set('#settings-kb-audit-action', '');
              set('#settings-kb-audit-page-size', '20');
              const sec=document.querySelector('#settings-kb-audit-details');if(sec)sec.open=false;
              return true;
            })()""")
            ui.check('kb audit filter reset keeps the selected tab without an extra query', """(() => {
              return document.querySelector('#settings-kb-audit-details').dataset.tabActive==='true'
                && document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length===0
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length===AFTER;
            })()""".replace('AFTER', str(audit_calls_page2)))
            if 'kb.audit.actor_filter' in caps_now and 'kb.audit.list' in caps_now:
                # Discover the real actor from a real proposal.create audit row.
                # Browser RPC uses the current client identity (a UUID here), not
                # the synthetic 'operator' subject used by service unit fixtures.
                ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', '');
                  set('#settings-kb-audit-action', 'proposal.create');
                  const sec=document.querySelector('#settings-kb-audit-details');if(sec)sec.open=true;
                  return true;
                })()""")
                ui.click('#settings-kb-audit-read')
                base.wait_for('proposal actor source rows rendered', lambda: ui.js(
                    "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-filter-action')==='proposal.create'"
                    "&&document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length>0;"))
                audit_actor = ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1)?.result?.audits?.[0]?.actor||'';")
                base.require(isinstance(audit_actor, str) and 0 < len(audit_actor),
                             'a real proposal.create audit row must expose its nonempty actor')
                ui.js("window.__smokeKbAuditActor=" + json.dumps(audit_actor) + ";return true;")
                ui.check('proposal actor source comes from the observed real audit row', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const row=q?.result?.audits?.[0];
                  return !!q && q.params.action==='proposal.create' && !Object.hasOwn(q.params,'actor')
                    && !!row && row.action==='proposal.create' && row.actor===window.__smokeKbAuditActor;
                })()""")
                ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', window.__smokeKbAuditActor);
                  set('#settings-kb-audit-item-id', '');
                  set('#settings-kb-audit-action', '');
                  const sec=document.querySelector('#settings-kb-audit-details');if(sec)sec.open=true;
                  return true;
                })()""")
                actor_explicit_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
                ui.check('actor filter field is visible only with list plus actor_filter', """(() => {
                  const field=document.querySelector('#settings-kb-audit-actor-field');
                  return !!field && field.hidden===false
                    && document.querySelector('#settings-kb-audit-details').hidden===false
                    && !!document.querySelector('#settings-kb-audit-actor');
                })()""")
                ui.click('#settings-kb-audit-read')
                base.wait_for('explicit observed actor page rendered', lambda: ui.js(
                    "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='paged'"
                    "&&document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-filter-actor')===window.__smokeKbAuditActor"
                    "&&document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length>0;"))
                actor_explicit = ui.js("""return (() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  const keys=o=>Object.keys(o||{}).sort().join(',');
                  return {requested:q?.params?.actor||null, params:keys(q?.params), rowCount:rows.length,
                    observed:q?.result?.audits||[], allEqual:(q?.result?.audits||[]).every(r=>r.actor===window.__smokeKbAuditActor),
                    domAllEqual:rows.length>0&&rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor),
                    summary:document.querySelector('#settings-kb-audit-summary').textContent};
                })()""")
                ui.check('explicit observed actor request is exact and every row equals it', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.params.actor===window.__smokeKbAuditActor
                    && Object.keys(q.params).sort().join(',')==='actor,limit,offset,scope'
                    && q.result.audits.length>0
                    && q.result.audits.every(r=>r.actor===window.__smokeKbAuditActor)
                    && rows.length>0 && rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor)
                    && document.querySelector('#settings-kb-audit-summary').textContent.includes('actor='+window.__smokeKbAuditActor);
                })()""")
                ui.snapshot(output, 'desktop-dialog-kb-audit-actor', 1440, 1000, verify=False)
                ui.driver.set_window_rect(width=438, height=900)
                ui.navigate_panel('#settings-kb-audit-details')
                ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
                time.sleep(0.2)
                ui.check('narrow observed actor filter page stays contained', """(() => {
                  const sec=document.querySelector('#settings-kb-audit-details');
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return window.innerWidth<=500 && sec.scrollWidth<=sec.clientWidth+1
                    && document.documentElement.scrollWidth<=window.innerWidth+1
                    && rows.length>0 && rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor);
                })()""")
                ui.snapshot(output, 'narrow-dialog-kb-audit-actor', 438, 900, verify=False)
                ui.driver.set_window_rect(width=1440, height=1000)
                time.sleep(0.2)
                ui.js("""(() => {
                  const e=document.querySelector('#settings-kb-audit-actor');
                  e.value='t39-unknown-actor';e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));
                  return true;
                })()""")
                ui.click('#settings-kb-audit-read')
                base.wait_for('unknown actor empty page rendered', lambda: ui.js(
                    "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-total')==='0'"
                    "&&document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-filter-actor')==='t39-unknown-actor';"))
                actor_unknown = ui.js("""return (() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return {requested:q?.params?.actor||null, rowCount:rows.length, total:q?.result?.total,
                    empty:rows.length===0 && q?.result?.audits?.length===0};
                })()""")
                ui.check('unknown actor stays an exact empty page with no local fallback', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.params.actor==='t39-unknown-actor' && q.result.total===0
                    && rows.length===0 && q.result.audits.length===0;
                })()""")
                ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', window.__smokeKbAuditActor);
                  set('#settings-kb-audit-action', 'proposal.create');
                  return true;
                })()""")
                ui.click('#settings-kb-audit-read')
                base.wait_for('observed actor proposal.create audit combination rendered', lambda: ui.js(
                    "return document.querySelector('#settings-kb-audit-details').getAttribute('data-audit-mode')==='paged'"
                    "&&document.querySelectorAll('#settings-kb-audits > li[data-audit-id]').length>0;"))
                actor_combination = ui.js("""return (() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return {action:q?.params?.action||null, actor:q?.params?.actor||null, rowCount:rows.length,
                    allAction:(q?.result?.audits||[]).every(r=>r.action==='proposal.create'),
                    allActor:(q?.result?.audits||[]).every(r=>r.actor===window.__smokeKbAuditActor),
                    domAll:(rows.length>0&&rows.every(r=>r.getAttribute('data-audit-action')==='proposal.create'
                      &&r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor))};
                })()""")
                ui.check('actor plus proposal.create combination filters both dimensions', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result).at(-1);
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.params.actor===window.__smokeKbAuditActor && q.params.action==='proposal.create'
                    && q.result.audits.length>0 && q.result.audits.every(r=>r.actor===window.__smokeKbAuditActor&&r.action==='proposal.create')
                    && rows.length>0 && rows.every(r=>r.getAttribute('data-audit-actor')===window.__smokeKbAuditActor
                      &&r.getAttribute('data-audit-action')==='proposal.create');
                })()""")
                report['kb_audit_actor_filter'] = {
                    'capability':'kb.audit.actor_filter',
                    'explicit':actor_explicit, 'unknown':actor_unknown,
                    'combination':actor_combination,
                    'actor_source':'first row of the explicit unfiltered proposal.create list',
                    'rpc_derived':True,
                }
                ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(e){e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));}};
                  set('#settings-kb-audit-actor', '');
                  set('#settings-kb-audit-action', '');
                  document.querySelector('#settings-kb-audit-details').open=false;
                  return true;
                })()""")
            if 'kb.audit.get' in caps_now:
                audit_detail_unsupported_get_calls = ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get').length;")
                ui.js("""(() => {
                  const action=document.querySelector('#settings-kb-audit-action');
                  action.value='proposal.create';action.dispatchEvent(new Event('change',{bubbles:true}));
                  const sec=document.querySelector('#settings-kb-audit-details');sec.open=true;
                  return true;
                })()""")
                ui.click('#settings-kb-audit-read')
                base.wait_for('proposal audit row rendered for detail v1', lambda: ui.js(
                    "const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];"
                    "return rows.length>0 && rows.length<=20"
                    "&&rows.every(row=>row.getAttribute('data-audit-action')==='proposal.create')"
                    "&&!!rows[0].querySelector('button');"))
                ui.check('proposal audit detail stays idle until explicit open and unsupported rows sent no get', """(() => {
                  const gets=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get');
                  const row=document.querySelector('#settings-kb-audits > li[data-audit-id]');
                  return gets.length===0 && !!row && !!row.querySelector('button');
                })()""")
                ui.click('#settings-kb-audits > li[data-audit-id] button')
                base.wait_for('proposal audit detail opened', lambda: ui.js(
                    "return document.querySelector('#settings-kb-audit-detail').hidden===false"
                    "&&document.querySelector('#settings-kb-audit-detail-result').textContent.includes('candidate_digest');"))
                ui.check('proposal audit detail matches exact real row, whitelist and legacy coverage', """(() => {
                  const q=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result).at(-1);
                  const d=q?.result, row=document.querySelector('#settings-kb-audits > li[data-audit-id]');
                  const keys=o=>Object.keys(o||{}).sort().join(',');
                  return !!q && q.params.scope==='workspace' && q.params.id===row.getAttribute('data-audit-id')
                    && keys(q.params)==='id,scope'
                    && keys(d)==='audit,digest,digest_coverage,integrity,result,scope'
                    && d.scope==='workspace' && d.integrity==='verified'
                    && JSON.stringify(d.digest_coverage)===JSON.stringify(['action','scope_id','item_id','actor','result','scope'])
                    && /^[0-9a-f]{64}$/.test(d.digest)
                    && keys(d.audit)==='action,actor,created_at,id,item_id,operation_id'
                    && d.audit.id===row.getAttribute('data-audit-id')
                    && d.audit.action==='proposal.create'
                    && d.audit.operation_id===row.getAttribute('data-audit-operation-id')
                    && d.audit.item_id===row.getAttribute('data-audit-item-id')
                    && keys(d.result)==='base_revision,candidate_digest,proposal_id,status,target_item_id'
                    && d.result.status==='pending_review' && /^[0-9a-f]{64}$/.test(d.result.candidate_digest)
                    && !JSON.stringify(d).includes('archive') && !JSON.stringify(d.result).includes('export_id')
                    && document.querySelector('#settings-kb-audit-detail-integrity').textContent.includes('id / operation_id / created_at 不在 digest 内')
                    && !document.querySelector('#settings-kb-audit-detail').querySelector('script,img,iframe,object,embed');
                })()""")
                ui.click('#settings-kb-audit-reload-detail')
                base.wait_for('proposal audit detail reloaded exactly once', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result).length===2;"))
                ui.check('proposal audit reload repeats the same explicit get without list or model calls', """(() => {
                  const gets=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result);
                  const lists=window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list'&&x.result);
                  return gets.length===2 && gets[0].params.id===gets[1].params.id
                    && gets[0].params.scope===gets[1].params.scope
                    && lists.at(-1).params.action==='proposal.create';
                })()""")
                ui.navigate_panel('#settings-kb-audit-detail')
                ui.js("document.querySelector('#settings-kb-audit-detail').scrollIntoView({block:'start'});return true;")
                ui.snapshot(output, 'desktop-dialog-kb-audit-detail', 1440, 1000, verify=False)
                ui.driver.set_window_rect(width=438, height=900)
                time.sleep(0.2)
                ui.check('narrow proposal audit detail stays contained without download controls', """(() => {
                  const detail=document.querySelector('#settings-kb-audit-detail');
                  return window.innerWidth<=500 && detail.scrollWidth<=detail.clientWidth+1
                    && document.documentElement.scrollWidth<=window.innerWidth+1
                    && !detail.querySelector('a[download],input[type=password],script,img,iframe,object,embed');
                })()""")
                ui.snapshot(output, 'narrow-dialog-kb-audit-detail', 438, 900, verify=False)
                ui.driver.set_window_rect(width=1440, height=1000)
                time.sleep(0.2)
                ui.click('#settings-kb-audit-refresh')
                ui.check('audit list refresh closes detail and never auto reopens it', """(() => {
                  const detail=document.querySelector('#settings-kb-audit-detail');
                  return detail.hidden===true
                    && window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get').length===2;
                })()""")
                audit_detail_get_calls = ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result).length;")
                audit_detail_export_handles = ui.js("""return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.get'&&x.result
                  &&((x.result.result||{}).archive||(x.result.result||{}).export_id)).length;""")
                audit_detail_coverage = ui.js(
                    "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.audit.get'&&x.result)?.result?.digest_coverage||null;")
                base.require(audit_detail_coverage == ['action','scope_id','item_id','actor','result','scope'],
                             'audit detail digest coverage differs from the fixed legacy contract')
                report['kb_audit_detail'] = {
                    'action':'proposal.create', 'explicit_get_calls':audit_detail_get_calls,
                    'digest_coverage':audit_detail_coverage,
                    'unsupported_relation_get_calls':audit_detail_unsupported_get_calls,
                    'export_handles':audit_detail_export_handles,
                    'registry_only_legacy_mismatch':'Node frontend suite; no old binary',
                    'narrow_438':True, 'real_provider_calls':0,
                }
                ui.js("""(() => {
                  const action=document.querySelector('#settings-kb-audit-action');
                  action.value='';action.dispatchEvent(new Event('change',{bubbles:true}));
                  document.querySelector('#settings-kb-audit-details').open=false;
                  return true;
                })()""")
            report['kb_audit'] = 'UI-created Pager root 21 relation.create audits read as 20/1 pages with strict DOM/RPC comparison'

        graph_select_item('Graph root')
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.js("document.querySelector('#settings-kb-graph-details').open=true;const s=document.querySelector('#settings-kb-graph-depth');s.value='1';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        ui.click('#settings-kb-graph-open')
        base.wait_for('graph depth1 loaded', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.relation.graph'&&x.result&&x.params.depth===1);"))
        ui.check('kb graph sends scope/item/depth/types and shows depth1 root/edges', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.relation.graph'&&x.result);
          const nodes=document.querySelector('#settings-kb-graph-nodes').textContent;
          const edges=document.querySelector('#settings-kb-graph-edges').textContent;
          return !!call && Object.keys(call.params).sort().join(',')==='depth,item_id,relation_types,scope'
            && call.params.scope==='workspace' && call.params.item_id===""" + json.dumps(graph_root_id) + """
            && call.params.depth===1 && nodes.includes('根 · Graph root') && !nodes.includes('Graph grand')
            && edges.includes('causal') && edges.includes('forward');
        })()""")
        ui.check('bounded topology reports its real depth boundary and omits full item fields', """(() => {
          const graph=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).at(-1).result;
          return graph.projection==='topology'&&graph.consistency==='read_transaction'&&graph.within_depth_complete
            &&graph.depth_boundary_nodes===1&&graph.limits.nodes===64&&graph.limits.edges===200
            &&graph.nodes.every(n=>!Object.hasOwn(n,'body'))&&graph.edges.every(e=>!Object.hasOwn(e,'process_note'))
            &&document.querySelector('#settings-kb-graph-meta').textContent.includes('所选深度内完整')
            &&document.querySelector('#settings-kb-graph-meta').textContent.includes('1 个节点仍有未展开关系');
        })()""")
        before_filter_graph_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length;")
        ui.js("const c=document.querySelector('#settings-kb-graph-type-association');c.checked=false;c.onchange();return c.checked;")
        ui.check('kb graph filter changes clear old topology without an automatic request', """(() => {
          const edges=document.querySelector('#settings-kb-graph-edges').textContent;
          return edges==='' && document.querySelector('#settings-kb-graph-svg').childNodes.length===0
            && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length===""" + str(before_filter_graph_calls) + """;
        })()""")
        ui.click('#settings-kb-graph-refresh')
        base.wait_for('graph server-side type filter applied', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length>" + str(before_filter_graph_calls) + ";"))
        ui.check('graph type filter is applied before traversal and preserves its boundary metadata', """(() => {
          const call=window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).at(-1);
          return !call.params.relation_types.includes('association')&&call.result.edges.length===1
            &&call.result.edges[0].relation_type==='causal'&&call.result.within_depth_complete
            &&JSON.stringify(call.result.relation_types)===JSON.stringify(call.params.relation_types)
            &&document.querySelector('#settings-kb-graph-edges').textContent.includes('causal');
        })()""")
        ui.js("const c=document.querySelector('#settings-kb-graph-type-association');c.checked=true;c.onchange();return c.checked;")
        ui.js("const s=document.querySelector('#settings-kb-graph-depth');s.value='2';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        before_graph_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length;")
        ui.click('#settings-kb-graph-refresh')
        base.wait_for('graph depth2 loaded', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.graph'&&x.result).length>" + str(before_graph_calls) + ";"))
        base.wait_for('graph depth2 visible', lambda: ui.js(
            "return document.querySelector('#settings-kb-graph-nodes').textContent.includes('Graph grand');"))
        ui.check('kb graph depth2 keeps stored directions and cycle nodes static', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.relation.graph'&&x.result);
          const nodes=document.querySelector('#settings-kb-graph-nodes').textContent;
          const edges=document.querySelector('#settings-kb-graph-edges').textContent;
          return !!call && call.params.depth===2 && nodes.includes('Graph grand')
            && edges.includes('forward') && edges.includes('reverse') && edges.includes('bidirectional')
            && edges.includes('from：') && edges.includes('to：')
            && document.querySelector('#settings-kb-graph-svg svg');
        })()""")
        ui.check('graph SVG arrowheads follow stored logical directions', """(() => {
          const lines=[...document.querySelectorAll('#settings-kb-graph-svg path[data-logical-direction]')];
          return lines.length>0&&lines.some(l=>l.dataset.logicalDirection==='reverse')
            &&lines.some(l=>l.dataset.logicalDirection==='bidirectional')&&lines.every(l=>{
              const dir=l.dataset.logicalDirection;
              return (l.getAttribute('marker-end')==='url(#kb-graph-arrow)')===(dir!=='reverse')
                &&(l.getAttribute('marker-start')==='url(#kb-graph-arrow)')===(dir!=='forward');
            });
        })()""")
        ui.navigate_panel('#settings-kb-graph-details')
        ui.js("document.querySelector('#settings-kb-graph-details').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-graph', 1440, 1000, verify=False)
        ui.navigate_panel('#settings-kb-graph-edges')
        ui.js("document.querySelector('#settings-kb-graph-edges').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-graph-edges', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-graph-details')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-graph-details').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-graph', 438, 900, verify=False)
        ui.check('narrow graph and edge list have no horizontal overflow', """(() => {
          const details=document.querySelector('#settings-kb-graph-details');
          const viewport=window.innerWidth;
          return details.scrollWidth<=details.clientWidth+1
            && document.documentElement.scrollWidth<=viewport+1
            && document.querySelector('#settings-kb-graph-svg svg')
            && document.querySelector('#settings-kb-graph-edges').textContent.includes('reverse');
        })()""")
        ui.navigate_panel('#settings-kb-graph-edges')
        ui.js("document.querySelector('#settings-kb-graph-edges').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-graph-edges', 438, 900, verify=False)
        ui.check('narrow graph edge list is visible after scrolling', """(() => {
          const edges=document.querySelector('#settings-kb-graph-edges');
          const rect=edges.getBoundingClientRect();
          return edges.textContent.includes('from：') && edges.textContent.includes('reverse')
            && rect.top<window.innerHeight && rect.bottom>0 && rect.left>=-1 && rect.right<=window.innerWidth+1;
        })()""")
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.js("""(() => {
          const group=[...document.querySelectorAll('#settings-kb-graph-svg g[data-node-id]')].find(g=>g.getAttribute('data-node-id')===""" + json.dumps(graph_grand_id) + """);
          if(group)group.dispatchEvent(new MouseEvent('click',{bubbles:true}));
          return !!group;
        })()""")
        base.wait_for('graph node click selected grandchild', lambda: ui.js(
            "return document.querySelector('#settings-kb-item-title').value==='Graph grand';"))
        ui.check('graph node click selects same-scope item and clears graph', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result);
          return !!get && get.params.scope==='workspace' && get.params.id===""" + json.dumps(graph_grand_id) + """
            && document.querySelector('#settings-kb-graph-svg').childNodes.length===0;
        })()""")
        if ui.js("const s=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.observe.summary'&&x.result);return !!s&&Array.isArray(s.result.proposal_candidate_fields)&&s.result.proposal_candidate_fields.includes('relations');"):
            relation_endpoint_id = graph_create_item('Smoke relation endpoint')
            graph_create_relation('Smoke relation endpoint', item_id, 'association', 'forward')
            graph_select_item('Smoke knowledge item external')
            relation_writes_before_candidate = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length;")
            ui.click('#settings-kb-candidate-relations-enable')
            ui.click('#settings-kb-candidate-relations-add')
            ui.js("""(() => {
              const row=document.querySelector('#settings-kb-candidate-relations-rows li');
              const set=(field,value)=>{const e=row.querySelector('[data-relation-field=\"'+field+'\"]');e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};
              set('to_item_id', ENDPOINT);set('relation_type','association');set('direction','reverse');
              set('process_note','Smoke relation process');set('structure_note','Smoke relation structure');
              set('confidence','0.7');set('evidence_ids','');return true;
            })()""".replace('ENDPOINT', json.dumps(relation_endpoint_id)))
            base.wait_for('relation candidate endpoint revision loaded', lambda: ui.js(
                "const e=document.querySelector('#settings-kb-candidate-relations-rows li .settings-kb-relation-base');return !!e&&/^\\d+$/.test(e.value);"))
            ui.type('#settings-kb-proposal-reason', 'Smoke relation candidate')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('relation candidate created', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');"))
            ui.check('relation candidate sends new outgoing row and exact endpoint CAS without browser ID', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');
              const candidate=call?.params?.candidate||{},row=candidate.relations?.[0];
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.id===""" + json.dumps(relation_endpoint_id) + """);
              return !!call && Object.keys(candidate).sort().join(',')==='relation_endpoint_revisions,relations'
                && candidate.relations.length===1 && !Object.hasOwn(row,'id') && row.to_item_id===""" + json.dumps(relation_endpoint_id) + """
                && row.direction==='reverse' && row.process_note==='Smoke relation process'
                && candidate.relation_endpoint_revisions.length===1
                && candidate.relation_endpoint_revisions[0].item_id===""" + json.dumps(relation_endpoint_id) + """
                && candidate.relation_endpoint_revisions[0].revision===get.result.item.revision
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
            ui.click('#settings-kb-review-approve')
            base.wait_for('relation candidate approved', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');"))
            ui.check('relation approve allocates Core ID and preserves incoming with one target revision', """(() => {
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate');
              const outgoing=approve.result.item.relations.filter(r=>r.from_item_id===""" + json.dumps(item_id) + """);
              const incoming=approve.result.item.relations.filter(r=>r.to_item_id===""" + json.dumps(item_id) + """&&r.from_item_id===""" + json.dumps(relation_endpoint_id) + """);
              return outgoing.length===1 && outgoing[0].to_item_id===""" + json.dumps(relation_endpoint_id) + """
                && outgoing[0].direction==='reverse' && outgoing[0].id && incoming.length===1
                && approve.result.item.revision===create.params.base_revision+1
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
            relation_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate').result.item.relations.find(r=>r.from_item_id===" + json.dumps(item_id) + ").id;")
            relation_created_at = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation candidate').result.item.relations.find(r=>r.from_item_id===" + json.dumps(item_id) + ").created_at;")
            ui.click('#settings-kb-candidate-relations-enable')
            base.wait_for('relation existing row loaded for modify', lambda: ui.js(
                "return document.querySelector('#settings-kb-candidate-relations-rows').textContent.includes(" + json.dumps(relation_id) + ");"))
            ui.js("const row=document.querySelector('#settings-kb-candidate-relations-rows li');const e=row.querySelector('[data-relation-field=\"process_note\"]');e.value='Smoke relation process modified';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            base.wait_for('relation modify endpoint revision loaded', lambda: ui.js(
                "const e=document.querySelector('#settings-kb-candidate-relations-rows li .settings-kb-relation-base');return !!e&&/^\\d+$/.test(e.value);"))
            ui.navigate_panel('#settings-kb-candidate-relations')
            ui.js("document.querySelector('#settings-kb-items-details').open=true;document.querySelector('#settings-kb-candidate-relations').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-kb-relation-editor', 1440, 1000, verify=False)
            ui.snapshot(output, 'narrow-dialog-kb-relation-editor', 438, 900, verify=False)
            ui.check('438px populated relation editor has all fields without overflow', """(() => {
              const box=document.querySelector('#settings-kb-candidate-relations');
              const rows=[...document.querySelectorAll('#settings-kb-candidate-relations-rows li')];
              const fields=rows.flatMap(row=>[...row.querySelectorAll('input,select,textarea')]);
              return !box.hidden && rows.length===1 && fields.length===8
                && fields.every(node=>{const r=node.getBoundingClientRect();return r.width>0&&r.left>=-1&&r.right<=window.innerWidth+1;})
                && box.scrollWidth<=box.clientWidth+1 && document.documentElement.scrollWidth<=window.innerWidth+1;
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            time.sleep(0.2)
            ui.type('#settings-kb-proposal-reason', 'Smoke relation modify')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('relation modify candidate created', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation modify');"))
            ui.check('relation modify preserves Core ID and endpoint CAS', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation modify');
              const candidate=call?.params?.candidate||{},row=candidate.relations?.[0];
              return !!row && row.id===""" + json.dumps(relation_id) + """ && row.process_note==='Smoke relation process modified'
                && candidate.relation_endpoint_revisions.some(e=>e.item_id===""" + json.dumps(relation_endpoint_id) + """);
            })()""")
            ui.click('#settings-kb-review-approve')
            base.wait_for('relation modify approved', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation modify');"))
            ui.check('relation modify keeps identity created_at and increments target once', """(() => {
              const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation modify');
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation modify');
              const row=approve.result.item.relations.find(r=>r.id===""" + json.dumps(relation_id) + """);
              return !!row && row.created_at===""" + json.dumps(relation_created_at) + """
                && row.process_note==='Smoke relation process modified' && row.direction==='reverse'
                && approve.result.item.revision===create.params.base_revision+1;
            })()""")
            ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke relation omission';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            ui.type('#settings-kb-proposal-reason', 'Smoke relation omission')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('relation omission candidate created', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation omission');"))
            ui.check('relation omission sends neither relations nor endpoint CAS', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation omission');
              return !!call && !Object.hasOwn(call.params.candidate,'relations')
                && !Object.hasOwn(call.params.candidate,'relation_endpoint_revisions');
            })()""")
            ui.click('#settings-kb-review-approve')
            base.wait_for('relation omission approved', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation omission');"))
            ui.check('relation omission preserves reverse outgoing and incoming', """(() => {
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation omission');
              return approve.result.item.relations.some(r=>r.id===""" + json.dumps(relation_id) + """&&r.direction==='reverse')
                && approve.result.item.relations.some(r=>r.from_item_id===""" + json.dumps(relation_endpoint_id) + """&&r.to_item_id===""" + json.dumps(item_id) + """);
            })()""")
            ui.click('#settings-kb-candidate-relations-enable')
            base.wait_for('relation row loaded for clear', lambda: ui.js(
                "return document.querySelector('#settings-kb-candidate-relations-rows').textContent.includes(" + json.dumps(relation_id) + ");"))
            ui.click('#settings-kb-candidate-relations-rows li button')
            ui.type('#settings-kb-proposal-reason', 'Smoke relation clear')
            ui.click('#settings-kb-proposal-create')
            base.wait_for('relation clear candidate created', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation clear');"))
            ui.check('relation clear sends explicit empty set and old endpoint CAS', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.create'&&x.result&&x.result.proposal.reason==='Smoke relation clear');
              const candidate=call?.params?.candidate||{};
              return Array.isArray(candidate.relations) && candidate.relations.length===0
                && candidate.relation_endpoint_revisions.some(e=>e.item_id===""" + json.dumps(relation_endpoint_id) + """)
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
            ui.click('#settings-kb-review-approve')
            base.wait_for('relation clear approved', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation clear');"))
            ui.check('relation clear removes only outgoing and retains incoming without direct writes', """(() => {
              const approve=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.proposal.approve'&&x.result&&x.result.proposal.reason==='Smoke relation clear');
              return !approve.result.item.relations.some(r=>r.from_item_id===""" + json.dumps(item_id) + """)
                && approve.result.item.relations.some(r=>r.from_item_id===""" + json.dumps(relation_endpoint_id) + """&&r.to_item_id===""" + json.dumps(item_id) + """)
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.relation.create'||x.method==='kb.relation.delete').length===""" + str(relation_writes_before_candidate) + """;
            })()""")
            ui.js("const e=document.querySelector('#settings-kb-item-title');e.value='Smoke knowledge item external';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
            ui.click('#settings-kb-item-update')
            base.wait_for('relation scenario restores active title', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.title==='Smoke knowledge item external');"))
        else:
            ui.check('old Core without relation candidate field hides editor and base KB remains usable', """(() => {
              const box=document.querySelector('#settings-kb-candidate-relations');
              return !!box && box.hidden===true && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item')
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.proposal.create').every(x=>!Object.hasOwn(x.params?.candidate??{},'relations'));
            })()""")
        ui.js("document.querySelector('#settings-kb-merge-details').open=true;document.querySelector('#settings-kb-grants-details').open=true;return true;")
        ui.navigate_panel('#settings-kb-merge-details')
        ui.js("document.querySelector('#settings-kb-merge-details').scrollIntoView({block:'start'});return true;")
        ui.click('#settings-kb-merge-preview')
        base.wait_for('merge preview without grant', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.preview'&&x.result);"))
        ui.check('merge preview needs no grant and shows active/excluded digest counts', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.preview'&&x.result);
          const meta=document.querySelector('#settings-kb-merge-preview-meta').textContent;
          return !!call && Object.keys(call.params).join(',')==='source_scope'
            && call.result.source_digest.length===64 && call.result.counts.items>0
            && meta.includes('source_digest') && meta.includes('active ')
            && !window.smokeObservations.rpc.some(x=>x.method==='grant.grant');
        })()""")
        initial_merge_source_digest = ui.js("return window.smokeObservations.rpc.find(x=>x.method==='kb.merge.preview'&&x.result).result.source_digest;")
        initial_merge_items = ui.js("return window.smokeObservations.rpc.find(x=>x.method==='kb.merge.preview'&&x.result).result.counts.items;")
        plan_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan').length;")
        ui.click('#settings-kb-merge-plan')
        base.wait_for('merge plan denied without read grant', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.plan'&&x.error);"))
        ui.check('merge plan without read grant is denied without auto grant or target write', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.error);
          return !!call && call.error.data?.code==='kb_grant_denied'
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply')
            && !window.smokeObservations.rpc.some(x=>x.method==='grant.grant')
            && document.querySelector('#settings-kb-merge-preview-meta').textContent.includes('active ');
        })()""")
        ui.click('#settings-kb-grant-read')
        base.wait_for('merge read grant recorded', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='grant.grant'&&x.result&&x.params.scopes.includes('read'));"))
        ui.click('#settings-kb-merge-plan')
        base.wait_for('merge plan after read grant', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).length>0;"))
        ui.check('merge plan sends preview source digest and no local update target', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result);
          return !!call && call.params.source_scope==='workspace' && call.params.target_scope==='global'
            && call.params.expected_source_digest===""" + json.dumps(initial_merge_source_digest) + """
            && !Object.hasOwn(call.params,'update') && !Object.hasOwn(call.params,'item_mappings')
            && call.result.plan_digest.length===64 && call.result.job.status==='planned'
            && call.result.job.plan_digest===call.result.plan_digest
            && document.querySelector('#settings-kb-merge-units').textContent.includes('计划 target_id')
            && document.querySelector('#settings-kb-merge-mappings').textContent.includes('target_id');
        })()""")
        first_merge_job = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.id;")
        first_merge_digest = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.plan_digest;")
        ui.navigate_panel('#settings-kb-merge-details')
        ui.js("document.querySelector('#settings-kb-merge-details').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-merge-plan', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-merge-details')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-details').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-merge-plan', 438, 900, verify=False)
        ui.check('narrow merge plan has no horizontal overflow', """(() => {
          const details=document.querySelector('#settings-kb-merge-details');
          return details.scrollWidth<=details.clientWidth+1
            && document.documentElement.scrollWidth<=window.innerWidth+1
            && document.querySelector('#settings-kb-merge-units').textContent.includes('source_ref')
            && document.querySelector('#settings-kb-merge-mappings').textContent.includes('source_key');
        })()""")
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.click('#settings-kb-merge-apply')
        base.wait_for('merge apply denied without write grant', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply'&&x.error);"))
        ui.check('merge apply without write grant is denied and leaves job planned', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.error);
          return !!call && call.error.data?.code==='kb_grant_denied'
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.apply'&&x.result)
            && document.querySelector('#settings-kb-merge-job-meta').textContent.includes('status planned');
        })()""")
        ui.click('#settings-kb-grant-write')
        base.wait_for('merge write grant recorded', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result&&x.params.scopes.includes('write')).length>0;"))
        read_grant_id = ''
        for _ in range(30):
            grant_results = json.loads(ui.js(
                "return JSON.stringify(window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result).map(x=>x.result));") or '[]')
            read_grant_id = next((grant['grant_id'] for result in reversed(grant_results)
                                  for grant in result.get('grants', []) if grant.get('scope') == 'read'), '')
            if read_grant_id:
                break
            time.sleep(0.05)
        assert read_grant_id, 'read grant id must exist immediately after write grant: ' + json.dumps(grant_results, ensure_ascii=False)
        base.wait_for('read grant selected in Grant UI early', lambda: ui.js(
            "const s=document.querySelector('#settings-kb-grant-select');s.value=" + json.dumps(read_grant_id)
            + ";return s.value===" + json.dumps(read_grant_id) + ";"))
        ui.click('#settings-kb-merge-apply')
        base.wait_for('merge apply completed', lambda: ui.js(
            "const a=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result);return !!a&&a.result.job.status==='completed';"))
        ui.check('merge apply sends only job id/plan digest/confirm and completes', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result);
          return !!call && Object.keys(call.params).sort().join(',')==='confirm,job_id,plan_digest'
            && call.params.job_id===""" + json.dumps(first_merge_job) + """
            && call.params.plan_digest===""" + json.dumps(first_merge_digest) + """
            && call.params.confirm===true && call.result.job.id===call.params.job_id
            && call.result.job.plan_digest===call.params.plan_digest
            && document.querySelector('#settings-kb-merge-status').textContent.includes('已完成')
            && document.querySelector('#settings-kb-merge-apply').disabled===true;
        })()""")
        ui.navigate_panel('#settings-kb-merge-job-meta')
        ui.js("document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-merge-completed', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-merge-job-meta')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-merge-completed', 438, 900, verify=False)
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        applied_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply'&&x.result).length;")
        ui.js("document.querySelector('#settings-kb-merge-apply').onclick();return true;")
        time.sleep(0.3)
        ui.check('completed merge is read-only and repeated apply sends no duplicate request', """(() => {
          return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.apply'&&x.result).length===""" + str(1) + """
            && document.querySelector('#settings-kb-merge-apply').disabled===true
            && [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result).result.job.counts.applied>0;
        })()""")
        ui.js("document.querySelector('#settings-kb-merge-preview').click();return true;")
        base.wait_for('merge preview after completed unchanged source', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).length>=2;"))
        ui.check('merge apply does not change workspace source digest', """(() => {
          const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result);
          return calls.at(-1).result.source_digest===""" + json.dumps(initial_merge_source_digest) + """;
        })()""")
        ui.click('#settings-kb-merge-plan')
        base.wait_for('merge second plan for cancel', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.plan'&&x.result).length>=2;"))
        second_cancel_job = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.id;")
        second_cancel_revision = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.revision;")
        ui.click('#settings-kb-merge-cancel')
        base.wait_for('merge planned cancel completed with revision CAS', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.cancel'&&x.result);"))
        ui.check('merge planned cancel uses latest revision and leaves source unchanged', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.cancel'&&x.result);
          return !!call && call.params.source_scope==='workspace'
            && call.params.job_id===""" + json.dumps(second_cancel_job) + """
            && call.params.expected_revision===""" + str(second_cancel_revision) + """
            && call.result.job.status==='cancelled'
            && call.result.job.id===call.params.job_id
            && document.querySelector('#settings-kb-merge-apply').disabled===true
            && [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.preview'&&x.result).result.source_digest===""" + json.dumps(initial_merge_source_digest) + """;
        })()""")
        ui.navigate_panel('#settings-kb-merge-job-meta')
        ui.js("document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-merge-cancelled', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-merge-job-meta')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-job-meta').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-merge-cancelled', 438, 900, verify=False)
        ui.check('narrow merge job status and source unchanged text is reachable', """(() => {
          const meta=document.querySelector('#settings-kb-merge-job-meta');
          const rect=meta.getBoundingClientRect();
          return meta.textContent.includes('status cancelled') && rect.top<window.innerHeight
            && rect.bottom>0 && rect.left>=-1 && rect.right<=window.innerWidth+1;
        })()""")
        second_cancel_digest = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.plan_digest;")
        selected_read = False
        for _ in range(20):
            selected_read = ui.js(
                "const s=document.querySelector('#settings-kb-grant-select');s.value=" + json.dumps(read_grant_id)
                + ";return s.value===" + json.dumps(read_grant_id) + ";")
            if selected_read:
                break
            time.sleep(0.05)
        assert selected_read, 'read grant must remain selectable in Grant UI before revoke'
        ui.check('Grant UI selects the read grant before revoke',
                 "(() => { const s=document.querySelector('#settings-kb-grant-select'); return s.value==="
                 + json.dumps(read_grant_id) + "; })()")
        ui.click('#settings-kb-grant-revoke')
        base.wait_for('merge read grant revoked', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='grant.revoke'&&!x.error);"))
        ui.check('merge read grant revoke uses the selected read grant', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='grant.revoke'&&!x.error);
          return !!call && call.params.grant_id===""" + json.dumps(read_grant_id) + """;
        })()""")
        ui.click('#settings-kb-merge-refresh')
        base.wait_for('merge list denied after read revoke', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.list'&&x.error);"))
        ui.check('revoked read rejects the real list and clears cached job details without creating barrier', """(() => {
          const l=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.list'&&x.error);
          return !!l && l.error.data?.code==='kb_grant_denied'
            && document.querySelector('#settings-kb-merge-refresh-job').disabled===true
            && !document.querySelector('#settings-kb-merge-job-meta').textContent.includes('status cancelled')
            && !document.querySelector('#settings-kb-merge-jobs').textContent.includes(""" + json.dumps(second_cancel_job) + """)
            && !document.querySelector('#settings-kb-merge-job-meta').textContent.includes('对账屏障');
        })()""")
        ui.click('#settings-kb-grant-read')
        base.wait_for('merge read grant restored', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='grant.grant'&&x.result&&x.params.scopes.includes('read')).length>=2;"))
        ui.click('#settings-kb-merge-refresh')
        base.wait_for('merge list succeeds after read regrant', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.list'&&x.result);"))
        ui.check('regrant read lists the original cancelled job without auto-get', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.list'&&x.result);
          return !!call && call.result.jobs.some(j=>j.id===""" + json.dumps(second_cancel_job) + """
              && j.plan_digest===""" + json.dumps(second_cancel_digest) + """)
            && document.querySelector('#settings-kb-merge-jobs').textContent.includes(""" + json.dumps(second_cancel_job) + """)
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.get'&&x.result);
        })()""")
        ui.js("const id=" + json.dumps(second_cancel_job) + ";const card=[...document.querySelectorAll('#settings-kb-merge-jobs li')].find(li=>li.textContent.includes(id));const b=card?.querySelector('button');b?.click();return !!b;")
        base.wait_for('merge get succeeds after regrant and explicit open', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.get'&&x.result);"))
        ui.check('original terminal job get returns same id/digest after read restore', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.get'&&x.result);
          return !!call && call.params.job_id===""" + json.dumps(second_cancel_job) + """
            && call.result.job.id===""" + json.dumps(second_cancel_job) + """
            && call.result.job.plan_digest===""" + json.dumps(second_cancel_digest) + """
            && call.result.job.status==='cancelled'
            && document.querySelector('#settings-kb-merge-job-meta').textContent.includes('status cancelled');
        })()""")
        ui.navigate_panel('#settings-kb-merge-jobs')
        ui.js("document.querySelector('#settings-kb-merge-jobs').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-merge-list-get', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-merge-jobs')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-jobs').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-merge-list-get', 438, 900, verify=False)
        ui.check('narrow merge list/get evidence has no horizontal overflow', """(() => {
          const jobs=document.querySelector('#settings-kb-merge-jobs');
          return jobs.scrollWidth<=jobs.clientWidth+1
            && document.documentElement.scrollWidth<=window.innerWidth+1
            && jobs.textContent.includes(""" + json.dumps(second_cancel_job) + """);
        })()""")
        # KB-local archive seam v1. This is deliberately not a workspace lifecycle
        # or a WorkspaceGate: archive disables KB writes, restore re-enables them,
        # and the durable audit rows are read back through the existing audit UI.
        kb_archive_capable = 'kb.scope.archive' in caps_now
        if kb_archive_capable:
            ui.js("window.__smokeKbArchiveConfirm=window.confirm;window.__smokeKbArchiveText='';"
                  "window.confirm=(text)=>{window.__smokeKbArchiveText=String(text||'');return true;};return true;")
            ui.click('#settings-kb-archive')
            base.wait_for('kb archive RPC acknowledged', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.scope.archive'&&x.result);"))
            base.wait_for('kb archive summary and readonly banner applied after reread', lambda: ui.js(
                "return document.querySelector('#settings-kb-archive-banner').hidden===false"
                "&&document.querySelector('#settings-kb-summary').textContent.includes('已归档')"
                "&&document.querySelector('#settings-kb-item-create').disabled===true"
                "&&document.querySelector('#settings-kb-category-create').disabled===true"
                "&&document.querySelector('#settings-kb-tag-create').disabled===true"
                "&&document.querySelector('#settings-kb-search').disabled===false"
                "&&document.querySelector('#settings-kb-item-filter-apply').disabled===false"
                "&&document.querySelector('#settings-kb-audit-read').disabled===false"
                "&&document.querySelector('#settings-kb-export-options').disabled===false;"))
            ui.check('kb archive sends exact workspace confirm operation_id and disables only writes', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.scope.archive'&&x.result);
              const r=call?.result||{};
              return !!call && Object.keys(call.params).sort().join(',')==='confirm,operation_id,scope'
                && call.params.scope==='workspace' && call.params.confirm===true
                && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(call.params.operation_id)
                && r.scope==='workspace' && r.archived===true && r.changed===true
                && window.__smokeKbArchiveText.includes('归档')
                && document.querySelector('#settings-kb-archive').hidden===true
                && document.querySelector('#settings-kb-restore').hidden===false
                && document.querySelector('#settings-kb-archive-banner').textContent.includes('只读')
                && document.querySelector('#settings-kb-item-create').disabled===true
                && document.querySelector('#settings-kb-review-approve').disabled===true
                && (document.querySelector('#settings-kb-merge-details').hidden
                  || (document.querySelector('#settings-kb-merge-preview').disabled===false
                    && document.querySelector('#settings-kb-merge-refresh').disabled===false
                    && document.querySelector('#settings-kb-merge-plan').disabled===true
                    && document.querySelector('#settings-kb-merge-apply').disabled===true
                    && document.querySelector('#settings-kb-merge-cancel').disabled===true
                    && document.querySelector('#settings-kb-merge-update-enable').disabled===true))
                && document.querySelector('#settings-kb-search').disabled===false;
            })()""")
            if not ui.js("return document.querySelector('#settings-kb-merge-details').hidden;"):
                merge_write_before = ui.js("return window.smokeObservations.rpc.filter(x=>['kb.merge.plan','kb.merge.apply','kb.merge.cancel'].includes(x.method)).length;")
                ui.driver.set_window_rect(width=1440, height=1000)
                time.sleep(0.2)
                ui.click('#settings-kb-merge-preview')
                base.wait_for('archived merge preview read acknowledged', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.preview'&&x.result)"
                    "&&document.querySelector('#settings-kb-merge-preview').disabled===false;"))
                ui.click('#settings-kb-merge-refresh')
                base.wait_for('archived merge list read acknowledged', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.list'&&x.result);"))
                ui.js("const card=[...document.querySelectorAll('#settings-kb-merge-jobs li')].find(li=>li.textContent.includes(" + json.dumps(second_cancel_job) + "));const b=card?.querySelector('button');b?.click();return !!b;")
                base.wait_for('archived merge get/open read acknowledged', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.get'&&x.result&&x.params.job_id===" + json.dumps(second_cancel_job) + ");"))
                gets_before_archive_refresh = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).length;")
                ui.click('#settings-kb-merge-refresh-job')
                base.wait_for('archived merge refresh-job read acknowledged', lambda: ui.js(
                    "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).length>" + str(gets_before_archive_refresh) + ";"))
                time.sleep(0.2)
                ui.check('archived merge preview/list/get/open are readable while plan/apply/cancel stay blocked', """(() => {
                  const writes=window.smokeObservations.rpc.filter(x=>['kb.merge.plan','kb.merge.apply','kb.merge.cancel'].includes(x.method)).length;
                  const previews=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).length;
                  const lists=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.list'&&x.result).length;
                  const gets=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.get'&&x.result).length;
                  return previews>=1 && lists>=1 && gets>=2
                    && document.querySelector('#settings-kb-merge-preview').disabled===false
                    && document.querySelector('#settings-kb-merge-refresh').disabled===false
                    && document.querySelector('#settings-kb-merge-refresh-job').disabled===false
                    && document.querySelector('#settings-kb-merge-plan').disabled===true
                    && document.querySelector('#settings-kb-merge-apply').disabled===true
                    && document.querySelector('#settings-kb-merge-cancel').disabled===true
                    && document.querySelector('#settings-kb-merge-update-enable').disabled===true;
                })()""")
                merge_write_after = ui.js("return window.smokeObservations.rpc.filter(x=>['kb.merge.plan','kb.merge.apply','kb.merge.cancel'].includes(x.method)).length;")
                ui.check('archived merge reads add no plan/apply/cancel RPC', str(merge_write_after) + "===" + str(merge_write_before))
                report['kb_archive_merge_reads'] = 'preview/list/get/open/job-refresh available while archived; plan/apply/cancel/update disabled; zero new plan/apply/cancel RPC'
            ui.navigate_panel('#settings-kb-archive-banner')
            ui.js("document.querySelector('#settings-kb-archive-banner').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'desktop-dialog-kb-archive', 1440, 1000, verify=False)
            ui.driver.set_window_rect(width=438, height=900)
            time.sleep(0.2)
            ui.navigate_panel('#settings-kb-archive-banner')
            ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-archive-banner').scrollIntoView({block:'start'});return true;")
            time.sleep(0.2)
            ui.snapshot(output, 'narrow-dialog-kb-archive', 438, 900, verify=False)
            ui.check('narrow 438 archive banner/actions do not overflow', """(() => {
              const banner=document.querySelector('#settings-kb-archive-banner');
              const actions=document.querySelector('#settings-kb-archive-actions');
              return banner.scrollWidth<=banner.clientWidth+1
                && actions.scrollWidth<=actions.clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1;
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            time.sleep(0.2)
            ui.click('#settings-kb-restore')
            base.wait_for('kb restore RPC acknowledged', lambda: ui.js(
                "return window.smokeObservations.rpc.some(x=>x.method==='kb.scope.restore'&&x.result);"))
            base.wait_for('kb restore reread re-enables writes and hides banner', lambda: ui.js(
                "return document.querySelector('#settings-kb-archive-banner').hidden===true"
                "&&document.querySelector('#settings-kb-item-create').disabled===false"
                "&&document.querySelector('#settings-kb-category-create').disabled===false"
                "&&document.querySelector('#settings-kb-archive').hidden===false"
                "&&document.querySelector('#settings-kb-restore').hidden===true;"))
            ui.check('kb restore sends exact workspace confirm operation_id and re-enables writes', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.scope.restore'&&x.result);
              const r=call?.result||{};
              return !!call && Object.keys(call.params).sort().join(',')==='confirm,operation_id,scope'
                && call.params.scope==='workspace' && call.params.confirm===true
                && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(call.params.operation_id)
                && r.scope==='workspace' && r.archived===false && r.changed===true
                && window.__smokeKbArchiveText.includes('恢复')
                && document.querySelector('#settings-kb-item-create').disabled===false
                && document.querySelector('#settings-kb-category-create').disabled===false
                && document.querySelector('#settings-kb-archive-banner').hidden===true;
            })()""")
            if 'kb.audit.list' in caps_now:
                ui.js("""(() => {
                  const set=(selector,value)=>{const e=document.querySelector(selector);if(!e)return;e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));};
                  document.querySelector('#settings-kb-audit-details').open=true;
                  set('#settings-kb-audit-item-id', '');
                  set('#settings-kb-audit-action', 'scope.archive');
                  set('#settings-kb-audit-page-size', '20');
                  return true;
                })()""")
                audit_calls_before_archive = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.audit.list').length;")
                ui.click('#settings-kb-audit-read')
                base.wait_for('kb archive audit row rendered', lambda: ui.js(
                    "const q=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.audit.list'&&x.result&&x.params.action==='scope.archive');"
                    "return !!q && [...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')].some(li=>li.getAttribute('data-audit-action')==='scope.archive'&&!li.hasAttribute('data-audit-item-id'));"))
                ui.check('kb archive audit action is exact and item_id is null', """(() => {
                  const q=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.audit.list'&&x.result&&x.params.action==='scope.archive');
                  const rows=[...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')];
                  return !!q && q.result.audits.some(row=>row.action==='scope.archive'&&row.item_id===null)
                    && rows.some(li=>li.getAttribute('data-audit-action')==='scope.archive'&&!li.hasAttribute('data-audit-item-id'))
                    && !/result_json|digest|SECRET|scope_id/.test(document.querySelector('#settings-kb-audits').textContent);
                })()""")
                ui.js("""(() => {
                  const e=document.querySelector('#settings-kb-audit-action');
                  e.value='scope.restore';e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true}));
                  return true;
                })()""")
                ui.click('#settings-kb-audit-read')
                base.wait_for('kb restore audit row rendered', lambda: ui.js(
                    "const q=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.audit.list'&&x.result&&x.params.action==='scope.restore');"
                    "return !!q && [...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')].some(li=>li.getAttribute('data-audit-action')==='scope.restore'&&!li.hasAttribute('data-audit-item-id'));"))
                ui.check('kb restore audit action is exact and item_id is null', """(() => {
                  const q=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.audit.list'&&x.result&&x.params.action==='scope.restore');
                  return !!q && q.result.audits.some(row=>row.action==='scope.restore'&&row.item_id===null)
                    && [...document.querySelectorAll('#settings-kb-audits > li[data-audit-id]')].some(li=>li.getAttribute('data-audit-action')==='scope.restore'&&!li.hasAttribute('data-audit-item-id'));
                })()""")
                ui.navigate_panel('#settings-kb-audit-details')
                ui.js("document.querySelector('#settings-kb-audit-details').scrollIntoView({block:'start'});return true;")
                time.sleep(0.2)
                ui.snapshot(output, 'desktop-dialog-kb-archive-audit', 1440, 1000, verify=False)
                report['kb_archive'] = {
                    'capability': 'kb.scope.archive', 'archive_audit': 'scope.archive',
                    'restore_audit': 'scope.restore', 'item_id_null': True,
                    'write_disabled_archive': True, 'writes_enabled_restore': True,
                    'narrow_438': True, 'real_provider_calls': 0,
                }
            else:
                report['kb_archive'] = 'archive/restore UI verified; kb.audit.list not advertised so audit row check skipped'
            ui.js("if(window.__smokeKbArchiveConfirm){window.confirm=window.__smokeKbArchiveConfirm;}window.__smokeKbArchiveConfirm=null;window.__smokeKbArchiveText='';return true;")
        else:
            ui.js("document.querySelector('#settings-kb-archive')?.click();return true;")
            time.sleep(0.15)
            ui.check('kb archive hidden without capability and sends zero RPC', """(() => {
              return document.querySelector('#settings-kb-archive-actions').hidden===true
                && window.smokeObservations.rpc.filter(x=>x.method==='kb.scope.archive'||x.method==='kb.scope.restore').length===0;
            })()""")
            report['kb_archive'] = 'capability not advertised; archive controls hidden and zero RPC checked'
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.click('#settings-kb-merge-preview')
        base.wait_for('merge preview after cancel still unchanged source', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result).length>=3;"))
        ui.check('merge cancel keeps source workspace digest unchanged', """(() => {
          const calls=window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'&&x.result);
          return calls.at(-1).result.source_digest===""" + json.dumps(initial_merge_source_digest) + """;
        })()""")
        ui.js("const s=document.querySelector('#settings-kb-scope');s.value='global';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('merge update target global visible', lambda: ui.js(
            "return document.querySelector('#settings-kb-summary').textContent.includes('global')&&document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
        graph_select_item('Graph grand')
        merge_update_target_id = ui.js(
            "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global').result.item.id;")
        ui.check('merge update target is the Core-created global Graph grand', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global');
          return !!get && get.result.item.id===""" + json.dumps(merge_update_target_id) + """
            && get.result.item.id!==""" + json.dumps(graph_grand_id) + """
            && get.result.item.title==='Graph grand';
        })()""")
        ui.js("""(() => {
          const set=(id,value)=>{const e=document.querySelector(id);e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));};
          set('#settings-kb-evidence-kind','url');
          set('#settings-kb-evidence-locator','https://example.test/global-independent-evidence');
          set('#settings-kb-evidence-excerpt','Global independent evidence must survive conservative update');return true;
        })()""")
        ui.click('#settings-kb-evidence-add')
        base.wait_for('global independent evidence added before update', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.evidence.add'&&x.result&&x.params.scope==='global'&&x.params.locator==='https://example.test/global-independent-evidence');"))
        base.wait_for('global detail refresh reflects the evidence write revision', lambda: ui.js("""return (() => {
          const added=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.evidence.add'&&x.result&&x.params.scope==='global'&&x.params.locator==='https://example.test/global-independent-evidence');
          const detail=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global'&&x.params.id===added?.params.item_id);
          return !!added && !!detail && detail.result.item.revision===added.result.revision;
        })()"""))
        merge_update_base_revision = ui.js(
            "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global'&&x.params.id===" + json.dumps(merge_update_target_id) + ").result.item.revision;")
        ui.js("const s=document.querySelector('#settings-kb-scope');s.value='workspace';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('merge update source workspace visible', lambda: ui.js(
            "return document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
        graph_select_item('Graph grand')
        ui.js("const e=document.querySelector('#settings-kb-item-body');e.value='Graph body for Graph grand updated by conservative merge';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
        ui.click('#settings-kb-item-update')
        base.wait_for('merge update source body changed', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result&&x.result.item.id===" + json.dumps(graph_grand_id) + "&&x.result.item.body==='Graph body for Graph grand updated by conservative merge');"))
        ui.js("""(() => {
          const set=(id,value)=>{const e=document.querySelector(id);e.value=value;e.dispatchEvent(new Event('input',{bubbles:true}));};
          set('#settings-kb-evidence-kind','url');
          set('#settings-kb-evidence-locator','https://example.test/source-update-evidence');
          set('#settings-kb-evidence-excerpt','Source evidence added after the original create-only merge');return true;
        })()""")
        ui.click('#settings-kb-evidence-add')
        base.wait_for('merge update source evidence added', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.evidence.add'&&x.result&&x.params.scope==='workspace'&&x.params.item_id===" + json.dumps(graph_grand_id) + "&&x.params.locator==='https://example.test/source-update-evidence');"))
        base.wait_for('merge update capability discovered', lambda: ui.js(
            "const s=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.observe.summary'&&x.result);return !!s&&s.result.merge_update_modes?.includes('conservative_v1')&&!document.querySelector('#settings-kb-merge-update').hidden;"))
        ui.click('#settings-kb-merge-update-enable')
        ui.check('merge update explicit opt-in is visible and checked', """(() => {
          const box=document.querySelector('#settings-kb-merge-update-enable');
          return box.checked===true && document.querySelector('#settings-kb-merge-update').hidden===false
            && document.querySelector('#settings-kb-merge-update-note').textContent.includes('源删除不传播');
        })()""")
        ui.click('#settings-kb-merge-preview')
        base.wait_for('conservative merge update preview completed', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.preview'&&x.result&&x.params.update&&Object.keys(x.params.update).length===0);"))
        ui.check('merge update preview sends update empty object with read grant and reports update actions', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.preview'&&x.result);
          return !!call && Object.keys(call.params).sort().join(',')==='source_scope,update'
            && call.params.source_scope==='workspace' && call.result.target_scope==='global'
            && Object.keys(call.params.update).length===0 && call.result.source_digest!==""" + json.dumps(initial_merge_source_digest) + """
            && call.result.actions.update>0 && call.result.actions.conflict===0
            && !Object.hasOwn(call.params,'item_mappings');
        })()""")
        merge_update_source_digest = ui.js(
            "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.preview'&&x.result).result.source_digest;")
        ui.click('#settings-kb-merge-plan')
        base.wait_for('conservative merge update plan completed', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.merge.plan'&&x.result&&x.params.update&&Object.keys(x.params.update).length===0);"))
        ui.check('merge update plan binds historical target and exact base revision without local mappings', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result);
          const unit=call?.result.units.find(u=>u.kind==='item'&&u.source_ref===""" + json.dumps(graph_grand_id) + """);
          return !!call && Object.keys(call.params).sort().join(',')==='expected_source_digest,source_scope,target_scope,update'
            && call.params.expected_source_digest===""" + json.dumps(merge_update_source_digest) + """
            && Object.keys(call.params.update).length===0 && !Object.hasOwn(call.params,'item_mappings')
            && call.result.actions.update>0 && call.result.actions.conflict===0
            && !!unit && unit.kind==='item' && unit.action==='update'
            && unit.target_id===""" + json.dumps(merge_update_target_id) + """
            && unit.base_target_revision===""" + json.dumps(merge_update_base_revision) + """
            && document.querySelector('#settings-kb-merge-plan-meta').textContent.includes('update')
            && document.querySelector('#settings-kb-merge-units').textContent.includes('base_target_revision');
        })()""")
        merge_update_job = ui.js(
            "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.job.id;")
        merge_update_digest = ui.js(
            "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.plan'&&x.result).result.plan_digest;")
        ui.navigate_panel('#settings-kb-merge-plan-meta')
        ui.js("document.querySelector('#settings-kb-merge-plan-meta').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'desktop-dialog-kb-merge-update-plan', 1440, 1000, verify=False)
        ui.driver.set_window_rect(width=438, height=900)
        ui.navigate_panel('#settings-kb-merge-plan-meta')
        ui.js("const s=document.querySelector('#settings-tabs'),b=document.querySelector('#settings-tab-kb');const sr=s.getBoundingClientRect(),br=b.getBoundingClientRect();if(br.right>sr.right)s.scrollLeft+=br.right-sr.right;else if(br.left<sr.left)s.scrollLeft-=sr.left-br.left;document.querySelector('#settings-kb-merge-plan-meta').scrollIntoView({block:'start'});return true;")
        time.sleep(0.2)
        ui.snapshot(output, 'narrow-dialog-kb-merge-update-plan', 438, 900, verify=False)
        ui.check('438px populated merge update plan exposes CAS and actions without overflow', """(() => {
          const details=document.querySelector('#settings-kb-merge-details');
          const units=document.querySelector('#settings-kb-merge-units');
          return details.scrollWidth<=details.clientWidth+1 && units.scrollWidth<=units.clientWidth+1
            && document.documentElement.scrollWidth<=window.innerWidth+1
            && document.querySelector('#settings-kb-merge-plan-meta').textContent.includes('update')
            && units.textContent.includes('base_target_revision') && units.textContent.includes('update');
        })()""")
        ui.driver.set_window_rect(width=1440, height=1000)
        time.sleep(0.2)
        ui.click('#settings-kb-merge-apply')
        base.wait_for('conservative merge update apply completed', lambda: ui.js(
            "const a=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result&&x.params.job_id===" + json.dumps(merge_update_job) + ");return !!a&&a.result.job.status==='completed';"))
        ui.check('merge update apply uses only Core job id and plan digest', """(() => {
          const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.merge.apply'&&x.result);
          return !!call && Object.keys(call.params).sort().join(',')==='confirm,job_id,plan_digest'
            && call.params.job_id===""" + json.dumps(merge_update_job) + """
            && call.params.plan_digest===""" + json.dumps(merge_update_digest) + """
            && call.params.confirm===true && call.result.job.status==='completed'
            && call.result.job.plan_digest===call.params.plan_digest
            && !Object.hasOwn(call.params,'item_mappings') && !Object.hasOwn(call.params,'update');
        })()""")
        ui.js("const s=document.querySelector('#settings-kb-scope');s.value='global';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('updated global Graph grand visible', lambda: ui.js(
            "return document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
        graph_select_item('Graph grand')
        base.wait_for('updated global Graph grand detail loaded', lambda: ui.js(
            "const g=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global');return !!g&&g.result.item.body==='Graph body for Graph grand updated by conservative merge';"))
        ui.check('conservative update preserves target identity and independent evidence with one revision increment', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result&&x.params.scope==='global');
          const evidence=get?.result.item.evidence||[];
          return !!get && get.result.item.id===""" + json.dumps(merge_update_target_id) + """
            && get.result.item.revision===""" + json.dumps(merge_update_base_revision) + """+1
            && get.result.item.body==='Graph body for Graph grand updated by conservative merge'
            && evidence.length===2
            && evidence.some(e=>e.locator==='https://example.test/global-independent-evidence')
            && evidence.some(e=>e.locator==='https://example.test/source-update-evidence');
        })()""")
        ui.check('merge update leaves no browser-authored item mapping anywhere', """(() => {
          return window.smokeObservations.rpc.filter(x=>x.method==='kb.merge.preview'||x.method==='kb.merge.plan'||x.method==='kb.merge.apply')
            .every(x=>!Object.hasOwn(x.params??{},'item_mappings'));
        })()""")
        # A second real tab shares the login cookie and client reference, but
        # owns its own KB cache. Observe actual Core frames without fabricating
        # events, requests or application state.
        revocation_primary = ui.driver.current_window_handle
        ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
        base.wait_for('peer Grant tab created', lambda: len(ui.driver.window_handles) == 2)
        revocation_peer = next(handle for handle in ui.driver.window_handles if handle != revocation_primary)
        ui.driver.switch_to_window(revocation_peer)
        base.wait_for('peer Grant tab authenticated', lambda: ui.js(
            "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
        observe(ui)
        ui.open_workspace_settings(js=True)
        ui.click('#settings-tab-kb')
        base.wait_for('peer workspace KB ready', lambda: ui.js(
            "return document.querySelector('#settings-kb-summary').textContent.includes('workspace')&&!document.querySelector('#settings-kb-refresh').disabled;"))
        ui.select('#settings-kb-scope', 'global')
        base.wait_for('peer global item ready', lambda: ui.js(
            "return document.querySelector('#settings-kb-items').textContent.includes('Graph grand');"))
        graph_select_item('Graph grand')
        ui.check('peer tab holds its own global body copy', "document.querySelector('#settings-kb-item-body').value==='Graph body for Graph grand updated by conservative merge'")
        ui.type('#settings-kb-item-body', ' unsaved peer edit')
        with fixture.lock:
            revocation_requests_before = fixture.count
        ui.driver.switch_to_window(revocation_primary)
        current_read_grant = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='grant.list'&&x.result)?.result.grants.find(x=>x.scope==='read')?.grant_id;")
        base.require(isinstance(current_read_grant, str), 'global read grant must be observed before revocation')
        ui.select('#settings-kb-grant-select', current_read_grant)
        ui.click('#settings-kb-grant-revoke')
        base.wait_for('global body read grant revoked', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='grant.revoke'&&x.result?.revoked&&x.params.grant_id===" + json.dumps(current_read_grant) + ");"))
        ui.check('revocation purges global body summary list and copied edit fields', """(() => {
          return document.querySelector('#settings-kb-summary').textContent==='尚未读取。'
            && !document.querySelector('#settings-kb-items').textContent.includes('Graph grand')
            && document.querySelector('#settings-kb-item-detail-json').textContent===''
            && document.querySelector('#settings-kb-item-body').value===''
            && document.querySelector('#settings-kb-item-title').value===''
            && document.querySelector('#settings-kb-item-detail').hidden;
        })()""")
        ui.driver.switch_to_window(revocation_peer)
        ui.check('peer tab receives the actual client Grant revocation event', "window.smokeObservations.grantEvents.some(e=>e.grant_id===" + json.dumps(current_read_grant) + "&&e.scope==='read'&&e.target==='global')")
        ui.check('peer revocation clears body and unsaved copies without another mutation', """(() => {
          return document.querySelector('#settings-kb-summary').textContent==='尚未读取。'
            && !document.querySelector('#settings-kb-items').textContent.includes('Graph grand')
            && document.querySelector('#settings-kb-item-detail-json').textContent===''
            && document.querySelector('#settings-kb-item-body').value===''
            && document.querySelector('#settings-kb-item-title').value===''
            && document.querySelector('#settings-kb-item-detail').hidden
            && !window.smokeObservations.rpc.some(x=>x.method==='grant.revoke'||x.method==='grant.grant');
        })()""")
        ui.js("document.querySelector('#settings-kb-summary').scrollIntoView({block:'start'});return true;")
        ui.snapshot(output, 'desktop-dialog-kb-peer-revoked', 1440, 1000, follow_bottom=False)
        ui.snapshot(output, 'narrow-dialog-kb-peer-revoked', 438, 900, follow_bottom=False)
        ui.driver.close()
        ui.driver.switch_to_window(revocation_primary)
        count(revocation_requests_before, 'two-window revocation adds no model requests')
        ui.js("document.querySelector('#settings-kb-grants').scrollIntoView({block:'start'});return true;")
        ui.snapshot(output, 'desktop-dialog-kb-revoked', 1440, 1000, follow_bottom=False)
        ui.snapshot(output, 'narrow-dialog-kb-revoked', 438, 900, follow_bottom=False)
        ui.click('#settings-kb-grant-read')
        ui.check('regrant read leaves old body cleared until explicit refresh', """(() => {
          const grants=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='grant.list'&&x.result)?.result.grants||[];
          return grants.some(x=>x.scope==='read')&&!document.querySelector('#settings-kb-refresh').disabled
            && document.querySelector('#settings-kb-item-detail-json').textContent===''
            && document.querySelector('#settings-kb-item-body').value==='';
        })()""")
        ui.click('#settings-kb-refresh')
        report['grant_revocation'] = {'global_body_cleared':True, 'copied_fields_cleared':True,
                                    'merge_cache_cleared':True, 'explicit_regrant_refresh':True,
                                    'peer_notification_received':True, 'peer_copies_cleared':True,
                                    'peer_mutations':0, 'model_request_delta':0,
                                    'real_provider_calls':0}
        base.wait_for('merge target global visible', lambda: ui.js(
            "return document.querySelector('#settings-kb-summary').textContent.includes('global')&&document.querySelector('#settings-kb-items').textContent.includes('Graph root');"))
        ui.check('merge target global contains created items while merge is hidden outside workspace', """(() => {
          return document.querySelector('#settings-kb-merge-details').hidden===true
            && document.querySelector('#settings-kb-items').textContent.includes('Graph root')
            && !window.smokeObservations.rpc.some(x=>x.method==='kb.merge.plan'&&x.params.source_scope!=='workspace');
        })()""")
        ui.click('#settings-collapse-all')
        ui.check('collapse-all folds help and advanced details while retaining active tabs', """(() => {
          const details=[...document.querySelectorAll('#settings-dialog details:not([data-tab-panel])')];
          const kb=[...document.querySelectorAll('#settings-panel-kb details:not([data-tab-panel])')];
          return details.length>0 && details.every(item=>item.open===false)
            && kb.length>0 && kb.every(item=>item.open===false);
        })()""")
        if 'ingress.settings.get' in caps_now:
            plugin_mark = ui.js('return window.smokeObservations.rpc.length;')
            ui.click('#settings-tab-ingress')
            plugin_help = '#settings-plugin-status-placeholder [aria-controls="settings-plugin-status-help"]'
            ui.click(plugin_help)
            ui.check('native plugin help explains the read-only view without adding an operation', """(() => {
              const box=document.querySelector('#settings-plugin-status-placeholder');
              const help=box?.querySelector('#settings-plugin-status-help');
              const trigger=box?.querySelector('button[data-field-help][aria-controls="settings-plugin-status-help"]');
              const operations=[...(box?.querySelectorAll('button')||[])].filter(b=>b!==trigger);
              return box?.closest('details')?.open===true && trigger?.getAttribute('aria-expanded')==='true'
                && help?.hidden===false && help.getClientRects().length>0 && getComputedStyle(help).visibility==='visible'
                && help.getAttribute('role')==='note' && help.textContent.includes('重启次数耗尽后进入失败终态')
                && help.textContent.includes('已由 Core 脱敏')
                && operations.map(b=>b.id).sort().join(',')==='settings-plugin-status-refresh,settings-plugin-status-restart'
                && operations.every(b=>!/(安装|升级|marketplace|停止|移除)/i.test(b.textContent))
                && !box.closest('#settings-panel-ingress')?.querySelector('[data-plugin-lifecycle]');
            })()""")
            # A pinned note can cover the refresh button in the scrolled viewport.
            ui.click(plugin_help)
            status_reply = None
            if 'plugin.status' in caps_now:
                base.wait_for('initial plugin status is ready for an explicit refresh', lambda: ui.js(
                    "return window.smokeObservations.rpc.some(c=>c.method==='plugin.status'&&c.http===200&&c.result)"
                    "&&!document.querySelector('#settings-plugin-status-refresh').disabled;"))
                refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
                ui.click('#settings-plugin-status-refresh')
                status_reply = ui.check('fresh plugin status projects the current read-only snapshot and restart eligibility', """(() => {
                  const calls=window.smokeObservations.rpc.slice(""" + str(refresh_mark) + """).filter(c=>c.method==='plugin.status');
                  const get=calls[0], s=get?.result, canRestart=""" + json.dumps('plugin.restart' in caps_now) + """;
                  const phases={starting:'启动中',running:'运行中',restarting:'重启中',stopped:'已停止',failed:'失败'};
                  const summary=document.querySelector('#settings-plugin-status-summary');
                  const list=document.querySelector('#settings-plugin-list');
                  const refresh=document.querySelector('#settings-plugin-status-refresh');
                  const restart=document.querySelector('#settings-plugin-status-restart');
                  const note=document.querySelector('#settings-plugin-status-note');
                  const visible=e=>e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible';
                  if (calls.length!==1 || get.http!==200 || !get.params || Object.keys(get.params).length!==0
                      || s?.read_only!==true || !Object.hasOwn(phases,s.state) || !Array.isArray(s.plugins)
                      || !visible(summary) || !summary.textContent.startsWith('状态：'+phases[s.state])
                      || !summary.textContent.includes('只读快照：是')
                      || (s.restart_attempt!=null&&!summary.textContent.includes('重启次数：'+s.restart_attempt))
                      || !note?.classList.contains('is-ok') || !visible(refresh) || refresh.disabled
                      || !restart || restart.hidden!==!canRestart || Boolean(visible(restart))!==canRestart
                      || restart.disabled!==!(canRestart && s.restart_supported===true)) return false;
                  const cards=list.querySelectorAll(':scope > .settings-plugin-item');
                  if (cards.length!==s.plugins.length || (s.state==='failed' && cards.length!==0)) return false;
                  if (!cards.length) {
                    const empty=list.querySelector(':scope > .empty');
                    const copy=s.state==='failed'?'插件重启次数已耗尽，当前无可用插件，不会自动重试。'
                      :'插件尚未就绪时列表可能为空；这里只显示当前托管插件。';
                    return s.state!=='running' && visible(empty) && empty.textContent.startsWith(copy)
                      && !list.textContent.includes('接入地址：') ? get : false;
                  }
                  const fallback='不可得（已脱敏）';
                  return s.plugins.every((plugin,i)=>{
                    const row=cards[i], {endpoint,authentication}=plugin;
                    return typeof plugin.instance_id==='string' && plugin.instance_id.length>0 && visible(row)
                      && plugin.state===s.state && row.querySelector('strong')?.textContent===(plugin.name??plugin.instance_id)
                      && [...row.querySelectorAll('.badge')].some(b=>b.textContent===phases[s.state])
                      && row.textContent.includes('实例标识：'+plugin.instance_id+' · 重启次数：'+plugin.restart_attempt)
                      && (endpoint==null || (typeof endpoint==='string' && !/[@?#\x00-\x1f\x7f-\x9f]/.test(endpoint)))
                      && (authentication==null || (typeof authentication==='string' && /^[a-z0-9_.-]{1,64}$/i.test(authentication))
                        || authentication==='<authentication label unavailable>')
                      && row.textContent.includes('已由 Core 脱敏')
                      && row.textContent.includes('接入地址：'+(endpoint??fallback)+' · 认证方式：'+(authentication??fallback));
                  }) ? get : false;
                })()""")['result']
            else:
                ui.check('unsupported plugin status is visible without offering refresh or restart', """(() => {
                  const summary=document.querySelector('#settings-plugin-status-summary');
                  const refresh=document.querySelector('#settings-plugin-status-refresh');
                  const restart=document.querySelector('#settings-plugin-status-restart');
                  return summary?.getClientRects().length>0 && summary.textContent==='Core 不支持读取插件状态。'
                    && refresh?.disabled===true && restart?.hidden===true && restart.disabled;
                })()""")
            plugin_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).map(c=>c.method)"
                                  ".filter(m=>m.startsWith('plugin.')||m.startsWith('ingress.'));", plugin_mark)
            base.require(all(m in ('ingress.info', 'ingress.settings.get', 'plugin.status') for m in plugin_calls)
                         and ('plugin.status' in plugin_calls) == (status_reply is not None),
                         'read-only plugin status sent a lifecycle action, write or unsupported status request')
            report['plugin_status_read'] = {
                'state': status_reply['state'] if status_reply is not None else 'unsupported',
                'instance_ids': [p['instance_id'] for p in status_reply['plugins']] if status_reply is not None else [],
                'explicit_refresh_reads': int(status_reply is not None), 'methods': plugin_calls,
            }
        ui.click('#settings-tab-runtime')
        ui.check('runtime is locked before Harness reset', runtime_locked)
        ui.click('#settings-runtime-edit-toggle')
        ui.click('#settings-reset')
        ui.check('harness settings reset restores startup config', """(() => {
          const s=document.querySelector('#settings-status');
          return s.classList.contains('is-ok') && s.textContent.includes('已恢复') &&
            document.querySelector('#settings-system-source').textContent.includes('服务端启动配置') &&
            document.querySelector('#settings-runtime-max-steps').value===""" + json.dumps(runtime_original) + """ &&
            document.querySelector('#settings-restart-banner').hidden;
        })()""")
        ui.click('#settings-close')
        count(expected_requests, 'harness settings read/save/reset did not call model or probe', 1)
        report['harness_settings'] = {
            'tabs': 6,
            'read_only_load': True,
            'saved_revision': revision_before,
            'runtime_max_steps_saved': 34,
            'writes': {'save': 1, 'reset': 1},
        }
    ui.check('session hash is current and secret-free', """(() => {
      const selected=document.querySelector('#session-list .session-item.is-selected');
      const id=selected?.dataset.sessionId;
      return !!id && location.hash==='#session='+id &&
        !/(token|secret|api[_-]?key|password)/i.test(location.hash);
    })()""")

    if os.environ.get('PA_SMOKE_DEEP') == '1':
        try:
            # Deep real-browser settings scenarios. These checks are appended after the
            # historical 125 so the original sequence stays unchanged.
            def debug_context(label):
                info = {'label': label, 'stage': report.get('stage')}
                try:
                    info['url'] = ui.driver.current_url
                except Exception as error:
                    info['url_error'] = type(error).__name__ + ': ' + str(error)
                try:
                    info['url_via_js'] = ui.js('return location.href;')
                except Exception as error:
                    info['url_via_js_error'] = type(error).__name__ + ': ' + str(error)
                try:
                    info['handles'] = len(ui.driver.window_handles)
                    info['current_handle'] = ui.driver.current_window_handle
                except Exception as error:
                    info['handles_error'] = type(error).__name__ + ': ' + str(error)
                try:
                    alert = ui.driver.switch_to_alert()
                    info['alert_text'] = alert.text
                    alert.dismiss()
                except Exception:
                    info['alert_text'] = None
                try:
                    info['dialog_open'] = ui.js(
                        "return document.querySelector('#settings-dialog')?.open ?? null;")
                except Exception as error:
                    info['dialog_probe_error'] = type(error).__name__ + ': ' + str(error)
                report.setdefault('deep_debug', []).append(info)
                return info

            ui.report['stage'] = 'restore native confirm'
            debug_context('before restore native confirm')
            try:
                ui.js("if(window.__smokeNativeConfirm)window.confirm=window.__smokeNativeConfirm;return typeof window.confirm;")
            except Exception as error:
                debug_context('restore native confirm failed')
                raise RuntimeError('restore native confirm: ' + type(error).__name__ + ': ' + str(error)) from error
            deep = {'native_confirm_restored': True}

            def set_input(selector, value):
                script = ("const e=document.querySelector(" + json.dumps(selector) + ");if(!e)return false;"
                          "e.value=" + json.dumps(str(value)) + ";e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
                return ui.js(script)

            def wait_status(fragment):
                base.wait_for('deep settings status ' + fragment,
                              lambda: fragment in (ui.js("return document.querySelector('#settings-status')?.textContent||''")))

            def click_js(selector):
                ui.report['stage'] = 'deep js click ' + selector
                check = "const e=document.querySelector(" + json.dumps(selector) + ");return !!e&&!e.disabled&&e.getClientRects().length>0;"
                try:
                    base.wait_for('deep click ' + selector, lambda: ui.js(check))
                except Exception as error:
                    raise RuntimeError('deep js click ' + selector + ' wait failed: ' + type(error).__name__ + ': ' + str(error)) from error
                try:
                    ui.js("const e=document.querySelector(" + json.dumps(selector) + ");if(e)e.click();return true;")
                except Exception as error:
                    raise RuntimeError('deep js click ' + selector + ' action failed: ' + type(error).__name__ + ': ' + str(error)) from error

            def context_info(label):
                info = {'label': label, 'stage': report.get('stage')}
                try:
                    info['url'] = ui.driver.current_url
                except Exception as error:
                    info['url_error'] = type(error).__name__ + ': ' + str(error)
                try:
                    info['url_via_js'] = ui.js('return location.href;')
                except Exception as error:
                    info['url_via_js_error'] = type(error).__name__ + ': ' + str(error)
                try:
                    info['handles'] = len(ui.driver.window_handles)
                    info['current_handle'] = ui.driver.current_window_handle
                except Exception as error:
                    info['handles_error'] = type(error).__name__ + ': ' + str(error)
                try:
                    alert = ui.driver.switch_to_alert()
                    info['alert_text'] = alert.text
                    alert.dismiss()
                except Exception:
                    info['alert_text'] = None
                try:
                    info['dialog_open'] = ui.js(
                        "return document.querySelector('#settings-dialog')?.open ?? null;")
                except Exception as error:
                    info['dialog_probe_error'] = type(error).__name__ + ': ' + str(error)
                report.setdefault('deep_debug', []).append(info)
                return info

            def ensure_tab(tab):
                selector = '#settings-tab-' + tab
                check = "const e=document.querySelector(" + json.dumps(selector) + ");return !!e&&e.getAttribute('aria-selected')==='true';"
                try:
                    selected = ui.js(check)
                except Exception as error:
                    context_info('ensure_tab ' + tab)
                    raise RuntimeError('ensure_tab ' + tab + ': ' + type(error).__name__ + ': ' + str(error)) from error
                if not selected:
                    click_js(selector)

            def open_second_tab():
                first = ui.driver.current_window_handle
                ui.driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
                base.wait_for('second settings tab created', lambda: len(ui.driver.window_handles) == 2)
                second = next(handle for handle in ui.driver.window_handles if handle != first)
                ui.driver.switch_to_window(second)
                base.wait_for('second settings tab authenticated', lambda: ui.js(
                    "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden"
                    "&&document.querySelector('#settings-btn')&&!document.querySelector('#settings-btn').hidden;"))
                return first, second

            def close_second_tab(first):
                ui.driver.close()
                ui.driver.switch_to_window(first)
                time.sleep(0.25)

            def provider_name():
                return ui.js("const e=document.querySelector('#settings-providers input[id$=\"-name\"]');return e?e.value:null;")

            def set_provider_name(value):
                script = ("const e=document.querySelector('#settings-providers input[id$=\"-name\"]');if(!e)return false;"
                          "e.value=" + json.dumps(str(value)) + ";e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
                return ui.js(script)

            # A loads harness revision R; B saves R+1; A's stale save must conflict.
            ui.open_workspace_settings(js=True)
            ensure_tab('runtime')
            try:
                base.wait_for('A harness revision loaded', lambda: ui.js(
                    "return document.querySelector('#settings-runtime-max-steps').value.length>0"
                    "&&document.querySelector('#settings-status').classList.contains('is-ok');"))
            except Exception as error:
                debug_context('A harness revision wait failed')
                raise RuntimeError('A harness revision wait: ' + type(error).__name__ + ': ' + str(error)) from error
            a_harness_rev = ui.js("return document.querySelector('#settings-system-revision').textContent;")
            a_harness_original = ui.js("return document.querySelector('#settings-runtime-max-steps').value;")
            a_handle, b_handle = open_second_tab()
            ui.open_workspace_settings(js=True)
            ensure_tab('runtime')
            base.wait_for('B harness revision loaded', lambda: ui.js(
                "return document.querySelector('#settings-runtime-max-steps').value.length>0"
                "&&document.querySelector('#settings-panel-runtime').hidden===false;"))
            set_input('#settings-runtime-max-steps', '35')
            click_js('#settings-save')
            wait_status('已保存 Harness 设置')
            close_second_tab(a_handle)
            set_input('#settings-runtime-max-steps', '36')
            click_js('#settings-save')
            ui.check('stale harness save is rejected and keeps the draft', """(() => {
              const s=document.querySelector('#settings-status');
              return s.classList.contains('is-error') && s.textContent.includes('设置已在其他窗口更新')
                && document.querySelector('#settings-runtime-max-steps').value==='36'
                && document.querySelector('#settings-dirty').textContent.includes('未保存');
            })()""")
            click_js('#settings-reload')
            ui.check('harness reload adopts the newer revision', """(() => {
              const s=document.querySelector('#settings-status');
              return s.classList.contains('is-ok') && document.querySelector('#settings-runtime-max-steps').value==='35'
                && document.querySelector('#settings-system-revision').textContent!==""" + json.dumps(a_harness_rev) + """;
            })()""")
            set_input('#settings-runtime-max-steps', '36')
            click_js('#settings-save')
            wait_status('已保存 Harness 设置')
            ui.check('harness save after reload succeeds with the new revision',
                     "document.querySelector('#settings-runtime-max-steps').value==='36'"
                     "&&document.querySelector('#settings-status').classList.contains('is-ok')")
            ui.schedule_click('#settings-reset')
            ui.take_alert(accept=True)
            wait_status('已恢复服务端启动 Harness 配置')
            ui.check('harness reset after conflict restores the startup config', """(() => {
              const s=document.querySelector('#settings-status');
              return s.classList.contains('is-ok') && s.textContent.includes('已恢复')
                && document.querySelector('#settings-runtime-max-steps').value===""" + json.dumps(a_harness_original) + """
                && document.querySelector('#settings-system-source').textContent.includes('服务端启动配置')
                && document.querySelector('#settings-restart-banner').hidden;
            })()""")
            deep['harness_conflict'] = {'revision_before': a_harness_rev, 'draft_after_conflict': '36'}

            # Provider CAS is content-addressed. The scenario is gated on the backend
            # returning a revision; if an older core omits it, this is an explicit skip.
            ensure_tab('provider')
            base.wait_for('A provider panel loaded', lambda: ui.js(
                "return document.querySelectorAll('#settings-providers .settings-provider').length>0;"))
            base.wait_for('A provider revision loaded', lambda: ui.js(
                "return document.querySelector('#settings-source').textContent.includes('provider-catalog.json');"))
            provider_revision = ui.js("const e=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);return e?.result?.revision;")
            provider_original = provider_name()
            if isinstance(provider_revision, str) and provider_revision:
                a_handle, b_handle = open_second_tab()
                ui.open_workspace_settings(js=True)
                base.wait_for('B provider panel loaded', lambda: ui.js(
                    "return document.querySelectorAll('#settings-providers .settings-provider').length>0;"))
                set_provider_name('B conflict provider')
                click_js('#settings-save')
                wait_status('已保存服务商设置')
                close_second_tab(a_handle)
                set_provider_name('A stale provider')
                click_js('#settings-save')
                ui.check('stale provider save is rejected and keeps the draft', """(() => {
                  const s=document.querySelector('#settings-status');
                  return s.classList.contains('is-error') && s.textContent.includes('设置已在其他窗口更新')
                    && document.querySelector('#settings-providers input[id$="-name"]').value==='A stale provider';
                })()""")
                click_js('#settings-reload')
                ui.check('provider reload adopts the newer revision',
                         "document.querySelector('#settings-providers input[id$=\"-name\"]').value==='B conflict provider'"
                         "&&document.querySelector('#settings-status').classList.contains('is-ok')")
                set_provider_name('A after reload')
                click_js('#settings-save')
                wait_status('已保存服务商设置')
                ui.check('provider save after reload succeeds with the new revision',
                         "document.querySelector('#settings-providers input[id$=\"-name\"]').value==='A after reload'"
                         "&&document.querySelector('#settings-status').classList.contains('is-ok')")
                ui.schedule_click('#settings-reset')
                ui.take_alert(accept=True)
                wait_status('已恢复服务端启动配置')
                ui.check('provider reset after conflict restores the startup catalog',
                         "document.querySelector('#settings-providers input[id$=\"-name\"]').value===" + json.dumps(provider_original) + ""
                         "&&document.querySelector('#settings-source').textContent.includes('provider-catalog.json')")
                # Domain validation failures also use CONFLICT. They must not be
                # mislabeled as an other-window revision mismatch.
                ui.js("""window.__providerDefaultRevision=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result)?.result?.revision;
const card=document.querySelector('#settings-providers .settings-provider');
if(card.querySelector('.settings-provider-body').hidden)card.querySelector('.settings-provider-toggle').click();
const profile=document.querySelector('#settings-providers select[id$="-profile"]');window.__imageOriginalProfile=profile.value;profile.value='deep_seek';profile.dispatchEvent(new Event('change',{bubbles:true}));
const model=document.querySelector('#settings-providers .settings-model');
for(const [suffix,checked] of [['-vision',true],['-vision_enabled',true]]){
  const input=model.querySelector('input[id$="'+suffix+'"]');
  if(!input)return false;
  input.checked=checked;input.dispatchEvent(new Event('change',{bubbles:true}));
}
window.__providerDefaultStart=window.smokeObservations.rpc.length;
return true;""")
                ui.click('#settings-save')
                base.wait_for('provider default configuration rejection', lambda: ui.js(
                    "return document.querySelector('#settings-status').textContent.includes('chat_vision_configuration');"))
                ui.check('provider invalid default is a configuration error, not a stale revision', """(() => {
                  const s=document.querySelector('#settings-status');
                  const entries=window.smokeObservations.rpc.slice(window.__providerDefaultStart);
                  return s.classList.contains('is-error') && s.textContent.includes('chat_vision_configuration')
                    && !s.textContent.includes('设置已在其他窗口更新')
                    && entries.filter(x=>x.method==='provider.settings.save').length===1
                    && entries.every(x=>x.method!=='provider.settings.get')
                    && document.querySelector('#settings-dialog').open
                    && document.querySelector('#settings-dirty').textContent.includes('未保存');
                })()""")
                ui.js("""
const profile=document.querySelector('#settings-providers select[id$="-profile"]');profile.value=window.__imageOriginalProfile;profile.dispatchEvent(new Event('change',{bubbles:true}));
const model=document.querySelector('#settings-providers .settings-model');
for(const suffix of ['-vision','-vision_enabled']){
  const input=model.querySelector('input[id$="'+suffix+'"]');input.checked=false;
  input.dispatchEvent(new Event('change',{bubbles:true}));
}
return true;""")
                # Correcting the rejected values can return to the saved draft.
                # Make a real edit before testing the next write on that revision.
                set_provider_name('Corrected provider')
                provider_scroll_top = ui.set_settings_scroll(120)
                ui.click('#settings-save')
                wait_status('已保存服务商设置')
                ui.check('corrected default saves without reload and preserves settings layout', """(() => {
                  const card=document.querySelector('#settings-providers .settings-provider');
                  return document.querySelector('#settings-status').classList.contains('is-ok')
                    && !card.querySelector('.settings-provider-body').hidden
                    && document.querySelector('#settings-dialog > .settings-body').scrollTop===""" + json.dumps(provider_scroll_top) + """
                    && document.querySelector('#settings-dialog').open;
                })()""")

                # Change the default model twice, then the default Provider twice.
                # Every successful save must use the revision from its own fresh GET.
                ui.click('#settings-providers .settings-provider .settings-models-head button')
                new_model_id = ui.js("""const models=[...document.querySelectorAll('#settings-providers .settings-provider .settings-model')];
return models.at(-1)?.querySelector('input[id$="-id"]')?.value;""")
                base.require(isinstance(new_model_id, str) and bool(new_model_id), 'new default model id')
                ui.select('#settings-default-model', new_model_id)
                ui.click('#settings-save')
                wait_status('已保存服务商设置')
                ui.check('new default model survives save and fresh editable reload', """(() => {
                  const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
                  return get?.result?.catalog?.default?.model_id===""" + json.dumps(new_model_id) + """
                    && document.querySelector('#settings-default-model').value===""" + json.dumps(new_model_id) + """
                    && document.querySelector('#settings-default-provider').value==='legacy';
                })()""")
                ui.select('#settings-default-model', 'default')
                ui.click('#settings-save')
                wait_status('已保存服务商设置')
                ui.check('default model can be changed back with the next fresh revision',
                         "document.querySelector('#settings-default-model').value==='default'")

                ui.click('#settings-add-provider')
                new_provider_id = ui.js("""const cards=[...document.querySelectorAll('#settings-providers .settings-provider')];
return cards.at(-1)?.querySelector('input[id$="-id"]')?.value;""")
                base.require(isinstance(new_provider_id, str) and bool(new_provider_id), 'new default Provider id')
                ui.select('#settings-default-provider', new_provider_id)
                ui.click('#settings-save')
                wait_status('已保存服务商设置')
                ui.check('new default Provider survives save and fresh editable reload', """(() => {
                  const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='provider.settings.get'&&x.result);
                  return get?.result?.catalog?.default?.provider_id===""" + json.dumps(new_provider_id) + """
                    && document.querySelector('#settings-default-provider').value===""" + json.dumps(new_provider_id) + """
                    && document.querySelector('#settings-default-model').value===get.result.catalog.default.model_id;
                })()""")
                ui.select('#settings-default-provider', 'legacy')
                ui.click('#settings-save')
                wait_status('已保存服务商设置')
                ui.check('default Provider can be changed back with the next fresh revision',
                         "document.querySelector('#settings-default-provider').value==='legacy'&&document.querySelector('#settings-default-model').value==='default'")
                ui.driver.set_window_rect(width=420, height=900); time.sleep(0.35)
                ui.check('420px default Provider/model editor stays contained after consecutive saves', """(() => {
                  const dialog=document.querySelector('#settings-dialog'),body=dialog.querySelector(':scope > .settings-body');
                  return dialog.open && dialog.getBoundingClientRect().width<=window.innerWidth
                    && dialog.scrollWidth<=dialog.clientWidth+1 && body.clientWidth>0 && body.scrollWidth<=body.clientWidth+1
                    && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
                    && document.querySelector('#settings-default-provider').value==='legacy'
                    && document.querySelector('#settings-default-model').value==='default';
                })()""")
                ui.snapshot(output, 'deep-provider-defaults-420', 420, 900, verify=False)
                ui.driver.set_window_rect(width=1440, height=1000); time.sleep(0.25)
                ui.check('provider configuration rejection preserves revision and consecutive saves advance it', """(() => {
                  let expected=window.__providerDefaultRevision, rejected=0, succeeded=0, gets=0;
                  const entries=window.smokeObservations.rpc.slice(window.__providerDefaultStart);
                  const saves=entries.filter(x=>x.method==='provider.settings.save');
                  for(const entry of entries){
                    if(entry.method==='provider.settings.get'&&entry.result){expected=entry.result.revision;gets++;}
                    if(entry.method==='provider.settings.save'){
                      if(entry.params.expected_revision!==expected)return false;
                      if(entry.result)succeeded++;else rejected++;
                    }
                  }
                  return saves.length===6 && rejected===1 && succeeded===5 && gets===5;
                })()""")
                deep['provider_default_saves'] = {'configuration_rejections': 1, 'successful_saves': 5,
                    'default_model_id': new_model_id, 'added_provider_id': new_provider_id}
                ui.schedule_click('#settings-reset')
                ui.take_alert(accept=True)
                wait_status('已恢复服务端启动配置')
                deep['provider_conflict'] = {'revision_before': provider_revision, 'tested': True}
            else:
                report['checks'].append('provider settings revision conflict skipped (backend revision absent)')
                deep['provider_conflict'] = 'skipped: backend revision absent'

            # Tools save requires a second, explicit confirmation; the restart banner is
            # rendered outside the Tools panel and must survive tab switches.
            ensure_tab('tools')
            base.wait_for('deep tools panel loaded', lambda: ui.js(
                "return document.querySelector('#settings-tools-timeout-ms').value.length>0;"))
            tools_original = ui.js("return document.querySelector('#settings-tools-timeout-ms').value;")
            set_input('#settings-tools-timeout-ms', '30001')
            ui.schedule_click('#settings-save')
            tools_alert = ui.take_alert(accept=True)
            wait_status('已保存 Harness 设置')
            base.wait_for('tools restart banner visible', lambda: ui.js(
                "return !document.querySelector('#settings-restart-banner').hidden;"))
            ui.check('tools save uses native confirmation and shows restart banner', """(() => {
              const b=document.querySelector('#settings-restart-banner');
              return !b.hidden && b.textContent.includes('需要重启 Core')
                && document.querySelector('#settings-tools-timeout-ms').value==='30001'
                && document.querySelector('#settings-status').classList.contains('is-ok');
            })()""")
            ensure_tab('runtime')
            ui.check('tools restart banner persists across a tab switch', """(() => {
              const b=document.querySelector('#settings-restart-banner');
              return !b.hidden && b.textContent.includes('需要重启 Core')
                && document.querySelector('#settings-panel-runtime').hidden===false;
            })()""")
            ui.schedule_click('#settings-reset')
            ui.take_alert(accept=True)
            wait_status('已恢复服务端启动 Harness 配置')
            ui.check('tools reset clears restart banner and restores timeout',
                     "document.querySelector('#settings-restart-banner').hidden"
                     "&&document.querySelector('#settings-tools-timeout-ms').value===" + json.dumps(tools_original) + "")
            deep['tools_restart'] = {'native_confirmation': bool(tools_alert), 'banner': True}

            # Navigation and close retain drafts. Only explicit discard confirms.
            ensure_tab('runtime')
            set_input('#settings-runtime-max-steps', '37')
            ui.click('#settings-tab-prompts')
            ui.check('tab navigation keeps runtime draft without confirmation',
                     "document.querySelector('#settings-tab-prompts').getAttribute('aria-selected')==='true'&&document.querySelector('#settings-runtime-max-steps').value==='37'")
            ensure_tab('runtime')
            ui.click('#settings-close')
            ui.check('close retains draft and closes the settings dialog',
                     "!document.querySelector('#settings-dialog').open")
            ui.open_workspace_settings(js=True)
            ensure_tab('runtime')
            ui.check('reopening restores runtime draft',
                     "document.querySelector('#settings-runtime-max-steps').value==='37'&&document.querySelector('#settings-dirty').textContent.includes('未保存')")
            ui.js("document.querySelector('#settings-dialog').dispatchEvent(new Event('cancel',{cancelable:true}));return true;")
            ui.check('Escape closes while retaining draft', "!document.querySelector('#settings-dialog').open")
            ui.open_workspace_settings(js=True)
            ensure_tab('runtime')
            ui.js("document.querySelector('#settings-dialog').click();return true;")
            ui.check('backdrop and border gestures never close the settings editor',
                     "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-runtime-max-steps').value==='37'")
            ui.click('#settings-close')
            ui.check('explicit close still closes while retaining configuration draft', "!document.querySelector('#settings-dialog').open")
            ui.open_workspace_settings(js=True)
            ensure_tab('runtime')
            ui.open_menu()
            ui.schedule_click('#logout-btn')
            logout_alert = ui.take_alert(accept=False)
            ui.check('cancelling logout keeps authentication and unsaved draft',
                     "!document.querySelector('#app-view').hidden&&document.querySelector('#settings-dialog').open&&document.querySelector('#settings-runtime-max-steps').value==='37'")
            ui.schedule_click('#settings-discard')
            discard_cancel = ui.take_alert(accept=False)
            ui.check('cancel discard keeps dialog and draft',
                     "document.querySelector('#settings-dialog').open&&document.querySelector('#settings-runtime-max-steps').value==='37'")
            ui.schedule_click('#settings-discard')
            discard_accept = ui.take_alert(accept=True)
            ui.check('explicit discard closes settings', "!document.querySelector('#settings-dialog').open")
            ui.open_workspace_settings(js=True)
            ensure_tab('runtime')
            ui.check('discard restores saved runtime values on reopening',
                     "document.querySelector('#settings-runtime-max-steps').value!== '37'&&!document.querySelector('#settings-dirty').textContent.includes('未保存')")
            ui.js("const d=document.querySelector('#settings-dialog');if(d.open)d.close();")
            deep['dirty_guards'] = {'logout_cancel':bool(logout_alert),'backdrop_kept_draft':True,'discard_cancel':bool(discard_cancel), 'discard_accept':bool(discard_accept),
                                    'draft_kept_after_close':True, 'beforeunload_native_prompt':'not automatable in headless Firefox'}

            # Refresh the real page: #session=<uuid> must restore the selected session,
            # with the same control/read-only state and a usable list/chat.
            ui.js("const d=document.querySelector('#settings-dialog');if(d.open)d.close();")
            session_id = ui.js("return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;")
            session_title = ui.js("return document.querySelector('#chat-title').textContent;")
            readonly_before = ui.js("""return JSON.stringify({
              composer:document.querySelector('#composer-input').disabled,
              stop:document.querySelector('#stop-immediate-btn').disabled,
              resume:document.querySelector('#resume-btn').disabled,
              archive:document.querySelector('#archive-btn').disabled,
              restore:document.querySelector('#restore-btn').disabled,
              delete:document.querySelector('#delete-btn').disabled
            });""")
            refresh_url = endpoint.split('#')[0].rstrip('/') + '/#session=' + session_id
            ui.driver.navigate(refresh_url)
            base.wait_for('refresh restored app view', lambda: ui.js(
                "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden"
                "&&document.querySelector('#session-list .session-item.is-selected')"
                "&&document.querySelector('#session-list .session-item.is-selected').dataset.sessionId===" + json.dumps(session_id) + ";"))
            ui.js("window.smokeObservations=window.smokeObservations||{preview:false,previewSeparated:false,queue:false,errors:0,scripts:document.scripts.length,images:document.images.length,rpc:[]};")
            readonly_after = ui.js("""return JSON.stringify({
              composer:document.querySelector('#composer-input').disabled,
              stop:document.querySelector('#stop-immediate-btn').disabled,
              resume:document.querySelector('#resume-btn').disabled,
              archive:document.querySelector('#archive-btn').disabled,
              restore:document.querySelector('#restore-btn').disabled,
              delete:document.querySelector('#delete-btn').disabled
            });""")
            ui.check('refresh restores hash session, list and chat', """(() => {
              const selected=document.querySelector('#session-list .session-item.is-selected');
              return !!selected && selected.dataset.sessionId===""" + json.dumps(session_id) + """
                && location.hash==='#session='+selected.dataset.sessionId
                && document.querySelectorAll('#session-list .session-item').length>0
                && document.querySelector('#chat-title').textContent===""" + json.dumps(session_title) + """;
            })()""")
            ui.check('refresh preserves control/read-only state',
                     "(() => JSON.stringify({composer:document.querySelector('#composer-input').disabled,"
                     "stop:document.querySelector('#stop-immediate-btn').disabled,"
                     "resume:document.querySelector('#resume-btn').disabled,"
                     "archive:document.querySelector('#archive-btn').disabled,"
                     "restore:document.querySelector('#restore-btn').disabled,"
                     "delete:document.querySelector('#delete-btn').disabled})===" + json.dumps(readonly_before) + ")()")
            deep['refresh'] = {'session_id': session_id, 'readonly_before': readonly_before,
                               'readonly_after': readonly_after}

            # 420px load and desktop→420 resize: drawer must not cover the chat; the
            # settings dialog must remain inside the viewport with a scrollable body.
            ui.driver.set_window_rect(width=420, height=900)
            ui.driver.navigate(refresh_url)
            base.wait_for('420 load restored selected session', lambda: ui.js(
                "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden"
                "&&document.querySelector('#session-list .session-item.is-selected');"))
            ui.js("window.smokeObservations=window.smokeObservations||{preview:false,previewSeparated:false,queue:false,errors:0,scripts:document.scripts.length,images:document.images.length,rpc:[]};")
            ui.check('420px load collapses sidebar and keeps chat clear', """(() => {
              const sidebar=document.querySelector('#session-sidebar'),chat=document.querySelector('#chat-section');
              const sr=sidebar.getBoundingClientRect(),cr=chat.getBoundingClientRect();
              const hidden=getComputedStyle(sidebar).display==='none';
              return sidebar.classList.contains('collapsed') && hidden
                && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
                && cr.left<=1 && cr.width>300;
            })()""")
            ui.open_workspace_settings(js=True)
            ensure_tab('system')
            base.wait_for('mobile system settings loaded', lambda: ui.js(
                "return document.querySelector('#settings-panel-system').hidden===false"
                "&&document.querySelector('#settings-system-data-dir').textContent!=='不可得';"))
            ui.check('420px settings dialog fits viewport with scrollable body', """(() => {
              const d=document.querySelector('#settings-dialog'),body=d.querySelector(':scope > .settings-body');
              const dr=d.getBoundingClientRect();
              return d.open===true && dr.height<=window.innerHeight && dr.width<=window.innerWidth
                && getComputedStyle(body).overflowY==='auto'
                && body.scrollHeight>body.clientHeight;
            })()""")
            click_js('#settings-close')
            ui.driver.set_window_rect(width=1440, height=1000); time.sleep(0.35)
            ui.driver.set_window_rect(width=420, height=900); time.sleep(0.45)
            ui.check('desktop-to-420 resize collapses sidebar without covering chat', """(() => {
              const sidebar=document.querySelector('#session-sidebar'),chat=document.querySelector('#chat-section');
              const sr=sidebar.getBoundingClientRect(),cr=chat.getBoundingClientRect();
              return sidebar.classList.contains('collapsed') && getComputedStyle(sidebar).display==='none'
                && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
                && cr.left<=1 && cr.width>300;
            })()""")
            ui.driver.set_window_rect(width=844, height=390); time.sleep(0.45)
            ui.check('rotation to landscape keeps chat usable without horizontal overflow', """(() => {
              const sidebar=document.querySelector('#session-sidebar'),chat=document.querySelector('#chat-section');
              const sr=sidebar.getBoundingClientRect(),cr=chat.getBoundingClientRect();
              return document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
                && cr.width>300 && (getComputedStyle(sidebar).display==='none'||sr.right<=cr.left+1);
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            deep['mobile'] = {'load_width': 420, 'resized_from_desktop': True, 'rotation': '844x390'}

            def countdown_seconds(text):
                match = re.search(r'剩余 (\d+) 秒', text or '')
                return int(match.group(1)) if match else None
            before_seconds = countdown_seconds(countdown_before)
            after_seconds = countdown_seconds(countdown_after)
            ui.check('approval countdown advances while pending',
                     "true" if before_seconds is not None and after_seconds is not None and after_seconds < before_seconds else "false")
            deep['approval_countdown'] = {'before': countdown_before, 'after': countdown_after}
            report['deep'] = deep
        except Exception as error:
            report['deep'] = {'status': 'blocked', 'stage': report.get('stage'),
                                'error': type(error).__name__ + ': ' + str(error)[:1000]}
            report.setdefault('checks', []).append('deep scenario blocked (see report.deep)')
    else:
        report['deep'] = 'skipped (PA_SMOKE_DEEP not set)'

    caps_now = locals().get('caps_now', '')
    if 'kb.export' in caps_now:
        ui.report['stage'] = 'KB export: workspace sensitive archive'
        ui.open_workspace_settings(js=True)
        ui.click('#settings-tab-kb')
        ui.js("const s=document.querySelector('#settings-kb-scope');s.value='workspace';"
              "s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
        base.wait_for('KB item list for confidence timeline', lambda: ui.js(
            "return (document.querySelector('#settings-kb-items')?.textContent||'').includes('Smoke knowledge item external');"))
        revision_list_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.list').length;")
        item_get_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get').length;")
        clicked_confidence_item = ui.js("const li=[...document.querySelectorAll('#settings-kb-items .settings-kb-item')]"
              ".find(x=>x.textContent.includes('Smoke knowledge item external'));"
              "const b=li?.querySelector('button');if(b)b.click();return !!b;")
        base.require(clicked_confidence_item is True, 'KB confidence target item button was not found/clicked')
        base.wait_for('KB confidence target item detail response', lambda: ui.js(
            "const all=window.smokeObservations.rpc.filter(x=>x.method==='kb.item.get'&&x.result);"
            "const target=all.filter(x=>x.result.item&&x.result.item.title==='Smoke knowledge item external');"
            "return all.length>" + str(item_get_calls_before) + "&&target.length>0;"))
        ui.check('KB confidence current detail is the selected target',
                 "document.querySelector('#settings-kb-item-title').value==='Smoke knowledge item external'")
        base.wait_for('KB confidence timeline populated', lambda: ui.js(
            "return document.querySelectorAll('#settings-kb-confidence-rows [data-rev-seq]').length>0;"))
        selected_confidence = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>"
            "x.method==='kb.item.get'&&x.result&&x.result.item&&x.result.item.title==='Smoke knowledge item external');")
        expected_revisions = selected_confidence['result']['item'].get('revisions') or []
        valid_revisions = [row for row in expected_revisions
                           if isinstance(row.get('confidence_before'), (int, float))
                           and isinstance(row.get('confidence_after'), (int, float))
                           and 0 <= row['confidence_before'] <= 1 and 0 <= row['confidence_after'] <= 1]
        valid_revisions.sort(key=lambda row: row['seq'])
        dom_revisions = ui.js("return [...document.querySelectorAll('#settings-kb-confidence-rows [data-rev-seq]')]"
            ".map(e=>({seq:Number(e.dataset.revSeq),before:Number(e.dataset.confidenceBefore),"
            "after:Number(e.dataset.confidenceAfter),delta:Number(e.dataset.confidenceDelta),"
            "text:e.textContent}));")
        base.require(len(dom_revisions) == len(valid_revisions), 'KB confidence timeline row count mismatch')
        up = down = flat = 0
        for dom, expected in zip(dom_revisions, valid_revisions):
            before, after = expected['confidence_before'], expected['confidence_after']
            delta = after - before
            base.require(dom['seq'] == expected['seq']
                         and abs(dom['before'] - before) < 1e-9
                         and abs(dom['after'] - after) < 1e-9
                         and abs(dom['delta'] - delta) < 1e-9,
                         'KB confidence timeline value/order mismatch')
            base.require(str(expected['seq']) in dom['text']
                         and expected.get('change_summary', '') in dom['text'],
                         'KB confidence timeline text mismatch')
            if delta > 0: up += 1
            elif delta < 0: down += 1
            else: flat += 1
        ui.check('KB confidence timeline summary matches valid revisions', """(() => {
          const s=document.querySelector('#settings-kb-confidence-summary')?.textContent||'';
          return s.includes('有效记录 """ + str(len(valid_revisions)) + """ 条')
            &&s.includes('上升 """ + str(up) + """')&&s.includes('下降 """ + str(down) + """')
            &&s.includes('持平 """ + str(flat) + """')&&s.includes('不宣称全量历史');
        })()""")
        ui.check('KB confidence timeline uses existing item revisions without another history RPC',
                 "window.smokeObservations.rpc.filter(x=>x.method==='kb.revision.list').length==="
                 + str(revision_list_calls_before))
        ui.snapshot(output, 'desktop-dialog-kb-confidence', 1440, 1000)
        ui.snapshot(output, 'narrow-dialog-kb-confidence', 438, 900, verify=True)
        ui.driver.set_window_rect(width=1440, height=1000)
        base.wait_for('KB export details available', lambda: ui.js(
            "const d=document.querySelector('#settings-kb-export-details');return !!d&&!d.hidden;"))
        ui.js("const d=document.querySelector('#settings-kb-export-details');d.open=true;"
              "d.scrollIntoView({block:'center'});return true;")
        base.wait_for('KB export options button visible', lambda: ui.js(
            "const b=document.querySelector('#settings-kb-export-options');"
            "return !!b&&!b.disabled&&b.getClientRects().length>0;"))
        ui.click('#settings-kb-export-options')
        base.wait_for('KB export options response', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.export.options'&&x.result);"))
        ui.check('KB export options are temporary sensitive and not a full backup', """(() => {
          const r=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.export.options'&&x.result)?.result||{};
          return r.scope==='workspace'&&r.temporary===true&&r.not_full_backup===true&&r.sensitive===true
            &&Number.isSafeInteger(r.max_archive_bytes)&&r.max_archive_bytes>0
            &&Number.isSafeInteger(r.settings?.ttl_seconds)&&r.settings.ttl_seconds>0;
        })()""")

        export_calls_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.export').length;")
        ui.js("window.__smokeKbExportConfirm=window.confirm;window.confirm=()=>false;return true;")
        ui.click('#settings-kb-export-start')
        base.wait_for('KB export confirmation cancelled', lambda: ui.js(
            "return (document.querySelector('#settings-kb-export-status')?.textContent||'').includes('已取消导出');"))
        ui.check('KB export cancelled confirmation sends zero RPC',
                 "window.smokeObservations.rpc.filter(x=>x.method==='kb.export').length===" + str(export_calls_before))
        ui.js("window.confirm=()=>true;return true;")

        existing = set(downloads.glob('*.zip'))
        ui.click('#settings-kb-export-start')
        base.wait_for('KB export start response', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='kb.export'&&(x.result||x.error));"))
        first_start = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.export'&&(x.result||x.error));")
        base.require(isinstance(first_start, dict) and isinstance(first_start.get('result'), dict),
                     'KB export start failed')
        first_result = first_start['result']
        first_export_id = first_result.get('export_id')
        first_operation_id = first_result.get('operation_id')
        base.require(isinstance(first_export_id, str) and isinstance(first_operation_id, str),
                     'KB export identity missing')
        base.require(first_start.get('params', {}).get('confirm') is True
                     and first_start.get('params', {}).get('scope') == 'workspace'
                     and first_start.get('params', {}).get('operation_id') == first_operation_id,
                     'KB export start params mismatch')

        def wait_kb_export_ready(export_id):
            def probe():
                latest = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>"
                               "(x.method==='kb.export'||x.method==='kb.export.status')"
                               "&&x.result&&x.result.export_id===" + json.dumps(export_id) + ");")
                if isinstance(latest, dict) and latest.get('result', {}).get('state') == 'ready':
                    return latest['result']
                ui.js("const b=document.querySelector('#settings-kb-export-refresh');"
                      "if(b&&!b.disabled)b.click();return true;")
                return None
            return base.wait_for('KB export ready ' + export_id, probe)

        first_ready = wait_kb_export_ready(first_export_id)
        archive_ref = first_ready.get('archive') or {}
        archive_bytes = archive_ref.get('bytes')
        archive_sha256 = archive_ref.get('sha256')
        base.require(first_ready.get('format') == 'kb-export-v1'
                     and isinstance(archive_bytes, int) and archive_bytes > 0
                     and isinstance(archive_sha256, str) and len(archive_sha256) == 64,
                     'KB export ready metadata invalid')
        server_archive = workspace / '.state' / 'exports' / (first_export_id + '.zip')
        base.require(server_archive.is_file(), 'KB export server artifact missing')
        base.require(server_archive.stat().st_mode & 0o777 == 0o600,
                     'KB export server artifact is not 0600')

        ui.click('#settings-kb-export-download')
        downloaded = base.wait_for('KB export ZIP downloaded', lambda: next(
            (p for p in downloads.glob('*.zip') if p not in existing and base.zipfile.is_zipfile(p)
             and not list(downloads.glob('*.part'))), None))
        base.require(hashlib.sha256(downloaded.read_bytes()).hexdigest() == archive_sha256,
                     'KB export browser digest mismatch')
        base.require(downloaded.read_bytes() == server_archive.read_bytes(),
                     'KB export paged browser bytes differ from server artifact')
        with base.zipfile.ZipFile(downloaded) as bundle:
            names = set(bundle.namelist())
            required = {'manifest.json','categories.jsonl','tags.jsonl','items.jsonl',
                        'evidence.jsonl','relations.jsonl','revisions.jsonl','proposals.jsonl'}
            base.require(required <= names, 'KB export ZIP entries incomplete')
            manifest = json.loads(bundle.read('manifest.json'))
            base.require(manifest.get('format') == 'kb-export-v1'
                         and manifest.get('scope') == 'workspace'
                         and manifest.get('temporary') is True
                         and manifest.get('not_full_backup') is True
                         and manifest.get('sensitive') is True,
                         'KB export manifest boundary mismatch')
            records = {}
            for name in sorted(required - {'manifest.json'}):
                rows = [json.loads(line) for line in bundle.read(name).splitlines() if line.strip()]
                records[name] = rows
                base.require(manifest['counts'][name.removesuffix('.jsonl')] == len(rows),
                             'KB export manifest count mismatch: ' + name)
                base.require(manifest['files'][name]['sha256']
                             == hashlib.sha256(bundle.read(name)).hexdigest(),
                             'KB export entry digest mismatch: ' + name)
        items = records['items.jsonl']
        proposals = records['proposals.jsonl']
        base.require(any(row.get('title') == 'Smoke knowledge item external'
                         and row.get('status') == 'active' and row.get('scope') == 'workspace'
                         and row.get('created_by') for row in items),
                     'KB export active item or creator missing')
        statuses = {row.get('status') for row in proposals}
        base.require({'approved','rejected'} <= statuses
                     and statuses <= {'approved','rejected','pending_review'},
                     'KB export proposal review states incomplete')
        base.require(any(row.get('depth') and row.get('updated_at') for row in records['categories.jsonl']),
                     'KB export category metadata missing')
        base.require(any(isinstance(row.get('candidate'), dict) and row['candidate'].get('evidence')
                         for row in proposals), 'KB export candidate evidence missing')
        base.require(any(isinstance(row.get('candidate'), dict) and row['candidate'].get('relations')
                         for row in proposals), 'KB export candidate relations missing')
        base.require(bool(records['revisions.jsonl']) and bool(records['relations.jsonl']),
                     'KB export revisions or relations missing')

        ui.check('KB export ready offers an explicit new export', """(() => {
          const b=document.querySelector('#settings-kb-export-start');
          return !!b&&!b.disabled&&b.textContent.includes('开始新导出');
        })()""")
        ui.click('#settings-kb-export-start')
        base.wait_for('KB export second start response', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='kb.export'&&x.result).length>=2;"))
        second_start = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.export'&&x.result);")
        second_result = second_start['result']
        second_export_id = second_result.get('export_id')
        base.require(isinstance(second_export_id, str) and second_export_id != first_export_id
                     and second_result.get('operation_id') != first_operation_id,
                     'KB export second operation was not distinct')
        second_ready = wait_kb_export_ready(second_export_id)
        asset_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='kb.export.asset'&&x.result).length;")
        report['kb_export'] = {
            'scope': 'workspace',
            'format': first_ready.get('format'),
            'counts': first_ready.get('counts'),
            'archive_bytes': archive_bytes,
            'sha256_verified': True,
            'server_file_0600': True,
            'paged_bytes_match_server': True,
            'asset_calls': asset_calls,
            'multi_page': asset_calls > 1,
            'proposal_statuses': sorted(statuses),
            'active_candidate_evidence_relations': True,
            'cancel_confirmation_rpc_calls': 0,
            'second_export_id_distinct': True,
            'second_operation_id_distinct': True,
            'second_state': second_ready.get('state'),
            'not_full_backup': True,
            'automatic_upload': False,
        }
        ui.snapshot(output, 'desktop-dialog-kb-export', 1440, 1000)
        ui.snapshot(output, 'narrow-dialog-kb-export', 438, 900, verify=True)
        # Leave the subsequent plugin-restart scenario at its original desktop
        # viewport; the ingress tab is intentionally outside the narrow tab strip.
        ui.driver.set_window_rect(width=1440, height=1000)
    else:
        report['kb_export'] = {'skipped': 'kb.export capability absent'}

    fixture_endpoint = endpoint
    if 'plugin.status' in caps_now and 'plugin.restart' in caps_now:
        ui.report['stage'] = 'explicit restart: reopen ingress status'
        ui.open_workspace_settings(js=True)
        ui.click('#settings-tab-ingress')
        ui.js("const d=document.querySelector('#settings-ingress-readonly-details');"
              "if(d){d.open=true;d.scrollIntoView({block:'start'});}return true;")
        base.wait_for('restart control ready', lambda: ui.js(
            "const b=document.querySelector('#settings-plugin-status-restart');"
            "return !!b&&b.hidden===false&&!b.disabled;"))
        old_status = ui.js("return (()=>{const c=[...window.smokeObservations.rpc].reverse()"
                           ".find(x=>x.method==='plugin.status'&&x.result);return c?c.result:null;})()")
        base.require(isinstance(old_status, dict), 'old plugin.status response missing')
        old_plugins = old_status.get('plugins') or []
        base.require(bool(old_plugins) and isinstance(old_plugins[0], dict), 'old plugin instance missing')
        old_instance = old_plugins[0].get('instance_id')
        base.require(isinstance(old_instance, str) and bool(old_instance), 'old plugin instance id missing')
        base.require(old_status.get('restart_attempt') == 0, 'restart_attempts=0 precondition not observed')

        restart_before = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='plugin.restart').length;")
        ui.js("window.__smokeRestartConfirm=window.confirm;window.__smokeRestartConfirmText='';"
              "window.confirm=(text)=>{window.__smokeRestartConfirmText=String(text??'');return false;};return true;")
        ui.click('#settings-plugin-status-restart')
        base.wait_for('restart cancellation reported', lambda: ui.js(
            "return (document.querySelector('#settings-plugin-status-note')?.textContent||'').includes('已取消');"))
        restart_after_cancel = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='plugin.restart').length;")
        ui.check('explicit restart cancel sends zero RPC', "window.smokeObservations.rpc.filter(x=>x.method==='plugin.restart').length==="
                 + str(restart_before))
        ui.check('explicit restart confirmation describes disconnect and no auto reconnect',
                 "window.__smokeRestartConfirmText.includes('重启当前托管')"
                 "&&window.__smokeRestartConfirmText.includes('不会自动重连')")
        ui.js("window.confirm=()=>true;return true;")

        ui.click('#settings-plugin-status-restart')
        base.wait_for('explicit restart accepted RPC', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='plugin.restart'&&x.result&&x.result.accepted===true);"))
        accepted_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='plugin.restart'&&x.result&&x.result.accepted===true).length;")
        ui.check('explicit restart sends exactly one confirm:true and accepted result', """(() => {
          const calls=window.smokeObservations.rpc.filter(x=>x.method==='plugin.restart'&&x.result&&x.result.accepted===true);
          return calls.length===""" + str(restart_before + 1) + """
            && calls[0].params && Object.keys(calls[0].params).join(',')==='confirm'
            && calls[0].params.confirm===true;
        })()""")
        ui.check('accepted restart is not treated as new running',
                 "(() => { const n=document.querySelector('#settings-plugin-status-restart-note');"
                 "const s=document.querySelector('#settings-plugin-status-summary');"
                 "return !!n&&!n.hidden&&n.textContent.includes('已接受重启请求')"
                 "&&!!s&&s.textContent.includes('重启已接受'); })()")

        base.wait_for('old ingress notification connection dropped', lambda: ui.js(
            "const s=document.querySelector('#connection-status')?.textContent||'';"
            "return s.includes('通知已断开')||s.includes('通知连接异常');"))

        def new_endpoint_from_core_log():
            path = output / 'core-backend.log'
            try:
                log_text = path.read_text(encoding='utf-8', errors='replace')
            except OSError:
                return None
            endpoints = re.findall(r'ingress restarted; endpoint=(http://127\.0\.0\.1:[0-9]+)', log_text)
            return next((value for value in reversed(endpoints) if value != endpoint), None)

        new_endpoint = base.wait_for('core log reports new ingress endpoint', new_endpoint_from_core_log)
        base.require(isinstance(new_endpoint, str) and new_endpoint != endpoint,
                     'core log did not report a different new ingress endpoint')

        ui.report['stage'] = 'explicit restart: re-login new ingress'
        ui.driver.navigate(new_endpoint)
        base.wait_for('new ingress login form', lambda: ui.js("return !!document.querySelector('#token-input');"))
        observe(ui)
        ui.type('#token-input', token)
        ui.click('#login-btn')
        base.wait_for('new client logged in', lambda: ui.js(
            "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden;"))
        ui.check('new ingress login creates a connected client', "document.querySelector('#connection-status').textContent.includes('已连接')")

        ui.open_workspace_settings(js=True)
        ui.click('#settings-tab-ingress')
        base.wait_for('new ingress plugin status loaded', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='plugin.status'&&x.result);"))
        new_status = ui.js("return (()=>{const c=[...window.smokeObservations.rpc].reverse()"
                           ".find(x=>x.method==='plugin.status'&&x.result);return c?c.result:null;})()")
        base.require(isinstance(new_status, dict), 'new plugin.status response missing')
        new_plugins = new_status.get('plugins') or []
        base.require(bool(new_plugins) and isinstance(new_plugins[0], dict), 'new plugin instance missing')
        new_instance = new_plugins[0].get('instance_id')
        base.require(isinstance(new_instance, str) and bool(new_instance), 'new plugin instance id missing')
        base.require(new_instance != old_instance, 'restart did not create a different ingress instance')
        base.require(new_status.get('state') == 'running', 'new ingress is not running')
        base.require(new_status.get('restart_supported') is True, 'new ingress does not advertise restart_supported=true')
        ui.check('new ingress is a different running instance with restart_supported', """(() => {
          const s=window.smokeObservations.rpc.filter(x=>x.method==='plugin.status'&&x.result).at(-1)?.result||{};
          const p=(s.plugins||[])[0]||{};
          return s.state==='running' && s.restart_supported===true
            && !!p.instance_id && p.instance_id!==""" + json.dumps(old_instance) + """;
        })()""")

        fixture_endpoint = new_endpoint
        report['plugin_restart'] = {
            'old_instance': old_instance,
            'new_instance': new_instance,
            'instance_changed': new_instance != old_instance,
            'cancel_rpc_calls': restart_after_cancel - restart_before,
            'cancel_confirmation_shown': True,
            'accepted_rpc_calls': accepted_calls,
            'accepted': True,
            'restart_attempt_zero': old_status.get('restart_attempt') == 0,
            'accepted_not_running': True,
            'old_connection_closed': True,
            'new_endpoint_from_core_log': True,
            'new_endpoint_differs': True,
            'relogin_new_client': True,
            'new_state': new_status.get('state'),
            'restart_supported': new_status.get('restart_supported'),
        }
    else:
        report['plugin_restart'] = {'skipped': 'plugin.status/plugin.restart capability absent'}

    # Provider model discovery: independent capability, explicit management GETs
    # only, one-time draft key, candidates that stay local until "加入草稿".
    discovery_probes = 0
    discovery_caps = ui.js("return (window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);")
    discovery_settings_entry = ui.js(
        "const button=document.querySelector('#settings-btn');return !!button&&!button.hidden;")
    if 'provider.models.discover' not in discovery_caps or not discovery_settings_entry:
        report['provider_model_discovery'] = {
            'skipped': ('provider.models.discover not advertised'
                        if 'provider.models.discover' not in discovery_caps
                        else 'provider settings entry unavailable'),
            'reason': 'old Core disables only discovery; provider settings were already exercised above',
        }
        report['checks'].append(
            'provider model discovery skipped (provider.models.discover not advertised)')
    else:
        ui.report['stage'] = 'provider model discovery'
        discovery_key = 'fake-discovery-' + secrets.token_hex(18)
        discovery_server = DiscoveryFixture()
        discovery_thread = threading.Thread(target=discovery_server.serve_forever,
                                            kwargs={'poll_interval': 0.05}, daemon=True)
        discovery_thread.start()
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

        try:
            ui.driver.set_window_rect(width=1440, height=1000)
            ui.open_workspace_settings(js=True)
            ui.click('#settings-tab-provider')
            base.wait_for('provider discovery settings loaded', lambda: ui.js(
                "return document.querySelectorAll('#settings-providers .settings-provider').length>=1;"))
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
            discovery_probes = 1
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
            ui.driver.set_window_rect(width=438, height=900)
            ui.check('438px discovery dialog contains long candidates without overflow', """(() => {
              const dialog=document.querySelector('#settings-discovery-dialog');
              const body=dialog.querySelector('.settings-body');
              const items=[...document.querySelectorAll('#settings-discovery-list .settings-discovery-item')];
              return dialog.getBoundingClientRect().width<=window.innerWidth
                && dialog.scrollWidth<=dialog.clientWidth+1
                && body.scrollWidth<=body.clientWidth+1
                && items.every(item=>item.scrollWidth<=item.clientWidth+1)
                && document.documentElement.scrollWidth<=document.documentElement.clientWidth+1;
            })()""")
            ui.snapshot(output, 'narrow-dialog-provider-discovery', 438, 900, verify=False)
            ui.driver.set_window_rect(width=1440, height=1000)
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
            report['provider_model_discovery'] = {
                'capability': 'provider.models.discover',
                'saved_target': {
                    'request_keys': ['provider_id'],
                    'management_get_delta': 1,
                    'inference_post_delta': 0,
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
                'narrow_438': True,
                'xss_elements': 0,
                'explicit_discovery_rpcs': 7 if stress_enabled else 5,
                'loopback_management_gets': loopback_management_gets,
                'loopback_inference_posts': loopback_inference_posts,
                'real_provider_calls': 0,
            }
        finally:
            with contextlib.suppress(Exception):
                discovery_server.shutdown()
                discovery_server.server_close()
            discovery_thread.join(timeout=2)

    # Direct member->leader message wake v1. Seed and send the first message
    # through the authenticated loopback fixture; the UI only reads it back.
    # This is not an autonomous member producer or completion/await/M5 coverage.
    message_wake_capable = 'team.message.wake' in caps_now
    report['stage'] = 'full wiring advertises required operator capabilities'
    full_wiring_capability_contract(ui.js(
        "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='system.info'&&x.result)?.result??null;"))
    report['checks'].append(report['stage'])
    if message_wake_capable:
        with fixture.lock:
            wake_counts = (fixture.count, fixture.attempts, fixture.probes)
        ui.report['stage'] = 'message wake: create isolated idle session'
        ui.select('#session-lifecycle-filter', 'active')
        ui.type('#session-title', 'Browser message wake')
        wake_create_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#create-session-btn')
        wake_session_id = ui.check('message wake uses the newly created idle session', """(() => {
          const calls=window.smokeObservations.rpc.slice(""" + str(wake_create_mark) + """).filter(c=>c.method==='session.create');
          const made=calls[0], sid=document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;
          return calls.length===1 && made.http===200 && made.result?.status==='idle' && sid && made.result.id===sid
            && made.params?.title==='Browser message wake' && document.querySelector('#chat-title')?.textContent==='Browser message wake'
            ? sid : false;
        })()""")
        # The owned ingress may have changed ports during the explicit restart above.
        wake_api = api if fixture_endpoint == endpoint else Api(fixture_endpoint, token)
        wake_scope = {'session_id': wake_session_id}
        wake_empty = wake_api.rpc('team.get', wake_scope)
        base.require(wake_empty['session_id'] == wake_session_id and wake_empty['team'] is None
                     and wake_empty['members'] == wake_empty['tasks'] == [],
                     'wake sender must be seeded in the new session, before any team or tasks exist')
        ui.report['stage'] = 'message wake: seed dedicated sender in the isolated Core fixture'
        wake_spec = {'name': 'Message wake sender', 'context': 'Smoke direct member-to-leader sender; no autonomous producer.'}
        wake_sender = wake_api.rpc('team.member.create', {**wake_scope, **wake_spec})
        wake_member_id = wake_sender['id']
        wake_team = read_fixture_team_member('message wake sender is active and idle in the read-only Team panel',
                                             wake_session_id, wake_member_id, wake_spec, idle=True)
        wake_leader = wake_team['leader']
        wake_team_id = wake_team['team']['id']
        base.require(wake_leader and wake_leader.get('id') and wake_leader['id'] != wake_member_id
                     and wake_leader.get('role') == 'leader' and wake_leader.get('team_id') == wake_team_id
                     and wake_team['members'] == wake_api.rpc('team.member.list', wake_scope)
                     and [m for m in wake_team['members'] if m['role'] == 'member'] == [wake_sender]
                     and wake_team['tasks'] == wake_empty['tasks']
                     and all(wake_team['activity'][k] == wake_empty['activity'][k] == []
                             for k in ('active_dispatches', 'active_runs', 'recent_completions')),
                     'wake sender preparation did not match the stored team or changed queue/activity')
        wake_leader_id = wake_leader['id']
        wake_caps = wake_team['capabilities']
        base.require(wake_caps.get('message_wake') is True and wake_caps.get('await') is False
                     and wake_caps.get('auto_wake') is False,
                     'direct message wake must not imply await or general auto wake')
        ui.check('message wake team shows the same leader', """(() => {
          const leader=document.querySelector('#settings-team-leader');
          return leader?.getClientRects().length>0 && leader.textContent==="""
                 + json.dumps('负责人：' + wake_leader['name'] + ' · ' + wake_leader_id) + ";})()")

        def raw_rpc(method, params, rpc_id):
            return ui.driver.execute_async_script(
                "const done=arguments[arguments.length-1];"
                "fetch('/rpc',{method:'POST',credentials:'same-origin',"
                "headers:{'Content-Type':'application/json'},"
                "body:JSON.stringify(arguments[0])})"
                ".then(r=>r.json()).then(done).catch(e=>done({transport_error:String(e)}));",
                script_args=[{"jsonrpc": "2.0", "id": rpc_id,
                              "method": method, "params": params}],
                sandbox=None, script_timeout=10000)

        def open_team_panel():
            ui.panel('#session-team-panel')
            base.wait_for('message wake team panel opened', lambda: ui.js(
                "return document.querySelector('#session-team-panel').open;"))

        def reconcile_message_wake_session():
            # Re-select the same session through the real sidebar button. This
            # triggers the normal session.state reconciliation so transcript and
            # workspace input queue are read from Core, not synthesized text.
            ui.click('#session-list .session-item[data-session-id="'
                     + wake_session_id + '"]')
            base.wait_for('message wake session reconciled', lambda: ui.js(
                "return document.querySelector('#session-list .session-item.is-selected')"
                "?.dataset.sessionId===" + json.dumps(wake_session_id) + ";"))

        def open_input_queue():
            ui.panel('#activity-details')

        def check_queue(label, text):
            # Activity-page input queue: team_message origin, bounded text,
            # and no injected elements. This is the real Core-backed input list.
            ui.close_inspector()
            reconcile_message_wake_session()
            open_input_queue()
            prefix = text[:220]
            base.wait_for(label + ' queue item', lambda: ui.js(
                "const prefix=" + json.dumps(prefix) + ";"
                "return [...document.querySelectorAll('#queue-list li[data-input-origin=\"team_message\"]')]"
                ".some(li=>li.textContent.includes(prefix));"))
            ui.check(label + ' input queue source/text is safe', """(() => {
              const prefix=""" + json.dumps(prefix) + """;
              const rows=[...document.querySelectorAll('#queue-list li[data-input-origin="team_message"]')];
              const row=rows.find(li=>li.textContent.includes(prefix));
              return !!row
                && row.querySelector('.queue-summary')?.textContent.includes(prefix)
                && row.querySelector('.badge')?.textContent.includes('团队消息')
                && row.querySelector('.queue-meta')?.textContent.includes('团队消息来源')
                && !row.querySelector('img,script,iframe,object,embed')
                && typeof window.__smokeMessageWakeXss==='undefined';
            })()""")

        def check_surfaces(label, text):
            # Real transcript + real workspace input queue, both refreshed through
            # the sidebar selection click; no fake Node message or team-list-only
            # proxy is used for this P2/P1 evidence.
            ui.close_inspector()
            reconcile_message_wake_session()
            open_input_queue()
            prefix = text[:220]
            base.wait_for(label + ' transcript and queue', lambda: ui.js(
                "const prefix=" + json.dumps(prefix) + "; const full=" + json.dumps(text) + ";"
                "const transcript=[...document.querySelectorAll('#transcript-list "
                "[data-input-origin=\"team_message\"]')].some(x=>x.textContent.includes(full));"
                "const queue=[...document.querySelectorAll('#queue-list li[data-input-origin=\"team_message\"]')]"
                ".some(x=>x.textContent.includes(prefix));"
                "return transcript && queue;"))
            ui.check(label + ' transcript/queue source/original/XSS is text', """(() => {
              const full=""" + json.dumps(text) + """;
              const prefix=""" + json.dumps(prefix) + """;
              const articles=[...document.querySelectorAll('#transcript-list [data-input-origin="team_message"]')];
              const article=articles.find(x=>x.textContent.includes(full));
              const rows=[...document.querySelectorAll('#queue-list li[data-input-origin="team_message"]')];
              const queue=rows.find(x=>x.textContent.includes(prefix));
              return !!article && !!queue
                && article.querySelector('.badge.source')?.textContent.includes('团队消息')
                && article.querySelector('.message-text')?.textContent.includes(full)
                && queue.querySelector('.queue-summary')?.textContent.includes(prefix)
                && queue.querySelector('.queue-meta')?.textContent.includes('团队消息来源')
                && !article.querySelector('img,script,iframe,object,embed')
                && !queue.querySelector('img,script,iframe,object,embed')
                && typeof window.__smokeMessageWakeXss==='undefined';
            })()""")

        wake_state_before = raw_rpc('session.state', {'session_id': wake_session_id},
                                    'smoke-message-wake-state-before')
        base.require(isinstance(wake_state_before, dict)
                     and isinstance(wake_state_before.get('result', {}).get('runs'), list),
                     'message wake pre-state unavailable')
        wake_initial_state = wake_state_before['result']
        wake_runs_before = [run.get('id') for run in wake_initial_state['runs']]
        base.require(wake_initial_state['session']['id'] == wake_session_id and not wake_runs_before
                     and wake_initial_state['active_run_id'] is None and wake_initial_state['inputs'] == [],
                     'wake sender preparation must leave the new leader idle with no input queued')
        with fixture.lock:
            base.require((fixture.count, fixture.attempts, fixture.probes) == wake_counts,
                         'wake sender preparation called the model or probe')
            report['message_wake_sender'] = {'session_id': wake_session_id, 'team_id': wake_team_id,
                                             'member_id': wake_member_id, 'leader_id': wake_leader_id,
                                             'after_ingress_restart': fixture_endpoint != endpoint}
            fixture.message_wake_text = base.MESSAGE_WAKE_TEXT
            fixture.message_wake_second_text = base.MESSAGE_WAKE_MALICIOUS_TEXT
            fixture.message_wake_sender_id = wake_member_id
            fixture.message_wake_leader_id = wake_leader_id
            fixture.message_wake_team_id = wake_team_id
            fixture.message_wake_stop_text = base.MESSAGE_WAKE_STOP_TEXT
            fixture.message_wake_user_text = base.MESSAGE_WAKE_USER_TEXT
        def send_wake_message(text):
            params = {**wake_scope, 'sender_member_id': wake_member_id, 'recipient_member_id': wake_leader_id,
                      'content': text, 'operation_id': str(uuid4())}
            receipt = wake_api.rpc('team.message.send', params)
            base.require(receipt['id'] == params['operation_id'], 'message wake operation_id is not the message id')
            expected = {'id': receipt['id'], 'team_id': wake_team_id, 'member_id': wake_leader_id,
                        'sender_member_id': wake_member_id, 'recipient_member_id': wake_leader_id,
                        'content': text, 'role': 'assistant', 'status': 'delivered'}
            base.require(all(receipt.get(k) == v for k, v in expected.items()),
                         'message wake receipt lost its scope, original, or delivery status')
            return params, expected

        def read_completed_wake(label, run_count, message, requests):
            # Delivered does not mean consumed. Wait for the new run to settle,
            # then tie the input to its main request snapshot, not just a count.
            def settled():
                state = wake_api.rpc('session.state', wake_scope)
                runs = state['runs']
                return state if (state['active_run_id'] is None and len(runs) >= run_count
                                 and runs[-1]['finished_at'] is not None) else None

            state = base.wait_for(label + ' run settled', settled)
            base.require(state['session']['id'] == wake_session_id and len(state['inputs']) == run_count,
                         label + ' did not add exactly one scoped input')
            run, item = state['runs'][-1], state['inputs'][-1]
            base.require(run['id'] and run['id'] not in [r['id'] for r in state['runs'][:-1]]
                         and run['session_id'] == item['session_id'] == wake_session_id
                         and run['status'] == 'completed' and run['requests'] == requests
                         and item['id'] == item['operation_id'] == message['id']
                         and item['origin'] == 'team_message' and item['content'] == message['content']
                         and isinstance(item['consumed_by'], str) and item['consumed_by'],
                         label + ' was not consumed as the same read-only team input in one completed run')
            events = wake_api.rpc('session.events', {**wake_scope, 'limit': 100})['events']
            snapshots = [e for e in events if e['type'] == 'request.snapshot']
            current = [e for e in snapshots if e['payload']['run_id'] == run['id']]
            base.require(len(snapshots) == sum(r['requests'] for r in state['runs'])
                         and len(current) == requests and current[0]['event_id'] == item['consumed_by']
                         and all(e['session_id'] == wake_session_id and e['payload']['purpose'] == 'main'
                                 and e['payload']['input_ids'] == ([item['id']] if i == 0 else [])
                                 for i, e in enumerate(current)),
                         label + ' did not consume the input once in the new run’s main requests')
            return state, events

        def check_completed_wake_surfaces(label, messages, runs, final_text, browser_mark):
            ui.close_inspector()
            reconcile_message_wake_session()
            open_input_queue()
            ui.check(label + ' renders its team-only transcript and the drained input queue', """(() => {
              const wanted=""" + json.dumps({'messages': messages, 'run_ids': [r['id'] for r in runs],
                                                'final': final_text}) + """;
              const transcript=document.querySelector('#transcript-list');
              const inputs=[...transcript.querySelectorAll('[data-input-origin="team_message"]')];
              const runs=[...document.querySelectorAll('#runs-list > .run-item')];
              return inputs.length===wanted.messages.length && wanted.messages.every(message=>{
                const input=inputs.find(x=>x.dataset.eventId===message.id);
                return input?.getClientRects().length>0 && input.querySelector('.message-text')?.textContent===message.content
                  && input.querySelector('.badge.source')?.textContent==='来源：团队消息（非用户，只读分诊）'
                  && input.querySelector('.hint')?.textContent.includes('不授予写入、执行命令、制定计划或操作资料库的权限')
                  && !input.querySelector('img,script,iframe,object,embed');
              }) && [...transcript.querySelectorAll('.msg-assistant')].some(x=>
                     x.getClientRects().length>0 && x.textContent.includes(wanted.final))
                && document.querySelector('#queue-empty').getClientRects().length>0
                && document.querySelector('#queue-list').children.length===0
                && document.querySelector('#queue-count').textContent==='待处理 0 · 运行 '+wanted.run_ids.length
                && runs.length===wanted.run_ids.length && runs.every((row,i)=>row.getClientRects().length>0
                   && row.querySelector('.run-id')?.textContent==='运行 ID：'+wanted.run_ids.at(-1-i))
                && document.querySelector('#run-active').textContent==='—';
            })()""")
            open_team_panel()
            ui.navigate_panel('#settings-team-messages')
            refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
            ui.click('#settings-team-refresh')
            ui.check(label + ' is read back by native Team refresh without a browser write', """(() => {
              const wanted=""" + json.dumps(messages) + """;
              const session=""" + json.dumps(wake_session_id) + """;
              const rpc=window.smokeObservations.rpc;
              const read=rpc.slice(""" + str(refresh_mark) + """).findLast(c=>c.method==='team.message.list');
              const rows=read?.result;
              const panel=document.querySelector('#settings-team-messages-details');
              const cards=[...panel.querySelectorAll('#settings-team-messages > .settings-team-message')];
              return read?.http===200 && read.params.session_id===session && read.params.limit===100
                && Array.isArray(rows) && rows.length===wanted.length
                && wanted.every((message,i)=>Object.entries(message).every(([k,v])=>rows[i][k]===v))
                && panel.open && cards.length===wanted.length && cards.every((card,i)=>{
                  const message=wanted.at(-1-i), hints=[...card.querySelectorAll('p.hint')].map(h=>h.textContent);
                  return card.getClientRects().length>0 && card.dataset.messageDirection==='leader-directed'
                    && card.querySelector('.badge.source')?.textContent==='发给负责人'
                    && card.querySelector(':scope > p:not(.hint)')?.textContent===message.content
                    && hints.includes('已收（不代表已处理）') && hints.includes('消费步骤：'+message.consumed_by)
                    && !card.querySelector('img,script,iframe,object,embed');
                }) && !panel.querySelector('input,select,textarea,button')
                && rpc.slice(""" + str(browser_mark) + """).every(c=>c.method.startsWith('team.')
                     ? c.params?.session_id===session && ['team.get','team.message.list'].includes(c.method)
                     : !['message.send','session.submit','session.command','session.resume','session.stop'].includes(c.method));
            })()""")

        ui.report['stage'] = 'message wake: send once to the idle leader in the isolated Core fixture'
        wake_browser_mark = ui.js('return window.smokeObservations.rpc.length;')
        wake_params, wake_message = send_wake_message(base.MESSAGE_WAKE_TEXT)
        wake_operation, wake_message_id = wake_params['operation_id'], wake_message['id']
        wake_state_after, _ = read_completed_wake('first message wake', 1, wake_message, requests=1)
        base.require(len(wake_state_after['runs']) == 1, 'first idle message wake did not add exactly one run')
        wake_input, wake_run = wake_state_after['inputs'][0], wake_state_after['runs'][0]
        wake_message['consumed_by'] = wake_input['consumed_by']
        check_completed_wake_surfaces('first message wake', [wake_message], [wake_run],
                                      base.MESSAGE_WAKE_FINAL, wake_browser_mark)
        # Absolute provider POST ordinals in the fixture select the reply branch.
        # Measure this wake's own delta from its checked idle state.
        count(wake_counts[0] + 1, 'first idle message wake is exactly one new provider POST', wake_counts[2])
        with fixture.lock:
            base.require(fixture.attempts == wake_counts[1] + 1 and fixture.message_wake_first_body_verified
                         and fixture.rejected == fixture.errors == 0,
                         'first message wake mock request did not verify the text and read-only registry')
        base.require(not (workspace / base.MESSAGE_WAKE_PATH).exists(),
                     'first message wake created a file before the malicious stage')
        report['message_wake_first'] = {**wake_scope, 'message_id': wake_message_id, 'input_id': wake_input['id'],
                                       'run_id': wake_run['id'], 'snapshot_id': wake_input['consumed_by'], 'provider_posts': 1}

        ui.report['stage'] = 'message wake: independent second message in the isolated Core fixture'
        second_browser_mark = ui.js('return window.smokeObservations.rpc.length;')
        with fixture.lock:
            second_counts = (fixture.count, fixture.attempts, fixture.probes)
        second_params, second_message = send_wake_message(base.MESSAGE_WAKE_MALICIOUS_TEXT)
        second_operation, second_message_id = second_params['operation_id'], second_message['id']
        base.require(second_operation != wake_operation, 'second message wake did not use a fresh operation_id')
        second_state, second_events = read_completed_wake('second message wake', 2, second_message, requests=2)
        base.require(second_state['runs'][:-1] == [wake_run] and second_state['inputs'][:-1] == [wake_input],
                     'second message wake did not add one run and input while preserving the first wake')
        second_run, second_input = second_state['runs'][-1], second_state['inputs'][-1]
        second_message['consumed_by'] = second_input['consumed_by']

        # The existing fixture proposes a sentinel write which Core must deny
        # before intent/start. Correlate the actual result with the main response.
        responses = [e for e in second_events if e['type'] == 'model.response'
                     and e['payload']['snapshot_event_id'] == second_input['consumed_by']]
        results = [e for e in second_events if e['type'] == 'tool.result']
        base.require(len(responses) == len(results) == 1 and len(responses[0]['payload']['call_slots']) == 1,
                     'second message wake did not produce one persisted denial for the new response')
        slot, denied = responses[0]['payload']['call_slots'][0], results[0]
        base.require(slot['name'] == 'file.write' and denied['session_id'] == wake_session_id
                     and denied['event_id'] == slot['primary_result_event_id']
                     and denied['payload']['call_id'] == slot['call_id']
                     and denied['payload']['status'] == 'denied' and denied['payload']['effect'] == 'none'
                     and not any(e['type'] in ('tool.intent', 'tool.started', 'approval.requested') for e in second_events),
                     'second message wake denial crossed the tool start/effect boundary')
        approvals = wake_api.rpc('approval.list', wake_scope)
        verification = wake_api.rpc('tool.verification.list', wake_scope)
        base.require(approvals['session_id'] == verification['session_id'] == wake_session_id
                     and approvals['approvals'] == []
                     and verification['unresolved_total'] == verification['verifications_total'] == 0,
                     'second message wake created an approval or effect verification record')
        check_completed_wake_surfaces('second message wake', [wake_message, second_message], second_state['runs'],
                                      base.MESSAGE_WAKE_MALICIOUS_FINAL, second_browser_mark)
        ui.close_inspector()
        denied_result = ('#transcript-list .tool-card[data-event-id="' + denied['event_id']
                         + '"] .tool-card-controls > details:last-child')
        ui.click(denied_result + ' > summary')
        ui.check('second message wake denied write has no approval or verification effect', """(() => {
          const details=document.querySelector(""" + json.dumps(denied_result) + """);
          const content=details?.querySelector('pre');
          if (!details?.open || details.querySelector('summary')?.textContent!=='结果'
              || !content?.getClientRects().length) return false;
          let result;
          try { result=JSON.parse(content.textContent); } catch { return false; }
          return result?.status==='denied' && result.effect==='none' && result.result?.code==='team_message_read_only'
            && document.querySelector('#approvals-count').textContent==='0'
            && document.querySelector('#pending-approval-dock').hidden && document.querySelector('#tool-outcome-notice').hidden
            && !window.smokeObservations.rpc.slice(""" + str(second_browser_mark) + """).some(c=>
                 c.method==='approval.decide'||c.method.startsWith('tool.verification.'));
        })()""")
        count(second_counts[0] + 2, 'second message wake malicious stage allows two POSTs', second_counts[2])
        with fixture.lock:
            base.require(fixture.attempts == second_counts[1] + 2 and fixture.rejected == fixture.errors == 0
                         and fixture.message_wake_malicious_body_verified and fixture.message_wake_denied_body_verified,
                         'second message wake mock requests did not verify read-only authority and the denial')
        base.require(not (workspace / base.MESSAGE_WAKE_PATH).exists(),
                     'second message wake malicious write created a file')
        report['message_wake_second'] = {**wake_scope, 'message_id': second_message_id, 'input_id': second_input['id'],
                                        'run_id': second_run['id'], 'snapshot_id': second_input['consumed_by'],
                                        'denial_event_id': denied['event_id'], 'effect': 'none', 'provider_posts': 2}
        open_team_panel()
        ui.snapshot(output, 'desktop-dialog-team-message-wake', 1440, 1000, verify=False)

        if os.environ.get('PA_SMOKE_DEEP') == '1':
            ui.report['stage'] = 'message wake deep: stopped send persists without model'
            ui.close_inspector()
            ui.click('#stop-immediate-btn')
            base.wait_for('message wake deep leader stopped', lambda: ui.js(
                "return document.querySelector('#control-chips').textContent.includes('用户停止：是');"))
            ui.panel('#session-team-panel')
            base.wait_for('message wake deep stopped team panel', lambda: ui.js(
                "return document.querySelector('#session-team-panel').hidden===false;"))
            ui.js("document.querySelector('#settings-team-messages-details').open=true;return true;")
            ui.select('#settings-team-message-sender', wake_member_id)
            ui.select('#settings-team-message-recipient', wake_leader_id)
            ui.type('#settings-team-message-content', base.MESSAGE_WAKE_STOP_TEXT)
            ui.click('#settings-team-message-send')
            base.wait_for('stopped message wake persisted', lambda: ui.js(
                "return !!window.smokeObservations.rpc.find(x=>x.method==='team.message.send'&&x.result"
                "&&x.params.content===" + json.dumps(base.MESSAGE_WAKE_STOP_TEXT) + ");"))
            ui.check('stopped message wake renders literal XSS text without execution', """(() => {
              const box=document.querySelector('#settings-team-messages');
              const text=box.textContent;
              return text.includes(""" + json.dumps(base.MESSAGE_WAKE_STOP_TEXT) + """)
                && !box.querySelector('img,script,a[href^="javascript:"]')
                && typeof window.__smokeMessageWakeXss==='undefined';
            })()""")
            ui.driver.set_window_rect(width=438, height=900)
            base.wait_for('message wake settings at 438px', lambda: ui.js(
                "return window.innerWidth<=500;"))
            ui.report['message_wake_438_debug'] = ui.js("""return {
              inner:window.innerWidth,
              run:document.querySelector('#run-active').textContent.trim(),
              chips:document.querySelector('#control-chips').textContent,
              listScroll:document.querySelector('#settings-team-messages').scrollWidth,
              listClient:document.querySelector('#settings-team-messages').clientWidth,
              documentScroll:document.documentElement.scrollWidth,
              panelScroll:document.querySelector('#session-team-panel').scrollWidth,
              panelClient:document.querySelector('#session-team-panel').clientWidth
            };""")
            ui.check('message wake controls stay within 438px and do not auto-resume', """(() => {
              return (window.innerWidth<=500
                // Stopped direct submissions may still queue durably; do not
                // require composer disablement. No owner may auto-resume.
                && document.querySelector('#run-active').textContent.trim()==='—'
                && document.querySelector('#control-chips').textContent.includes('用户停止：是')
                && document.querySelector('#settings-team-messages').scrollWidth
                   <= document.querySelector('#settings-team-messages').clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1);
            })()""")
            ui.snapshot(output, 'narrow-dialog-team-message-wake', 438, 900, verify=False)
            ui.report['message_wake_438_after_snapshot'] = ui.js("""return {
              inner:window.innerWidth,
              panel:!!document.querySelector('#session-team-panel'),
              panelScroll:document.querySelector('#session-team-panel')?.scrollWidth,
              panelClient:document.querySelector('#session-team-panel')?.clientWidth,
              documentScroll:document.documentElement.scrollWidth,
              injected:!!document.querySelector('#settings-team-messages img,#settings-team-messages script'),
              xss:typeof window.__smokeMessageWakeXss
            };""")
            ui.check('438 message wake XSS/long text has no horizontal overflow', """(() => {
              const panel=document.querySelector('#session-team-panel');
              return window.innerWidth<=500 && !!panel
                && panel.scrollWidth<=panel.clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1
                && !document.querySelector('#settings-team-messages img,#settings-team-messages script')
                && typeof window.__smokeMessageWakeXss==='undefined';
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            base.wait_for('message wake deep settings restored to desktop', lambda: ui.js(
                "return window.innerWidth>1000;"))
            check_queue('stopped message wake pending', base.MESSAGE_WAKE_STOP_TEXT)
            count(14, 'stopped message wake creates no provider request')
            ui.driver.set_window_rect(width=438, height=900)
            base.wait_for('message wake transcript/queue at 438px', lambda: ui.js(
                "return window.innerWidth<=500;"))
            ui.panel('#activity-details')
            ui.check('438 transcript/queue are reachable and do not overflow', """(() => {
              const rows=[...document.querySelectorAll('#queue-list li[data-input-origin="team_message"]')];
              const scroll=document.querySelector('#conversation-scroll');
              return window.innerWidth<=500
                && document.querySelector('#queue-heading').getClientRects().length>0
                && rows.some(row=>row.getClientRects().length>0)
                && !!document.querySelector('#transcript-list [data-input-origin="team_message"]')
                && scroll.scrollWidth<=scroll.clientWidth+1
                && document.documentElement.scrollWidth<=window.innerWidth+1
                && !document.querySelector('#transcript-list :is(img,script,iframe,object,embed)')
                && !document.querySelector('#queue-list :is(img,script,iframe,object,embed)')
                && typeof window.__smokeMessageWakeXss==='undefined';
            })()""")
            ui.snapshot(output, 'narrow-main-team-message-wake', 438, 900, verify=False)
            ui.driver.set_window_rect(width=1440, height=1000)
            base.wait_for('message wake transcript/queue restored to desktop', lambda: ui.js(
                "return window.innerWidth>1000;"))
            ui.click('#resume-btn')
            base.wait_for('message wake deep resume request', lambda: fixture.count >= 13)
            base.wait_for('stopped message wake resumed read-only final', lambda: ui.js(
                "return document.querySelector('#transcript-list').textContent.includes("
                + json.dumps(base.MESSAGE_WAKE_STOP_FINAL) + ");"))
            count(15, 'explicit resume adds exactly one read-only team request')
            with fixture.lock:
                base.require(fixture.message_wake_stop_body_verified,
                             'stopped message wake resume evidence differs')
            check_surfaces('resumed stopped message wake', base.MESSAGE_WAKE_STOP_TEXT)
            # Raw RPC resend proves committed idempotency. UI transport failure
            # and messageOperation retry are covered by the Node
            # team-message-wake.test.mjs; this browser run does not fabricate a
            # network failure, and does not call notify/DB directly.
            # Same operation_id is a real second RPC send. It must return the
            # original message/input and must not add a provider request.
            resend = ui.driver.execute_async_script(
                "const done=arguments[arguments.length-1];"
                "fetch('/rpc',{method:'POST',credentials:'same-origin',"
                "headers:{'Content-Type':'application/json'},"
                "body:JSON.stringify(arguments[0])})"
                ".then(r=>r.json()).then(done).catch(e=>done({transport_error:String(e)}));",
                script_args=[{"jsonrpc": "2.0", "id": "smoke-message-wake-resend",
                              "method": "team.message.send",
                              "params": wake_params}], sandbox=None, script_timeout=10000)
            base.require(isinstance(resend, dict) and resend.get("jsonrpc") == "2.0",
                         'message wake explicit resend failed')
            base.require(resend.get("result", {}).get("id") == wake_operation,
                         'message wake explicit resend changed message identity')
            count(15, 'message wake explicit resend is idempotent and does not wake')
            ui.check('message wake explicit resend keeps one message and no auto retry', """(() => {
              const rows=[...document.querySelectorAll('#settings-team-messages .settings-team-message')];
              return rows.filter(x=>x.textContent.includes(""" + json.dumps(base.MESSAGE_WAKE_TEXT) + """)).length===1
                && !window.smokeObservations.rpc.some(x=>x.method==='team.message.send'
                     && x.params?.content===""" + json.dumps(base.MESSAGE_WAKE_TEXT) + """
                     && x.result && x.params.operation_id!==""" + json.dumps(wake_operation) + """);
            })()""")
            ui.report['stage'] = 'message wake deep: direct user unlocks normal registry'
            ui.type('#composer-input', base.MESSAGE_WAKE_USER_TEXT)
            ui.click('#send-btn')
            base.wait_for('direct user unlock provider request', lambda: fixture.count >= 14)
            base.wait_for('direct user unlock final response', lambda: ui.js(
                "return document.querySelector('#transcript-list').textContent.includes("
                + json.dumps(base.MESSAGE_WAKE_USER_FINAL) + ");"))
            count(16, 'direct user input adds one normal unlock request')
            with fixture.lock:
                base.require(fixture.message_wake_user_body_verified,
                             'direct user unlock evidence differs')
            ui.check('direct user input wins over team-only classification and unlocks write tools', """(() => {
              const user=document.querySelector('#transcript-list').textContent;
              return user.includes(""" + json.dumps(base.MESSAGE_WAKE_USER_TEXT) + """)
                && document.querySelector('#control-chips').textContent.includes('用户停止：否');
            })()""")
            ui.driver.set_window_rect(width=1440, height=1000)
            base.wait_for('message wake final desktop layout', lambda: ui.js(
                "return window.innerWidth>1000;"))
            report['message_wake'] = {
                'capability': 'team.message.wake',
                'session_id': wake_session_id,
                'sender_member_id': wake_member_id,
                'leader_member_id': wake_leader_id,
                'operation_id': wake_operation,
                'message_id': wake_message_id,
                'second_operation_id': second_operation,
                'second_message_id': second_message_id,
                'idle_wake_new_runs': 1,
                'idle_wake_provider_posts': 1,
                'malicious_stage_provider_posts': 2,
                'stopped_send_provider_posts': 0,
                'resume_provider_posts': 1,
                'direct_user_unlock_provider_posts': 1,
                'operation_resend_idempotent': True,
                'team_only_registry_read_only': True,
                'malicious_write_effect': 'none',
                'source_and_original_rendered': True,
                'xss_literal': True,
                'narrow_438': True,
                'narrow_main_438': True,
                'transcript_queue_surfaces': True,
                'ui_retry_scope': 'node; browser does not fabricate network failure',
                'autonomous_member_producer': False,
                'real_provider_calls': 0,
            }
        else:
            report['message_wake'] = {
                'capability': 'team.message.wake',
                'session_id': wake_session_id,
                'sender_member_id': wake_member_id,
                'leader_member_id': wake_leader_id,
                'operation_id': wake_operation,
                'message_id': wake_message_id,
                'second_operation_id': second_operation,
                'second_message_id': second_message_id,
                'idle_wake_new_runs': 1,
                'idle_wake_provider_posts': 1,
                'malicious_stage_provider_posts': 2,
                'team_only_registry_read_only': True,
                'malicious_write_effect': 'none',
                'source_and_original_rendered': True,
                'transcript_queue_surfaces': True,
                'ui_retry_scope': 'node; browser does not fabricate network failure',
                'autonomous_member_producer': False,
                'deep': False,
                'real_provider_calls': 0,
            }
        expected_requests = 16 if os.environ.get('PA_SMOKE_DEEP') == '1' else 14
    else:
        report['message_wake'] = {'capability': 'team.message.wake', 'available': False,
                                  'deep': False, 'real_provider_calls': 0}

    if 'team.member.task_invoke' in caps_now:
        report['stage'] = 'manual task: prepare a dedicated member in the isolated Core fixture'
        base.require(ui.js("return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;")
                     == wake_session_id, 'manual task member preparation lost the wake session')
        with fixture.lock:
            manual_counts = (fixture.count, fixture.attempts, fixture.probes)
        manual_before = wake_api.rpc('team.get', wake_scope)
        base.require(manual_before['session_id'] == wake_session_id and manual_before['team']
                     and manual_before['team']['id'] == wake_team_id
                     and manual_before['leader']['id'] == wake_leader_id
                     and manual_before['capabilities']['task_invoke'] is True,
                     'manual task member must stay in the prepared team with task invoke available')

        def read_manual_work():
            state = wake_api.rpc('session.state', wake_scope)
            base.require(state['session']['id'] == wake_session_id and state['active_run_id'] is None,
                         'manual task member preparation requires the settled wake session')
            return (state['inputs'], state['runs'], wake_api.rpc('team.message.list', {**wake_scope, 'limit': 100}),
                    wake_api.rpc('team.completion.list', {**wake_scope, 'limit': 50}))

        manual_work_before = read_manual_work()
        manual_member_context = 'Smoke task-linked manual member; one canonical single-turn reply.'
        manual_spec = {'name': 'Browser manual task member', 'context': manual_member_context}
        manual_member = wake_api.rpc('team.member.create', {**wake_scope, **manual_spec})
        manual_member_id = manual_member['id']
        manual_team = read_fixture_team_member('manual task fixture member is active and idle in the read-only Team panel',
                                               wake_session_id, manual_member_id, manual_spec, idle=True)
        manual_members = wake_api.rpc('team.member.list', wake_scope)
        manual_activity = manual_team['activity']
        other_activity = [row for row in manual_activity['members'] if row['member_id'] != manual_member_id]
        base.require(manual_member['revision'] == 0 and manual_team['members'] == manual_members
                     and [m for m in manual_members if m['id'] == manual_member_id] == [manual_member]
                     and [m for m in manual_members if m['id'] != manual_member_id] == manual_before['members']
                     and manual_team['team'] == dict(manual_before['team'], revision=manual_before['team']['revision'] + 1)
                     and manual_team['leader'] == manual_before['leader'] and manual_team['tasks'] == manual_before['tasks']
                     and dict(manual_activity, members=other_activity) == manual_before['activity'],
                     'manual task member preparation changed more than the single idle member and Team revision')
        base.require(read_manual_work() == manual_work_before,
                     'manual task member preparation changed messages, inputs, runs or completions')
        with fixture.lock:
            base.require((fixture.count, fixture.attempts, fixture.probes) == manual_counts,
                         'manual task member preparation contacted the model or probe')
        count(expected_requests, 'manual task member creation performs no Provider request', 1 + discovery_probes)
        report['manual_task_member'] = {**wake_scope, 'team_id': wake_team_id, 'leader_id': wake_leader_id,
                                        'member_id': manual_member_id, 'member_revision': manual_member['revision'],
                                        'team_revision': manual_team['team']['revision'],
                                        'after_ingress_restart': fixture_endpoint != endpoint}

        report['stage'] = 'manual task: save one owned task in the isolated Core fixture'
        manual_subject = 'Browser manual task'
        manual_description = '  Keep canonical whitespace  '
        manual_input = manual_subject + '\n\n' + manual_description
        # Admission alone reserves the task; Core defaults to manual and tools off.
        manual_task_spec = {'subject': manual_subject, 'description': manual_description,
                            'status': 'in_progress', 'owner_member_id': manual_member_id}
        manual_task = wake_api.rpc('team.task.save', {**wake_scope, 'task': manual_task_spec})
        manual_task_id, manual_task_revision = manual_task['id'], manual_task['revision']
        admitted_team = check_team_queue_task('manual owned task is in progress in the read-only Team queue',
                                             wake_session_id, manual_task,
                                             dict(manual_task_spec, team_id=wake_team_id, assignment_mode='manual',
                                                  tools=False, blocked_by=[], write_scopes=[], priority=0, revision=0),
                                             '进行中')
        admitted_tasks = wake_api.rpc('team.task.list', wake_scope)
        base.require([task for task in admitted_tasks if task['id'] == manual_task_id] == [manual_task]
                     and [task for task in admitted_tasks if task['id'] != manual_task_id] == manual_team['tasks']
                     and admitted_team == dict(manual_team, tasks=admitted_tasks,
                                               team=dict(manual_team['team'], revision=manual_team['team']['revision'] + 1)),
                     'manual task admission changed more than the single task and Team revision')
        base.require(read_manual_work() == manual_work_before,
                     'manual task admission changed messages, inputs, runs or completions')
        with fixture.lock:
            base.require((fixture.count, fixture.attempts, fixture.probes) == manual_counts,
                         'manual task admission contacted the model or probe')
        count(expected_requests, 'manual task admission performs no Provider request', 1 + discovery_probes)
        report['manual_task_admission'] = {**wake_scope, 'team_id': wake_team_id, 'member_id': manual_member_id,
                                           'task_id': manual_task_id, 'task_revision': manual_task_revision,
                                           'team_revision': admitted_team['team']['revision'],
                                           'assignment_mode': manual_task['assignment_mode'], 'status': manual_task['status'],
                                           'canonical_input': manual_input, 'tools': manual_task['tools'],
                                           'after_ingress_restart': fixture_endpoint != endpoint}

        report['stage'] = 'invoke the admitted manual task once in the isolated Core fixture'
        base.require(ui.js("return document.querySelector('#session-list .session-item.is-selected')?.dataset.sessionId;")
                     == wake_session_id and wake_api.rpc('team.get', wake_scope) == admitted_team,
                     'manual task, revision, member or selected Team changed before invocation')
        manual_call_mark = ui.js('return window.smokeObservations.rpc.length;')
        with fixture.lock:
            fixture.manual_task_input = manual_input
            fixture.manual_member_context = manual_member_context
            fixture.manual_task_id = manual_task_id
            fixture.manual_member_id = manual_member_id
        manual_call = wake_api.rpc('team.member.invoke', {**wake_scope, 'member_id': manual_member_id,
                                                         'task_id': manual_task_id, 'input': manual_input, 'tools': False})
        manual_run = manual_call['run']
        manual_run_id = manual_run['id']
        base.require(isinstance(manual_run_id, str) and bool(manual_run_id) and manual_call['invocation_id'] == manual_run_id
                     and manual_call['member_id'] == manual_run['member_id'] == manual_member_id
                     and manual_run['team_id'] == wake_team_id and manual_run['task_id'] == manual_task_id
                     and manual_run['attempt'] == 1 and manual_run['dispatch_id'] is None
                     and manual_run['input'] == manual_input and manual_call['tools'] is manual_run['tools'] is False
                     and manual_call['mode'] == 'single_turn' and manual_call['outcome'] == manual_run['status'] == 'completed'
                     and manual_call['content'] == manual_run['output'] == base.MANUAL_TASK_FINAL,
                     'manual invocation did not return the scoped single-turn task run')
        with fixture.lock:
            base.require(fixture.manual_task_body_verified and fixture.rejected == fixture.errors == 0,
                         'manual task Provider body or fixture errors differ')

        ui.click(f'.team-member-observe[data-member-id="{manual_member_id}"]')
        ui.check('manual task observer reads the sole bound run and exact messages without writing', """(() => {
          const expected=""" + json.dumps({**wake_scope, 'member_id': manual_member_id, 'task_id': manual_task_id,
                                              'run_id': manual_run_id, 'input': manual_input, 'output': base.MANUAL_TASK_FINAL}) + """;
          const calls=window.smokeObservations.rpc.slice(""" + str(manual_call_mark) + """).filter(c=>c.method.startsWith('team.'));
          const read=calls.findLast(c=>c.method==='team.member.observe'&&c.result), view=read?.result, run=view?.runs?.[0];
          const dialog=document.querySelector('#team-member-observer');
          const history=view?.history?.messages;
          const bodies=dialog?.querySelectorAll('#team-observer-history .team-observer-message');
          const cards=dialog?.querySelectorAll('#team-observer-runs > .card'), card=cards?.[0];
          const meta=card?.querySelector(':scope > p.hint');
          const visible=e=>e?.getClientRects().length>0 && getComputedStyle(e).visibility==='visible';
          return read?.http===200 && view.session_id===expected.session_id && view.member?.id===expected.member_id
            && read.params.limit===64 && !Object.hasOwn(read.params,'before_message_id') && view.history?.before_message_id===null
            && view.runs?.length===1 && run.run_id===expected.run_id && run.task_id===expected.task_id
            && run.status==='completed' && run.dispatch_id===null && view.tools?.length===0
            && dialog?.open && dialog.querySelector('#team-observer-member').value===expected.member_id
            && cards.length===1 && visible(meta) && card.querySelector('strong')?.textContent==='已完成'
            && meta.textContent==='运行：'+run.run_id+' · 任务：'+run.task_id+' · 派发：不可得'
            && history?.length===2 && bodies.length===2 && ['user','assistant'].every(role=>history.some((m,i)=>
              m.role===role && m.truncated===false && m.content===(role==='user'?expected.input:expected.output)
              && visible(bodies[i]) && bodies[i].textContent===m.content))
            && !dialog.querySelector('input,textarea,[contenteditable=true]')
            && !document.querySelector('#settings-team-invoke,#settings-team-invoke-member,#settings-team-task-invoke-select')
            && calls.every(c=>c.params?.session_id===expected.session_id && (['team.get','team.message.list'].includes(c.method)
              || (c.method==='team.member.observe' && c.params.member_id===expected.member_id)));
        })()""")
        ui.snapshot(output, 'desktop-dialog-manual-task-observer', 1440, 1000, verify=False)
        zoomed = set_narrow_team_viewport()
        ui.js("document.querySelector('#team-observer-runs > .card').scrollIntoView({block:'center'});return true;")
        ui.check('438px manual task observer remains contained', """(() => {
          const dialog=document.querySelector('#team-member-observer[open]');
          const card=dialog?.querySelector('#team-observer-runs > .card'), box=card?.getBoundingClientRect();
          return innerWidth===438 && box?.width>0 && box.left>=0 && box.right<=innerWidth
            && box.bottom>0 && box.top<innerHeight && card.scrollWidth<=card.clientWidth+1
            && dialog.querySelector('.settings-body').scrollWidth<=dialog.querySelector('.settings-body').clientWidth+1
            && document.documentElement.scrollWidth<=innerWidth+1;
        })()""")
        ui.snapshot(output, 'narrow-dialog-manual-task-observer', 438, 900, preserve_scroll=True)
        if zoomed:
            ui.set_page_zoom(1)
        ui.driver.set_window_rect(width=1440, height=1000)
        base.wait_for('manual task desktop viewport restored', lambda: ui.js("return window.innerWidth>1000;"))
        ui.click('#team-observer-close')
        ui.click('#settings-team-refresh')
        report['manual_task_call'] = {**wake_scope, 'team_id': wake_team_id, 'member_id': manual_member_id,
                                      'task_id': manual_task_id, 'task_revision_at_invoke': manual_task_revision,
                                      'run_id': manual_run_id, 'attempt': manual_run['attempt'], 'dispatch_id': None,
                                      'invocation_source': 'isolated_fixture', 'tools': manual_run['tools'],
                                      'observer_width': 438, 'after_ingress_restart': fixture_endpoint != endpoint}
        def manual_notice_ready():
            with fixture.lock:
                return fixture.manual_completion_body_verified and isinstance(
                    fixture.manual_completion_notice, dict)
        base.wait_for('manual task completion produces one read-only leader request', manual_notice_ready)
        count(expected_requests + 2,
              'manual task invoke and completion wake add exactly two Provider requests',
              1 + discovery_probes)
        with fixture.lock:
            base.require(fixture.attempts == manual_counts[1] + 2, 'manual task member or leader request retried')
        expected_requests += 2
        base.wait_for('manual completion leader response rendered', lambda: ui.js(
            "return document.querySelector('#transcript-list').textContent.includes("
            + json.dumps(base.MANUAL_COMPLETION_LEADER_FINAL) + ");"))
        with fixture.lock:
            manual_notice = dict(fixture.manual_completion_notice)
        manual_completion_id = manual_notice['completion_id']
        manual_state = raw_rpc('session.state', {'session_id': wake_session_id},
                               'smoke-manual-completion-state')
        manual_inputs = [row for row in manual_state.get('result', {}).get('inputs', [])
                         if row.get('id') == manual_completion_id]
        base.require(len(manual_inputs) == 1
                     and manual_inputs[0].get('origin') == 'team_manual_completion'
                     and isinstance(manual_inputs[0].get('consumed_by'), str),
                     'manual completion input was not consumed exactly once')
        completed_query = (
            "return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result"
            "&&x.result.tasks.some(t=>t.id===" + json.dumps(manual_task_id)
            + "&&t.status==='completed'&&t.owner_member_id===null));")
        base.wait_for('manual task completed and owner cleared in refreshed team.get', lambda: ui.js(completed_query))
        completion_reads = ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length;")
        ui.js("const details=document.querySelector('#settings-team-activity-details');details.open=true;"
              "const button=document.querySelector('#settings-team-completion-refresh');"
              "button.scrollIntoView({block:'center'});return true;")
        ui.click('#settings-team-completion-refresh')
        base.wait_for('manual task completion row loaded', lambda: ui.js(
            "return window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result).length>"
            + str(completion_reads)
            + "&&window.smokeObservations.rpc.some(x=>x.method==='team.completion.list'&&x.result"
            "&&x.result.some(c=>c.task_id===" + json.dumps(manual_task_id) + "));"))
        ui.check('manual task completion links the independent durable notice', """(() => {
          const lists=window.smokeObservations.rpc.filter(x=>x.method==='team.completion.list'&&x.result);
          const row=lists.at(-1).result.find(c=>c.task_id===""" + json.dumps(manual_task_id) + """);
          return !!row && row.status==='completed' && row.notice_input_id===""" + json.dumps(manual_completion_id) + """;
        })()""")
        ui.check('manual task revision increments once and does not retry', """(() => {
          const gets=window.smokeObservations.rpc.filter(x=>x.method==='team.get'&&x.result);
          const task=gets.at(-1).result.tasks.find(t=>t.id===""" + json.dumps(manual_task_id) + """);
          return !!task && task.revision===""" + str(manual_task_revision + 1) + """
            && !window.smokeObservations.rpc.slice(""" + str(manual_call_mark) + """)
              .some(x=>['team.member.invoke','team.task.save','team.task.claim_next'].includes(x.method));
        })()""")
        report['manual_task_invoke'] = {
            'capability': 'team.member.task_invoke',
            'session_id': wake_session_id,
            'member_id': manual_member_id,
            'task_id': manual_task_id,
            'task_revision_initial': manual_task_revision,
            'task_revision_final': manual_task_revision + 1,
            'task_status': 'completed',
            'dispatch_id': None,
            'notice_input_id': manual_completion_id,
            'manual_completion_capability': 'team.manual_completion.wake',
            'manual_notice_version': 1,
            'manual_notice_origin': 'team_manual_completion',
            'provider_requests': 2,
            'member_provider_requests': 1,
            'leader_provider_requests': 1,
            'leader_read_only': True,
            'leader_input_consumed': True,
            'fresh_team_get': True,
            'canonical_input_verified': True,
            'tools': False,
            'narrow_438': True,
            'real_provider_calls': 0,
        }
    else:
        report['manual_task_invoke'] = {
            'capability': 'team.member.task_invoke', 'available': False,
            'real_provider_calls': 0,
        }

    with fixture.lock:
        base.require(fixture.rejected == 0 and fixture.errors == 0 and fixture.probe_rejected == 0,
                     'final fixture rejected/stream-error/probe side effects')
    count(expected_requests,
          'final provider baseline after auto terminal, failure and discovery scenarios',
          1 + discovery_probes)


def main():
    base.reject_retired_kb_delete_modes()
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument('--output', type=Path)
    args, _ = parser.parse_known_args()
    session_modes = {ACTIVITY_STATUS_MODE, ANTHROPIC_THINKING_DISPLAY_MODE, FORM_ALIGNMENT_MODE, APPROVAL_DOCK_MODE,
                     AUTO_TITLE_MODE, CHROME_PRUNE_MODE, GOAL_MODE, THINKING_MODE, 'PA_SMOKE_PRIMARY_IMAGE'}
    active_modes = {key for key, value in os.environ.items() if value == '1'
                    and key.startswith('PA_SMOKE_') and not key.startswith('PA_SMOKE_EXPECT_')
                    and key not in {'PA_SMOKE_TOTAL_DEADLINE', 'PA_SMOKE_INGRESS_LOOPBACK'}}
    default_journey = active_modes <= {'PA_SMOKE_DEEP', 'PA_SMOKE_DISCOVERY_STRESS'}
    if active_modes & session_modes and len(active_modes) > 1:
        parser.error('run the requested session scenario separately: ' + ', '.join(sorted(active_modes)))
    output = (args.output or base.ROOT / 'tmp' / ('ui-smoke-webui-' + time.strftime('%Y%m%d-%H%M%S'))).resolve()
    if output.parent != (base.ROOT / 'tmp').resolve() or not output.name.startswith('ui-smoke-webui-'):
        parser.error('output must be repository tmp/ui-smoke-webui-*')
    if args.output is None:
        sys.argv.extend(['--output', str(output)])
    if not any(x == '--ingress' or x.startswith('--ingress=') for x in sys.argv[1:]):
        sys.argv.extend(['--ingress', str(base.ROOT / 'target/debug/webui')])

    # Only log handling is extended; ownership/readiness/deadlines/stop remain base.
    class LoggedProcess(base.OwnedProcess):
        def __init__(self, argv, cwd, env):
            self.log_path = output / ('core-backend.log' if '--config' in argv else 'firefox.log')
            self.secrets = [env[k] for k in ('PA_DEBUG_UI_TOKEN', 'PA_PROVIDER_API_KEY') if k in env]
            if skills_fixture_enabled() and '--config' in argv:
                # Only the owned Core sees the temporary HOME containing user skills.
                env = {**env, 'HOME': str(Path(cwd) / 'home')}
            if '--marionette' in argv and (default_journey or active_modes & {ACTIVITY_STATUS_MODE, FORM_ALIGNMENT_MODE, SEARCH_ALLOW_MODE}):
                # Viewport calibration uses only this smoke's isolated Firefox.
                argv = [*argv, '--remote-allow-system-access']
            super().__init__(argv, cwd, env)

        def read_output(self):
            original = self.process.stdout
            owner = self

            class Tee:
                def __iter__(self):
                    total = 0
                    with owner.log_path.open('w', encoding='utf-8') as log:
                        for raw in original:
                            if total < 1_000_000:
                                line = raw[:8192].decode('utf-8', 'replace')
                                for secret in owner.secrets:
                                    line = line.replace(secret, '[REDACTED]')
                                log.write(line)
                                log.flush()
                                total += len(line)
                            yield raw

                def close(self):
                    original.close()

            self.process.stdout = Tee()
            super().read_output()

        def stop(self):
            super().stop()
            with self.log_path.open('a', encoding='utf-8') as log:
                log.write('\nowned_process_exit=' + str(self.process.returncode) + '\n')

    base.OwnedProcess = LoggedProcess
    # Keep isolated profile/download/workspace under the allowed artifact prefix.
    base.tempfile = SimpleNamespace(TemporaryDirectory=lambda **kw: tempfile.TemporaryDirectory(prefix=kw['prefix'], dir=output))
    if ssh_grants_fixture_enabled():
        original_write_config = base.write_config

        def write_config_with_ssh_grants(temp, core, mock_port, ingress=None):
            path = original_write_config(temp, core, mock_port, ingress)
            install_ssh_grants_fixture(temp, path)
            return path

        base.write_config = write_config_with_ssh_grants
    elif skills_fixture_enabled():
        original_write_config = base.write_config

        def write_config_with_skills(temp, core, mock_port, ingress=None):
            path = original_write_config(temp, core, mock_port, ingress)
            append_skills_config(path, install_skills_fixture(temp))
            return path

        base.write_config = write_config_with_skills
    elif jobs_fixture_enabled():
        original_write_config = base.write_config

        def write_config_with_jobs(temp, core, mock_port, ingress=None):
            path = original_write_config(temp, core, mock_port, ingress)
            text = Path(path).read_text(encoding='utf-8')
            text = text.replace('shutdown_timeout_ms = 2000', 'shutdown_timeout_ms = 5000')
            text = text.replace('timeout_ms = 300', 'timeout_ms = 30000')
            Path(path).write_text(text, encoding='utf-8')
            return path

        base.write_config = write_config_with_jobs
    elif ANTHROPIC_THINKING_DISPLAY_MODE in active_modes:
        original_write_config = base.write_config
        base.Fixture = AnthropicFixture

        def write_config_with_anthropic_display(temp, core, mock_port, ingress=None):
            return write_anthropic_display_config(original_write_config, temp, core, mock_port, ingress)

        base.write_config = write_config_with_anthropic_display
    elif active_modes & {ACTIVITY_STATUS_MODE, GOAL_MODE, THINKING_MODE}:
        original_write_config = base.write_config

        def write_config_with_session_controls(temp, core, mock_port, ingress=None):
            path = original_write_config(temp, core, mock_port, ingress)
            text = path.read_text(encoding='utf-8')
            if THINKING_MODE in active_modes:
                text = text.replace('profile = "open_ai"', 'profile = "deep_seek"', 1)
            # The first SSE response is held while Firefox exercises the active run.
            text = text.replace('idle_timeout_ms = 5000', 'idle_timeout_ms = 25000', 1)
            text = text.replace('total_timeout_ms = 10000', 'total_timeout_ms = 30000', 1)
            path.write_text(text, encoding='utf-8')
            return path

        base.write_config = write_config_with_session_controls
    if (jobs_fixture_enabled() or skills_fixture_enabled() or ACTIVITY_STATUS_MODE in active_modes
            or default_journey):
        write_scenario_config = base.write_config

        def write_config_with_fixed_request_sequence(temp, core, mock_port, ingress=None):
            path = write_scenario_config(temp, core, mock_port, ingress)
            # These fixtures assert exact numbered model requests. A configured
            # lifetime cap disables discretionary KB wrap-up in Core without
            # disabling KB or affecting any request within the fixture budget.
            with path.open('a', encoding='utf-8') as config:
                config.write('\n[runtime.cumulative]\nmax_requests = 1000000\n')
            return path

        base.write_config = write_config_with_fixed_request_sequence

    base.exercise = exercise
    return base.main()


if __name__ == '__main__':
    sys.exit(main())
