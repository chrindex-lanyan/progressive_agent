#!/usr/bin/env python3
"""Cold-profile Firefox check for lazy KB assets, draft and prearchive navigation.

The isolated Core fixture uses no real workspace, provider or SSH connection.
"""

import sys

import browser_smoke as base
from browser_smoke_session_controls import assert_model_calls, login_and_create
from browser_smoke_browser import Browser, observe


KB_PREFIX = '/static/views/kb'


def exercise(driver, endpoint, token, _workspace, _downloads, _core, _temp, fixture, _output, report):
    ui = Browser(driver, report)
    login_and_create(ui, endpoint, token, observe, 'KB loading fixture')
    ui.open_workspace_settings()
    ui.check('ordinary settings loaded with the KB unopened',
             "!!document.querySelector('#settings-providers .settings-provider')"
             "&&document.querySelector('#settings-panel-kb').hidden")
    evidence = report['kb_loading'] = {'before_open': ui.static_resources(KB_PREFIX)}
    base.require(not ui.js("return window.smokeObservations.rpc.some(c=>c.method.startsWith('kb.'));"),
                 'KB read before opening the panel')
    ui.click('#settings-close')

    ui.open_workspace_management()
    ui.check('archive and optional merge are available',
             "!document.querySelector('#workspace-lifecycle-archive').disabled"
             "&&!document.querySelector('#workspace-lifecycle-merge').disabled")
    revision = ui.text('#workspace-lifecycle-revision')
    before = ui.js('return window.smokeObservations.rpc.length;')
    ui.click('#workspace-lifecycle-merge')
    ui.check('first open through workspace lands on merge choices',
             "!document.querySelector('#settings-panel-kb').hidden"
             "&&document.querySelector('#settings-kb-merge-details').dataset.tabActive==='true'"
             "&&!document.querySelector('#settings-kb-refresh').disabled")
    base.require(ui.js("return window.smokeObservations.rpc.slice(arguments[0]).some("
                       "c=>c.method==='kb.observe.summary'&&c.params?.scope==='workspace'&&c.result);", before),
                 'first open did not read the workspace KB')
    evidence['first_open'] = ui.static_resources(KB_PREFIX)

    draft = 'Unsubmitted category draft'
    ui.type('#settings-kb-category-name', draft)
    ui.click('#settings-close')
    ui.open_workspace_management()
    ui.check('direct archive remains available when returning',
             "!document.querySelector('#workspace-lifecycle-archive').disabled")
    base.require(ui.text('#workspace-lifecycle-revision') == revision, 'view navigation changed workspace revision')
    ui.open_workspace_settings()
    ui.click('#settings-tab-provider')
    ui.click('#settings-tab-kb')
    base.require(ui.js("return document.querySelector('#settings-kb-category-name').value;") == draft,
                 'the unsaved category draft did not survive reopening')
    evidence['reopen'] = ui.static_resources(KB_PREFIX)
    base.require(not ui.js("return window.smokeObservations.rpc.slice(arguments[0]).some(c=>"
                           "c.params?.scope==='global'||c.method.startsWith('kb.merge.')||"
                           "['workspace.archive','grant.grant','kb.category.create'].includes(c.method));", before),
                 'opening or returning from merge unexpectedly read global or wrote')
    base.require(not ui.js('return window.smokeObservations.errors;'), 'page script error')
    assert_model_calls(fixture, 0)
    opened = evidence['first_open']['modules']
    base.require(not evidence['before_open']['modules'], 'KB modules fetched before opening the panel')
    base.require('/static/views/kb.mjs' in opened and '/static/views/kb-merge-candidates.mjs' in opened,
                 'KB and merge views were not fetched on first open')
    base.require(evidence['reopen']['modules'] == opened, 'KB assets fetched again')


if __name__ == '__main__':
    base.exercise = exercise
    sys.exit(base.main())
