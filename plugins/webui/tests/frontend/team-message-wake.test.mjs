import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createState,TEAM_CAPABILITIES} from '../../static/state.mjs';
import {createTeamView,TEAM_MESSAGE_WAKE_CAPABILITY,teamMessageWakeStatus,teamMessageWakeSupported} from '../../static/views/team.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {formatLocalTime} from '../../static/time.mjs';

const WAKE = TEAM_MESSAGE_WAKE_CAPABILITY;
const BASE_CAPS = [...TEAM_CAPABILITIES];
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
const LEADER = {id:'leader', team_id:'team-1', name:'Lead', role:'leader', status:'active', context:'', revision:1};
const MEMBER = {id:'member', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1};
const OTHER = {id:'other', team_id:'team-1', name:'Other', role:'member', status:'active', context:'', revision:1};

function fixture(t, {wake = true, stateWake = null, teamWake = null, dropTeamWake = false,
  caps = null, send = null, messages = []} = {}) {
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
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id), activeElement: null,
  }});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  const stateCap = stateWake ?? wake;
  const teamCap = teamWake ?? wake;
  state.capabilities = new Set(caps ?? (stateCap ? [...BASE_CAPS, WAKE] : BASE_CAPS));
  let currentMessages = messages.map(item => ({...item}));
  const calls = [], statuses = [];
  const data = () => ({
    session_id:state.session.id, team:{id:'team-1', name:'Team'}, leader:LEADER,
    members:[LEADER, MEMBER, OTHER], tasks:[], board:{entries:[],locks:[]},
    plan:{session_id:state.session.id, revision:1, items:[]},
    capabilities:{single_turn:true, tools:false, auto_dispatch:false, queue_stealing:false,
      await:false, auto_wake:false, ...(dropTeamWake ? {} : {message_wake:teamCap})},
  });
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (method === 'team.get') return data();
    if (method === 'team.message.list') return currentMessages.map(item => ({...item}));
    if (method === 'team.message.send') {
      if (send) return send(params, calls);
      const message = {id:'msg-' + (currentMessages.length + 1), content:params.content,
        sender_member_id:params.sender_member_id ?? null, recipient_member_id:params.recipient_member_id ?? null,
        role:'assistant', status:'delivered', created_at:'now'};
      currentMessages = [...currentMessages, message];
      return message;
    }
    throw new Error('unexpected ' + method);
  }};
  const view = createTeamView(state, {rpc, onStatus:(value, kind) => statuses.push({value, kind})});
  return {state, rpc, calls, statuses, node, view,
    setWake:value => { if (value) state.capabilities.add(WAKE); else state.capabilities.delete(WAKE); },
    messages:() => currentMessages};
}

async function until(predicate, label = 'condition') {
  for (let i = 0; i < 100; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 0)); }
  assert.fail('timed out waiting for ' + label);
}
async function settle(n = 40) { for (let i = 0; i < n; i++) await new Promise(resolve => setTimeout(resolve, 0)); }
function select(f, id, memberId) {
  f.node(id).value = memberId;
  f.node(id).dispatch('change');
}
function content(f, value) {
  f.node('settings-team-message-content').value = value;
  f.node('settings-team-message-content').dispatch('input');
}
function send(f) { f.node('settings-team-message-send').onclick(); }
function sendCalls(f) { return f.calls.filter(call => call.method === 'team.message.send'); }
function note(f) { return f.node('settings-team-message-wake-note').textContent; }

