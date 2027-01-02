import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {approvalScope,createState} from '../../static/state.mjs';
import {createReviewsView, remainingText} from '../../static/views/reviews.mjs';
import {Node, descendants} from './fake-dom.mjs';

function match(node, selector) {
  if (selector.startsWith('.')) return node.className.split(/\s+/).includes(selector.slice(1));
  if (selector.startsWith('[')) { const m = /^\[([^=\]]+)(?:="([^"]*)")?\]$/.exec(selector); if (!m) return false; return m[2] === undefined ? Object.hasOwn(node.attributes, m[1]) : node.getAttribute(m[1]) === m[2]; }
  return node.tagName === selector.toUpperCase();
}
function fixture(t, callbacks={}, {nodeList=false}={}) {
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
    append(...nodes) { for (const node of nodes) this.insertBefore(node, null); }
    remove() {
      if (!this.parentNode) return;
      if (this.contains(activeElement)) activeElement = null;
      const siblings = this.parentNode.childNodes;
      siblings.splice(siblings.indexOf(this), 1);
      this.parentNode = null;
    }
    replaceChildren(...nodes) {
      for (const child of [...this.childNodes]) child.remove();
      this.append(...nodes);
    }
    focus() { activeElement = this; }
  }
  // A browser returns a NodeList (iterable, no Array helpers); the default fake
  // returns an Array. `nodeList` exercises the real shape so a .filter() call on
  // a NodeList fails here like it did in Chromium (PA-RA-1).
  class FakeNodeList {
    constructor(items) { this.items = items; this.length = items.length; }
    item(index) { return this.items[index] ?? null; }
    [Symbol.iterator]() { return this.items[Symbol.iterator](); }
  }
  const withSelectors = created => {
    const select = selector => descendants(created).slice(1).filter(item => match(item, selector));
    created.querySelectorAll = selector => nodeList ? new FakeNodeList(select(selector)) : select(selector);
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
  const methods = {
    createElement: tag => withSelectors(new ReviewNode(tag)), createTextNode: value => new ReviewNode('#text', String(value)),
    getElementById: id => node(id),
  };
  // Node can replace the document; browsers cannot, so shadow only the methods
  // the view calls (same approach as fake-document.mjs).
  let restoreDocument;
  if (originalDocument && originalDocument.configurable === false && globalThis.document) {
    const saved = {};
    for (const [key, method] of Object.entries(methods)) { saved[key] = globalThis.document[key]; globalThis.document[key] = method; }
    const prototypeActive = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(globalThis.document), 'activeElement');
    Object.defineProperty(globalThis.document, 'activeElement', {configurable: true, get: () => activeElement});
    // The fake nodes are not real DOM Nodes; disable the optional observer so
    // the browser test exercises the same render path as Node.
    const observer = Object.getOwnPropertyDescriptor(globalThis, 'MutationObserver');
    Object.defineProperty(globalThis, 'MutationObserver', {configurable: true, value: undefined});
    restoreDocument = () => {
      Object.assign(globalThis.document, saved);
      if (prototypeActive) Object.defineProperty(globalThis.document, 'activeElement', prototypeActive);
      else delete globalThis.document.activeElement;
      if (observer) Object.defineProperty(globalThis, 'MutationObserver', observer);
      else try { delete globalThis.MutationObserver; } catch { /* leave the browser value */ }
    };
  } else {
    Object.defineProperty(globalThis, 'document', {configurable: true, value: {...methods, get activeElement() { return activeElement; }}});
    restoreDocument = () => {
      if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
      else delete globalThis.document;
    };
  }
  t.after(restoreDocument);
  const state = createState(); state.authenticated = true; state.session={id:'session-1'};
  state.capabilities = new Set(['approval.decide']);
  state.data = {session: {id: 'session-1'}, metadata: {lifecycle: 'active'},
    configuration: {configured: true, ready: true}, controls: {}, active_run_id: null,
    pending_approval_id: 'approval-1'};
  state.busy = new Set();
  state.approvals = [{id: 'approval-1', status: 'pending', source: 'human', call_id: 'call-1',
    created_at: '2026-11-02T00:00:00Z', display: {description: '保存文档', arguments: {path: '/tmp/doc.txt'}}, request: {phase: 'human', risk: 'ask',
      deadline_utc: '2099-01-01T00:00:00Z', plan: {name: 'write_file', risk: 'ask',
        summary: 'write /tmp/doc.txt', arguments: {path: '/tmp/doc.txt', content: 'TOP-SECRET-PAYLOAD'}}}}];
  const decisions = [];
  const view = createReviewsView(state, {
    decide: (id, approved, reason) => decisions.push({id, approved, reason}), ...callbacks,
  });
  return {state, view, decisions, node, nodes};
}
function firstApproval(f) {
  const list = f.node('pending-approval-list');
  assert.ok(list.childNodes.length >= 1);
  return list.childNodes[0];
}

test('workspace memo approvals identify the PA-managed file', t => {
  const f=fixture(t);
  f.state.approvals[0].request.plan.tool_source={kind:'internal',id:'workspace_note',location:'local'};
  f.view();
  assert.match(firstApproval(f).textContent,/工作区备忘/);
});

test('member approvals share the dock, with the applicant, queue count and exact decision id', t => {
  const f=fixture(t);
  f.state.data.pending_approval_count=2;
  Object.assign(f.state.approvals[0].request,{member_id:'abcdefgh-1234',member_name:'build'});
  f.view();
  assert.match(firstApproval(f).querySelector('.approval-title').textContent,/子智能体 build/);
  assert.equal(f.node('attention-count').textContent,'2');
  const previous=firstApproval(f);
  f.state.data.pending_approval_id='approval-2';
  f.state.data.pending_approval_count=1;
  f.state.approvals[0]={...f.state.approvals[0],id:'approval-2',request:{member_id:'12345678-1234'}};
  f.view();
  assert.notEqual(firstApproval(f),previous);
  assert.match(firstApproval(f).querySelector('.approval-title').textContent,/子智能体 12345678/);
  assert.equal(f.node('attention-count').textContent,'1');
  descendants(firstApproval(f)).find(node=>node.dataset?.decision==='deny').onclick();
  assert.deepEqual(f.decisions,[{id:'approval-2',approved:false,reason:''}]);
});

test('exact detail is explicit, scope-bound and cleared when history is hidden', async t => {
  const calls=[];
  const display={description:'检查合成文档',commands:[
    {id:'report',continue_on_error:true,executor:'shell',argv:['-c','printf a b',''],cwd:'/bound/local',execution_boundary:'host_no_os_sandbox'},
    {id:'verify',executor:'shell',argv:['-c','test -f report.txt'],cwd:'/bound/local',execution_boundary:'host_no_os_sandbox'}
  ],
    ssh:{host:'fixture.invalid',port:2222,user:'fixture-user',id:'fixture-ssh'},root:{id:'root-1',path:'/bound/root'}};
  const f=fixture(t,{inspectApproval:async(id,opts)=>{
    calls.push({id,...opts});
    return {session_id:'session-1',[opts.evaluation?'evaluation_id':'approval_id']:id,display,can_allow:!opts.evaluation};
  }});
  f.state.capabilities.add('approval.inspect');
  f.state.approvals[0].display={description:'DO-NOT-DISPLAY'};
  f.state.data.approval_state={evaluations:[{event_id:'auto-1',tool:'command.execute',source:'ai',outcome:'allowed',display:{commands:[{command:'DO-NOT-DISPLAY'}]}}]};
  const panel=f.node('approvals-panel');panel.open=true;
  f.view();
  const pending=firstApproval(f),history=f.node('approvals-list');
  const allow=pending.querySelector('[aria-label="允许当前待审批操作"]');
  const deny=pending.querySelector('[aria-label="拒绝当前待审批操作"]');
  assert.equal(allow.disabled,true);assert.equal(deny.disabled,false);
  assert.equal(pending.querySelector('.approval-command'),null);
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.deepEqual(calls.map(c=>[c.id,c.evaluation]),[['approval-1',false]],'only the current pending approval is inspected automatically');
  assert.ok(pending.querySelector('.approval-command'));
  const review=history.querySelector('details');review.open=true;
  assert.equal(review.querySelector('button'),null);
  await review.ontoggle();
  assert.equal(review.querySelector('button'),null);
  assert.deepEqual(calls.map(c=>[c.id,c.evaluation]),[['approval-1',false],['auto-1',true]]);
  for(const row of [pending,review]){
    assert.deepEqual(JSON.parse(row.querySelector('.approval-command').textContent),['-c','printf a b','']);
    const text=descendants(row).map(n=>n.textContent).join(' ');
    assert.match(text,/未隔离的宿主机执行/);
    assert.match(row.textContent,/report.*继续执行后续脚本.*verify/s);
    assert.equal(row.textContent.match(/继续执行后续脚本/g)?.length,1);
    assert.match(text,/检查合成文档/);assert.match(text,/fixture-user/);assert.match(text,/bound\/root/);assert.match(text,/bound\/local/);
    assert.doesNotMatch(text,/DO-NOT-DISPLAY|TOP-SECRET-PAYLOAD/);
  }
  assert.equal(allow.disabled,false);
  panel.open=false;f.view();assert.equal(review.querySelector('.approval-command'),null);
  assert.equal(review.open,false);
  assert.equal(calls[1].signal.aborted,true);
  f.state.connectionEpoch++;f.view();
  assert.equal(firstApproval(f).querySelector('.approval-command'),null);
  assert.equal(calls[0].signal.aborted,true);
  assert.equal(calls.length,2,'a reconnect never silently re-requests the same approval');
});

