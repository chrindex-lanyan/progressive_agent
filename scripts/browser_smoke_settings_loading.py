#!/usr/bin/env python3
"""Cold-profile Firefox check for deferred settings and one explicit local save."""

import json
import sys

import browser_smoke as base
from browser_smoke_session_controls import assert_model_calls, login_and_create
from browser_smoke_browser import Browser, observe


HARNESS = '/static/views/harness-settings.mjs'
PLUGIN_STATUS = '/static/views/plugin-status.mjs'


def resources(ui):
    snapshot = ui.static_resources('/static/views/')
    snapshot['modules'] = [path for path in snapshot['modules'] if path in (HARNESS, PLUGIN_STATUS)]
    return snapshot


def exercise(driver, endpoint, token, _workspace, _downloads, _core, _temp, fixture, _output, report):
    ui = Browser(driver, report)
    login_and_create(ui, endpoint, token, observe, 'Settings loading fixture')
    evidence = report['settings_loading'] = {'before_settings': resources(ui)}
    ui.open_workspace_settings()
    ui.check('default provider settings still load',
             "!document.querySelector('#settings-panel-provider').hidden"
             "&&!!document.querySelector('#settings-providers .settings-provider')")
    ui.check('unchanged provider draft cannot be saved', "document.querySelector('#settings-save').disabled")
    evidence['provider'] = resources(ui)
    base.require(not ui.js("return window.smokeObservations.rpc.some(c=>"
                           "['harness.settings.','ingress.settings.','plugin.status'].some(prefix=>c.method.startsWith(prefix)));"),
                 'low-frequency settings RPC before opening those views')

    field = "document.querySelector('#settings-runtime-max-steps')"
    ui.click('#settings-tab-runtime')
    original = ui.check('first runtime read leaves fields locked',
                        "!document.querySelector('#settings-panel-runtime').hidden"
                        "&&document.querySelector('#settings-runtime-edit-toggle').disabled===false"
                        "&&" + field + ".readOnly&&" + field + ".value")
    evidence['runtime'] = resources(ui)
    changed = '34' if original != '34' else '35'
    ui.click('#settings-runtime-edit-toggle')
    save_disabled = "document.querySelector('#settings-save').disabled"
    ui.check('unlocking a clean runtime draft does not enable save', save_disabled)
    set_steps = ("const field=" + field + ";field.value=arguments[0];"
                 "field.dispatchEvent(new Event('input',{bubbles:true}));")
    ui.js(set_steps, changed)
    ui.check('editing enables runtime save', '!' + save_disabled)
    ui.js(set_steps, original)
    ui.check('reverting to the loaded runtime value disables save', save_disabled)
    ui.js("document.querySelector('#settings-save').click();")
    ui.js(set_steps, changed)
    ui.click('#settings-tab-prompts')
    ui.check('locked runtime changes cannot be saved from clean prompts', save_disabled)
    ui.click('#settings-tab-runtime')
    ui.check('switching sections locks runtime and keeps its unsaved draft',
             field + ".readOnly&&" + field + ".value===" + json.dumps(changed)
             + "&&document.querySelector('#settings-dirty').textContent.includes('未保存')")
    ui.click('#settings-runtime-edit-toggle')
    ui.click('#settings-save')
    ui.check('first save uses the read revision and displays the saved value', """(() => {
      const calls=window.smokeObservations.rpc;
      const get=calls.find(c=>c.method==='harness.settings.get'&&c.result);
      const saves=calls.filter(c=>c.method==='harness.settings.save');
      const save=saves[0], note=document.querySelector('#settings-status');
      return saves.length===1&&Number.isSafeInteger(get?.result.revision)
        &&save.params.expected_revision===get.result.revision
        &&save.result?.effective?.runtime?.max_steps===Number(""" + json.dumps(changed) + """)
        &&note.classList.contains('is-ok')&&note.textContent.includes('已保存')
        &&document.querySelector('#settings-save').disabled;
    })()""")
    ui.click('#settings-reload')
    ui.check('explicit reload reads the persisted setting and clears footer status',
             "window.smokeObservations.rpc.filter(c=>c.method==='harness.settings.get'&&c.result).length===2"
             "&&document.querySelector('#settings-status').textContent===''"
             "&&" + field + ".value===" + json.dumps(changed))

    ui.click('#settings-tab-ingress')
    ui.check('first ingress open reads configuration and current plugin status',
             "!document.querySelector('#settings-panel-ingress').hidden"
             "&&document.querySelector('#settings-ingress-current-name').textContent!=='不可得'"
             "&&['ingress.settings.get','plugin.status'].every(method=>window.smokeObservations.rpc.some(c=>c.method===method&&c.result))")
    evidence['ingress'] = resources(ui)
    ui.click('#settings-close')
    ui.open_workspace_settings()
    ui.click('#settings-tab-runtime')
    ui.check('reopen still displays the saved setting', field + ".readOnly&&" + field + ".value===" + json.dumps(changed))
    evidence['reopen'] = resources(ui)
    base.require(not ui.js("return window.smokeObservations.rpc.some(c=>"
                           "['ingress.settings.save','ingress.settings.reset','plugin.restart'].includes(c.method));"),
                 'opening ingress unexpectedly wrote or restarted')
    base.require(not ui.js('return window.smokeObservations.errors;'), 'page script error')
    assert_model_calls(fixture, 0)
    base.require(not (evidence['before_settings']['modules'] or evidence['provider']['modules']),
                 'low-frequency settings modules fetched before opening their views')
    base.require(evidence['runtime']['modules'] == [HARNESS], 'runtime needs only the Harness module')
    base.require(evidence['ingress']['modules'] == [HARNESS, PLUGIN_STATUS], 'ingress status module not loaded once')
    base.require(evidence['reopen']['modules'] == evidence['ingress']['modules'], 'settings assets fetched again')


if __name__ == '__main__':
    base.exercise = exercise
    sys.exit(base.main())
