import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node, descendants} from './fake-dom.mjs';
import {createState, TEAM_CAPABILITIES} from '../../static/state.mjs';
import {createJobsView, selectVisibleJobs, JOBS_INITIAL_LIMIT} from '../../static/jobs.mjs';
import {createTaskPlanView, selectVisibleTaskRecords, TASK_PANEL_INITIAL_LIMIT, TASK_BAR_INITIAL_LIMIT} from '../../static/views/task-plan.mjs';
import {createTeamView} from '../../static/views/team.mjs';
import {createWorkspaceView} from '../../static/views/workspace.mjs';

const settle = () => new Promise(resolve => setImmediate(resolve));

function installFakeDom(t) {
  const nodes = new Map();
  const makeNode = (tag = 'div', text = '') => {
    const node = new Node(tag, text);
    node.open = false;
    node.scrollTop = 0;
    const origAppend = node.append.bind(node);
    node.append = (...items) => {
      for (const item of items) {
        if (item && typeof item === 'object') {
          if (item.parent) item.parent.childNodes = item.parent.childNodes.filter(x => x !== item);
          item.parent = node;
        }
      }
      origAppend(...items);
    };
    node.insertBefore = (child, ref) => {
      if (child.parent) child.parent.childNodes = child.parent.childNodes.filter(item => item !== child);
      child.parent = node;
      const idx = ref ? node.childNodes.indexOf(ref) : -1;
      if (idx < 0) node.childNodes.push(child);
      else node.childNodes.splice(idx, 0, child);
      return child;
    };
    node.remove = () => {
      if (node.parent) node.parent.childNodes = node.parent.childNodes.filter(item => item !== node);
      node.parent = null;
    };
    return node;
  };
  const get = id => {
    if (!nodes.has(id)) {
      const node = makeNode('div');
      node.id = id;
      nodes.set(id, node);
    }
    return nodes.get(id);
  };
  const prev = globalThis.document;
  const doc = {
    getElementById: get,
    createElement: tag => makeNode(tag),
    createTextNode: text => makeNode('#text', text),
    querySelectorAll: () => [],
    activeElement: null,
  };
  globalThis.document = doc;
  t.after(() => {
    if (prev) globalThis.document = prev;
    else delete globalThis.document;
  });
  return {doc, get, nodes};
}

function toggleActivity(get){
  const panel=get('activity-details');
  panel.open=!panel.open;
  panel.ontoggle();
}

test('run history starts collapsed, expands newest first and resets on session switch', t => {
  const {get} = installFakeDom(t);
  const state = createState();
  state.authenticated = true;
  state.session = {id: 's1', title: 'Long Session', lifecycle: 'active'};
  state.epoch = 1;
  const runs = Array.from({length: 7}, (_, i) => ({
    id: `run-0000-000${i + 1}-abcd`,
    status: i === 6 ? 'running' : 'completed',
    steps: i + 1,
    requests: i + 1,
    created_at: `2026-12-14T10:0${i}:00Z`,
    finished_at: i === 6 ? null : `2026-12-14T10:0${i}:30Z`,
  }));
  state.data = {
    session: state.session,
    metadata: {lifecycle: 'active'},
    configuration: {configured: true, ready: true},
    controls: {},
    active_run_id: runs[6].id,
    inputs: [],
    runs,
    window: {pending_inputs: 0, rounds: 7},
  };

  const view = createWorkspaceView(state, () => {}, null, null, {});
  view.render();

  assert.equal(get('runs-list').children.length, 0);
  assert.equal(get('runs-history').hidden,true);
  assert.equal(get('input-queue').hidden, true);
  assert.equal(get('runs-count').hidden, true);
  assert.equal(get('activity-details').open, false);
  toggleActivity(get);
  assert.equal(get('runs-history').hidden,false);
  assert.equal(get('runs-list').children.length,7);
  assert.equal(get('activity-details').open, true);
  assert.match(get('runs-list').children[0].className, /is-active/);
  const current = get('runs-list').children[0].children[0];
  assert.equal(current.tagName,'DETAILS');
  assert.equal(current.open,false);
  assert.ok(current.textContent.includes(runs[6].id));
  assert.ok(!current.children[0].textContent.includes(runs[6].id));
  current.open=true;

  runs[6].steps++;
  view.render();
  assert.equal(get('runs-list').children[0].children[0].open,true);

  toggleActivity(get);
  assert.equal(get('runs-list').children.length, 0);
  assert.equal(get('runs-history').hidden,true);
  assert.equal(get('activity-details').open, false);

  // Re-expand then switch session (epoch++) -> resets to collapsed.
  toggleActivity(get);
  assert.equal(get('runs-list').children.length, 7);
  get('activity-details').open=false; // The inspector restores the destination session's disclosures.
  state.epoch = 2;
  state.session = {id: 's2', title: 'Another Session', lifecycle: 'active'};
  state.data = {...state.data, session: state.session};
  view.render();
  assert.equal(get('runs-list').children.length, 0);
  assert.equal(get('activity-details').open, false);
  toggleActivity(get);
  assert.equal(get('runs-list').children[0].children[0].open,false);
  state.data={...state.data,active_run_id:null,runs:[],window:{pending_inputs:0,rounds:0}};
  view.render();
  assert.equal(get('runs-history').hidden,true);
  assert.equal(get('runs-empty').hidden,false);
});

