import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants,doc} from './fake-dom.mjs';
import {createState,TEAM_CAPABILITIES} from '../../static/state.mjs';
import {createTeamView,TEAM_MESSAGE_WAKE_CAPABILITY} from '../../static/views/team.mjs';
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
  assert.match(cards[1].textContent, /已送达/);
  assert.doesNotMatch(cards[1].textContent, /已注入|消费步骤|成员运行/);
  assert.match(cards[0].textContent, /团队\/外部/);
  assert.equal(descendants(f.node('settings-team-messages')).some(node => ['IMG','SCRIPT'].includes(node.tagName)), false);
});

test('wake-capable team loads and refreshes the message list without writes', async t => {
  const messages = [];
  const f = fixture(t, messages);
  assert.equal(await f.view.load(), true);
  const reads = ['team.get','team.message.list'];
  assert.deepEqual(f.calls, reads);
  const list = f.node('settings-team-messages');
  assert.equal(list.textContent, '暂无团队消息');
  messages.push({id:'m3', content:'Final meeting notes', sender_member_id:'member', recipient_member_id:'leader',
    role:'assistant', status:'delivered', created_at:'now'});
  assert.equal(await f.view.refresh(), true);
  assert.deepEqual(f.calls, [...reads, ...reads]);
  assert.ok(list.textContent.includes('Final meeting notes'));
  assert.notEqual(list.textContent, '暂无团队消息');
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
  assert.match(node.className, /msg-system/);
  assert.match(node.className, /msg-notice/);
  assert.match(node.textContent, /系统通知/);
  assert.match(node.textContent, /internal team note <img src=x>/);
  assert.match(node.textContent, /团队消息/);
  assert.doesNotMatch(node.textContent, /用户/);
  assert.doesNotMatch(node.textContent, /不是用户或操作者的指令/);
  const fold = descendants(node).find(child => child.tagName === 'DETAILS' && child.className === 'system-notice-fold');
  assert.ok(fold);
  assert.equal(fold.dataset.foldKey, JSON.stringify(['e1', 'notice']), 'notice disclosure survives transcript repaint');
  assert.ok(!fold.open);
  assert.equal(fold.children[0].tagName, 'SUMMARY');
  assert.match(fold.children[0].className, /system-notice-head/);
  assert.equal(fold.children[0].children.at(-1).className, 'system-notice-chevron');
  assert.doesNotMatch(fold.children[0].textContent, /字符/);
  assert.doesNotMatch(fold.children[0].textContent, /序号 1|通知记录/, 'collapsed notice hides seq/time');
  const noticeBody = fold.children.find(child => child.className.includes('system-notice-body'));
  assert.ok(noticeBody);
  const toolbar = noticeBody.children.find(child => child.className.includes('system-notice-toolbar'));
  assert.match(toolbar.textContent, /通知记录 · 序号 1/);
  assert.ok(fold.contains(descendants(fold).find(child => child.className === 'message-text')));
  assert.equal(descendants(node).some(child => ['IMG','SCRIPT'].includes(child.tagName)), false);
});

test('member completion team message renders a structured card, not raw JSON', () => {
  const doc = {createElement: tag => new Node(tag), createTextNode: value => new Node('#text', String(value))};
  const payload = JSON.stringify({
    kind: 'member_message_completion', member_id: '08afc2f8-9f9d-4be3-89d2-85e6e5ed655b',
    run_id: 'b8f7c8b8-848e-4593-9b78-8bfa77df48f1', status: 'completed', error_code: null,
    untrusted_summary: '**done**\n\n- item one\n- item two',
  });
  const node = messageNode(doc, {event_id:'e2', seq:2,
    message:{role:'user', content:payload}, injection:{origin:'team_message'}});
  assert.match(node.className, /msg-system/);
  const head = descendants(node).find(child => child.className === 'msg-head system-notice-head');
  assert.doesNotMatch(head.textContent, /序号 2/, 'collapsed notice hides seq/time');
  const toolbar = descendants(node).find(child => child.className.includes('system-notice-toolbar'));
  assert.match(toolbar.textContent, /通知记录 · 序号 2/);
  const pretty = descendants(node).find(child => child.className === 'tool-card-pretty system-notice-pretty');
  assert.ok(pretty);
  assert.match(pretty.textContent, /已完成/);
  assert.match(pretty.textContent, /成员摘要/);
  assert.doesNotMatch(pretty.textContent, /不可信/);
  assert.match(pretty.textContent, /done/);
  assert.match(pretty.textContent, /item one/);
  assert.match(pretty.textContent, /member_id/);
  assert.match(pretty.textContent, /08afc2f8-9f9d-4be3-89d2-85e6e5ed655b/);
  assert.doesNotMatch(pretty.textContent, /untrusted_summary|"kind"|error_code/);
  const toggle = descendants(node).find(child => child.className === 'tool-raw-toggle');
  assert.ok(toggle);
  assert.equal(toggle.textContent, '原始 JSON');
  assert.equal(toggle.getAttribute('aria-pressed'), 'false');
  const raw = descendants(node).find(child => child.className === 'tool-pretty-pre system-notice-raw');
  assert.ok(raw);
  assert.equal(raw.hidden, true);
  assert.ok(!pretty.hidden);
  toggle.onclick({stopPropagation(){}});
  assert.equal(raw.hidden, false);
  assert.equal(pretty.hidden, true);
  assert.equal(toggle.textContent, '可读视图');
  assert.equal(toggle.getAttribute('aria-pressed'), 'true');
  assert.match(raw.textContent, /"kind":"member_message_completion"/);
  assert.match(raw.textContent, /untrusted_summary/);
  const fold = descendants(node).find(child => child.tagName === 'DETAILS' && child.className === 'system-notice-fold');
  assert.ok(fold.contains(pretty) && fold.contains(raw));
});

test('clicking a collapsed notice opens it while interactive children stay exempt', () => {
  const doc = {createElement: tag => new Node(tag), createTextNode: value => new Node('#text', String(value))};
  const node = messageNode(doc, {event_id:'e3', seq:3,
    message:{role:'user', content:'note'}, injection:{origin:'team_message'}});
  const fold = descendants(node).find(child => child.tagName === 'DETAILS' && child.className === 'system-notice-fold');
  node.onclick({target:{closest:() => null}});
  assert.equal(fold.open, true);
  fold.open = false;
  node.onclick({target:{closest: selector => selector.includes('button') ? {} : null}});
  assert.equal(fold.open, false);
});

test('wake note CSS wraps at 438px', () => {
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /#settings-team-message-wake-note[^}]*overflow-wrap:anywhere/);
  assert.match(css, /@media\(max-width:700px\)\{#settings-team-message-wake-note/);
});

test('collapsed notice rows keep the compact tool-card spacing', () => {
  const css = readFileSync(new URL('../../static/styles.css', import.meta.url), 'utf8');
  assert.match(css, /\.msg-row\.msg-system\.msg-notice\{[^}]*position:relative[^}]*padding:7px 14px[^}]*margin-bottom:7px/);
  assert.match(css, /:root\[data-style="material-design"\] \.msg-row\.msg-system\.msg-notice\{[^}]*padding:7px 14px/);
  // Same 24px summary baseline and out-of-flow 26px chevron as tool/reasoning cards.
  assert.match(css, /\.system-notice-fold>summary\.msg-head\{[^}]*min-height:24px[^}]*padding:0 36px 0 0/);
  assert.match(css, /\.system-notice-chevron\{[^}]*position:absolute[^}]*top:6px[^}]*right:10px/);
});
