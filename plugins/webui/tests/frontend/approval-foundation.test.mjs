import test from 'node:test';
import assert from 'node:assert/strict';
import {createState, approvalScope} from '../../static/state.mjs';
import {createReviewsView} from '../../static/views/reviews.mjs';
import {createActions} from '../../static/actions.mjs';
import {Node, descendants} from './fake-dom.mjs';

function match(node, selector) {
  if (selector.startsWith('.')) return node.className.split(/\s+/).includes(selector.slice(1));
  if (selector.startsWith('[')) {
    const m = /^\[([^=\]]+)(?:="([^"]*)")?\]$/.exec(selector);
    if (!m) return false;
    return m[2] === undefined ? Object.hasOwn(node.attributes, m[1]) : node.getAttribute(m[1]) === m[2];
  }
  return node.tagName === selector.toUpperCase();
}

function makeFixture(t, callbacks = {}) {
  const nodes = new Map();
  let activeElement = null;
  class ReviewNode extends Node {
    get nextElementSibling() {
      const siblings = this.parentNode?.children;
      return siblings?.[siblings.indexOf(this) + 1] ?? null;
    }
    insertBefore(node, before) {
      if (typeof node === 'string') node = new ReviewNode('#text', node);
      node.remove();
      const index = before === null ? this.childNodes.length : this.childNodes.indexOf(before);
      assert.notEqual(index, -1);
      this.childNodes.splice(index, 0, node);
      node.parentNode = this;
    }
    append(...items) { for (const item of items) this.insertBefore(item, null); }
    remove() {
      if (!this.parentNode) return;
      if (this.contains(activeElement)) activeElement = null;
      const siblings = this.parentNode.childNodes;
      siblings.splice(siblings.indexOf(this), 1);
      this.parentNode = null;
    }
    replaceChildren(...items) {
      for (const child of [...this.childNodes]) child.remove();
      this.append(...items);
    }
    focus() { activeElement = this; }
  }
  const withSelectors = created => {
    const select = selector => descendants(created).slice(1).filter(item => match(item, selector));
    created.querySelectorAll = select;
    created.querySelector = selector => select(selector)[0] ?? null;
    return created;
  };
  const node = id => {
    if (!nodes.has(id)) {
      const created = withSelectors(new ReviewNode('div'));
      Object.assign(created, {value: '', disabled: false, hidden: false, checked: false});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {
    configurable: true,
    value: {
      createElement: tag => withSelectors(new ReviewNode(tag)),
      createTextNode: value => new ReviewNode('#text', String(value)),
      getElementById: id => node(id),
      get activeElement() { return activeElement; },
    },
  });
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
  });

  const state = createState();
  state.authenticated = true;
  state.session = {id: 'session-1'};
  state.capabilities = new Set(['approval.decide', 'approval.inspect', 'approval.window', 'approval.session_grant']);
  state.data = {
    session: {id: 'session-1'},
    metadata: {lifecycle: 'active'},
    configuration: {configured: true, ready: true},
    controls: {},
    active_run_id: null,
    pending_approval_id: 'approval-1',
  };
  state.busy = new Set();
  state.approvals = [{
    id: 'approval-1',
    status: 'pending',
    source: 'human',
    call_id: 'call-1',
    created_at: '2026-12-14T00:00:00Z',
    request: {
      tool: 'plugin_demo_writer__save',
      risk: 'ask',
      phase: 'human',
      fallback_reason: 'plugin_write_policy',
      risk_reasons: ['plugin_write_requires_approval', 'plugin_without_os_sandbox'],
      tool_source: {kind: 'plugin', id: 'demo-writer', location: 'external'},
      deadline_utc: '2099-01-01T00:00:00Z',
    },
  }];
  const decisions = [];
  const view = createReviewsView(state, {
    decide: (id, approved, reason, options) => decisions.push({id, approved, reason, options}),
    ...callbacks,
  });
  return {state, view, decisions, node};
}

