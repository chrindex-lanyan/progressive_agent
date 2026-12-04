"""Opt-in browser journey for noninteractive background jobs."""

import json
import time
from pathlib import Path

import browser_smoke as base
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_jobs(ui, endpoint, token, workspace, fixture, output, report, observe):
    """Focused real-Core/Firefox H-05 acceptance with a loopback model only."""
    report['boundaries'] = {
        'provider': 'local loopback mock', 'real_s1': False, 'full_m5': False,
        'jobs_fixture': 'temporary workspace; noninteractive argv; no PTY/stdin',
        'old_core_browser': False,
    }
    report['stage'] = 'jobs: login'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('jobs login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('jobs login and five operator capabilities', """(() => {
      const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
      return !document.querySelector('#app-view').hidden
        && ['job.list','job.status','job.output','job.wait','job.cancel'].every(c=>caps.includes(c));
    })()""")
    ui.type('#session-title', 'Background jobs browser acceptance')
    ui.click('#create-session-btn')
    ui.check('jobs session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('jobs session selected', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    sid = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    base.require(isinstance(sid, str) and sid, 'jobs session id missing')
    report['jobs'] = {'session_id': sid, 'pty_stdin': False}

    ui.type('#composer-input', 'Browser background start')
    ui.click('#send-btn')
    ui.panel('#approvals-panel')
    ui.inspect_pending_approval()
    ui.check('job.start requires exact manual approval and shows the real bound directory', """(() => {
      const b=document.querySelector('button[aria-label="允许当前待审批操作"]');
      const a=b?.closest('.approval-item');
      return !!b&&!b.disabled&&a?.textContent.includes('job.start')
        &&a.querySelector('.approval-command')?.textContent.includes('browser-job-runs')
        &&[...a.querySelectorAll('.approval-facts')].some(row=>row.textContent==='工作目录（cwd，宿主路径）：'+JSON.stringify(""" + json.dumps(str(Path(workspace).resolve())) + """));
    })()""")
    base.require(not (Path(workspace) / 'browser-job-runs').exists(),
                 'background command ran before approval')
    ui.type('.approval-actions textarea', 'Allow this isolated background fixture once')
    ui.inspect_pending_approval()
    ui.click('button[aria-label="允许当前待审批操作"]')
    ui.close_inspector()
    ui.check('model continues after durable job acceptance', """(() => {
      return document.querySelector('#transcript-list').textContent.includes('JOB MODEL CONTINUE')
        &&document.querySelector('#run-active').textContent==='—'
        &&[...document.querySelectorAll('#jobs-list .job-item')].some(x=>x.querySelector('.badge')?.textContent==='运行中');
    })()""")
    job_id = ui.js("return document.querySelector('#jobs-list .job-item')?.dataset.jobId||null;")
    base.require(isinstance(job_id, str) and job_id, 'running browser job id missing')
    report['jobs']['read_job_id'] = job_id
    card = '#jobs-list .job-item[data-job-id="' + job_id + '"]'
    ui.click(card + ' .job-output-details > summary')
    ui.check('running job incremental stdout is safe and incomplete', """(() => {
      const card=document.querySelector(""" + json.dumps(card) + """);
      return card?.querySelector('.job-output')?.textContent.includes('FIRST <img src=x onerror=window.__smokeJobXss=1>')
        &&!card.querySelector('.job-output')?.textContent.includes('SECOND')
        &&!card.querySelector('img,script,iframe,object,embed')
        &&typeof window.__smokeJobXss==='undefined'
        &&document.querySelector('#jobs-refresh-note').textContent.includes('按已保存的序号增量读取输出');
    })()""")
    base.require((Path(workspace) / 'browser-job-runs').read_text() == 'run\n',
                 'background command executed more than once while reading output')
    output_calls = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='job.output'&&x.result).length;")
    time.sleep(1.2)
    output_calls_after = ui.js("return window.smokeObservations.rpc.filter(x=>x.method==='job.output'&&x.result).length;")
    base.require(output_calls_after <= output_calls + 4,
                 'job output details caused an unbounded render/refresh loop')
    report['jobs']['idle_output_rpc_delta'] = output_calls_after - output_calls

    ui.click(card + ' .job-actions button[data-cap="job.wait"]')
    ui.check('bounded wait expires without reexecution', """(() => {
      return document.querySelector('#jobs-status').textContent.includes('等待到期')
        &&document.querySelector('#jobs-status').textContent.includes('未重新执行')
        &&document.querySelector(""" + json.dumps(card) + """)?.querySelector('.badge')?.textContent==='运行中';
    })()""")
    base.require((Path(workspace) / 'browser-job-runs').read_text() == 'run\n',
                 'bounded wait reran the background command')
    list_request_ok = ui.js("""return (() => {
      const lists=window.smokeObservations.rpc.filter(x=>x.method==='job.list'&&x.result);
      return lists.length>0&&lists.every(entry=>entry.result.jobs.every(job=>{
        const keys=Object.keys(job.request||{});
        return keys.every(key=>['name','summary','plan_hash'].includes(key))
          &&!Object.hasOwn(job.request||{},'arguments')&&!Object.hasOwn(job.request||{},'env');
      }));
    })();""")
    base.require(list_request_ok, 'job.list leaked full argv/env instead of a summary')
    ui.check('jobs desktop layout has no horizontal overflow', """(() => {
      const list=document.querySelector('#jobs-list');
      return document.documentElement.scrollWidth<=document.documentElement.clientWidth+1
        &&list.scrollWidth<=list.clientWidth+1;
    })()""")
    ui.js("const d=document.querySelector('#inspector');d.scrollTop=d.scrollHeight;return true;")
    ui.snapshot(output, 'desktop-jobs-running', 1440, 1000)
    with narrow_viewport(ui, 438):
        narrow_size = capture_viewport_target(
            ui, output, 'narrow-jobs-running', 'jobs narrow layout and controls stay contained',
            card + ' .job-output-details > summary', '#jobs-list', """(() => {
              const row=target.closest('.job-item');
              const wait=row.querySelector('[data-cap="job.wait"]'), cancel=row.querySelector('[data-cap="job.cancel"]');
              return row.querySelector('.badge')?.textContent==='运行中' && target.parentElement.open
                && [wait,cancel].every(button=>button&&!button.disabled&&visibleInPane(button));
            })()""", pane_selector='#inspector')
    base.wait_for('jobs desktop restored', lambda: ui.js('return window.innerWidth>1000;'))

    ui.js("const title=document.querySelector(arguments[0]+' .job-output-details summary');window.smokeJobFocus=title;title.focus();", card)
    # Let the durable job_completion, not an extra human prompt, trigger job_read.
    (Path(workspace) / 'continue-job').write_text('release exactly once\n', encoding='utf-8')
    ui.check('model job_read observes completed reaped output', """(() => {
      const card=document.querySelector(""" + json.dumps(card) + """);
      return document.querySelector('#transcript-list').textContent.includes('JOB MODEL READ COMPLETE')
        &&document.querySelector('#run-active').textContent==='—'
        &&card?.querySelector('.badge')?.textContent==='已完成'&&card?.textContent.includes('进程已回收：是')
        &&card?.querySelector('.job-output')?.textContent.includes('SECOND');
    })()""")
    ui.check('reading job output keeps the same focus across completion and output reconciliation', "document.activeElement===window.smokeJobFocus&&window.smokeJobFocus.parentElement.open")
    base.require((Path(workspace) / 'browser-job-runs').read_text() == 'run\n',
                 'job_read or job.finished reran the background command')
    ui.check('job.started/job.finished websocket evidence observed', """(() => {
      const events=window.smokeObservations.jobEvents;
      return events.some(x=>x.method==='job.started'&&x.params.id===""" + json.dumps(job_id) + """)
        &&events.some(x=>x.method==='job.finished'&&x.params.id===""" + json.dumps(job_id) + """
          &&x.params.status==='completed'&&x.params.result?.reaped===true);
    })()""")
    ui.js("const d=document.querySelector('#inspector');d.scrollTop=d.scrollHeight;return true;")
    ui.snapshot(output, 'desktop-jobs-completed', 1440, 1000)

    ui.type('#composer-input', 'Browser background cancel')
    ui.click('#send-btn')
    ui.panel('#approvals-panel')
    ui.check('second job.start approval is pending', """!!document.querySelector('button[aria-label="允许当前待审批操作"]')""")
    ui.type('.approval-actions textarea', 'Allow the second isolated job so cancel can be verified')
    ui.inspect_pending_approval()
    ui.click('button[aria-label="允许当前待审批操作"]')
    ui.close_inspector()
    ui.check('second background job accepted and running', """(() => {
      return document.querySelector('#transcript-list').textContent.includes('JOB MODEL CANCEL ACCEPTED')
        &&document.querySelector('#run-active').textContent==='—'
        &&[...document.querySelectorAll('#jobs-list .job-item')].some(x=>x.dataset.jobId!==""" + json.dumps(job_id) + """
          &&x.querySelector('.badge')?.textContent==='运行中');
    })()""")
    cancel_id = ui.js("return [...document.querySelectorAll('#jobs-list .job-item')].find(x=>x.dataset.jobId!==" + json.dumps(job_id) + ")?.dataset.jobId||null;")
    base.require(isinstance(cancel_id, str) and cancel_id, 'cancel browser job id missing')
    report['jobs']['cancel_job_id'] = cancel_id
    cancel_card = '#jobs-list .job-item[data-job-id="' + cancel_id + '"]'
    ui.click(cancel_card + ' .job-actions button[data-cap="job.cancel"]')
    ui.check('cancel returns terminal and reaped evidence', """(() => {
      const card=document.querySelector(""" + json.dumps(cancel_card) + """);
      return card?.querySelector('.badge')?.textContent==='已取消'&&card?.textContent.includes('进程已回收：是')
        &&document.querySelector('#jobs-status').textContent.includes('取消已结束')
        &&document.querySelector('#jobs-status').textContent.includes('进程已回收：是');
    })()""")
    ui.check('job.cancel preserves terminal RPC status and reaping evidence', """(() => {
      const cancel=window.smokeObservations.rpc.find(x=>x.method==='job.cancel'&&x.params.job_id===""" + json.dumps(cancel_id) + """&&x.result);
      return cancel?.result.timed_out===false&&cancel.result.job?.status==='cancelled'&&cancel.result.job.result?.reaped===true;
    })()""")
    base.require((Path(workspace) / 'browser-job-cancel-runs').read_text() == 'cancel\n',
                 'cancel fixture execution count differs')
    ui.check('jobs browser has no script errors or RPC failures', """(() => {
      return window.smokeObservations.errors===0
        &&document.scripts.length===window.smokeObservations.scripts
        &&document.images.length===window.smokeObservations.images
        &&typeof window.__smokeJobXss==='undefined'
        &&!window.smokeObservations.rpc.some(x=>x.error||x.transportError);
    })()""")
    ui.check('cancel notice turn finished without another human prompt', "document.querySelector('#transcript-list').textContent.includes('JOB MODEL CANCEL NOTICE CONSUMED')&&document.querySelector('#run-active').textContent==='—'")
    from browser_smoke_workbench import Api
    api = Api(endpoint, token)

    def settled_state():
        state = api.rpc('session.state', {'session_id': sid})
        return state if state['active_run_id'] is None else None

    settled = base.wait_for('job notice run durably settled', settled_state)
    notices = [row for row in settled['inputs'] if row.get('origin') == 'job_completion']
    base.require(sorted(row['id'] for row in notices) == sorted([job_id, cancel_id])
                 and all(isinstance(row.get('consumed_by'), str) and row['consumed_by'] for row in notices),
                 'each terminal job must have exactly one consumed job_completion input')
    base.require(fixture.count == 7, 'jobs fixture model request count differs')
    base.require(fixture.rejected == 0 and fixture.errors == 0,
                 'jobs fixture rejected/stream-error')
    report['jobs'].update({
        'model_requests': fixture.count, 'incremental_output': True,
        'model_read_completed': True, 'bounded_wait_no_rerun': True,
        'cancel_reaped': True, 'cancel_notice_consumed_once': True,
        'narrow_438': narrow_size[0] == 438, 'narrow_viewport_css_px': narrow_size,
        'render_refresh_bounded': True, 'xss': False,
        'operator_rpc_count': 5,
    })
    report['checks'].extend([
        'jobs exact approval', 'jobs model continues after acceptance',
        'jobs incremental safe output', 'jobs bounded wait no rerun',
        'jobs model read terminal result', 'jobs websocket reconciliation',
        'jobs cancel reaped', 'jobs narrow 438', 'jobs list summary only',
    ])