test('activity timeline keeps review diagnostics and pending inputs accessible across updates', t => {
  const {get}=installFakeDom(t);
  const state=createState();
  state.authenticated=true;
  state.session={id:'s1',lifecycle:'active'};
  const run={id:'run-review',status:'needs_review',reason:'unknown_effects',steps:31,requests:31,
    created_at:'2026-12-25T12:19:32Z',finished_at:'2026-12-25T12:25:32Z'};
  state.data={session:state.session,metadata:{lifecycle:'active'},configuration:{configured:true,ready:true},
    controls:{},inputs:[],runs:[run],window:{pending_inputs:0,rounds:19}};
  const view=createWorkspaceView(state,()=>{});
  view.render();
  assert.equal(get('runs-list').children.length,0);
  toggleActivity(get);
  const row=get('runs-list').children[0];
  assert.match(row.className,/is-warning/);
  const detail=row.children[0],head=detail.children[0];
  assert.match(head.textContent,/工具结果待确认/);
  assert.match(head.textContent,/6 分 · 31 步 · 31 次请求/);
  assert.doesNotMatch(head.textContent,/unknown_effects|needs_review|run-review/);
  assert.match(detail.textContent,/诊断码：unknown_effects/);
  assert.equal(get('runs-count').textContent,'最近 1 条 · 共 19 条');
  detail.open=true;
  state.data.inputs=[{id:'q',content:'继续',origin:'user'}];
  state.data.window.pending_inputs=1;
  view.render();
  assert.equal(get('input-queue').hidden,false);
  assert.equal(get('queue-count').textContent,'待处理 1');
  assert.match(get('queue-list').textContent,/继续/);
  assert.equal(get('runs-list').children[0].children[0].open,true);
  toggleActivity(get);
  assert.equal(get('input-queue').hidden,false);
  assert.equal(get('runs-history').hidden,true);
});

