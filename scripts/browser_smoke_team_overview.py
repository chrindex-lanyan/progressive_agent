"""Default browser smoke checks for the Team overview and initial reads."""

import json

import browser_smoke as base


def exercise_team_overview(ui, caps_now, team_help):
    ui.panel('#session-team-panel')
    base.wait_for('team panel loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='team.get'&&x.result);"))
    if ui.js('return document.querySelector(arguments[0])?.open===false;', team_help):
        ui.click(team_help + ' > summary')
    team_tools_capability = 'team.member.tools' in caps_now
    ui.check('team panel exposes explicit capabilities and queue semantics', """(() => {
          const rpc=window.smokeObservations.rpc;
          const get=rpc.findLast(x=>x.method==='team.get'&&x.result);
          const info=rpc.findLast(x=>x.method==='system.info'&&x.result)?.result;
          const caps=get?.result?.capabilities||{};
          const claimAdvertised=""" + json.dumps('team.task.claim_next' in caps_now) + """;
          const completionAdvertised=""" + json.dumps('team.completion.wake' in caps_now) + """;
          const panel=document.querySelector('#session-team-panel');
          const note=panel?.querySelector('#settings-team-capabilities');
          const facts=(note?.textContent||'').split(' · ');
          const completion=facts.find(fact=>fact.startsWith('完成通知唤醒 '))||'';
          return !!get && panel?.open===true && !panel.hidden
            && note?.closest('details')?.open===true && note.getClientRects().length>0
            && caps.single_turn===true && caps.tools===""" + json.dumps(team_tools_capability) + """
            && caps.auto_dispatch===""" + json.dumps('team.completion.list' in caps_now) + """
            && caps.queue_stealing===claimAdvertised && info?.team?.queue_stealing===claimAdvertised
            && caps.await===false && caps.auto_wake===false
            && caps.completion_wake===completionAdvertised
            && caps.task_invoke===""" + json.dumps('team.member.task_invoke' in caps_now) + """
            && facts.includes('await 否') && facts.some(fact=>fact.startsWith('自动唤醒 否（通用 auto_wake'))
            && (completionAdvertised
              ? completion.startsWith('完成通知唤醒 是（')
                && completion.includes('仅自动派发的 completed/failed 终态通知')
                && completion.includes('不保证 runtime 激活或立即执行') && completion.includes('不保证 Provider 执行')
                && completion.includes('与通用 auto_wake 独立')
              : completion.startsWith('完成通知唤醒 否（') && completion.includes('不声称完成通知唤醒'))
            && !panel.querySelector('#task-plan-items,#task-plan-bar') && !!document.querySelector('#task-panel')
            && !!panel.querySelector('#settings-team-tasks-details #settings-team-tasks')
            && !!panel.querySelector('#settings-team-board-details #settings-team-board')
            && !panel.querySelector('#settings-team-task-save,#settings-team-claim-next');
        })()""")
    if 'team.completion.list' in caps_now:
        ui.navigate_panel('#settings-team-activity-note')
        ui.check('v10 activity and assignment labels are read-only', """(() => {
              const rpc=window.smokeObservations.rpc;
              const snapshot=rpc.findLast(c=>c.method==='team.get'&&c.result)?.result;
              const details=document.querySelector('#settings-team-activity-details');
              const note=details?.querySelector('#settings-team-activity-note');
              const read=details?.querySelector('#settings-team-completion-refresh');
              const list=document.querySelector('#settings-team-tasks');
              const tasks=snapshot?.tasks;
              if (!details?.open || details.hidden || !note?.getClientRects().length
                  || !read?.getClientRects().length || read.hidden || read.disabled
                  || !list || !Array.isArray(tasks)) return false;
              const rows=[...list.querySelectorAll(':scope > [data-task-id]')];
              const assignmentsMatch=rows.length===tasks.length && tasks.every(task=>{
                const row=rows.find(r=>r.dataset.taskId===task.id);
                if (!row) return false;
                const badge=row.querySelector('.settings-team-task-assignment');
                if (!Object.hasOwn(task,'assignment_mode')) return !badge;
                return ['manual','auto'].includes(task.assignment_mode)
                  ? badge?.textContent==='assignment '+task.assignment_mode
                  : badge?.textContent==='assignment_mode 不可识别';
              });
              const auto=snapshot.capabilities?.auto_dispatch===true;
              return assignmentsMatch
                && (tasks.length>0 || (!!list.querySelector(':scope > .empty') && !list.querySelector('.settings-team-task-assignment')))
                && !document.querySelector('#settings-team-task-assignment-field,#settings-team-task-assignment-mode')
                && ['只读','team.get.activity','team.completion.list','auto_dispatch='+auto+'；',
                    auto?'由 Core coordinator 决定':'不会立即自动执行'].every(fact=>note.textContent.includes(fact))
                && !rpc.some(c=>c.method==='team.completion.list');
            })()""")


def exercise_initial_team_reads(ui, caps_now, scope):
    if 'team.completion.list' in caps_now:
        ui.click('#settings-team-completion-refresh')
        base.wait_for('v10 completion list empty state', lambda: ui.js(
            "return window.smokeObservations.rpc.some(x=>x.method==='team.completion.list'&&x.result);"))
        ui.check('v10 completion list is exact read-only and starts with an honest empty state', """(() => {
              const call=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.completion.list'&&x.result);
              const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='team.get'&&x.result);
              return !!call && Object.keys(call.params).sort().join(',')==='limit,session_id'
                && call.params.session_id===get.result.session_id && call.params.limit===100
                && Array.isArray(call.result) && call.result.length===0
                && document.querySelector('#settings-team-completion-status').textContent.includes('已读取 0 条')
                && document.querySelector('#settings-team-completion-list').textContent.includes('当前没有持久 completion')
                && !window.smokeObservations.rpc.some(x=>['team.member.invoke','team.task.claim_next','team.task.save','team.member.stop'].includes(x.method));
            })()""")
    # Sending into this live fixture could wake a member; only read here.
    message_reads_before = ui.js("return window.smokeObservations.rpc.filter(c=>c.method==='team.message.list').length;")
    ui.navigate_panel('#settings-team-messages')
    ui.click('#settings-team-refresh')
    ui.check('Team messages reload from a scoped read-only array', """(() => {
          const rpc=window.smokeObservations.rpc;
          const reads=rpc.filter(c=>c.method==='team.message.list');
          const last=reads.at(-1), rows=last?.result;
          const list=document.querySelector('#settings-team-messages');
          const panel=list?.closest('details');
          if (reads.length<=""" + str(message_reads_before) + """ || !Array.isArray(rows)
              || last.params?.session_id!==""" + json.dumps(scope['session_id']) + """ || last.params.limit!==100
              || !panel?.open || panel.hidden || !list.getClientRects().length) return false;
          const cards=[...list.querySelectorAll(':scope > .settings-team-message')];
          return cards.length===rows.length
            && (rows.length===0 ? list.querySelector(':scope > .empty')?.textContent==='暂无团队消息。'
              : cards.every((card,i)=>card.querySelector(':scope > p:not(.hint)')?.textContent===rows.at(-1-i).content))
            && !panel.querySelector('#settings-team-message-sender,#settings-team-message-content,#settings-team-message-send')
            && !rpc.some(c=>['team.message.send','team.member.invoke'].includes(c.method));
        })()""")
