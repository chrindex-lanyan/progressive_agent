"""Real Firefox/Core/WebUI Search Allow settings journey, loopback only."""

import contextlib
import json

import browser_smoke as base


def exercise_search_allow(ui, endpoint, token, fixture, output, report, observe):
    """Use the real provider settings dialog with only the owned loopback fixture."""
    card = '#settings-providers .settings-provider'

    def field(name):
        return card + ' input[id$="-' + name + '"]'

    def replace(name, value):
        from marionette_driver.by import By
        selector = field(name)
        ui.driver.find_element(By.CSS_SELECTOR, selector).clear()
        ui.type(selector, value)
        ui.check('edited search ' + name, f'document.querySelector({json.dumps(selector)}).value==={json.dumps(value)}')

    choice = field('web_search_policy')
    hint = card + ' [id$="-web_search_policy_hint"]'
    search = field('web_search')
    origin = f'http://127.0.0.1:{fixture.server_port}'
    first_endpoint = origin + '/v1/tools/search'
    edited_base = origin + '/reviewed/v1/'
    edited_endpoint = origin + '/reviewed/v1/tools/search'
    saves = 0

    def save(label, provider, base_url, reviewed_endpoint, binding=None, enabled=True):
        nonlocal saves
        saves += 1
        ui.click('#settings-save')
        expected = json.dumps([saves, provider, base_url, reviewed_endpoint, binding, enabled])
        return ui.check(label, """(([ordinal,id,target,endpoint,binding,enabled]) => {
          const rows=window.smokeObservations.rpc;
          const saves=rows.filter(row=>row.method==='provider.settings.save');
          const write=saves.at(-1);
          if(saves.length!==ordinal||!write.result)return false;
          const index=rows.indexOf(write);
          const previous=rows.slice(0,index).findLast(row=>row.method==='provider.settings.get'&&row.result);
          const fresh=rows.slice(index+1).findLast(row=>row.method==='provider.settings.get'&&row.result);
          const sent=write.params.catalog.providers[id];
          const saved=fresh?.result?.catalog?.providers?.[id];
          if(!previous?.result?.revision||write.params.expected_revision!==previous.result.revision
            ||!fresh?.result?.revision||!sent||!saved
            ||write.params.catalog.default.provider_id!==id||fresh.result.catalog.default.provider_id!==id
            ||!document.querySelector('#settings-status').textContent.includes('已重新读取服务端目录'))return false;
          const policyMatches=p=>binding
            ? Object.keys(p.web_search_policy||{}).length===2
              &&p.web_search_policy.mode==='allow'&&p.web_search_policy.binding_sha256===binding
            : !Object.hasOwn(p,'web_search_policy');
          if(![sent,saved].every(p=>p.profile==='deep_seek'&&p.enabled===true
            &&(enabled?p.web_search===true:!Object.hasOwn(p,'web_search'))
            &&p.base_url===target&&policyMatches(p)))return false;
          const review=fresh.result.search_policy_review;
          if(!enabled)return review===null;
          const choice=document.querySelector(""" + json.dumps(choice) + """);
          const hint=document.querySelector(""" + json.dumps(hint) + """);
          return review?.provider_id===id&&review.profile==='deep_seek'
            &&review.endpoint===endpoint&&/^[a-f0-9]{64}$/.test(review.binding_sha256)
            &&JSON.stringify(review.transport?.headers)==='{}'&&review.transport.proxy===null
            &&(!binding||review.binding_sha256===binding)
            &&choice&&!choice.disabled&&choice.checked===Boolean(binding)
            &&hint?.textContent.includes(endpoint)&&review;
        })(""" + expected + ')')

    def blocked(label):
        ui.check(label, """(() => {
          const choice=document.querySelector(""" + json.dumps(choice) + """);
          const hint=document.querySelector(""" + json.dumps(hint) + """);
          return choice?.disabled&&!choice.checked&&hint?.textContent.includes('先以 Ask 保存');
        })()""")

    @contextlib.contextmanager
    def narrow_reachable(selector, label, screenshot, companion=None):
        window = ui.driver.set_window_rect(width=450, height=900)
        base.require(window['height'] == 900, f'unexpected narrow Firefox window: {window}')
        # Firefox may clamp the outer window width. Keep the actual CSS viewport at 450px.
        zoom = ui.js('return innerWidth;') / 450
        try:
            if zoom != 1:
                ui.set_page_zoom(zoom)
            ui.js("document.querySelector(arguments[0]).scrollIntoView({block:'center',inline:'nearest'});", selector)
            expression = """(([selector,companion]) => {
              const input=document.querySelector(selector), dialog=input?.closest('#settings-dialog');
              const body=input?.closest('.settings-body'), label=input?.closest('label');
              const hint=companion?document.querySelector(companion):null;
              const d=dialog?.getBoundingClientRect(), b=body?.getBoundingClientRect();
              if(!d||!b||!label||(companion&&!hint))return false;
              const reachable=node=>{
                const box=node.getBoundingClientRect();
                return box.width>0&&box.height>0&&box.left>=Math.max(0,d.left,b.left)
                  &&box.right<=Math.min(innerWidth,d.right,b.right)&&box.top>=Math.max(0,d.top,b.top)
                  &&box.bottom<=Math.min(innerHeight,d.bottom,b.bottom)
                  &&node.contains(document.elementFromPoint(box.x+box.width/2,box.y+box.height/2));
              };
              return innerWidth===450&&!input.disabled&&reachable(input)&&reachable(label)
                &&dialog.scrollWidth<=dialog.clientWidth+1&&body.scrollWidth<=body.clientWidth+1
                &&(!hint||reachable(hint));
            })(""" + json.dumps([selector, companion]) + ')'
            ui.check(label, expression)
            ui.snapshot(output, screenshot, 450, 900, preserve_scroll=True)
            base.require(ui.js('return ' + expression), 'search settings control moved during screenshot')
            yield
        finally:
            if zoom != 1:
                ui.set_page_zoom(1)

    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('search settings login ready', "!document.querySelector('#app-view').hidden")
    ui.open_workspace_settings()
    ui.click('#settings-tab-provider')
    ui.check('search settings start with no trusted supplier', """(() => {
      const last=window.smokeObservations.rpc.findLast(row=>row.method==='provider.settings.get'&&row.result);
      const provider=last?.result?.catalog?.providers?.legacy;
      return provider?.profile==='open_ai'&&!Object.hasOwn(provider,'web_search')
        &&!Object.hasOwn(provider,'web_search_policy')&&last.result.search_policy_review===null
        &&document.querySelectorAll('#settings-providers .settings-provider').length===1;
    })()""")
    ui.click(card + ' .settings-provider-toggle')
    ui.select(card + ' select[id$="-profile"]', 'deep_seek')
    ui.click(search)
    blocked('unsaved search supplier defaults to Ask')
    first = save('saved search supplier is Ask and Core supplies canonical endpoint', 'legacy', origin, first_endpoint)

    with narrow_reachable(choice, 'review and Allow control reachable at 450px', 'search-allow-review-narrow', hint):
        ui.click(choice)
        save('explicit Allow persists the reviewed binding on readback', 'legacy', origin, first_endpoint,
             first['binding_sha256'])
    ui.driver.set_window_rect(width=1440, height=1000)
    replace('base_url', edited_base)
    blocked('endpoint edit immediately invalidates Allow and old review')
    edited = save('edited endpoint must first save Ask and refresh review', 'legacy', edited_base, edited_endpoint)
    base.require(edited['binding_sha256'] != first['binding_sha256'], 'new endpoint reused the original search binding')
    ui.click(choice)
    save('edited endpoint can be explicitly trusted after fresh review', 'legacy', edited_base, edited_endpoint,
         edited['binding_sha256'])

    renamed_id = 'loopback-search'
    replace('id', renamed_id)
    blocked('supplier identity edit immediately invalidates Allow and old review')
    renamed = save('edited supplier must first save Ask and refresh review', renamed_id, edited_base, edited_endpoint)
    base.require(len({item['binding_sha256'] for item in (first, edited, renamed)}) == 3,
                 'supplier identity did not produce a distinct search binding')
    ui.click(choice)
    save('edited supplier can be explicitly trusted after fresh review', renamed_id, edited_base, edited_endpoint,
         renamed['binding_sha256'])

    with narrow_reachable(search, 'search enable control reachable at 450px', 'search-allow-disable-narrow'):
        ui.click(search)
        ui.check('disabling search removes the Allow control', f'!document.querySelector({json.dumps(choice)})')
        save('disabled search drops stored Allow and Core review', renamed_id, edited_base, None, enabled=False)
        ui.click('#settings-close')
        ui.check('search settings close cleanly', "!document.querySelector('#settings-dialog').open")
    with fixture.lock:
        base.require(not any((fixture.count, fixture.attempts, fixture.rejected, fixture.errors,
                              fixture.probes, fixture.probe_rejected)), 'settings unexpectedly contacted the fixture')
    report['boundaries'] = {'provider': 'loopback', 'real_provider_calls': 0, 'settings_only': True}
    report['search_allow'] = {
        'provider_settings_saves': saves, 'reviews': [first, edited, renamed],
        'disabled_clears_allow': True, 'narrow_width': 450,
    }