test('approval history separates the boundary and displays actual script lines without decoding literal escapes',async t=>{
  const script='git status\nprintf "%s\\n" "first"\ngit diff --stat';
  const command={executor:'bash',argv:['-c',script],execution_boundary:'bubblewrap_writable_workspace',cwd:'/repo'};
  const f=fixture(t,{inspectApproval:async(id,{evaluation})=>({session_id:'session-1',
    [evaluation?'evaluation_id':'approval_id']:id,display:{commands:[command]},can_allow:!evaluation})});
  f.state.capabilities.add('approval.inspect');
  f.state.data.approval_state={evaluations:[{event_id:'e',tool:'command.execute',outcome:'allowed'}]};
  f.node('approvals-panel').open=true;
  f.view();
  const row=f.node('approvals-list').querySelector('details');
  row.open=true;
  await row.ontoggle();
  assert.match(row.textContent,/执行边界：Bubblewrap 隔离\n将工作区根目录/);
  assert.deepEqual(Array.from(row.querySelectorAll('.approval-argument'),n=>n.textContent),command.argv);
  assert.deepEqual(JSON.parse(firstApproval(f).querySelector('.approval-command').textContent),command.argv);
});

test('opening a historical approval loads just that row and retry is only offered after failure',async t=>{
  const calls=[];
  const f=fixture(t,{inspectApproval:async(id,{evaluation})=>{
    calls.push([id,evaluation]);
    if(calls.length===1)throw new Error('offline');
    return {session_id:'session-1',approval_id:id,can_allow:false,display:{description:'检查文档'}};
  }});
  f.state.data.pending_approval_id=null;
  f.state.approvals=['a','b'].map(id=>({id,source:'human',status:'allowed'}));
  f.state.capabilities.add('approval.inspect');
  f.node('approvals-panel').open=true;
  f.view();
  const row=f.node('approvals-list').querySelector('details');
  assert.deepEqual(calls,[]);
  assert.equal(row.querySelector('button'),null);
  row.open=true;
  await row.ontoggle();
  const retry=row.querySelector('button');
  assert.equal(retry.textContent,'重试');
  await retry.onclick();
  f.view();
  assert.equal(row.querySelector('button'),null);
  assert.match(row.textContent,/检查文档/);
  assert.doesNotMatch(row.textContent,/允许保持禁用|加载详情/);
  assert.deepEqual(calls,[['a',false],['a',false]]);
  row.open=false;
  row.ontoggle();
  assert.doesNotMatch(row.textContent,/检查文档/);
});

test('late evaluation details cannot reappear after collapse, reopening, or switching sessions',async t=>{
  const requests=[];
  const f=fixture(t,{inspectApproval:(id,{signal})=>new Promise(resolve=>requests.push({signal,
    finish:description=>resolve({session_id:'session-1',evaluation_id:id,display:{description}})}))});
  f.state.capabilities.add('approval.inspect');
  f.state.data.pending_approval_id=null;
  f.state.approvals=[];
  f.state.data.approval_state={evaluations:[{event_id:'e',tool:'command.execute',outcome:'allowed'}]};
  f.node('approvals-panel').open=true;
  f.view();
  const history=f.node('approvals-list'),row=history.querySelector('details');
  row.open=true;
  const first=row.ontoggle();
  row.open=false;
  row.ontoggle();
  assert.ok(requests[0].signal.aborted);
  row.open=true;
  const second=row.ontoggle();
  requests[0].finish('过期结果');
  await first;
  assert.doesNotMatch(row.textContent,/过期结果/);
  f.state.session={id:'session-2'};
  f.view();
  assert.ok(requests[1].signal.aborted);
  requests[1].finish('旧会话');
  await second;
  assert.doesNotMatch(history.textContent,/旧会话/);
  assert.equal(requests.length,2);
});

test('operator details distinguish the selected cwd from each execution mount', async t => {
  const cwd = '/fixture/project/nested';
  const commands = [
    'host_no_os_sandbox', 'bubblewrap_runtime_only', 'bubblewrap_read_only_workspace',
    'bubblewrap_writable_workspace', 'bubblewrap_writable_cwd_only',
    'bubblewrap_read_only_workspace_view', 'bubblewrap_writable_bash_workspace',
    'bubblewrap_writable_bash_cwd_only', 'bubblewrap_workspace_repositories',
    'bubblewrap_bash_workspace_repositories', 'future_scope', undefined,
  ].map(execution_boundary => ({executor:'fixture',argv:['sample'],
    cwd:execution_boundary==='bubblewrap_runtime_only'?'/':cwd,execution_boundary}));
  const f = fixture(t,{inspectApproval:async approval_id => ({session_id:'session-1',approval_id,
    can_allow:true,display:{commands}})});
  f.state.capabilities.add('approval.inspect');
  f.view();
  const row = firstApproval(f);
  await row.querySelector('button').onclick();
  const detail = row.querySelector('.approval-operation');
  const facts = detail.querySelectorAll('.approval-facts');
  const boundaries = facts.filter(node => node.textContent.startsWith('执行边界：'));
  assert.equal(boundaries.length, commands.length);
  const order = Array.from(detail.children);
  const firstCommand = detail.querySelector('.approval-command');
  const firstDirectory = facts.find(node=>node.textContent.startsWith('工作目录'));
  assert.equal(firstCommand.textContent, JSON.stringify(commands[0].argv));
  assert.ok(order.indexOf(boundaries[0]) < order.indexOf(firstCommand));
  assert.ok(order.indexOf(firstCommand) < order.indexOf(firstDirectory));
  assert.match(boundaries[0].textContent, /未隔离的宿主机执行/);
  assert.equal(detail.querySelector('.is-error'), boundaries[0], 'host execution retains the red warning');
  assert.match(boundaries[1].textContent, /仅系统运行时.*不挂载工作区/);
  assert.match(boundaries[2].textContent, /工作区根目录.*只读挂载到 \/workspace/);
  assert.match(boundaries[3].textContent, /工作区根目录.*可写挂载到 \/workspace/);
  assert.match(boundaries[4].textContent, /仅.*所选工作目录.*可写挂载到 \/workspace.*不挂载父目录或同级目录/);
  assert.match(boundaries[5].textContent, /\/workspace.*过滤后的只读工作区视图.*受保护路径/);
  assert.match(boundaries[6].textContent, /Bash 可写入.*主工作区.*Git 元数据/);
  assert.match(boundaries[7].textContent, /Bash 仅可写入.*所选工作目录.*不挂载父目录或同级目录/);
  for (const scoped of boundaries.slice(8,10)) assert.match(scoped.textContent, /读写工作区.*子仓库.*不开放网络/);
  for (const unknown of boundaries.slice(10)) assert.match(unknown.textContent, /执行边界：未知.*无法确认/);
  const dirs = facts.filter(node => node.textContent.startsWith('工作目录（cwd')).map(node => node.textContent);
  const hostCwd = '工作目录（cwd，宿主路径）：' + JSON.stringify(cwd);
  const unknownCwd = '工作目录（cwd）：' + JSON.stringify(cwd);
  assert.deepEqual(dirs, [hostCwd, '工作目录（cwd，沙箱内）："/"', ...Array(8).fill(hostCwd), unknownCwd, unknownCwd]);
});