test('SSH jobs use live activity updates and cannot report a failed job as cancelled', async t => {
  const {get}=installFakeDom(t);
  const state=Object.assign(createState(),{authenticated:true,session:{id:'s1'},epoch:1,
    capabilities:new Set(['job.list','job.wait','job.cancel'])});
  const running={id:'a',session_id:'s1',status:'running',created_at:'2026-12-14T10:00:00Z',
    request:{source:'ssh',summary:'make'}};
  const failed={...running,status:'completed',reason:'nonzero_exit',finished_at:'2026-12-14T10:00:05Z',
    result:{business_success:false,exit_code:7,reaped:true}};
  const rpc={async call(method,params){
    assert.equal(params.session_id,'s1');
    if(method==='job.list')return {jobs:[running]};
    assert.equal(params.job_id,'a');
    if(method==='job.cancel')return {job:failed,cancel_requested:false};
    assert.equal(method,'job.output');
    return {job_id:'a',session_id:'s1',next_seq:1,has_more:false,output_bytes:5,output_truncated:false,
      chunks:params.after_seq?[]:[{seq:1,stream:'stdout',offset:0,data_base64:btoa('error')}]};
  }};
  const view=createJobsView(state,{rpc,onChange:()=>view.render(),onError:assert.fail});
  view.note(running);
  assert.equal(get('jobs-empty').hidden,true);
  assert.match(get('jobs-count').textContent,/1 运行中/);
  const row=get('jobs-list').children[0];
  row.children[3].open=true;
  await view.reconcile();
  assert.match(row.textContent,/合并输出\nerror/);
  assert.doesNotMatch(row.textContent,/标准输出/);
  await view.operate(running,'job.cancel');
  assert.match(get('jobs-status').textContent,/执行失败/);
  assert.match(row.textContent,/执行失败.*退出码 7/);
  assert.doesNotMatch(row.textContent,/nonzero_exit/);
  assert.equal(row.children[2].hidden,true);
  view.note({...running,id:'b'});
  view.note({...running,id:'b',status:'failed',effect:'unknown',reason:'timeout'});
  assert.match(get('jobs-list').textContent,/执行超时/);
  assert.doesNotMatch(get('jobs-count').textContent,/运行中/);
});

test('background jobs prioritize active jobs, fold excess finished jobs, and hide disabled actions on finished cards', async t => {
  const {get} = installFakeDom(t);
  const state = createState();
  state.authenticated = true;
  state.session = {id: 's1'};
  state.epoch = 1;
  state.capabilities = new Set(['job.list', 'job.wait', 'job.cancel']);

  const jobs = [
    {id: 'j1', session_id: 's1', status: 'completed', created_at: '2026-12-14T10:00:00Z', finished_at: '2026-12-14T10:00:05Z', request: {summary: 'echo 1'}, output_bytes: 12},
    {id: 'j2', session_id: 's1', status: 'running', created_at: '2026-12-14T10:01:00Z', request: {summary: 'cargo test'}, output_bytes: 34},
    {id: 'j3', session_id: 's1', status: 'completed', created_at: '2026-12-14T10:02:00Z', finished_at: '2026-12-14T10:02:05Z', request: {summary: 'echo 3'}, output_bytes: 16},
    {id: 'j4', session_id: 's1', status: 'completed', created_at: '2026-12-14T10:03:00Z', finished_at: '2026-12-14T10:03:05Z', request: {summary: 'echo 4'}, output_bytes: 18},
    {id: 'j5', session_id: 's1', status: 'completed', created_at: '2026-12-14T10:04:00Z', finished_at: '2026-12-14T10:04:05Z', request: {summary: 'echo 5'}, output_bytes: 20},
  ];
  const rpc = {
    async call(method, params) {
      if (method === 'job.list') return {jobs};
      if (method === 'job.output') return {session_id: 's1', job_id: params.job_id, next_seq: 0, has_more: false, output_bytes: 0, output_truncated: false, chunks: []};
      throw new Error('unexpected ' + method);
    },
  };
  let rendered = 0;
  const view = createJobsView(state, {rpc, onChange: () => { rendered++; view.render(); }, onError: () => {}});
  view.render();
  assert.equal(get('jobs-empty').hidden,false);
  assert.equal(get('jobs-count').hidden,true);
  assert.equal(get('jobs-refresh-btn').disabled,false);
  await view.reconcile();
  assert.equal(get('jobs-empty').hidden,true);
  assert.equal(get('jobs-count').hidden,false);
  assert.ok(rendered > 0);

  // Active job j2 comes first, followed by newest 2 finished jobs (j5, j4) -> 3 total.
  assert.deepEqual(
    get('jobs-list').children.map(node => node.dataset.jobId),
    ['j2', 'j5', 'j4'],
  );
  assert.equal(get('jobs-list').children.length, JOBS_INITIAL_LIMIT);
  // Active card shows actions, finished card hides permanently disabled actions.
  const activeActions = descendants(get('jobs-list').children[0]).find(n => n.className === 'actions job-actions');
  const finishedActions = descendants(get('jobs-list').children[1]).find(n => n.className === 'actions job-actions');
  assert.equal(activeActions.hidden, false);
  assert.equal(finishedActions.hidden, true);
  // Toggle expands to all 5 and collapses back.
  assert.equal(get('jobs-toggle-btn').hidden, false);
  assert.equal(get('jobs-toggle-btn').textContent, '展开其余 2 项');
  get('jobs-toggle-btn').onclick();
  assert.equal(get('jobs-list').children.length, 5);
  assert.equal(get('jobs-toggle-btn').textContent, '收起');
  get('jobs-toggle-btn').onclick();
  assert.equal(get('jobs-list').children.length, 3);

  // Pure helper: when >3 jobs are all active, none are hidden.
  const fourActive = ['a1', 'a2', 'a3', 'a4'].map((id, i) => ({id, status: 'running', created_at: `2026-12-14T10:0${i}:00Z`}));
  assert.equal(selectVisibleJobs(fourActive, new Set(), false).visible.length, 4);
});