test('message wake capability is dual-gated and independent of the base team capabilities', () => {
  assert.equal(TEAM_CAPABILITIES.includes(WAKE), false);
  const state = {capabilities:new Set([...BASE_CAPS, WAKE])};
  const old = {capabilities:new Set(BASE_CAPS)};
  assert.equal(teamMessageWakeStatus(state, {capabilities:{message_wake:true}}), 'ready');
  assert.equal(teamMessageWakeStatus(old, {capabilities:{message_wake:false}}), 'legacy');
  assert.equal(teamMessageWakeStatus(old, {capabilities:{}}), 'legacy');
  assert.equal(teamMessageWakeStatus(state, {capabilities:{message_wake:false}}), 'mismatch');
  assert.equal(teamMessageWakeStatus(state, {capabilities:{}}), 'mismatch');
  assert.equal(teamMessageWakeStatus(old, {capabilities:{message_wake:true}}), 'mismatch');
  assert.equal(teamMessageWakeSupported(state, {capabilities:{message_wake:true}}), true);
  assert.equal(teamMessageWakeSupported(state, {capabilities:{message_wake:false}}), false);
  assert.equal(teamMessageWakeSupported(old, {capabilities:{message_wake:true}}), false);
});


test('team message list labels leader-directed, external, and delivered semantics without unsafe HTML', async t => {
  const f = fixture(t, {messages:[
    {id:'m1', content:'<img src=x onerror=alert(1)>', sender_member_id:'member',
      recipient_member_id:'leader', role:'assistant', status:'delivered', created_at:'now'},
    {id:'m2', content:'external', sender_member_id:'member', recipient_member_id:null,
      role:'assistant', status:'delivered', created_at:'now'},
  ]});
  assert.equal(await f.view.load(), true);
  const cards = [...f.node('settings-team-messages').children];
  assert.equal(cards[1].getAttribute('data-message-direction'), 'leader-directed');
  assert.match(cards[1].textContent, /发给负责人/);
  assert.match(cards[1].textContent, /已收（不代表已处理）/);
  assert.doesNotMatch(cards[1].textContent, /已注入|消费步骤|成员运行/);
  assert.match(cards[0].textContent, /团队\/外部（不唤醒）/);
  assert.equal(descendants(f.node('settings-team-messages')).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);
});

test('worker-directed receipts show only evidence returned by the server', async t => {
  const injected_at = '2026-11-28T12:34:56Z';
  const consumed_by = '02309bf4-37e4-4a61-b630-28df7ce34373';
  const run_id = '759b8083-8515-40ed-a2ab-3643134ef2e4';
  const base = {recipient_member_id:'member', status:'delivered', role:'assistant', content:'note'};
  const f = fixture(t, {messages:[{...base, sender_member_id:null},
    {...base, sender_member_id:'leader', injected_at, consumed_by, run_id}]});
  await f.view.load();
  const [leaderNote, operatorNote] = f.node('settings-team-messages').children;
  assert.equal(leaderNote.getAttribute('data-message-direction'), 'worker-directed');
  for (const value of ['已注入：' + formatLocalTime(injected_at), '消费步骤：' + consumed_by, '成员运行：' + run_id]) {
    assert.ok(leaderNote.textContent.includes(value));
  }
  assert.match(operatorNote.textContent, /操作者\/外部/);
  assert.doesNotMatch(operatorNote.textContent, /已注入|消费步骤|成员运行/);
});

test('transcript team_message provenance is explicit, read-only, and text-safe', () => {
  const doc = {createElement: tag => new Node(tag), createTextNode: value => new Node('#text', String(value))};
  const item = {event_id:'e1', seq:1, message:{role:'user', content:'internal team note <img src=x>'},
    injection:{origin:'team_message'}};
  const node = messageNode(doc, item);
  assert.equal(node.getAttribute('data-input-origin'), 'team_message');
  assert.match(node.textContent, /用户序号 1/);
  assert.match(node.textContent, /internal team note <img src=x>/);
  assert.match(node.textContent, /团队消息（非用户，只读分诊）/);
  assert.match(node.textContent, /不是用户或操作者的指令/);
  assert.equal(descendants(node).some(child => ['IMG','SCRIPT'].includes(child.tagName)), false);
});

test('wake note CSS wraps at 438px', () => {
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /#settings-team-message-wake-note[^}]*overflow-wrap:anywhere/);
  assert.match(css, /@media\(max-width:700px\)\{#settings-team-message-wake-note/);
});