test('external plugin approval renders source, no-sandbox warning, JSON args, and no session-remember button', async t => {
  const f = makeFixture(t, {
    inspectApproval: async id => ({
      session_id: 'session-1',
      approval_id: id,
      can_allow: true,
      can_remember_session: false,
      display: {
        tool_source: {kind: 'plugin', id: 'demo-writer', location: 'external'},
        execution_boundary: 'host_plugin_no_os_sandbox',
        external_tool: {kind: 'plugin', source_id: 'demo-writer', tool_name: 'save', read_only: false},
        arguments: {path: 'notes/out.md', overwrite: true},
      },
    }),
  });
  f.view();
  for (let i = 0; i < 4; i++) await Promise.resolve();
  const row = f.node('pending-approval-list').childNodes[0];
  const text = descendants(row).map(n => n.textContent).join(' ');
  assert.match(text, /工具来源：插件 · demo-writer/);
  assert.match(text, /执行边界：宿主机插件执行（无操作系统隔离）/);
  assert.match(text, /插件工具：demo-writer · save/);
  assert.match(text, /声明性质：写入 \/ 外部副作用/);
  assert.match(text, /外部插件写入要求人工审批/);
  const pre = row.querySelector('.approval-command');
  assert.ok(pre);
  assert.match(pre.textContent, /"overwrite": true/);
  const decisionBtns = row.querySelectorAll('button').filter(b => b.dataset.decision);
  assert.deepEqual(decisionBtns.map(b => b.dataset.decision), ['allow', 'deny']);
  assert.equal(decisionBtns[0].disabled, false);
});

test('remember-eligible approval shows session allow button only after inspection and clears on epoch change', async t => {
  let resolveInspect;
  const f = makeFixture(t, {
    inspectApproval: () => new Promise(resolve => { resolveInspect = resolve; }),
  });
  f.state.approvals[0].request = {
    tool: 'web.read',
    risk: 'ask',
    phase: 'human',
    fallback_reason: 'human_approval_required',
    risk_reasons: ['external_web_request'],
    tool_source: {kind: 'internal', id: 'web_read', location: 'external'},
    deadline_utc: '2099-01-01T00:00:00Z',
  };
  f.view();
  let row = f.node('pending-approval-list').childNodes[0];
  let decisionBtns = row.querySelectorAll('button').filter(b => b.dataset.decision);
  assert.deepEqual(decisionBtns.map(b => b.dataset.decision), ['allow', 'deny'], 'no remember button before inspection completes');

  resolveInspect({
    session_id: 'session-1',
    approval_id: 'approval-1',
    can_allow: true,
    can_remember_session: true,
    display: {
      tool_source: {kind: 'internal', id: 'web_read', location: 'external'},
      arguments: {url: 'https://example.com/docs'},
    },
  });
  for (let i = 0; i < 4; i++) await Promise.resolve();

  row = f.node('pending-approval-list').childNodes[0];
  decisionBtns = row.querySelectorAll('button').filter(b => b.dataset.decision);
  assert.deepEqual(decisionBtns.map(b => b.dataset.decision), ['allow', 'allow_session', 'deny']);
  assert.equal(decisionBtns[1].disabled, false);
  row.querySelector('textarea').value = 'ok for docs';
  decisionBtns[1].onclick();
  assert.deepEqual(f.decisions, [{
    id: 'approval-1',
    approved: true,
    reason: 'ok for docs',
    options: {rememberSession: true},
  }]);

  // Removing capability or advancing epoch removes the remember button.
  f.state.connectionEpoch += 1;
  f.view();
  row = f.node('pending-approval-list').childNodes[0];
  decisionBtns = row.querySelectorAll('button').filter(b => b.dataset.decision);
  assert.deepEqual(decisionBtns.map(b => b.dataset.decision), ['allow', 'deny']);
});

test('web extraction names the receiver, displays the reviewed URL and requests a single decision',async t=>{
  const source={kind:'internal',id:'web_extract:docs',location:'external'};
  const f = makeFixture(t,{inspectApproval:async approval_id=>({
    session_id:'session-1',approval_id,can_allow:true,can_remember_session:false,
    display:{tool_source:source,arguments:{url:'https://example.org/info?lang=zh',provider:'docs'}},
  })});
  Object.assign(f.state.approvals[0].request,{tool:'web.extract',tool_source:source});
  f.view();
  for (let i=0;i<4;i++) await Promise.resolve();
  const row=f.node('pending-approval-list').childNodes[0];
  assert.match(row.textContent,/提取网页正文/);
  assert.match(row.textContent,/网页提取（docs）.*完整网址将发送给网页搜索服务商.*单独审批/);
  assert.ok(row.textContent.includes('https://example.org/info?lang=zh'));
  assert.deepEqual(row.querySelectorAll('button').filter(b=>b.dataset.decision).map(b=>b.dataset.decision),['allow','deny']);
});