test('personal tasks prioritize active/pending items over older done items and keep buttons outside #task-plan-items', async t => {
  const {doc, get} = installFakeDom(t);
  const state = createState();
  state.authenticated = true;
  state.session = {id: 's1'};
  state.epoch = 1;
  state.capabilities = new Set(['session.plan.get']);

  const items = [
    ...Array.from({length: 6}, (_, i) => ({id: `d${i + 1}`, order_index: i + 1, status: 'done', title: `Done ${i + 1}`})),
    {id: 'ip1', order_index: 7, status: 'in_progress', title: 'Active Work'},
    {id: 'p1', order_index: 8, status: 'pending', title: 'Next Step'},
    {id: 'p2', order_index: 9, status: 'pending', title: 'Later Step'},
  ];
  const rpc = {async call() { return {session_id: 's1', revision: 3, items}; }};
  const view = createTaskPlanView(state, {rpc, document: doc});
  await view.reconcile();

  // Panel defaults to 5 items: keeps ip1 + p1 + p2 + 2 most recent done (d5, d6) in order_index order.
  assert.equal(get('task-plan-items').children.length, TASK_PANEL_INITIAL_LIMIT);
  assert.match(get('task-plan-items').textContent, /Done 5.*Done 6.*Active Work.*Next Step.*Later Step/);
  assert.doesNotMatch(get('task-plan-items').textContent, /Done 1/);
  assert.equal(descendants(get('task-plan-items')).some(n => n.tagName === 'BUTTON'), false);

  assert.equal(get('task-plan-more-btn').hidden, false);
  assert.match(get('task-plan-more-btn').textContent, /展开其余 4 项（共 9 项 · 已完成 6）/);
  get('task-plan-more-btn').onclick();
  assert.equal(get('task-plan-items').children.length, 9);
  assert.equal(get('task-plan-more-btn').textContent, '收起');
  get('task-plan-more-btn').onclick();
  assert.equal(get('task-plan-items').children.length, TASK_PANEL_INITIAL_LIMIT);

  // Composer bar defaults to 6 items and toggles independently.
  assert.equal(get('task-plan-rows').children.length, TASK_BAR_INITIAL_LIMIT);
  assert.equal(get('task-plan-bar-more').hidden, false);
  get('task-plan-bar-more').onclick();
  assert.equal(get('task-plan-rows').children.length, 9);
  assert.equal(get('task-plan-bar-more').textContent, '收起');

  // Pure helper never hides urgent in_progress/blocked items even if > limit.
  const urgent = Array.from({length: 6}, (_, i) => ({status: i % 2 === 0 ? 'in_progress' : 'blocked', id: `u${i}`}));
  assert.equal(selectVisibleTaskRecords(urgent, 5, false).length, 6);
});