test('only explicit operator details disclose the URL and warn on its query', async t => {
  const url = 'https://fixture.invalid/page?q=sample';
  const noQuery = 'https://fixture.invalid/page%3Fsample';
  const queryWarning = /网址.*查询参数.*可能包含敏感信息/;
  const f = fixture(t,{inspectApproval:async (id,{evaluation}) => ({session_id:'session-1',
    [evaluation?'evaluation_id':'approval_id']:id,can_allow:!evaluation,display:{arguments:{url:evaluation?noQuery:url}}})});
  f.state.capabilities.add('approval.inspect');
  // A feed entry carrying arguments is not an explicit inspection response.
  f.state.approvals[0].request = {tool:'web_read',risk:'manual',arguments:{url}};
  f.state.data.approval_state = {evaluations:[{event_id:'web-review',tool:'web_read',source:'human',
    outcome:'not_attempted',display:{arguments:{url}}}]};
  f.node('approvals-panel').open = true;
  f.view();
  const pending = firstApproval(f);
  const history = f.node('approvals-list').querySelector('details');
  history.open = true;
  for (const row of [pending,history]) {
    assert.ok(!row.textContent.includes(url));
    assert.doesNotMatch(row.textContent, queryWarning);
  }
  await pending.querySelector('button').onclick();
  await history.ontoggle();
  const details = pending.querySelector('.approval-operation');
  assert.ok(details.textContent.includes(JSON.stringify(url)));
  assert.match(details.textContent, queryWarning);
  assert.equal(details.querySelector('a'), null, 'the URL remains plain text');
  assert.ok(!pending.children.filter(node => node!==details).some(node => node.textContent.includes(url)));
  assert.ok(!history.querySelector('summary').textContent.includes(url));
  const historyDetails = history.querySelector('.approval-operation');
  assert.ok(historyDetails.textContent.includes(JSON.stringify(noQuery)));
  assert.doesNotMatch(historyDetails.textContent, queryWarning);
  f.state.connectionEpoch++;
  f.view();
  assert.ok(!firstApproval(f).textContent.includes(url));
});

test('failed or unavailable detail cannot enable Allow but Deny stays reachable', async t=>{
  const f=fixture(t,{inspectApproval:async id=>({session_id:'session-1',approval_id:id,display:null,can_allow:false})});
  f.state.capabilities.add('approval.inspect');
  f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  const row=firstApproval(f),allow=row.querySelector('[aria-label="允许当前待审批操作"]');
  assert.match(descendants(row).map(node=>node.textContent).join(' '),/关键操作或目标不可验证，无法允许/,'an unavailable detail is stated, not faked');
  assert.equal(allow.disabled,true);allow.onclick();assert.deepEqual(f.decisions,[]);
  const deny=row.querySelector('[aria-label="拒绝当前待审批操作"]');
  assert.equal(deny.disabled,false);deny.onclick();assert.equal(f.decisions[0].approved,false);
});

test('folded approvals panel loads history only after it is toggled open', async t=>{
  const calls=[];
  const f=fixture(t,{loadApprovalHistory:async (before,{signal})=>{
    calls.push({before,signal});
    return {session_id:'session-1',approvals:[],next_before:null};
  }});
  f.state.capabilities.add('approval.window');
  const panel=f.node('approvals-panel');
  f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.ok(!panel.open);
  assert.equal(calls.length,0,'a folded approvals section must not request history');
  panel.open=true; panel.ontoggle();
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.deepEqual(calls.map(c=>c.before),[undefined]);
});

