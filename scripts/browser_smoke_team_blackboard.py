"""Default Team blackboard readback against the isolated browser fixture."""

import json

import browser_smoke as base


def exercise_team_blackboard(ui, report, api, scope, caps_now, fixture, expected_requests) -> None:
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
              const expected=""" + json.dumps({**board_scope, **({'after_revision': 0} if 'team.board.pages' in caps_now else {})}) + """;
              const calls=window.smokeObservations.rpc.slice(""" + str(board_mark) + """).filter(c=>c.method==='team.board.history');
              const call=calls[0], out=document.querySelector('#settings-team-board-history-result');
              const revisions=Array.isArray(call?.result) ? call.result : call?.result?.revisions;
              return (calls.length===1 && call.http===200 && Object.keys(call.params).sort().join(',')===Object.keys(expected).sort().join(',')
                && Object.entries(expected).every(([key,value])=>call.params[key]===value)
                && Array.isArray(revisions) && !out.hidden && out.getClientRects().length>0
                && out.textContent===JSON.stringify(revisions,null,2)
                && document.querySelector('#settings-team-status').classList.contains('is-ok')) ? revisions : false;
            })()""")
        base.require(displayed_history == before_history == api.rpc('team.board.history', board_scope),
                     'blackboard history changed or did not match the independent read')
    else:
        ui.check('Team blackboard history is disabled when not advertised',
                 "document.querySelector('#settings-team-board-history').disabled&&document.querySelector('#settings-team-board-history-result').hidden")
    # Session reconciliation can interleave with the blackboard clicks.
    # Keep this list explicit so unexpected RPCs still fail the check.
    allowed_reads = [
        'team.get', 'team.message.list',
        'session.state', 'session.plan.get', 'workspace.get', 'grant.list',
        'question.list', 'approval.window', 'ssh.connections.list',
        'session.events', 'session.transcript', 'job.list',
    ]
    if history_supported:
        allowed_reads.append('team.board.history')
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