test('team subagent roster prioritizes running members, folds excess members, and tucks metadata into details', async t => {
  const {get} = installFakeDom(t);
  const state = createState();
  state.authenticated = true;
  state.session = {id: 's1'};
  state.data = {session: state.session, metadata: {lifecycle: 'active'}, configuration: {ready: true}, controls: {}};
  state.capabilities = new Set([...TEAM_CAPABILITIES, 'team.completion.list', 'team.member.observe']);

  const members = [
    {id: 'lead', name: 'Lead', role: 'leader', status: 'active', revision: 1},
    {id: 'm-stopped-1', name: 'Old Worker 1', role: 'member', status: 'stopped', revision: 1},
    {id: 'm-stopped-2', name: 'Old Worker 2', role: 'member', status: 'stopped', revision: 1},
    {id: 'm-idle', name: 'Idle Worker', role: 'member', status: 'active', revision: 1},
    {id: 'm-run', name: 'Live Runner', role: 'member', status: 'active', revision: 2, context: 'Investigating code'},
    {id: 'm-stopped-3', name: 'Old Worker 3', role: 'member', status: 'stopped', revision: 1},
  ];
  const rpc = {
    async call(method) {
      if (method === 'team.get') {
        return {
          session_id: 's1',
          leader: members[0],
          members,
          activity: {
            members: [{member_id: 'm-run', name: 'Live Runner', state: 'busy', active_run_id: 'run-live'}],
            active_dispatches: [],
            active_runs: [],
            recent_completions: [],
          },
          capabilities: {single_turn: true},
        };
      }
      return [];
    },
  };
  const clock = {setTimeout: () => 1, clearTimeout: () => {}};
  const view = createTeamView(state, {rpc, clock});
  view.syncSession(true);
  await settle();

  const list = get('settings-team-members');
  assert.equal(list.children.length, 4);
  assert.equal(get('settings-team-members-count').textContent, '6');
  assert.equal(get('settings-team-leader').hidden, true);
  // Live Runner is prioritized first, stopped members are folded away.
  assert.match(list.children[0].textContent, /Live Runner/);
  assert.match(list.children[0].className, /is-running/);
  const detail = list.children[0].children[0];
  assert.equal(detail.tagName, 'DETAILS');
  assert.equal(detail.className, 'team-member-meta');
  assert.equal(detail.children[0].tagName, 'SUMMARY');
  assert.match(detail.children[0].textContent, /Live Runner.*忙碌.*Investigating code/);
  detail.open = true;
  view.render();
  assert.equal(list.children[0].children[0].open, true);
  assert.equal(list.children[1].children[0].open, false);

  const toggle = get('settings-team-members-toggle');
  assert.equal(toggle.hidden, false);
  assert.match(toggle.textContent, /展开其余 2 名成员（共 6 名）/);
  toggle.onclick();
  assert.equal(list.children.length, 6);
  assert.equal(toggle.textContent, '收起');
  toggle.onclick();
  assert.equal(list.children.length, 4);
});

test('session tab keeps title and export visible around collapsed rows', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const title = html.indexOf('<details id="management-panel">');
  const group = html.indexOf('<section id="model-panel" class="inspector-rows">');
  const end = html.indexOf('</section>', group);
  assert.ok(title >= 0 && title < group && end < html.indexOf('<details id="export-panel">'));
  const rows = [...html.slice(group, end).matchAll(/<details id="([^"]+)"(?: hidden)?><summary><svg class="ui-icon"/g)];
  assert.deepEqual(rows.map(m => m[1]), ['model-diagnostics', 'session-prompt-details', 'project-instructions', 'session-identity', 'session-disk-usage', 'session-lifecycle-actions']);
});

