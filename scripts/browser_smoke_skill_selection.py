"""Exercise skill selection, frozen snapshots and settings in the opt-in browser journey."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import TYPE_CHECKING

import browser_smoke as base
from browser_smoke_harness_settings import capture_skill_settings_layout, check_skill_settings_reads, open_skill_settings

if TYPE_CHECKING:
    from browser_smoke_browser import Browser


SKILLS_PROJECT_BODY_V1 = 'PROJECT-BODY-V1 browser fixture'
SKILLS_PROJECT_BODY_V2 = 'PROJECT-BODY-V2 browser fixture'
SKILLS_USER_BODY = 'USER-BODY browser fixture'
SKILLS_EXTRA_BODY = 'EXTRA-BODY browser fixture'


def skills_manifest(description: str, body: str, name: str = 'demo') -> str:
    return (
        '---\n'
        'name: ' + name + '\n'
        'description: ' + json.dumps(description) + '\n'
        '---\n'
        + body + '\n'
    )


def _selection_event(receipt: dict, selected_id: str | None) -> str:
    result = receipt['result']
    base.require(result['selected_id'] == selected_id and result['command'] == '/skill'
                 and result['selection_only'] is True and result['queued'] is True
                 and result['effect'] == 'none' and result['applies'] == 'next_step',
                 'unexpected skill selection receipt')
    event = result['selection_event_id']
    base.require(isinstance(event, str) and event, 'missing skill selection event')
    return event


def _check_frozen(frozen: dict, reselected: str) -> None:
    rendered = frozen['rendered']
    base.require(frozen['available'] is True and frozen['source'] == 'last_main_request_snapshot'
                 and frozen['snapshot_event_id'] and frozen['selection_event_id'] == reselected
                 and frozen['catalog']['selection']['id'] == 'project:demo'
                 and frozen['rendered_sha256'] == hashlib.sha256(rendered.encode()).hexdigest()
                 and 'project:demo' in rendered and SKILLS_PROJECT_BODY_V1 in rendered
                 and not any(other in rendered for other in (SKILLS_USER_BODY, SKILLS_EXTRA_BODY, SKILLS_PROJECT_BODY_V2)),
                 'frozen snapshot does not match the latest project selection and body')


def exercise_skill_selection(ui: Browser, endpoint: str, token: str, sid: str,
                             workspace: Path, fixture: base.Fixture) -> None:
    from browser_smoke_api import Api

    api = Api(endpoint, token)
    scope = {'session_id': sid}
    evidence = ui.report['skills']

    def catalog() -> dict:
        return api.rpc('session.skills', scope)

    def command(text: str) -> dict:
        start = ui.js('return window.smokeObservations.rpc.length;')
        ui.type('#composer-input', text)
        ui.click('#send-btn')
        call = base.wait_for('fresh skill command: ' + text, lambda: ui.js("""
          const calls=window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method==='session.command');
          return calls.length===1 && calls[0].http===200 && calls[0];
        """, start))
        base.require(call['params'] == {**scope, 'command': text}, 'wrong skill command or session')
        return call

    ui.check('session has no skills panel or catalog request',
             "!document.querySelector('#skills-panel,[data-panel-target=skills-panel]')"
             "&&!window.smokeObservations.rpc.some(x=>x.method==='session.skills')")
    live = catalog()['catalog']
    ids = sorted(entry['id'] for entry in live['entries'])
    demo_ids = sorted(entry['id'] for entry in live['entries'] if entry['name'] == 'demo')
    base.require(ids == ['builtin:office', 'extra.team:demo', 'project:demo', 'user:demo']
                 and demo_ids == ['extra.team:demo', 'project:demo', 'user:demo']
                 and 'extra.team:hidden' in live['disabled'], 'unexpected live skill catalog')
    evidence.update(live_entries=[entry['id'] for entry in live['entries']], disabled=live['disabled'])
    initial = api.rpc('session.state', scope)['skills']
    base.require(initial['available'] is False and initial['reason'] == 'no_main_request',
                 'skills snapshot must be unavailable before a main request')

    refused = command('/skill demo')
    error = refused['error']['data']
    base.require(error['code'] == 'ambiguous' and error['candidates'] == demo_ids, 'wrong ambiguity receipt')
    ui.check('ambiguous skill keeps the session and never becomes submit',
             "document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(sid)
             + "&&!document.querySelector('#composer-input').disabled"
             + "&&!window.smokeObservations.rpc.some(c=>c.method==='session.submit')")
    ui.driver.find_element('css selector', '#composer-input').clear()

    selected = _selection_event(command('/skill project:demo'), 'project:demo')
    base.require(catalog()['selected_id'] == 'project:demo', 'Core catalog lost selection')
    cleared = _selection_event(command('/skill clear'), None)
    base.require(catalog()['selected_id'] is None, 'clear did not remove live selection')
    reselected = _selection_event(command('/skill project:demo'), 'project:demo')
    base.require(len({selected, cleared, reselected}) == 3, 'reused a skill selection event')
    ui.check('four skill commands and no model submission',
             "window.smokeObservations.rpc.filter(c=>c.method==='session.command').length===4"
             "&&!window.smokeObservations.rpc.some(c=>c.method==='session.submit')")
    base.require(fixture.attempts == fixture.count == fixture.probes == 0, 'selection invoked the provider')

    ui.type('#composer-input', base.FIRST_INPUT)
    ui.click('#send-btn')
    ui.expand_run_history()
    ui.check('skills first turn completed',
             "document.querySelector('#run-active').textContent==='—'"
             "&&document.querySelector('#runs-list').textContent.includes('已完成')")
    submits = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='session.submit');")
    base.require(len(submits) == 1 and submits[0]['http'] == 200 and submits[0]['result']['queued'] is True
                 and submits[0]['params']['session_id'] == sid and submits[0]['params']['text'] == base.FIRST_INPUT,
                 'missing or mismatched first model submission')
    state = api.rpc('session.state', scope)
    evaluations = state['approval_state']['evaluations']
    base.require(len(evaluations) == 1 and evaluations[0]['source'] == 'policy'
                 and evaluations[0]['category'] == 'workspace_builtin_policy' and evaluations[0]['outcome'] == 'allowed'
                 and state['pending_approval_id'] is None and (workspace / 'doc.txt').read_text() == 'after'
                 and fixture.attempts == fixture.count == 3 and fixture.rejected == fixture.errors == fixture.probes == 0,
                 'first skill turn did not complete its policy-admitted fixture write')
    frozen = state['skills']
    _check_frozen(frozen, reselected)
    manifest = workspace / '.agents/skills/demo/SKILL.md'
    manifest.write_text(skills_manifest('PROJECT-INDEX-V2', SKILLS_PROJECT_BODY_V2), encoding='utf-8')
    base.require(any(e['id'] == 'project:demo' and e['description'] == 'PROJECT-INDEX-V2'
                     for e in catalog()['catalog']['entries']) and api.rpc('session.state', scope)['skills'] == frozen,
                 'Core live metadata should change without changing frozen snapshot')
    base.require(not (workspace / 'skill-executed').exists(), 'skill script executed during UI flow')
    evidence.update(selection_events=[selected, cleared, reselected], snapshot_v1={
        'contains_selected_probe': True, 'rendered_chars': len(frozen['rendered']),
        'selection_event_id': frozen['selection_event_id'], 'snapshot_event_id': frozen['snapshot_event_id'],
        'rendered_sha256': frozen['rendered_sha256'],
    }, snapshot_frozen_after_live_edit=True, model_requests=fixture.count)
    ui.report['checks'].append('first turn freezes the reselected project skill across a live edit')


def exercise_skills(ui, endpoint, token, workspace, fixture, output, report, observe):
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

    exercise_skill_selection(ui, endpoint, token, sid, Path(workspace), fixture)

    # Settings/session surfaces are still intact after skills operations.
    first_open = open_skill_settings(ui, cached=False)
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

    check_skill_settings_reads(ui, first_open, cached=False)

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
    report['stage'] = 'skills narrow viewport evidence'
    reopened = capture_skill_settings_layout(ui, output)
    ui.snapshot(output, 'desktop-dialog-skills', 1440, 1000, verify=False)
    check_skill_settings_reads(ui, reopened, cached=True)
    base.require(fixture.count == fixture.attempts == report['skills']['model_requests']
                 and fixture.rejected == fixture.errors == fixture.probes == fixture.probe_rejected == 0,
                 'settings visits invoked the provider')
    marker = (Path(workspace) / 'skill-executed').exists()
    base.require(not marker, 'temporary skill script marker appeared during settings visits')
    report['skills']['script_executed'] = marker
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
