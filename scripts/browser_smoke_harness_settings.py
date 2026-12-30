"""Browser smoke checks for the Harness settings center."""

from __future__ import annotations

import json
from collections.abc import Iterator
from contextlib import contextmanager, suppress
from pathlib import Path
from typing import TYPE_CHECKING

import browser_smoke as base
from browser_smoke_viewport import capture_viewport_target, narrow_viewport

if TYPE_CHECKING:
    from browser_smoke_browser import Browser


def exercise_harness_settings(ui, output, report, caps_now, settings_tabs):
    ui.open_workspace_settings()
    tab_count = ui.check('harness settings center exposes capability-gated tabs', """(() => {
          const dialog=document.querySelector('#settings-dialog');
          const nav=dialog?.querySelector('#settings-tabs');
          if(!dialog?.open||!nav||nav.hidden)return false;
          const expected=""" + json.dumps(settings_tabs) + """;
          const tabs=[...nav.querySelectorAll('.settings-tab')], visible=tabs.filter(tab=>!tab.hidden);
          const selected=visible.map(tab=>tab.getAttribute('aria-selected'));
          return visible.length===expected.length &&
            expected.every(name=>visible.some(tab=>tab.id==='settings-tab-'+name)) &&
            tabs.every(tab=>tab.disabled===tab.hidden) &&
            selected.every(value=>value==='true'||value==='false') && selected.filter(value=>value==='true').length===1 &&
            !dialog.querySelector('#settings-panel-runtime input[type=password],#settings-panel-approval input[type=password],#settings-panel-prompts input[type=password],#settings-panel-tools input[type=password],#settings-panel-system input[type=password]') && visible.length;
        })()""")
    runtime_locked = (
        "!document.querySelector('#settings-panel-runtime').hidden && "
        "document.querySelector('#settings-runtime-max-steps').readOnly && "
        "document.querySelector('#settings-policy-scenario').disabled && "
        "document.querySelector('#settings-save').disabled && document.querySelector('#settings-reset').disabled"
    )
    ui.js("window.confirm=()=>true;return true;")
    ui.click('#settings-tab-runtime')
    # Default global KB probes before explicit grant return expected kb_grant_denied;
    # the UI exposes the grant entry, so this is not a page/RPC failure.
    ui.check('harness settings get loads runtime without writes', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='harness.settings.get'&&x.result);
          const writes=window.smokeObservations.rpc.filter(x=>x.method==='harness.settings.save'||x.method==='harness.settings.reset');
          return !!get && get.result.effective && (""" + runtime_locked + """) &&
            document.querySelector('#settings-runtime-max-steps').value.length>0 &&
            writes.length===0 && window.smokeObservations.errors===0 &&
            !window.smokeObservations.rpc.some(x=>{
              const expected=!x.transportError&&x.params?.scope==='global'&&
                ['kb.observe.summary','kb.category.list','kb.tag.list','kb.item.list'].includes(x.method)&&
                x.error?.code===-32020&&x.error?.data?.code==='kb_grant_denied';
              return (x.error||x.transportError)&&!expected;
            });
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
    report['cumulative_budget'] = capture_cumulative_budget(ui, output)
    ui.click('#settings-tab-system')
    revision_before = ui.check('harness settings system shows revision and read-only facts', """(() => {
          const revision=document.querySelector('#settings-system-revision').textContent;
          const data=document.querySelector('#settings-system-data-dir').textContent;
          const workspace=document.querySelector('#settings-system-workspace-dir').textContent;
          return /^\\d+$/.test(revision) && data!=='不可得' && workspace!=='不可得' &&
            document.querySelector('#settings-system-source').textContent!=='不可得' && revision;
        })()""")
    ui.check('harness settings system shows baseline/override semantics', """(() => {
          const panel=document.querySelector('#settings-panel-system');
          const get=window.smokeObservations.rpc.findLast(x=>x.method==='harness.settings.get'&&x.result)?.result;
          if(!panel||panel.hidden||get?.semantics?.save!=='full_replace'||get.semantics.reset!=='restore_startup_baseline'
            ||!Array.isArray(get.overridden))return false;
          const labels={runtime:'运行参数',prompts:'系统提示',tools:'工具'};
          if(!get.overridden.every(section=>Object.hasOwn(labels,section)))return false;
          const rows=panel.querySelectorAll('#settings-system-apply tr');
          return rows.length===3 && Object.keys(labels).every((key,i)=>{
            const [section,comparison,timing]=rows[i].cells;
            const expected=get.restart_required.includes(key)?'待重启':
              (get.apply[key]==='next_step'?'下一步生效':'重启后生效');
            return section.textContent===labels[key] && timing.textContent===expected
              && comparison.textContent===(get.overridden.includes(key)?'已覆盖':'一致');
          })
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
    ui.click('#settings-tools-executors .settings-executor-toggle[aria-expanded="false"]')
    opened = ui.js("""const toggle=document.querySelector('#settings-tools-executors [aria-expanded="true"]');
          const body=document.getElementById(toggle?.getAttribute('aria-controls'));
          return body?.getClientRects().length ? body.id : null;""")
    base.require(opened, 'executor body must be expanded before collapse-all')
    ui.click('#settings-collapse-all')
    ui.check('settings collapse-all also closes executor bodies', """(() => {
          const cards=[...document.querySelectorAll('#settings-tools-executors .settings-executor')];
          return document.getElementById(""" + json.dumps(opened) + """)?.hidden===true
            && cards.length>0 && cards.every(card=>card.querySelector('.settings-executor-body')?.hidden===true
              && card.querySelector('.settings-executor-toggle')?.getAttribute('aria-expanded')==='false')
            && !document.querySelector('#settings-dialog details[open]:not([data-tab-panel])');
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
    start = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-save')
    save_receipt = ui.check('harness settings save sends expected_revision without secrets', """(([start,before]) => {
          const calls=window.smokeObservations.rpc.slice(start).filter(c=>c.method==='harness.settings.save');
          if(calls.length!==1)return false;
          const save=calls[0], expected=save.params?.expected_revision, revision=save.result?.revision, s=save.params?.settings;
          return Number.isSafeInteger(save.id) && save.http===200 && !save.error && !save.transportError &&
            Number.isSafeInteger(expected) && expected>=0 && String(expected)===before &&
            Number.isSafeInteger(revision) && revision===expected+1 &&
            document.querySelector('#settings-system-revision').textContent===String(revision) &&
            !!s && Object.keys(s).sort().join(',')==='prompts,runtime,tools' &&
            s.runtime?.max_steps===34 && s.runtime?.cumulative?.max_requests===100000 && s.runtime?.cumulative?.max_tokens===1000000000 && Array.isArray(s.tools?.executors)===false &&
            !JSON.stringify(s).match(/api_key|secret|password/i) &&
            document.querySelector('#settings-status').classList.contains('is-ok') &&
            document.querySelector('#settings-status').textContent.includes('已保存') &&
            {rpc_id:save.id,expected_revision:expected,revision};
        })(""" + json.dumps([start, revision_before]) + ')')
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
    report['context_policy_layout'] = capture_context_policy(ui, output)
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
    return runtime_locked, runtime_original, save_receipt, tab_count


def exercise_kb_collapse(ui):
    # Open ordinary help beside a selected KB subtab; the latter is also a <details>.
    ui.navigate_panel('#settings-kb-grant-read')
    help_box = '#settings-panel-kb > details.settings-help'
    if not ui.js('return document.querySelector(arguments[0])?.open;', help_box):
        ui.click(help_box + ' > summary')
    selected = """[['settings-tabs','settings-panel-kb'],['settings-kb-tabs','settings-kb-grants-details']]
        .every(([nav,id])=>{
          const tabs=document.querySelectorAll('#'+nav+' [role="tab"][aria-selected="true"]');
          const panel=document.getElementById(id);
          return tabs.length===1 && tabs[0].getAttribute('aria-controls')===id && tabs[0].getClientRects().length>0
            && panel?.getClientRects().length>0 && (!panel.matches('details') || panel.open);
        })"""
    base.require(ui.js('return (' + selected + ') && document.querySelector(arguments[0])?.open;', help_box),
                 'KB help must be expanded beside the selected grants tab before collapse-all')
    ui.click('#settings-collapse-all')
    ui.check('collapse-all folds help and advanced details while retaining active tabs',
             '(' + selected + ') && document.querySelector(' + json.dumps(help_box) + ')?.open===false'
             " && !document.querySelector('#settings-dialog details[open]:not([data-tab-panel])')")


def reset_harness_settings(ui, runtime_locked: str, runtime_original: str) -> None:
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


def open_skill_settings(ui: Browser, *, cached: bool) -> int:
    """Bookmark this dialog visit before any UI action; wait for its live V2 catalog."""
    start = ui.js('return window.smokeObservations.rpc.length;')
    ui.open_workspace_settings(js=True)
    ui.check('skills settings opens', "document.querySelector('#settings-dialog')?.open===true")
    ui.click('#settings-tab-runtime')
    if not cached:
        ui.check('no skill catalog fetched before first disclosure',
                 "!document.querySelector('#settings-skills-advanced').open"
                 "&&!window.smokeObservations.rpc.some(c=>c.method==='session.skills')")
    ui.navigate_panel('#settings-skills-disabled')
    phase = 'reopened' if cached else 'first'
    ui.check(phase + ' settings visit displays live project metadata without bodies', """(() => {
      const rows=[...document.querySelectorAll('#settings-skills-entries li[data-skill-id]')];
      const project=rows.find(row=>row.dataset.skillId==='project:demo');
      return rows.map(row=>row.dataset.skillId).sort().join(',')==='builtin:office,extra.team:demo,project:demo,user:demo'
        && rows.every(row=>row.getClientRects().length>0) && project.textContent.includes('PROJECT-INDEX-V2')
        && document.querySelector('#settings-skills-selection').textContent.includes('已选：project:demo')
        && !document.querySelector('#settings-skills-entries .settings-skill-body');
    })()""")
    return start


def check_skill_settings_reads(ui: Browser, start: int, *, cached: bool) -> None:
    """Count emitted calls (including pending/failed ones), not just successful replies."""
    methods = ui.js('return window.smokeObservations.rpc.map(c=>c.method);')[start:]
    # Opening settings and the ongoing session poll can interleave these passive reads.
    passive = {'provider.settings.get', 'harness.settings.get', 'session.state', 'session.plan.get',
               'workspace.get', 'question.list', 'grant.list', 'approval.window', 'ssh.connections.list',
               'session.events', 'session.transcript', 'job.list'}
    panel = [method for method in methods if method not in passive]
    base.require(panel == ([] if cached else ['session.skills']), f'unexpected skill panel requests: {panel}')
    skills = ui.report['skills']
    ids = []
    if not cached:
        call = ui.js('return window.smokeObservations.rpc[arguments[0]];', start + methods.index('session.skills'))
        result = call.get('result') or {}
        base.require(call.get('http') == 200 and not call.get('error') and call['params'] == {'session_id': skills['session_id']}
                     and result.get('source') == 'live_catalog' and result.get('selected_id') == 'project:demo'
                     and result.get('selection_event_id') == skills['snapshot_v1']['selection_event_id'],
                     'skill panel did not receive the current session and selection')
        ids.append(call['id'])
    phase = 'reopened' if cached else 'first'
    skills.setdefault('panel_visits', {})[phase] = {'start': start, 'end': start + len(methods), 'catalog_rpc_ids': ids}
    ui.report['checks'].append(phase + ' skill settings visit is read-only')


def capture_skill_settings_layout(ui: Browser, output: Path) -> int:
    """Capture the inspector source and cached skills form in one exact 438px viewport."""
    skills = ui.report['skills']
    with narrow_viewport(ui, 438):
        source = capture_viewport_target(
            ui, output, 'narrow-dialog-configuration', 'configuration source visible at 438 CSS px',
            '#model-config-source', '#model-config-diagnostics',
            "target.textContent.includes('session.state.configuration')", pane_selector='#inspector')
        skills['narrow_metrics'] = ui.js("""return (() => {
          const panel=document.querySelector('#model-config-diagnostics');
          return {innerWidth:window.innerWidth, docScroll:document.documentElement.scrollWidth,
            docClient:document.documentElement.clientWidth, configScroll:panel?.scrollWidth,
            configClient:panel?.clientWidth, source:document.querySelector('#model-config-source').textContent};
        })()""")
        ui.close_inspector()
        reopened = open_skill_settings(ui, cached=True)
        form = capture_viewport_target(
            ui, output, 'narrow-dialog-skills', 'runtime skills field visible at 438 CSS px',
            '#settings-skills-disabled', '#settings-skills-advanced',
            "section.open && target.value.includes('extra.team:hidden')")
    widths = [source[0], form[0]]
    skills.update(narrow_viewports=[source, form], narrow_widths=widths, narrow_438=widths == [438, 438])
    base.require(skills['narrow_438'], f'expected both skill-mode views at 438 CSS px, observed {widths}')
    return reopened


def _capture_settings_grid(ui: Browser, output: Path, name: str, label: str, section: str,
                           fields: dict[str, str]) -> list[int]:
    """Scroll once; every named field must show its expected value within the same frame."""
    with narrow_viewport(ui, 438):
        return capture_viewport_target(
            ui, output, name, label, section + ' > .settings-grid', section,
            json.dumps(list(fields.items())) + """.every(([selector,value])=>{
              const field=target.querySelector(selector);
              if(!field?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})||field.value!==value)return false;
              const r=field.getBoundingClientRect();
              return r.width>=160 && r.height>0 && r.left>=targetRect.left && r.right<=targetRect.right+1
                && r.top>=targetRect.top && r.bottom<=targetRect.bottom+1
                && field.contains(document.elementFromPoint(r.x+r.width/2,r.y+r.height/2));
            })""")


def capture_cumulative_budget(ui: Browser, output: Path) -> dict:
    ui.snapshot(output, 'desktop-cumulative-budget', 1440, 1000, follow_bottom=False)
    size = _capture_settings_grid(
        ui, output, 'narrow-cumulative-budget',
        'cumulative budget limits are visible and contained at measured narrow viewport', '#settings-cumulative',
        {'#settings-cumulative-requests': '1000000', '#settings-cumulative-tokens': ''})
    return {'narrow_inner_width': size[0], 'narrow_viewport': size, 'real_provider_calls': 0}


def capture_context_policy(ui: Browser, output: Path) -> dict:
    ui.js("document.querySelector('#settings-context-policy').scrollIntoView({block:'start'});return true;")
    ui.snapshot(output, 'desktop-context-policy', 1440, 1000, verify=False)
    size = _capture_settings_grid(
        ui, output, 'narrow-context-policy', 'scenario controls fit narrow settings panel',
        '#settings-context-policy', {'#settings-policy-scenario': 'document', '#settings-policy-threshold': '8192'})
    return {'narrow_viewport': size}


def record_deep_settings_context(ui: Browser, label: str) -> None:
    """Use a fixed checkpoint label; browser strings do not belong in this receipt."""
    info = {'label': label, 'window_count': None, 'alert_dismissed': False, 'dialog_open': None}
    with suppress(Exception):
        info['window_count'] = len(ui.driver.window_handles)
    with suppress(Exception):
        ui.driver.switch_to_alert().dismiss()
        info['alert_dismissed'] = True
    with suppress(Exception):
        opened = ui.js("return document.querySelector('#settings-dialog')?.open ?? null;")
        if isinstance(opened, bool):
            info['dialog_open'] = opened
    ui.report.setdefault('deep_debug', []).append(info)


@contextmanager
def second_settings_tab(ui: Browser, endpoint: str) -> Iterator[None]:
    """Run in a uniquely identified, authenticated peer tab and return to the opener."""
    driver = ui.driver
    primary = driver.current_window_handle
    existing = set(driver.window_handles) | {primary}
    peer: str | None = None

    def find_peer() -> str | None:
        opened = set(driver.window_handles) - existing
        if len(opened) > 1:
            raise base.Failure('second settings tab created: ambiguous new windows')
        return next(iter(opened), None)

    failed = False
    try:
        # Keep the opener so the peer inherits the session storage used for login.
        driver.execute_script("window.open(arguments[0], '_blank');", script_args=[endpoint])
        peer = base.wait_for('second settings tab created', find_peer)
        driver.switch_to_window(peer)
        base.wait_for('second settings tab authenticated', lambda: ui.js(
            "return document.querySelector('#app-view')&&!document.querySelector('#app-view').hidden"
            "&&document.querySelector('#settings-btn')&&!document.querySelector('#settings-btn').hidden;"))
        yield
    except BaseException:
        failed = True
        raise
    finally:
        cleanup_error = None
        try:
            if peer is not None and peer in driver.window_handles:
                driver.switch_to_window(peer)
                driver.close()
        except Exception:
            cleanup_error = 'second settings tab cleanup failed'
        finally:
            try:
                driver.switch_to_window(primary)
            except Exception:
                cleanup_error = 'second settings tab: failed to restore the original window'
        if cleanup_error is not None and not failed:
            raise base.Failure(cleanup_error)


def exercise_deep_harness_conflict(ui: Browser, endpoint: str, ensure_tab) -> dict:
    """B advances the saved revision; A must explicitly reread before it can write."""
    field = '#settings-runtime-max-steps'
    revision = "document.querySelector('#settings-system-revision').textContent"

    def open_runtime():
        ui.open_workspace_settings(js=True)
        ensure_tab('runtime')

    def locked_snapshot(window):
        return ui.check(window + ' loads a locked Harness revision', """(() => {
          const steps=document.querySelector('#settings-runtime-max-steps');
          const rev=""" + revision + """;
          return !document.querySelector('#settings-panel-runtime').hidden && steps.readOnly && steps.value &&
            document.querySelector('#settings-status').classList.contains('is-ok') &&
            document.querySelector('#settings-save').disabled && document.querySelector('#settings-reset').disabled &&
            /^[0-9]+$/.test(rev) && Number.isSafeInteger(Number(rev)) && [Number(rev),steps.value];
        })()""")

    def set_steps(value):
        from marionette_driver.by import By

        ui.navigate_panel(field)  # Numeric limits are inside a collapsed disclosure.
        base.wait_for('runtime limit is visible and editable', lambda: ui.js(
            'const e=document.querySelector(arguments[0]);return e&&!e.readOnly&&!e.disabled&&e.getClientRects().length>0;', field))
        control = ui.driver.find_element(By.CSS_SELECTOR, field)
        control.clear()
        control.send_keys(value)

    open_runtime()
    try:
        before, original = locked_snapshot('A')
    except Exception:
        record_deep_settings_context(ui, 'A harness revision wait failed')
        raise
    with second_settings_tab(ui, endpoint):
        open_runtime()
        base.require(locked_snapshot('B') == [before, original], 'B did not load the same Harness revision as A')
        ui.click('#settings-runtime-edit-toggle')
        set_steps('35')
        ui.click('#settings-save')
        ui.check('B saves the runtime change at the next Harness revision',
                 revision + '===' + json.dumps(str(before + 1)) + "&&document.querySelector('#settings-runtime-max-steps').value==='35'"
                 "&&document.querySelector('#settings-status').textContent.includes('已保存 Harness 设置')")

    start = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#settings-runtime-edit-toggle')
    set_steps('36')
    ui.click('#settings-save')
    ui.check('stale harness save is rejected and keeps the draft', """(() => {
      const s=document.querySelector('#settings-status');
      return s.classList.contains('is-error') && s.textContent.includes('设置已在其他窗口更新')
        && document.querySelector('#settings-runtime-max-steps').value==='36'
        && document.querySelector('#settings-dirty').textContent.includes('未保存');
    })()""")
    ui.click('#settings-reload')
    ui.check('harness reload adopts the newer revision', revision + '===' + json.dumps(str(before + 1)) +
             "&&document.querySelector('#settings-runtime-max-steps').value==='35'&&document.querySelector('#settings-status').classList.contains('is-ok')")
    set_steps('36')
    ui.click('#settings-save')
    ui.check('harness save after reload succeeds with the new revision', revision + '===' + json.dumps(str(before + 2)) +
             "&&document.querySelector('#settings-runtime-max-steps').value==='36'&&document.querySelector('#settings-status').classList.contains('is-ok')"
             "&&document.querySelector('#settings-status').textContent.includes('已保存 Harness 设置')")
    ui.schedule_click('#settings-reset')
    ui.take_alert(accept=True)
    ui.check('harness reset after conflict restores the startup config', """(() => {
      const s=document.querySelector('#settings-status');
      return s.classList.contains('is-ok') && s.textContent.includes('已恢复服务端启动 Harness 配置') &&
        document.querySelector('#settings-runtime-max-steps').value===""" + json.dumps(original) + """ &&
        document.querySelector('#settings-system-source').textContent.includes('服务端启动配置') &&
        document.querySelector('#settings-restart-banner').hidden;
    })()""")
    # A's observation starts after B closed. Ignore background polling, not extra Harness calls.
    ui.check('Harness conflict has one rejection, one explicit reread, one save and one reset', """(([start,r]) => {
      const calls=window.smokeObservations.rpc.slice(start).filter(x=>x.method.startsWith('harness.settings.'));
      const [stale,read,save,reset]=calls;
      return calls.map(x=>x.method).join(',')==='harness.settings.save,harness.settings.get,harness.settings.save,harness.settings.reset'
        && stale.params.expected_revision===r && stale.params.settings.runtime.max_steps===36
        && stale.error?.code===-32020 && stale.error.data?.code==='settings_revision_mismatch' && stale.error.data.current_revision===r+1
        && read.result?.revision===r+1 && read.result.effective.runtime.max_steps===35
        && save.params.expected_revision===r+1 && save.params.settings.runtime.max_steps===36 && save.result?.revision===r+2
        && reset.params.expected_revision===r+2 && reset.result?.revision===0;
    })(""" + json.dumps([start, before]) + ')')
    return {'revision_before': str(before), 'draft_after_conflict': '36'}


def exercise_deep_tools_restart(ui: Browser) -> dict:
    """A Tools write is pending restart; only an unlocked Runtime page can reset it."""
    field = '#settings-tools-timeout-ms'
    ui.click('#settings-tab-tools')
    start, original = ui.check('tools editor starts at the active startup timeout', """(() => {
      const rpc=window.smokeObservations.rpc;
      const r=rpc.findLast(x=>x.method.startsWith('harness.settings.') && x.result)?.result;
      const t=r?.baseline?.tools?.timeout_ms, e=document.querySelector('#settings-tools-timeout-ms');
      return r?.source==='config' && r.revision===0 && Number.isSafeInteger(t)
        && r.effective.tools.timeout_ms===t && r.active.tools.timeout_ms===t && e.value===String(t)
        && Array.isArray(r.restart_required) && r.restart_required.length===0
        && e.checkVisibility() && !e.readOnly && !e.disabled && document.querySelector('#settings-restart-banner').hidden
        && [rpc.length,t];
    })()""")
    # One continuous window, including the tab switch and both cancelled confirmations.
    calls = ('window.smokeObservations.rpc.slice(' + str(start) + ").filter(x=>x.method.startsWith('harness.settings.')||x.method.endsWith('.restart'))")

    def confirm(selector, fragment, *, accept):
        ui.schedule_click(selector)
        base.require(fragment in ui.take_alert(accept=accept), 'unexpected native confirmation for ' + selector)

    control = ui.driver.find_element('css selector', field)
    control.clear()
    changed = 30000 if original == 30001 else 30001
    control.send_keys(str(changed))
    confirm('#settings-save', '需要重启 Core 后才生效', accept=False)
    ui.check('cancelling tools save keeps the draft and sends no write', calls + ".length===0"
             "&&document.querySelector('#settings-status').textContent.includes('已取消保存')"
             "&&document.querySelector('#settings-tools-timeout-ms').value===" + json.dumps(str(changed))
             + " && !document.querySelector('#settings-save').disabled"
             "&&document.querySelector('#settings-restart-banner').hidden")
    confirm('#settings-save', '需要重启 Core 后才生效', accept=True)
    ui.check('tools save uses native confirmation and shows restart banner', """((rows,t,next) => {
      const [write]=rows, r=write?.result, banner=document.querySelector('#settings-restart-banner');
      const status=document.querySelector('#settings-status');
      return rows.length===1 && write.method==='harness.settings.save' && !write.error && write.params.expected_revision===0
        && write.params.settings.tools.timeout_ms===next && r?.saved===true && r.revision===1 && r.source==='settings'
        && r.effective.tools.timeout_ms===next && r.baseline.tools.timeout_ms===t && r.active.tools.timeout_ms===t
        && r.restart_required?.length===1 && r.restart_required[0]==='tools' && banner.checkVisibility() && banner.textContent.includes('需要重启 Core')
        && document.querySelector('#settings-tools-timeout-ms').value===String(next) && status.classList.contains('is-ok')
        && status.textContent.includes('已保存 Harness 设置');
    })(""" + calls + ',' + json.dumps(original) + ',' + json.dumps(changed) + ')')

    ui.click('#settings-tab-runtime')
    ui.check('tools restart banner persists across a tab switch', """(() => {
      const b=document.querySelector('#settings-restart-banner');
      return b.checkVisibility() && b.textContent.includes('需要重启 Core') && !document.querySelector('#settings-panel-runtime').hidden
        && document.querySelector('#settings-runtime-max-steps').readOnly && document.querySelector('#settings-reset').disabled;
    })()""")
    ui.click('#settings-runtime-edit-toggle')
    ui.check('explicit runtime unlock enables Harness reset', "!document.querySelector('#settings-runtime-max-steps').readOnly"
             "&& !document.querySelector('#settings-reset').disabled")
    confirm('#settings-reset', '恢复服务端启动 Harness 配置', accept=False)
    ui.check('cancelling tools reset leaves the saved change pending restart', calls + ".length===1"
             "&&document.querySelector('#settings-system-revision').textContent==='1'"
             "&&document.querySelector('#settings-restart-banner').checkVisibility()")
    confirm('#settings-reset', '恢复服务端启动 Harness 配置', accept=True)
    ui.check('tools reset clears restart banner and restores timeout', """((rows,t) => {
      const [save,reset]=rows, r=reset?.result, status=document.querySelector('#settings-status');
      return rows.length===2 && reset.method==='harness.settings.reset' && !reset.error && reset.params.expected_revision===save.result.revision
        && r?.revision===0 && r.source==='config' && r.effective.tools.timeout_ms===t && r.active.tools.timeout_ms===t
        && Array.isArray(r.restart_required) && r.restart_required.length===0 && document.querySelector('#settings-restart-banner').hidden
        && document.querySelector('#settings-tools-timeout-ms').value===String(t) && status.classList.contains('is-ok')
        && status.textContent.includes('已恢复服务端启动 Harness 配置');
    })(""" + calls + ',' + json.dumps(original) + ')')
    return {'native_confirmation': True, 'banner': True}
