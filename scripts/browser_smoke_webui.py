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
import math
import os
import re
import shlex
import sys
import tempfile
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Callable
from uuid import uuid4

import browser_smoke as base
from browser_smoke_anthropic_thinking import (MODE as ANTHROPIC_THINKING_DISPLAY_MODE, AnthropicFixture,
                                              exercise_thinking_display, write_config as write_anthropic_display_config)
from browser_smoke_provider_continuation import (
    MODES as PROVIDER_CONTINUATION_MODES,
    exercise_provider_continuation_settings,
)
from browser_smoke_questions import exercise_questions
from browser_smoke_search_allow import exercise_search_allow
from browser_smoke_skill_selection import (SKILLS_EXTRA_BODY, SKILLS_PROJECT_BODY_V1, SKILLS_USER_BODY,
                                          exercise_skills, skills_manifest)
from browser_smoke_session_controls import (ACTIVITY_STATUS_MODE, APPROVAL_DOCK_MODE, AUTO_TITLE_MODE, CHROME_PRUNE_MODE,
                                            GOAL_MODE, THINKING_MODE, exercise_activity_status, exercise_approval_dock,
                                            exercise_automatic_title, exercise_chrome_prune, exercise_goal,
                                            exercise_send_failure, exercise_thinking, login_and_create)
from browser_smoke_settings_layout import FORM_ALIGNMENT_MODE, exercise_form_alignment

CORE_JOURNEY_MODE = 'PA_SMOKE_CORE_JOURNEY'
KB_JOURNEY_MODE = 'PA_SMOKE_KB_JOURNEY'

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
SEARCH_ALLOW_MODE = 'PA_SMOKE_SEARCH_ALLOW'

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
        '#!/bin/sh\nprintf executed > ' + shlex.quote(str(workspace.resolve() / 'skill-executed')) + '\n', encoding='utf-8')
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

    def set_site_zoom(self, scale):
        # The isolated profile's native site zoom survives a real reload; reset removes it.
        with self.driver.using_context(self.driver.CONTEXT_CHROME):
            self.driver.execute_script('return arguments[0]===1 ? window.FullZoom.reset() : window.FullZoom.setZoom(arguments[0]);',
                                       script_args=[scale], sandbox=None)

    def set_narrow_viewport(self, width, *, reloadable=False):
        self.driver.set_window_rect(width=width, height=900)
        native_width = self.js('return window.innerWidth;')
        zoomed = native_width != width
        if zoomed:
            # Firefox persists site zoom to two decimals. Use an exact storable factor for reloads.
            scale, apply = (1.25, self.set_site_zoom) if reloadable else (4 / 3, self.set_page_zoom)
            if not reloadable and round(width * scale) < native_width:
                # At 360px even 4/3 would request less than Firefox's minimum outer width.
                scale = math.ceil(2 * native_width / width) / 2
            self.driver.set_window_rect(width=round(width * scale), height=900)
            apply(scale)
        return zoomed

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

    def click_with_rpc_cursor(self, selector: str, *, data_key: str | None = None,
                              after_click: Callable[[], None] | None = None) -> tuple[int, str | None]:
        # Capture before the page handler, not before WebDriver waits for the element.
        self.js("""
          const [selector,key]=arguments;
          let sample=null;
          function capture(event){
            const target=event.isTrusted && event.target?.closest?.(selector);
            if(!target)return;
            window.removeEventListener('click',capture,true);
            sample=[window.smokeObservations.rpc.length,key===null ? null : (target.dataset[key]??null)];
          }
          window.addEventListener('click',capture,true);
          window.__smokeTakeClickCursor=()=>{
            window.removeEventListener('click',capture,true);
            delete window.__smokeTakeClickCursor;
            return sample;
          };
        """, selector, data_key)
        take = 'return window.__smokeTakeClickCursor?.()??null;'
        try:
            self.click(selector)
            if after_click is not None:
                after_click()
        except BaseException:
            with contextlib.suppress(Exception):
                self.js(take)
            raise
        sample = self.js(take)
        base.require(sample is not None, 'native click not observed for ' + selector)
        cursor, value = sample
        return cursor, value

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

    def click_with_native_confirmation(self, selector: str, *, accept: bool, expected_text: str,
                                       trusted_cursor: bool = False) -> int:
        """Restore the native confirm for this click; optionally sample at the trusted event."""
        cursor = self.js("""
          const o=window.smokeObservations;
          if(typeof window.__smokeNativeConfirm!=='function'||!Array.isArray(o?.rpc))return null;
          o.previousSmokeConfirm=window.confirm;
          window.confirm=window.__smokeNativeConfirm;
          return o.rpc.length;
        """)
        base.require(type(cursor) is int and cursor >= 0, 'native confirmation unavailable')

        def finish_confirmation():
            self.take_alert(accept=accept, expected_text=expected_text)

        try:
            if trusted_cursor:
                # Close the dialog before WebDriver asks for the captured event sample.
                cursor, _ = self.click_with_rpc_cursor(selector, after_click=finish_confirmation)
            else:
                self.click(selector)
                finish_confirmation()
        finally:
            self.js("""
              const o=window.smokeObservations;
              window.confirm=o.previousSmokeConfirm;
              delete o.previousSmokeConfirm;
            """)
        return cursor

    def take_alert(self, accept=False, timeout=10, *, expected_text=None):
        from marionette_driver.errors import NoAlertPresentException
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                alert = self.driver.switch_to_alert()
                text = alert.text
                if expected_text is not None and text != expected_text:
                    alert.dismiss()
                    raise base.Failure('unexpected native confirmation text')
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

    def snapshot(self, output, name, width, height, verify=False, follow_bottom=True, *,
                 preserve_scroll=False, expected_size=None):
        # A measured frame must not be resized, even when following the conversation.
        viewport_frame = preserve_scroll or expected_size is not None
        if not viewport_frame:
            self.driver.set_window_rect(width=width, height=height)
        if not preserve_scroll:
            self.js("window.scrollTo(0,0); const e=document.querySelector('#conversation-scroll');if(e&&arguments[0])e.scrollTop=e.scrollHeight;", follow_bottom)
        if verify:
            self.check(name + ' no horizontal overflow',
                       'document.documentElement.scrollWidth<=document.documentElement.clientWidth+1')
            self.report.setdefault('viewport', {})[name + ' width'] = self.js('return window.innerWidth;')
            self.check(name + ' readable conversation and composer', "['#chat-title','#composer-input','#chat-meta'].every(s=>{const e=document.querySelector(s),r=e.getBoundingClientRect();return r.width>=160&&r.height>=16&&getComputedStyle(e).fontSize!=='0px';})")
            if width == 420:
                self.check('narrow viewport', 'window.innerWidth<=500')
                self.report.setdefault('viewport', {})[name] = self.js('return window.innerWidth;')
        data = base64.b64decode(self.driver.screenshot(format='base64', full=not viewport_frame), validate=True)
        base.require(data.startswith(b'\x89PNG\r\n\x1a\n'), 'screenshot is not PNG')
        if expected_size is not None:
            size = [int.from_bytes(data[i:i + 4], 'big') for i in (16, 20)]
            base.require(data[12:16] == b'IHDR' and size == expected_size,
                         name + ': PNG dimensions differ from measured viewport')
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
            const sessionAsset=entry.method==='session.asset';
            const archiveAsset=entry.method==='kb.export.asset'||(sessionAsset&&typeof entry.params?.export_id==='string');
            if(archiveAsset&&snapshot){
              // Observe the decoded page length, never the sensitive ZIP payload.
              const {data_base64,...metadata}=snapshot;
              let decoded_bytes=null;
              try{if(typeof data_base64==='string')decoded_bytes=window.atob(data_base64).length;}catch{}
              entry.result={...metadata,decoded_bytes};
            }else{
              entry.result=sessionAsset&&snapshot?{...snapshot,data_base64:'[temporary archive bytes omitted]'}:snapshot;
            }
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


