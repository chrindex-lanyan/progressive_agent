"""The default full-wiring and focused conversation workflow."""

import json
import sys
import time
from typing import Any

import browser_smoke as base
from browser_smoke_approval_recovery import enter_default_approval_session, exercise_approval_recovery
from browser_smoke_capabilities import full_wiring_capability_contract
from browser_smoke_catalog_settings import (enter_model_discovery, exercise_plugin_restart,
                                           exercise_plugin_status_read, exercise_settings_entry, observed_capabilities)
from browser_smoke_conversation_layout import exercise_conversation_layout
from browser_smoke_deep_settings import exercise_deep_settings
from browser_smoke_default_entry import exercise_default_entry
from browser_smoke_harness_settings import exercise_harness_settings, exercise_kb_collapse, reset_harness_settings
from browser_smoke_kb_archive import exercise_kb_archive
from browser_smoke_kb_export import exercise_kb_export
from browser_smoke_kb_history_audit import exercise_kb_confidence_snapshot
from browser_smoke_kb_journey import exercise_kb_workspace_journey
from browser_smoke_kb_peer_grants import exercise_kb_peer_grants
from browser_smoke_kb_workspace_merge import exercise_kb_workspace_merge_jobs, exercise_kb_workspace_merge_update
from browser_smoke_model_discovery import DiscoveryFixture, exercise_model_discovery
from browser_smoke_session_controls import exercise_default_first_send, exercise_default_slash_stop, exercise_personal_plan
from browser_smoke_session_export import exercise_full_export, exercise_metadata_export
from browser_smoke_session_history import exercise_current_session_history
from browser_smoke_session_lifecycle import exercise_default_session_lifecycle
from browser_smoke_session_model import exercise_session_model
from browser_smoke_team_activity import exercise_idle_team_stop, exercise_member_tools, exercise_narrow_team_activity
from browser_smoke_team_auto_dispatch import exercise_auto_terminal_journey
from browser_smoke_team_blackboard import exercise_team_blackboard
from browser_smoke_team_manual_task import exercise_manual_task
from browser_smoke_team_message_wake import exercise_message_wake
from browser_smoke_tool_card import exercise_tool_card_layout
from browser_smoke_team_overview import exercise_initial_team_reads, exercise_team_overview
from browser_smoke_team_queue import (
    create_basic_team_task, exercise_blocked_team_task, exercise_team_queue_assignment, exercise_team_queue_claim,
    exercise_team_queue_forbidden_transitions, exercise_team_queue_redispatch, exercise_narrow_team_queue,
)
from browser_smoke_usage import capture_history_body, exercise_history_usage, exercise_session_replay
from browser_smoke_viewport import narrow_viewport


