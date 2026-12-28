"""Shared Firefox driver and evidence observer for isolated smoke journeys."""

import base64
import contextlib
import json
import math
import time
from typing import Callable

import browser_smoke as base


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

    def expand_run_history(self) -> None:
        """Request the lazy history before inspecting individual run rows."""
        self.check('run history available', "!document.querySelector('#runs-toggle-btn').disabled")
        self.js("document.querySelector('#runs-toggle-btn[aria-expanded=false]')?.click();")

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
        if self.js("const e=document.querySelector(arguments[0]);return !!(e?.closest('#inspector-session-space')&&document.querySelector('#inspector-session-space')?.hidden);", selector):
            self.click('#inspector-space-session')
        # A control in an inactive subtab is reached through its real tab button.
        panel = self.js("const e=document.querySelector(arguments[0]);const p=e?.closest('[data-tab-panel]');return p&&!p.hidden&&p.dataset.tabActive!=='true'?p.id:null;", selector)
        if panel:
            self.click('[data-panel-target=' + json.dumps(panel) + ']')
        # Run actions live behind the composer's expander beside the send button.
        if self.js("const e=document.querySelector(arguments[0]);const m=e?.closest('#run-actions-menu');return !!(m&&m.hidden);", selector):
            self.click('#run-actions-toggle')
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
        # Inspector tabs share a horizontal rail; bring any clipped tab into view
        # before clicking instead of opening a separate More menu.
        self.js("""const e=document.querySelector(arguments[0]);
          if(e&&e.closest('#inspector-nav'))e.scrollIntoView({block:'nearest',inline:'nearest'});
          return true;""", selector)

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
        if self.js("const e=document.querySelector(arguments[0]);return !!e&&e.dataset.tabActive!=='true';", selector):
            # Grouped panels share their owner tab's aria-controls list.
            self.click('#inspector-nav [aria-controls~=' + json.dumps(selector[1:]) + ']')
        if not self.js('return document.querySelector(arguments[0]).open;', selector):
            # Collapsible sections open through their own summary.
            if self.js("const e=document.querySelector(arguments[0]);const s=e?.querySelector(':scope > summary');return !!s&&!s.hidden&&s.getClientRects().length>0;", selector):
                self.click(selector + ' > summary')
            else:
                # The target may live in a grouped panel owned by its tab.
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
            self.click('#inspector-toggle')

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
