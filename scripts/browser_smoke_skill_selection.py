"""Verify that the first completed turn freezes the explicitly reselected project skill."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import TYPE_CHECKING

import browser_smoke as base

if TYPE_CHECKING:
    from browser_smoke_webui import Browser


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
    from browser_smoke_workbench import Api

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
    base.require(ids == ['extra.team:demo', 'project:demo', 'user:demo']
                 and all(entry['name'] == 'demo' for entry in live['entries'])
                 and 'extra.team:hidden' in live['disabled'], 'unexpected live skill catalog')
    evidence.update(live_entries=[entry['id'] for entry in live['entries']], disabled=live['disabled'])
    initial = api.rpc('session.state', scope)['skills']
    base.require(initial['available'] is False and initial['reason'] == 'no_main_request',
                 'skills snapshot must be unavailable before a main request')

    refused = command('/skill demo')
    error = refused['error']['data']
    base.require(error['code'] == 'ambiguous' and error['candidates'] == ids, 'wrong ambiguity receipt')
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