test('browser approval presents the inspected origin and remembers it only after a separate click', async t => {
  for (const origin_grant of ['https://example.org:7443','https://example.org:7443/accounts']) {
    const f = makeFixture(t, {inspectApproval: async approval_id => ({
      session_id: 'session-1',approval_id,can_allow:true,can_remember_session:true,
      display: {origin_grant,tool_source:{kind:'plugin',id:'browser',location:'external'},
        arguments:{action:'navigate',url:'https://example.org:7443/accounts',origin_grant:'https://other.example'}},
    })});
    f.state.approvals[0].request.tool = 'plugin_browser__browser';
    f.view();
    for (let i=0;i<4;i++) await Promise.resolve();
    const row = f.node('pending-approval-list').childNodes[0];
    const buttons = row.querySelectorAll('button').filter(b=>b.dataset.decision);
    assert.deepEqual(f.decisions,[]);
    if (origin_grant.endsWith('/accounts')) {
      assert.deepEqual(buttons.map(b=>b.dataset.decision),['allow','deny']);
      continue;
    }
    assert.match(row.textContent,/授权站点：https:\/\/example.org:7443/);
    assert.equal(buttons[1].textContent,'本次会话允许该站点');
    buttons[1].onclick();
    assert.equal(f.decisions[0].options.rememberSession,true);
  }
});

test('actions.decide sends remember_session only when approved, requested, and supported', async t => {
  const f = makeFixture(t);
  const calls = [];
  const rpc = {
    call: async (method, params) => {
      calls.push({method, params});
      return {
        effective: true,
        approval: {
          id: params.approval_id,
          status: params.approved ? 'approved' : 'denied',
          updated_at: '2026-12-14T00:00:01Z',
        },
      };
    },
  };
  const actions = createActions({
    state: f.state,
    rpc,
    render: () => {},
    refresh: () => {},
    loadSessions: () => {},
    onError: err => { throw err; },
  });

  await actions.decide('approval-1', true, 'remember docs', {rememberSession: true});
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0], {
    method: 'approval.decide',
    params: {
      session_id: 'session-1',
      approval_id: 'approval-1',
      reason: 'remember docs',
      approved: true,
      summary: true,
      remember_session: true,
    },
  });
  assert.match(f.node('approvals-status').textContent, /本会话记住允许/);

  // Without approval.session_grant capability, remember_session is omitted for backward compatibility.
  f.state.capabilities.delete('approval.session_grant');
  f.state.data.pending_approval_id = 'approval-2';
  f.state.approvals = [{id: 'approval-2', status: 'pending'}];
  await actions.decide('approval-2', true, 'old core', {rememberSession: true});
  assert.equal(calls.length, 2);
  assert.equal(Object.hasOwn(calls[1].params, 'remember_session'), false);
});

test('evaluation history shows tool_source and session grant scope label', t => {
  const f = makeFixture(t);
  f.state.data.pending_approval_id = null;
  f.state.approvals = [];
  f.state.data.approval_state = {
    evaluations: [{
      event_id: 'eval-session-grant-1',
      tool: 'web.read',
      source: 'policy',
      outcome: 'allowed',
      category: 'session_grant_policy',
      grant_scope: 'session',
      tool_source: {kind: 'internal', id: 'web_read', location: 'external'},
      created_at: '2026-12-14T00:00:05Z',
    }],
  };
  f.node('approvals-panel').open = true;
  f.view();
  const summaryText = f.node('approvals-list').querySelector('summary')?.textContent ?? '';
  assert.match(summaryText, /联网读取/);
  assert.match(summaryText, /本会话记住允许/);
  assert.match(summaryText, /规则判定/);
});


test('direct approval receipt is not clobbered into reconciliation text and terminal checks do not replay across A->B->A', async t => {
  const f = makeFixture(t);
  const rpc = {
    call: async (_method, params) => ({
      effective: true,
      approval: {
        id: params.approval_id,
        status: params.approved ? 'approved' : 'denied',
        updated_at: '2026-12-14T00:00:01Z',
      },
    }),
  };
  const actions = createActions({
    state: f.state,
    rpc,
    render: () => f.view(),
    refresh: () => {},
    loadSessions: () => {},
    onError: err => { throw err; },
  });

  // Initial open announcement keeps polite live text without error styling.
  f.view();
  assert.equal(f.node('approvals-status').className.includes('is-error'), false);

  await actions.decide('approval-1', true, 'ok');
  assert.equal(f.node('approvals-status').textContent, '已记录');
  assert.doesNotMatch(f.node('approvals-status').textContent, /已核对：审批不再待处理/);

  // Switch Session A -> B -> A: terminal check must not replay a stale banner.
  f.state.data.pending_approval_id = null;
  f.state.session = {id: 'session-2'};
  f.state.approvals = [];
  f.view();
  assert.equal(f.node('approvals-status').textContent, '');
  f.state.session = {id: 'session-1'};
  f.view();
  assert.equal(f.node('approvals-status').textContent, '');
});

