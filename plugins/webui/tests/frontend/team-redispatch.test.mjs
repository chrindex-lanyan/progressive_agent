import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState,TEAM_CAPABILITIES} from '../../static/state.mjs';
import {createTeamView,TEAM_TASK_REDISPATCH_CAPABILITY,taskRedispatchSupported} from '../../static/views/team.mjs';

const REDISPATCH = TEAM_TASK_REDISPATCH_CAPABILITY;
const BASE_CAPS = [...TEAM_CAPABILITIES];

function task(id, status, overrides = {}) {
  return {id, subject:'Task ' + id, description:'description ' + id, status, priority:0,
    revision:2, blocked_by:[], write_scopes:[], ...overrides};
}

function fixture(t, {tasks = [task('task-blocked','blocked')], caps = BASE_CAPS, save = null, claim = null, queueStealing = false} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id), activeElement: null,
  }});
  let confirmed = true, confirmText = '';
  globalThis.confirm = text => { confirmText = String(text ?? ''); return confirmed; };
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm); else delete globalThis.confirm;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set(caps);
  let currentTasks = tasks.map(item => ({...item}));
  const saved = [], statuses = [], calls = [];
  const data = () => ({
    session_id:'session-1', team:{id:'team-1'}, leader:{id:'leader-1', name:'Lead', role:'leader', status:'active'},
    members:[{id:'m1', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1}],
    tasks:currentTasks.map(item => ({...item})), board:{entries:[], locks:[]}, plan:{session_id:'session-1', revision:1, items:[]},
    capabilities:{single_turn:true, tools:false, auto_dispatch:false, queue_stealing:queueStealing, await:false, auto_wake:false},
  });
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'team.get') return data();
    if (method === 'team.message.list') return [];
    if (method === 'team.task.claim_next' && claim) return claim(params, calls);
    if (method === 'team.task.save') {
      saved.push(params);
      if (save) return save(params, calls);
      const next = {...params.task};
      if (next.id) {
        currentTasks = currentTasks.map(item => item.id === next.id
          ? {...item, ...next, revision:item.revision + 1} : item);
        return currentTasks.find(item => item.id === next.id);
      }
      const created = {...next, id:'task-new', revision:1};
      currentTasks = [...currentTasks, created];
      return created;
    }
    throw new Error('unexpected ' + method);
  }};
  const view = createTeamView(state, {rpc, onStatus:(value, kind) => {
    statuses.push({value, kind});
    node('settings-team-status').textContent = value;
  }});
  return {state, rpc, calls, saved, statuses, view, node,
    setConfirm:value => { confirmed = value; }, get confirmText() { return confirmText; },
    tasks:() => currentTasks};
}

async function settle() { for (let i = 0; i < 80; i++) await new Promise(resolve => setTimeout(resolve, 0)); }
async function until(predicate, label = 'condition') {
  for (let i = 0; i < 100; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 0)); }
  assert.fail('timed out waiting for ' + label);
}
function editButton(f, subject = null) {
  return descendants(f.node('settings-team-tasks'))
    .find(node => node.tagName === 'BUTTON' && node.textContent === '编辑任务'
      && (subject === null || node.parentNode?.parentNode?.textContent?.includes(subject)));
}

test('team.task.redispatch is independent of the base team capabilities', () => {
  assert.equal(TEAM_CAPABILITIES.includes(REDISPATCH), false);
  const supported = {capabilities:new Set([...BASE_CAPS, REDISPATCH])};
  const old = {capabilities:new Set(BASE_CAPS)};
  assert.equal(taskRedispatchSupported(supported), true);
  assert.equal(taskRedispatchSupported(old), false);
});