test('history pages only while the approvals inspector is visible', async t=>{
  const calls=[];
  const f=fixture(t,{loadApprovalHistory:async (before,{signal})=>{
    calls.push({before,signal});
    return {session_id:'session-1',approvals:[{id:before?'older':'first',status:'denied',source:'human'}],next_before:before?null:'50'};
  }});
  f.state.capabilities.add('approval.window');
  f.view();await Promise.resolve();assert.equal(calls.length,0);
  f.node('approvals-panel').open=true;f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.deepEqual(calls.map(c=>c.before),[undefined]);
  const history=f.node('approvals-list');
  assert.equal(history.querySelector('details').dataset.approvalKey,'history:first');
  assert.match(history.querySelector('summary').textContent, /人工审批 · 已拒绝/);
  await history.querySelector('button').onclick();for(let n=0;n<3;n++)await Promise.resolve();
  assert.deepEqual(calls.map(c=>c.before),[undefined,'50']);
  assert.equal(history.querySelector('details').dataset.approvalKey,'history:older');
});
test('remaining time is a countdown, past deadline is explicit, absent is unavailable', () => {
  const now = Date.parse('2026-11-02T00:00:00Z');
  assert.equal(remainingText('2026-11-02T00:00:01Z', now), '剩余 1 秒');
  assert.equal(remainingText('2026-11-02T00:00:00Z', now), '已超时/等待调度');
  assert.equal(remainingText('2026-11-01T23:59:59Z', now), '已超时/等待调度');
  assert.equal(remainingText(null, now), '剩余时间不可得');
  assert.equal(remainingText('not-a-date', now), '剩余时间不可得');
  assert.match(remainingText('2026-11-03T02:03:04Z', now), /^剩余 1 天 2 小时$/);
});
test('approval card and action status sit above the composer outside transcript and inspector', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  const chat = html.indexOf('id="chat-section"');
  const dock = html.indexOf('id="pending-approval-dock"');
  const scroller = html.indexOf('id="conversation-scroll"');
  const composer = html.indexOf('id="composer-form"');
  const chatEnd = html.indexOf('</main>', chat);
  assert.ok(chat >= 0 && chat < scroller && scroller < dock && dock < composer && composer < chatEnd);
  assert.match(html.slice(dock, composer), /id="pending-approval-list".*?<\/section>.*?<p id="approvals-status"/s);
  assert.match(html, /<details id="approvals-panel"[^>]*>[^\n]*id="approvals-list"/);
});
test('approval renders human facts without raw JSON and keeps controls working', async t => {
  const f = fixture(t,{inspectApproval:async id=>({session_id:'session-1',approval_id:id,can_allow:true,display:{arguments:{path:'/tmp/doc.txt'}}})});
  f.state.capabilities.add('approval.inspect');
  f.view();
  const item = firstApproval(f);
  assert.equal(item.className, 'approval-item');
  assert.ok(descendants(item).some(node => node.tagName === 'STRONG' && node.textContent.includes('write_file')));
  await item.querySelector('button').onclick();
  assert.match(descendants(item).find(node => node.textContent.includes('路径：')).textContent, /路径："\/tmp\/doc\.txt"/);
  const facts = descendants(item).find(node => node.textContent.startsWith('风险：')).textContent;
  assert.match(facts, /风险：需审批/);
  assert.match(facts, /来源：人工审批/);
  assert.match(facts, /状态：待处理/);
  const meta = descendants(item).find(node => node.className === 'approval-meta');
  assert.match(meta.textContent, /^approval_id approval-1$/);
  const raw = descendants(item).find(node => node.tagName === 'DETAILS');
  assert.ok(raw, 'raw details present');
  assert.equal(raw.open, undefined);
  const summary = descendants(raw).find(node => node.tagName === 'SUMMARY');
  assert.equal(summary.textContent, '审批信息');
  const json = descendants(raw).find(node => node.className === 'approval-json');
  assert.equal(json, undefined, 'raw record must not be rendered');
  assert.ok(descendants(raw).includes(meta), 'approval metadata belongs in technical details');
  const nodes = descendants(item);
  assert.ok(nodes.findIndex(node => node.className === 'approval-actions') < nodes.indexOf(meta),
    'approval actions must appear before technical metadata');
  assert.ok(!nodes.some(node => node.textContent.includes('TOP-SECRET-PAYLOAD')));
  assert.match(descendants(item).find(node => node.className === 'approval-remaining').textContent, /^剩余 /);
  const reason = descendants(item).find(node => node.tagName === 'TEXTAREA');
  reason.value = 'approved only this operation';
  const allow = descendants(item).find(node => node.tagName === 'BUTTON' && node.getAttribute('aria-label') === '允许当前待审批操作');
  const deny = descendants(item).find(node => node.tagName === 'BUTTON' && node.getAttribute('aria-label') === '拒绝当前待审批操作');
  assert.ok(allow && deny && !allow.disabled && !deny.disabled);
  allow.onclick();
  assert.deepEqual(f.decisions, [{id: 'approval-1', approved: true, reason: 'approved only this operation'}]);
  deny.onclick();
  assert.equal(f.decisions[1].approved, false);
  reason.value = 'draft survives reconciliation';
  f.state.capabilities.delete('approval.decide');
  f.view();
  const rerendered = descendants(firstApproval(f));
  assert.equal(rerendered.find(node => node.tagName === 'TEXTAREA').value, 'draft survives reconciliation');
  assert.equal(rerendered.find(node => node.getAttribute('aria-label') === '允许当前待审批操作').disabled, true);
  assert.equal(rerendered.find(node => node.getAttribute('aria-label') === '拒绝当前待审批操作').disabled, true);
});
test('processed approvals move to collapsed read-only history without closing manually opened history', t => {
  const f = fixture(t);
  const current = f.state.approvals[0];
  f.state.approvals.unshift({...current, id: 'older-approval', status: 'denied'});
  f.view();
  const history = () => f.node('approvals-list');
  const details = () => history().querySelectorAll('details');
  const dock = f.node('pending-approval-dock');
  assert.equal(dock.hidden, false);
  assert.equal(f.node('handle-approval').hidden, false);
  assert.ok(firstApproval(f).querySelector('button'), 'pending controls are visible in the chat dock');
  assert.equal(history().querySelector('button'), null);
  firstApproval(f).querySelector('details').open = true;
  assert.ok(!details()[0].open);
  details()[0].open = true;
  f.state.busy.add('action');
  f.view();
  assert.equal(firstApproval(f).querySelector('details').open, true);
  assert.equal(details()[0].open, true);

  current.status = 'approved';
  f.state.data.pending_approval_id = null;
  f.state.busy.delete('action');
  f.view();
  assert.equal(dock.hidden, true);
  assert.equal(f.node('handle-approval').hidden, true);
  assert.equal(f.node('pending-approval-list').children.length, 0);
  const [older, processed] = details();
  assert.equal(older.open, true);
  assert.ok(!processed.open, 'pending technical expansion must not carry into history');
  assert.equal(processed.children[0].tagName, 'SUMMARY');
  assert.equal(processed.children[0].textContent, '调用 write_file · 人工审批 · 已允许');
  assert.match(descendants(processed).find(node => node.textContent.startsWith('风险：')).textContent, /风险：需审批/);
  assert.equal(processed.querySelector('.approval-json'), null);
  assert.ok(!descendants(processed).some(node => node.textContent.includes('TOP-SECRET-PAYLOAD')));
  assert.equal(history().querySelector('button'), null);
  assert.equal(history().querySelector('textarea'), null);
  assert.equal(history().querySelector('.approval-remaining'), null);

  older.open = false;
  processed.open = true;
  f.state.data.controls.needs_review = true;
  f.view();
  assert.ok(!details()[0].open);
  assert.equal(details()[1].open, true);
  f.state.epoch++;
  f.view();
  assert.ok(details().every(row => !row.open), 'open state is scoped to the selected session generation');
});
test('rule, automatic and human sources remain distinct without retired review wording', t => {
  const f = fixture(t);
  f.view();
  f.state.data.approval_state = {evaluations: [
    {event_id: 'eval-policy', tool: 'edit_file', source: 'policy', outcome: 'allowed', reason: '工作区规则'},
    {event_id: 'eval-1', tool: 'run_scripts', source: 'ai', outcome: 'denied', reason: '合成拒绝原因'},
    {event_id: 'eval-2', tool: 'read_url', source: 'ai', outcome: 'human_fallback', fallback_reason: 'invalid_approval_output'},
    {event_id: 'eval-3', tool: 'run_scripts', source: 'human', outcome: 'not_attempted', fallback_reason: 'core_manual_policy', risk_reasons: ['command_without_os_sandbox']},
  ]};
  f.state.approvals[0].request.fallback_reason = 'core_manual_policy';
  f.view();
  const history = f.node('approvals-list');
  const summaries = history.querySelectorAll('summary').map(node => node.textContent);
  assert.deepEqual(summaries, [
    '调用 edit_file · 规则判定 · 已允许 · 工作区规则',
    '调用 run_scripts · 自动判定 · 已拒绝 · 合成拒绝原因',
    '调用 read_url · 自动判定 · 转人工审批 · 审批结果格式无效',
    '调用 run_scripts · 人工审批 · 核心策略要求人工审批',
  ]);
  assert.ok(summaries.every(text => !/AI|评审/.test(text)), 'approval history must not mention the retired AI review feature');
  assert.match(history.querySelector('.approval-facts').textContent, /命令没有操作系统隔离/);
  assert.equal(history.querySelector('button'), null);
  assert.equal(f.node('approvals-count').textContent, '待审批 1');
  assert.equal(firstApproval(f).querySelectorAll('button').length, 2);
  assert.ok(firstApproval(f).querySelectorAll('.approval-facts').some(node => node.textContent === '原因：核心策略要求人工审批'));
  const first = history.querySelector('details');
  first.open = true;
  f.state.busy.add('action');
  f.view();
  assert.equal(history.querySelector('details').open, true);
  delete f.state.data.approval_state;
  f.view();
  assert.equal(history.querySelector('summary'), null);
});

test('incoming evaluations keep focused review controls connected, expanded, and editable', t => {
  const f = fixture(t);
  f.state.approvals.push({id: 'older-approval', status: 'approved', source: 'human', tool: 'read_file'});
  const evaluations = [{event_id: 'eval-1', tool: 'read_file', source: 'policy', outcome: 'allowed'}];
  f.state.data.approval_state = {evaluations};
  f.view();

  const history = f.node('approvals-list');
  const [approvalDetails, firstEvaluation] = history.querySelectorAll('details');
  const historicalSummary = approvalDetails.querySelector('summary');
  const pending = firstApproval(f);
  const reason = pending.querySelector('textarea');
  for (const details of [approvalDetails, firstEvaluation, pending.querySelector('details')]) details.open = true;
  reason.value = '审批草稿';
  Object.assign(reason, {selectionStart: 0, selectionEnd: 2, selectionDirection: 'backward'});
  for (const [index, focused] of [historicalSummary, firstEvaluation.querySelector('summary'), reason].entries()) {
    focused.focus();
    if (index === 2) f.state.busy.add('action');
    evaluations.unshift({event_id: `new-${index}`, tool: 'write_file', source: 'human', outcome: 'not_attempted'});
    f.view();
    assert.equal(document.activeElement, focused, 'refresh never detaches the focused node');
    assert.equal(history.querySelector('summary'), historicalSummary);
    assert.equal(history.querySelectorAll('details').at(-1), firstEvaluation);
    assert.equal(firstApproval(f).querySelector('textarea'), reason);
    assert.equal(pending.querySelector('[aria-label="拒绝当前待审批操作"]').disabled, index === 2);
    assert.ok([approvalDetails, firstEvaluation, pending.querySelector('details')].every(details => details.open));
    assert.equal(history.querySelectorAll('summary').length, 3 + index);
    assert.equal(history.querySelectorAll('summary')[1].textContent, '调用 write_file · 人工审批');
  }
  assert.equal(reason.value, '审批草稿');
  assert.deepEqual([reason.selectionStart, reason.selectionEnd, reason.selectionDirection], [0, 2, 'backward']);
});

test('past approval deadline renders an explicit non-countdown state', t => {
  const f = fixture(t);
  f.state.approvals[0].request.deadline_utc = '2020-01-01T00:00:00Z';
  f.view();
  const item = firstApproval(f);
  assert.equal(descendants(item).find(node => node.className === 'approval-remaining').textContent, '已超时/等待调度');
});


