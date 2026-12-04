#!/usr/bin/env python3
"""Cold-profile Firefox check for lazy Team assets and real session navigation.

Uses browser_smoke's isolated Core/Firefox processes and loopback-only fixture.
No model requests or changes to Team settings are needed.
"""

import json
import sys

import browser_smoke as base
from browser_smoke_session_controls import assert_model_calls, login_and_create
from browser_smoke_browser import Browser, observe


def expect_team_read(ui, session):
    ui.check('Team reads the selected session',
             "['team.get','team.message.list'].every(method=>window.smokeObservations.rpc.some("
             "call=>call.method===method&&call.result&&call.params.session_id===" + json.dumps(session) + "))")


def team_reads(ui):
    return ui.js("return window.smokeObservations.rpc.filter(x=>['team.get','team.message.list'].includes(x.method)).length;")


def exercise(driver, endpoint, token, _workspace, _downloads, _core, _temp, fixture, _output, report):
    ui = Browser(driver, report)
    first = login_and_create(ui, endpoint, token, observe, 'Team loading: first session')
    ui.check('Team tab available but closed',
             "!document.querySelector('#session-team-panel').hidden&&document.querySelector('#inspector').hidden")
    evidence = report['team_loading'] = {'before_open': ui.static_resources('/static/views/team')}
    base.require(team_reads(ui) == 0, 'Team RPC ran before opening the panel')

    ui.panel('#session-team-panel')
    expect_team_read(ui, first)
    evidence['first_open'] = ui.static_resources('/static/views/team')
    ui.close_inspector()
    reads = team_reads(ui)

    title = 'Team loading: second session'
    ui.type('#session-title', title)
    ui.click('#create-session-btn')
    ui.check('a different session opens with Team closed',
             f"document.querySelector('#chat-title').textContent==={json.dumps(title)}"
             "&&document.querySelector('#inspector').hidden")
    second = ui.check('observed the new selected session',
                      "document.querySelector('#manage-session-id').value!==" + json.dumps(first)
                      + "&&document.querySelector('#manage-session-id').value")
    base.require(team_reads(ui) == reads, 'closed panel read the new session')
    ui.panel('#session-team-panel')
    expect_team_read(ui, second)
    evidence['second_open'] = ui.static_resources('/static/views/team')
    base.require(team_reads(ui) == reads + 2, 'reopening did not issue exactly one pair of Team reads')

    ui.click('#app-menu-btn')
    ui.click('#logout-btn')
    ui.check('login shell is visible again', "!document.querySelector('#login-view').hidden")
    base.require(team_reads(ui) == reads + 2, 'logout issued another Team read')
    base.require(not ui.js('return window.smokeObservations.errors;'), 'page script error')
    assert_model_calls(fixture, 0)

    base.require(not evidence['before_open']['modules'], 'Team modules fetched before opening the panel')
    opened = evidence['first_open']['modules']
    base.require('/static/views/team.mjs' in opened, 'Team view asset missing on first open')
    base.require('/static/views/team-observer.mjs' in opened, 'Team observer asset missing on first open')
    base.require(evidence['second_open']['modules'] == opened, 'Team assets fetched again')


if __name__ == '__main__':
    base.exercise = exercise
    sys.exit(base.main())