test('active approval card groups header badges, tucks metadata into collapsed details, and hides forwarding clutter once inspected', async t => {
  const f = makeFixture(t, {
    inspectApproval: async id => ({
      session_id: 'session-1',
      approval_id: id,
      can_allow: true,
      can_remember_session: false,
      display: {
        tool_source: {kind: 'plugin', id: 'demo-writer', location: 'external'},
        execution_boundary: 'host_plugin_no_os_sandbox',
        external_tool: {kind: 'plugin', source_id: 'demo-writer', tool_name: 'save', read_only: false},
        arguments: {path: 'notes/out.md'},
      },
    }),
  });
  f.view();
  for (let i = 0; i < 4; i++) await Promise.resolve();
  const row = f.node('pending-approval-list').childNodes[0];
  const head = row.querySelector('.approval-head');
  assert.ok(head, 'active card renders compact header');
  assert.match(head.textContent, /插件 · demo-writer/);
  assert.match(head.textContent, /无沙箱/);
  assert.ok(head.querySelector('.approval-remaining'), 'countdown lives in header');
  const note = row.querySelector('.approval-note');
  assert.equal(note.hidden, true, 'no forwarding clutter once inspected and allow-able');
  const raw = row.querySelector('details');
  assert.ok(!raw.open, 'verbose metadata starts collapsed');
  assert.match(raw.textContent, /风险：需审批/);
  assert.match(raw.textContent, /来源：人工审批/);
});


test('clicking allow_session keeps button mounted with submitting spinner and restores focus to dock landmark', async t => {
  let resolveDecide;
  const f = makeFixture(t, {
    inspectApproval: async id => ({
      session_id: 'session-1',
      approval_id: id,
      can_allow: true,
      can_remember_session: true,
      display: {
        tool_source: {kind: 'internal', id: 'web_read', location: 'external'},
        arguments: {url: 'https://example.com/docs'},
      },
    }),
  });
  const rpc = {
    call: () => new Promise(resolve => { resolveDecide = resolve; }),
  };
  let actions;
  const view = createReviewsView(f.state, {
    decide: (id, approved, reason, options) => actions.decide(id, approved, reason, options),
    inspectApproval: async id => ({
      session_id: 'session-1',
      approval_id: id,
      can_allow: true,
      can_remember_session: true,
      display: {
        tool_source: {kind: 'internal', id: 'web_read', location: 'external'},
        arguments: {url: 'https://example.com/docs'},
      },
    }),
  });
  actions = createActions({
    state: f.state,
    rpc,
    render: () => view(),
    refresh: () => {},
    loadSessions: () => {},
    onError: err => { throw err; },
  });

  view();
  for (let i = 0; i < 4; i++) await Promise.resolve();
  const row = f.node('pending-approval-list').childNodes[0];
  const rememberBtn = row.querySelectorAll('button').find(b => b.dataset.decision === 'allow_session');
  assert.ok(rememberBtn, 'allow_session button mounted after inspection');
  rememberBtn.focus();
  rememberBtn.onclick();

  // Button must stay mounted (disabled + data-submitting="true") and focus must not drop to BODY.
  const during = row.querySelectorAll('button').find(b => b.dataset.decision === 'allow_session');
  assert.ok(during, 'allow_session button stays mounted during in-flight submit');
  assert.equal(during.disabled, true);
  assert.equal(during.dataset.submitting, 'true');
  assert.equal(document.activeElement, f.node('pending-approval-dock'));

  resolveDecide({
    effective: true,
    approval: {id: 'approval-1', status: 'approved', updated_at: '2026-12-14T00:00:01Z'},
  });
  for (let i = 0; i < 4; i++) await Promise.resolve();
});

test('stale pending check does not replay error banner after approval clears across A->B->A', t => {
  const f = makeFixture(t);
  f.view();
  const scope = approvalScope(f.state);
  const checks = new Map([['approval-1', {id: 'approval-1', result: 'pending'}]]);
  f.state.approvalChecks.set(scope, checks);

  // While approval-1 is still pending, reconciliation error banner shows.
  f.view();
  assert.match(f.node('approvals-status').textContent, /审批仍待处理/);
  assert.equal(f.node('approvals-status').className.includes('is-error'), true);

  // Approval clears elsewhere -> banner clears and does not replay across A->B->A.
  f.state.data.pending_approval_id = null;
  f.state.approvals = [];
  f.view();
  assert.equal(f.node('approvals-status').textContent, '');

  f.state.session = {id: 'session-2'};
  f.view();
  f.state.session = {id: 'session-1'};
  f.view();
  assert.equal(f.node('approvals-status').textContent, '');
});
