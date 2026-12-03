import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants,doc} from './fake-dom.mjs';
import {createState,TEAM_CAPABILITIES} from '../../static/state.mjs';
import {createTeamView,TEAM_MESSAGE_WAKE_CAPABILITY,teamMessageWakeStatus,teamMessageWakeSupported} from '../../static/views/team.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {formatLocalTime} from '../../static/time.mjs';

const WAKE = TEAM_MESSAGE_WAKE_CAPABILITY;
const LEADER = {id:'leader', team_id:'team-1', name:'Lead', role:'leader', status:'active', context:'', revision:1};
const MEMBER = {id:'member', team_id:'team-1', name:'Worker', role:'member', status:'active', context:'', revision:1};

function fixture(t, messages) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) nodes.set(id, new Node('div'));
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{...doc, getElementById:node}});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument); else delete globalThis.document;
  });
  const state = createState();
  state.authenticated = true;
  state.session = {id:'session-1'};
  state.capabilities = new Set([...TEAM_CAPABILITIES, WAKE]);
  const calls = [];
  const rpc = {async call(method) {
    calls.push(method);
    if (method === 'team.get') return {
      session_id:state.session.id, team:{id:'team-1', name:'Team'}, leader:LEADER,
      members:[LEADER, MEMBER], tasks:[], board:{entries:[],locks:[]},
      capabilities:{single_turn:true, tools:false, auto_dispatch:false,
        await:false, auto_wake:false, message_wake:true},
    };
    if (method === 'team.message.list') return messages.map(item => ({...item}));
    throw new Error('unexpected ' + method);
  }};
  return {view:createTeamView(state, {rpc}), node, calls, state};
}

test('message wake capability is dual-gated and independent of the base team capabilities', () => {
  assert.equal(TEAM_CAPABILITIES.includes(WAKE), false);
  const state = {capabilities:new Set([...TEAM_CAPABILITIES, WAKE])};
  const old = {capabilities:new Set(TEAM_CAPABILITIES)};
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
  const f = fixture(t, [
    {id:'m1', content:'<img src=x onerror=alert(1)>', sender_member_id:'member',
      recipient_member_id:'leader', role:'assistant', status:'delivered', created_at:'now'},
    {id:'m2', content:'external', sender_member_id:'member', recipient_member_id:null,
      role:'assistant', status:'delivered', created_at:'now'},
  ]);
  assert.equal(await f.view.load(), true);
  const cards = [...f.node('settings-team-messages').children];
  assert.equal(cards[1].getAttribute('data-message-direction'), 'leader-directed');
  assert.match(cards[1].textContent, /发给负责人/);
  assert.match(cards[1].textContent, /已收（不代表已处理）/);
  assert.doesNotMatch(cards[1].textContent, /已注入|消费步骤|成员运行/);
  assert.match(cards[0].textContent, /团队\/外部（不唤醒）/);
  assert.equal(descendants(f.node('settings-team-messages')).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);
});

test('wake-capable team loads and refreshes the message list without writes', async t => {
  const messages = [];
  const f = fixture(t, messages);
  assert.equal(await f.view.load(), true);
  assert.equal(teamMessageWakeSupported(f.state, f.view.data()), true);
  const reads = ['team.get','team.message.list'];
  assert.deepEqual(f.calls, reads);
  const list = f.node('settings-team-messages');
  assert.match(list.textContent, /暂无团队消息/);
  messages.push({id:'m3', content:'Final meeting notes', sender_member_id:'member', recipient_member_id:'leader',
    role:'assistant', status:'delivered', created_at:'now'});
  assert.equal(await f.view.refresh(), true);
  assert.deepEqual(f.calls, [...reads, ...reads]);
  assert.ok(list.textContent.includes('Final meeting notes'));
  assert.doesNotMatch(list.textContent, /暂无团队消息/);
});

test('worker-directed receipts show only evidence returned by the server', async t => {
  const injected_at = '2026-11-28T12:34:56Z';
  const consumed_by = '02309bf4-37e4-4a61-b630-28df7ce34373';
  const run_id = '759b8083-8515-40ed-a2ab-3643134ef2e4';
  const base = {recipient_member_id:'member', status:'delivered', role:'assistant', content:'note'};
  const f = fixture(t, [{...base, sender_member_id:null},
    {...base, sender_member_id:'leader', injected_at, consumed_by, run_id}]);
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