test('uncertain approval shows local feedback and restores controls only after readback', t => {
  const f=fixture(t);
  f.view();
  const decision=()=>firstApproval(f).querySelector('[aria-label="拒绝当前待审批操作"]');
  const feedback=f.node('approvals-status');
  feedback.textContent='连接中断；没有自动重试。';
  f.state.approvalChecks.set(approvalScope(f.state),new Map([['approval-1',{id:'approval-1',result:null}]]));
  f.view();
  assert.equal(decision().disabled,true);
  assert.match(feedback.textContent,/审批提交未确认.*正在核对审批记录/);
  f.state.approvalChecks.get(approvalScope(f.state)).set('approval-1',{id:'approval-1',result:'pending'});
  f.view();
  assert.equal(decision().disabled,false);
  assert.match(feedback.textContent,/审批仍待处理/);
});

test('history merges both feeds newest-first with stable ties without touching the pending selection', t => {
  const f = fixture(t);
  const pending = f.state.approvals[0];
  const row = (id, created_at) => ({id, created_at, status: 'denied', source: 'human'});
  const evalRow = (event_id, created_at) => ({event_id, created_at, outcome: 'allowed', source: 'ai'});
  const older = row('older', '2026-11-02T00:00:00Z');
  const sameTime = '2026-11-02T00:00:01.123456Z';
  f.state.approvals = [older, pending, row('same-1', sameTime), row('same-2', sameTime), row('unknown', 'invalid')];
  const evaluations = [evalRow('recent', '2026-11-02T01:00:01.123457+01:00'), evalRow('same-eval-1', sameTime), evalRow('same-eval-2', sameTime)];
  f.state.data.approval_state = {evaluations};
  f.view();
  const keys = () => f.node('approvals-list').querySelectorAll('details').map(raw => raw.dataset.approvalKey);
  const order = ['evaluation:recent', 'history:same-1', 'history:same-2', 'evaluation:same-eval-1',
    'evaluation:same-eval-2', 'history:older', 'history:unknown'];
  assert.deepEqual(keys(), order);
  const reason = firstApproval(f).querySelector('textarea');
  reason.value = '待批草稿';
  Object.assign(reason, {selectionStart: 1, selectionEnd: 3});
  reason.focus();
  f.state.approvals = [...f.state.approvals, row('new-row', '2026-11-02T00:00:02Z')];
  f.view();
  assert.deepEqual(keys(), ['history:new-row', ...order]);
  assert.equal(document.activeElement, reason);
  assert.deepEqual([reason.value, reason.selectionStart, reason.selectionEnd], ['待批草稿', 1, 3]);
  firstApproval(f).querySelector('[aria-label="拒绝当前待审批操作"]').onclick();
  assert.deepEqual(f.decisions, [{id:pending.id, approved:false, reason:'待批草稿'}]);
});

test('a new pending approval moves focus to the first usable decision and announces it once', async t => {
  const f = fixture(t);
  f.view();
  const buttons = descendants(f.node('pending-approval-list')).filter(node => node.tagName === 'BUTTON' && node.dataset.decision);
  assert.deepEqual(buttons.map(button => button.dataset.decision), ['allow', 'deny']);
  assert.equal(buttons[0].disabled, true, 'allow stays gated on detail inspection');
  assert.equal(document.activeElement, buttons[1]);
  assert.equal(document.activeElement.dataset.decision, 'deny');
  assert.match(f.node('approvals-status').textContent, /有 1 条待审批/);
  assert.match(f.node('approvals-status').textContent, /允许或拒绝/);

  // A later render of the same request must not keep stealing focus.
  const focused = document.activeElement;
  f.node('approvals-status').textContent = 'changed';
  f.view();
  assert.equal(document.activeElement, focused);
  assert.equal(f.node('approvals-status').textContent, 'changed');
});


test('a browser NodeList without Array helpers still focuses the usable decision and announces', t => {
  const f=fixture(t,{}, {nodeList:true});
  f.view();
  const buttons=descendants(f.node('pending-approval-list')).filter(node=>node.tagName==='BUTTON'&&node.dataset.decision);
  assert.deepEqual(buttons.map(button=>button.dataset.decision),['allow','deny']);
  assert.equal(buttons[0].disabled,true,'allow stays gated on detail inspection');
  assert.equal(document.activeElement,buttons[1],'the enabled Deny receives focus, not BODY or a disabled Allow');
  assert.match(f.node('approvals-status').textContent,/收到待审批操作/);
  assert.match(f.node('approvals-status').textContent,/请选择允许或拒绝/);
});

test('a connection epoch refresh keeps the announcement and restores decision focus', t => {
  const f=fixture(t,{}, {nodeList:true});
  f.view();
  const deny=()=>firstApproval(f).querySelector('[aria-label="拒绝当前待审批操作"]');
  const announced=f.node('approvals-status').textContent;
  assert.equal(document.activeElement,deny());
  f.state.connectionEpoch+=1;
  f.view();
  assert.equal(f.node('approvals-status').textContent,announced,'epoch churn must not clear the open approval announcement');
  assert.match(f.node('approvals-status').textContent,/收到待审批操作/);
  assert.equal(document.activeElement,deny(),'the rebuilt decision row keeps keyboard focus inside the dock');
});

test('a reconnect never replays an already-checked approval result', t => {
  const f=fixture(t);
  f.state.approvals=[];
  f.state.data.pending_approval_id=null;
  f.state.approvalChecks.set(approvalScope(f.state),new Map([['approval-1',{id:'approval-1',result:'approved'}]]));
  f.view();
  assert.match(f.node('approvals-status').textContent,/已核对：审批不再待处理/);
  // The old implementation cleared and immediately replayed this result when
  // the connection epoch changed. Simulate a live region that no longer owns
  // the text, then force the same reconnect: it must stay silent.
  f.node('approvals-status').textContent='';
  f.state.connectionEpoch+=1;
  f.view();
  assert.equal(f.node('approvals-status').textContent,'','reconnect alone must not publish approval status');
  f.view();
  assert.equal(f.node('approvals-status').textContent,'','a plain render must not publish it either');
  f.state.approvalChecks.get(approvalScope(f.state)).set('approval-1',{id:'approval-1',result:'denied'});
  f.view();
  assert.match(f.node('approvals-status').textContent,/已核对：审批不再待处理/,'a real check transition still reports the decision');
});

test('a summary refresh preserves the reason field and its draft', t => {
  const f=fixture(t);
  f.view();
  const reason=firstApproval(f).querySelector('textarea');
  reason.value='理由草稿';reason.focus();
  f.state.approvals=[{...f.state.approvals[0],updated_at:'2026-11-02T00:00:05Z'}];
  f.view();
  const next=firstApproval(f).querySelector('textarea');
  assert.equal(next,reason,'a fresher summary preserves the reason control');
  assert.equal(document.activeElement,next);
  assert.equal(next.value,'理由草稿');
});

test('a new approval announced while the operator is typing does not steal the caret', t => {
  const f=fixture(t);
  const record=f.state.approvals[0];
  f.state.data.pending_approval_id=null;f.state.approvals=[];
  f.view();
  const typing=document.createElement('textarea');typing.focus();
  f.state.data.pending_approval_id=record.id;f.state.approvals=[record];
  f.view();
  assert.equal(document.activeElement,typing,'the composer caret stays where the operator left it');
  assert.match(f.node('approvals-status').textContent,/收到待审批操作/,'the polite live region still announces the request');
});

test('when every decision is disabled the dock itself takes focus', t => {
  const f=fixture(t);
  f.state.busy.add('action');
  f.view();
  const buttons=descendants(f.node('pending-approval-list')).filter(node=>node.tagName==='BUTTON'&&node.dataset.decision);
  assert.deepEqual(buttons.map(button=>button.disabled),[true,true]);
  assert.equal(document.activeElement,f.node('pending-approval-dock'),'a disabled button must never be the focus target');
  assert.match(f.node('approvals-status').textContent,/收到待审批操作/);
});