def exercise_default_journey(ui, endpoint, token, workspace, downloads, core, temp, fixture, output, report,
                             *, deep_enabled, core_only, observe):
    expected_requests = 5
    # This slice runs only the isolated local mock provider. Keep the report
    # explicit about the coverage it does not claim: no real S1, no legacy
    # Core/Firefox compatibility claim, and no full M5.
    boundaries = {'provider': 'local mock', 'real_s1': False,
                  'old_core_firefox': False, 'full_m5': False}
    report['boundaries'] = boundaries
    if core_only:
        report['journey'] = 'core-conversation'
        boundaries['full_wiring'] = False

    def count(expected, label, probes=None):
        report['stage'] = label
        with fixture.lock:
            base.require(fixture.count == expected, label + ': unexpected model POST count')
            if probes is not None:
                base.require(fixture.probes == probes, label + ': unexpected GET count')
        report['checks'].append(label)

    def stopped(label):
        ui.check(label, "document.querySelector('#control-chips').textContent.includes('用户停止：是')")

    def reselect(sid):
        ui.close_inspector()
        ui.click('#session-list .session-item[data-session-id="' + sid + '"]')
        ui.check('selected session ' + sid, "document.querySelector('#session-list .is-selected')?.dataset.sessionId===" + json.dumps(sid))

    sid1 = exercise_default_entry(ui, endpoint, token, observe, count)
    from browser_smoke_api import Api
    api = Api(endpoint, token)
    scope_one = {'session_id': sid1}
    exercise_default_first_send(ui, api, sid1, workspace, count)
    ui.check('safe Markdown literal HTML and safe links', r"""(()=>{const r=document.querySelector('#transcript-list'),o=window.smokeObservations;return document.scripts.length===o.scripts&&document.images.length===o.images&&!r.querySelector('script,img,iframe,object,embed')&&![...document.querySelectorAll('[href]')].some(e=>/^\s*javascript:/i.test(e.getAttribute('href')))&&typeof window.smokeInjected==='undefined'&&r.textContent.includes('<img src="invalid"')&&r.textContent.includes('<script>window.smokeInjected=1</script>')&&r.textContent.includes('javascript:window.smokeInjected=1');})()""")
    ui.check('highlight keeps exact code text', "document.querySelector('.msg-assistant pre code')?.textContent===" + json.dumps(base.CODE) + "&&document.querySelectorAll('.code-keyword').length>0")
    exercise_current_session_history(ui, sid1)
    capture_history_body(ui, output)
    count(3, 'history search and read make no model requests', 0)
    ui.panel('#model-panel')
    ui.check('highlight stays enabled without a redundant local switch', "!document.querySelector('#code-highlight')&&document.querySelector('.msg-assistant pre code')?.textContent===" + json.dumps(base.CODE) + "&&document.querySelectorAll('.code-keyword').length>0")
    doc_bytes, doc_mtime = (workspace / 'doc.txt').read_bytes(), (workspace / 'doc.txt').stat().st_mtime_ns
    snapshots = exercise_session_replay(ui, sid1, 3, workspace, fixture, api=api, expected_posts=3)
    full_export = exercise_full_export(ui, sid1, downloads, core, temp, snapshots)

    def read_session_state() -> dict[str, Any]:
        return api.rpc('session.state', scope_one)

    ui.close_inspector()
    exercise_default_slash_stop(ui, sid1, read_session_state, count)
    stopped('immediate stop idle')

    exercise_default_session_lifecycle(ui, sid1, read_session_state,
                                       lambda: api.rpc('session.metadata', scope_one),
                                       reselect=reselect, stopped=stopped, count=count)

    exercise_session_model(ui, output, stopped, count, session_id=sid1, read_state=read_session_state)
    exercise_session_replay(ui, sid1, 3, workspace, fixture, api=api, expected_posts=3)
    exercise_metadata_export(ui, sid1, downloads, core, temp, full_export)
    exercise_session_replay(ui, sid1, 3, workspace, fixture, api=api, expected_posts=3)

    scope = enter_default_approval_session(ui, api, sid1, fixture)
    sid2 = scope['session_id']
    countdown_before, countdown_after = exercise_approval_recovery(ui, api, scope, workspace, fixture, count, deep=deep_enabled)
    reselect(sid1)
    stopped('first session still stopped')
    ui.check('first session tool history intact', "document.querySelectorAll('.msg-tool').length===2")
    base.require((workspace / 'doc.txt').read_bytes() == doc_bytes and (workspace / 'doc.txt').stat().st_mtime_ns == doc_mtime, 'first session file changed')
    exercise_tool_card_layout(ui, output)
    reselect(sid2)
    exercise_session_replay(ui, sid2, 2, workspace, fixture, api=api, expected_posts=5)
    ui.close_inspector()
    def check_conversation_terminal():
        count(5, 'final exactly five POST and one GET', 1)
        with fixture.lock:
            base.require(fixture.rejected == 0 and fixture.errors == 0 and fixture.probe_rejected == 0,
                         'fixture errors or rejected requests')
        # Default global KB probes before explicit grant return expected kb_grant_denied;
        # the UI exposes the grant entry, so this is not a page/RPC failure.
        ui.check('page and observed RPC errors zero',
                 "window.smokeObservations.errors===0&&!window.smokeObservations.rpc.some(x=>{"
                 "const expected=!x.transportError&&x.params?.scope==='global'&&"
                 "['kb.observe.summary','kb.category.list','kb.tag.list','kb.item.list'].includes(x.method)&&"
                 "x.error?.code===-32020&&x.error?.data?.code==='kb_grant_denied';"
                 "return (x.error||x.transportError)&&!expected;"
                 "})")

    if not core_only:
        check_conversation_terminal()
    exercise_conversation_layout(ui, output)
    if core_only:
        check_conversation_terminal()
        return
    caps_now, settings_tabs = exercise_settings_entry(ui, output, fixture, report, count)

    exercise_history_usage(ui, fixture, report, count, api=api, session_id=sid2)

    def read_fixture_team_member(label, session_id, member_id, spec, *, idle=False):
        ui.navigate_panel('#settings-team-members')
        refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#settings-team-refresh')
        return ui.check(label, """(() => {
          const expected=""" + json.dumps({'id': member_id, 'session_id': session_id, **spec, 'idle': idle}) + """;
          const rpc=window.smokeObservations.rpc;
          const calls=rpc.slice(""" + str(refresh_mark) + """).filter(c=>c.method.startsWith('team.'));
          const get=calls.findLast(c=>c.method==='team.get'&&c.result), data=get?.result;
          const member=data?.members?.find(m=>m.id===expected.id);
          const panel=document.querySelector('#settings-team-members-details');
          const row=[...(panel?.querySelectorAll('#settings-team-members > .settings-team-member')||[])]
            .find(row=>[...row.querySelectorAll(':scope > p.hint')].some(meta=>
              meta.textContent==='id：'+expected.id+' · revision：'+member?.revision));
          if (get?.http!==200 || get.params.session_id!==expected.session_id || data?.session_id!==expected.session_id
              || data.team?.root_session_id!==expected.session_id || member?.role!=='member'
              || member.team_id!==data.team.id || member.name!==expected.name || member.context!==expected.context
              || !panel?.open || panel.hidden || !row?.getClientRects().length
              || row.querySelector('strong')?.textContent!==member.name
              || row.querySelector('.settings-team-context')?.textContent!==member.context
              || panel.querySelector('#settings-team-member-name,#settings-team-member-context,#settings-team-member-create')
              || rpc.some(c=>c.method==='team.member.create')
              || !calls.every(c=>c.params?.session_id===expected.session_id
                && ['team.get','team.message.list'].includes(c.method))) return false;
          if (expected.idle) {
            const activity=data.activity?.members?.find(m=>m.member_id===expected.id);
            const badge=row.querySelector('.settings-team-member-activity');
            if (member.status!=='active' || activity?.state!=='idle'
                || activity.active_dispatch_id!==null || activity.active_run_id!==null
                || ![...row.querySelectorAll('.settings-team-member-head > .badge')].some(b=>b.textContent==='活跃')
                || badge?.textContent!=='活动：空闲' || !badge.getClientRects().length) return false;
          }
          return data;
        })()""")

    def check_team_queue_task(label, session_id, receipt, expected, status_label, *, later=()):
        base.require(receipt is not None and all(receipt[k] == v for k, v in expected.items()),
                     label + ': unexpected Team task receipt')
        expected = dict(expected, id=receipt['id'], team_id=receipt['team_id'], revision=receipt['revision'])
        views = [(expected, status_label)] + [(dict(expected, **changes), badge) for changes, badge in later]
        ui.navigate_panel('#settings-team-tasks')
        refresh_mark = ui.js('return window.smokeObservations.rpc.length;')
        ui.click('#settings-team-refresh')
        return ui.check(label, """(() => {
          const views=""" + json.dumps(views) + """, [initial]=views[0];
          const session=""" + json.dumps(session_id) + """;
          const showAssignment=""" + json.dumps('team.completion.list' in caps_now) + """;
          const rpc=window.smokeObservations.rpc;
          const reads=rpc.slice(""" + str(refresh_mark) + """).filter(c=>c.method.startsWith('team.'));
          const get=reads.findLast(c=>c.method==='team.get'&&c.result), team=get?.result;
          const task=Array.isArray(team?.tasks) && team.tasks.find(t=>t.id===initial.id);
          const view=task && views.find(([fields])=>Object.entries(fields).every(([k,v])=>Array.isArray(v)
            ? Array.isArray(task[k]) && task[k].length===v.length && v.every((x,i)=>task[k][i]===x)
            : task[k]===v));
          const list=document.querySelector('#settings-team-tasks'), panel=list?.closest('details');
          const row=[...(list?.querySelectorAll(':scope > [data-task-id]')||[])].find(r=>r.dataset.taskId===initial.id);
          const owner=team?.members?.find(m=>m.id===task?.owner_member_id);
          const hint=row?.querySelector(':scope > p.hint'), description=row?.querySelector('.settings-team-task-description');
          return (get?.http===200 && get.params?.session_id===session && team?.session_id===session
            && team.team?.id===initial.team_id && team.team?.root_session_id===session && view
            && panel?.open===true && !panel.hidden && row?.getClientRects().length>0
            && row.querySelector('strong')?.textContent===task.subject
            && description?.getClientRects().length>0 && description.textContent===task.description
            && row.querySelector('.settings-team-task-head > .badge')?.textContent===view[1]
            && (!showAssignment || row.querySelector('.settings-team-task-assignment')?.textContent==='assignment '+task.assignment_mode)
            && hint?.getClientRects().length>0 && (!task.owner_member_id || owner)
            && hint.textContent==='id：'+task.id+' · revision：'+task.revision+' · owner：'+(owner?.name ?? '未指定')
            && !row.querySelector('button,input,select,textarea')
            && !panel.querySelector('#settings-team-task-subject,#settings-team-task-description,#settings-team-task-save,'
                +'#settings-team-task-assignment-mode,#settings-team-claim-member,#settings-team-claim-next')
            && reads.every(c=>c.params?.session_id===session && ['team.get','team.message.list'].includes(c.method))
            && !rpc.some(c=>['team.task.save','team.task.claim_next','team.member.invoke'].includes(c.method))) ? team : false;
        })()""")

    # Harness settings center is only exercised against a real core that advertises
    # all three harness.settings capabilities. Without it this is an explicit skip,
    # not a fake pass. The block reads first, then saves one harmless runtime value
    # in this smoke's temporary data dir and resets to the startup config. It never
    # changes tools, prompts, provider credentials or the live session.
    if 'runtime' not in settings_tabs:
        report['checks'].append('harness settings browser check skipped (capabilities not advertised)')
        report['harness_settings'] = 'capabilities not advertised; skipped'
    else:
        runtime_locked, runtime_original, save_receipt, tab_count = exercise_harness_settings(
            ui, output, report, caps_now, settings_tabs)
        team_help = '#session-team-panel > details.settings-help'
        exercise_team_overview(ui, caps_now, team_help)
        # Create only fixture data; the Team member list has no creation form.
        report['stage'] = 'seed Team member in the isolated Core fixture'
        member_spec = {'name': 'Smoke member', 'context': 'Smoke single-turn member; no automatic dispatch.'}
        member_id = api.rpc('team.member.create', {**scope, **member_spec})['id']
        read_fixture_team_member('fixture member is read back in the read-only Team panel',
                                 scope['session_id'], member_id, member_spec)
        exercise_initial_team_reads(ui, caps_now, scope)
        queued_task, expected_queue_task = create_basic_team_task(
            api, scope, report, check_team_queue_task, fixture, expected_requests)

        def check_idle_team_queue_task(label, receipt, expected, status_label):
            snapshot = check_team_queue_task(label, scope['session_id'], receipt, expected, status_label)
            if 'team.completion.list' in caps_now:
                base.require(snapshot['capabilities']['auto_dispatch'] is True, label + ': auto dispatch is unavailable')
            base.require(all(snapshot['activity'][key] == []
                             for key in ('active_dispatches', 'active_runs', 'recent_completions')),
                         label + ': unexpectedly started Team activity')
            with fixture.lock:
                base.require(fixture.count == fixture.attempts == expected_requests,
                             label + ': unexpectedly called the model provider')
            return snapshot

        edited_task = None
        if 'team.completion.list' in caps_now:
            team_model_before = fixture.count
            edited_task = exercise_blocked_team_task(api, scope, report, check_idle_team_queue_task)
        from_queue_claim = 'team.task.claim_next' in caps_now
        owned = None
        if from_queue_claim:
            owned = exercise_team_queue_claim(api, scope, report, check_idle_team_queue_task,
                                              member_id, queued_task, expected_queue_task, edited_task)
        elif edited_task is not None:
            owned = exercise_team_queue_assignment(api, scope, report, check_idle_team_queue_task,
                                                   member_id, queued_task, expected_queue_task, edited_task)
        # M5 redispatch is a capability for team.task.save, not a separate RPC.
        redispatch_capable = 'team.task.redispatch' in caps_now

        def create_smoke_redispatch_task(subject, status):
            ui.type('#settings-team-task-subject', subject)
            if status:
                ui.js("const s=document.querySelector('#settings-team-task-status');s.value=" + json.dumps(status) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
            ui.click('#settings-team-task-save')
            base.wait_for('redispatch task listed: ' + subject, lambda: ui.js(
                "return document.querySelector('#settings-team-tasks').textContent.includes(" + json.dumps(subject) + ");"))

        def open_smoke_redispatch_task(subject):
            ui.js("const card=[...document.querySelectorAll('#settings-team-tasks .settings-team-task')].find(x=>x.textContent.includes(" + json.dumps(subject) + "));const b=card?.querySelector('button');b?.click();return !!b;")

        if redispatch_capable:
            exercise_team_queue_redispatch(api, scope, report, check_idle_team_queue_task)
        else:
            create_smoke_redispatch_task('Smoke redispatch old core', 'blocked')
            open_smoke_redispatch_task('Smoke redispatch old core')
            ui.js("const s=document.querySelector('#settings-team-task-status');s.value='pending';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
            old_core_saves = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='team.task.save').length;")
            ui.click('#settings-team-task-save')
            base.wait_for('old Core local redispatch block copy', lambda: ui.js(
                "return document.querySelector('#settings-team-status').textContent.includes('升级 Core');"))
            ui.check('old Core blocks blocked to pending locally and asks for an upgrade', """(() => {
              const pending=document.querySelector('#settings-team-task-status-pending');
              return pending.disabled
                && document.querySelector('#settings-team-task-redispatch-note').textContent.includes('未声明 team.task.redispatch')
                && document.querySelector('#settings-team-status').textContent.includes('升级 Core')
                && window.smokeObservations.rpc.filter(x=>x.method==='team.task.save').length===""" + str(old_core_saves) + """;
            })()""")
            ui.click('#settings-team-task-cancel')
            report['task_redispatch'] = 'old Core blocked locally; no team.task.save and no provider call'

        exercise_team_queue_forbidden_transitions(api, scope, report, check_idle_team_queue_task, member_id, owned)

        exercise_narrow_team_queue(ui, output, report, api, scope,
                                   check_idle_team_queue_task)
        exercise_personal_plan(ui, output, caps_now)
        exercise_team_blackboard(ui, report, api, scope, caps_now, fixture, expected_requests)
        if 'team.completion.list' in caps_now:
            base.require('team.member.stop' in caps_now, 'the idle-stop fixture requires member stop')
            owned_task, _ = owned
            task_after_stop, durable_tasks, after_stop = exercise_idle_team_stop(
                ui, report, api, scope, fixture, team_model_before, member_id, owned_task, edited_task,
                from_queue_claim=from_queue_claim)
            exercise_narrow_team_activity(
                ui, output, api, scope, fixture, team_model_before,
                task_after_stop, edited_task, durable_tasks, after_stop)

        def capture_narrow_team_cards(observed_team, checks):
            narrow_mark = ui.js('return window.smokeObservations.rpc.length;')
            with fixture.lock:
                counts_before = (fixture.count, fixture.attempts, fixture.probes)
            desktop_width = ui.js('return innerWidth;')
            cards = {}
            with narrow_viewport(ui, 438):
                for image, label, host, row, card_matches in checks:
                    ui.navigate_panel(host)
                    geometry = ui.check(label, """(() => {
                      const card=document.querySelector(""" + json.dumps(host + ' > ' + row) + """), list=card?.parentElement;
                      const pane=list?.closest('details'), drawer=card?.closest('#inspector'), page=document.documentElement;
                      const fits=e=>e?.clientWidth>0 && e.scrollWidth<=e.clientWidth+1;
                      if (innerWidth!==438 || !matchMedia('(width: 438px)').matches || !pane?.open
                          || ![page,drawer,pane,list.parentElement,list,card].every(fits) || card.matches('.is-stale')
                          || card.querySelector('button,input,select,textarea') || !(""" + card_matches + """)) return false;
                      card.scrollIntoView({block:'center',inline:'nearest',behavior:'instant'});
                      const r=card.getBoundingClientRect(), h=list.getBoundingClientRect(), d=drawer.getBoundingClientRect();
                      if (!(r.width>0 && r.height>0 && r.left>=Math.max(h.left,d.left+drawer.clientLeft,0)-1
                          && r.right<=Math.min(h.right,d.left+drawer.clientLeft+drawer.clientWidth,page.clientWidth)+1
                          && r.top>=Math.max(0,d.top)-1 && r.bottom<=Math.min(innerHeight,d.bottom)+1)) return false;
                      const widths=e=>[e.clientWidth,e.scrollWidth];
                      return {viewport:[innerWidth,innerHeight], page:widths(page), drawer:widths(drawer), card:widths(card)};
                    })()""")
                    ui.snapshot(output, image, 438, 900, preserve_scroll=True, expected_size=geometry['viewport'])
                    cards[image] = {**geometry, 'png': geometry['viewport']}
            base.require(ui.js('return innerWidth;') == desktop_width, 'Team narrow layout did not restore desktop width')
            narrow_calls = ui.js("return window.smokeObservations.rpc.slice(arguments[0]).filter(c=>c.method.startsWith('team.'));",
                                 narrow_mark)
            base.require(all(c['method'] in ('team.get', 'team.message.list', 'team.completion.list')
                             and c['params']['session_id'] == scope['session_id'] for c in narrow_calls),
                         'Team narrow layout caused a Team write or an unscoped read')
            after_layout = api.rpc('team.get', scope)
            base.require(all(after_layout[k] == observed_team[k] for k in ('tasks', 'activity')),
                         'Team narrow layout changed the durable queue or activity')
            with fixture.lock:
                base.require((fixture.count, fixture.attempts, fixture.probes) == counts_before,
                             'Team narrow layout caused a model request or probe')
            return cards, [c['method'] for c in narrow_calls]

        if 'team.completion.list' in caps_now:
            auto_member, auto_member_id, expected_requests = exercise_auto_terminal_journey(
                ui, output, api, scope, fixture, expected_requests,
                read_fixture_team_member=read_fixture_team_member, check_team_queue_task=check_team_queue_task,
                capture_narrow_team_cards=capture_narrow_team_cards, count=count)
        if 'team.member.tools' in caps_now and 'team.completion.list' in caps_now:
            ui.panel('#session-team-panel')
            expected_requests = exercise_member_tools(
                ui, output, report, api, scope, caps_now, fixture, expected_requests,
                count, team_help, auto_member, auto_member_id, capture_narrow_team_cards)
            time.sleep(0.2)
        ui.close_inspector()
        graph_grand_id, graph_select_item = exercise_kb_workspace_journey(
            ui, output, endpoint, caps_now, report, observe)
        initial_merge_source_digest, second_cancel_job = exercise_kb_workspace_merge_jobs(ui, output)
        exercise_kb_archive(ui, output, caps_now, second_cancel_job, report)
        exercise_kb_workspace_merge_update(
            ui, output, graph_grand_id, initial_merge_source_digest, graph_select_item)
        exercise_kb_peer_grants(
            ui, output, endpoint, fixture, observe, graph_select_item, count, report)
        exercise_kb_collapse(ui)
        exercise_plugin_status_read(ui, caps_now, report)
        reset_harness_settings(ui, runtime_locked, runtime_original)
        count(expected_requests, 'harness settings read/save/reset did not call model or probe', 1)
        report['harness_settings'] = {
            'tabs': tab_count,
            'read_only_load': True,
            'saved_revision': str(save_receipt['revision']),
            'save_receipt': save_receipt,
            'runtime_max_steps_saved': 34,
            'writes': {'save': 1, 'reset': 1},
        }
    ui.check('session hash is current and secret-free', """(() => {
      const selected=document.querySelector('#session-list .session-item.is-selected');
      const id=selected?.dataset.sessionId;
      return !!id && location.hash==='#session='+id &&
        !/(token|secret|api[_-]?key|password)/i.test(location.hash);
    })()""")

    if deep_enabled:
        exercise_deep_settings(ui, endpoint, output, observe, countdown_before, countdown_after)
    else:
        report['deep'] = 'skipped (PA_SMOKE_DEEP not set)'

    if 'kb.export' in caps_now:
        ui.report['stage'] = 'KB confidence: workspace item snapshot'
        exercise_kb_confidence_snapshot(ui, output)
        ui.report['stage'] = 'KB export: workspace sensitive archive'
        exercise_kb_export(ui, workspace, downloads, output, report)
    else:
        report['kb_export'] = {'skipped': 'kb.export capability absent'}

    fixture_endpoint = exercise_plugin_restart(ui, caps_now, endpoint, token, output, observe)

    # Provider model discovery: independent capability, explicit management GETs
    # only, one-time draft key, candidates that stay local until "加入草稿".
    discovery_probes = 0
    # A restart may have replaced the client and its observed system.info.
    caps_now = observed_capabilities(ui)
    if enter_model_discovery(ui, caps_now, report):
        discovery_server = None
        try:
            discovery_server = base.FixtureServer(DiscoveryFixture())
            discovery_server.start(poll_interval=0.05)
            discovery_probes = exercise_model_discovery(ui, workspace, output, fixture, discovery_server.server)
        finally:
            if discovery_server is not None:
                already_failing = sys.exc_info()[0] is not None
                try:
                    errors = discovery_server.close(join_timeout=2)
                except base.Failure:
                    if not already_failing:
                        raise
                    errors = ['mock-cleanup-interrupted']
                if errors:
                    report.setdefault('cleanup_errors', []).extend('model-discovery:' + error for error in errors)

    # Direct member->leader message wake v1. Seed and send the first message
    # through the authenticated loopback fixture; the UI only reads it back.
    # This is not an autonomous member producer or completion/await/M5 coverage.
    message_wake_capable = 'team.message.wake' in caps_now
    report['stage'] = 'full wiring advertises required operator capabilities'
    full_wiring_capability_contract(ui.js(
        "return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='system.info'&&x.result)?.result??null;"))
    report['checks'].append(report['stage'])
    if message_wake_capable:
        wake_api, wake_team, raw_rpc, expected_requests = exercise_message_wake(
            ui, workspace, fixture, output, count, read_fixture_team_member,
            lambda: api if fixture_endpoint == endpoint else Api(fixture_endpoint, token),
            deep=deep_enabled, after_ingress_restart=fixture_endpoint != endpoint)
    else:
        report['message_wake'] = {'capability': 'team.message.wake', 'available': False,
                                  'deep': False, 'real_provider_calls': 0}

    if 'team.member.task_invoke' in caps_now:
        expected_requests = exercise_manual_task(
            ui, output, fixture, wake_api, wake_team, raw_rpc, read_fixture_team_member,
            check_team_queue_task, count, expected_requests, 1 + discovery_probes,
            after_ingress_restart=fixture_endpoint != endpoint)
    else:
        report['manual_task_invoke'] = {
            'capability': 'team.member.task_invoke', 'available': False,
            'real_provider_calls': 0,
        }

    with fixture.lock:
        base.require(fixture.rejected == 0 and fixture.errors == 0 and fixture.probe_rejected == 0,
                     'final fixture rejected/stream-error/probe side effects')
    count(expected_requests,
          'final provider baseline after auto terminal, failure and discovery scenarios',
          1 + discovery_probes)