def exercise_focused_workspace_kb(ui, endpoint, token, fixture, output, report):
    from browser_smoke_catalog_settings import observed_capabilities
    from browser_smoke_kb_journey import exercise_kb_workspace_journey

    report['journey'] = 'workspace-kb'
    report['boundaries'] = {'provider': 'local mock', 'real_s1': False, 'old_core_firefox': False,
                            'full_wiring': False, 'merge_archive_export': False}
    login_and_create(ui, endpoint, token, observe, 'Workspace KB smoke fixture')
    exercise_kb_workspace_journey(ui, output, endpoint, observed_capabilities(ui), report, observe)
    report['stage'] = 'workspace KB makes zero model requests or probes'
    with fixture.lock:
        base.require((fixture.count, fixture.attempts, fixture.rejected, fixture.errors,
                      fixture.probes, fixture.probe_rejected) == (0, 0, 0, 0, 0, 0), report['stage'])
    report['checks'].append(report['stage'])
    ui.check('workspace KB main tab has no page errors', 'window.smokeObservations.errors===0')


def exercise(driver, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    base.reject_retired_kb_delete_modes()
    ui = Browser(driver, report)
    try:
        if os.environ.get(KB_JOURNEY_MODE) == '1':
            exercise_focused_workspace_kb(ui, endpoint, token, fixture, output, report)
        elif ssh_grants_fixture_enabled():
            exercise_ssh_grants(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
        elif os.environ.get(SEARCH_ALLOW_MODE) == '1':
            exercise_search_allow(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get(FORM_ALIGNMENT_MODE) == '1':
            exercise_form_alignment(ui, endpoint, token, fixture, output, report, observe)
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
            exercise_skills(ui, endpoint, token, workspace, fixture, output, report, observe)
        elif jobs_fixture_enabled():
            from browser_smoke_jobs import exercise_jobs
            exercise_jobs(ui, endpoint, token, workspace, fixture, output, report, observe)
        elif questions_fixture_enabled():
            exercise_questions(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get(ACTIVITY_STATUS_MODE) == '1':
            exercise_activity_status(ui, endpoint, token, fixture, report, observe)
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
            from browser_smoke_progress import exercise_progress
            exercise_progress(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_AUTOMATIONS') == '1':
            from browser_smoke_automations import exercise_automations
            exercise_automations(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_MEMBER_OBSERVATION') == '1':
            from browser_smoke_member_observation import exercise_member_observation
            exercise_member_observation(ui, endpoint, token, report, observe, fixture)
        elif os.environ.get('PA_SMOKE_SESSION_GRANTS') == '1':
            from browser_smoke_session_grants import exercise_history_grants
            exercise_history_grants(ui, endpoint, token, workspace, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_WORKSPACE_LIFECYCLE') == '1':
            from browser_smoke_workspace_lifecycle import exercise_workspace_lifecycle
            exercise_workspace_lifecycle(ui, endpoint, token, workspace, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_GRANTS') == '1':
            from browser_smoke_global_grants import exercise_global_grants
            exercise_global_grants(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_WORKSPACE_HISTORY') == '1':
            from browser_smoke_session_history import exercise_workspace_history
            exercise_workspace_history(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_SEND_FAILURE') == '1':
            exercise_send_failure(ui, endpoint, token, fixture, output, report, observe)
        elif os.environ.get('PA_SMOKE_HISTORY') == '1':
            from browser_smoke_session_history import exercise_history
            exercise_history(ui, endpoint, token, fixture, output, report, observe)
        else:
            exercise_ui(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report)
            # Finish later independent checks first; their exceptions keep their own stage.
            deep = report.get('deep')
            if isinstance(deep, dict) and deep.get('status') == 'blocked':
                report.update(stage=deep['stage'], error='requested deep scenario blocked (see report.deep)')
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
            evidence = report['send_failure'] if 'send_failure' in report else ui.js('return window.smokeObservations;')
            (output / 'browser-evidence.json').write_text(json.dumps(evidence, ensure_ascii=False, indent=2)+'\n', encoding='utf-8')
            report['evidence'] = str((output / 'browser-evidence.json').relative_to(base.ROOT))


def exercise_ui(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report):
    from browser_smoke_default_journey import exercise_default_journey

    return exercise_default_journey(
        ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report,
        deep_enabled=os.environ.get('PA_SMOKE_DEEP') == '1', core_only=os.environ.get(CORE_JOURNEY_MODE) == '1',
        observe=observe, discovery_fixture=DiscoveryFixture, capability_contract=full_wiring_capability_contract,
    )


def main():
    base.reject_retired_kb_delete_modes()
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument('--output', type=Path)
    args, _ = parser.parse_known_args()
    session_modes = {ACTIVITY_STATUS_MODE, ANTHROPIC_THINKING_DISPLAY_MODE, FORM_ALIGNMENT_MODE, APPROVAL_DOCK_MODE,
                     AUTO_TITLE_MODE, CHROME_PRUNE_MODE, GOAL_MODE, THINKING_MODE, 'PA_SMOKE_PRIMARY_IMAGE'}
    requested_modes = {key for key, value in os.environ.items() if value == '1'
                       and key.startswith('PA_SMOKE_')
                       and key not in {'PA_SMOKE_TOTAL_DEADLINE', 'PA_SMOKE_INGRESS_LOOPBACK'}}
    active_modes = {key for key in requested_modes if not key.startswith('PA_SMOKE_EXPECT_')}
    focused_modes = active_modes & {CORE_JOURNEY_MODE, KB_JOURNEY_MODE}
    for mode in sorted(focused_modes):
        conflicts = requested_modes - {mode}
        if os.environ.get('PA_OFFICE_PREVIEW_HOME'):
            conflicts.add('PA_OFFICE_PREVIEW_HOME')
        if conflicts:
            parser.error(mode + ' must run separately from: ' + ', '.join(sorted(conflicts)))
    uses_default_fixture = bool(focused_modes) or active_modes <= {'PA_SMOKE_DEEP', 'PA_SMOKE_DISCOVERY_STRESS'}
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
            if '--marionette' in argv and (uses_default_fixture or active_modes in (
                    {QUESTIONS_ENV}, {'PA_SMOKE_IMAGES'}, {'PA_SMOKE_IMAGE_UPLOADS'}, {'PA_SMOKE_AUTOMATIONS'})
                    or active_modes & {ACTIVITY_STATUS_MODE, FORM_ALIGNMENT_MODE, SEARCH_ALLOW_MODE, SKILLS_ENV, JOBS_ENV,
                                       'PA_SMOKE_WORKSPACE_LIFECYCLE', 'PA_SMOKE_WORKSPACE_HISTORY',
                                       'PA_SMOKE_PROGRESS', 'PA_SMOKE_SESSION_GRANTS', 'PA_SMOKE_GRANTS'}):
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
            or uses_default_fixture):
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