test('the new pending approval loads its operation once, stays collapsible and never reopens on refresh', async t => {
  const calls=[];
  const f=fixture(t,{inspectApproval:async(id,opts)=>{
    calls.push({id,evaluation:opts.evaluation});
    return {session_id:'session-1',approval_id:id,can_allow:true,display:{commands:[{command:'printf auto',execution_boundary:'host_no_os_sandbox'}]}};
  }});
  f.state.capabilities.add('approval.inspect');
  f.view();
  const row=()=>firstApproval(f);
  const allow=()=>row().querySelector('[aria-label="允许当前待审批操作"]');
  assert.equal(allow().disabled,true,'Allow waits for the verified detail');
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.deepEqual(calls,[{id:'approval-1',evaluation:false}]);
  assert.ok(row().querySelector('.approval-command'));
  assert.match(descendants(row()).map(node=>node.textContent).join(' '),/未隔离的宿主机执行/);
  assert.equal(allow().disabled,false,'the readable verified command enables Allow');
  const toggle=row().querySelector('button');
  assert.equal(toggle.textContent,'收起操作详情');
  const focused=document.activeElement;
  f.view();
  assert.equal(calls.length,1,'a routine refresh reuses the loaded row');
  assert.equal(document.activeElement,focused,'a routine refresh does not move focus');
  toggle.onclick();
  assert.equal(row().querySelector('.approval-operation').hidden,true);
  assert.equal(toggle.textContent,'展开操作详情');
  f.view();
  assert.equal(row().querySelector('.approval-operation').hidden,true,'a refresh respects the manual collapse');
  assert.equal(toggle.textContent,'展开操作详情');
  toggle.onclick();
  assert.equal(row().querySelector('.approval-operation').hidden,false);
  assert.equal(toggle.textContent,'收起操作详情');
  assert.equal(calls.length,1,'collapsing and re-expanding never requests the detail again');
  assert.deepEqual(f.decisions,[]);
});

test('automatic detail loading leaves the caret alone and keeps an unavailable detail truthful', async t => {
  const calls=[];
  let release;
  const f=fixture(t,{inspectApproval:async id=>{
    calls.push(id);
    return new Promise(resolve=>{release=()=>resolve({session_id:'session-1',approval_id:id,display:null,can_allow:false});});
  }});
  f.state.capabilities.add('approval.inspect');
  const record=f.state.approvals[0];
  f.state.data.pending_approval_id=null;f.state.approvals=[];
  f.view();
  const typing=document.createElement('textarea');typing.focus();
  f.state.data.pending_approval_id=record.id;f.state.approvals=[record];
  f.view();
  await Promise.resolve();
  assert.deepEqual(calls,['approval-1'],'the new pending approval requests its detail once');
  assert.equal(document.activeElement,typing,'the automatic load never steals the caret');
  release();
  for(let n=0;n<4;n++)await Promise.resolve();
  const row=firstApproval(f);
  assert.match(descendants(row).map(node=>node.textContent).join(' '),/关键操作或目标不可验证，无法允许/);
  assert.equal(row.querySelector('[aria-label="允许当前待审批操作"]').disabled,true);
  assert.equal(row.querySelector('[aria-label="拒绝当前待审批操作"]').disabled,false);
  assert.equal(document.activeElement,typing);
});

test('an automatic detail response that cannot allow never publishes history', async t => {
  const calls=[];
  const f=fixture(t,{inspectApproval:async id=>{
    calls.push(id);
    return {session_id:'session-1',approval_id:id,can_allow:false,display:{commands:[{command:'printf decided',execution_boundary:'host_no_os_sandbox'}]}};
  }});
  f.state.capabilities.add('approval.inspect');
  f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  const row=()=>firstApproval(f);
  const allow=()=>row().querySelector('[aria-label="允许当前待审批操作"]');
  assert.deepEqual(calls,['approval-1']);
  assert.equal(row().querySelector('.approval-command'),null,'an automatic load must not publish a decided operation');
  assert.doesNotMatch(row().textContent,/printf decided|未隔离的宿主机执行/);
  assert.match(row().textContent,/审批状态可能已变化/);
  assert.equal(allow().disabled,true);
  const inspect=row().querySelector('button');
  assert.equal(inspect.disabled,false,'the explicit view stays available');
  await inspect.onclick();
  assert.ok(row().querySelector('.approval-command'),'an explicit request still renders the detail');
  assert.match(row().textContent,/详情仅供查看，允许保持禁用/);
  assert.equal(allow().disabled,true,'a status-changed response never enables Allow');
});

test('a summary update preserves the focused approval control, never a different decision', async t => {
  const f=fixture(t,{inspectApproval:async approval_id=>({session_id:'session-1',approval_id,
    can_allow:true,display:{commands:[{command:'printf focus'}]}})});
  f.state.capabilities.add('approval.inspect');
  const record=f.state.approvals[0];f.state.approvals=[];f.view();
  const row=firstApproval(f),inspect=row.querySelector('button');
  await inspect.onclick();inspect.onclick();
  const deny=row.querySelector('[aria-label="拒绝当前待审批操作"]');deny.focus();
  f.state.approvals=[record];f.view();
  assert.equal(document.activeElement,deny,'hydrating the summary must never move Deny focus to Allow');
  inspect.focus();
  f.state.approvals=[{...record,source:'policy'}];f.view();
  assert.equal(document.activeElement,inspect,'the inspection toggle keeps its own focus');
  assert.equal(firstApproval(f).querySelector('.approval-operation').hidden,true);
  assert.match(firstApproval(f).textContent,/来源：规则判定/);
  assert.deepEqual(f.decisions,[]);
  deny.focus();document.activeElement.onclick();
  assert.deepEqual(f.decisions,[{id:'approval-1',approved:false,reason:''}]);
});

test('reconnection restores the same control or the dock, never a different decision', async t => {
  const f=fixture(t,{inspectApproval:async approval_id=>({session_id:'session-1',approval_id,
    can_allow:true,display:{commands:[{command:'printf reconnect'}]}})});
  f.state.capabilities.add('approval.inspect');f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  for(const control of ['deny','inspection','summary','allow']){
    const row=firstApproval(f);
    if(!row.querySelector('.approval-command'))await row.querySelector('button').onclick();
    const target=control==='inspection'?row.querySelector('button'):control==='summary'?row.querySelector('summary'):
      descendants(row).find(node=>node.dataset.decision===control);
    target.focus();f.state.connectionEpoch++;f.view();
    const next=firstApproval(f);
    const expected=control==='inspection'?next.querySelector('button'):control==='summary'?next.querySelector('summary'):
      control==='deny'?descendants(next).find(node=>node.dataset.decision==='deny'):f.node('pending-approval-dock');
    assert.equal(document.activeElement,expected,control+' must not turn into another action');
    assert.equal(next.querySelector('.approval-command'),null);
    assert.equal(next.querySelector('[aria-label="允许当前待审批操作"]').disabled,true);
  }
  assert.deepEqual(f.decisions,[]);
});

for(const automatic of [false,true])test(
  (automatic?'an automatic':'a manual fallback')+' inspection survives a same-scope summary update in flight', async t => {
  const requests=[];
  const f=fixture(t,{inspectApproval:(id,{signal})=>new Promise(resolve=>requests.push({id,signal,resolve}))});
  f.state.capabilities.add('approval.inspect');
  const record=f.state.approvals[0];
  if(!automatic)f.state.approvals=[];
  f.view();const row=firstApproval(f);
  if(!automatic)void row.querySelector('button').onclick();
  assert.equal(requests.length,1);
  const reason=row.querySelector('textarea');reason.value='保持草稿';reason.focus();
  f.state.approvals=[{...record,source:'policy'}];f.view();
  requests[0].resolve({session_id:'session-1',approval_id:record.id,can_allow:true,
    display:{commands:[{command:'printf in-flight'}]}});
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.equal(requests.length,1,'summary hydration must not issue another inspection');
  assert.equal(requests[0].signal.aborted,false,'the original inspection remains live');
  assert.equal(firstApproval(f),row);
  assert.equal(document.activeElement,reason);assert.equal(reason.value,'保持草稿');
  assert.match(row.textContent,/来源：规则判定/);
  assert.ok(row.querySelector('.approval-command'));
  assert.equal(row.querySelector('[aria-label="允许当前待审批操作"]').disabled,false);
  assert.deepEqual(f.decisions,[]);
});