test('static index.html and styles.css wire all collapsible list toggles without hardcoded hex', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const styles = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.doesNotMatch(html,/id="runs-toggle-btn"/);
  const group=html.split('<div class="overview-tools inspector-rows">')[1];
  const rows=[...group.matchAll(/<details id="([^"]+)" data-tab-collapsible="true"[^>]*><summary[^>]*><svg class="ui-icon"/g)];
  assert.deepEqual(rows.map(m=>m[1]),['usage-compaction-history','usage-details','activity-details','approvals-panel','task-panel','jobs-section','session-team-panel','blackboard-panel']);
  assert.doesNotMatch(styles,/#activity-details[^{}]*> summary\s*\{\s*display:none/);
  assert.match(html,/<div id="runs-history" hidden>[^]*?id="runs-list"[^]*?<\/details>[^]*?<details id="jobs-section"/);
  for (const id of ["jobs-section","task-panel","session-team-panel","blackboard-panel"]) {
    assert.ok(html.includes(`<details id="${id}" data-tab-collapsible="true" hidden><summary>`));
  }
  for (const id of [
    'jobs-toggle-btn',
    'task-plan-more-btn',
    'task-plan-bar-more',
    'settings-team-members-toggle',
    'team-observer-runs-toggle',
    'team-observer-tools-toggle',
  ]) {
    assert.match(html, new RegExp(`id="${id}"`));
  }
  assert.doesNotMatch(html, /停止成员只影响该成员，不影响主会话/);
  assert.match(styles, /:root\[data-style="material-design"\] button\.list-fold-toggle/);
  assert.doesNotMatch(styles, /#[0-9a-fA-F]{3,8}\b/);
});

test('subagent observer folds >3 runs and >4 tools and resets on member switch', async t => {
  const {get} = installFakeDom(t);
  const dialog = get('team-member-observer');
  dialog.showModal = () => { dialog.open = true; };
  dialog.close = () => { dialog.open = false; };
  const state = createState();
  state.authenticated = true;
  state.session = {id: 's1'};
  state.data = {session: state.session, metadata: {lifecycle: 'active'}, configuration: {ready: true}, controls: {}};
  state.capabilities = new Set([...TEAM_CAPABILITIES, 'team.completion.list', 'team.member.observe']);

  const members = [
    {id: 'a', name: 'Worker A', role: 'member', status: 'active', revision: 1},
    {id: 'b', name: 'Worker B', role: 'member', status: 'active', revision: 1},
  ];
  const makeObserveDto = memberId => ({
    session_id: 's1',
    member: {id: memberId, name: memberId === 'a' ? 'Worker A' : 'Worker B', status: 'active'},
    history: {messages: [], before_message_id: null},
    runs: Array.from({length: 5}, (_, i) => ({
      run_id: `${memberId}-run-${i + 1}`,
      status: i === 0 ? 'running' : 'completed',
      steps: i + 1,
      requests: i + 1,
      tool_calls: 1,
      active_ms: 100,
    })),
    tools: Array.from({length: 6}, (_, i) => ({
      run_id: `${memberId}-run-1`,
      name: `tool.${i + 1}`,
      status: 'completed',
    })),
  });
  const rpc = {
    async call(method, params) {
      if (method === 'team.get') {
        return {
          session_id: 's1',
          members,
          activity: {members: [], active_dispatches: [], active_runs: [], recent_completions: []},
          capabilities: {single_turn: true},
        };
      }
      if (method === 'team.member.observe') return makeObserveDto(params.member_id);
      return [];
    },
  };
  const clock = {setTimeout: () => 1, clearTimeout: () => {}};
  const view = createTeamView(state, {rpc, clock});
  view.syncSession(true);
  await settle();
  const obsBtn = descendants(get('settings-team-members')).find(n => n.className === 'team-member-observe' && n.dataset.memberId === 'a');
  assert.ok(obsBtn);
  obsBtn.onclick();
  await settle();
  await settle();

  assert.equal(get('team-observer-runs').children.length, 3);
  assert.equal(get('team-observer-runs-count').textContent, '5');
  assert.equal(get('team-observer-runs-toggle').hidden, false);
  assert.match(get('team-observer-runs-toggle').textContent, /展开其余 2 条（共 5 条）/);
  get('team-observer-runs-toggle').onclick();
  assert.equal(get('team-observer-runs').children.length, 5);
  assert.equal(get('team-observer-runs-toggle').textContent, '收起');

  assert.equal(get('team-observer-tools').children.length, 4);
  assert.equal(get('team-observer-tools-count').textContent, '6');
  assert.equal(get('team-observer-tools-toggle').hidden, false);
  get('team-observer-tools-toggle').onclick();
  assert.equal(get('team-observer-tools').children.length, 6);
  assert.equal(get('team-observer-tools-toggle').textContent, '收起');
});

test('operation spinner uses crisp geometric vector mask with aspect-ratio 1/1 and zero hex', () => {
  const styles = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(styles, /\.chat-status-icon\.operation-spinner\{[\s\S]*?width:14px;[\s\S]*?height:14px;[\s\S]*?aspect-ratio:1\/1;[\s\S]*?stroke-linecap='round'/);
  assert.match(styles, /\.workbench-running-spinner\.operation-spinner\{[\s\S]*?width:12px;[\s\S]*?height:12px/);
  assert.doesNotMatch(styles, /#[0-9a-fA-F]{3,8}\b/);
});

test('subagent session renders main-chat bubbles, rich assistant Markdown, copy buttons, and collapsed diagnostics drawers', async t => {
  const {get} = installFakeDom(t);
  const dialog = get('team-member-observer');
  dialog.showModal = () => { dialog.open = true; };
  dialog.close = () => { dialog.open = false; };
  const state = createState();
  state.authenticated = true;
  state.session = {id: 's1'};
  state.data = {session: state.session, metadata: {lifecycle: 'active'}, configuration: {ready: true}, controls: {}};
  state.capabilities = new Set([...TEAM_CAPABILITIES, 'team.completion.list', 'team.member.observe']);

  const members = [{id: 'a', name: 'Code Reviewer', role: 'member', status: 'active', revision: 1}];
  const rpc = {
    async call(method) {
      if (method === 'team.get') {
        return {
          session_id: 's1',
          members,
          activity: {members: [], active_dispatches: [], active_runs: [], recent_completions: []},
          capabilities: {single_turn: true},
        };
      }
      if (method === 'team.member.observe') {
        return {
          session_id: 's1',
          member: {id: 'a', name: 'Code Reviewer', status: 'active'},
          history: {
            messages: [
              {id: 'm1', role: 'user', content: '请审查 auth 模块', truncated: false, created_at: '2026-12-14T10:00:00Z'},
              {id: 'm2', role: 'assistant', content: '## 结论\n\n- **通过**\n\n```js\nconst ok = true;\n```', truncated: false, created_at: '2026-12-14T10:01:00Z'},
            ],
            before_message_id: null,
          },
          runs: [],
          tools: [],
        };
      }
      return [];
    },
  };
  const clock = {setTimeout: () => 1, clearTimeout: () => {}};
  const view = createTeamView(state, {rpc, clock});
  view.syncSession(true);
  await settle();
  const obsBtn = descendants(get('settings-team-members')).find(n => n.className === 'team-member-observe');
  obsBtn.onclick();
  await settle();
  await settle();

  const items = get('team-observer-history').children;
  assert.equal(items.length, 2);
  assert.match(items[0].className, /\bmsg-row\b.*\bmsg-user\b/);
  assert.match(items[1].className, /\bmsg-row\b.*\bmsg-assistant\b/);
  // Assistant message renders rich Markdown (heading + strong + code block) and copy button.
  const assistantNodes = descendants(items[1]);
  assert.ok(assistantNodes.some(n => n.tagName === 'H5' && n.textContent === '结论'));
  assert.ok(assistantNodes.some(n => n.tagName === 'STRONG' && n.textContent === '通过'));
  assert.ok(assistantNodes.some(n => n.tagName === 'PRE'));
  assert.ok(assistantNodes.some(n => n.className === 'msg-copy-btn'));
  // User/lead message also gets copy button.
  assert.ok(descendants(items[0]).some(n => n.className === 'msg-copy-btn'));

  // Diagnostics drawers exist in index.html and default collapsed.
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  assert.match(html, /<details id="team-observer-runs-drawer" class="team-observer-drawer">/);
  assert.match(html, /<details id="team-observer-tools-drawer" class="team-observer-drawer">/);
  assert.match(html, /class="composer team-observer-readonly-bar"/);
});