for(const transition of ['placeholder','mutation'])for(const before of [true,false])test(
  transition+' invalidates '+(before?'visible':'in-flight')+' approval detail without discarding the draft', async t=>{
    let finish,signal;
    const f=fixture(t,{inspectApproval:(id,opts)=>new Promise(resolve=>{
      signal=opts.signal;finish=()=>resolve({session_id:'session-1',approval_id:id,can_allow:true,display:{commands:[{command:'superseded'}]}});
    })});
    f.state.capabilities.add('approval.inspect');f.view();
    const row=firstApproval(f),reason=row.querySelector('textarea'),allow=row.querySelector('[aria-label="允许当前待审批操作"]');
    reason.value='保留';reason.focus();
    if(before){finish();await Promise.resolve();assert.equal(allow.disabled,false);}
    if(transition==='placeholder')f.state.approvals=[];else f.state.approvalMutation++;
    f.view();assert.equal(signal.aborted,true);
    if(!before){finish();await Promise.resolve();}
    assert.equal(firstApproval(f),row);assert.equal(document.activeElement,reason);assert.equal(reason.value,'保留');
    assert.equal(row.querySelector('.approval-command'),null);assert.equal(allow.disabled,true);
    assert.equal(row.querySelector('button').disabled,false,'a fresh explicit inspection is available');
  });

test('revoking a focused Allow leaves a keyboard landmark without focusing Deny',async t=>{
  const f=fixture(t,{inspectApproval:async id=>({session_id:'session-1',approval_id:id,can_allow:true,display:{commands:[]}})});
  f.state.capabilities.add('approval.inspect');f.view();await Promise.resolve();
  const row=firstApproval(f),allow=row.querySelector('[aria-label="允许当前待审批操作"]');
  assert.equal(allow.disabled,false);allow.focus();f.state.approvals=[];f.view();
  assert.equal(firstApproval(f),row);assert.equal(allow.disabled,true);assert.equal(document.activeElement,f.node('pending-approval-dock'));
});

for(const change of ['current','session','connection','logout'])test('automatic inspection 401 in '+change+' scope',async t=>{
  let fail;const handled=[],expired=Object.assign(Error('expired'),{status:401});
  const f=fixture(t,{inspectApproval:()=>new Promise((_,reject)=>{fail=reject;}),onApprovalReadError:error=>handled.push(error)});
  f.state.capabilities.add('approval.inspect');f.view();
  if(change==='session')f.state.session={id:'other'};
  if(change==='connection')f.state.connectionEpoch++;
  if(change==='logout')f.state.authenticated=false;
  fail(expired);await Promise.resolve();
  assert.deepEqual(handled,change==='current'?[expired]:[]);
  assert.doesNotMatch(firstApproval(f).textContent,/无法加载详情，可以重试/);
});

test('approval history routes a current 401 once without automatic retry',async t=>{
  const handled=[],expired=Object.assign(Error('expired'),{status:401});let calls=0;
  const f=fixture(t,{loadApprovalHistory:async()=>{calls++;throw expired;},onApprovalReadError:error=>handled.push(error)});
  f.state.capabilities.add('approval.window');f.node('approvals-panel').open=true;f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.deepEqual(handled,[expired]);assert.equal(calls,1);
});

test('a same-scope summary update keeps a collapsed fallback inspection without a second request', async t => {
  const calls=[];
  const f=fixture(t,{inspectApproval:async id=>{
    calls.push(id);
    return {session_id:'session-1',approval_id:id,can_allow:true,display:{commands:[{command:'printf fallback',execution_boundary:'host_no_os_sandbox'}]}};
  }});
  f.state.capabilities.add('approval.inspect');
  const record=f.state.approvals[0];
  f.state.approvals=[];
  f.view();
  const fallback=firstApproval(f);
  await fallback.querySelector('button').onclick();
  assert.ok(fallback.querySelector('.approval-command'));
  assert.equal(firstApproval(f).querySelector('[aria-label="允许当前待审批操作"]').disabled,false);
  fallback.querySelector('button').onclick();
  assert.equal(fallback.querySelector('.approval-operation').hidden,true);
  f.state.approvals=[record];
  f.view();
  const rebuilt=firstApproval(f);
  assert.equal(rebuilt,fallback,'the real summary hydrates the existing card');
  assert.match(rebuilt.textContent,/来源：人工审批/);
  assert.ok(rebuilt.querySelector('.approval-command'),'the loaded operation survives the summary update');
  assert.equal(rebuilt.querySelector('.approval-operation').hidden,true,'the manual collapse survives the summary update');
  assert.equal(rebuilt.querySelector('button').textContent,'展开操作详情');
  assert.deepEqual(calls,['approval-1'],'the summary update never re-requests the detail');
  assert.equal(rebuilt.querySelector('[aria-label="允许当前待审批操作"]').disabled,false);
  rebuilt.querySelector('button').onclick();
  assert.equal(rebuilt.querySelector('.approval-operation').hidden,false,'the retained snapshot re-expands without a request');
  f.state.session={id:'session-2'};
  f.view();
  assert.equal(firstApproval(f).querySelector('.approval-command'),null,'a session change still clears the sensitive detail');
  assert.equal(firstApproval(f).querySelector('[aria-label="允许当前待审批操作"]').disabled,true);
  f.state.session={id:'session-1'};
  f.view();
  assert.equal(firstApproval(f).querySelector('.approval-command'),null,'the cleared snapshot does not return with the old session');
  f.state.connectionEpoch+=1;
  f.view();
  const afterEpoch=firstApproval(f);
  assert.equal(afterEpoch.querySelector('.approval-command'),null,'a connection epoch change still clears the sensitive detail');
  assert.equal(afterEpoch.querySelector('[aria-label="允许当前待审批操作"]').disabled,true);
  assert.deepEqual(calls,['approval-1']);
});

test('a same-scope summary refresh keeps the automatic inspection without a second request', async t => {
  const calls=[];
  const f=fixture(t,{inspectApproval:async id=>{
    calls.push(id);
    return {session_id:'session-1',approval_id:id,can_allow:true,display:{commands:[{command:'printf auto',execution_boundary:'host_no_os_sandbox'}]}};
  }});
  f.state.capabilities.add('approval.inspect');
  f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  assert.deepEqual(calls,['approval-1']);
  const first=firstApproval(f);
  const reason=first.querySelector('textarea');reason.value='draft';reason.focus();
  f.state.approvals=[{...f.state.approvals[0],updated_at:'2026-11-02T00:00:06Z'}];
  f.view();
  const rebuilt=firstApproval(f);
  assert.equal(rebuilt,first,'the summary update preserves the existing card');
  assert.ok(rebuilt.querySelector('.approval-command'),'the automatic inspection survives the summary refresh');
  assert.deepEqual(calls,['approval-1'],'the summary refresh never re-requests the detail');
  assert.equal(document.activeElement,rebuilt.querySelector('textarea'));
  assert.equal(rebuilt.querySelector('textarea').value,'draft');
  assert.equal(rebuilt.querySelector('[aria-label="允许当前待审批操作"]').disabled,false);
});

for (const remember of [false,true]) test('network approval distinguishes one-time and session grants '+remember,async t=>{
  const decisions=[];
  const f=fixture(t,{inspectApproval:async approval_id=>({
    session_id:'session-1',approval_id,can_allow:true,can_remember_session:remember,
    display:{escalation:{scope:'network',justification:'fetch packages'},commands:[{
      executor:'bash',argv:['-c','cargo fetch'],cwd:'/repo',execution_boundary:'bubblewrap_writable_workspace',network_access:true
    }]},
  }),decide:(...args)=>decisions.push(args)});
  f.state.capabilities.add('approval.inspect');
  f.state.capabilities.add('approval.session_grant');
  f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  const row=firstApproval(f);
  assert.equal(descendants(row).find(n=>n.dataset?.decision==='allow').textContent,'仅允许本次');
  const button=descendants(row).find(n=>n.dataset?.decision==='allow_session');
  assert.equal(!!button,remember);
  if(remember){
    assert.equal(button.textContent,'本会话允许联网');
    assert.match(descendants(row).map(n=>n.textContent).join(' '),/领队和成员.*明确申请联网.*后台作业.*任意网络地址/);
    button.onclick();
    assert.deepEqual(decisions,[['approval-1',true,'',{rememberSession:true}]]);
  }
});

for(const remote of [false,true]) test('one-time host approval shows exact target and never offers a grant '+remote,async t=>{
  const decisions=[];
  const id=remote?'ssh:'+'x'.repeat(85)+'-dev':'local';
  const f=fixture(t,{inspectApproval:async approval_id=>({
    session_id:'session-1',approval_id,can_allow:true,can_remember_session:true,
    display:{
      tool_source:{kind:'workspace',id,location:remote?'remote':'local'},
      escalation:{scope:'host_once',justification:'检查宿主开发环境',host_uid:1009,timeout_ms:21500},
      commands:[{executor:'/usr/bin/bash',argv:['-c','pwd'],cwd:'/repo/src',execution_boundary:'host_no_os_sandbox',network_access:true}],
    },
  }),decide:(...args)=>decisions.push(args)});
  f.state.approvals[0].request={...f.state.approvals[0].request,tool:'command.execute',risk:'manual',risk_reasons:['command_escalated_host_once']};
  f.state.capabilities.add('approval.inspect');
  f.state.capabilities.add('approval.session_grant');
  f.view();
  for(let n=0;n<4;n++)await Promise.resolve();
  const row=firstApproval(f);
  const text=descendants(row).map(n=>n.textContent).join(' ');
  for(const label of [remote?'SSH 宿主机':'本机','单次沙箱外执行','UID 1009','21.5 秒','检查宿主开发环境','/usr/bin/bash','["-c","pwd"]','/repo/src']){
    assert.ok(text.includes(label),label);
  }
  if(remote)assert.ok(text.includes(id));
  assert.ok(!descendants(row).some(n=>n.dataset?.decision==='allow_session'));
  const allow=descendants(row).find(n=>n.dataset?.decision==='allow');
  assert.equal(allow.textContent,'仅本次在宿主执行');
  assert.equal(allow.getAttribute('aria-label'),allow.textContent);
  allow.onclick();
  assert.deepEqual(decisions,[['approval-1',true,'']]);
});

test('member host approval identifies the applicant before its summary arrives and switches by id', async t=>{
  const requests=[];
  const f=fixture(t,{inspectApproval:(id,{signal})=>new Promise(resolve=>requests.push({id,signal,resolve}))});
  f.state.capabilities.add('approval.inspect');
  f.state.capabilities.add('approval.session_grant');
  const member=(id,name)=>({member_id:id,member_name:name,tool:'command.execute',risk_reasons:['command_escalated_host_once']});
  const first=member('member-1','builder'),second=member('member-2','reviewer');
  const receipt=(id,applicant,script)=>({session_id:'session-1',approval_id:id,can_allow:true,display:{
    tool:applicant.tool,member_id:applicant.member_id,member_name:applicant.member_name,
    tool_source:{kind:'workspace',id:'ssh:build-box',location:'remote'},
    escalation:{scope:'host_once',justification:'检查远端开发环境',host_uid:1001,timeout_ms:30000},
    commands:[{executor:'sh',argv:['-c',script],cwd:'/repo',execution_boundary:'host_no_os_sandbox',network_access:true}],
  }});
  f.state.approvals=[];
  f.state.data.pending_approval_count=2;
  f.view();
  const row=firstApproval(f);
  const inspect=row.querySelector('button').onclick();
  requests[0].resolve(receipt('approval-1',first,'pwd'));
  await inspect;
  const decision=(row,key)=>descendants(row).find(node=>node.dataset?.decision===key);
  assert.equal(row.querySelector('.approval-title').textContent,'子智能体 builder · 运行命令');
  assert.equal(decision(row,'allow').disabled,false);
  f.state.approvals=[{id:'approval-1',status:'pending',request:first}];
  f.view();
  assert.equal(firstApproval(f),row);
  assert.equal(row.textContent.split('子智能体 builder').length,2);
  assert.equal(requests.length,1);
  row.querySelector('textarea').value='先核对目录';
  decision(row,'deny').onclick();
  f.state.data.pending_approval_id='approval-2';
  f.state.data.pending_approval_count=1;
  f.state.approvals=[{id:'approval-2',status:'pending',request:second},{id:'approval-1',status:'denied',request:first}];
  f.view();
  const next=firstApproval(f);
  assert.equal(next.querySelector('textarea').value,'');
  assert.equal(decision(next,'allow').disabled,true);
  assert.equal(requests[1].id,'approval-2');
  requests[1].resolve(receipt('approval-2',second,'git status'));
  await Promise.resolve();
  assert.match(next.textContent,/子智能体 reviewer.*ssh:build-box.*UID 1001.*检查远端开发环境.*git status.*\/repo/s);
  assert.doesNotMatch(next.textContent,/builder|pwd|先核对目录/);
  assert.equal(decision(next,'allow_session'),undefined);
  decision(next,'allow').onclick();
  assert.deepEqual(f.decisions,[{id:'approval-1',approved:false,reason:'先核对目录'},{id:'approval-2',approved:true,reason:''}]);
  assert.match(f.node('approvals-list').textContent,/子智能体 builder.*已拒绝/s);
});

test('late host details cannot enable the next member approval',async t=>{
  const requests=[];
  const f=fixture(t,{inspectApproval:(id,{signal})=>new Promise(resolve=>requests.push({id,signal,resolve}))});
  f.state.capabilities.add('approval.inspect');
  for(const id of ['build','test']){
    f.state.data.pending_approval_id=id;
    f.state.approvals=[{id,status:'pending',request:{tool:'command.execute',member_id:id,member_name:id}}];
    f.view();
  }
  assert.equal(requests[0].signal.aborted,true);
  requests[0].resolve({session_id:'session-1',approval_id:'build',can_allow:true,display:{
    member_id:'build',escalation:{scope:'host_once'},commands:[{command:'old command'}],
  }});
  await Promise.resolve();
  const row=firstApproval(f);
  assert.equal(row.querySelector('.approval-title').textContent,'子智能体 test · 运行命令');
  assert.equal(row.querySelector('.approval-command'),null);
  assert.equal(descendants(row).find(node=>node.dataset?.decision==='allow').disabled,true);
});

test('escalated command approval renders scope badge, masked-host boundary, network warning, and justification', async t => {
  const f = fixture(t, {
    inspectApproval: async id => ({
      session_id: 'session-1',
      approval_id: id,
      can_allow: true,
      can_remember_session: false,
      display: {
        description: '拉取外部依赖',
        escalation: {scope: 'host', justification: '需要访问宿主机缓存目录并联网下载依赖'},
        commands: [{
          executor: '/usr/bin/bash',
          argv: ['-c', 'cargo fetch'],
          cwd: '/home/dev/repo',
          execution_boundary: 'bubblewrap_masked_host',
          network_access: true,
        }],
      },
    }),
  });
  f.state.approvals = [{
    ...f.state.approvals[0],
    request: {
      ...f.state.approvals[0].request,
      tool: 'command.execute',
      risk: 'manual',
      risk_reasons: ['command_escalated_host'],
    },
  }];
  f.state.capabilities.add('approval.inspect');
  f.state.capabilities.add('approval.session_grant');
  f.view();
  for (let n = 0; n < 4; n++) await Promise.resolve();
  const row = firstApproval(f);
  const text = descendants(row).map(n => n.textContent).join('\n');
  assert.match(text, /单次宿主机提权/);
  assert.match(text, /提权范围：单次宿主机提权（保留敏感目录与受保护路径屏蔽，无工作区路径隔离）/);
  assert.match(text, /模型申请理由（仅供参考）：需要访问宿主机缓存目录并联网下载依赖/);
  assert.match(text, /Bubblewrap 宿主机提权隔离/);
  assert.equal(row.querySelector('[data-decision="allow_session"]'), null, 'escalated approval must never offer remember_session');
});

for(const [boundary, label] of [
  ['bubblewrap_bash_workspace_repositories','子仓库'],
  ['bubblewrap_project_files','项目敏感文件'],
  ['bubblewrap_project_files_and_git','项目敏感文件和子仓库'],
]) test('session approval names the granted workspace access '+boundary, async t => {
  const f = fixture(t, {inspectApproval: async approval_id => ({
    session_id:'session-1',approval_id,can_allow:true,can_remember_session:true,
    display:{commands:[{executor:'bash',argv:['-c','git status'],cwd:'/repo',
      execution_boundary:boundary,network_access:false}]},
  })});
  f.state.capabilities.add('approval.inspect');
  f.state.capabilities.add('approval.session_grant');
  f.view();
  for (let n=0;n<4;n++) await Promise.resolve();
  const row = firstApproval(f);
  assert.ok(descendants(row).some(node => node.textContent === '本会话允许读写'+label));
  if(label.includes('敏感文件'))assert.match(descendants(row).map(n=>n.textContent).join(' '),/敏感文件和目录.*\.env.*\.npmrc.*输出可能发送给模型/);
});

