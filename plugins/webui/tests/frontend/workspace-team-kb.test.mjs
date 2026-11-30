import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {createState} from '../../static/state.mjs';
import {createWorkspaceView,workspaceSupported,WORKSPACE_CAPABILITIES,validateWorkspaceDir} from '../../static/views/workspace-settings.mjs';
import {createTeamView,teamSupported,TEAM_CAPABILITIES} from '../../static/views/team.mjs';
import {createKbView,kbSupported,KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE,KB_MERGE,KB_MERGE_APPLY} from '../../static/views/kb.mjs';
import {readFileSync} from 'node:fs';
import {createPluginStatusView,pluginStatusSupported,pluginRestartSupported,pluginRestartAvailable} from '../../static/views/plugin-status.mjs';
import {scrollTabIntoStrip} from '../../static/views/settings.mjs';
import {candidateFixtures,candidateContentFixtures,candidatePlanFixture,candidateMappedPlanFixture,candidateReviewFixtures,candidateApplyFixture,candidateId,candidateSummary} from './kb-merge-candidate-fixtures.mjs';
import {ORGANIZATION_CAPABILITIES,ORGANIZE,ORGANIZATION_GET,ORGANIZATION_LIST} from '../../static/views/kb-organization.mjs';
import {organizationRecord,completedOrganization,organizationPage,organizationSelection} from './kb-organization-fixtures.mjs';

function fixture(t, caps, handler, session = {id:'session-1'}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created, {value:'', disabled:false, hidden:false, checked:false, open:false, maxLength:0});
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const original = Object.getOwnPropertyDescriptor(globalThis, 'document');
  const originalConfirm = Object.getOwnPropertyDescriptor(globalThis, 'confirm');
  Object.defineProperty(globalThis, 'document', {configurable:true, value:{
    createElement: tag => new Node(tag), createElementNS: (_namespace, tag) => new Node(tag),
    createTextNode: value => new Node('#text', String(value)),
    getElementById: id => node(id), activeElement: null,
  }});
  globalThis.confirm = () => true;
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'document', original); else delete globalThis.document;
    if (originalConfirm) Object.defineProperty(globalThis, 'confirm', originalConfirm); else delete globalThis.confirm;
  });
  const state = createState(); state.authenticated = true; state.session = session;
  state.capabilities = new Set(caps);
  const calls = [];
  const rpc = {async call(method, params) { calls.push({method, params}); return handler(method, params, calls); }};
  return {state, rpc, calls, node, nodes};
}

function kbBaseReply(method, params, item = {id:'item-1',category_id:'cat-1',title:'Old title',body:'old body',process:'p',structure:'s',relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:['Tag One'],related_labels:['label']}) {
  if (method === 'grant.list') return {grants:[]};
  if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},counts:{categories:1,tags:1,items:1,active_items:1,draft_items:0,evidence:0,relations:0,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
  if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
  if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag One',revision:1}]};
  if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[{...item,tags:[...item.tags]}]};
  if (method === 'kb.item.get') return {scope:params.scope,item:{...item,tags:[...item.tags],evidence:[],relations:[],revisions:[]}};
  return undefined;
}
function proposalBase(id = 'prop-1', overrides = {}) {
  return {scope:'workspace',id,target_item_id:'item-1',base_revision:2,candidate:{title:'New title'},
    candidate_digest:'digest-' + id,reason:'review reason',status:'pending_review',revision:1,
    created_by:'leader',created_at:'now',reviewed_by:null,reviewed_at:null,review_note:null,
    applied_revision:null,result:null,error:null,operation_id:null,...overrides};
}

test('active settings tab scrolls inside the strip without moving the page', () => {
  const strip = {hidden:false, scrollLeft:0, getBoundingClientRect:() => ({left:0, right:300})};
  const outside = {hidden:false, getBoundingClientRect:() => ({left:320, right:420, width:100})};
  assert.equal(scrollTabIntoStrip(strip, outside), true);
  assert.equal(strip.scrollLeft, 120);
  strip.scrollLeft = 80;
  const inside = {hidden:false, getBoundingClientRect:() => ({left:120, right:220, width:100})};
  assert.equal(scrollTabIntoStrip(strip, inside), false);
  strip.scrollLeft = 100;
  const left = {hidden:false, getBoundingClientRect:() => ({left:-20, right:80, width:100})};
  assert.equal(scrollTabIntoStrip(strip, left), true);
  assert.equal(strip.scrollLeft, 80);
});

test('workspace settings are RPC-only, restart-only and CAS guarded', async t => {
  const f = fixture(t, WORKSPACE_CAPABILITIES, (method, params) => {
    if (method === 'workspace.settings.get') return {effective:{workspace_dir:'/srv/base'}, current:{workspace_dir:'/srv/base'},
      source:'config', revision:0, restart_required:true, warnings:[], limits:{max_path_bytes:8192}, apply:{workspace:'restart_required'}};
    if (method === 'workspace.settings.save') return {effective:{workspace_dir:params.workspace_dir}, current:{workspace_dir:'/srv/base'},
      source:'settings', revision:1, restart_required:true, warnings:[], limits:{max_path_bytes:8192}, apply:{workspace:'restart_required'}};
    if (method === 'workspace.settings.reset') return {effective:{workspace_dir:'/srv/base'}, current:{workspace_dir:'/srv/base'},
      source:'config', revision:0, restart_required:true, warnings:[], limits:{max_path_bytes:8192}, apply:{workspace:'restart_required'}};
    throw new Error('unexpected ' + method);
  });
  assert.equal(workspaceSupported(f.state), true);
  const view = createWorkspaceView(f.state, {rpc:f.rpc, onStatus:(_text, _kind) => {}});
  await view.load();
  assert.equal(f.node('settings-workspace-effective').textContent, '/srv/base');
  assert.equal(f.node('settings-workspace-current').textContent, '/srv/base');
  f.node('settings-workspace-dir').value = '/srv/next';
  f.node('settings-workspace-dir').oninput();
  assert.equal(view.hasDirty(), true);
  await view.save();
  const save = f.calls.find(call => call.method === 'workspace.settings.save');
  assert.deepEqual(save.params, {workspace_dir:'/srv/next', expected_revision:0});
  assert.equal(f.node('settings-workspace-current').textContent, '/srv/base');
  assert.equal(f.node('settings-workspace-effective').textContent, '/srv/next');
  assert.match(f.node('settings-workspace-pending').textContent, /重启/);
  await view.reset();
  assert.equal(f.calls.filter(call => call.method === 'workspace.settings.reset')[0].params.expected_revision, 1);
  assert.equal(f.node('settings-workspace-effective').textContent, '/srv/base');
  assert.deepEqual(validateWorkspaceDir('relative/path'), ['工作区目录必须是 Core 主机上的绝对路径']);
  assert.deepEqual(validateWorkspaceDir('/srv/ok'), []);
});

test('workspace configuration conflicts are not mislabeled as another-window revision writes', async t => {
  let mode = 'configuration';
  const statuses = [];
  const f = fixture(t, WORKSPACE_CAPABILITIES, (method, params) => {
    if (method === 'workspace.settings.get') return {effective:{workspace_dir:'/srv/base'}, current:{workspace_dir:'/srv/base'},
      source:'config', revision:3, restart_required:true, warnings:[], limits:{max_path_bytes:8192}, apply:{workspace:'restart_required'}};
    if (method === 'workspace.settings.save') {
      const error = new Error(mode === 'configuration' ? 'workspace rejected by policy' : 'workspace revision changed');
      error.code = -32020;
      error.data = {code: mode === 'configuration' ? 'workspace_unavailable' : 'workspace_settings_revision_mismatch'};
      throw error;
    }
    throw new Error('unexpected ' + method);
  });
  const view = createWorkspaceView(f.state, {rpc:f.rpc, onStatus:(text, kind) => {
    statuses.push({text, kind}); f.node('settings-workspace-status').textContent = text;
  }});
  await view.load();
  f.node('settings-workspace-dir').value = '/srv/next';
  f.node('settings-workspace-dir').oninput();
  assert.equal(await view.save(), false);
  assert.match(f.node('settings-workspace-status').textContent, /workspace rejected by policy/);
  assert.doesNotMatch(f.node('settings-workspace-status').textContent, /其他窗口/);
  assert.equal(view.hasDirty(), true);
  mode = 'revision';
  assert.equal(await view.save(), false);
  assert.match(f.node('settings-workspace-status').textContent, /其他窗口/);
  assert.equal(f.node('settings-workspace-dir').value, '/srv/next');
});

test('plugin status renders read-only snapshots and never synthesizes lifecycle controls', async t => {
  const f = fixture(t, ['plugin.status'], (method) => {
    if (method === 'plugin.status') return {plugins:[{instance_id:'plugin-1',name:'Demo',type:'stdio',
      endpoint:'[redacted]',authentication:'[redacted]',state:'running',
      restart_attempt:0,capacity:{used:1,limit:4,available:3}}],state:'running',
      capacity:{used:1,limit:4,available:3},read_only:true};
    throw new Error('unexpected ' + method);
  });
  assert.equal(pluginStatusSupported(f.state), true);
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:(_text, _kind) => {}});
  assert.equal(await view.load(), true);
  assert.match(f.node('settings-plugin-status-summary').textContent, /只读快照：是/);
  assert.match(f.node('settings-plugin-list').textContent, /Demo/);
  assert.match(f.node('settings-plugin-list').textContent, /已由 Core 脱敏/);
  assert.equal(f.node('settings-plugin-status-refresh').disabled, false);
  assert.equal(f.calls.filter(call => call.method === 'plugin.status').length, 1);
});

test('kb view loads summary/items and grants global access through RPC only', async t => {
  const f = fixture(t, KB_CAPABILITIES, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'grant.grant') return {grants:[{grant_id:'grant-1',subject:'client',scope:'read',target:'global',created_at:'now',created_by:'client'}]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:5,limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},counts:{categories:1,tags:0,items:1,active_items:0,draft_items:1,evidence:0,relations:0,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[{id:'item-1',category_id:'cat-1',title:'Item',status:'draft',confidence:0.5,revision:1,tags:[],related_labels:[]}]};
    throw new Error('unexpected ' + method);
  });
  assert.equal(kbSupported(f.state), true);
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:(_text, _kind) => {}});
  assert.equal(await view.load(), true);
  assert.match(f.node('settings-kb-summary').textContent, /范围：workspace/);
  assert.match(f.node('settings-kb-items').textContent, /Item/);
  assert.equal(f.node('settings-kb-grant-read').disabled, false);
  f.node('settings-kb-grant-read').onclick();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.calls.some(call => call.method === 'grant.grant' && call.params.scopes.includes('read')), true);
  assert.equal(f.calls.some(call => call.method === 'kb.item.get'), false);
});

test('plugin failed state is terminal, shows restart_attempt and no old endpoint cards', async t => {
  const f = fixture(t, ['plugin.status'], (method) => {
    if (method === 'plugin.status') return {plugins:[],state:'failed',restart_attempt:3,
      capacity:{used:1,limit:4,available:3},read_only:true};
    throw new Error('unexpected ' + method);
  });
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:(_text, _kind) => {}});
  assert.equal(await view.load(), true);
  assert.match(f.node('settings-plugin-status-summary').textContent, /状态：失败/);
  assert.equal(view.response().state, 'failed');
  const details = descendants(f.node('settings-plugin-list')).find(node => node.tagName === 'DETAILS');
  assert.match(details.textContent, /state=failed/);
  assert.match(f.node('settings-plugin-status-summary').textContent, /重启次数：3/);
  assert.match(f.node('settings-plugin-list').textContent, /重启次数已耗尽/);
  assert.equal(descendants(f.node('settings-plugin-list')).some(node => node.className.includes('settings-plugin-item')), false);
  assert.doesNotMatch(f.node('settings-plugin-list').textContent, /接入地址：/);
});



test('kb tag names map to UUIDs on create/open/update and keep names visible', async t => {
  const created = [], updated = []; let tagRows = [];
  const item = {id:'item-1',category_id:'cat-1',title:'Tagged item',body:'body',process:'p',structure:'s',
    relation_summary:'r',status:'draft',confidence:0.5,revision:1,tags:['Tag One'],related_labels:[]};
  const f = fixture(t, KB_CAPABILITIES, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:5,limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},counts:{categories:1,tags:1,items:1,active_items:0,draft_items:1,evidence:0,relations:0,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[...tagRows]};
    if (method === 'kb.tag.create') { const tag={id:'tag-1',name:params.name,revision:1}; tagRows=[tag]; return {scope:params.scope,tag}; }
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[item]};
    if (method === 'kb.item.get') return {scope:params.scope,item:{...item,tags:['Tag One']}};
    if (method === 'kb.item.create') { created.push(params); return {item:{...item,tags:['Tag One']}}; }
    if (method === 'kb.item.update') { updated.push(params); return {item:{...item,tags:['Tag One']}}; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-tag-name').value = 'Tag One';
  f.node('settings-kb-tag-create').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.tag.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(f.node('settings-kb-tags').textContent, /Tag One/);
  f.node('settings-kb-item-category').value = 'cat-1';
  f.node('settings-kb-item-title').value = 'Tagged item';
  f.node('settings-kb-item-tags').value = 'Tag One';
  f.node('settings-kb-item-create').onclick();
  for (let i = 0; i < 40 && !created.length; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(created.length, 1);
  assert.deepEqual(created[0].tags, ['tag-1']);
  assert.equal(Object.hasOwn(created[0], 'confidence'), false);
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const open = descendants(f.node('settings-kb-items')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  assert.ok(open);
  open.onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-tags').value !== 'tag-1'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-item-tags').value, 'tag-1');
  assert.match(f.node('settings-kb-items').textContent, /Tag One/);
  f.node('settings-kb-item-update').onclick();
  for (let i = 0; i < 40 && !updated.length; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(updated.length, 1);
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.deepEqual(updated[0].tags, ['tag-1']);
  assert.equal(Object.hasOwn(updated[0], 'confidence'), true, 'selected confidence is a real edit value');
  assert.match(f.node('settings-kb-items').textContent, /Tag One/);
});

test('team message panel keeps newest 100 and exposes list read failure', async t => {
  const many = Array.from({length:105}, (_, index) => ({id:'m-' + (index + 1),content:'msg ' + (index + 1),
    sender_member_id:'member-1',recipient_member_id:null,role:'assistant',created_at:String(index + 1)}));
  let failing = false;
  const f = fixture(t, TEAM_CAPABILITIES, (method, params) => {
    if (method === 'team.get') return {session_id:params.session_id, team:{id:'team-1'}, leader:null,
      members:[{id:'member-1',name:'Lead',role:'leader',status:'active',context:'',revision:1}],
      tasks:[], board:{entries:[],locks:[]}, plan:{session_id:params.session_id,revision:0,items:[]},
      capabilities:{single_turn:true,tools:false,auto_dispatch:false,queue_stealing:true,await:false,auto_wake:false}};
    if (method === 'team.message.list') { if (failing) throw new Error('message backend unavailable'); return many; }
    throw new Error('unexpected ' + method);
  });
  const events = [];
  const view = createTeamView(f.state, {rpc:f.rpc, onStatus:(value, kind) => events.push({value, kind})});
  assert.equal(await view.load(), true);
  const cards = f.node('settings-team-messages').children;
  assert.equal(cards.length, 100);
  assert.match(cards[0].textContent, /msg 105/);
  assert.match(cards[99].textContent, /msg 6/);
  assert.doesNotMatch(f.node('settings-team-messages').textContent, /msg 1/);
  failing = true;
  assert.equal(await view.load(), true);
  assert.equal(events.at(-1).kind, 'is-error');
  assert.match(events.at(-1).value, /消息列表读取失败/);
  assert.match(f.node('settings-team-messages').textContent, /读取失败/);
  assert.doesNotMatch(f.node('settings-team-messages').textContent, /暂无团队消息/);
});

test('relation creation omits confidence so Core defaults apply', async t => {
  let relation = null;
  const item = {id:'item-1',category_id:'cat-1',title:'Item',body:'',process:'p',structure:'s',relation_summary:'r',
    status:'draft',confidence:0.5,revision:1,tags:[],related_labels:[],evidence:[],relations:[],revisions:[]};
  const f = fixture(t, KB_CAPABILITIES, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:5,limits:{},usage:{},counts:{},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:2,offset:0,limit:50,items:[item,{...item,id:'item-2',title:'Other'}]};
    if (method === 'kb.item.get') return {scope:params.scope,item:{...item,relations:[]}};
    if (method === 'kb.relation.create') { relation = params; return {relation:{id:'rel-1'}}; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const open = descendants(f.node('settings-kb-items')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  open.onclick();
  for (let i = 0; i < 30 && f.node('settings-kb-relation-to').value !== 'item-2'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-relation-to').value = 'item-2';
  f.node('settings-kb-relation-process').value = 'process';
  f.node('settings-kb-relation-structure').value = 'structure';
  f.node('settings-kb-relation-create').onclick();
  for (let i = 0; i < 30 && !relation; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.ok(relation);
  assert.equal(Object.hasOwn(relation, 'confidence'), false);
});



test('kb category rename and move send scope/id/CAS and show depth errors', async t => {
  const calls = [], statuses = [];
  let failDepth = false;
  const f = fixture(t, KB_CAPABILITIES, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:5,limits:{},usage:{},counts:{categories:2},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[
      {id:'cat-1',parent_id:null,name:'Parent',depth:1,revision:2},
      {id:'cat-2',parent_id:'cat-1',name:'Child',depth:2,revision:3},
    ]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,items:[],total:0,offset:0,limit:20};
    if (method === 'kb.category.rename') { calls.push({method,params}); return {scope:params.scope,category:{id:params.id,name:params.name,parent_id:'cat-1',depth:2,revision:params.expected_revision+1}}; }
    if (method === 'kb.category.move') {
      calls.push({method,params});
      if (failDepth) throw Object.assign(new Error('moving the category would exceed the depth limit'), {code:'INVALID_PARAMS',data:{code:'kb_category_depth'}});
      return {scope:params.scope,category:{id:params.id,name:'Child',parent_id:params.parent_id,depth:1,revision:params.expected_revision+1}};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:(value, kind) => statuses.push({value, kind})});
  assert.equal(await view.load(), true);
  f.node('settings-kb-category-select').value = 'cat-2';
  f.node('settings-kb-category-select').onchange();
  f.node('settings-kb-category-rename-name').value = 'Renamed';
  f.node('settings-kb-category-rename').onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.category.rename'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const rename = calls.find(call => call.method === 'kb.category.rename');
  assert.deepEqual(rename.params, {scope:'workspace',id:'cat-2',name:'Renamed',expected_revision:3});
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-category-select').value = 'cat-2';
  f.node('settings-kb-category-select').onchange();
  f.node('settings-kb-category-move-parent').value = '';
  f.node('settings-kb-category-move').onclick();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.category.move').length < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  const move = calls.find(call => call.method === 'kb.category.move');
  assert.deepEqual(move.params, {scope:'workspace',id:'cat-2',parent_id:null,expected_revision:3});
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  failDepth = true;
  f.node('settings-kb-category-select').value = 'cat-2';
  f.node('settings-kb-category-select').onchange();
  f.node('settings-kb-category-move').onclick();
  for (let i = 0; i < 40 && !statuses.some(event => event.kind === 'is-error' && event.value.includes('最多 3 层')); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const failure = statuses.find(event => event.kind === 'is-error' && event.value.includes('最多 3 层'));
  assert.ok(failure);
  assert.equal(calls.filter(call => call.method === 'kb.category.move').length, 2);
});



test('kb tag/category filters and pagination keep UUIDs, totals and selected item', async t => {
  const calls = [];
  const all = Array.from({length:25}, (_, i) => ({id:'item-' + i,category_id:'cat-1',title:'Item ' + i,
    status:'draft',confidence:0.5,revision:1,tags:['Tag One'],related_labels:[],evidence:[],relations:[],revisions:[]}));
  const page = (offset, limit) => ({scope:'workspace',items:all.slice(offset, offset + limit),
    total:all.length, offset, limit});
  const f = fixture(t, KB_CAPABILITIES, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:5,limits:{},usage:{},counts:{categories:1,tags:1,items:25},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag One',revision:1}]};
    if (method === 'kb.item.list') {
      calls.push({method,params});
      const offset = Number.isInteger(params.offset) ? params.offset : 0;
      const limit = Number.isInteger(params.limit) ? params.limit : 20;
      return page(offset, limit);
    }
    if (method === 'kb.item.get') return {scope:params.scope,item:all.find(item => item.id === params.id)};
    if (method === 'kb.search') {
      calls.push({method,params});
      const offset = Number.isInteger(params.offset) ? params.offset : 0;
      const limit = Number.isInteger(params.limit) ? params.limit : 20;
      return {scope:params.scope,total:all.length,offset,limit,
        hits:all.slice(offset, offset + limit).map(item => ({id:item.id,title:item.title,snippet:'snippet',score:1,tags:['Tag One']}))};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  let listCalls = calls.filter(call => call.method === 'kb.item.list');
  assert.equal(listCalls.length, 1);
  assert.equal(Object.hasOwn(listCalls[0].params, 'offset'), false);
  assert.equal(Object.hasOwn(listCalls[0].params, 'limit'), false);
  assert.match(f.node('settings-kb-item-page-info').textContent, /1–20.*25/);
  assert.equal(f.node('settings-kb-item-prev').disabled, true);
  assert.equal(f.node('settings-kb-item-next').disabled, false);
  // Open an item, then page away: the selected detail must stay usable.
  const open = descendants(f.node('settings-kb-items')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  open.onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-detail').hidden !== false; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-item-detail').hidden, false);
  assert.equal(f.node('settings-kb-item-prev').disabled, true);
  f.node('settings-kb-item-next').onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-page-info').textContent.includes('1–20'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  listCalls = calls.filter(call => call.method === 'kb.item.list');
  assert.equal(listCalls.at(-1).params.offset, 20);
  assert.match(f.node('settings-kb-item-page-info').textContent, /21–25.*25/);
  assert.match(f.node('settings-kb-item-page-info').textContent, /当前页 5 条/);
  assert.equal(f.node('settings-kb-item-next').disabled, true);
  assert.equal(f.node('settings-kb-item-prev').disabled, false);
  assert.equal(f.node('settings-kb-item-detail').hidden, false);
  const beforeBoundary = calls.filter(call => call.method === 'kb.item.list').length;
  f.node('settings-kb-item-next').onclick();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(calls.filter(call => call.method === 'kb.item.list').length, beforeBoundary);
  f.node('settings-kb-item-page-size').value = '10';
  f.node('settings-kb-item-page-size').onchange();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.item.list').length < beforeBoundary + 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  listCalls = calls.filter(call => call.method === 'kb.item.list');
  assert.equal(listCalls.at(-1).params.limit, 10);
  assert.equal(Object.hasOwn(listCalls.at(-1).params, 'offset'), false);
  assert.match(f.node('settings-kb-item-page-info').textContent, /1–10/);
  f.node('settings-kb-item-filter-category').value = 'cat-1';
  f.node('settings-kb-item-filter-category').onchange();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.item.list').length < beforeBoundary + 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  listCalls = calls.filter(call => call.method === 'kb.item.list');
  assert.equal(listCalls.at(-1).params.category_id, 'cat-1');
  assert.equal(Object.hasOwn(listCalls.at(-1).params, 'offset'), false);
  assert.equal(f.node('settings-kb-item-detail').hidden, false);
  f.node('settings-kb-item-tag-filter').value = 'Tag One';
  f.node('settings-kb-item-filter-apply').onclick();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.item.list').length < beforeBoundary + 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  listCalls = calls.filter(call => call.method === 'kb.item.list');
  assert.deepEqual(listCalls.at(-1).params.tag_ids, ['tag-1']);
  assert.equal(f.node('settings-kb-item-detail').hidden, false);
  f.node('settings-kb-item-tag-filter').value = 'Unknown tag';
  f.node('settings-kb-item-filter-apply').onclick();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.item.list').length < beforeBoundary + 4; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  listCalls = calls.filter(call => call.method === 'kb.item.list');
  assert.deepEqual(listCalls.at(-1).params.tag_ids, ['Unknown tag']);
  // Search pagination starts with Core defaults, then uses explicit offsets.
  f.node('settings-kb-search-query').value = 'Item';
  f.node('settings-kb-search-tag-filter').value = 'Tag One';
  f.node('settings-kb-search').onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.search'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  let searchCalls = calls.filter(call => call.method === 'kb.search');
  assert.deepEqual(searchCalls[0].params.tag_ids, ['tag-1']);
  assert.equal(f.node('settings-kb-item-detail').hidden, false);
  assert.equal(Object.hasOwn(searchCalls[0].params, 'offset'), false);
  assert.equal(Object.hasOwn(searchCalls[0].params, 'limit'), false);
  assert.match(f.node('settings-kb-search-page-info').textContent, /1–20.*25/);
  f.node('settings-kb-search-next').onclick();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.search').length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  searchCalls = calls.filter(call => call.method === 'kb.search');
  assert.equal(searchCalls.at(-1).params.offset, 20);
  assert.match(f.node('settings-kb-search-page-info').textContent, /21–25/);
  assert.match(f.node('settings-kb-search-page-info').textContent, /当前页 5 条/);
  assert.equal(f.node('settings-kb-search-next').disabled, true);
  f.node('settings-kb-search-category').value = 'cat-1';
  f.node('settings-kb-search-category').onchange();
  f.node('settings-kb-search').onclick();
  for (let i = 0; i < 40 && calls.filter(call => call.method === 'kb.search').length < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  searchCalls = calls.filter(call => call.method === 'kb.search');
  assert.equal(searchCalls.at(-1).params.category_id, 'cat-1');
  assert.equal(Object.hasOwn(searchCalls.at(-1).params, 'offset'), false);
  // Scope changes are a fresh search: old UUID filters and last-page metadata
  // must not leak into the newly selected scope through preserved DOM values.
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.observe.summary' && call.params.scope === 'global'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-search-query').value, '');
  assert.equal(f.node('settings-kb-search-category').value, '');
  assert.equal(f.node('settings-kb-search-tag-filter').value, '');
  assert.equal(f.node('settings-kb-search-page-info').textContent, '无结果');
  f.node('settings-kb-search-query').value = 'fresh';
  f.node('settings-kb-search').onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.search' && call.params.scope === 'global'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  searchCalls = calls.filter(call => call.method === 'kb.search');
  assert.equal(searchCalls.at(-1).params.scope, 'global');
  assert.equal(searchCalls.at(-1).params.category_id, null);
  assert.deepEqual(searchCalls.at(-1).params.tag_ids, []);
  assert.equal(Object.hasOwn(searchCalls.at(-1).params, 'offset'), false);
});





test('missing auto_wake is shown as unavailable, not false', async t => {
  const f = fixture(t, TEAM_CAPABILITIES, (method, params) => {
    if (method === 'team.get') return {session_id:params.session_id,team:null,leader:null,members:[],tasks:[],
      board:{entries:[],locks:[]},plan:null,
      capabilities:{queue_stealing:true}};
    if (method === 'team.message.list') return [];
    throw new Error('unexpected ' + method);
  });
  const view = createTeamView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const summary = f.node('settings-team-capabilities').textContent;
  for (const label of ['单轮', '工具', '自动派发', 'await', '自动唤醒']) {
    assert.match(summary, new RegExp(label + ' 不可得'));
  }
  assert.doesNotMatch(summary, /自动唤醒 否/);
  assert.deepEqual(f.calls.map(call => call.method).sort(), ['team.get','team.message.list']);
});





test('kb review queue creates, diffs, approves and rejects without item.update', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  let item = {id:'item-1',category_id:'cat-1',title:'Old title',body:'old body',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:['Tag One'],related_labels:['label']};
  const proposals = [
    {scope:'workspace',id:'prop-1',target_item_id:'item-1',base_revision:2,
      candidate:{title:'New title',tags:['tag-1'],related_labels:['new label']},
      candidate_digest:'digest-1',reason:'review reason',status:'pending_review',revision:1,
      created_by:'leader',created_at:'now',reviewed_by:null,reviewed_at:null,review_note:null,
      applied_revision:null,result:null,error:null,operation_id:null},
    {scope:'workspace',id:'prop-2',target_item_id:'item-1',base_revision:2,
      candidate:{title:'',body:'<img src=x onerror=alert(1)>'},
      candidate_digest:'digest-2',reason:'<script>alert(1)</script>',status:'pending_review',revision:1,
      created_by:'leader',created_at:'now',reviewed_by:null,reviewed_at:null,review_note:null,
      applied_revision:null,result:null,error:null,operation_id:null},
  ];
  const calls = [];
  const f = fixture(t, caps, (method, params) => {
    calls.push({method, params});
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},counts:{categories:1,tags:1,items:1,active_items:1,draft_items:0,evidence:0,relations:0,revisions:0},warnings:[],capabilities:caps};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag One',revision:1}]};
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[{...item,tags:[...item.tags]}]};
    if (method === 'kb.item.get') return {scope:params.scope,item:{...item,tags:[...item.tags],evidence:[],relations:[],revisions:[]}};
    if (method === 'kb.proposal.list') {
      const status = params.status ? proposals.filter(p => p.status === params.status) : proposals.slice();
      const offset = Number.isInteger(params.offset) ? params.offset : 0;
      const limit = Number.isInteger(params.limit) ? params.limit : 20;
      return {scope:'workspace',total:status.length,offset,limit,proposals:status.slice(offset, offset + limit)};
    }
    if (method === 'kb.proposal.get') {
      const proposal = proposals.find(p => p.id === params.proposal_id);
      if (!proposal) throw Object.assign(new Error('not found'), {data:{scope:'workspace',code:'kb_proposal_not_found'}});
      return {scope:'workspace',proposal};
    }
    if (method === 'kb.proposal.create') {
      const proposal = {scope:'workspace',id:'prop-3',target_item_id:params.target_item_id,
        base_revision:params.base_revision,candidate:params.candidate,candidate_digest:'digest-3',
        reason:params.reason,status:'pending_review',revision:1,created_by:'leader',created_at:'now',
        reviewed_by:null,reviewed_at:null,review_note:null,applied_revision:null,result:null,error:null,operation_id:null};
      proposals.push(proposal);
      return {scope:'workspace',proposal};
    }
    if (method === 'kb.proposal.approve') {
      const proposal = proposals.find(p => p.id === params.proposal_id);
      const updated = {...proposal,status:'approved',revision:2,applied_revision:3,
        reviewed_by:'user',reviewed_at:'now',result:{item_id:'item-1',revision:3}};
      Object.assign(proposal, updated);
      item = {...item,title:proposal.candidate.title ?? item.title,revision:3};
      return {scope:'workspace',proposal:updated,item:{...item,tags:[...item.tags],evidence:[],relations:[],revisions:[]}};
    }
    if (method === 'kb.proposal.reject') {
      const proposal = proposals.find(p => p.id === params.proposal_id);
      const updated = {...proposal,status:'rejected',revision:2,reviewed_by:'user',reviewed_at:'now',review_note:params.reason};
      Object.assign(proposal, updated);
      return {scope:'workspace',proposal:updated};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const firstList = calls.find(call => call.method === 'kb.proposal.list');
  assert.deepEqual(firstList.params, {scope:'workspace',status:'pending_review'});
  assert.match(f.node('settings-kb-review-list').textContent, /New title/);
  assert.match(f.node('settings-kb-review-list').textContent, /<script>alert\(1\)<\/script>/);
  const reviewTags = descendants(f.node('settings-kb-review-list')).map(node => node.tagName);
  assert.equal(reviewTags.includes('SCRIPT'), false);
  const openButtons = descendants(f.node('settings-kb-review-list')).filter(node => node.tagName === 'BUTTON');
  assert.ok(openButtons.length >= 2);
  openButtons[0].onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(f.node('settings-kb-review-diff').textContent, /当前：Old title/);
  assert.match(f.node('settings-kb-review-diff').textContent, /候选：New title/);
  assert.match(f.node('settings-kb-review-diff').textContent, /当前：Tag One/);
  assert.match(f.node('settings-kb-review-diff').textContent, /候选：Tag One/);
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.proposal.approve'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const approve = calls.find(call => call.method === 'kb.proposal.approve');
  assert.deepEqual(approve.params, {scope:'workspace',proposal_id:'prop-1',expected_revision:1});
  assert.equal(calls.some(call => call.method === 'kb.item.update'), false);
  assert.match(f.node('settings-kb-review-detail-status').textContent, /./);
  assert.equal(f.node('settings-kb-review-list').textContent.includes('New title'), false, 'pending filter drops approved row');
  assert.match(f.node('settings-kb-review-list').textContent, /<script>alert\(1\)<\/script>/);
  // Open the active item and create a proposal from only the changed form field.
  const itemOpen = descendants(f.node('settings-kb-items')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  assert.ok(itemOpen);
  itemOpen.onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'New title'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-item-title').value = 'Editor candidate';
  f.node('settings-kb-proposal-reason').value = 'editor reason';
  f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const create = calls.find(call => call.method === 'kb.proposal.create');
  assert.deepEqual(create.params.target_item_id, 'item-1');
  assert.equal(create.params.base_revision, 3);
  assert.deepEqual(create.params.candidate, {title:'Editor candidate'});
  assert.equal(Object.hasOwn(create.params, 'expected_revision'), false);
  assert.equal(Object.hasOwn(create.params, 'candidate_digest'), false);
  assert.equal(calls.some(call => call.method === 'kb.item.update'), false);
  assert.equal(view.data().selected.title, 'New title');
  assert.match(f.node('settings-kb-item-detail-json').textContent, /New title/);
  assert.doesNotMatch(f.node('settings-kb-item-detail-json').textContent, /Editor candidate/);
  // Select the malicious pending proposal and reject it; active item is untouched.
  const maliciousCard = f.node('settings-kb-review-list').children.find(node => node.textContent.includes('<script>alert(1)</script>'));
  const maliciousButton = descendants(maliciousCard).find(node => node.tagName === 'BUTTON' && node.textContent === '打开提案');
  assert.ok(maliciousButton);
  maliciousButton.onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.proposal.get' && call.params.proposal_id === 'prop-2'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(f.node('settings-kb-review-diff').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.match(f.node('settings-kb-review-diff').textContent, /候选：（空串）/);
  assert.equal(descendants(f.node('settings-kb-review-diff')).some(node => node.tagName === 'IMG'), false);
  f.node('settings-kb-review-reject-reason').value = 'not accepted';
  f.node('settings-kb-review-reject').onclick();
  for (let i = 0; i < 40 && !calls.some(call => call.method === 'kb.proposal.reject'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const reject = calls.find(call => call.method === 'kb.proposal.reject');
  assert.deepEqual(reject.params, {scope:'workspace',proposal_id:'prop-2',reason:'not accepted',expected_revision:1});
  assert.equal(calls.some(call => call.method === 'kb.item.update'), false);
  assert.match(f.node('settings-kb-review-meta').textContent, /已拒绝/);
});



test('old Core hides proposal review while base KB remains usable', async t => {
  const f = fixture(t, KB_CAPABILITIES, (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    throw new Error('unexpected ' + method);
  });
  assert.equal(kbSupported(f.state), true);
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  assert.equal(f.node('settings-kb-review-details').hidden, true);
  assert.equal(f.node('settings-kb-proposal-from-item').hidden, true);
  assert.match(f.node('settings-kb-review-capability-note').textContent, /当前 Core 未声明 kb\.proposals/);
  assert.match(f.node('settings-kb-items').textContent, /Old title/);
  assert.equal(f.calls.some(call => call.method.startsWith('kb.proposal.')), false);
});

test('proposal queue paginates and read-only capability hides review actions', async t => {
  const proposals = Array.from({length:25}, (_, i) => proposalBase('p-' + i,
    {candidate:{title:'Proposal ' + i}, created_at:'now'}));
  const calls = [];
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ], (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') {
      calls.push({method, params});
      const offset = Number.isInteger(params.offset) ? params.offset : 0;
      const limit = Number.isInteger(params.limit) ? params.limit : 20;
      return {scope:params.scope,total:proposals.length,offset,limit,proposals:proposals.slice(offset, offset + limit)};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && calls.length < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.deepEqual(calls[0].params, {scope:'workspace',status:'pending_review'});
  assert.match(f.node('settings-kb-review-page-info').textContent, /1–20.*25/);
  assert.equal(f.node('settings-kb-review-prev').disabled, true);
  assert.equal(f.node('settings-kb-review-next').disabled, false);
  assert.equal(f.node('settings-kb-review-approve').hidden, true);
  assert.equal(f.node('settings-kb-review-reject').hidden, true);
  f.node('settings-kb-review-next').onclick();
  for (let i = 0; i < 40 && calls.length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(calls[1].params.offset, 20);
  assert.match(f.node('settings-kb-review-page-info').textContent, /21–25/);
  f.node('settings-kb-review-status-filter').value = 'approved';
  f.node('settings-kb-review-status-filter').onchange();
  for (let i = 0; i < 40 && calls.length < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(calls[2].params.status, 'approved');
  assert.equal(Object.hasOwn(calls[2].params, 'offset'), false);
  f.node('settings-kb-review-page-size').value = '10';
  f.node('settings-kb-review-page-size').onchange();
  for (let i = 0; i < 40 && calls.length < 4; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(calls[3].params.limit, 10);
  assert.equal(Object.hasOwn(calls[3].params, 'offset'), false);
  assert.equal(f.calls.some(call => call.method === 'kb.proposal.approve' || call.method === 'kb.proposal.reject'), false);
});

test('proposal CAS conflict requires explicit detail reread and keeps draft', async t => {
  let proposal = proposalBase('prop-cas', {revision:3});
  let gets = 0, approves = 0, conflict = true;
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE], (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if (method === 'kb.proposal.get') { gets++; return {scope:'workspace',proposal}; }
    if (method === 'kb.proposal.approve') {
      approves++;
      if (conflict) throw Object.assign(new Error('proposal revision conflict'), {data:{scope:'workspace',code:'kb_proposal_conflict',current_revision:4}});
      const updated = {...proposal,status:'approved',revision:5,applied_revision:3,reviewed_by:'user',reviewed_at:'now',result:{item_id:'item-1',revision:3}};
      return {scope:'workspace',proposal:updated};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && gets < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && approves < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(approves, 1);
  assert.match(f.node('settings-kb-review-detail-status').textContent, /revision|冲突/);
  assert.equal(f.node('settings-kb-review-approve').disabled, true);
  f.node('settings-kb-review-approve').onclick();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(approves, 1, 'second approve blocked before reread');
  proposal = {...proposal,revision:4};
  conflict = false;
  f.node('settings-kb-review-reload-proposal').onclick();
  for (let i = 0; i < 40 && gets < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-review-approve').disabled, false);
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && approves < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const approve = f.calls.filter(call => call.method === 'kb.proposal.approve').at(-1);
  assert.equal(approve.params.expected_revision, 4);
  assert.equal(view.data().selectedProposal.status, 'approved');
  assert.equal(view.data().selectedProposal.applied_revision, 3);
  assert.equal(view.data().selected, null, 'missing item in repeated approve must not refresh active');
  assert.equal(f.calls.some(call => call.method === 'kb.item.update'), false);
});

test('proposal approval reports an archived target and keeps rejection available', async t => {
  const proposal = proposalBase('prop-archived-target', {target_item_id:'item-archived'});
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE], (method, params) => {
    if (method === 'kb.item.get' && params.id === proposal.target_item_id) {
      throw Object.assign(new Error('item not found'), {data:{scope:'workspace',code:'kb_item_not_found'}});
    }
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal};
    if (method === 'kb.proposal.approve') {
      throw Object.assign(new Error('target item is archived'), {data:{scope:'workspace',code:'kb_item_archived'}});
    }
    throw new Error('unexpected ' + method);
  });
  let status;
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:(message, kind) => { status = {message,kind}; }});
  assert.equal(await view.load(), true);
  const queue = f.node('settings-kb-review-list');
  for (let i = 0; i < 40 && (view.isReviewBusy() || !queue.textContent.includes('New title')); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(queue).find(node => node.tagName === 'BUTTON' && node.textContent === '打开提案').onclick();
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const approve = f.node('settings-kb-review-approve');
  const reason = f.node('settings-kb-review-reject-reason');
  reason.value = 'Target was archived';
  assert.equal(approve.disabled, false);
  const before = f.calls.length;
  approve.onclick();
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(status.message, /目标条目已归档.*可以拒绝/);
  assert.equal(status.kind, 'is-error');
  assert.deepEqual(f.calls.slice(before), [{method:'kb.proposal.approve',params:{scope:'workspace',proposal_id:proposal.id,expected_revision:1}}]);
  assert.equal(view.data().selectedProposal.status, 'pending_review');
  assert.equal(f.node('settings-kb-review-reject').disabled, false);
  assert.equal(reason.value, 'Target was archived');
});

test('late proposal detail cannot overwrite a new session state', async t => {
  const proposal = proposalBase('prop-late');
  let releaseGet, getCalls = 0;
  const pending = new Promise(resolve => { releaseGet = resolve; });
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE], (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if (method === 'kb.proposal.get') { getCalls++; return pending; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.state.session = {id:'session-2'};
  view.syncSession(false);
  releaseGet({scope:'workspace',proposal});
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selectedProposal, null);
  assert.equal(f.node('settings-kb-review-detail').hidden, true);
  assert.equal(f.node('settings-kb-review-meta').textContent.includes('已批准'), false);
});



test('late workspace proposal list cannot overwrite a new scope queue', async t => {
  const workspaceProposal = proposalBase('prop-workspace');
  const globalProposal = proposalBase('prop-global', {scope:'global',candidate:{title:'Global proposal'}});
  let releaseList, listCalls = 0;
  const pendingList = new Promise(resolve => { releaseList = resolve; });
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE], (method, params) => {
    if (method === 'grant.list') return {grants:[{grant_id:'read-global',scope:'read',target:'global'}]};
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') {
      listCalls++;
      if (listCalls === 2) return pendingList;
      if (params.scope === 'global') return {scope:'global',total:1,offset:0,limit:20,proposals:[globalProposal]};
      return {scope:'workspace',total:1,offset:0,limit:20,proposals:[workspaceProposal]};
    }
    if (method === 'kb.proposal.get') return {scope:params.scope,proposal:params.scope === 'global' ? globalProposal : workspaceProposal};
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-review-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  for (let i = 0; i < 80 && listCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 80 && (view.isBusy() || view.isReviewBusy()); i++) await new Promise(resolve => setTimeout(resolve, 0));
  releaseList({scope:'workspace',total:1,offset:0,limit:20,proposals:[workspaceProposal]});
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.scope(), 'global');
  assert.match(f.node('settings-kb-review-list').textContent, /Global proposal/);
  assert.equal(f.node('settings-kb-review-list').textContent.includes('New title'), false);
});

test('proposal response with wrong scope is rejected', async t => {
  const proposal = proposalBase('prop-other-scope', {scope:'global'});
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE], (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[{...proposal,scope:'workspace'}]};
    if (method === 'kb.proposal.get') return {scope:'global',proposal};
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selectedProposal, null);
  assert.equal(f.node('settings-kb-review-detail').hidden, true);
  assert.match(f.node('settings-kb-review-capability-note').textContent, /kb\.proposals/);
});



test('base revision mismatch is visible and blocks repeat approve', async t => {
  const proposal = proposalBase('prop-base', {base_revision:2});
  let approves = 0;
  const item = {id:'item-1',category_id:'cat-1',title:'Current title',body:'old',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:5,tags:['Tag One'],related_labels:[]};
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE], (method, params) => {
    const base = kbBaseReply(method, params, item);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal};
    if (method === 'kb.proposal.approve') {
      approves++;
      throw Object.assign(new Error('proposal base revision is stale'), {data:{scope:'workspace',code:'kb_proposal_base_mismatch',current_revision:5}});
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(f.node('settings-kb-review-diff').textContent, /base_revision 2/);
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && approves < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(approves, 1);
  assert.match(f.node('settings-kb-review-detail-status').textContent, /revision|base|冲突/);
  assert.equal(f.node('settings-kb-review-approve').disabled, true);
  f.node('settings-kb-review-approve').onclick();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(approves, 1);
});



test('create captures target snapshot and rejects wrong target/status responses', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  const item1 = {id:'item-1',category_id:'cat-1',title:'First item',body:'first body',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:1,tags:['Tag One'],related_labels:[]};
  const item2 = {...item1,id:'item-2',title:'Second item',body:'second body'};
  let releaseCreate, createMode = 0;
  const pending = new Promise(resolve => { releaseCreate = resolve; });
  const f = fixture(t, caps, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{},counts:{categories:1,tags:1,items:2},warnings:[],capabilities:caps};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag One',revision:1}]};
    if (method === 'kb.item.list') return {scope:params.scope,total:2,offset:0,limit:50,items:[item1,item2]};
    if (method === 'kb.item.get') return {scope:params.scope,item:{...(params.id === 'item-2' ? item2 : item1),tags:['Tag One'],evidence:[],relations:[],revisions:[]}};
    if (method === 'kb.proposal.list') return {scope:params.scope,total:0,offset:0,limit:20,proposals:[]};
    if (method === 'kb.proposal.create') {
      createMode++;
      if (createMode === 1) return pending;
      if (createMode === 2) return {scope:'workspace',proposal:{...proposalBase('wrong-status',{status:'approved',target_item_id:'item-1'})}};
      if (createMode === 3) return {scope:'workspace',proposal:{...proposalBase('wrong-target',{target_item_id:'item-2'})}};
      return {scope:'workspace',proposal:{...proposalBase('',{target_item_id:'item-1',revision:0})}};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  let buttons = descendants(f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON');
  buttons[0].onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'First item'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-item-title').value = 'First candidate';
  f.node('settings-kb-proposal-reason').value = 'snapshot reason';
  f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && createMode < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  buttons = descendants(f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON');
  buttons[1].onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Second item'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  releaseCreate({scope:'workspace',proposal:proposalBase('created-snapshot',{target_item_id:'item-1',candidate:{title:'First candidate'}})});
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selected.id, 'item-2');
  assert.equal(view.data().selectedProposal.target_item_id, 'item-1');
  assert.match(f.node('settings-kb-review-diff').textContent, /当前：First item/);
  assert.doesNotMatch(f.node('settings-kb-review-diff').textContent, /当前：Second item/);
  // Select item 1 again and send two invalid responses: wrong status, then wrong target.
  buttons = descendants(f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON');
  buttons[0].onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'First item'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-item-title').value = 'Rejected response candidate';
  f.node('settings-kb-proposal-reason').value = 'invalid response reason';
  f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && createMode < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selectedProposal?.id, 'created-snapshot', 'wrong status must not replace selected proposal');
  f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && createMode < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selectedProposal?.id, 'created-snapshot', 'wrong target must not replace selected proposal');
  f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && createMode < 4; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selectedProposal?.id, 'created-snapshot', 'invalid id/revision must not replace selected proposal');
  assert.equal(f.calls.some(call => call.method === 'kb.item.update'), false);
});

test('approve/reject reject wrong terminal status and wrong item without refreshing active', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  let mode = 0, approveCalls = 0, rejectCalls = 0;
  const item = {id:'item-1',category_id:'cat-1',title:'Active item',body:'active body',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:['Tag One'],related_labels:[]};
  const proposal = () => proposalBase('prop-1', {target_item_id:'item-1'});
  const f = fixture(t, caps, (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{},counts:{categories:1,tags:1,items:1},warnings:[],capabilities:caps};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[{id:'tag-1',name:'Tag One',revision:1}]};
    if (method === 'kb.item.list') return {scope:params.scope,total:1,offset:0,limit:50,items:[item]};
    if (method === 'kb.item.get') return {scope:params.scope,item:{...item,tags:['Tag One'],evidence:[],relations:[],revisions:[]}};
    if (method === 'kb.proposal.list') return {scope:params.scope,total:1,offset:0,limit:20,proposals:[proposal()]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal:proposal()};
    if (method === 'kb.proposal.approve') {
      approveCalls++;
      const base = proposal();
      if (mode === 0) return {scope:'workspace',proposal:{...base,status:'pending_review'}};
      if (mode === 1) return {scope:'workspace',proposal:{...base,status:'approved',applied_revision:3},
        item:{...item,id:'other-item',revision:3}};
      if (mode === 2) return {scope:'workspace',proposal:{...base,status:'approved',applied_revision:3},
        item:{...item,revision:4}};
      return {scope:'workspace',proposal:{...base,status:'approved',applied_revision:3},
        item:{...item,title:'Approved item',revision:3}};
    }
    if (method === 'kb.proposal.reject') {
      rejectCalls++;
      return {scope:'workspace',proposal:{...proposal(),status:'approved',revision:2}};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  // Reject response with approved status must not be accepted as rejected.
  f.node('settings-kb-review-reject-reason').value = 'reason';
  f.node('settings-kb-review-reject').onclick();
  for (let i = 0; i < 40 && rejectCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(rejectCalls, 1);
  assert.equal(view.data().selectedProposal.status, 'pending_review');
  for (const nextMode of [0, 1, 2]) {
    mode = nextMode;
    f.node('settings-kb-review-approve').onclick();
    for (let i = 0; i < 40 && approveCalls < nextMode + 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
    for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(view.data().selectedProposal.status, 'pending_review');
    assert.match(f.node('settings-kb-items').textContent, /Active item/);
    assert.doesNotMatch(f.node('settings-kb-items').textContent, /Approved item/);
  }
  mode = 3;
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && approveCalls < 4; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selectedProposal.status, 'approved');
  assert.equal(f.calls.some(call => call.method === 'kb.item.update'), false);
});



test('conflict error with wrong scope does not poison needsReload', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  const item = {id:'item-1',category_id:'cat-1',title:'Active',body:'b',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:[],related_labels:[]};
  let approves = 0;
  const f = fixture(t, caps, (method, params) => {
    const base = kbBaseReply(method, params, item);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposalBase('p1')]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal:proposalBase('p1')};
    if (method === 'kb.proposal.approve') {
      approves++;
      throw Object.assign(new Error('out of scope conflict'), {data:{scope:'global',code:'kb_proposal_conflict',current_revision:9}});
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && approves < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(approves, 1);
  assert.equal(view.data().selectedProposal.status, 'pending_review');
  assert.equal(f.node('settings-kb-review-approve').disabled, false, 'wrong-scope error must not set needsReload');
  assert.doesNotMatch(f.node('settings-kb-review-detail-status').textContent, /重新读取/);
  f.node('settings-kb-review-approve').onclick();
  for (let i = 0; i < 40 && approves < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(approves, 2);
});

test('proposal list rejects an entire page with wrong scope/status or non-object entries', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ];
  let listCalls = 0;
  const f = fixture(t, caps, (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') {
      listCalls++;
      if (listCalls === 1) return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposalBase('wrong-scope',{scope:'global'})]};
      if (listCalls === 2) return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposalBase('wrong-status',{status:'approved'})]};
      return {scope:'workspace',total:1,offset:0,limit:20,proposals:[null]};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().proposals.length, 0);
  assert.match(f.node('settings-kb-review-page-info').textContent, /共 0 条/);
  f.node('settings-kb-review-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().proposals.length, 0);
  f.node('settings-kb-review-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().proposals.length, 0);
});

test('session switch clears queue/pagination and inactive-activation reloads once', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  let listCalls = 0;
  const f = fixture(t, caps, (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') {
      listCalls++;
      const proposal = proposalBase('session-' + listCalls, {candidate:{title:'Queue ' + listCalls}});
      return {scope:params.scope,total:1,offset:0,limit:20,proposals:[proposal]};
    }
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal:proposalBase('session-1')};
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-review-reject-reason').value = 'draft to clear';
  assert.equal(view.syncSession(false), false, 'same session inactive does not clear queue yet');
  assert.equal(view.syncSession(true), true, 'inactive to active reloads once');
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().proposals[0].id, 'session-2');
  assert.equal(view.syncSession(true), false, 'already active must not refetch repeatedly');
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(listCalls, 2);
  f.state.session = {id:'session-2'};
  assert.equal(view.syncSession(false), true);
  assert.equal(view.data().selectedProposal, null);
  assert.equal(view.data().proposals.length, 0);
  assert.equal(f.node('settings-kb-review-reject-reason').value, '');
  assert.equal(listCalls, 2);
  view.syncSession(true);
  for (let i = 0; i < 40 && listCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().proposals[0].id, 'session-3');
  assert.equal(listCalls, 3);
});

function newModelProposalFixture(t, {failRefresh = false} = {}) {
  const body = 'x'.repeat(8100) + '\nEND <script>literal</script>';
  let proposal = proposalBase('model-new', {target_item_id:'new-item', base_revision:null,
    created_by:'model:session:session-1',candidate:{category_id:'cat-1',title:'New model item',
      body,process:'p',structure:'s',relation_summary:'r',confidence:0.7}});
  let item = null, itemLists = 0;
  const statuses = [];
  const f = fixture(t, [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE, 'kb.scope.archive'], (method, params) => {
    if (method === 'kb.observe.summary') return {...kbBaseReply(method, params), archived:false};
    if (method === 'kb.item.list') {
      itemLists++;
      if (failRefresh && itemLists > 1) throw Error('refresh unavailable');
      return {scope:'workspace',total:item ? 1 : 0,offset:0,limit:50,items:item ? [item] : []};
    }
    if (method === 'kb.item.get') { assert.ok(item, 'uncreated target must not be fetched'); return {scope:'workspace',item}; }
    const base = kbBaseReply(method, params); if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal};
    if (method === 'kb.proposal.approve') {
      assert.deepEqual(params, {scope:'workspace',proposal_id:'model-new',expected_revision:1});
      item = {...proposal.candidate,id:'new-item',revision:1,status:'active',tags:[],related_labels:[],evidence:[],relations:[]};
      proposal = {...proposal,status:'approved',revision:2,applied_revision:1};
      return {scope:'workspace',proposal,item};
    }
    if (method === 'kb.proposal.reject') {
      proposal = {...proposal,status:'rejected',revision:2,review_note:params.reason};
      return {scope:'workspace',proposal};
    }
    throw Error('unexpected '+method);
  });
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:value=>statuses.push(value)});
  const settled=async()=>{ for(let i=0;i<80&&(view.isReviewBusy()||view.isBusy());i++)await new Promise(resolve=>setTimeout(resolve,0)); };
  const open=async()=>{
    f.state.session = {id:'session-2'};
    view.syncSession(false);
    assert.match(view.archiveState().status,/归档状态未知/);
    assert.equal(await view.load(),true);await settled();
    assert.equal(view.archiveState().status,'');
    descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();await settled();
  };
  return {f,view,body,statuses,settled,open};
}

test('new model proposal shows complete literal text then refreshes the real item page after approval', async t => {
  const x=newModelProposalFixture(t);await x.open();
  assert.match(x.f.node('settings-kb-review-meta').textContent,/新建条目，无基准版本/);
  assert.match(x.f.node('settings-kb-review-detail-status').textContent,/尚未生效/);
  assert.ok(x.f.node('settings-kb-review-diff').textContent.includes(x.body));
  assert.equal(descendants(x.f.node('settings-kb-review-diff')).some(n=>n.tagName==='SCRIPT'),false);
  assert.equal(x.view.data().items.length,0);
  assert.equal(x.f.calls.some(c=>c.method==='kb.item.get'),false);
  x.f.node('settings-kb-review-approve').onclick();await x.settled();
  assert.equal(x.view.data().selectedProposal.status,'approved');
  assert.equal(x.view.data().items[0].id,'new-item');
  assert.equal(x.f.calls.filter(c=>c.method==='kb.item.list').length,2);
  assert.equal(x.f.calls.some(c=>c.method==='kb.item.create'||c.method==='kb.item.update'),false);
});

test('rejecting a new model proposal never creates or fetches its reserved target', async t => {
  const x=newModelProposalFixture(t);await x.open();
  x.f.node('settings-kb-review-reject-reason').value='not needed';
  x.f.node('settings-kb-review-reject').onclick();await x.settled();
  assert.equal(x.view.data().selectedProposal.status,'rejected');
  assert.equal(x.view.data().items.length,0);
  assert.equal(x.f.calls.filter(c=>c.method==='kb.item.list').length,1);
  assert.equal(x.f.calls.some(c=>c.method==='kb.item.get'||c.method==='kb.proposal.approve'),false);
});

test('new proposal approval survives a list refresh failure without fabricating a page or retrying approval', async t => {
  const x=newModelProposalFixture(t,{failRefresh:true});await x.open();
  x.f.node('settings-kb-review-approve').onclick();await x.settled();
  assert.equal(x.view.data().selectedProposal.status,'approved');
  assert.equal(x.view.data().items.length,0);
  assert.match(x.statuses.at(-1),/新条目已创建.*手动刷新/);
  assert.equal(x.f.calls.filter(c=>c.method==='kb.proposal.approve').length,1);
  assert.equal(x.f.calls.filter(c=>c.method==='kb.item.list').length,2);
});

test('candidate diff clamps long active and candidate text', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  const longBody = 'Y'.repeat(10000);
  const item = {id:'item-1',category_id:'cat-1',title:'Long item',body:longBody,process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:[],related_labels:[]};
  const proposal = proposalBase('long', {candidate:{body:'X'.repeat(10000)}});
  const f = fixture(t, caps, (method, params) => {
    const base = kbBaseReply(method, params, item);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal};
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.list'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  const rendered = f.node('settings-kb-review-diff').textContent;
  assert.match(rendered, /显示已截断/);
  assert.ok(rendered.length < 16000, 'diff must not materialize 10k+10k raw text');
});



test('review capability loss clears in-flight UI and recovery rereads once without touching base KB', async t => {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  let listCalls = 0, releaseList;
  const pending = new Promise(resolve => { releaseList = resolve; });
  const proposal = proposalBase('cap-prop');
  const f = fixture(t, caps, (method, params) => {
    const base = kbBaseReply(method, params);
    if (base !== undefined) return base;
    if (method === 'kb.proposal.list') {
      listCalls++;
      if (listCalls === 2) return pending;
      return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    }
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal};
    throw new Error('unexpected ' + method);
  });
  f.state.capabilities = new Set(caps);
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  descendants(f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-review-reject-reason').value = 'capability draft';
  f.node('settings-kb-review-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.state.capabilities.delete(KB_REVIEW_READ);
  f.state.capabilities.delete(KB_REVIEW_WRITE);
  view.syncSession(true);
  assert.equal(f.node('settings-kb-review-details').hidden, true);
  assert.equal(f.node('settings-kb-proposal-from-item').hidden, true);
  assert.equal(view.data().proposals.length, 0);
  assert.equal(view.data().selectedProposal, null);
  assert.equal(f.node('settings-kb-review-reject-reason').value, '');
  assert.match(f.node('settings-kb-items').textContent, /Old title/);
  releaseList({scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]});
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().proposals.length, 0);
  assert.equal(f.node('settings-kb-review-details').hidden, true);
  assert.equal(listCalls, 2, 'no proposal RPC while capability is missing');
  f.state.capabilities.add(KB_REVIEW_READ);
  f.state.capabilities.add(KB_REVIEW_WRITE);
  view.syncSession(true);
  for (let i = 0; i < 60 && listCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 60 && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(listCalls, 3, 'restore rereads exactly once');
  assert.equal(f.node('settings-kb-review-details').hidden, false);
  assert.equal(view.data().proposals[0].id, 'cap-prop');
  assert.match(f.node('settings-kb-items').textContent, /Old title/);
});



const GRAPH_IDS = {
  root:'11111111-1111-4111-8111-111111111111',
  child:'22222222-2222-4222-8222-222222222222',
  grand:'33333333-3333-4333-8333-333333333333',
  late:'44444444-4444-4444-8444-444444444444',
};
function graphNode(id, title) {
  return {id,category_id:'cat-1',title,status:'active',confidence:0.5,revision:1,tags:[],related_labels:[],created_at:'now',updated_at:'now'};
}
function graphEdge(id, from, to, type = 'causal', direction = 'forward', extra = {}) {
  return {id,from_item_id:from,to_item_id:to,relation_type:type,direction,process_note:'process',structure_note:'structure',confidence:0.5,created_at:'now',updated_at:'now',...extra};
}
function graphFixture(t, handler) {
  const items = [graphNode(GRAPH_IDS.root, 'Graph root'), graphNode(GRAPH_IDS.child, 'Graph child'), graphNode(GRAPH_IDS.grand, 'Graph grand')];
  return fixture(t, [...KB_CAPABILITIES], (method, params) => {
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,limits:{},usage:{},counts:{categories:1,tags:1,items:3},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:3,offset:0,limit:50,items};
    if (method === 'kb.item.get') {
      const item = items.find(value => value.id === params.id) ?? items[0];
      return {scope:params.scope,item:{...item,body:'body',process:'p',structure:'s',relation_summary:'r',tags:[],related_labels:[],evidence:[],relations:[],revisions:[]}};
    }
    return handler(method, params);
  });
}
function openGraphNodeButton(f, index = 0) {
  return descendants(f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON'
    && node.textContent === '打开详情')[index];
}

test('relation graph sends only scope/item/depth, keeps stored endpoints/direction, filters locally and selects same-scope node', async t => {
  const graphCalls = [];
  const f = graphFixture(t, (method, params) => {
    if (method === 'kb.relation.list') {
      graphCalls.push(params);
      if (params.depth === 1) return {scope:'workspace',item_id:GRAPH_IDS.root,depth:1,
        nodes:[graphNode(GRAPH_IDS.root,'Graph root'),graphNode(GRAPH_IDS.child,'Graph child')],
        edges:[graphEdge('aaaaaaaa-1111-4111-8111-111111111111',GRAPH_IDS.root,GRAPH_IDS.child,'causal','forward')]};
      return {scope:'workspace',item_id:GRAPH_IDS.root,depth:2,
        nodes:[graphNode(GRAPH_IDS.root,'Graph root'),graphNode(GRAPH_IDS.child,'Graph child'),graphNode(GRAPH_IDS.grand,'Graph grand')],
        edges:[graphEdge('aaaaaaaa-1111-4111-8111-111111111111',GRAPH_IDS.root,GRAPH_IDS.child,'causal','forward'),
          graphEdge('bbbbbbbb-2222-4222-8222-222222222222',GRAPH_IDS.child,GRAPH_IDS.grand,'causal','forward'),
          graphEdge('cccccccc-3333-4333-8333-333333333333',GRAPH_IDS.grand,GRAPH_IDS.root,'association','forward')]};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  openGraphNodeButton(f, 0).onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph root'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-graph-open').onclick();
  for (let i = 0; i < 40 && graphCalls.length < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && !f.node('settings-kb-graph-meta').textContent.includes('根：'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(f.node('settings-kb-graph-status').textContent, /已读取关系图/);
  assert.deepEqual(Object.keys(graphCalls[0]).sort(), ['depth','item_id','scope']);
  assert.equal(graphCalls[0].depth, 1);
  assert.equal(graphCalls[0].scope, 'workspace');
  assert.equal(graphCalls[0].item_id, GRAPH_IDS.root);
  assert.match(f.node('settings-kb-graph-nodes').textContent, /根 · Graph root/);
  assert.match(f.node('settings-kb-graph-edges').textContent, /from：11111111-1111-4111-8111-111111111111/);
  assert.match(f.node('settings-kb-graph-edges').textContent, /to：22222222-2222-4222-8222-222222222222/);
  assert.match(f.node('settings-kb-graph-edges').textContent, /forward/);
  assert.match(f.node('settings-kb-graph-edges').textContent, /causal/);
  f.node('settings-kb-graph-depth').value = '2';
  f.node('settings-kb-graph-depth').onchange();
  f.node('settings-kb-graph-refresh').onclick();
  for (let i = 0; i < 40 && graphCalls.length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && !f.node('settings-kb-graph-edges').textContent.includes('association'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(graphCalls[1].depth, 2);
  assert.match(f.node('settings-kb-graph-edges').textContent, /association/);
  const beforeFilterCalls = graphCalls.length;
  f.node('settings-kb-graph-type-association').checked = false;
  f.node('settings-kb-graph-type-association').onchange();
  assert.equal(graphCalls.length, beforeFilterCalls, 'filter is local only');
  assert.doesNotMatch(f.node('settings-kb-graph-edges').textContent, /association/);
  f.node('settings-kb-graph-type-association').checked = true;
  f.node('settings-kb-graph-type-association').onchange();
  const svg = f.node('settings-kb-graph-svg').childNodes[0];
  const groups = descendants(svg).filter(node => node.tagName === 'G' && node.getAttribute('data-node-id'));
  const child = groups.find(node => node.getAttribute('data-node-id') === GRAPH_IDS.child);
  assert.ok(child);
  child.dispatch('click');
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph child'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-item-title').value, 'Graph child');
  assert.equal(f.calls.some(call => call.method === 'kb.relation.list' && call.params.direction), false);
  assert.equal(f.calls.filter(call => call.method === 'kb.item.get').at(-1).params.scope, 'workspace');
  assert.equal(f.node('settings-kb-graph-svg').childNodes.length, 0);
});

test('relation graph fails closed on bad scope/item/depth/arrays/IDs/dangling/limits/permission errors', async t => {
  let mode = 0;
  const graphCallModes = [];
  const f = graphFixture(t, (method, params) => {
    if (method !== 'kb.relation.list') throw new Error('unexpected ' + method);
    graphCallModes.push(mode);
    if (mode === 0) return {scope:'global',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[]};
    if (mode === 1) return {scope:'workspace',item_id:GRAPH_IDS.child,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[]};
    if (mode === 2) return {scope:'workspace',item_id:GRAPH_IDS.root,depth:2,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[]};
    if (mode === 3) return {scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[graphEdge('dddddddd-4444-4444-8444-444444444444',GRAPH_IDS.root,'99999999-9999-4999-8999-999999999999')]};
    if (mode === 4) return {scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root'),{...graphNode(GRAPH_IDS.child,'Child'),id:'not-a-uuid'}],edges:[]};
    if (mode === 5) return {scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:Array.from({length:65},(_,i)=>graphNode('00000000-0000-4000-8000-' + String(i).padStart(12,'0'),'N'+i)),edges:[]};
    if (mode === 6) return {scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[graphEdge('eeeeeeee-5555-4555-8555-555555555555',GRAPH_IDS.root,GRAPH_IDS.root,'causal','sideways')]};
    throw Object.assign(new Error('KB read denied'), {data:{scope:'workspace',code:'kb_forbidden'}});
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  openGraphNodeButton(f, 0).onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph root'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (mode = 0; mode < 8; mode++) {
    f.node('settings-kb-graph-open').onclick();
    for (let i = 0; i < 40 && graphCallModes.length < mode + 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
    for (let i = 0; i < 40 && f.node('settings-kb-graph-status').textContent.includes('正在读取'); i++) await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(f.node('settings-kb-graph-svg').childNodes.length, 0, 'mode ' + mode + ' must close the graph; status=' + f.node('settings-kb-graph-status').textContent);
    assert.match(f.node('settings-kb-graph-status').textContent, /失败关闭|已关闭/);
  }
});

test('relation graph rejects late responses after item change and renders cycles/XSS/long notes statically', async t => {
  let releaseGraph;
  const pending = new Promise(resolve => { releaseGraph = resolve; });
  let calls = 0;
  const f = graphFixture(t, (method, params) => {
    if (method !== 'kb.relation.list') throw new Error('unexpected ' + method);
    calls++;
    if (calls === 1) return pending;
    const notes = 'z'.repeat(10000);
    return {scope:'workspace',item_id:GRAPH_IDS.root,depth:1,
      nodes:[graphNode(GRAPH_IDS.root,'<img src=x onerror=alert(1)>'),graphNode(GRAPH_IDS.child,'B'),graphNode(GRAPH_IDS.grand,'C')],
      edges:[graphEdge('aaaaaaaa-1111-4111-8111-111111111111',GRAPH_IDS.root,GRAPH_IDS.child,'association','forward',{process_note:notes,structure_note:'<script>alert(1)</script>'}),
        graphEdge('bbbbbbbb-2222-4222-8222-222222222222',GRAPH_IDS.child,GRAPH_IDS.grand,'association','forward'),
        graphEdge('cccccccc-3333-4333-8333-333333333333',GRAPH_IDS.grand,GRAPH_IDS.root,'association','forward')]};
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  openGraphNodeButton(f, 0).onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph root'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-graph-open').onclick();
  for (let i = 0; i < 40 && calls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  openGraphNodeButton(f, 1).onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph child'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  releaseGraph({scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[]});
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-graph-svg').childNodes.length, 0, 'late graph cannot overwrite the new item');
  openGraphNodeButton(f, 0).onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph root'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-graph-open').onclick();
  for (let i = 0; i < 40 && calls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 60 && !f.node('settings-kb-graph-svg').childNodes.length; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.ok(f.node('settings-kb-graph-svg').childNodes.length, 'graph did not render; status=' + f.node('settings-kb-graph-status').textContent);
  assert.match(f.node('settings-kb-graph-nodes').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.match(f.node('settings-kb-graph-edges').textContent, /<script>alert\(1\)<\/script>/);
  assert.ok(f.node('settings-kb-graph-edges').textContent.length < 8000, 'long process note is clipped');
  assert.equal(f.node('settings-kb-graph-svg').childNodes[0].childNodes.filter(node => node.tagName === 'PATH' && node.getAttribute('data-edge-id')).length, 3);
  assert.equal(descendants(f.node('settings-kb-graph-svg')).filter(node => node.tagName === 'G').length, 3);
});



test('graph pending responses are invalidated by session, scope and clear', async t => {
  const releases = [];
  const graphCalls = [];
  const f = graphFixture(t, (method, params) => {
    if (method !== 'kb.relation.list') throw new Error('unexpected ' + method);
    graphCalls.push(params);
    return new Promise(resolve => releases.push(resolve));
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  openGraphNodeButton(f, 0).onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Graph root'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-graph-open').onclick();
  for (let i = 0; i < 40 && graphCalls.length < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.state.session = {id:'session-2'};
  view.syncSession(false);
  releases[0]({scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[]});
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-graph-svg').childNodes.length, 0, 'session change invalidates pending graph');
  f.node('settings-kb-graph-open').onclick();
  for (let i = 0; i < 40 && graphCalls.length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  releases[1]({scope:'workspace',item_id:GRAPH_IDS.root,depth:1,nodes:[graphNode(GRAPH_IDS.root,'Root')],edges:[]});
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(f.node('settings-kb-graph-svg').childNodes.length, 0, 'scope change invalidates pending graph');
  view.clear();
  assert.equal(f.node('settings-kb-graph-svg').childNodes.length, 0);
});



const MERGE_JOB_ID = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
const MERGE_ITEM_ID = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
const MERGE_SCOPE_ID = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc';
const MERGE_TARGET_ID = 'dddddddd-dddd-4ddd-8ddd-dddddddddddd';
const MERGE_UNIT_ID = 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee';
const MERGE_TARGET_ITEM_ID = 'ffffffff-ffff-4fff-8fff-ffffffffffff';
const MERGE_CATEGORY_ID = '12121212-1212-4212-8212-121212121212';
const MERGE_PLAN_DIGEST = 'a'.repeat(64);
const MERGE_SOURCE_DIGEST = 'b'.repeat(64);
const MERGE_TARGET_DIGEST = 'c'.repeat(64);
const MERGE_UNIT_DIGEST = 'd'.repeat(64);
const MERGE_MAPPING_DIGEST = 'e'.repeat(64);
function mergeUnit(overrides = {}) {
  return {id:MERGE_UNIT_ID,job_id:MERGE_JOB_ID,ordinal:0,kind:'item',action:'create',
    source_ref:MERGE_ITEM_ID,source_digest:MERGE_SOURCE_DIGEST,target_id:MERGE_TARGET_ITEM_ID,
    base_target_revision:null,unit_digest:MERGE_UNIT_DIGEST,status:'pending',
    applied_revision:null,error:null,applied_at:null,...overrides};
}
function mergeMapping(overrides = {}) {
  return {job_id:MERGE_JOB_ID,kind:'category',source_ref:MERGE_CATEGORY_ID,
    source_key:'["Merge root"]',target_id:'13131313-1313-4313-8313-131313131313',
    target_key:'["Merge root"]',digest:MERGE_MAPPING_DIGEST,status:'pending',error:null,applied_at:null,...overrides};
}
function mergeJob(overrides = {}) {
  const unit = mergeUnit();
  return {scope:'workspace',source_scope:'workspace',target_scope:'global',
    source_scope_id:MERGE_SCOPE_ID,target_scope_id:MERGE_TARGET_ID,id:MERGE_JOB_ID,status:'planned',
    plan_digest:MERGE_PLAN_DIGEST,source_digest:MERGE_SOURCE_DIGEST,target_digest:MERGE_TARGET_DIGEST,
    selection:{active_only:true,item_ids:[]},
    counts:{units:1,pending:1,applied:0,skipped:0,failed:0,conflict:0,mappings:1},
    excluded:{drafts:0,pending_proposals:0},conflicts:[],created_by:'u',created_at:'now',updated_at:'now',
    confirmed_at:null,completed_at:null,cancel_requested:false,error:null,revision:1,
    units:[unit],mappings:[mergeMapping()],...overrides};
}
function mergePreview(overrides = {}) {
  return {scope:'workspace',source_scope:'workspace',target_scope:'global',
    source_scope_id:MERGE_SCOPE_ID,target_scope_id:MERGE_TARGET_ID,source_digest:MERGE_SOURCE_DIGEST,
    source_snapshot:{scope_id:MERGE_SCOPE_ID,workspace_id:MERGE_SCOPE_ID,digest:MERGE_SOURCE_DIGEST,
      items:[{id:MERGE_ITEM_ID,revision:1,category_path:['Merge root'],tags:[],labels:[],evidence_count:0,digest:MERGE_SOURCE_DIGEST}],
      categories:[{id:MERGE_CATEGORY_ID,path:['Merge root']}],tags:[],relations:[],
      counts:{items:1,categories:1,tags:0,evidence:0,relations:0},excluded:{drafts:0,pending_proposals:0},
      selection:{active_only:true,item_ids:[]},busy:{active_runs:0,unconsumed_inputs:0,busy:false,authoritative:false}},
    counts:{items:1,categories:1,tags:0,evidence:0,relations:0},excluded:{drafts:0,pending_proposals:0},
    selection:{active_only:true,item_ids:[]},
    busy:{active_runs:0,unconsumed_inputs:0,busy:false,authoritative:false},
    capacity:{used_bytes:10,limit_bytes:1000,percent:1,warning:false,full:false},...overrides};
}
function mergePlan(overrides = {}) {
  const job = mergeJob();
  return {scope:'workspace',source_scope:'workspace',target_scope:'global',
    source_scope_id:MERGE_SCOPE_ID,target_scope_id:MERGE_TARGET_ID,job,
    plan_digest:MERGE_PLAN_DIGEST,source_digest:MERGE_SOURCE_DIGEST,target_digest:MERGE_TARGET_DIGEST,
    source_snapshot:mergePreview().source_snapshot,
    target_snapshot:{scope_id:MERGE_TARGET_ID,digest:MERGE_TARGET_DIGEST,
      counts:{items:0,categories:0,tags:0,evidence:0,relations:0},capacity:{used_bytes:0,limit_bytes:1000}},
    counts:{items:1,categories:1,tags:0,evidence:0,relations:0,units:1,mappings:1},
    selection:{active_only:true,item_ids:[]},excluded:{drafts:0,pending_proposals:0},
    busy:{active_runs:0,unconsumed_inputs:0,busy:false,authoritative:false},conflicts:[],
    units:[mergeUnit()],mappings:[mergeMapping()],...overrides};
}
function mergeFixture(t, handler, capabilities = [KB_MERGE, KB_MERGE_APPLY], options = {}) {
  const item = {id:MERGE_ITEM_ID,category_id:'cat-1',title:'Merge source item',body:'body',process:'p',
    structure:'s',relation_summary:'r',status:'active',confidence:0.5,revision:1,tags:[],related_labels:[]};
  return fixture(t, [...KB_CAPABILITIES, ...capabilities], (method, params) => {
    const base = kbBaseReply(method, params, item);
    if (method === 'grant.list' && options.grants !== undefined) return {grants:options.grants};
    if (method === 'kb.observe.summary' && options.updateModes !== undefined) {
      return {...base, merge_update_modes:options.updateModes};
    }
    if (base !== undefined) return base;
    return handler(method, params);
  });
}
async function mergeTicks() { for (let i = 0; i < 50; i++) await new Promise(resolve => setTimeout(resolve, 0)); }



test('merge UI previews, plans, applies exact server digests, lists/gets and never repeats terminal apply', async t => {
  let applyCalls = 0, listCalls = 0, getCalls = 0;
  const f = mergeFixture(t, (method, params) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') {
      applyCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({status:'completed',revision:3,confirmed_at:'now',completed_at:'now',
          counts:{units:1,pending:0,applied:1,skipped:0,failed:0,conflict:0,mappings:1},
          units:[mergeUnit({status:'applied',applied_revision:1,applied_at:'now'})]})};
    }
    if (method === 'kb.merge.list') { listCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',
      jobs:[mergeJob({status:'completed',revision:3,counts:{units:1,pending:0,applied:1,skipped:0,failed:0,conflict:0,mappings:1}})],total:1}; }
    if (method === 'kb.merge.get') { getCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',
      job:mergeJob({status:'completed',revision:3,counts:{units:1,pending:0,applied:1,skipped:0,failed:0,conflict:0,mappings:1}})}; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.merge.preview'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(f.node('settings-kb-merge-preview-meta').textContent, /source_digest bbbbbbbbbbbb…/);
  assert.match(f.node('settings-kb-merge-preview-meta').textContent, /active 1/);
  assert.equal(f.node('settings-kb-merge-plan').disabled, false);
  f.node('settings-kb-merge-plan').onclick();
  for (let i = 0; i < 40 && !f.calls.some(call => call.method === 'kb.merge.plan'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  const previewCall = f.calls.find(call => call.method === 'kb.merge.preview');
  const planCall = f.calls.find(call => call.method === 'kb.merge.plan');
  assert.deepEqual(Object.keys(previewCall.params), ['source_scope']);
  assert.deepEqual(Object.keys(planCall.params).sort(), ['expected_source_digest','source_scope','target_scope']);
  assert.equal(planCall.params.expected_source_digest, MERGE_SOURCE_DIGEST);
  assert.equal(Object.hasOwn(planCall.params, 'item_mappings'), false);
  assert.equal(Object.hasOwn(planCall.params, 'update'), false);
  assert.match(f.node('settings-kb-merge-units').textContent, /计划 target_id/);
  f.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  const applyCall = f.calls.find(call => call.method === 'kb.merge.apply');
  assert.deepEqual(Object.keys(applyCall.params).sort(), ['confirm','job_id','plan_digest']);
  assert.equal(applyCall.params.job_id, MERGE_JOB_ID);
  assert.equal(applyCall.params.plan_digest, MERGE_PLAN_DIGEST);
  assert.equal(applyCall.params.confirm, true);
  assert.match(f.node('settings-kb-merge-status').textContent, /已完成/);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
  f.node('settings-kb-merge-apply').onclick();
  await mergeTicks();
  assert.equal(applyCalls, 1, 'terminal apply click must not issue another RPC');
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(listCalls, 1);
  assert.match(f.node('settings-kb-merge-jobs').textContent, /completed/);
  const open = descendants(f.node('settings-kb-merge-jobs')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开任务');
  assert.ok(open); open.onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(getCalls, 1);
  assert.match(f.node('settings-kb-merge-job-meta').textContent, /status completed/);
  assert.equal(f.calls.some(call => call.method === 'grant.grant' || call.method === 'grant.revoke'), false);
  assert.equal(f.calls.some(call => call.method === 'kb.item.update'), false);
});

test('merge capability degradation and grant errors keep base KB and do not auto grant', async t => {
  const noMerge = mergeFixture(t, () => { throw new Error('no merge RPC expected'); }, []);
  const view = createKbView(noMerge.state, {rpc:noMerge.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  assert.equal(noMerge.node('settings-kb-merge-details').hidden, true);
  assert.match(noMerge.node('settings-kb-items').textContent, /Merge source item/);
  assert.equal(noMerge.calls.some(call => call.method.startsWith('kb.merge.')), false);

  const readOnly = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') throw Object.assign(new Error('global read required'), {data:{scope:'global',code:'kb_grant_denied'}});
    throw new Error('unexpected ' + method);
  }, [KB_MERGE]);
  const readView = createKbView(readOnly.state, {rpc:readOnly.rpc, onStatus:() => {}});
  assert.equal(await readView.load(), true);
  assert.equal(readOnly.node('settings-kb-merge-details').hidden, false);
  assert.equal(readOnly.node('settings-kb-merge-apply').hidden, true);
  assert.equal(readOnly.node('settings-kb-merge-cancel').hidden, true);
  assert.match(readOnly.node('settings-kb-merge-capability-note').textContent, /preview 不需要 Grant/);
  assert.doesNotMatch(readOnly.node('settings-kb-merge-capability-note').textContent, /preview\/plan\/list\/get 需要/);
  readOnly.node('settings-kb-merge-preview').onclick();
  for (let i = 0; i < 40 && !readOnly.calls.some(call => call.method === 'kb.merge.preview'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  readOnly.node('settings-kb-merge-plan').onclick();
  for (let i = 0; i < 40 && !readOnly.calls.some(call => call.method === 'kb.merge.plan'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(readOnly.node('settings-kb-merge-status').textContent, /Grant/);
  assert.equal(readOnly.calls.some(call => call.method === 'grant.grant'), false);
  assert.match(readOnly.node('settings-kb-merge-preview-meta').textContent, /active 1/);
});

test('merge apply grant failure and cancel revision CAS require explicit list-then-get reconciliation', async t => {
  let cancelCalls = 0, getCalls = 0, applyCalls = 0, listCalls = 0;
  const f = mergeFixture(t, (method, params) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') {
      applyCalls++;
      throw Object.assign(new Error('global write required'), {data:{scope:'global',code:'kb_grant_denied'}});
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:mergeJob({revision:2})};
    }
    if (method === 'kb.merge.list') {
      listCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        jobs:[mergeJob({revision:2})],total:1};
    }
    if (method === 'kb.merge.cancel') {
      cancelCalls++;
      if (cancelCalls === 1) throw Object.assign(new Error('revision conflict'), {data:{scope:'workspace',code:'kb_merge_revision_mismatch',current_revision:2}});
      assert.equal(params.expected_revision, 2);
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({status:'cancelled',revision:3,cancel_requested:true,counts:{units:1,pending:0,applied:0,skipped:1,failed:0,conflict:0,mappings:1},
          units:[mergeUnit({status:'skipped',applied_at:'now'})]})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(f.node('settings-kb-merge-status').textContent, /Grant/);
  assert.equal(f.node('settings-kb-merge-apply').disabled, false);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, false);
  assert.equal(view.data().merge.barrier, null, 'Grant preflight must not raise barrier');
  f.node('settings-kb-merge-cancel').onclick();
  for (let i = 0; i < 40 && cancelCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(f.node('settings-kb-merge-status').textContent, /current_revision=2/);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(getCalls, 0, 'revision mismatch must not auto-get');
  assert.equal(view.data().merge.barrier.jobId, MERGE_JOB_ID);
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  // get before list is read-only and must NOT clear the barrier.
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
  assert.equal(listCalls, 0);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  assert.ok(view.data().merge.barrier, 'list alone must not clear barrier');
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && f.node('settings-kb-merge-cancel').disabled; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.barrier, null);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, false);
  f.node('settings-kb-merge-cancel').onclick();
  for (let i = 0; i < 40 && cancelCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(cancelCalls, 2);
  assert.match(f.node('settings-kb-merge-job-meta').textContent, /status cancelled/);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.calls.some(call => call.method === 'kb.merge.apply' && call.params.confirm !== true), false);
  const cancelCall = f.calls.find(call => call.method === 'kb.merge.cancel' && call.params.expected_revision === 2);
  assert.deepEqual(Object.keys(cancelCall.params).sort(), ['expected_revision','job_id','source_scope']);
  assert.equal(cancelCall.params.source_scope, 'workspace');
  assert.equal(cancelCall.params.job_id, MERGE_JOB_ID);
});



test('merge partial is explicit reentry and unknown apply blocks automatic retry/cancel', async t => {
  let applyCalls = 0, cancelCalls = 0, getCalls = 0, listCalls = 0;
  const completed = () => mergeJob({status:'completed',revision:3,confirmed_at:'now',completed_at:'now',
    counts:{units:1,pending:0,applied:1,skipped:0,failed:0,conflict:0,mappings:1},
    units:[mergeUnit({status:'applied',applied_revision:1,applied_at:'now'})]});
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') {
      applyCalls++;
      if (applyCalls === 1) return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({status:'partial',revision:2,error:{code:'kb_merge_source_busy'},
          counts:{units:1,pending:1,applied:0,skipped:0,failed:0,conflict:0,mappings:1}})};
      if (applyCalls === 2) return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:completed()};
      throw new Error('network-like failure');
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:mergeJob({revision:1})};
    }
    if (method === 'kb.merge.list') {
      listCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob({revision:1})],total:1};
    }
    if (method === 'kb.merge.cancel') { cancelCalls++; throw new Error('cancel must not be sent'); }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(f.node('settings-kb-merge-status').textContent, /partial/);
  assert.equal(f.node('settings-kb-merge-apply').disabled, false);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, false);
  f.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(applyCalls, 2);
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.apply')[0].params.plan_digest, MERGE_PLAN_DIGEST);
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.apply')[1].params.plan_digest, MERGE_PLAN_DIGEST);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  // New preview/plan then a transport-like apply failure: state unknown, no automatic retry/cancel.
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(applyCalls, 3);
  assert.equal(view.data().merge.applyUncertain, true);
  assert.ok(view.data().merge.barrier);
  assert.equal(view.data().merge.barrier.jobId, MERGE_JOB_ID);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
  assert.equal(f.node('settings-kb-merge-preview').disabled, true);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  f.node('settings-kb-merge-preview').onclick();
  f.node('settings-kb-merge-plan').onclick();
  await mergeTicks();
  assert.equal(applyCalls, 3);
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.preview').length, 2);
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.plan').length, 2);
  f.node('settings-kb-merge-cancel').onclick();
  await mergeTicks();
  assert.equal(cancelCalls, 0);
  assert.equal(applyCalls, 3, 'unknown result must not auto-retry');
  // get before list is read-only and cannot clear the barrier.
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && f.node('settings-kb-merge-apply').disabled; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.applyUncertain, false);
  assert.equal(view.data().merge.barrier, null);
  assert.equal(f.node('settings-kb-merge-apply').disabled, false);
});

test('merge session/scope changes clear local state and make in-flight apply unusable', async t => {
  let releaseApply;
  const pending = new Promise(resolve => { releaseApply = resolve; });
  let applyCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') { applyCalls++; return pending; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  f.state.session = {id:'session-merge-2'};
  view.syncSession(false);
  releaseApply({scope:'workspace',source_scope:'workspace',target_scope:'global',
    job:mergeJob({status:'completed',revision:3})});
  await mergeTicks();
  assert.equal(view.data().merge.job, null);
  assert.equal(view.data().merge.preview, null);
  assert.ok(view.data().merge.barrier, 'session reset during in-flight apply must raise barrier');
  assert.equal(view.data().merge.barrier.jobId, MERGE_JOB_ID);
  assert.equal(view.data().merge.barrier.planDigest, MERGE_PLAN_DIGEST);
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  assert.equal(f.node('settings-kb-merge-preview').disabled, true);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  f.node('settings-kb-merge-preview').onclick();
  f.node('settings-kb-merge-plan').onclick();
  await mergeTicks();
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.preview').length, 1);
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.plan').length, 1);
  f.node('settings-kb-scope').value = 'global';
  f.node('settings-kb-scope').onchange();
  await mergeTicks();
  assert.equal(f.node('settings-kb-merge-details').hidden, true);
  assert.ok(view.data().merge.barrier, 'scope change must preserve barrier');
  assert.equal(view.data().merge.job, null);
});

test('merge apply/list/get reject wrong job/digest/scope payloads and keep terminal state read-only', async t => {
  let mode = 0, getCalls = 0, listCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') {
      if (mode === 0) return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({id:'99999999-9999-4999-8999-999999999999',status:'completed',revision:3})};
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:mergeJob({status:'completed',revision:3})};
    }
    if (method === 'kb.merge.get') { getCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',
      job:mergeJob({id:'99999999-9999-4999-8999-999999999999'})}; }
    if (method === 'kb.merge.list') { listCalls++; return {scope:'global',source_scope:'workspace',target_scope:'global',
      jobs:[mergeJob()],total:1}; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.equal(view.data().merge.job.status, 'planned', 'wrong apply job must not replace selected job');
  assert.equal(view.data().merge.applyUncertain, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.jobs.length, 0, 'wrong list scope rejects the whole page');
  // Refresh selected job with a wrong id must be rejected too.
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.job.id, MERGE_JOB_ID);
  assert.match(f.node('settings-kb-merge-status').textContent, /校验/);
});

test('merge rendering uses safe text and clamps long mapping keys', async t => {
  const malicious = '<img src=x onerror=alert(1)>';
  const longKey = malicious + 'z'.repeat(10000);
  const unit = mergeUnit();
  const mapping = mergeMapping({source_key:longKey, target_key:longKey});
  const job = mergeJob({units:[unit],mappings:[mapping],conflicts:[{kind:malicious,source_ref:MERGE_ITEM_ID,target_ref:MERGE_TARGET_ITEM_ID,code:'<script>alert(1)</script>'}]});
  const plan = mergePlan({job,units:[unit],mappings:[mapping],conflicts:job.conflicts});
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return plan;
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.match(f.node('settings-kb-merge-conflicts').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.match(f.node('settings-kb-merge-conflicts').textContent, /<script>alert\(1\)<\/script>/);
  assert.match(f.node('settings-kb-merge-mappings').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.ok(f.node('settings-kb-merge-mappings').textContent.length < 5000, 'long mapping keys are clipped');
  assert.equal(f.calls.some(call => call.method === 'kb.merge.plan' && call.params.update), false);
});



test('runtime merge capability loss clears and hides merge without touching base KB', async t => {
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  assert.ok(view.data().merge.preview);
  f.state.capabilities.delete(KB_MERGE);
  f.state.capabilities.delete(KB_MERGE_APPLY);
  view.syncSession(true);
  assert.equal(f.node('settings-kb-merge-details').hidden, true);
  assert.equal(view.data().merge.preview, null);
  assert.match(f.node('settings-kb-items').textContent, /Merge source item/);
  f.state.capabilities.add(KB_MERGE);
  f.state.capabilities.add(KB_MERGE_APPLY);
  view.syncSession(true);
  assert.equal(f.node('settings-kb-merge-details').hidden, false);
  assert.equal(view.data().merge.preview, null);
  assert.equal(f.calls.filter(call => call.method === 'kb.merge.preview').length, 1, 'restore must not auto-preview');
});



test('merge reconciliation barrier survives preview/plan attempts and session/scope/capability/clear resets', async t => {
  let previewCalls = 0, planCalls = 0, applyCalls = 0, listCalls = 0, getCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') { previewCalls++; return mergePreview(); }
    if (method === 'kb.merge.plan') { planCalls++; return mergePlan(); }
    if (method === 'kb.merge.apply') { applyCalls++; throw new Error('simulated transport failure'); }
    if (method === 'kb.merge.list') { listCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob({revision:1})],total:1}; }
    if (method === 'kb.merge.get') { getCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:mergeJob({revision:1})}; }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.ok(view.data().merge.barrier);
  assert.equal(view.data().merge.barrier.jobId, MERGE_JOB_ID);
  assert.equal(view.data().merge.barrier.planDigest, MERGE_PLAN_DIGEST);
  assert.equal(f.node('settings-kb-merge-preview').disabled, true);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
  assert.equal(listCalls, 0);
  assert.equal(getCalls, 0);
  assert.equal(f.calls.some(call => call.method === 'grant.grant' || call.method === 'grant.revoke'), false);

  // Direct function entry is blocked too, not only disabled buttons.
  f.node('settings-kb-merge-preview').onclick();
  f.node('settings-kb-merge-plan').onclick();
  await mergeTicks();
  assert.equal(previewCalls, 1);
  assert.equal(planCalls, 1);

  f.state.session = {id:'session-merge-barrier'};
  view.syncSession(false); await mergeTicks();
  assert.ok(view.data().merge.barrier, 'session reset must preserve barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  assert.equal(view.data().merge.job, null);
  assert.equal(f.node('settings-kb-merge-preview').disabled, true);
  f.node('settings-kb-merge-preview').onclick(); f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(previewCalls, 1); assert.equal(planCalls, 1);

  f.node('settings-kb-scope').value = 'global'; f.node('settings-kb-scope').onchange(); await mergeTicks();
  assert.equal(f.node('settings-kb-merge-details').hidden, true);
  assert.ok(view.data().merge.barrier);
  f.node('settings-kb-scope').value = 'workspace'; f.node('settings-kb-scope').onchange(); await mergeTicks();
  assert.ok(view.data().merge.barrier, 'scope roundtrip must preserve barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  f.node('settings-kb-merge-preview').onclick(); f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(previewCalls, 1); assert.equal(planCalls, 1);

  f.state.capabilities.delete(KB_MERGE);
  f.state.capabilities.delete(KB_MERGE_APPLY);
  view.syncSession(true); await mergeTicks();
  assert.equal(f.node('settings-kb-merge-details').hidden, true);
  assert.ok(view.data().merge.barrier, 'capability loss must preserve barrier');
  f.state.capabilities.add(KB_MERGE);
  f.state.capabilities.add(KB_MERGE_APPLY);
  view.syncSession(true); await mergeTicks();
  assert.equal(f.node('settings-kb-merge-details').hidden, false);
  assert.ok(view.data().merge.barrier, 'capability recovery must not clear barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  f.node('settings-kb-merge-preview').onclick(); f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(previewCalls, 1); assert.equal(planCalls, 1);

  view.clear(); await mergeTicks();
  assert.ok(view.data().merge.barrier, 'clear must preserve barrier');
  assert.equal(view.data().merge.job, null);
  assert.equal(f.node('settings-kb-merge-preview').disabled, true);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  assert.equal(listCalls, 0); assert.equal(getCalls, 0);
  f.node('settings-kb-merge-preview').onclick(); f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(previewCalls, 1); assert.equal(planCalls, 1);

  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(listCalls, 1);
  assert.ok(view.data().merge.barrier, 'list alone must not clear barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  const open = descendants(f.node('settings-kb-merge-jobs')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开任务');
  assert.ok(open); open.onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(getCalls, 1);
  assert.equal(view.data().merge.barrier, null);
  assert.equal(view.data().merge.job.id, MERGE_JOB_ID);
  assert.equal(f.node('settings-kb-merge-preview').disabled, false);
});

test('merge barrier list needs exact job id+digest; get other/wrong digest cannot release', async t => {
  const OTHER_JOB = '99999999-9999-4999-8999-999999999999';
  const OTHER_DIGEST = 'f'.repeat(64);
  const otherUnit = mergeUnit({id:'91919191-9191-4919-8919-919191919191',job_id:OTHER_JOB,
    source_ref:'92929292-9292-4292-8292-929292929292',target_id:'93939393-9393-4393-8393-939393939393'});
  const otherMapping = mergeMapping({job_id:OTHER_JOB,source_ref:'94949494-9494-4494-8494-949494949494',
    target_id:'95959595-9595-4595-8595-959595959595'});
  const otherJob = mergeJob({id:OTHER_JOB,plan_digest:OTHER_DIGEST,status:'planned',revision:1,
    units:[otherUnit],mappings:[otherMapping]});
  let listMode = 0, getMode = 0, listCalls = 0, getCalls = 0;
  const f = mergeFixture(t, (method, params) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') throw new Error('simulated transport failure');
    if (method === 'kb.merge.list') {
      listCalls++;
      const original = listMode === 0
        ? mergeJob({plan_digest:OTHER_DIGEST,revision:1})
        : mergeJob({revision:1});
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[original,otherJob],total:2};
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      if (params.job_id === OTHER_JOB) return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:otherJob};
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:getMode === 0 ? mergeJob({plan_digest:OTHER_DIGEST,revision:1}) : mergeJob({revision:1})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.ok(view.data().merge.barrier);

  getMode = 1;
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'get before list must not clear');
  assert.equal(view.data().merge.barrier.listConfirmed, false);

  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'wrong list digest must not confirm');
  assert.equal(view.data().merge.barrier.listConfirmed, false);

  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'get after wrong list still cannot clear without exact list confirmation');
  assert.equal(view.data().merge.barrier.listConfirmed, false);

  listMode = 1;
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'list confirmation alone must not clear');
  assert.equal(view.data().merge.barrier.listConfirmed, true);

  getMode = 0;
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'wrong get digest must not clear');
  assert.equal(view.data().merge.barrier.listConfirmed, true);

  getMode = 1;
  const openOther = descendants(f.node('settings-kb-merge-jobs')).find(node => node.tagName === 'LI'
    && node.textContent.includes(OTHER_JOB));
  assert.ok(openOther);
  descendants(openOther).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && getCalls < 4; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'reading another job must not clear');
  assert.equal(view.data().merge.job.id, OTHER_JOB);

  const openOriginal = descendants(f.node('settings-kb-merge-jobs')).find(node => node.tagName === 'LI'
    && node.textContent.includes(MERGE_JOB_ID));
  assert.ok(openOriginal);
  descendants(openOriginal).find(node => node.tagName === 'BUTTON').onclick();
  for (let i = 0; i < 40 && getCalls < 5; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.barrier, null);
  assert.equal(view.data().merge.job.id, MERGE_JOB_ID);
});

test('merge plan/get/apply detail units and mappings must bind to the same job id', async t => {
  const OTHER = '99999999-9999-4999-8999-999999999999';
  let planCalls = 0, getCalls = 0, listCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') {
      planCalls++;
      if (planCalls === 1) return mergePlan({units:[mergeUnit({job_id:OTHER})]});
      return mergePlan();
    }
    if (method === 'kb.merge.list') {
      listCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob()],total:1};
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({mappings:[mergeMapping({job_id:OTHER})]})};
    }
    if (method === 'kb.merge.apply') {
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({status:'completed',revision:3,counts:{units:1,pending:0,applied:1,skipped:0,failed:0,conflict:0,mappings:1},
          units:[mergeUnit({job_id:OTHER,status:'applied',applied_revision:1})]})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(view.data().merge.plan, null);
  assert.equal(view.data().merge.job, null);
  assert.match(f.node('settings-kb-merge-status').textContent, /units|mappings|绑定/);
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.ok(view.data().merge.plan);
  assert.equal(view.data().merge.job.id, MERGE_JOB_ID);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  const open = descendants(f.node('settings-kb-merge-jobs')).find(node => node.tagName === 'BUTTON');
  assert.ok(open); open.onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.job.id, MERGE_JOB_ID, 'invalid get detail must not replace selected job');
  assert.equal(view.data().merge.barrier, null);
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.ok(view.data().merge.barrier, 'invalid apply detail must raise barrier');
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
});

test('merge step Err with data.code after an applied unit requires list-then-get reconciliation', async t => {
  let applyCalls = 0, cancelCalls = 0, listCalls = 0, getCalls = 0;
  const partialJob = () => mergeJob({status:'partial',revision:2,error:{code:'kb_merge_conflict'},
    counts:{units:1,pending:0,applied:1,skipped:0,failed:0,conflict:0,mappings:1},
    units:[mergeUnit({status:'applied',applied_revision:1,applied_at:'now'})]});
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') {
      applyCalls++;
      throw Object.assign(new Error('step conflict after savepoint'), {data:{scope:'workspace',code:'kb_merge_conflict'}});
    }
    if (method === 'kb.merge.list') {
      listCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[partialJob()],total:1};
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:partialJob()};
    }
    if (method === 'kb.merge.cancel') { cancelCalls++; throw new Error('cancel must not be sent'); }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.equal(applyCalls, 1);
  assert.ok(view.data().merge.barrier, 'any non-Grant step Err must raise barrier');
  assert.equal(view.data().merge.applyUncertain, true);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
  f.node('settings-kb-merge-apply').onclick();
  f.node('settings-kb-merge-cancel').onclick();
  await mergeTicks();
  assert.equal(applyCalls, 1);
  assert.equal(cancelCalls, 0);
  assert.equal(listCalls, 0);
  assert.equal(getCalls, 0);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier);
  const open = descendants(f.node('settings-kb-merge-jobs')).find(node => node.tagName === 'BUTTON');
  assert.ok(open); open.onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.barrier, null);
  assert.equal(view.data().merge.job.status, 'partial');
  assert.match(f.node('settings-kb-merge-units').textContent, /applied/);
  assert.equal(f.node('settings-kb-merge-apply').disabled, false, 'after get, partial explicit reentry is allowed');
});

test('merge unit/mapping rendering enforces 80 row cap with a clear hint', async t => {
  const uuid = n => '00000000-0000-4000-8000-' + String(n).padStart(12, '0');
  const units = [], mappings = [];
  for (let i = 0; i < 81; i++) {
    units.push(mergeUnit({id:uuid(1000 + i),job_id:MERGE_JOB_ID,ordinal:i,
      source_ref:uuid(2000 + i),target_id:uuid(3000 + i)}));
    mappings.push(mergeMapping({job_id:MERGE_JOB_ID,source_ref:uuid(4000 + i),
      target_id:uuid(5000 + i),source_key:'key-' + i,target_key:'target-' + i}));
  }
  const job = mergeJob({counts:{units:81,pending:81,applied:0,skipped:0,failed:0,conflict:0,mappings:81},
    units,mappings});
  const plan = mergePlan({job,units,mappings,counts:{items:1,categories:1,tags:0,evidence:0,relations:0,units:81,mappings:81}});
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return plan;
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.match(f.node('settings-kb-merge-units').textContent, /显示前 80 条，共 81 条/);
  assert.match(f.node('settings-kb-merge-mappings').textContent, /显示前 80 条，共 81 条/);
  const unitCards = descendants(f.node('settings-kb-merge-units')).filter(node => node.tagName === 'LI' && node.className.includes('settings-kb-merge-unit'));
  const mappingCards = descendants(f.node('settings-kb-merge-mappings')).filter(node => node.tagName === 'LI' && node.className.includes('settings-kb-merge-mapping'));
  assert.equal(unitCards.length, 80);
  assert.equal(mappingCards.length, 80);
});



test('merge list revision/status change raises barrier; list alone cannot release it', async t => {
  let listCalls = 0, getCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.list') {
      listCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        jobs:[mergeJob({status:'partial',revision:2,error:{code:'kb_merge_source_busy'}})],total:1};
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({status:'partial',revision:2,error:{code:'kb_merge_source_busy'}})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(view.data().merge.barrier, null);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'list revision/status change must raise barrier');
  assert.equal(view.data().merge.barrier.jobId, MERGE_JOB_ID);
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  assert.equal(f.node('settings-kb-merge-apply').disabled, true);
  assert.equal(f.node('settings-kb-merge-preview').disabled, true);
  assert.equal(f.node('settings-kb-merge-plan').disabled, true);
  assert.equal(getCalls, 0, 'list must not auto-get');
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'list alone must not clear even after confirming');
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  assert.equal(getCalls, 0);
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.barrier, null);
  assert.equal(view.data().merge.job.status, 'partial');
  assert.equal(f.node('settings-kb-merge-apply').disabled, false);
});

test('merge cancel Grant preflight does not raise barrier and retry stays explicit', async t => {
  let cancelCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.cancel') {
      cancelCalls++;
      if (cancelCalls === 1) throw Object.assign(new Error('global write required'), {data:{scope:'global',code:'kb_grant_denied'}});
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',
        job:mergeJob({status:'cancelled',revision:2,cancel_requested:true,
          counts:{units:1,pending:0,applied:0,skipped:1,failed:0,conflict:0,mappings:1},
          units:[mergeUnit({status:'skipped'})]})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-cancel').onclick();
  for (let i = 0; i < 40 && cancelCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(f.node('settings-kb-merge-status').textContent, /Grant/);
  assert.equal(view.data().merge.barrier, null);
  assert.equal(f.node('settings-kb-merge-cancel').disabled, false);
  assert.equal(f.node('settings-kb-merge-apply').disabled, false);
  f.node('settings-kb-merge-cancel').onclick();
  for (let i = 0; i < 40 && cancelCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(cancelCalls, 2);
  assert.equal(view.data().merge.barrier, null);
  assert.match(f.node('settings-kb-merge-job-meta').textContent, /status cancelled/);
});



test('merge list keeps total strictly equal to jobs and rejects truncation/mismatch', async t => {
  let listCalls = 0;
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.list') {
      listCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob()],total:2};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(listCalls, 1);
  assert.equal(view.data().merge.jobs.length, 0);
  assert.match(f.node('settings-kb-merge-status').textContent, /校验|total/);
});



for (const status of ['planned', 'applying']) {
  test('merge apply final response rejects ' + status + ' and requires list-then-get', async t => {
    let applyCalls = 0, cancelCalls = 0, listCalls = 0, getCalls = 0;
    const f = mergeFixture(t, (method) => {
      if (method === 'kb.merge.preview') return mergePreview();
      if (method === 'kb.merge.plan') return mergePlan();
      if (method === 'kb.merge.apply') {
        applyCalls++;
        return {scope:'workspace',source_scope:'workspace',target_scope:'global',
          job:mergeJob({status,revision:2})};
      }
      if (method === 'kb.merge.cancel') { cancelCalls++; throw new Error('cancel must not be sent'); }
      if (method === 'kb.merge.list') {
        listCalls++;
        return {scope:'workspace',source_scope:'workspace',target_scope:'global',
          jobs:[mergeJob({status,revision:2})],total:1};
      }
      if (method === 'kb.merge.get') {
        getCalls++;
        return {scope:'workspace',source_scope:'workspace',target_scope:'global',
          job:mergeJob({status,revision:2})};
      }
      throw new Error('unexpected ' + method);
    });
    const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
    assert.equal(await view.load(), true);
    f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
    f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
    f.node('settings-kb-merge-apply').onclick();
    for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
    await mergeTicks();
    assert.equal(applyCalls, 1);
    assert.ok(view.data().merge.barrier, status + ' response must raise barrier');
    assert.equal(view.data().merge.barrier.jobId, MERGE_JOB_ID);
    assert.equal(view.data().merge.barrier.planDigest, MERGE_PLAN_DIGEST);
    assert.equal(view.data().merge.barrier.listConfirmed, false);
    assert.equal(view.data().merge.job.status, 'planned', 'invalid response must not replace selected job');
    assert.equal(f.node('settings-kb-merge-apply').disabled, true);
    assert.equal(f.node('settings-kb-merge-cancel').disabled, true);
    assert.equal(f.node('settings-kb-merge-preview').disabled, true);
    assert.equal(f.node('settings-kb-merge-plan').disabled, true);
    const applyBefore = applyCalls, cancelBefore = cancelCalls;
    f.node('settings-kb-merge-apply').onclick();
    f.node('settings-kb-merge-cancel').onclick();
    f.node('settings-kb-merge-preview').onclick();
    f.node('settings-kb-merge-plan').onclick();
    await mergeTicks();
    assert.equal(applyCalls, applyBefore, 'barrier must block second apply');
    assert.equal(cancelCalls, cancelBefore, 'barrier must block cancel');
    assert.equal(getCalls, 0, 'no automatic get');
    f.node('settings-kb-merge-refresh').onclick();
    for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
    await mergeTicks();
    assert.ok(view.data().merge.barrier);
    assert.equal(view.data().merge.barrier.listConfirmed, true);
    f.node('settings-kb-merge-refresh-job').onclick();
    for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
    for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
    assert.equal(view.data().merge.barrier, null);
    assert.equal(view.data().merge.job.id, MERGE_JOB_ID);
  });
}

test('merge barrier legal list then failed list must not keep listConfirmed', async t => {
  let listCalls = 0, getCalls = 0, listMode = 'ok';
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') throw new Error('simulated transport failure');
    if (method === 'kb.merge.list') {
      listCalls++;
      if (listMode === 'fail') throw Object.assign(new Error('list transport failure'), {data:{code:'kb_internal'}});
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob({revision:1})],total:1};
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:mergeJob({revision:1})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.ok(view.data().merge.barrier);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  listMode = 'fail';
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'failed list must not clear barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false, 'new failed list attempt invalidates old confirmation');
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'get after failed list must not clear barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  listMode = 'ok';
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.barrier, null);
});

test('merge barrier legal list then invalid list must not keep listConfirmed', async t => {
  let listCalls = 0, getCalls = 0, listMode = 'ok';
  const f = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    if (method === 'kb.merge.apply') throw new Error('simulated transport failure');
    if (method === 'kb.merge.list') {
      listCalls++;
      if (listMode === 'invalid') {
        return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob({revision:1})],total:2};
      }
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[mergeJob({revision:1})],total:1};
    }
    if (method === 'kb.merge.get') {
      getCalls++;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:mergeJob({revision:1})};
    }
    throw new Error('unexpected ' + method);
  });
  const view = createKbView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  f.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  f.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  f.node('settings-kb-merge-apply').onclick(); await mergeTicks();
  assert.ok(view.data().merge.barrier);
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  listMode = 'invalid';
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'invalid list must not clear barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false, 'invalid list attempt invalidates old confirmation');
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'get after invalid list must not clear barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, false);
  listMode = 'ok';
  f.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  f.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().merge.barrier, null);
});

function teamV10View(sessionId, overrides = {}) {
  const leader = {id:'member-1',team_id:'team-1',name:'Leader',role:'leader',status:'active',context:'',revision:1};
  const busy = {id:'member-2',team_id:'team-1',name:'Busy worker',role:'member',status:'active',context:'',revision:1};
  const stopped = {id:'member-3',team_id:'team-1',name:'Stopped worker',role:'member',status:'stopped',context:'',revision:2};
  const base = {session_id:sessionId,team:{id:'team-1',leader_member_id:'member-1'},leader,members:[leader,busy,stopped],
    tasks:[
      {id:'task-auto',team_id:'team-1',subject:'Auto eligibility',description:'',status:'pending',assignment_mode:'auto',owner_member_id:null,blocked_by:[],write_scopes:[],priority:0,revision:1,created_at:'now',updated_at:'now'},
      {id:'task-manual',team_id:'team-1',subject:'Manual task',description:'',status:'pending',assignment_mode:'manual',owner_member_id:null,blocked_by:[],write_scopes:[],priority:1,revision:1,created_at:'now',updated_at:'now'},
    ],
    board:{entries:[],locks:[]},plan:{session_id:sessionId,revision:1,items:[]},
    capabilities:{single_turn:true,tools:false,auto_dispatch:false,queue_stealing:true,await:false,auto_wake:false},
    activity:{members:[
      {member_id:'member-1',name:'Leader',state:'idle',active_dispatch_id:null,active_run_id:null,lease_deadline:null},
      {member_id:'member-2',name:'Busy worker',state:'busy',active_dispatch_id:'disp-1',active_run_id:'run-1',lease_deadline:'2026-11-03T12:00:00Z'},
      {member_id:'member-3',name:'Stopped worker',state:'stopped',active_dispatch_id:null,active_run_id:null,lease_deadline:null},
    ],active_dispatches:[{id:'disp-1',task_id:'task-auto',member_id:'member-2',run_id:'run-1',status:'running',attempt:1,process_epoch:'epoch-1',lease_deadline:'2026-11-03T12:00:00Z',created_at:'now'}],
      active_runs:[{id:'run-1',member_id:'member-2',task_id:'task-auto',status:'running',created_at:'now'}],
      recent_completions:[
        {id:'comp-stopped',member_id:'member-3',run_id:'run-old',task_id:null,status:'stopped',summary:'stopped by user',error_kind:'cancelled',error_code:'stopped',created_at:'now'},
        {id:'comp-orphan',member_id:'member-2',run_id:'run-old-2',task_id:'task-manual',status:'orphaned',summary:'orphaned recovery',error_kind:'orphaned',error_code:'lost',created_at:'now'},
        {id:'comp-failed',member_id:'member-1',run_id:'run-old-3',task_id:null,status:'failed',summary:'provider failure',error_kind:'provider',error_code:'ERR',created_at:'now'},
      ]},
  };
  return {...base,...overrides};
}
function teamV10Fixture(t, {caps = [...TEAM_CAPABILITIES, 'team.completion.list'], auto = false, session = {id:'session-1'}, onStop = null, onGet = null, onCompletion = null} = {}) {
  const saved = [], completions = [];
  let view = teamV10View(session.id), completionReply = undefined;
  view.capabilities.auto_dispatch = auto;
  const handler = (method, params) => {
    if (method === 'team.get') return onGet ? onGet(params) : view;
    if (method === 'team.message.list') return [];
    if (method === 'team.completion.list') return onCompletion ? onCompletion(params) : (completionReply === undefined ? [...completions] : completionReply);
    if (method === 'team.task.save') { saved.push({params}); return {}; }
    if (method === 'team.member.stop') return onStop ? onStop(params) : {id:params.member_id,status:'stopped'};
    throw new Error('unexpected ' + method);
  };
  const f = fixture(t, caps, handler, session);
  return {f, saved, completions, get view(){return view;}, set view(next){view = next;},
    set completionReply(next){completionReply = next;}, get completionReply(){return completionReply;}};
}
function waitTicks(n = 20) { return new Promise(resolve => setTimeout(resolve, n)); }

test('v10 activity snapshot and explicit completion list are read-only and independent of auto', async t => {
  const setup = teamV10Fixture(t);
  const view = createTeamView(setup.f.state, {rpc:setup.f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const text = setup.f.node('settings-team-activity-details').hidden === false
    ? setup.f.node('settings-team-members').textContent + setup.f.node('settings-team-activity-dispatches').textContent
      + setup.f.node('settings-team-activity-runs').textContent + setup.f.node('settings-team-activity-completions').textContent
      + setup.f.node('settings-team-activity-note').textContent
    : '';
  assert.equal(setup.f.node('settings-team-activity-details').hidden, false);
  assert.match(text, /Busy worker/);
  assert.match(text, /活动：空闲/);
  assert.match(text, /活动：忙碌/);
  assert.match(text, /活动：已停止/);
  assert.match(text, /disp-1/);
  assert.match(text, /run-1/);
  assert.match(text, /已停止/);
  assert.match(text, /失联（孤儿）/);
  assert.match(text, /auto_dispatch=false/);
  assert.equal(setup.f.calls.some(call => call.method === 'team.member.invoke'), false);
  assert.equal(setup.f.calls.some(call => call.method === 'team.task.claim_next'), false);
  setup.completions.push(...teamV10View('session-1').activity.recent_completions);
  setup.f.node('settings-team-completion-refresh').onclick();
  for (let i = 0; i < 40 && !setup.f.calls.some(call => call.method === 'team.completion.list'); i++) await waitTicks(0);
  for (let i = 0; i < 40 && view.isCompletionBusy(); i++) await waitTicks(0);
  const completionCall = setup.f.calls.find(call => call.method === 'team.completion.list');
  assert.deepEqual(completionCall.params, {session_id:'session-1',limit:50});
  assert.match(setup.f.node('settings-team-completion-list').textContent, /stopped by user/);
  assert.equal(setup.f.calls.some(call => call.method === 'team.task.save'), false);
  setup.completions.length = 0;
  setup.f.node('settings-team-completion-refresh').onclick();
  for (let i = 0; i < 40 && setup.f.calls.filter(call => call.method === 'team.completion.list').length < 2; i++) await waitTicks(0);
  for (let i = 0; i < 40 && view.isCompletionBusy(); i++) await waitTicks(0);
  assert.match(setup.f.node('settings-team-completion-list').textContent, /当前没有持久 completion/);
  assert.match(setup.f.node('settings-team-completion-status').textContent, /已读取 0 条/);
});

test('team.activity busy pending is consumed while inactive and reactivates only once', async t => {
  let releaseGet;
  const firstGet = new Promise(resolve => { releaseGet = resolve; });
  const setup = teamV10Fixture(t, {onGet:async () => { await firstGet; return teamV10View('session-1'); }});
  const timeouts = [];
  const clock = {
    setTimeout(fn, ms) {
      const entry = {ms, cleared:false};
      entry.fn = () => { if (!entry.cleared) fn(); };
      timeouts.push(entry); return entry;
    },
    clearTimeout(entry) { if (entry) entry.cleared = true; },
  };
  const view = createTeamView(setup.f.state, {rpc:setup.f.rpc, clock, onStatus:() => {}});
  view.syncSession(true);
  assert.equal(view.isBusy(), true);
  assert.equal(view.noteActivity({session_id:'session-1',kind:'run',status:'running'},{active:true}), true);
  view.syncSession(false);
  releaseGet();
  for (let i = 0; i < 40 && view.isBusy(); i++) await waitTicks(0);
  assert.equal(timeouts.length, 0, 'inactive views must not start a team reload timer');
  assert.equal(view.activityStale(), true);
  view.syncSession(true);
  assert.equal(timeouts.length, 1);
  await timeouts[0].fn();
  for (let i = 0; i < 40 && view.isBusy(); i++) await waitTicks(0);
  assert.equal(setup.f.calls.filter(call => call.method === 'team.get').length, 2);
  assert.equal(timeouts.length, 1, 'the old busy marker must not schedule a duplicate after reactivation');
});

test('team.activity is invalidation only: debounce, active/busy/inactive, stale session, clear and XSS-safe', async t => {
  const setup = teamV10Fixture(t);
  const timeouts = [];
  const clock = {
    setTimeout(fn, ms) {
      const entry = {ms, cleared:false};
      entry.fn = () => { if (!entry.cleared) fn(); };
      timeouts.push(entry); return entry;
    },
    clearTimeout(entry) { if (entry) entry.cleared = true; },
  };
  const view = createTeamView(setup.f.state, {rpc:setup.f.rpc, clock, onStatus:(message) => { setup.f.node('settings-team-status').textContent = message; }});
  view.syncSession(true);
  for (let i = 0; i < 40 && view.isBusy(); i++) await waitTicks(0);
  assert.equal(view.isLoaded(), true);
  const before = setup.f.calls.filter(call => call.method === 'team.get').length;
  assert.equal(view.noteActivity({session_id:'session-1',kind:'completion',status:'stopped',summary:'<img src=x>'},{active:true}), true);
  assert.equal(timeouts.length, 1);
  assert.equal(timeouts[0].ms, 150);
  await timeouts[0].fn();
  for (let i = 0; i < 40 && setup.f.calls.filter(call => call.method === 'team.get').length <= before; i++) await waitTicks(0);
  assert.equal(setup.f.calls.filter(call => call.method === 'team.get').length, before + 1);
  assert.match(setup.f.node('settings-team-activity-event').textContent, /kind=completion/);
  assert.doesNotMatch(setup.f.node('settings-team-activity-event').textContent, /<img/);
  assert.equal(setup.f.calls.some(call => call.method === 'team.member.invoke'), false);
  assert.equal(setup.f.calls.some(call => call.method === 'team.task.claim_next'), false);
  assert.equal(setup.f.calls.some(call => call.method === 'team.task.save'), false);
  assert.equal(setup.f.calls.some(call => call.method === 'team.member.stop'), false);
  assert.equal(view.noteActivity({session_id:'other',kind:'completion',status:'stopped'},{active:true}), false);
  const afterOther = timeouts.length;

  assert.equal(view.noteActivity({session_id:'session-1',kind:'completion',status:'stopped'},{active:false}), true);
  assert.equal(timeouts.length, afterOther);
  view.syncSession(true);
  for (let i = 0; i < 40 && timeouts.length < afterOther + 1; i++) await waitTicks(0);
  assert.equal(timeouts.length, afterOther + 1);
  await timeouts[timeouts.length - 1].fn();
  for (let i = 0; i < 40 && view.isBusy(); i++) await waitTicks(0);

  view.noteActivity({session_id:'session-1',kind:'completion',status:'stopped'},{active:true});
  view.clear();
  const timer = timeouts[timeouts.length - 1];
  assert.equal(timer.cleared, true);
  const clearedCalls = setup.f.calls.length;
  await timer.fn();
  assert.equal(setup.f.calls.length, clearedCalls);
});

test('late completion response cannot overwrite a newer session read', async t => {
  let releaseFirst;
  const first = new Promise(resolve => { releaseFirst = resolve; });
  let requests = 0;
  const oldRows = teamV10View('session-1').activity.recent_completions;
  const setup = teamV10Fixture(t, {onCompletion:async () => {
    const own = ++requests;
    if (own === 1) { await first; return oldRows; }
    return [];
  }});
  const view = createTeamView(setup.f.state, {rpc:setup.f.rpc, onStatus:() => {}});
  await view.load();
  const stale = view.loadCompletion();
  for (let i = 0; i < 40 && requests < 1; i++) await waitTicks(0);
  assert.equal(view.isCompletionBusy(), true);
  setup.f.state.session = {id:'session-2'};
  view.syncSession(false);
  assert.equal(await view.loadCompletion(), true);
  assert.deepEqual(view.completionRows(), []);
  releaseFirst();
  assert.equal(await stale, false);
  assert.deepEqual(view.completionRows(), [], 'the late old-session response must not replace the new empty read');
  assert.deepEqual(setup.f.calls.filter(call => call.method === 'team.completion.list').map(call => call.params.session_id), ['session-1','session-2']);
  view.clear();
});

test('activity malformed only hides auto subarea; completion malformed preserves old data; long/XSS text stays text', async t => {
  const setup = teamV10Fixture(t);
  setup.view = teamV10View('session-1');
  setup.view.activity = {members:[]};
  const view = createTeamView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-team-status').textContent = message; }});
  assert.equal(await view.load(), true);
  assert.match(setup.f.node('settings-team-activity-status').textContent, /不符合合同/);
  assert.match(setup.f.node('settings-team-activity-dispatches').textContent, /未渲染/);
  assert.match(setup.f.node('settings-team-tasks').textContent, /Auto eligibility/);
  assert.match(setup.f.node('settings-team-members').textContent, /Leader/);
  assert.equal(setup.f.node('settings-team-completion-refresh').disabled, false);
  setup.view = teamV10View('session-1');
  setup.view.activity.active_dispatches[0].attempt = '1';
  assert.equal(await view.load(), true, 'malformed activity must not fail the base team load');
  assert.match(setup.f.node('settings-team-activity-status').textContent, /不符合合同/);
  assert.match(setup.f.node('settings-team-activity-dispatches').textContent, /未渲染/);
  setup.completions.push(...teamV10View('session-1').activity.recent_completions);
  setup.f.node('settings-team-completion-refresh').onclick();
  for (let i = 0; i < 40 && view.isCompletionBusy(); i++) await waitTicks(0);
  const bad = setup.f.calls.find(call => call.method === 'team.completion.list');
  assert.ok(bad);
  assert.match(setup.f.node('settings-team-completion-status').textContent, /已读取 3 条/);
  const preserved = setup.f.node('settings-team-completion-list').textContent;
  const rejectCompletion = async reply => {
    const before = setup.f.calls.filter(call => call.method === 'team.completion.list').length;
    setup.completionReply = reply;
    setup.f.node('settings-team-completion-refresh').onclick();
    for (let i = 0; i < 40 && view.isCompletionBusy(); i++) await waitTicks(0);
    assert.equal(setup.f.calls.filter(call => call.method === 'team.completion.list').length, before + 1, 'malformed reads must not retry');
    assert.match(setup.f.node('settings-team-completion-status').textContent, /不符合合同/);
    assert.equal(setup.f.node('settings-team-completion-list').textContent, preserved);
  };
  await rejectCompletion({completions:[]});
  await rejectCompletion([{...teamV10View('session-1').activity.recent_completions[0],status:'unknown'}]);
  await rejectCompletion({});

  const malicious = '<img src=x onerror=alert(1)>' + 'A'.repeat(2500);
  setup.view = teamV10View('session-1');
  setup.view.activity.recent_completions[0].summary = malicious;
  setup.view.activity.members[0].name = '<script>alert(2)</script>';
  const loadedAgain = await view.load();
  const memberText = setup.f.node('settings-team-members').textContent;
  assert.match(memberText, /<script>alert\(2\)<\/script>/);
  assert.equal(descendants(setup.f.node('settings-team-members')).some(node => node.tagName === 'SCRIPT'), false);
  const recent = setup.f.node('settings-team-activity-completions').textContent;
  assert.match(recent, /<img src=x onerror=alert\(1\)>/);
  assert.match(recent, /显示已截断/);
  assert.equal(setup.f.calls.some(call => call.method === 'team.task.save'), false);
  view.clear();
});

function evidenceCandidateItem(id, evidence) {
  return {id,category_id:'cat-1',title:'Evidence item ' + id,body:'body',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:2,tags:[],related_labels:[],evidence,relations:[],revisions:[]};
}
function evidenceCandidateProposal(id, target, candidate, overrides = {}) {
  return {scope:'workspace',id,target_item_id:target,base_revision:2,candidate,candidate_digest:'digest-' + id,
    reason:'evidence reason',status:'pending_review',revision:1,created_by:'leader',created_at:'now',
    reviewed_by:null,reviewed_at:null,review_note:null,applied_revision:null,result:null,error:null,operation_id:null,...overrides};
}
function evidenceFixture(t, {supported = true} = {}) {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  let evidence = [
    {id:'ev-1',item_id:'item-1',kind:'manual',locator:'old locator one',excerpt:'old excerpt one',captured_at:'2026-11-03T10:00:00Z',created_at:'now'},
    {id:'ev-2',item_id:'item-1',kind:'file',locator:'old locator two',excerpt:'',captured_at:'2026-11-03T10:01:00Z',created_at:'now'},
  ];
  const item1 = () => evidenceCandidateItem('item-1', evidence.map(ev => ({...ev})));
  const item2 = () => evidenceCandidateItem('item-2', [{id:'ev-9',item_id:'item-2',kind:'url',locator:'second item',excerpt:'',captured_at:'2026-11-03T10:02:00Z',created_at:'now'}]);
  const proposals = [];
  const calls = [];
  const f = fixture(t, caps, (method, params) => {
    calls.push({method, params});
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,proposal_candidate_fields:supported ? ['evidence'] : [],
      limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:2,active_items:2,draft_items:0,evidence:evidence.length,relations:0,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:2,offset:0,limit:50,items:[item1(),item2()]};
    if (method === 'kb.item.get') return {scope:params.scope,item:params.id === 'item-2' ? item2() : item1()};
    if (method === 'kb.proposal.list') return {scope:'workspace',total:proposals.length,offset:0,limit:20,proposals:[...proposals]};
    if (method === 'kb.proposal.get') {
      const proposal = proposals.find(p => p.id === params.proposal_id);
      if (!proposal) throw new Error('missing proposal');
      return {scope:'workspace',proposal};
    }
    if (method === 'kb.proposal.create') {
      const proposal = evidenceCandidateProposal('prop-new-' + (proposals.length + 1), params.target_item_id, params.candidate);
      proposals.push(proposal);
      return {scope:'workspace',proposal};
    }
    if (method === 'kb.proposal.approve') {
      const proposal = proposals.find(p => p.id === params.proposal_id);
      const updated = {...proposal,status:'approved',revision:2,applied_revision:3,reviewed_by:'user',reviewed_at:'now',result:{item_id:proposal.target_item_id,revision:3}};
      Object.assign(proposal, updated);
      return {scope:'workspace',proposal:updated};
    }
    throw new Error('unexpected ' + method);
  });
  return {f, calls, proposals, get evidence(){return evidence;}, set evidence(next){evidence = next;}, item1, item2};
}
async function openFirstItem(f) {
  const open = descendants(f.node('settings-kb-items')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  assert.ok(open);
  open.onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Evidence item item-1'; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
function evidenceRows(f) { return descendants(f.node('settings-kb-candidate-evidence-rows')).filter(node => node.dataset?.evidenceUid); }
function rowField(row, field) {
  return descendants(row).find(node => node.dataset?.evidenceField === field);
}
async function waitBusy(view, ms = 40) {
  for (let i = 0; i < ms && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
}
async function waitReview(view, ms = 40) {
  for (let i = 0; i < ms && view.isReviewBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
}

test('evidence candidate editor defaults off, sends exact replacement set, stable IDs and [] clear', async t => {
  const setup = evidenceFixture(t);
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true);
  await waitReview(view);
  await openFirstItem(setup.f);
  assert.equal(setup.f.node('settings-kb-candidate-evidence').hidden, false);
  assert.equal(setup.f.node('settings-kb-candidate-evidence-enable').checked, false);
  assert.match(setup.f.node('settings-kb-candidate-evidence-status').textContent, /未启用|已清空/);
  setup.f.node('settings-kb-item-title').value = 'Baseline title only';
  setup.f.node('settings-kb-proposal-reason').value = 'baseline reason';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const baseline = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.deepEqual(baseline.params.candidate, {title:'Baseline title only'});
  assert.equal(setup.calls.some(call => call.method === 'kb.evidence.add' || call.method === 'kb.evidence.remove'), false);
  assert.equal(setup.calls.some(call => call.method === 'kb.item.update'), false);

  const checkbox = setup.f.node('settings-kb-candidate-evidence-enable');
  checkbox.checked = true; checkbox.onchange();
  assert.equal(setup.f.node('settings-kb-candidate-evidence-rows').hidden, false);
  let rows = evidenceRows(setup.f);
  assert.equal(rows.length, 2);
  const first = rows[0];
  const locator = rowField(first, 'locator');
  locator.value = 'changed locator one'; locator.oninput();
  setup.f.node('settings-kb-candidate-evidence-add').onclick();
  rows = evidenceRows(setup.f);
  assert.equal(rows.length, 3);
  const added = rows[2];
  const kind = rowField(added, 'kind'); kind.value = 'url'; kind.onchange();
  const newLocator = rowField(added, 'locator'); newLocator.value = 'https://example.test/evidence'; newLocator.oninput();
  const newExcerpt = rowField(added, 'excerpt'); newExcerpt.value = 'new excerpt'; newExcerpt.oninput();
  const newCaptured = rowField(added, 'captured_at'); newCaptured.value = '2026-11-03T11:00:00Z'; newCaptured.oninput();
  const secondRow = evidenceRows(setup.f).find(row => row.textContent.includes('ev-2'));
  descendants(secondRow).find(node => node.tagName === 'BUTTON' && node.textContent === '移除该证据行').onclick();
  setup.f.node('settings-kb-item-title').value = 'With changed evidence';
  setup.f.node('settings-kb-proposal-reason').value = 'changed evidence reason';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.create').length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const changed = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(changed.params.candidate.evidence.length, 2);
  assert.equal(changed.params.candidate.evidence[0].id, 'ev-1');
  assert.equal(changed.params.candidate.evidence[0].locator, 'changed locator one');
  assert.equal(Object.hasOwn(changed.params.candidate.evidence[1], 'id'), false);
  assert.equal(changed.params.candidate.evidence[1].kind, 'url');
  assert.equal(changed.params.candidate.evidence[1].locator, 'https://example.test/evidence');
  assert.equal(changed.params.candidate.evidence.some(row => row.id === 'ev-2'), false);
  assert.equal(setup.calls.some(call => call.method === 'kb.evidence.add' || call.method === 'kb.evidence.remove'), false);

  checkbox.checked = true; checkbox.onchange();
  rows = evidenceRows(setup.f);
  assert.equal(rows.length, 2);
  while (evidenceRows(setup.f).length) {
    const buttons = descendants(setup.f.node('settings-kb-candidate-evidence-rows')).filter(node => node.tagName === 'BUTTON' && node.textContent === '移除该证据行');
    buttons[0].onclick();
  }
  setup.f.node('settings-kb-item-title').value = 'Clear all evidence';
  setup.f.node('settings-kb-proposal-reason').value = 'clear all reason';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.create').length < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const cleared = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.deepEqual(cleared.params.candidate.evidence, []);

  checkbox.checked = true; checkbox.onchange();
  const invalidLocator = rowField(evidenceRows(setup.f)[0], 'locator');
  invalidLocator.value = ''; invalidLocator.oninput();
  setup.f.node('settings-kb-item-title').value = 'Invalid evidence';
  setup.f.node('settings-kb-proposal-reason').value = 'invalid evidence reason';
  const beforeInvalid = setup.calls.filter(call => call.method === 'kb.proposal.create').length;
  setup.f.node('settings-kb-proposal-create').onclick();
  assert.equal(setup.calls.filter(call => call.method === 'kb.proposal.create').length, beforeInvalid);
  assert.match(setup.f.node('settings-kb-status').textContent, /locator 不能为空/);
  assert.equal(evidenceRows(setup.f).length, 2);
  invalidLocator.value = 'valid locator'; invalidLocator.oninput();
  const invalidKind = rowField(evidenceRows(setup.f)[0], 'kind'); invalidKind.value = 'bogus'; invalidKind.onchange();
  setup.f.node('settings-kb-proposal-create').onclick();
  assert.equal(setup.calls.filter(call => call.method === 'kb.proposal.create').length, beforeInvalid);
  assert.match(setup.f.node('settings-kb-status').textContent, /kind 非法/);
  invalidKind.value = 'manual'; invalidKind.onchange();
  const invalidTime = rowField(evidenceRows(setup.f)[0], 'captured_at'); invalidTime.value = 'not-rfc3339'; invalidTime.oninput();
  setup.f.node('settings-kb-proposal-create').onclick();
  assert.equal(setup.calls.filter(call => call.method === 'kb.proposal.create').length, beforeInvalid);
  assert.match(setup.f.node('settings-kb-status').textContent, /RFC 3339/);
  assert.equal(setup.calls.some(call => call.method === 'kb.evidence.add' || call.method === 'kb.evidence.remove'), false);
});

test('evidence candidate diff is ID-based, order-insensitive, new rows always added, XSS-safe', async t => {
  const setup = evidenceFixture(t);
  const active = [
    {id:'ev-a',item_id:'item-1',kind:'manual',locator:'same locator',excerpt:'same',captured_at:'2026-11-03T10:00:00Z',created_at:'now'},
    {id:'ev-b',item_id:'item-1',kind:'file',locator:'to modify',excerpt:'old',captured_at:'2026-11-03T10:00:00Z',created_at:'now'},
    {id:'ev-removed',item_id:'item-1',kind:'url',locator:'removed locator',excerpt:'gone',captured_at:'2026-11-03T10:00:00Z',created_at:'now'},
  ];
  setup.evidence = active;
  const candidateEvidence = [
    {id:'ev-b',kind:'file',locator:'modified locator',excerpt:'new',captured_at:'2026-11-03T10:01:00Z'},
    {kind:'manual',locator:'<img src=x onerror=alert(1)>' + 'B'.repeat(2500),excerpt:'new row',captured_at:'2026-11-03T10:02:00Z'},
    {id:'ev-a',kind:'manual',locator:'same locator',excerpt:'same',captured_at:'2026-11-03T10:00:00Z'},
  ];
  setup.proposals.push(evidenceCandidateProposal('prop-diff','item-1',{evidence:candidateEvidence}));
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true);
  await waitReview(view);
  const open = descendants(setup.f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开提案');
  assert.ok(open); open.onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitReview(view);
  const diff = setup.f.node('settings-kb-review-diff').textContent;
  assert.match(diff, /active 3 条 · candidate 3 条/);
  assert.match(diff, /added 1 · modified 1 · removed 1 · unchanged 1/);
  assert.match(diff, /added · 新增（无持久 ID）/);
  assert.match(diff, /modified · id 不变/);
  assert.match(diff, /unchanged/);
  assert.match(diff, /removed/);
  assert.match(diff, /<img src=x onerror=alert\(1\)>/);
  assert.match(diff, /显示已截断/);
  assert.equal(descendants(setup.f.node('settings-kb-review-diff')).some(node => node.tagName === 'IMG'), false);
  assert.equal(descendants(setup.f.node('settings-kb-review-diff')).some(node => node.tagName === 'SCRIPT'), false);

  setup.proposals[0].candidate = {evidence:[
    {id:'ev-a',kind:'manual',locator:'same locator',excerpt:'same',captured_at:'2026-11-03T10:00:00Z'},
    {id:'ev-b',kind:'file',locator:'to modify',excerpt:'old',captured_at:'2026-11-03T10:00:00Z'},
    {id:'ev-removed',kind:'url',locator:'removed locator',excerpt:'gone',captured_at:'2026-11-03T10:00:00Z'},
  ]};
  setup.f.node('settings-kb-review-reload-proposal').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.get').length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitReview(view);
  const reordered = setup.f.node('settings-kb-review-diff').textContent;
  assert.match(reordered, /added 0 · modified 0 · removed 0 · unchanged 3/);

  setup.proposals[0].candidate = {evidence:[
    {id:'ev-a',kind:'manual',locator:'same locator'},
    {id:'ev-a',kind:'file',locator:'duplicate id'},
  ]};
  setup.f.node('settings-kb-review-reload-proposal').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.get').length < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitReview(view);
  assert.match(setup.f.node('settings-kb-review-diff').textContent, /重复\/非法行/);
  assert.equal(setup.calls.some(call => call.method === 'kb.evidence.add' || call.method === 'kb.evidence.remove'), false);
});

test('evidence editor absent without summary field and resets on item switch', async t => {
  const setup = evidenceFixture(t, {supported:false});
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view);
  await openFirstItem(setup.f);
  assert.equal(setup.f.node('settings-kb-candidate-evidence').hidden, true);
  setup.f.node('settings-kb-item-title').value = 'No evidence field';
  setup.f.node('settings-kb-proposal-reason').value = 'no evidence field reason';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(Object.hasOwn(create.params.candidate, 'evidence'), false);

  const supported = evidenceFixture(t);
  const view2 = createKbView(supported.f.state, {rpc:supported.f.rpc, onStatus:(message) => { supported.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view2.load(), true); await waitReview(view2);
  await openFirstItem(supported.f);
  const checkbox = supported.f.node('settings-kb-candidate-evidence-enable');
  checkbox.checked = true; checkbox.onchange();
  assert.equal(evidenceRows(supported.f).length, 2);
  const secondButton = descendants(supported.f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON' && node.textContent === '打开详情')[1];
  secondButton.onclick();
  for (let i = 0; i < 40 && supported.f.node('settings-kb-item-title').value !== 'Evidence item item-2'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(supported.f.node('settings-kb-candidate-evidence-enable').checked, false);
  assert.equal(supported.f.node('settings-kb-candidate-evidence-rows').hidden, true);
  assert.match(supported.f.node('settings-kb-candidate-evidence-status').textContent, /未启用|已清空/);
});

test('identical new evidence rows are not deduplicated and never receive browser IDs', async t => {
  const setup = evidenceFixture(t);
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view);
  await openFirstItem(setup.f);
  const checkbox = setup.f.node('settings-kb-candidate-evidence-enable');
  checkbox.checked = true; checkbox.onchange();
  setup.f.node('settings-kb-candidate-evidence-add').onclick();
  setup.f.node('settings-kb-candidate-evidence-add').onclick();
  const rows = evidenceRows(setup.f);
  for (const row of rows.slice(-2)) {
    const kind = rowField(row, 'kind'); kind.value = 'manual'; kind.onchange();
    const locator = rowField(row, 'locator'); locator.value = 'identical new locator'; locator.oninput();
    const excerpt = rowField(row, 'excerpt'); excerpt.value = 'identical new excerpt'; excerpt.oninput();
    const captured = rowField(row, 'captured_at'); captured.value = '2026-11-03T12:30:00Z'; captured.oninput();
  }
  setup.f.node('settings-kb-item-title').value = 'Duplicate new evidence';
  setup.f.node('settings-kb-proposal-reason').value = 'duplicate new evidence';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  const added = create.params.candidate.evidence.filter(row => !Object.hasOwn(row, 'id'));
  assert.equal(added.length, 2);
  assert.equal(added[0].locator, 'identical new locator');
  assert.equal(added[1].locator, 'identical new locator');
  assert.equal(setup.calls.some(call => call.method === 'kb.evidence.add' || call.method === 'kb.evidence.remove'), false);
});

const REL_TARGET = '11111111-1111-4111-8111-111111111111';
const REL_OTHER = '22222222-2222-4222-8222-222222222222';
const REL_THIRD = '33333333-3333-4333-8333-333333333333';
const REL_FOURTH = '44444444-4444-4444-8444-444444444444';
const REL_OUT_ONE = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
const REL_OUT_TWO = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
const REL_INCOMING = 'cccccccc-cccc-4ccc-8ccc-cccccccccccc';
const REL_EV_ONE = 'dddddddd-dddd-4ddd-8ddd-dddddddddddd';
const REL_EV_TWO = 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee';
function relationItemSummary(id, title, revision) {
  return {id,category_id:'cat-1',title,status:'active',confidence:0.5,revision,tags:[],related_labels:[]};
}
function relationItem(id, title, revision, relations = [], evidence = []) {
  return {...relationItemSummary(id, title, revision), body:'body',process:'p',structure:'s',relation_summary:'r',
    evidence,relations,revisions:[],size_bytes:1};
}
function relationRecord(id, from, to, overrides = {}) {
  return {id,from_item_id:from,to_item_id:to,relation_type:'causal',direction:'forward',
    process_note:'process note',structure_note:'structure note',confidence:0.6,evidence_ids:[],
    created_at:'now',updated_at:'now',...overrides};
}
function relationFixture(t, {summary = true, relations = null, endpointMode = 'ok', endpointDelay = null, endpointFailId = null} = {}) {
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  let targetRelations = relations ? relations.slice() : [
    relationRecord(REL_OUT_ONE, REL_TARGET, REL_OTHER, {evidence_ids:[REL_EV_ONE]}),
    relationRecord(REL_OUT_TWO, REL_TARGET, REL_THIRD, {relation_type:'association', confidence:0.4}),
    relationRecord(REL_INCOMING, REL_OTHER, REL_TARGET, {relation_type:'dependency', direction:'reverse'}),
  ];
  const proposals = [], calls = [];
  let createFails = false;
  const item1 = () => relationItem(REL_TARGET, 'Relation target', 2, targetRelations.map(rel => ({...rel})), [
    {id:REL_EV_ONE,item_id:REL_TARGET,kind:'manual',locator:'target evidence',excerpt:'',captured_at:'2026-11-03T10:00:00Z',created_at:'now'},
  ]);
  const item2 = () => relationItem(REL_OTHER, 'Other endpoint', 5, [], [
    {id:REL_EV_TWO,item_id:REL_OTHER,kind:'file',locator:'other evidence',excerpt:'',captured_at:'2026-11-03T10:00:00Z',created_at:'now'},
  ]);
  const item3 = () => relationItem(REL_THIRD, 'Third endpoint', 7, [], []);
  const item4 = () => relationItem(REL_FOURTH, 'Fourth endpoint', 11, [], []);
  const byId = id => id === REL_TARGET ? item1() : id === REL_OTHER ? item2() : id === REL_THIRD ? item3() : id === REL_FOURTH ? item4() : null;
  const f = fixture(t, caps, (method, params) => {
    calls.push({method, params});
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,
      proposal_candidate_fields:summary ? ['evidence','relations'] : [],limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:4,active_items:4,draft_items:0,evidence:2,relations:targetRelations.length,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:4,offset:0,limit:50,items:[item1(),item2(),item3(),item4()].map(item => ({...item,evidence:undefined,relations:undefined,body:undefined,process:undefined,structure:undefined,relation_summary:undefined,revisions:undefined,size_bytes:undefined}))};
    if (method === 'kb.item.get') {
      if (endpointFailId && params.id === endpointFailId) throw new Error('endpoint revision unavailable');
      if (endpointMode === 'wrong-scope' && params.id !== REL_TARGET) return {scope:'global',item:byId(params.id)};
      if (endpointDelay && params.id !== REL_TARGET) return endpointDelay(params);
      return {scope:params.scope,item:byId(params.id)};
    }
    if (method === 'kb.proposal.list') return {scope:'workspace',total:proposals.length,offset:0,limit:20,proposals:[...proposals]};
    if (method === 'kb.proposal.get') return {scope:'workspace',proposal:proposals.find(p => p.id === params.proposal_id)};
    if (method === 'kb.proposal.create') {
      if (createFails) throw Object.assign(new Error('relation create failed'), {data:{scope:'workspace',code:'kb_relation_notes_required'}});
      const proposal = evidenceCandidateProposal('prop-rel-' + (proposals.length + 1), params.target_item_id, params.candidate);
      proposals.push(proposal);
      return {scope:'workspace',proposal};
    }
    if (method === 'kb.relation.list' || method === 'kb.relation.create' || method === 'kb.relation.delete') {
      throw new Error('candidate UI must not call ' + method);
    }
    throw new Error('unexpected ' + method);
  });
  return {f,calls,proposals,get relations(){return targetRelations;},set relations(next){targetRelations = next;},
    set createFails(next){createFails = next;}, item1, item2, item3, item4};
}
async function openRelationTarget(f) {
  const buttons = descendants(f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  assert.ok(buttons[0]); buttons[0].onclick();
  for (let i = 0; i < 40 && f.node('settings-kb-item-title').value !== 'Relation target'; i++) await new Promise(resolve => setTimeout(resolve, 0));
}
function relationRows(f) {
  return descendants(f.node('settings-kb-candidate-relations-rows')).filter(node => node.dataset?.relationUid);
}
function relationField(row, field) {
  return descendants(row).find(node => node.dataset?.relationField === field);
}
async function waitRelationReady(view) {
  for (let i = 0; i < 120 && (view.relationEditorState().loading || view.relationEditorState().pending); i++) await new Promise(resolve => setTimeout(resolve, 0));
  return view.relationEditorState();
}

test('relation candidate uses selected outgoing relations, omits unchanged, preserves IDs and supports explicit []', async t => {
  const setup = relationFixture(t);
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view);
  await openRelationTarget(setup.f);
  assert.equal(setup.f.node('settings-kb-candidate-relations').hidden, false);
  assert.equal(setup.f.node('settings-kb-candidate-relations-enable').checked, false);
  setup.f.node('settings-kb-item-title').value = 'Relation omission';
  setup.f.node('settings-kb-proposal-reason').value = 'relation omission';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  let create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(Object.hasOwn(create.params.candidate, 'relations'), false);

  const checkbox = setup.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange();
  const state = await waitRelationReady(view);
  assert.equal(state.ready, true);
  assert.equal(state.error, '');
  assert.equal(relationRows(setup.f).length, 2, 'only outgoing edges, incoming excluded');
  assert.equal(relationRows(setup.f).some(row => row.textContent.includes(REL_INCOMING)), false);
  assert.equal(setup.calls.some(call => call.method === 'kb.relation.list'), false);
  assert.equal(relationRows(setup.f).some(row => row.textContent.includes('Relation target')), false);

  const first = relationRows(setup.f)[0];
  const process = relationField(first, 'process_note'); process.value = 'changed process'; process.oninput();
  setup.f.node('settings-kb-candidate-relations-add').onclick();
  let rows = relationRows(setup.f);
  assert.equal(rows.length, 3);
  const added = rows[2];
  const to = relationField(added, 'to_item_id'); to.value = REL_FOURTH; to.onchange();
  await waitRelationReady(view);
  const type = relationField(added, 'relation_type'); type.value = 'association'; type.onchange();
  const direction = relationField(added, 'direction'); direction.value = 'forward'; direction.onchange();
  const confidence = relationField(added, 'confidence'); confidence.value = '0.8'; confidence.oninput();
  const process2 = relationField(added, 'process_note'); process2.value = 'new process'; process2.oninput();
  const structure2 = relationField(added, 'structure_note'); structure2.value = 'new structure'; structure2.oninput();
  setup.f.node('settings-kb-item-title').value = 'Relation changed';
  setup.f.node('settings-kb-proposal-reason').value = 'relation changed';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.create').length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(create.params.candidate.relations.length, 3);
  const existing = create.params.candidate.relations.find(row => row.id === REL_OUT_ONE);
  assert.equal(Object.hasOwn(existing, 'to_base_revision'), false);
  assert.equal(existing.process_note, 'changed process');
  assert.equal(existing.from_item_id, undefined);
  const addedPayload = create.params.candidate.relations.find(row => !Object.hasOwn(row, 'id'));
  assert.equal(addedPayload.to_item_id, REL_FOURTH);
  assert.equal(Object.hasOwn(addedPayload, 'to_base_revision'), false);
  assert.equal(addedPayload.relation_type, 'association');
  assert.equal(addedPayload.confidence, 0.8);
  assert.deepEqual(create.params.candidate.relation_endpoint_revisions, [
    {item_id:REL_OTHER,revision:5},{item_id:REL_THIRD,revision:7},{item_id:REL_FOURTH,revision:11},
  ]);
  assert.equal(setup.calls.some(call => call.method === 'kb.relation.create' || call.method === 'kb.relation.delete'), false);
  assert.equal(setup.calls.some(call => call.method === 'kb.item.update'), false);

  checkbox.checked = true; checkbox.onchange();
  await waitRelationReady(view);
  rows = relationRows(setup.f);
  assert.equal(rows.length, 2);
  while (relationRows(setup.f).length) {
    const remove = descendants(setup.f.node('settings-kb-candidate-relations-rows')).find(node => node.tagName === 'BUTTON' && node.textContent === '移除该出边');
    remove.onclick();
  }
  setup.f.node('settings-kb-item-title').value = 'Relation clear all';
  setup.f.node('settings-kb-proposal-reason').value = 'relation clear all';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.create').length < 3; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.deepEqual(create.params.candidate.relations, []);
  assert.deepEqual(create.params.candidate.relation_endpoint_revisions, [
    {item_id:REL_OTHER,revision:5},{item_id:REL_THIRD,revision:7},
  ], 'deleted outgoing endpoints still need old-endpoint CAS');
});

test('relation candidate fails closed on 200 incident rows, endpoint scope errors and late endpoint reads', async t => {
  const many = Array.from({length:200}, (_, index) => relationRecord('ffffffff-ffff-4fff-8fff-' + String(index).padStart(12,'0'), REL_TARGET,
    index % 2 ? REL_OTHER : REL_THIRD));
  const truncated = relationFixture(t, {relations:many});
  const view = createKbView(truncated.f.state, {rpc:truncated.f.rpc, onStatus:(message) => { truncated.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view); await openRelationTarget(truncated.f);
  const checkbox = truncated.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange();
  await waitRelationReady(view);
  assert.match(truncated.f.node('settings-kb-candidate-relations-status').textContent, /200|截断/);
  assert.equal(relationRows(truncated.f).length, 0);
  truncated.f.node('settings-kb-item-title').value = 'Truncated relation must not submit';
  truncated.f.node('settings-kb-proposal-reason').value = 'truncated relation';
  truncated.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(truncated.calls.some(call => call.method === 'kb.proposal.create'), false);
  assert.equal(truncated.calls.some(call => call.method === 'kb.relation.list'), false);

  const wrong = relationFixture(t, {endpointMode:'wrong-scope'});
  const wrongView = createKbView(wrong.f.state, {rpc:wrong.f.rpc, onStatus:(message) => { wrong.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await wrongView.load(), true); await waitReview(wrongView); await openRelationTarget(wrong.f);
  const wrongCheckbox = wrong.f.node('settings-kb-candidate-relations-enable');
  wrongCheckbox.checked = true; wrongCheckbox.onchange();
  for (let i = 0; i < 40 && !wrong.calls.some(call => call.method === 'kb.item.get' && call.params.id === REL_OTHER); i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.match(wrong.f.node('settings-kb-candidate-relations-status').textContent, /revision|响应|读取/);
  wrong.f.node('settings-kb-item-title').value = 'Wrong scope endpoint';
  wrong.f.node('settings-kb-proposal-reason').value = 'wrong scope endpoint';
  wrong.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(wrong.calls.some(call => call.method === 'kb.proposal.create'), false);

  let release;
  const late = relationFixture(t, {endpointDelay:() => new Promise(resolve => { release = () => resolve({scope:'workspace',item:relationItem(REL_OTHER,'Other endpoint',5)}); })});
  const lateView = createKbView(late.f.state, {rpc:late.f.rpc, onStatus:(message) => { late.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await lateView.load(), true); await waitReview(lateView); await openRelationTarget(late.f);
  const lateCheckbox = late.f.node('settings-kb-candidate-relations-enable');
  lateCheckbox.checked = true; lateCheckbox.onchange();
  for (let i = 0; i < 40 && !release; i++) await new Promise(resolve => setTimeout(resolve, 0));
  const secondOpen = descendants(late.f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON' && node.textContent === '打开详情')[1];
  secondOpen.onclick();
  for (let i = 0; i < 40 && late.f.node('settings-kb-item-title').value !== 'Other endpoint'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  if (release) release();
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(late.f.node('settings-kb-candidate-relations-enable').checked, false);
  assert.equal(lateView.relationEditorState().enabled, false);
  assert.equal(late.f.calls.some(call => call.method === 'kb.relation.list'), false);
});

test('relation diff is ID/order-insensitive, excludes incoming edges, and renders safe long text', async t => {
  const setup = relationFixture(t);
  const active = [
    relationRecord(REL_OUT_ONE, REL_TARGET, REL_OTHER, {process_note:'same process'}),
    relationRecord(REL_OUT_TWO, REL_TARGET, REL_THIRD, {relation_type:'association', process_note:'remove me'}),
    relationRecord(REL_INCOMING, REL_OTHER, REL_TARGET, {relation_type:'dependency', process_note:'incoming only'}),
  ];
  setup.relations = active;
  setup.proposals.push({scope:'workspace',id:'prop-rel-diff',target_item_id:REL_TARGET,base_revision:2,
    candidate:{relations:[
      {to_item_id:REL_THIRD,relation_type:'association',direction:'forward',process_note:'remove me',structure_note:'structure note',confidence:0.6,evidence_ids:[]},
      {id:REL_OUT_ONE,to_item_id:REL_OTHER,relation_type:'causal',direction:'forward',process_note:'same process',structure_note:'structure note',confidence:0.6,evidence_ids:[]},
      {to_item_id:REL_OTHER,relation_type:'causal',direction:'forward',
        process_note:'<img src=x onerror=alert(1)>' + 'C'.repeat(2500),structure_note:'structure',confidence:0.5,evidence_ids:[]},
    ],relation_endpoint_revisions:[{item_id:REL_OTHER,revision:5},{item_id:REL_THIRD,revision:7}]},candidate_digest:'digest-rel',reason:'relation diff',status:'pending_review',revision:1,
    created_by:'leader',created_at:'now',reviewed_by:null,reviewed_at:null,review_note:null,applied_revision:null,result:null,error:null,operation_id:null});
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view);
  const open = descendants(setup.f.node('settings-kb-review-list')).find(node => node.tagName === 'BUTTON' && node.textContent === '打开提案');
  assert.ok(open); open.onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.get'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitReview(view);
  const diff = setup.f.node('settings-kb-review-diff').textContent;
  assert.match(diff, /入边 1 条明确不参与/);
  assert.match(diff, /active 出边 2 条 · candidate 3 条/);
  assert.match(diff, /added 2 · modified 0 · removed 1 · unchanged 1/);
  assert.match(diff, /端点 CAS 表：.*22222222.*5.*33333333.*7/);
  assert.match(diff, /<img src=x onerror=alert\(1\)>/);
  assert.match(diff, /显示已截断/);
  assert.equal(descendants(setup.f.node('settings-kb-review-diff')).some(node => node.tagName === 'IMG'), false);
  assert.equal(setup.calls.some(call => call.method === 'kb.relation.create' || call.method === 'kb.relation.delete'), false);
  assert.equal(setup.calls.some(call => call.method === 'kb.item.update'), false);

  setup.proposals[0].candidate = {relations:[
    {id:REL_OUT_TWO,to_item_id:REL_THIRD,relation_type:'association',direction:'forward',process_note:'remove me',structure_note:'structure note',confidence:0.6,evidence_ids:[]},
    {id:REL_OUT_ONE,to_item_id:REL_OTHER,relation_type:'causal',direction:'forward',process_note:'same process',structure_note:'structure note',confidence:0.6,evidence_ids:[]},
  ],relation_endpoint_revisions:[{item_id:REL_OTHER,revision:5},{item_id:REL_THIRD,revision:7}]};
  setup.f.node('settings-kb-review-reload-proposal').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.get').length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitReview(view);
  const reordered = setup.f.node('settings-kb-review-diff').textContent;
  assert.match(reordered, /added 0 · modified 0 · removed 0 · unchanged 2/);
  assert.equal(descendants(setup.f.node('settings-kb-review-diff')).some(node => node.tagName === 'IMG'), false);
});

test('relation editor absent without relations summary field and reset on target switch', async t => {
  const setup = relationFixture(t, {summary:false});
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view); await openRelationTarget(setup.f);
  assert.equal(setup.f.node('settings-kb-candidate-relations').hidden, true);
  setup.f.node('settings-kb-item-title').value = 'No relations field';
  setup.f.node('settings-kb-proposal-reason').value = 'no relations field';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(Object.hasOwn(create.params.candidate, 'relations'), false);

  const live = relationFixture(t);
  const liveView = createKbView(live.f.state, {rpc:live.f.rpc, onStatus:(message) => { live.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await liveView.load(), true); await waitReview(liveView); await openRelationTarget(live.f);
  const checkbox = live.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange(); await waitRelationReady(liveView);
  assert.equal(relationRows(live.f).length, 2);
  const secondOpen = descendants(live.f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON' && node.textContent === '打开详情')[1];
  secondOpen.onclick();
  for (let i = 0; i < 40 && live.f.node('settings-kb-item-title').value !== 'Other endpoint'; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(live.f.node('settings-kb-candidate-relations-enable').checked, false);
  assert.equal(live.f.node('settings-kb-candidate-relations-rows').hidden, true);
  assert.match(live.f.node('settings-kb-candidate-relations-status').textContent, /未启用|已清空/);
});

test('relation draft unchanged/order-only omits field and invalid/server failures preserve draft', async t => {
  const setup = relationFixture(t);
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view); await openRelationTarget(setup.f);
  const checkbox = setup.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange(); await waitRelationReady(view);
  assert.equal(relationRows(setup.f).length, 2);
  setup.f.node('settings-kb-item-title').value = 'Relation unchanged';
  setup.f.node('settings-kb-proposal-reason').value = 'relation unchanged';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  let create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(Object.hasOwn(create.params.candidate, 'relations'), false, 'unchanged relations omitted');

  checkbox.checked = true; checkbox.onchange(); await waitRelationReady(view);
  const first = relationRows(setup.f)[0];
  const process = relationField(first, 'process_note');
  process.value = ''; process.oninput();
  setup.f.node('settings-kb-item-title').value = 'Relation invalid';
  setup.f.node('settings-kb-proposal-reason').value = 'relation invalid';
  const attempts = setup.calls.filter(call => call.method === 'kb.proposal.create').length;
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 10; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(setup.calls.filter(call => call.method === 'kb.proposal.create').length, attempts);
  assert.match(setup.f.node('settings-kb-status').textContent, /process_note 不能为空/);
  assert.equal(relationField(relationRows(setup.f)[0], 'process_note').value, '');
  assert.equal(relationRows(setup.f).length, 2);

  process.value = 'restored process'; process.oninput();
  const target = relationField(relationRows(setup.f)[0], 'to_item_id');
  target.value = REL_TARGET; target.onchange();
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 10; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(setup.calls.filter(call => call.method === 'kb.proposal.create').length, attempts);
  assert.match(setup.f.node('settings-kb-status').textContent, /不能指向 target 自身/);

  target.value = REL_OTHER; target.onchange(); await waitRelationReady(view);
  const second = relationRows(setup.f)[1];
  const duplicateTarget = relationField(second, 'to_item_id'); duplicateTarget.value = REL_OTHER; duplicateTarget.onchange();
  const duplicateType = relationField(second, 'relation_type'); duplicateType.value = 'causal'; duplicateType.onchange();
  const duplicateDirection = relationField(second, 'direction'); duplicateDirection.value = 'forward'; duplicateDirection.onchange();
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 10; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(setup.calls.filter(call => call.method === 'kb.proposal.create').length, attempts);
  assert.match(setup.f.node('settings-kb-status').textContent, /重复/);

  duplicateTarget.value = REL_THIRD; duplicateTarget.onchange(); await waitRelationReady(view);
  setup.createFails = true;
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 20 && setup.calls.filter(call => call.method === 'kb.proposal.create').length <= attempts; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitReview(view);
  assert.equal(relationRows(setup.f).length, 2);
  assert.match(setup.f.node('settings-kb-candidate-relations-status').textContent, /服务端错误|有未提交修改/);
  setup.createFails = false;
});

test('relation endpoint pending is request-scoped across reset so an old finally cannot delete or overwrite the new request', async t => {
  const waits = [];
  const setup = relationFixture(t, {endpointDelay:(params) => new Promise(resolve => waits.push({id:params.id,resolve}))});
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view); await openRelationTarget(setup.f);
  const checkbox = setup.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange();
  for (let i = 0; i < 40 && waits.length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(waits.length, 2);
  assert.equal(view.relationEditorState().pending, 2);
  const old = waits.find(entry => entry.id === REL_OTHER);
  const oldThird = waits.find(entry => entry.id === REL_THIRD);
  assert.ok(old && oldThird);

  setup.f.node('settings-kb-candidate-relations-reset').onclick();
  for (let i = 0; i < 40 && waits.length < 4; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(waits.length, 4);
  const newOther = waits.filter(entry => entry.id === REL_OTHER).at(-1);
  const newThird = waits.filter(entry => entry.id === REL_THIRD).at(-1);
  assert.notEqual(newOther, old); assert.notEqual(newThird, oldThird);

  old.resolve({scope:'workspace',item:relationItem(REL_OTHER,'Other endpoint',50)});
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.relationEditorState().pending, 2, 'old finally must not delete the new pending requests');

  newOther.resolve({scope:'workspace',item:relationItem(REL_OTHER,'Other endpoint',6)});
  newThird.resolve({scope:'workspace',item:relationItem(REL_THIRD,'Third endpoint',8)});
  await waitRelationReady(view);
  assert.equal(view.relationEditorState().pending, 0, 'new requests settle and clear their own pending entries');

  oldThird.resolve({scope:'workspace',item:relationItem(REL_THIRD,'Third endpoint',99)});
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.relationEditorState().pending, 0, 'late old completion cannot leave or clear a new pending entry');

  const first = relationRows(setup.f)[0];
  const process = relationField(first, 'process_note'); process.value = 'race-safe process'; process.oninput();
  setup.f.node('settings-kb-item-title').value = 'Race-safe relation';
  setup.f.node('settings-kb-proposal-reason').value = 'race-safe relation';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.deepEqual(create.params.candidate.relation_endpoint_revisions, [
    {item_id:REL_OTHER,revision:6},{item_id:REL_THIRD,revision:8},
  ], 'old request must not overwrite the new endpoint revision cache');
});

test('relation retarget on an existing id retains the id and CASes both old and new endpoints; missing old endpoint revision submits no RPC', async t => {
  const setup = relationFixture(t);
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view); await openRelationTarget(setup.f);
  const checkbox = setup.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange(); await waitRelationReady(view);
  let row = relationRows(setup.f).find(node => node.textContent.includes(REL_OUT_TWO));
  assert.ok(row);
  const target = relationField(row, 'to_item_id');
  target.value = REL_FOURTH; target.onchange(); await waitRelationReady(view);
  row = relationRows(setup.f).find(node => node.textContent.includes(REL_OUT_TWO));
  const process = relationField(row, 'process_note'); process.value = 'retargeted process'; process.oninput();
  setup.f.node('settings-kb-item-title').value = 'Retarget relation';
  setup.f.node('settings-kb-proposal-reason').value = 'retarget relation';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  const create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  const relation = create.params.candidate.relations.find(item => item.id === REL_OUT_TWO);
  assert.equal(relation.to_item_id, REL_FOURTH);
  assert.equal(relation.process_note, 'retargeted process');
  assert.equal(create.params.candidate.relations.some(item => item.to_item_id === REL_THIRD), false);
  assert.deepEqual(create.params.candidate.relation_endpoint_revisions, [
    {item_id:REL_OTHER,revision:5},{item_id:REL_THIRD,revision:7},{item_id:REL_FOURTH,revision:11},
  ], 'old B must remain in the endpoint CAS table after retarget to C');
  assert.equal(setup.calls.some(call => call.method === 'kb.relation.create' || call.method === 'kb.relation.delete'), false);

  const missing = relationFixture(t, {endpointFailId:REL_THIRD});
  const missingView = createKbView(missing.f.state, {rpc:missing.f.rpc, onStatus:(message) => { missing.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await missingView.load(), true); await waitReview(missingView); await openRelationTarget(missing.f);
  const missingCheckbox = missing.f.node('settings-kb-candidate-relations-enable');
  missingCheckbox.checked = true; missingCheckbox.onchange(); await waitRelationReady(missingView);
  let missingRow = relationRows(missing.f).find(node => node.textContent.includes(REL_OUT_TWO));
  assert.ok(missingRow);
  const missingTarget = relationField(missingRow, 'to_item_id');
  missingTarget.value = REL_FOURTH; missingTarget.onchange(); await waitRelationReady(missingView);
  missingRow = relationRows(missing.f).find(node => node.textContent.includes(REL_OUT_TWO));
  const missingProcess = relationField(missingRow, 'process_note'); missingProcess.value = 'missing old endpoint'; missingProcess.oninput();
  missing.f.node('settings-kb-item-title').value = 'Missing old endpoint';
  missing.f.node('settings-kb-proposal-reason').value = 'missing old endpoint';
  missing.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 30; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(missing.calls.filter(call => call.method === 'kb.proposal.create').length, 0, 'missing old B revision must not submit only because new C is known');
  assert.match(missing.f.node('settings-kb-candidate-relations-status').textContent, /端点|revision/);
  assert.equal(missing.calls.some(call => call.method === 'kb.relation.create' || call.method === 'kb.relation.delete'), false);
});

const SEL_A = '55555555-5555-4555-8555-555555555555';
const SEL_B = '66666666-6666-4666-8666-666666666666';
const SEL_C = '77777777-7777-4777-8777-777777777777';
const SEL_EV_B = '88888888-8888-4888-8888-888888888888';
const SEL_REL_B = '99999999-9999-4999-8999-999999999999';
function selectionFixture(t, {mode = 'delay', delayOther = false} = {}) {
  const calls = [];
  let releaseA;
  function itemA() {
    return relationItem(SEL_A, 'Selection A', 2, [
      relationRecord(SEL_REL_B, SEL_A, SEL_C, {process_note:'A relation'}),
    ], [{id:SEL_EV_B,item_id:SEL_A,kind:'manual',locator:'A evidence',excerpt:'',captured_at:'2026-11-03T10:00:00Z',created_at:'now'}]);
  }
  function itemB() {
    return relationItem(SEL_B, 'Selection B', 3, [
      relationRecord(SEL_REL_B, SEL_B, SEL_C, {process_note:'B relation'}),
    ], [{id:SEL_EV_B,item_id:SEL_B,kind:'manual',locator:'B evidence',excerpt:'',captured_at:'2026-11-03T10:00:00Z',created_at:'now'}]);
  }
  function itemC() {
    return relationItem(SEL_C, 'Selection C', 4, [], []);
  }
  const caps = [...KB_CAPABILITIES, KB_REVIEW_READ, KB_REVIEW_WRITE];
  const f = fixture(t, caps, (method, params) => {
    calls.push({method, params});
    if (method === 'grant.list') return {grants:[]};
    if (method === 'kb.observe.summary') return {scope:params.scope,schema_version:6,
      proposal_candidate_fields:['evidence','relations'],limits:{},usage:{used_bytes:1,limit_bytes:100,percent:1,warning:false,full:false},
      counts:{categories:1,tags:0,items:3,active_items:3,draft_items:0,evidence:2,relations:1,revisions:0},warnings:[],capabilities:KB_CAPABILITIES};
    if (method === 'kb.category.list') return {scope:params.scope,categories:[{id:'cat-1',parent_id:null,name:'Cat',depth:1,revision:1}]};
    if (method === 'kb.tag.list') return {scope:params.scope,tags:[]};
    if (method === 'kb.item.list') return {scope:params.scope,total:3,offset:0,limit:50,
      items:[itemA(),itemB(),itemC()].map(item => ({...item,evidence:undefined,relations:undefined,body:undefined,process:undefined,structure:undefined,relation_summary:undefined,revisions:undefined,size_bytes:undefined}))};
    if (method === 'kb.item.get') {
      if (params.id === SEL_A && mode === 'delay') return new Promise(resolve => { releaseA = () => resolve({scope:'workspace',item:itemA()}); });
      if (params.id === SEL_A && mode === 'wrong-scope') return {scope:'global',item:itemA()};
      if (params.id === SEL_A && mode === 'wrong-id') return {scope:'workspace',item:itemB()};
      if (params.id === SEL_B) return {scope:'workspace',item:itemB()};
      if (params.id === SEL_C) return {scope:'workspace',item:itemC()};
    }
    if (method === 'kb.relation.list') throw new Error('selection test must not call kb.relation.list');
    if (method === 'kb.proposal.create') throw new Error('selection test must not create proposal');
    throw new Error('unexpected ' + method);
  });
  return {f,calls,releaseA:() => releaseA?.(), itemA, itemB, itemC};
}
async function clickSelection(f, index) {
  const buttons = descendants(f.node('settings-kb-items')).filter(node => node.tagName === 'BUTTON' && node.textContent === '打开详情');
  assert.ok(buttons[index]); buttons[index].onclick();
}
test('selection late A cannot overwrite fast B or B evidence/relation drafts; wrong scope/id fail closed', async t => {
  const setup = selectionFixture(t);
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view);
  await clickSelection(setup.f, 0);
  await clickSelection(setup.f, 1);
  for (let i = 0; i < 40 && view.data().selected?.id !== SEL_B; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selected.id, SEL_B);
  const evidenceCheckbox = setup.f.node('settings-kb-candidate-evidence-enable');
  evidenceCheckbox.checked = true; evidenceCheckbox.onchange();
  setup.f.node('settings-kb-candidate-evidence-add').onclick();
  assert.equal(evidenceRows(setup.f).length, 2);
  const relationCheckbox = setup.f.node('settings-kb-candidate-relations-enable');
  relationCheckbox.checked = true; relationCheckbox.onchange();
  for (let i = 0; i < 40 && view.relationEditorState().pending; i++) await new Promise(resolve => setTimeout(resolve, 0));
  const relationRowsBefore = relationRows(setup.f).length;
  assert.equal(relationRowsBefore, 1);
  descendants(setup.f.node('settings-kb-candidate-relations-rows')).find(node => node.tagName === 'BUTTON' && node.textContent === '移除该出边').onclick();
  assert.equal(relationRows(setup.f).length, 0);
  const statusBefore = setup.f.node('settings-kb-status').textContent;
  setup.releaseA();
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(view.data().selected.id, SEL_B, 'late A must not overwrite selected B');
  assert.equal(setup.f.node('settings-kb-status').textContent, statusBefore, 'late A must not change status');
  assert.equal(setup.f.node('settings-kb-candidate-evidence-enable').checked, true);
  assert.equal(evidenceRows(setup.f).length, 2, 'B evidence draft preserved');
  assert.equal(setup.f.node('settings-kb-candidate-relations-enable').checked, true);
  assert.equal(relationRows(setup.f).length, 0, 'B relation draft preserved');

  const wrong = selectionFixture(t, {mode:'wrong-scope'});
  const wrongView = createKbView(wrong.f.state, {rpc:wrong.f.rpc, onStatus:(message) => { wrong.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await wrongView.load(), true); await waitReview(wrongView);
  await clickSelection(wrong.f, 1);
  for (let i = 0; i < 40 && wrongView.data().selected?.id !== SEL_B; i++) await new Promise(resolve => setTimeout(resolve, 0));
  const wrongEvidence = wrong.f.node('settings-kb-candidate-evidence-enable');
  wrongEvidence.checked = true; wrongEvidence.onchange();
  assert.equal(evidenceRows(wrong.f).length, 1);
  await clickSelection(wrong.f, 0);
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(wrongView.data().selected, null);
  assert.equal(wrong.f.node('settings-kb-candidate-evidence-enable').checked, false);
  assert.equal(evidenceRows(wrong.f).length, 0);
  assert.match(wrong.f.node('settings-kb-status').textContent, /scope\/id|fail closed/);

  const wrongId = selectionFixture(t, {mode:'wrong-id'});
  const wrongIdView = createKbView(wrongId.f.state, {rpc:wrongId.f.rpc, onStatus:(message) => { wrongId.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await wrongIdView.load(), true); await waitReview(wrongIdView);
  await clickSelection(wrongId.f, 0);
  for (let i = 0; i < 40; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(wrongIdView.data().selected, null);
  assert.match(wrongId.f.node('settings-kb-status').textContent, /scope\/id|fail closed/);
});

test('scope/session/clear invalidate pending item selection tokens', async t => {
  const scopeSetup = selectionFixture(t);
  const scopeView = createKbView(scopeSetup.f.state, {rpc:scopeSetup.f.rpc, onStatus:(message) => { scopeSetup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await scopeView.load(), true); await waitReview(scopeView);
  await clickSelection(scopeSetup.f, 0);
  for (let i = 0; i < 20 && !scopeSetup.f.calls.some(call => call.method === 'kb.item.get' && call.params.id === SEL_A); i++) await new Promise(resolve => setTimeout(resolve, 0));
  scopeSetup.f.node('settings-kb-scope').value = 'global';
  scopeSetup.f.node('settings-kb-scope').onchange();
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  scopeSetup.releaseA();
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.notEqual(scopeView.data().selected?.id, SEL_A);

  const sessionSetup = selectionFixture(t);
  const sessionView = createKbView(sessionSetup.f.state, {rpc:sessionSetup.f.rpc, onStatus:(message) => { sessionSetup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await sessionView.load(), true); await waitReview(sessionView);
  await clickSelection(sessionSetup.f, 1);
  for (let i = 0; i < 20 && sessionView.data().selected?.id !== SEL_B; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await clickSelection(sessionSetup.f, 0);
  for (let i = 0; i < 20 && !sessionSetup.f.calls.some(call => call.method === 'kb.item.get' && call.params.id === SEL_A); i++) await new Promise(resolve => setTimeout(resolve, 0));
  sessionSetup.f.state.session = {id:'session-2'};
  sessionView.syncSession(true);
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  sessionSetup.releaseA();
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.notEqual(sessionView.data().selected?.id, SEL_A);

  const clearSetup = selectionFixture(t);
  const clearView = createKbView(clearSetup.f.state, {rpc:clearSetup.f.rpc, onStatus:(message) => { clearSetup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await clearView.load(), true); await waitReview(clearView);
  await clickSelection(clearSetup.f, 0);
  for (let i = 0; i < 20 && !clearSetup.f.calls.some(call => call.method === 'kb.item.get' && call.params.id === SEL_A); i++) await new Promise(resolve => setTimeout(resolve, 0));
  clearView.clear();
  clearSetup.releaseA();
  for (let i = 0; i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(clearView.data().selected, null);
});

test('relation notes preserve raw whitespace so unchanged active notes omit relations and edited notes send exact bytes', async t => {
  const setup = relationFixture(t);
  setup.relations = [
    relationRecord(REL_OUT_ONE, REL_TARGET, REL_OTHER, {process_note:'  active process  ', structure_note:' active structure '}),
    relationRecord(REL_OUT_TWO, REL_TARGET, REL_THIRD, {relation_type:'association', process_note:'  active two  ', structure_note:' active two structure '}),
    relationRecord(REL_INCOMING, REL_OTHER, REL_TARGET, {relation_type:'dependency'}),
  ];
  const view = createKbView(setup.f.state, {rpc:setup.f.rpc, onStatus:(message) => { setup.f.node('settings-kb-status').textContent = message; }});
  assert.equal(await view.load(), true); await waitReview(view); await openRelationTarget(setup.f);
  const checkbox = setup.f.node('settings-kb-candidate-relations-enable');
  checkbox.checked = true; checkbox.onchange(); await waitRelationReady(view);
  const first = relationRows(setup.f)[0];
  assert.equal(relationField(first, 'process_note').value, '  active process  ');
  assert.equal(relationField(first, 'structure_note').value, ' active structure ');
  setup.f.node('settings-kb-item-title').value = 'Raw whitespace unchanged';
  setup.f.node('settings-kb-proposal-reason').value = 'raw whitespace unchanged';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.proposal.create'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  let create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  assert.equal(Object.hasOwn(create.params.candidate, 'relations'), false, 'raw active notes with surrounding whitespace must compare unchanged');

  checkbox.checked = true; checkbox.onchange(); await waitRelationReady(view);
  const edited = relationRows(setup.f)[0];
  const process = relationField(edited, 'process_note');
  process.value = '  edited process  '; process.oninput();
  setup.f.node('settings-kb-item-title').value = 'Raw whitespace edited';
  setup.f.node('settings-kb-proposal-reason').value = 'raw whitespace edited';
  setup.f.node('settings-kb-proposal-create').onclick();
  for (let i = 0; i < 40 && setup.calls.filter(call => call.method === 'kb.proposal.create').length < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await waitBusy(view); await waitReview(view);
  create = setup.calls.filter(call => call.method === 'kb.proposal.create').at(-1);
  const row = create.params.candidate.relations.find(item => item.id === REL_OUT_ONE);
  assert.equal(row.process_note, '  edited process  ', 'edited note bytes must not be trimmed');
  assert.equal(row.structure_note, ' active structure ', 'unedited note bytes must not be trimmed when another field is edited');
  assert.equal(row.confidence, 0.6);
});

const MERGE_READ_GRANT = {grant_id:'abababab-abab-4bab-8bab-abababababab',subject:'subject-1',
  scope:'read',target:'global',created_at:'now',created_by:'subject-1'};
function mergeUpdateUnit(overrides = {}) {
  return mergeUnit({action:'update',base_target_revision:2,...overrides});
}
function mergeUpdateJob(overrides = {}) {
  const create = mergeUnit();
  const update = mergeUpdateUnit({ordinal:1});
  return mergeJob({units:[create,update],mappings:[mergeMapping()],
    counts:{units:2,pending:2,applied:0,skipped:0,failed:0,conflict:0,mappings:1},...overrides});
}
function mergeUpdatePreview(overrides = {}) {
  return mergePreview({actions:{create:1,update:1,conflict:0},conflicts:[],...overrides});
}
function mergeUpdatePlan(overrides = {}) {
  const job = mergeUpdateJob();
  return {...mergePlan({job,units:[mergeUnit(),mergeUpdateUnit({ordinal:1})],
    mappings:[mergeMapping()],
    actions:{create:1,update:1,conflict:0},conflicts:[]}),...overrides};
}

test('merge update is feature-gated, defaults create-only, sends only update:{} and renders server action counts/base revision', async t => {
  const oldSetup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergePreview();
    if (method === 'kb.merge.plan') return mergePlan();
    throw new Error('unexpected ' + method);
  });
  const oldView = createKbView(oldSetup.state, {rpc:oldSetup.rpc, onStatus:() => {}});
  assert.equal(await oldView.load(), true);
  assert.equal(oldSetup.node('settings-kb-merge-update').hidden, true);
  oldSetup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  oldSetup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  const oldPreview = oldSetup.calls.find(call => call.method === 'kb.merge.preview');
  const oldPlan = oldSetup.calls.find(call => call.method === 'kb.merge.plan');
  assert.deepEqual(Object.keys(oldPreview.params), ['source_scope']);
  assert.equal(Object.hasOwn(oldPlan.params, 'update'), false);
  assert.equal(oldSetup.node('settings-kb-merge-preview-meta').textContent.includes('create 1'), false);

  const completed = mergeUpdateJob({status:'completed',revision:3,confirmed_at:'now',completed_at:'now',
    counts:{units:2,pending:0,applied:2,skipped:0,failed:0,conflict:0,mappings:1},
    units:[mergeUnit({status:'applied',applied_revision:1}),mergeUpdateUnit({status:'applied',applied_revision:2,ordinal:1})]});
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'kb.merge.plan') return mergeUpdatePlan();
    if (method === 'kb.merge.apply') return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:completed};
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  assert.equal(setup.node('settings-kb-merge-update').hidden, false);
  assert.equal(setup.node('settings-kb-merge-update-enable').checked, false);
  setup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  setup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(Object.hasOwn(setup.calls.find(call => call.method === 'kb.merge.preview').params, 'update'), false);
  assert.equal(Object.hasOwn(setup.calls.find(call => call.method === 'kb.merge.plan').params, 'update'), false);

  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  assert.equal(view.data().merge.preview, null);
  assert.equal(view.data().merge.plan, null);
  setup.node('settings-kb-merge-preview').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.merge.preview' && call.params.update); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  const previewCall = setup.calls.filter(call => call.method === 'kb.merge.preview').at(-1);
  assert.deepEqual(previewCall.params, {source_scope:'workspace',update:{}});
  assert.equal(Object.hasOwn(previewCall.params, 'source_item_ids'), false);
  assert.match(setup.node('settings-kb-merge-preview-meta').textContent, /create 1.*update 1.*conflict 0/);
  assert.equal(setup.node('settings-kb-merge-plan').disabled, false);

  setup.node('settings-kb-merge-plan').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.merge.plan' && call.params.update); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  const planCall = setup.calls.filter(call => call.method === 'kb.merge.plan').at(-1);
  assert.deepEqual(planCall.params, {source_scope:'workspace',target_scope:'global',
    expected_source_digest:MERGE_SOURCE_DIGEST,update:{}});
  const unitsText = setup.node('settings-kb-merge-units').textContent;
  assert.match(unitsText, /update（保守更新既有目标）/);
  assert.match(unitsText, /历史映射 target_id/);
  assert.match(unitsText, /base_target_revision 2/);
  assert.match(unitsText, /create/);
  assert.match(setup.node('settings-kb-merge-plan-meta').textContent, /create 1.*update 1.*conflict 0/);
  assert.match(setup.node('settings-kb-merge-mappings').textContent, /category/);
  assert.equal(view.data().merge.plan.job.id, MERGE_JOB_ID);
  assert.equal(view.data().merge.job.status, 'planned');
  setup.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.merge.apply'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  const applyCall = setup.calls.find(call => call.method === 'kb.merge.apply');
  assert.deepEqual(Object.keys(applyCall.params).sort(), ['confirm','job_id','plan_digest']);
  assert.equal(applyCall.params.job_id, MERGE_JOB_ID);
  assert.equal(applyCall.params.plan_digest, MERGE_PLAN_DIGEST);
  assert.equal(applyCall.params.confirm, true);
  assert.equal(view.data().merge.job.status, 'completed');
  assert.equal(setup.node('settings-kb-merge-apply').disabled, true);
});

test('merge update preview is disabled without local read grant and server grant denial stays authoritative', async t => {
  const grants = [];
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'grant.grant') {
      if (!grants.length) grants.push(MERGE_READ_GRANT);
      return {grants:grants};
    }
    if (method === 'grant.revoke') {
      grants.length = 0;
      return {grant:MERGE_READ_GRANT};
    }
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants});
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  assert.match(setup.node('settings-kb-merge-update-note').textContent, /Grant|授权/);
  assert.equal(setup.node('settings-kb-merge-preview').disabled, true);
  setup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  assert.equal(setup.calls.some(call => call.method === 'kb.merge.preview'), false);
  assert.equal(setup.calls.some(call => call.method === 'grant.grant'), false, 'no automatic grant');
  setup.node('settings-kb-grant-read').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'grant.grant'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(setup.node('settings-kb-merge-preview').disabled, false);
  assert.equal(setup.calls.some(call => call.method === 'kb.merge.preview'), false, 'grant must not auto-preview');
  setup.node('settings-kb-merge-preview').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.merge.preview'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.deepEqual(setup.calls.find(call => call.method === 'kb.merge.preview').params,
    {source_scope:'workspace',update:{}});
  setup.node('settings-kb-grant-select').value = MERGE_READ_GRANT.grant_id;
  setup.node('settings-kb-grant-revoke').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'grant.revoke'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.preview, null, 'revoking read grant clears update preview');
  assert.equal(setup.node('settings-kb-merge-preview').disabled, true);
  assert.match(setup.node('settings-kb-merge-update-note').textContent, /Grant|授权/);
  assert.equal(setup.calls.filter(call => call.method === 'kb.merge.preview').length, 1, 'no auto re-preview after revoke');

  const denied = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') throw Object.assign(new Error('global read required'), {data:{scope:'global',code:'kb_grant_denied'}});
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const deniedView = createKbView(denied.state, {rpc:denied.rpc, onStatus:() => {}});
  assert.equal(await deniedView.load(), true);
  const deniedToggle = denied.node('settings-kb-merge-update-enable');
  deniedToggle.checked = true; deniedToggle.onchange();
  denied.node('settings-kb-merge-preview').onclick();
  for (let i = 0; i < 40 && !denied.calls.some(call => call.method === 'kb.merge.preview'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.match(denied.node('settings-kb-merge-status').textContent, /Grant/);
  assert.equal(denied.calls.some(call => call.method === 'grant.grant'), false);
  assert.equal(denied.calls.filter(call => call.method === 'kb.merge.preview').length, 1, 'no automatic retry');
});

test('merge update validates item base revision and full-job barrier get accepts update units/mappings', async t => {
  let planCalls = 0, applyCalls = 0, listCalls = 0, getCalls = 0;
  const updateJob = mergeUpdateJob();
  const validPlan = mergeUpdatePlan();
  const badUnit = mergeUpdateUnit({base_target_revision:null});
  const badJob = mergeUpdateJob({units:[mergeUnit(),badUnit]});
  const badPlan = {...validPlan,job:badJob,units:[mergeUnit(),badUnit]};
  const applying = mergeUpdateJob({status:'applying',revision:2});
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'kb.merge.plan') { planCalls++; return planCalls === 1 ? badPlan : validPlan; }
    if (method === 'kb.merge.apply') { applyCalls++; throw new Error('simulated transport failure'); }
    if (method === 'kb.merge.list') { listCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',
      jobs:[applying],total:1}; }
    if (method === 'kb.merge.get') { getCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:applying}; }
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  setup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  setup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(setup.calls.filter(call => call.method === 'kb.merge.plan').length, 1);
  assert.equal(view.data().merge.job, null, 'update unit without base_target_revision must not become selected');
  assert.match(setup.node('settings-kb-merge-status').textContent, /校验/);
  setup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(setup.calls.filter(call => call.method === 'kb.merge.plan').length, 2);
  assert.equal(view.data().merge.job.status, 'planned');
  assert.equal(view.data().merge.job.units.find(unit => unit.action === 'update').base_target_revision, 2);

  setup.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier);
  assert.equal(setup.node('settings-kb-merge-preview').disabled, true);
  setup.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(listCalls, 1);
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  assert.ok(view.data().merge.barrier);
  setup.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(getCalls, 1);
  assert.equal(view.data().merge.barrier, null, 'full update job get must release only via list then get');
  assert.equal(view.data().merge.job.units.some(unit => unit.action === 'update'), true);
  assert.equal(setup.calls.find(call => call.method === 'kb.merge.apply').params.plan_digest, MERGE_PLAN_DIGEST);
});

test('merge update preview conflicts are readable and late update responses cannot cross session or mode', async t => {
  const malicious = '<img src=x onerror=alert(1)>';
  const conflict = {kind:malicious,source_ref:MERGE_ITEM_ID,target_ref:MERGE_TARGET_ITEM_ID,code:'<script>alert(1)</script>'};
  let release;
  const previewPromise = new Promise(resolve => { release = () => resolve(mergeUpdatePreview({actions:{create:0,update:1,conflict:1},conflicts:[conflict]})); });
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return previewPromise;
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  setup.node('settings-kb-merge-preview').onclick();
  for (let i = 0; i < 40 && !setup.calls.some(call => call.method === 'kb.merge.preview'); i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(toggle.disabled, true, 'mode cannot be changed while preview is in flight');
  toggle.checked = false; toggle.onchange();
  assert.equal(toggle.checked, true, 'in-flight preview must reject a mode change attempt');
  setup.state.session = {id:'session-merge-update-late'};
  view.syncSession(false);
  release();
  await mergeTicks();
  assert.equal(view.data().merge.preview, null);
  assert.equal(setup.node('settings-kb-merge-preview-meta').textContent.includes('update 1'), false);
  assert.equal(toggle.checked, false, 'session reset returns to create-only');

  const conflictSetup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview({actions:{create:0,update:1,conflict:1},conflicts:[conflict]});
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const conflictView = createKbView(conflictSetup.state, {rpc:conflictSetup.rpc, onStatus:() => {}});
  assert.equal(await conflictView.load(), true);
  const conflictToggle = conflictSetup.node('settings-kb-merge-update-enable');
  conflictToggle.checked = true; conflictToggle.onchange();
  conflictSetup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  assert.match(conflictSetup.node('settings-kb-merge-preview-meta').textContent, /conflict 1/);
  assert.match(conflictSetup.node('settings-kb-merge-conflicts').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.match(conflictSetup.node('settings-kb-merge-conflicts').textContent, /<script>alert\(1\)<\/script>/);
  assert.equal(descendants(conflictSetup.node('settings-kb-merge-conflicts')).some(node => node.tagName === 'IMG'), false);
});

test('merge update plan clamps 80 rows and safely renders update/conflict text', async t => {
  const malicious = '<img src=x onerror=alert(1)>';
  const units = Array.from({length:81}, (_, index) => index % 2
    ? mergeUpdateUnit({ordinal:index,id:'abababab-abab-4bab-8bab-' + String(index).padStart(12,'0')})
    : mergeUnit({ordinal:index,id:'cdcdcdcd-cdcd-4dcd-8dcd-' + String(index).padStart(12,'0')}));
  const mappings = [mergeMapping({source_key:malicious + 'z'.repeat(10000),target_key:malicious + 'z'.repeat(10000)})];
  const conflict = {kind:malicious,source_ref:MERGE_ITEM_ID,target_ref:null,code:'<script>alert(1)</script>'};
  const job = mergeUpdateJob({units,mappings,conflicts:[conflict],
    counts:{units:81,pending:81,applied:0,skipped:0,failed:0,conflict:1,mappings:1}});
  const plan = {...mergeUpdatePlan(),job,units,mappings,conflicts:[conflict],
    actions:{create:40,update:41,conflict:1},counts:{items:1,categories:1,tags:0,evidence:0,relations:0,units:81,mappings:1}};
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'kb.merge.plan') return plan;
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  setup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  setup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(view.data().merge.job.status, 'planned');
  assert.match(setup.node('settings-kb-merge-units').textContent, /显示前 80 条，共 81 条/);
  assert.match(setup.node('settings-kb-merge-plan-meta').textContent, /create 40.*update 41.*conflict 1/);
  assert.match(setup.node('settings-kb-merge-conflicts').textContent, /<img src=x onerror=alert\(1\)>/);
  assert.match(setup.node('settings-kb-merge-conflicts').textContent, /<script>alert\(1\)<\/script>/);
  assert.ok(setup.node('settings-kb-merge-mappings').textContent.length < 5000, 'long mapping keys stay clipped');
  assert.equal(descendants(setup.node('settings-kb-merge-conflicts')).some(node => node.tagName === 'IMG'), false);
  assert.equal(descendants(setup.node('settings-kb-merge-mappings')).some(node => node.tagName === 'IMG'), false);
});

test('merge update mode support loss and scope changes clear update state', async t => {
  const options = {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]};
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], options);
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  setup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  assert.ok(view.data().merge.preview);
  options.updateModes = [];
  await view.load();
  assert.equal(setup.node('settings-kb-merge-update').hidden, true);
  assert.equal(view.data().merge.updateEnabled, false);
  assert.equal(view.data().merge.preview, null);
  assert.equal(toggle.checked, false);

  const scopeOptions = {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]};
  const scopeSetup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], scopeOptions);
  const scopeView = createKbView(scopeSetup.state, {rpc:scopeSetup.rpc, onStatus:() => {}});
  assert.equal(await scopeView.load(), true);
  const scopeToggle = scopeSetup.node('settings-kb-merge-update-enable');
  scopeToggle.checked = true; scopeToggle.onchange();
  scopeSetup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  assert.ok(scopeView.data().merge.preview);
  scopeSetup.node('settings-kb-scope').value = 'global';
  scopeSetup.node('settings-kb-scope').onchange();
  await mergeTicks();
  assert.equal(scopeSetup.node('settings-kb-merge-details').hidden, true);
  assert.equal(scopeView.data().merge.updateEnabled, false);
  assert.equal(scopeView.data().merge.preview, null);
  scopeSetup.node('settings-kb-scope').value = 'workspace';
  scopeSetup.node('settings-kb-scope').onchange();
  await mergeTicks();
  assert.equal(scopeSetup.node('settings-kb-merge-update').hidden, false);
  assert.equal(scopeSetup.node('settings-kb-merge-update-enable').checked, false);
  assert.equal(scopeView.data().merge.preview, null);
});

test('merge update rejects item mapping kinds and reports history busy without retrying or cancelling an old job', async t => {
  const itemMapping = mergeMapping({kind:'item'});
  const itemPlan = mergeUpdatePlan({job:mergeUpdateJob({mappings:[itemMapping]}),mappings:[itemMapping]});
  const itemSetup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'kb.merge.plan') return itemPlan;
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const itemView = createKbView(itemSetup.state, {rpc:itemSetup.rpc, onStatus:() => {}});
  assert.equal(await itemView.load(), true);
  const itemToggle = itemSetup.node('settings-kb-merge-update-enable');
  itemToggle.checked = true; itemToggle.onchange();
  itemSetup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  itemSetup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  assert.equal(itemView.data().merge.job, null, 'item mapping kind is not part of the frozen mapping contract');
  assert.match(itemSetup.node('settings-kb-merge-status').textContent, /校验/);

  let planCalls = 0;
  const busySetup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'kb.merge.plan') { planCalls++; throw Object.assign(new Error('history busy'), {data:{scope:'workspace',code:'kb_merge_history_busy'}}); }
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const busyView = createKbView(busySetup.state, {rpc:busySetup.rpc, onStatus:() => {}});
  assert.equal(await busyView.load(), true);
  const busyToggle = busySetup.node('settings-kb-merge-update-enable');
  busyToggle.checked = true; busyToggle.onchange();
  busySetup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  busySetup.node('settings-kb-merge-plan').onclick();
  for (let i = 0; i < 40 && planCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(planCalls, 1, 'history busy must not auto retry');
  assert.match(busySetup.node('settings-kb-merge-status').textContent, /历史映射.*busy|完成或取消原 job/);
  assert.equal(busySetup.calls.some(call => call.method === 'kb.merge.cancel' || call.method === 'kb.merge.apply'), false);
  assert.ok(busyView.data().merge.preview);
});

test('full-job update get rejects forged item mappings and keeps the barrier; all four legal mapping kinds release it', async t => {
  let applyCalls = 0, listCalls = 0, getCalls = 0;
  const badJob = mergeUpdateJob({status:'applying',revision:2,mappings:[mergeMapping({kind:'item'})]});
  const legalMappings = ['category','tag','evidence','relation'].map(kind => mergeMapping({kind}));
  const legalJob = mergeUpdateJob({status:'applying',revision:2,mappings:legalMappings});
  const setup = mergeFixture(t, (method) => {
    if (method === 'kb.merge.preview') return mergeUpdatePreview();
    if (method === 'kb.merge.plan') return mergeUpdatePlan();
    if (method === 'kb.merge.apply') { applyCalls++; throw new Error('simulated unknown apply'); }
    if (method === 'kb.merge.list') { listCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',
      jobs:[legalJob],total:1}; }
    if (method === 'kb.merge.get') { getCalls++; return {scope:'workspace',source_scope:'workspace',target_scope:'global',
      job:getCalls === 1 ? badJob : legalJob}; }
    throw new Error('unexpected ' + method);
  }, [KB_MERGE, KB_MERGE_APPLY], {updateModes:['conservative_v1'], grants:[MERGE_READ_GRANT]});
  const view = createKbView(setup.state, {rpc:setup.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const toggle = setup.node('settings-kb-merge-update-enable');
  toggle.checked = true; toggle.onchange();
  setup.node('settings-kb-merge-preview').onclick(); await mergeTicks();
  setup.node('settings-kb-merge-plan').onclick(); await mergeTicks();
  setup.node('settings-kb-merge-apply').onclick();
  for (let i = 0; i < 40 && applyCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier);
  setup.node('settings-kb-merge-refresh').onclick();
  for (let i = 0; i < 40 && listCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  setup.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 1; i++) await new Promise(resolve => setTimeout(resolve, 0));
  await mergeTicks();
  assert.ok(view.data().merge.barrier, 'forged item mapping must not release barrier');
  assert.equal(view.data().merge.barrier.listConfirmed, true);
  assert.match(setup.node('settings-kb-merge-status').textContent, /校验/);
  assert.equal(view.data().merge.job.id, MERGE_JOB_ID);
  setup.node('settings-kb-merge-refresh-job').onclick();
  for (let i = 0; i < 40 && getCalls < 2; i++) await new Promise(resolve => setTimeout(resolve, 0));
  for (let i = 0; i < 40 && view.data().merge.barrier; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(getCalls, 2);
  assert.equal(view.data().merge.barrier, null, 'legal category/tag/evidence/relation mappings release after list→get');
  assert.equal(view.data().merge.job.mappings.length, 4);
});


function pluginSnapshot(overrides = {}) {
  const {plugin: pluginOverrides, plugins: pluginList, ...rest} = overrides;
  const plugin = {instance_id:'plugin-1',name:'Demo',type:'stdio',
    endpoint:'[redacted]',authentication:'[redacted]',state:'running',restart_attempt:0,
    capacity:{used:1,limit:4,available:3},...pluginOverrides};
  return {plugins:pluginList ?? [plugin],state:'running',capacity:{used:1,limit:4,available:3},read_only:true,...rest};
}
async function pluginIdle(view, tries = 120) {
  for (let i = 0; i < tries && view.isBusy(); i++) await new Promise(resolve => setTimeout(resolve, 0));
}

test('accepted restart keeps the old snapshot and blocks refresh/restart until clear', async t => {
  let statusCalls = 0, confirmText = '';
  const f = fixture(t, ['plugin.status','plugin.restart'], method => {
    if (method === 'plugin.status') {
      statusCalls++;
      return pluginSnapshot({plugins:[{instance_id:'plugin-' + statusCalls,name:statusCalls === 1 ? 'Demo' : 'New Demo',
        type:'stdio',endpoint:'[redacted]',authentication:'[redacted]',state:'running',
        restart_attempt:0,capacity:{used:1,limit:4,available:3}}],restart_supported:true});
    }
    if (method === 'plugin.restart') return {accepted:true};
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = value => { confirmText = value; return true; };
  assert.equal(pluginStatusSupported(f.state), true);
  assert.equal(pluginRestartSupported(f.state), true);
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  assert.equal(pluginRestartAvailable(f.state, view.response()), true);
  const button = f.node('settings-plugin-status-restart');
  assert.equal(button.hidden, false);
  assert.equal(button.disabled, false);
  assert.match(f.node('settings-plugin-status-restart-hint').textContent, /只重启当前托管/);
  button.onclick();
  for (let i = 0; i < 80 && !f.calls.some(call => call.method === 'plugin.restart'); i++) {
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  await pluginIdle(view);
  const restartCalls = f.calls.filter(call => call.method === 'plugin.restart');
  assert.equal(restartCalls.length, 1);
  assert.deepEqual(restartCalls[0].params, {confirm:true});
  assert.equal(statusCalls, 1, 'acceptance must not trigger an automatic status read');
  assert.equal(view.isAccepted(), true);
  const note = f.node('settings-plugin-status-restart-note');
  assert.equal(note.hidden, false);
  assert.match(note.textContent, /已接受重启请求/);
  assert.match(note.textContent, /连接将断开/);
  assert.match(note.textContent, /请重新连接/);
  assert.match(confirmText, /断开旧连接/);
  assert.match(confirmText, /回收旧客户端/);
  assert.match(confirmText, /Core 已接纳的工作不会取消/);
  assert.equal(button.disabled, true);
  assert.match(f.node('settings-plugin-status-summary').textContent, /状态：运行中/);
  assert.match(f.node('settings-plugin-status-summary').textContent, /旧快照/);
  assert.match(f.node('settings-plugin-list').textContent, /Demo/);
  view.render(); view.render();
  await new Promise(resolve => setTimeout(resolve, 20));
  assert.equal(view.isAccepted(), true, 'renders must not reset the accepted state');
  assert.equal(statusCalls, 1);
  const before = view.response();
  const refresh = f.node('settings-plugin-status-refresh');
  assert.equal(refresh.disabled, true, 'accepted state disables refresh');
  assert.equal(await view.load(), false, 'accepted state rejects manual refresh');
  assert.equal(view.isAccepted(), true);
  assert.equal(statusCalls, 1, 'accepted refresh must not call plugin.status');
  assert.equal(view.response(), before, 'accepted refresh must keep the old instance snapshot');
  assert.equal(note.hidden, false);
  assert.equal(button.disabled, true);
  assert.match(f.node('settings-plugin-list').textContent, /Demo/);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 1);
  button.onclick();
  await pluginIdle(view);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 1,
    'accepted stale snapshot cannot trigger another restart');
  assert.equal(statusCalls, 1);
  view.clear();
  assert.equal(view.isAccepted(), false, 'only clear leaves the accepted generation');
  assert.equal(view.response(), null);
  assert.equal(view.isLoaded(), false, 'clear must drop the old loaded snapshot');
  assert.equal(button.disabled, true, 'old snapshot cannot re-enable restart after clear');
  assert.equal(refresh.disabled, false);
  assert.equal(note.hidden, true);
  assert.equal(await view.load(), true);
  assert.equal(statusCalls, 2);
  assert.equal(view.isAccepted(), false);
  assert.equal(button.disabled, false);
  assert.match(f.node('settings-plugin-list').textContent, /New Demo/);
  assert.notEqual(view.response(), before);
});

test('old Core without plugin.restart hides restart and never infers it from read_only or restart_supported', async t => {
  const events = [];
  const f = fixture(t, ['plugin.status'], method => {
    if (method === 'plugin.status') return pluginSnapshot({restart_supported:true});
    throw new Error('unexpected ' + method);
  });
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:(value, kind) => events.push({value, kind})});
  assert.equal(pluginRestartSupported(f.state), false);
  assert.equal(await view.load(), true);
  assert.match(f.node('settings-plugin-status-summary').textContent, /只读快照：是/);
  const button = f.node('settings-plugin-status-restart');
  assert.equal(button.hidden, true);
  assert.equal(button.disabled, true);
  assert.match(f.node('settings-plugin-status-restart-hint').textContent, /未提供状态读取和重启能力/);
  button.onclick();
  await pluginIdle(view);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 0);
  assert.equal(view.isAccepted(), false);
  assert.equal(events.at(-1).kind, 'is-error');
});

test('partial restart support is explicitly unavailable until the latest status declares restart_supported=true', async t => {
  let mode = 'missing';
  const f = fixture(t, ['plugin.status','plugin.restart'], method => {
    if (method !== 'plugin.status') throw new Error('unexpected ' + method);
    if (mode === 'true') return pluginSnapshot({restart_supported:true});
    if (mode === 'false') return pluginSnapshot({restart_supported:false});
    return pluginSnapshot();
  });
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:() => {}});
  const button = f.node('settings-plugin-status-restart');
  assert.equal(button.hidden, false, 'both capabilities make the entry visible');
  assert.equal(button.disabled, true, 'but no latest snapshot yet');
  assert.match(f.node('settings-plugin-status-restart-hint').textContent, /尚未读取最新插件状态/);
  button.onclick();
  await pluginIdle(view);
  assert.equal(await view.load(), true);
  assert.equal(button.disabled, true);
  assert.match(f.node('settings-plugin-status-restart-hint').textContent, /未确认支持重启/);
  mode = 'false';
  assert.equal(await view.load(), true);
  assert.equal(button.disabled, true);
  assert.equal(view.isAccepted(), false);
  mode = 'true';
  assert.equal(await view.load(), true);
  assert.equal(button.disabled, false);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 0);
});

test('restart confirmation can be cancelled and sends zero RPC', async t => {
  let confirms = 0, confirmText = '', statusCalls = 0;
  const events = [];
  const f = fixture(t, ['plugin.status','plugin.restart'], method => {
    if (method === 'plugin.status') { statusCalls++; return pluginSnapshot({restart_supported:true}); }
    if (method === 'plugin.restart') return {accepted:true};
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = value => { confirms++; confirmText = value; return false; };
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:(value, kind) => events.push({value, kind})});
  assert.equal(await view.load(), true);
  const button = f.node('settings-plugin-status-restart');
  assert.equal(button.disabled, false);
  button.onclick();
  await pluginIdle(view);
  assert.equal(confirms, 1);
  assert.match(confirmText, /断开旧连接/);
  assert.match(confirmText, /回收旧客户端/);
  assert.match(confirmText, /Core 已接纳的工作不会取消/);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 0);
  assert.equal(view.isAccepted(), false);
  assert.equal(button.disabled, false);
  assert.match(events.at(-1).value, /已取消重启/);
  assert.match(events.at(-1).value, /未发送任何请求/);
  assert.equal(f.node('settings-plugin-status-refresh').disabled, false,
    'cancel must not disable refresh');
  assert.equal(await view.load(), true);
  assert.equal(statusCalls, 2);
  assert.equal(view.isAccepted(), false);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 0,
    'cancel plus refresh cannot duplicate a restart');
});

test('rapid double click confirms once and calls plugin.restart exactly once', async t => {
  let confirms = 0, restartCalls = 0;
  const pending = [];
  const f = fixture(t, ['plugin.status','plugin.restart'], method => {
    if (method === 'plugin.status') return pluginSnapshot({restart_supported:true});
    if (method === 'plugin.restart') {
      restartCalls++;
      return new Promise(resolve => pending.push(resolve));
    }
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = () => { confirms++; return true; };
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:() => {}});
  assert.equal(await view.load(), true);
  const button = f.node('settings-plugin-status-restart');
  button.onclick();
  button.onclick();
  assert.equal(confirms, 1, 'the second click must not re-confirm');
  assert.equal(restartCalls, 1, 'the second click must not open another RPC');
  assert.equal(view.isBusy(), true);
  pending[0]({accepted:true});
  await pluginIdle(view);
  assert.equal(restartCalls, 1);
  assert.equal(f.calls.filter(call => call.method === 'plugin.restart').length, 1);
  assert.equal(view.isAccepted(), true);
  assert.equal(button.disabled, true);
});

test('restart error preserves the snapshot, shows the real error and permits an explicit retry', async t => {
  let statusCalls = 0, restartCalls = 0;
  const events = [];
  const f = fixture(t, ['plugin.status','plugin.restart'], method => {
    if (method === 'plugin.status') {
      statusCalls++;
      return pluginSnapshot({state:'starting',restart_supported:true,
        plugin:{state:'starting'}});
    }
    if (method === 'plugin.restart') {
      restartCalls++;
      if (restartCalls === 1) throw new Error('<img src=x onerror=alert(1)> connection reset');
      return {accepted:true};
    }
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = () => true;
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:(value, kind) => events.push({value, kind})});
  assert.equal(await view.load(), true);
  const before = view.response();
  const button = f.node('settings-plugin-status-restart');
  button.onclick();
  for (let i = 0; i < 120 && !(restartCalls === 1 && !view.isBusy()); i++) {
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.equal(view.isAccepted(), false);
  assert.equal(statusCalls, 1, 'errors must not auto-refresh the status');
  assert.equal(view.response(), before);
  assert.equal(button.disabled, false);
  const failure = events.at(-1);
  assert.equal(failure.kind, 'is-error');
  assert.match(failure.value, /未确认成功/);
  assert.match(failure.value, /<img src=x onerror=alert\(1\)> connection reset/);
  assert.match(failure.value, /未自动重试/);
  await new Promise(resolve => setTimeout(resolve, 20));
  assert.equal(restartCalls, 1);
  button.onclick();
  for (let i = 0; i < 120 && !(restartCalls === 2 && view.isAccepted()); i++) {
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.equal(restartCalls, 2);
  assert.equal(view.isAccepted(), true);
  assert.equal(statusCalls, 1);
  assert.match(f.node('settings-plugin-status-summary').textContent, /状态：启动中/);
  assert.equal(f.node('settings-plugin-status-restart-note').hidden, false);
  assert.deepEqual(f.calls.filter(call => call.method === 'plugin.restart').map(call => call.params),
    [{confirm:true},{confirm:true}]);
});

test('index copy documents the single confirmed ingress restart and no other lifecycle controls', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url), 'utf8');
  for (const id of ['settings-plugin-status-restart','settings-plugin-status-restart-hint',
    'settings-plugin-status-restart-note']) {
    assert.match(html, new RegExp('id="' + id + '"'));
  }
  assert.doesNotMatch(html, /本页不提供安装、升级、市场、重启、停止或移除按钮/);
  assert.match(html, /不提供安装、升级、停止、移除等操作/);
  assert.match(html, /只能刷新状态或显式重启当前托管插件/);
  assert.match(html, /重启会断开旧连接/);
  assert.match(html, /不会取消 Core 已接纳的工作/);
  assert.match(html, /重启入口由 Core 能力与最新只读快照共同决定/);
  assert.match(html, /只读指状态快照，不代表不能重启/);
  const button = html.match(/<button id="settings-plugin-status-restart"[^>]*>([^<]*)<\/button>/);
  assert.ok(button, 'restart button markup must exist');
  assert.equal(button[1], '重启当前插件');
  assert.match(button[0], /\bdisabled\b/);
  assert.match(button[0], /\bhidden\b/);
  assert.match(html, /id="settings-plugin-status-restart-note"[^>]*role="status"[^>]*hidden/);
  for (const forbidden of ['settings-plugin-install','settings-plugin-upgrade','settings-plugin-stop','settings-plugin-remove']) {
    assert.doesNotMatch(html, new RegExp('id="' + forbidden + '"'));
  }
});

test('restart only accepts an explicit accepted=true response', async t => {
  let calls = 0;
  const replies = [{accepted:false}, {}, {accepted:true}];
  const events = [];
  const f = fixture(t, ['plugin.status','plugin.restart'], method => {
    if (method === 'plugin.status') return pluginSnapshot({restart_supported:true});
    if (method === 'plugin.restart') { calls++; return replies.shift(); }
    throw new Error('unexpected ' + method);
  });
  globalThis.confirm = () => true;
  const view = createPluginStatusView(f.state, {rpc:f.rpc, onStatus:(value, kind) => events.push({value, kind})});
  assert.equal(await view.load(), true);
  const button = f.node('settings-plugin-status-restart');
  for (const expected of [false, false, true]) {
    const before = calls;
    button.onclick();
    for (let i = 0; i < 120 && !(calls === before + 1 && !view.isBusy()); i++) {
      await new Promise(resolve => setTimeout(resolve, 0));
    }
    assert.equal(calls, before + 1);
    assert.equal(view.isAccepted(), expected);
    if (expected) {
      assert.equal(button.disabled, true);
      assert.equal(f.node('settings-plugin-status-restart-note').hidden, false);
    } else {
      assert.equal(button.disabled, false);
      assert.equal(events.at(-1).kind, 'is-error');
      assert.match(events.at(-1).value, /未确认成功/);
      assert.match(events.at(-1).value, /未自动重试/);
    }
  }
  assert.equal(f.calls.filter(call => call.method === 'plugin.status').length, 1,
    'rejected or malformed responses must not refresh the status');
});

function filteredGraphReply(params, overrides={}) {
  const types=params.relation_types;
  const edge=graphEdge('aaaaaaaa-1111-4111-8111-111111111111',GRAPH_IDS.root,GRAPH_IDS.child,'association','forward');
  const included=types.includes('association');
  return {scope:params.scope,item_id:params.item_id,depth:params.depth,relation_types:types,
    projection:'topology',consistency:'read_transaction',nodes:[graphNode(GRAPH_IDS.root,'Graph root'),...(included?[graphNode(GRAPH_IDS.child,'Graph child')]:[])],
    edges:included?[edge]:[],limits:{nodes:64,edges:200,examined_relations:4096},examined_relations:included?1:0,
    within_depth_complete:true,truncation:{node_limit:false,edge_limit:false,work_limit:false},depth_boundary_nodes:included?1:0,...overrides};
}
async function filteredGraphFixture(t, handler) {
  const f=graphFixture(t,handler);f.state.capabilities.add('kb.relation.graph');
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});await view.load();await view.selectItem(GRAPH_IDS.root);
  return {...f,view};
}
test('filtered topology reads selected types explicitly and clears on filter/depth changes without automatic RPC',async t=>{
  const f=await filteredGraphFixture(t,(method,params)=>{
    assert.equal(method,'kb.relation.graph');return filteredGraphReply(params);
  });
  assert.equal(f.calls.filter(c=>c.method==='kb.relation.graph').length,0);
  assert.equal(await f.view.loadGraph(),true);
  assert.deepEqual(f.calls.at(-1).params,{scope:'workspace',item_id:GRAPH_IDS.root,depth:1,
    relation_types:['causal','composition','dependency','association','evolution']});
  assert.match(f.node('settings-kb-graph-meta').textContent,/所选深度内完整/);
  assert.match(f.node('settings-kb-graph-meta').textContent,/深度边界上有 1 个节点/);
  const count=f.calls.length;f.node('settings-kb-graph-type-association').checked=false;
  f.node('settings-kb-graph-type-association').onchange();
  assert.equal(f.calls.length,count);assert.equal(f.node('settings-kb-graph-svg').children.length,0);
  assert.equal(await f.view.loadGraph(),true);
  assert.equal(f.calls.at(-1).params.relation_types.includes('association'),false);
  assert.equal(f.node('settings-kb-graph-nodes').children.length,1);
  f.node('settings-kb-graph-depth').value='2';f.node('settings-kb-graph-depth').onchange();
  assert.equal(f.node('settings-kb-graph-svg').children.length,0);
  assert.equal(f.calls.length,count+1);
});
test('filtered topology rejects forged completeness, bounds, filters, reachability and lean node fields',async t=>{
  let mutate=()=>{};const f=await filteredGraphFixture(t,(_method,params)=>{const r=filteredGraphReply(params);mutate(r);return r;});
  for(const fn of [r=>r.projection='full_item',r=>r.consistency='none',r=>r.relation_types=[],
    r=>r.truncation.node_limit=true,r=>r.within_depth_complete=false,r=>r.examined_relations=4097,
    r=>r.depth_boundary_nodes=3,r=>r.limits.edges=201,r=>r.nodes[1].confidence=2,
    r=>r.edges[0].direction='reverse',r=>r.nodes[1].title='x'.repeat(1025)]) {
    mutate=fn;assert.equal(await f.view.loadGraph(),false);assert.equal(f.node('settings-kb-graph-svg').children.length,0);
  }
});
test('filtered topology late results cannot cross filter, connection or capability changes',async t=>{
  let resolve;const f=await filteredGraphFixture(t,()=>new Promise(r=>resolve=r));
  for(const change of [
    ()=>{f.node('settings-kb-graph-type-evolution').checked=false;f.node('settings-kb-graph-type-evolution').onchange();},
    ()=>{f.state.connectionEpoch++;f.view.syncSession();},
    ()=>{f.state.capabilities.delete('kb.relation.graph');f.view.syncSession();},
  ]) {
    f.state.capabilities.add('kb.relation.graph');f.view.render();
    const pending=f.view.loadGraph(),params=f.calls.at(-1).params;change();resolve(filteredGraphReply(params));
    assert.equal(await pending,false);assert.equal(f.node('settings-kb-graph-svg').children.length,0);
  }
});
test('filtered topology reports actual budget omissions and preserves precise visible counts',async t=>{
  const nodes=[graphNode(GRAPH_IDS.root,'Root'),...Array.from({length:63},(_,i)=>graphNode('55555555-5555-4555-8555-'+String(i+1).padStart(12,'0'),'N'+i))];
  const edges=nodes.slice(1).map((node,i)=>graphEdge('66666666-6666-4666-8666-'+String(i+1).padStart(12,'0'),GRAPH_IDS.root,node.id,'association','forward'));
  const f=await filteredGraphFixture(t,(_method,params)=>filteredGraphReply(params,{nodes,edges,examined_relations:4096,
    within_depth_complete:false,truncation:{node_limit:true,edge_limit:false,work_limit:true},depth_boundary_nodes:0}));
  assert.equal(await f.view.loadGraph(),true);
  assert.match(f.node('settings-kb-graph-meta').textContent,/结果有省略：节点上限、遍历预算/);
  assert.match(f.node('settings-kb-graph-meta').textContent,/nodes 64 · edges 63 \/ 63/);
});
test('graph arrows and text represent forward, reverse and bidirectional logical direction',async t=>{
  const edges=[graphEdge('aaaaaaaa-1111-4111-8111-111111111111',GRAPH_IDS.root,GRAPH_IDS.child,'association','forward'),
    graphEdge('bbbbbbbb-2222-4222-8222-222222222222',GRAPH_IDS.child,GRAPH_IDS.root,'association','reverse'),
    graphEdge('cccccccc-3333-4333-8333-333333333333',GRAPH_IDS.root,GRAPH_IDS.child,'association','bidirectional')];
  const f=await filteredGraphFixture(t,(_method,params)=>filteredGraphReply(params,{edges,examined_relations:3}));
  assert.equal(await f.view.loadGraph(),true);
  const lines=descendants(f.node('settings-kb-graph-svg')).filter(n=>n.tagName==='PATH'&&n.getAttribute('data-edge-id'));
  assert.equal(lines.length,3);
  assert.equal(new Set(lines.map(line=>line.getAttribute('d'))).size,3,'parallel relations have distinct routes');
  assert.equal(lines[0].getAttribute('marker-start'),null);assert.equal(lines[0].getAttribute('marker-end'),'url(#kb-graph-arrow)');
  assert.equal(lines[1].getAttribute('marker-start'),'url(#kb-graph-arrow)');assert.equal(lines[1].getAttribute('marker-end'),null);
  assert.equal(lines[2].getAttribute('marker-start'),'url(#kb-graph-arrow)');assert.equal(lines[2].getAttribute('marker-end'),'url(#kb-graph-arrow)');
  assert.match(f.node('settings-kb-graph-edges').textContent,/逻辑方向：Graph root → Graph child/);
  assert.match(f.node('settings-kb-graph-edges').textContent,/逻辑方向：Graph root ↔ Graph child/);
});

test('graph routes between non-root nodes avoid the unrelated root circle',async t=>{
  const edges=[graphEdge('aaaaaaaa-1111-4111-8111-111111111111',GRAPH_IDS.root,GRAPH_IDS.child,'association','forward'),
    graphEdge('bbbbbbbb-2222-4222-8222-222222222222',GRAPH_IDS.child,GRAPH_IDS.grand,'association','forward'),
    graphEdge('cccccccc-3333-4333-8333-333333333333',GRAPH_IDS.grand,GRAPH_IDS.child,'association','reverse')];
  const f=await filteredGraphFixture(t,(_method,params)=>filteredGraphReply(params,{edges,examined_relations:3,depth_boundary_nodes:0,
    nodes:[graphNode(GRAPH_IDS.root,'Root'),graphNode(GRAPH_IDS.child,'Child'),graphNode(GRAPH_IDS.grand,'Grand')]}));
  f.node('settings-kb-graph-depth').value='2';f.node('settings-kb-graph-depth').onchange();
  assert.equal(await f.view.loadGraph(),true);
  const nodes=descendants(f.node('settings-kb-graph-svg'));
  const root=nodes.find(n=>n.tagName==='G'&&n.getAttribute('data-node-id')===GRAPH_IDS.root).children.find(n=>n.tagName==='CIRCLE');
  const cx=Number(root.getAttribute('cx')),cy=Number(root.getAttribute('cy')),radius=Number(root.getAttribute('r'));
  const paths=nodes.filter(n=>n.tagName==='PATH'&&[edges[1].id,edges[2].id].includes(n.getAttribute('data-edge-id')));
  assert.equal(paths.length,2);
  for(const path of paths) {
    const values=path.getAttribute('d').split(/[^0-9.eE+-]+/).filter(Boolean).map(Number);
    assert.equal(values.length,6);const [ax,ay,bx,by,dx,dy]=values;
    for(let i=0;i<=100;i++) {
      const t=i/100,x=(1-t)**2*ax+2*(1-t)*t*bx+t*t*dx,y=(1-t)**2*ay+2*(1-t)*t*by+t*t*dy;
      assert.ok(Math.hypot(x-cx,y-cy)>radius+4,'edge must not visually terminate on or pass through the unrelated root');
    }
  }
});

function explicitMergeReply() {
  const item_mappings = [{source_item_id:MERGE_ITEM_ID,target_item_id:MERGE_TARGET_ITEM_ID,expected_target_revision:7}];
  const selection = {active_only:true,item_ids:[MERGE_ITEM_ID],update:{item_mappings}};
  const field = excerpt => ({excerpt,bytes:new TextEncoder().encode(excerpt).length,sha256:'f'.repeat(64),truncated:false});
  const target_changes = [{...item_mappings[0],source_revision:1,append_source:true,
    replacements:[{field:'body',before:field('Before'),after:field('<script>unsafe()</script> 界🙂')}],
    collection_policy:{tags:'union',related_labels:'union',evidence:'upsert',relations:'upsert'}}];
  const preview = mergeUpdatePreview({selection,target_changes,actions:{create:0,update:1,conflict:0}});
  preview.source_snapshot.selection = selection;
  const unit = mergeUpdateUnit({base_target_revision:7});
  const job = mergeJob({selection,target_changes,units:[unit]});
  const plan = mergePlan({selection,target_changes,job,units:[unit],actions:{create:0,update:1,conflict:0}});
  plan.source_snapshot = preview.source_snapshot;
  return {preview,plan};
}
function explicitMergeFixture(t, options = {}) {
  const replies = options.replies ?? explicitMergeReply();
  const source = {id:MERGE_ITEM_ID,category_id:'cat-1',title:'Explicit source',body:'body',process:'p',structure:'s',
    relation_summary:'r',status:'active',confidence:0.5,revision:1,tags:[],related_labels:[]};
  const f = fixture(t,[...KB_CAPABILITIES,KB_MERGE,KB_MERGE_APPLY],(method,params)=>{
    if (method === 'grant.list') return {grants:options.grants ?? [MERGE_READ_GRANT]};
    if (method === 'kb.observe.summary') return {...kbBaseReply(method,params,source),merge_update_modes:options.modes ?? ['conservative_v1','explicit_v1']};
    if (method === 'kb.item.list' && params.scope === 'global') {
      if (options.targetRead) return options.targetRead(params);
      return {scope:'global',total:1,offset:0,limit:20,items:[{id:MERGE_TARGET_ITEM_ID,title:'Existing target',status:'active',revision:7}]};
    }
    if (method === 'kb.item.list' && options.sources) return {...kbBaseReply(method,params,source),items:options.sources,total:options.sources.length};
    const base = kbBaseReply(method,params,source); if (base !== undefined) return base;
    if (method === 'kb.merge.preview') return options.preview ? options.preview(replies.preview) : replies.preview;
    if (method === 'kb.merge.plan') return options.plan ? options.plan(replies.plan) : replies.plan;
    if (method === 'kb.merge.collection.query' && options.collectionPage) return options.collectionPage(params);
    if (method === 'kb.merge.candidate.list' && options.candidates) return options.candidates.list(params.kind,params.offset);
    if (method === 'kb.merge.candidate.preview' && options.candidates) return options.candidates.preview(params.candidates);
    if (method === 'kb.merge.candidate.content' && options.candidates?.content) return options.candidates.content(params);
    if (method === 'kb.merge.candidate.plan' && options.candidatePlan) return options.candidatePlan(params);
    if (method === 'kb.merge.candidate.review' && options.candidateReview) return options.candidateReview(params);
    if (method === 'kb.merge.candidate.review.content' && options.candidateReviewContent) return options.candidateReviewContent(params);
    if (method === 'kb.merge.candidate.apply' && options.candidateApply) return options.candidateApply(params);
    if (method.startsWith('kb.merge.candidate.organize') && options.organization) return options.organization(method,params);
    if (method === 'kb.merge.list' && options.candidateSaved) return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[options.candidateSaved()],total:1};
    if (method === 'kb.merge.get' && options.candidateSaved) return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:options.candidateSaved()};
    if (method === 'kb.merge.list' && options.saved) return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[replies.plan.job],total:1};
    if (method === 'kb.merge.get' && options.saved) return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:replies.plan.job};
    if (method === 'kb.merge.apply') {
      if (options.apply) return options.apply(params);
      const job = structuredClone(replies.plan.job); job.status='completed';job.revision=3;
      for(const unit of job.units){unit.status='applied';unit.applied_revision=8;}
      job.counts.pending=0;job.counts.applied=job.units.length;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job};
    }
    throw Error('unexpected explicit merge RPC: '+method);
  },options.session??{id:'session-1'});
  const view = createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});
  return {f,view,replies};
}

const GROUP_SECOND_SOURCE='a1234567-1111-4111-8111-000000000002';

test('active candidate UI gates the extra source kind and saves an explicit mixed pending plan without using active apply',async t=>{
  const candidates=candidateFixtures(),{f,view}=explicitMergeFixture(t,{candidates,candidatePlan:p=>candidatePlanFixture(candidates.preview(p.candidates))});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan'])f.state.capabilities.add(cap);
  await view.load();const kind=f.node('settings-kb-merge-candidate-kind');assert.equal(kind.children.some(n=>n.value==='active'),false);
  f.state.capabilities.add('kb.merge.candidate.active');await view.reconcileGrants();assert.equal(kind.children.some(n=>n.value==='active'),true);
  kind.value='active';kind.onchange();f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  assert.equal(view.data().merge.candidates.selected.length,0);assert.match(f.node('settings-kb-merge-candidate-rows').textContent,/已生效条目/);
  descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind==='active').onchange();
  kind.value='draft';kind.onchange();f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind==='draft').onchange();
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();assert.match(f.node('settings-kb-merge-candidate-result').textContent,/不会改写源条目/);
  f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();assert.equal(view.data().merge.job.status,'planned');
  assert.deepEqual(view.data().merge.job.selection.candidate_source.candidates.map(r=>r.kind),['active','draft']);
  assert.equal(f.node('settings-kb-merge-apply').hidden,true);assert.equal(f.calls.some(c=>['kb.merge.apply','kb.merge.candidate.apply'].includes(c.method)),false);
  f.state.capabilities.delete('kb.merge.candidate.active');await view.reconcileGrants();assert.equal(view.data().merge.candidates.selected.length,0);
  assert.equal(f.node('settings-kb-merge-candidate-result').textContent,'');assert.equal(f.node('settings-kb-merge-candidate-plan').disabled,true);
});

const CANDIDATE_WRITE_GRANT={...MERGE_READ_GRANT,grant_id:candidateId(7000),scope:'write'};
test('saved organized text displays original and pending fields literally and loses consent when the edits capability disappears',async t=>{
  const r=candidateReviewFixtures(2),edited='<script>organizedUnsafe()</script> 待审正文',review=r.review();
  review.fields.body=candidateSummary(edited);
  r.job.selection.candidate_source.content_edits={version:1,sha256:'e'.repeat(64),items:[{
    source_item_id:review.primary_source_item_id,fields:{body:review.fields.body}}]};
  const {f,view}=explicitMergeFixture(t,{candidateSaved:()=>r.job,candidateReview:()=>review,grants:[MERGE_READ_GRANT,CANDIDATE_WRITE_GRANT]});
  for(const cap of ['kb.merge.candidate.review','kb.merge.candidate.review.content','kb.merge.candidate.apply','kb.merge.candidate.edits'])f.state.capabilities.add(cap);
  await view.load();f.node('settings-kb-merge-refresh').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-jobs')).find(n=>n.tagName==='BUTTON'&&n.textContent==='打开任务').onclick();await mappingTicks();
  assert.equal(view.data().merge.job.id,r.job.id);
  const host=f.node('settings-kb-merge-candidate-review-fields');assert.ok(host.textContent.includes(edited));assert.match(host.textContent,/上方保留原来源/);
  assert.equal(descendants(host).some(n=>n.tagName==='SCRIPT'),false);assert.ok(descendants(host).some(n=>n.dataset.candidateEditedField==='body'));
  descendants(f.node('settings-kb-merge-target-review-choices')).find(n=>n.dataset.candidateReviewTarget===r.target).onclick();await mappingTicks();
  assert.equal(f.node('settings-kb-merge-target-confirm').disabled,false);f.node('settings-kb-merge-target-confirm').onclick();
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,1);
  f.state.capabilities.delete('kb.merge.candidate.edits');await view.reconcileGrants();
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(view.data().merge.candidateReview.review,null);
  assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,true);
  assert.equal(f.calls.some(c=>['kb.merge.candidate.plan','kb.merge.candidate.apply','kb.merge.apply'].includes(c.method)),false);
});

async function candidateApplicationUi(t,options={},count=2){
  const r=candidateReviewFixtures(count);let saved=r.job;
  const settings={candidates:r.candidates,candidatePlan:()=>r.plan,candidateReview:r.review,candidateReviewContent:r.content,
    candidateApply:p=>{const result=candidateApplyFixture(r.job,p);saved=result.job;return result;},candidateSaved:()=>saved,
    grants:[MERGE_READ_GRANT,CANDIDATE_WRITE_GRANT],...options};
  const {f,view}=explicitMergeFixture(t,settings);
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan','kb.merge.candidate.review',
    'kb.merge.candidate.review.content','kb.merge.candidate.apply'])f.state.capabilities.add(cap);
  await view.load();f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  for(const node of descendants(f.node('settings-kb-merge-candidate-rows')).filter(n=>n.dataset.mergeCandidateKind==='draft'))node.onchange();
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();
  assert.equal(view.data().merge.job?.id,r.job.id);
  async function open(target){descendants(f.node('settings-kb-merge-target-review-choices')).find(n=>n.dataset.candidateReviewTarget===target).onclick();await mappingTicks();}
  async function confirmAll(){for(const u of r.job.units){await open(u.target_id);assert.equal(f.node('settings-kb-merge-target-confirm').disabled,false);
    f.node('settings-kb-merge-target-confirm').onclick();}}
  return {f,view,r,settings,open,confirmAll,setSaved:value=>{saved=value;}};
}

async function organizationUi(t,handler){
  const setup=await candidateApplicationUi(t,{session:{id:candidateId(9000),title:'Accounting session'},organization:handler});
  const {f,view,r}=setup;
  for(const cap of [...ORGANIZATION_CAPABILITIES,'kb.merge.candidate.edits'])f.state.capabilities.add(cap);
  f.state.data={session:{id:f.state.session.id,workspace_id:r.job.selection.source_policy.workspace_id},metadata:{lifecycle:'active'},controls:{},configuration:{storage_poisoned:false}};
  f.state.catalog={providers:{fixture:{enabled:true,name:'Fixture',models:{organizer:{enabled:true,label:'Organizer'},disabled:{enabled:false,label:'Hidden'}}}}};
  view.render();const select=f.node('settings-kb-organization-model');select.value=JSON.stringify(organizationSelection);select.onchange();
  assert.equal(select.children.some(n=>n.textContent.includes('Hidden')),false);
  return setup;
}

test('organization panel clears old consent, blocks the old plan and opens a result only through the explicit review action',async t=>{
  let saved,resolve;
  const {f,view,r,confirmAll,setSaved}=await organizationUi(t,(method,p)=>{
    if(method===ORGANIZE){saved=organizationRecord(r.job,p.operation_id);return new Promise(r=>resolve=r);}
    if(method===ORGANIZATION_GET)return completedOrganization(saved);
    throw Error('unexpected organization RPC');
  });
  await confirmAll();assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,false);
  f.node('settings-kb-organization-instructions').value='<script>literal request</script>';f.node('settings-kb-organization-instructions').oninput();
  assert.equal(f.node('settings-kb-organization-start').disabled,false);f.node('settings-kb-organization-start').onclick();
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(view.data().merge.candidateReview.review,null);
  assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,true);assert.equal(f.node('settings-kb-merge-cancel').disabled,true);
  f.node('settings-kb-merge-candidate-apply').onclick();f.node('settings-kb-merge-cancel').onclick();f.node('settings-kb-organization-start').onclick();
  resolve(saved);await mappingTicks();assert.equal(f.calls.filter(c=>c.method===ORGANIZE).length,1);
  assert.equal(f.calls.find(c=>c.method===ORGANIZE).params.instructions,'<script>literal request</script>');
  const gets=f.calls.filter(c=>c.method==='kb.merge.get').length;
  f.node('settings-kb-organization-refresh').onclick();await mappingTicks();assert.equal(f.calls.filter(c=>c.method==='kb.merge.get').length,gets);
  assert.match(f.node('settings-kb-organization-parent').textContent,/已由新待审方案替换/);
  assert.equal(f.node('settings-kb-merge-target-review').hidden,true);
  assert.equal(view.data().merge.job.id,r.job.id);assert.equal(f.node('settings-kb-organization-open').disabled,false);
  const child=structuredClone(r.job);child.id=candidateId(8100);for(const unit of child.units)unit.job_id=child.id;setSaved(child);
  f.node('settings-kb-organization-open').onclick();await mappingTicks();assert.equal(view.data().merge.job.id,child.id);
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,true);
  assert.equal(f.calls.some(c=>['kb.merge.candidate.apply','kb.merge.cancel','kb.proposal.approve','session.model.select'].includes(c.method)),false);
});

test('organization records can be discovered after recreating the view and never start inference when listed',async t=>{
  let record;
  const {f,r}=await organizationUi(t,(method,p)=>{
    if(method===ORGANIZATION_LIST)return organizationPage([record],p);
    if(method===ORGANIZATION_GET)return record;
    throw Error('listing must not request inference');
  });
  record=completedOrganization(organizationRecord(r.job));
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});await view.load();
  assert.equal(f.node('settings-kb-organization-records').children.length,0);assert.equal(f.node('settings-kb-organization-start').disabled,true);
  f.node('settings-kb-organization-list').onclick();await mappingTicks();
  assert.match(f.node('settings-kb-organization-records').textContent,/新方案待审核/);assert.equal(view.data().merge.job,null);
  assert.equal(f.node('settings-kb-organization-open').disabled,true);
  descendants(f.node('settings-kb-organization-records')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  assert.equal(f.node('settings-kb-organization-open').disabled,false);assert.equal(view.data().merge.job,null);
  assert.equal(f.calls.some(c=>c.method===ORGANIZE),false);
});

test('organization capability loss clears visible drafts and ignores the late generation reply',async t=>{
  let resolve;
  const {f,view,r}=await organizationUi(t,()=>new Promise(r=>resolve=r));
  f.node('settings-kb-organization-instructions').value='private instructions';f.node('settings-kb-organization-instructions').oninput();
  f.node('settings-kb-organization-start').onclick();const call=f.calls.find(c=>c.method===ORGANIZE);
  f.state.capabilities.delete(ORGANIZATION_GET);view.render();
  assert.equal(f.node('settings-kb-organization').hidden,true);assert.equal(f.node('settings-kb-organization-instructions').value,'');
  resolve(completedOrganization(organizationRecord(r.job,call.params.operation_id)));await mappingTicks();
  assert.equal(f.node('settings-kb-organization-record').textContent,'');assert.equal(f.node('settings-kb-organization-open').disabled,true);
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(f.calls.filter(c=>c.method===ORGANIZE).length,1);
});

test('candidate atomic apply UI requires every target and explicit final action then displays persisted receipt',async t=>{
  const {f,view,r,open}=await candidateApplicationUi(t);
  const apply=f.node('settings-kb-merge-candidate-apply');assert.equal(apply.disabled,true);apply.onclick();await mappingTicks();
  assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.apply'),false);
  await open(r.target);f.node('settings-kb-merge-target-confirm').onclick();assert.equal(apply.disabled,true);
  await open(r.job.units[1].target_id);f.node('settings-kb-merge-target-confirm').onclick();assert.equal(apply.disabled,false);
  assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.apply'),false);
  descendants(f.node('settings-kb-merge-candidate-confirmed-targets')).find(n=>n.dataset.candidateUnconfirm===r.target).onclick();assert.equal(apply.disabled,true);
  await open(r.target);f.node('settings-kb-merge-target-confirm').onclick();apply.onclick();await mappingTicks();
  const call=f.calls.find(c=>c.method==='kb.merge.candidate.apply');assert.equal(call.params.expected_revision,1);assert.equal(call.params.confirm,true);
  assert.equal(call.params.target_reviews.length,2);assert.ok(call.params.operation_id);assert.equal(view.data().merge.job.status,'completed');
  assert.match(f.node('settings-kb-merge-candidate-confirmations').textContent,/已完成 2 个目标/);
  assert.ok(f.node('settings-kb-merge-candidate-receipt').textContent.includes(call.params.operation_id));
  assert.equal(f.node('settings-kb-merge-target-review').hidden,true);assert.equal(apply.hidden,true);
  f.node('settings-kb-merge-refresh-job').onclick();await mappingTicks();assert.equal(view.data().merge.job.status,'completed');
  assert.equal(f.calls.filter(c=>c.method==='kb.merge.candidate.apply').length,1);
  assert.equal(f.calls.some(c=>['kb.merge.apply','kb.proposal.approve','kb.proposal.reject'].includes(c.method)),false);
});

test('candidate atomic apply UI requires all long fields and rereading a target withdraws its confirmation',async t=>{
  const {f,view,r,open}=await candidateApplicationUi(t,{},1);await open(r.target);
  const confirm=f.node('settings-kb-merge-target-confirm');assert.equal(confirm.disabled,true);
  assert.match(f.node('settings-kb-merge-target-read-progress').textContent,/正文/);
  for(const name of ['body','related_labels']){
    descendants(f.node('settings-kb-merge-target-review-fields')).find(n=>n.dataset.candidateTargetRead===name).onclick();await mappingTicks();
    while(!view.data().merge.candidateReview.part.eof){f.node('settings-kb-merge-target-review-next').onclick();await mappingTicks();}
  }
  assert.equal(confirm.disabled,false);confirm.onclick();assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,false);
  await view.reconcileGrants();assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,false);
  await open(r.target);assert.equal(confirm.disabled,true);assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,true);
});

test('candidate atomic apply UI reconciles lost results through list then exact original job without retransmission',async t=>{
  let sent;
  const s=await candidateApplicationUi(t,{candidateApply:p=>{sent=p;throw Error('connection lost');}}),{f,view,r}=s;
  await s.confirmAll();f.node('settings-kb-merge-candidate-apply').onclick();await mappingTicks();
  assert.equal(view.data().merge.barrier.jobId,r.job.id);assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);
  f.node('settings-kb-merge-candidate-apply').onclick();f.node('settings-kb-merge-cancel').onclick();await mappingTicks();
  assert.equal(f.calls.filter(c=>c.method==='kb.merge.candidate.apply').length,1);
  const done=candidateApplyFixture(r.job,sent).job;s.setSaved(done);
  f.node('settings-kb-merge-refresh-job').onclick();await mappingTicks();assert.ok(view.data().merge.barrier,'get alone cannot resolve unknown outcome');
  f.node('settings-kb-merge-refresh').onclick();await mappingTicks();assert.ok(view.data().merge.barrier.listConfirmed);
  const bad=structuredClone(done);bad.candidate_application.target_reviews[0].review_digest='f'.repeat(64);s.setSaved(bad);
  f.node('settings-kb-merge-refresh-job').onclick();await mappingTicks();assert.ok(view.data().merge.barrier);
  s.setSaved(done);f.node('settings-kb-merge-refresh-job').onclick();await mappingTicks();
  assert.equal(view.data().merge.barrier,null);assert.equal(view.data().merge.job.status,'completed');
  assert.equal(f.calls.filter(c=>c.method==='kb.merge.candidate.apply').length,1);
});

test('candidate atomic apply UI rejects malformed completion and requires fresh confirmations after unchanged-plan reconciliation',async t=>{
  const s=await candidateApplicationUi(t,{candidateApply:p=>{const value=candidateApplyFixture(s.r.job,p);value.job.units[0].unit_digest='f'.repeat(64);return value;}}),{f,view}=s;
  await s.confirmAll();f.node('settings-kb-merge-candidate-apply').onclick();await mappingTicks();assert.ok(view.data().merge.barrier);
  f.node('settings-kb-merge-refresh').onclick();await mappingTicks();f.node('settings-kb-merge-refresh-job').onclick();await mappingTicks();
  assert.equal(view.data().merge.barrier,null);assert.equal(view.data().merge.job.status,'planned');
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,true);
});

test('candidate atomic apply UI drops late writes after capability revocation and preserves outcome reconciliation',async t=>{
  let release;
  const s=await candidateApplicationUi(t,{candidateApply:p=>new Promise(resolve=>{release=()=>resolve(candidateApplyFixture(s.r.job,p));})}),{f,view}=s;
  await s.confirmAll();f.node('settings-kb-merge-candidate-apply').onclick();await mappingTicks();assert.ok(release);
  f.state.capabilities.delete('kb.merge.candidate.apply');await view.reconcileGrants();assert.ok(view.data().merge.barrier);
  release();await mappingTicks();assert.equal(view.data().merge.job.status,'planned');assert.equal(view.data().merge.applyInFlight,null);
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(f.calls.filter(c=>c.method==='kb.merge.candidate.apply').length,1);
});

test('candidate atomic apply UI invalidates write revocation and treats grant preflight rejection as a definite nonwrite',async t=>{
  const s=await candidateApplicationUi(t,{candidateApply:()=>{throw {message:'denied',data:{code:'kb_grant_denied'}};}}),{f,view}=s;
  await s.confirmAll();view.noteGrantRevoked({target:'global',scope:'write',grant_id:CANDIDATE_WRITE_GRANT.grant_id});
  assert.equal(view.data().merge.candidateConfirmations.reviews.length,0);assert.equal(f.node('settings-kb-merge-candidate-apply').disabled,true);
  f.node('settings-kb-merge-candidate-apply').onclick();await mappingTicks();assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.apply'),false);
  await view.reconcileGrants();await s.confirmAll();f.node('settings-kb-merge-candidate-apply').onclick();await mappingTicks();
  assert.equal(view.data().merge.barrier,null);assert.equal(view.data().merge.applyInFlight,null);assert.equal(view.data().merge.job,null);
  assert.equal(f.node('settings-kb-merge-target-review-fields').textContent,'');assert.equal(view.data().grants.length,0);
});

test('candidate target reading UI is explicit renders literal fragments and clears on revoked reads',async t=>{
  const r=candidateReviewFixtures();
  const {f,view}=explicitMergeFixture(t,{candidates:r.candidates,candidatePlan:()=>r.plan,candidateReview:r.review,candidateReviewContent:r.content});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan'])f.state.capabilities.add(cap);
  await selectCandidateDraft(f,view);f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();
  assert.equal(f.node('settings-kb-merge-target-review').hidden,true);
  for(const cap of ['kb.merge.candidate.review','kb.merge.candidate.review.content'])f.state.capabilities.add(cap);
  await view.reconcileGrants();assert.equal(f.node('settings-kb-merge-target-review').hidden,false);
  assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.review'),false);
  descendants(f.node('settings-kb-merge-target-review-choices')).find(n=>n.dataset.candidateReviewTarget).onclick();await mappingTicks();
  assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.review.content'),false);
  const host=f.node('settings-kb-merge-target-review-fields');
  descendants(host).find(n=>n.dataset.candidateTargetField==='body').open=true;
  descendants(host).find(n=>n.dataset.candidateTargetRead==='body').onclick();await mappingTicks();
  const first=f.node('settings-kb-merge-target-review-text').textContent;
  assert.ok(first.includes('<script>'));assert.equal(descendants(f.node('settings-kb-merge-target-review-text')).some(n=>n.tagName==='SCRIPT'),false);
  assert.equal(f.node('settings-kb-merge-target-review-prev').disabled,true);assert.equal(f.node('settings-kb-merge-target-review-next').disabled,false);
  await view.reconcileGrants();assert.equal(f.node('settings-kb-merge-target-review-text').textContent,first);
  assert.equal(descendants(host).find(n=>n.dataset.candidateTargetField==='body').open,true);
  f.node('settings-kb-merge-target-review-next').onclick();await mappingTicks();
  assert.notEqual(f.node('settings-kb-merge-target-review-text').textContent,first);
  f.node('settings-kb-merge-target-review-prev').onclick();await mappingTicks();assert.equal(f.node('settings-kb-merge-target-review-text').textContent,first);
  f.state.capabilities.delete(KB_MERGE);await view.reconcileGrants();
  assert.equal(f.node('settings-kb-merge-details').hidden,true);assert.equal(f.node('settings-kb-merge-target-review-text').textContent,'');
  f.state.capabilities.add(KB_MERGE);await view.reconcileGrants();
  assert.equal(f.node('settings-kb-merge-target-review-text').textContent,'');
  descendants(f.node('settings-kb-merge-target-review-choices')).find(n=>n.dataset.candidateReviewTarget).onclick();await mappingTicks();
  descendants(host).find(n=>n.dataset.candidateTargetRead==='body').onclick();await mappingTicks();
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(f.node('settings-kb-merge-target-review-text').textContent,'');assert.equal(host.textContent,'');assert.equal(f.node('settings-kb-merge-target-review').hidden,true);
  assert.equal(f.calls.some(c=>['kb.merge.apply','kb.proposal.approve'].includes(c.method)),false);
});

test('candidate target reading UI ignores content returned after read access is revoked',async t=>{
  const r=candidateReviewFixtures();let release;
  const {f,view}=explicitMergeFixture(t,{candidates:r.candidates,candidatePlan:()=>r.plan,candidateReview:r.review,
    candidateReviewContent:p=>new Promise(resolve=>{release=()=>resolve(r.content(p));})});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan','kb.merge.candidate.review','kb.merge.candidate.review.content'])f.state.capabilities.add(cap);
  await selectCandidateDraft(f,view);f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-target-review-choices')).find(n=>n.dataset.candidateReviewTarget).onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-target-review-fields')).find(n=>n.dataset.candidateTargetRead==='body').onclick();await mappingTicks();
  assert.ok(release);view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});release();await mappingTicks();
  assert.equal(f.node('settings-kb-merge-target-review').hidden,true);assert.equal(f.node('settings-kb-merge-target-review-text').textContent,'');
});

async function selectCandidateDraft(f,view){
  await view.load();f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind==='draft').onchange();
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();
}

async function selectCandidateMixed(f,view){
  await selectCandidateDraft(f,view);
  const kind=f.node('settings-kb-merge-candidate-kind');kind.value='proposal';kind.onchange();
  f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind==='proposal').onchange();
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();
}

function chooseCandidateTarget(f,source,target=MERGE_TARGET_ITEM_ID){
  f.node('settings-kb-merge-candidate-source-choice').value=source;
  f.node('settings-kb-merge-candidate-target-choice').value=target;
  f.node('settings-kb-merge-candidate-target-add').onclick();
}

test('candidate target selection UI requires complete mapping and primary then retries the exact saved request',async t=>{
  const candidates=candidateFixtures();let attempts=0;
  const {f,view}=explicitMergeFixture(t,{candidates,modes:['conservative_v1','explicit_v1','primary_groups_v1'],candidatePlan:p=>{
    if(++attempts===1)throw Error('connection lost');return candidateMappedPlanFixture(candidates.preview(p.candidates),{item_groups:p.item_groups});
  }});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan'])f.state.capabilities.add(cap);
  await selectCandidateMixed(f,view);const mode=f.node('settings-kb-merge-candidate-target-mode');mode.value='grouped';mode.onchange();
  assert.equal(f.calls.some(c=>c.method==='kb.item.list'&&c.params.scope==='global'),false);
  f.node('settings-kb-merge-candidate-target-read').onclick();await mappingTicks();
  const save=f.node('settings-kb-merge-candidate-plan');assert.equal(save.disabled,true);
  chooseCandidateTarget(f,candidateId(1));assert.equal(save.disabled,true);
  chooseCandidateTarget(f,candidateId(101));assert.equal(save.disabled,true);
  descendants(f.node('settings-kb-merge-candidate-target-rows')).find(n=>n.dataset.candidatePrimarySource===candidateId(101)).onclick();
  assert.equal(save.disabled,false);save.onclick();await mappingTicks();assert.equal(view.data().merge.job,null);
  save.onclick();await mappingTicks();assert.equal(attempts,2);
  const calls=f.calls.filter(c=>c.method==='kb.merge.candidate.plan');assert.deepEqual(calls[0].params,calls[1].params);
  assert.equal(calls[0].params.item_groups[0].primary_source_item_id,candidateId(101));
  assert.deepEqual(calls[0].params.item_groups[0].source_item_ids,[candidateId(1),candidateId(101)]);
  assert.equal(calls[0].params.item_groups[0].expected_target_revision,7);assert.equal(calls[0].params.candidates[1].id,candidateId(100));
  assert.equal(view.data().merge.job.selection.active_only,false);assert.equal(save.disabled,true);assert.equal(f.node('settings-kb-merge-apply').hidden,true);
  assert.equal(f.calls.some(c=>['kb.merge.apply','kb.proposal.approve','kb.item.update'].includes(c.method)),false);
});

test('candidate target UI keeps group conflicts visible and changed grouping gets a new operation identity',async t=>{
  const candidates=candidateFixtures(),second=candidateId(900);let first=true;
  const {f,view}=explicitMergeFixture(t,{candidates,modes:['conservative_v1','explicit_v1','primary_groups_v1'],
    targetRead:()=>({scope:'global',total:2,offset:0,limit:20,items:[{id:MERGE_TARGET_ITEM_ID,title:'Target',status:'active',revision:7},{id:second,title:'Other target',status:'active',revision:3}]}),
    candidatePlan:p=>{if(first){first=false;throw {message:'self relation conflict',data:{code:'kb_merge_group_relation_conflict'}};}
      return candidateMappedPlanFixture(candidates.preview(p.candidates),{item_groups:p.item_groups});}});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan'])f.state.capabilities.add(cap);
  await selectCandidateMixed(f,view);const mode=f.node('settings-kb-merge-candidate-target-mode');mode.value='grouped';mode.onchange();
  f.node('settings-kb-merge-candidate-target-read').onclick();await mappingTicks();
  chooseCandidateTarget(f,candidateId(1));chooseCandidateTarget(f,candidateId(101));
  const rows=f.node('settings-kb-merge-candidate-target-rows');descendants(rows).find(n=>n.dataset.candidatePrimarySource===candidateId(1)).onclick();
  f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();assert.equal(view.data().merge.job,null);
  assert.match(f.node('settings-kb-merge-status').textContent,/自指.*调整分组/);
  descendants(rows).find(n=>n.dataset.candidateTargetRemove===candidateId(101)).onclick();chooseCandidateTarget(f,candidateId(101),second);
  assert.equal(f.node('settings-kb-merge-candidate-plan').disabled,false);f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();
  const calls=f.calls.filter(c=>c.method==='kb.merge.candidate.plan');assert.notEqual(calls[0].params.operation_id,calls[1].params.operation_id);
  assert.equal(calls[1].params.item_groups.length,2);assert.equal(view.data().merge.job.status,'planned');
});

test('candidate existing target selections clear when preview or read authority changes',async t=>{
  const candidates=candidateFixtures();const {f,view}=explicitMergeFixture(t,{candidates});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan'])f.state.capabilities.add(cap);
  await selectCandidateMixed(f,view);const mode=f.node('settings-kb-merge-candidate-target-mode');mode.value='existing';mode.onchange();
  f.node('settings-kb-merge-candidate-target-read').onclick();await mappingTicks();chooseCandidateTarget(f,candidateId(1));
  assert.equal(view.data().merge.candidateTargets.rows.length,1);
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();assert.equal(view.data().merge.candidateTargets.rows.length,0);
  f.node('settings-kb-merge-candidate-target-read').onclick();await mappingTicks();chooseCandidateTarget(f,candidateId(1));
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(view.data().merge.candidateTargets.rows.length,0);assert.equal(f.node('settings-kb-merge-candidate-target-rows').textContent,'');
  assert.equal(f.node('settings-kb-merge-candidate-plan').disabled,true);
});

test('candidate target plan UI gates capability retries the same operation and never applies a pending plan',async t=>{
  const candidates=candidateFixtures();let attempts=0;
  const {f,view}=explicitMergeFixture(t,{candidates,candidatePlan:params=>{
    if(++attempts===1)throw Error('connection lost');return candidatePlanFixture(candidates.preview(params.candidates));
  }});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview'])f.state.capabilities.add(cap);
  await selectCandidateDraft(f,view);
  const button=f.node('settings-kb-merge-candidate-plan');assert.equal(button.hidden,true);
  button.onclick();await mappingTicks();assert.equal(attempts,0);
  f.state.capabilities.add('kb.merge.candidate.plan');await view.reconcileGrants();assert.equal(button.hidden,false);assert.equal(button.disabled,false);
  button.onclick();await mappingTicks();assert.equal(view.data().merge.job,null);assert.equal(button.disabled,false);
  button.onclick();await mappingTicks();assert.equal(attempts,2);
  const calls=f.calls.filter(c=>c.method==='kb.merge.candidate.plan');assert.deepEqual(calls[0].params,calls[1].params);assert.ok(calls[0].params.operation_id);
  assert.equal(view.data().merge.job.candidate_review.status,'pending_review');assert.equal(button.disabled,true);
  assert.equal(f.node('settings-kb-merge-apply').hidden,true);
  f.node('settings-kb-merge-apply').onclick();await mappingTicks();assert.equal(f.calls.some(c=>c.method==='kb.merge.apply'),false);
  const saved=f.node('settings-kb-merge-candidate-review-fields');assert.ok(saved.textContent.includes('<img src=x onerror=unsafe()> 草稿正文'));
  assert.equal(descendants(saved).some(n=>['IMG','SCRIPT'].includes(n.tagName)),false);
  const disclosure=descendants(saved).find(n=>n.dataset.candidatePlanField==='body');disclosure.open=true;
  await view.reconcileGrants();assert.equal(disclosure.open,true);
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(view.data().merge.job,null);assert.equal(f.node('settings-kb-merge-candidate-review').hidden,true);assert.equal(saved.textContent,'');
});

test('candidate target plan UI discards a saved reply after authorization changes',async t=>{
  const candidates=candidateFixtures();let resolve;
  const {f,view}=explicitMergeFixture(t,{candidates,candidatePlan:params=>new Promise(done=>{resolve=()=>done(candidatePlanFixture(candidates.preview(params.candidates)));})});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.plan'])f.state.capabilities.add(cap);
  await selectCandidateDraft(f,view);f.node('settings-kb-merge-candidate-plan').onclick();await mappingTicks();assert.ok(resolve);
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});resolve();await mappingTicks();
  assert.equal(view.data().merge.job,null);assert.equal(f.node('settings-kb-merge-candidate-review').hidden,true);
  assert.equal(f.calls.filter(c=>c.method==='kb.merge.candidate.plan').length,1);
});

test('merge candidate UI explicitly selects mixed sources renders literal snapshots and clears on revocation',async t=>{
  const setup=explicitMergeFixture(t,{candidates:candidateFixtures()}),{f,view}=setup;
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview'])f.state.capabilities.add(cap);
  assert.equal(await view.load(),true);assert.equal(f.node('settings-kb-merge-candidates').hidden,false);
  assert.equal(f.calls.some(c=>c.method.startsWith('kb.merge.candidate.')),false);
  f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  const choose=(kind,id)=>descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind===kind&&n.dataset.mergeCandidateId===id).onchange();
  choose('draft',candidateId(1));
  const kind=f.node('settings-kb-merge-candidate-kind');kind.value='proposal';kind.onchange();
  f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();choose('proposal',candidateId(100));
  assert.equal(view.data().merge.candidates.selected.length,2);
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();
  const result=f.node('settings-kb-merge-candidate-result');assert.equal(result.hidden,false);
  assert.match(result.textContent,/未纳入：正式条目 1/);assert.match(result.textContent,/源提案仍待审核/);
  assert.ok(result.textContent.includes('<img src=x onerror=unsafe()> 草稿正文'));
  assert.equal(descendants(result).some(n=>['IMG','SCRIPT'].includes(n.tagName)),false);
  descendants(result).find(n=>n.tagName==='DETAILS').open=true;
  assert.equal(await view.reconcileGrants(),true);
  assert.equal(descendants(result).find(n=>n.tagName==='DETAILS').open,true,'unchanged authorization must not collapse candidate fields');
  assert.equal(f.calls.some(c=>['kb.merge.plan','kb.merge.apply','kb.proposal.approve','kb.item.update','session.submit'].includes(c.method)),false);
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(result.hidden,true);assert.equal(result.textContent,'');assert.equal(view.data().merge.candidates.selected.length,0);
});

test('merge candidate content UI reads literal pages keeps disclosure and clears content on revocation',async t=>{
  const candidates=candidateContentFixtures(),{f,view}=explicitMergeFixture(t,{candidates});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview','kb.merge.candidate.content'])f.state.capabilities.add(cap);
  await view.load();f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind==='draft').onchange();
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();
  const result=f.node('settings-kb-merge-candidate-result'),body=descendants(result).find(n=>n.dataset.mergeCandidateField==='body');
  body.open=true;
  const read=descendants(body).find(n=>n.dataset.mergeCandidateContentField==='body');
  assert.equal(read.hidden,false);assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.content'),false);
  assert.equal(f.node('settings-kb-merge-candidate-content').hidden,true);
  await read.onclick();const first=view.data().merge.candidateContent.part;
  assert.equal(f.node('settings-kb-merge-candidate-content').hidden,false);assert.equal(body.open,true);
  assert.equal(f.node('settings-kb-merge-candidate-content-text').textContent,first.text);
  assert.ok(first.text.includes('<script>window.candidateContentInjected=true</script>'));
  assert.equal(descendants(f.node('settings-kb-merge-candidate-content')).some(n=>['IMG','SCRIPT'].includes(n.tagName)),false);
  assert.equal(f.node('settings-kb-merge-candidate-content-prev').disabled,true);
  f.node('settings-kb-merge-candidate-content-next').onclick();await mappingTicks();
  assert.equal(view.data().merge.candidateContent.part.offset,first.next_offset);
  f.node('settings-kb-merge-candidate-content-prev').onclick();await mappingTicks();
  assert.equal(f.node('settings-kb-merge-candidate-content-text').textContent,first.text);
  assert.equal(await view.reconcileGrants(),true);assert.equal(body.open,true);
  assert.equal(f.node('settings-kb-merge-candidate-content-text').textContent,first.text);
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(f.node('settings-kb-merge-candidate-content').hidden,true);assert.equal(f.node('settings-kb-merge-candidate-content-text').textContent,'');
  assert.equal(view.data().merge.candidateContent.chosen,null);
  assert.equal(f.calls.some(c=>['kb.merge.plan','kb.merge.apply','kb.proposal.approve','kb.item.update','session.submit'].includes(c.method)),false);
});

test('merge candidate content UI gates the capability and invalidates parent selection on source change',async t=>{
  const candidates=candidateContentFixtures();candidates.content=()=>{throw {message:'Changed',data:{code:'kb_merge_candidate_content_stale'}};};
  const {f,view}=explicitMergeFixture(t,{candidates});
  for(const cap of ['kb.merge.candidate.list','kb.merge.candidate.preview'])f.state.capabilities.add(cap);
  await view.load();f.node('settings-kb-merge-candidate-read').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-candidate-rows')).find(n=>n.dataset.mergeCandidateKind==='draft').onchange();
  f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();
  const read=descendants(f.node('settings-kb-merge-candidate-result')).find(n=>n.dataset.mergeCandidateContentField==='body');
  assert.equal(read.hidden,true);await read.onclick();assert.equal(f.calls.some(c=>c.method==='kb.merge.candidate.content'),false);
  f.state.capabilities.add('kb.merge.candidate.content');await view.reconcileGrants();assert.equal(read.hidden,false);
  await read.onclick();assert.equal(f.calls.filter(c=>c.method==='kb.merge.candidate.content').length,1);
  assert.equal(view.data().merge.candidates.preview,null);assert.equal(view.data().merge.candidates.selected.length,0);
  assert.equal(f.node('settings-kb-merge-candidate-content-text').textContent,'');
  assert.equal(f.node('settings-kb-merge-candidate-content').hidden,true);
  assert.match(f.node('settings-kb-merge-candidate-status').textContent,/来源已变化/);
});

test('merge candidate UI hides unsupported Core and does not fall back to active merge',async t=>{
  const {f,view}=explicitMergeFixture(t);await view.load();
  assert.equal(f.node('settings-kb-merge-candidates').hidden,true);
  f.node('settings-kb-merge-candidate-read').onclick();f.node('settings-kb-merge-candidate-preview').onclick();await mappingTicks();
  assert.equal(f.calls.some(c=>c.method.startsWith('kb.merge.')),false);
});
function groupedMergeFixture(t, options={}) {
  const sources=[MERGE_ITEM_ID,GROUP_SECOND_SOURCE].map((id,n)=>({id,title:'Group source '+n,status:'active',revision:1}));
  const replies=explicitMergeReply();
  const groups=[{source_item_ids:sources.map(row=>row.id),primary_source_item_id:MERGE_ITEM_ID,target_item_id:MERGE_TARGET_ITEM_ID,expected_target_revision:7}];
  const selection={active_only:true,item_ids:sources.map(row=>row.id),update:{item_groups:groups}};
  const changes=replies.preview.target_changes;
  changes[0].group_sources=sources.map(row=>({source_item_id:row.id,source_revision:1,append_source:true}));
  const units=[replies.plan.units[0],{...replies.plan.units[0],id:'a1234567-2222-4222-8222-000000000002',ordinal:1,source_ref:GROUP_SECOND_SOURCE}];
  for(const row of [replies.preview,replies.plan,replies.plan.job]) {row.selection=selection;row.target_changes=changes;row.actions={create:0,update:2,conflict:0};}
  replies.plan.units=units;replies.plan.job.units=units;replies.plan.job.counts={...replies.plan.job.counts,pending:2};
  for(const row of [replies.preview,replies.plan]){row.source_snapshot={...row.source_snapshot,selection,items:sources};row.counts={...row.counts,items:2};}
  return explicitMergeFixture(t,{sources,replies,modes:['conservative_v1','explicit_v1','primary_groups_v1'],...options});
}
async function chooseGroupedMappings(setup, choose=true) {
  const {f,view}=setup;assert.equal(await view.load(),true);
  const explicit=f.node('settings-kb-merge-explicit-enable');explicit.checked=true;explicit.onchange();
  const grouped=f.node('settings-kb-merge-groups-enable');grouped.checked=true;grouped.onchange();
  assert.equal(view.data().merge.groupedEnabled,true);
  f.node('settings-kb-merge-target-read').onclick();await mappingTicks();
  for(const source of [MERGE_ITEM_ID,GROUP_SECOND_SOURCE]){
    f.node('settings-kb-merge-source-choice').value=source;f.node('settings-kb-merge-target-choice').value=MERGE_TARGET_ITEM_ID;
    f.node('settings-kb-merge-map-add').onclick();
  }
  assert.equal(f.node('settings-kb-merge-preview').disabled,true);
  if(choose) descendants(f.node('settings-kb-merge-explicit-rows')).find(node=>node.dataset?.mergePrimarySource===MERGE_ITEM_ID).onclick();
}

test('merge primary group UI requires a primary freezes all origins and applies one target choice',async t=>{
  const setup=groupedMergeFixture(t);await chooseGroupedMappings(setup);const {f,view}=setup;
  assert.equal(f.node('settings-kb-merge-preview').disabled,false);
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();assert.ok(view.data().merge.preview);
  const call=f.calls.find(call=>call.method==='kb.merge.preview');assert.equal(call.params.item_groups[0].primary_source_item_id,MERGE_ITEM_ID);
  assert.deepEqual(new Set(call.params.item_groups[0].source_item_ids),new Set([MERGE_ITEM_ID,GROUP_SECOND_SOURCE]));
  assert.equal(Object.hasOwn(call.params,'item_mappings'),false);
  assert.match(f.node('settings-kb-merge-target-change-rows').textContent,/此目标合并 2 个来源/);
  f.node('settings-kb-merge-plan').onclick();await mappingTicks();assert.ok(view.data().merge.job);
  f.node('settings-kb-merge-apply').onclick();await mappingTicks();assert.equal(view.data().merge.job.status,'completed');
  assert.equal(view.data().merge.job.units.length,2);assert.equal(view.data().merge.barrier,null);
});

test('merge primary group UI invalidates preview when primary or membership changes and blocks unsupported Core',async t=>{
  const setup=groupedMergeFixture(t);await chooseGroupedMappings(setup);const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();assert.ok(view.data().merge.preview);
  descendants(f.node('settings-kb-merge-explicit-rows')).find(node=>node.dataset?.mergePrimarySource===GROUP_SECOND_SOURCE).onclick();
  assert.equal(view.data().merge.preview,null);assert.equal(view.data().merge.plan,null);
  assert.equal(view.data().merge.explicitDraft.primaries[MERGE_TARGET_ITEM_ID],GROUP_SECOND_SOURCE);
  descendants(f.node('settings-kb-merge-explicit-rows')).find(node=>node.tagName==='BUTTON' && node.textContent==='移除映射').onclick();
  assert.equal(view.data().merge.explicitDraft.rows.length,1);
  const older=explicitMergeFixture(t);await chooseExplicitMapping(older);
  assert.equal(older.f.node('settings-kb-merge-groups').hidden,true);
  const toggle=older.f.node('settings-kb-merge-groups-enable');toggle.checked=true;toggle.onchange();
  assert.equal(older.view.data().merge.groupedEnabled,false);
});

test('merge primary group UI rejects changed secondary revision or non-atomic planned units',async t=>{
  for(const kind of ['secondary','unit']){
    const setup=groupedMergeFixture(t,{preview:reply=>{const r=structuredClone(reply);if(kind==='secondary')r.target_changes[0].group_sources[1].source_revision=2;return r;},
      plan:reply=>{const r=structuredClone(reply);if(kind==='unit')r.job.units[1].status='applied';return r;}});
    await chooseGroupedMappings(setup);setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();
    if(kind==='secondary')assert.equal(setup.view.data().merge.preview,null);
    else{setup.f.node('settings-kb-merge-plan').onclick();await mappingTicks();assert.equal(setup.view.data().merge.job,null);}
    setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
    assert.equal(setup.f.calls.some(call=>call.method==='kb.merge.apply'),false);
  }
});

test('merge primary group UI lists collapsed relation conflicts without saving a plan',async t=>{
  for(const [code,label] of [['kb_merge_group_self_relation','自指'],['kb_merge_group_relation_cycle','有向环'],['kb_merge_group_relation_collision','重合']]){
  const setup=groupedMergeFixture(t,{preview:()=>{throw Object.assign(Error('conflict'),{data:{code:'kb_merge_group_relation_conflict',total:1,
    conflicts:[{source_ref:GROUP_SECOND_SOURCE,code}]}});}});
  await chooseGroupedMappings(setup);setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  assert.ok(setup.f.node('settings-kb-merge-status').textContent.includes('（'+label+'）'));
  assert.match(setup.f.node('settings-kb-merge-status').textContent,new RegExp(GROUP_SECOND_SOURCE));
  assert.equal(setup.view.data().merge.preview,null);assert.equal(setup.f.calls.some(call=>call.method==='kb.merge.plan'),false);
  }
});

test('merge saved API jobs with implicit all-active selection remain readable and applicable in both explicit modes',async t=>{
  for(const grouped of [false,true]){
    const setup=grouped ? groupedMergeFixture(t,{saved:true}) : explicitMergeFixture(t,{saved:true});
    setup.replies.plan.job.selection.item_ids=[];
    const {f,view}=setup;assert.equal(await view.load(),true);
    f.node('settings-kb-merge-refresh').onclick();await mappingTicks();
    descendants(f.node('settings-kb-merge-jobs')).find(node=>node.tagName==='BUTTON' && node.textContent==='打开任务').onclick();
    await mappingTicks();assert.ok(view.data().merge.job);assert.equal(f.node('settings-kb-merge-apply').disabled,false);
    f.node('settings-kb-merge-apply').onclick();await mappingTicks();assert.equal(view.data().merge.job.status,'completed');
    assert.equal(view.data().merge.barrier,null);
  }
});
async function mappingTicks() { for(let n=0;n<12;n++) await new Promise(resolve=>setImmediate(resolve)); }
async function chooseExplicitMapping(setup) {
  const {f,view}=setup; assert.equal(await view.load(),true);
  const toggle=f.node('settings-kb-merge-explicit-enable');toggle.checked=true;toggle.onchange();
  assert.equal(view.data().merge.explicitEnabled,true);
  f.node('settings-kb-merge-target-read').onclick();await mappingTicks();
  f.node('settings-kb-merge-source-choice').value=MERGE_ITEM_ID;
  f.node('settings-kb-merge-target-choice').value=MERGE_TARGET_ITEM_ID;
  f.node('settings-kb-merge-map-add').onclick();
  assert.equal(view.data().merge.explicitDraft.rows.length,1);
}

test('merge explicit UI freezes selected identities, renders safe field summaries and applies only the planned job',async t=>{
  const setup=explicitMergeFixture(t);await chooseExplicitMapping(setup);const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  const preview=f.calls.find(call=>call.method==='kb.merge.preview');
  assert.deepEqual(preview.params,{source_scope:'workspace',item_ids:[MERGE_ITEM_ID],item_mappings:[{
    source_item_id:MERGE_ITEM_ID,target_item_id:MERGE_TARGET_ITEM_ID,expected_target_revision:7}]});
  assert.equal(view.data().merge.preview.target_changes[0].expected_target_revision,7);
  assert.equal(f.node('settings-kb-merge-target-changes').hidden,false);
  const changes=f.node('settings-kb-merge-target-change-rows');assert.match(changes.textContent,/<script>unsafe\(\)<\/script>/);
  assert.equal(descendants(changes).some(node=>node.tagName==='SCRIPT'),false);
  f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  const plan=f.calls.find(call=>call.method==='kb.merge.plan');assert.equal(plan.params.expected_source_digest,MERGE_SOURCE_DIGEST);
  assert.deepEqual(plan.params.item_mappings,preview.params.item_mappings);assert.equal(Object.hasOwn(plan.params,'update'),false);
  assert.match(f.node('settings-kb-merge-units').textContent,/选定已有目标/);
  f.node('settings-kb-merge-apply').onclick();await mappingTicks();
  const applied=f.calls.find(call=>call.method==='kb.merge.apply');assert.deepEqual(applied.params,{job_id:MERGE_JOB_ID,plan_digest:MERGE_PLAN_DIGEST,confirm:true});
  assert.equal(view.data().merge.job.status,'completed');assert.equal(view.data().merge.barrier,null);
  assert.equal(f.calls.some(call=>['grant.grant','kb.item.update'].includes(call.method)),false);
});

test('merge explicit UI remains gated on older Core and never falls back to creating after missing read Grant',async t=>{
  const older=explicitMergeFixture(t,{modes:['conservative_v1']});await older.view.load();
  assert.equal(older.f.node('settings-kb-merge-explicit').hidden,true);
  const oldToggle=older.f.node('settings-kb-merge-explicit-enable');oldToggle.checked=true;oldToggle.onchange();
  assert.equal(older.view.data().merge.explicitEnabled,false);
  const setup=explicitMergeFixture(t,{grants:[]});await setup.view.load();const {f,view}=setup;
  const toggle=f.node('settings-kb-merge-explicit-enable');toggle.checked=true;toggle.onchange();
  assert.equal(view.data().merge.explicitEnabled,true);
  f.node('settings-kb-merge-target-read').onclick();f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  assert.equal(f.calls.some(call=>call.method==='kb.merge.preview'||call.method==='grant.grant'||(call.method==='kb.item.list'&&call.params.scope==='global')),false);
  assert.equal(view.data().merge.explicitEnabled,true);assert.equal(f.node('settings-kb-merge-preview').disabled,true);
});

test('merge explicit mapping edits and mode changes invalidate preview and plan without sending mutations',async t=>{
  const setup=explicitMergeFixture(t);await chooseExplicitMapping(setup);const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();assert.ok(view.data().merge.preview);
  const remove=descendants(f.node('settings-kb-merge-explicit-rows')).find(node=>node.tagName==='BUTTON');remove.onclick();
  assert.equal(view.data().merge.preview,null);assert.equal(view.data().merge.plan,null);
  assert.equal(f.node('settings-kb-merge-preview').disabled,true);
  const update=f.node('settings-kb-merge-update-enable');update.checked=true;update.onchange();
  assert.equal(view.data().merge.explicitEnabled,false);assert.equal(view.data().merge.updateEnabled,true);
  const explicit=f.node('settings-kb-merge-explicit-enable');explicit.checked=true;explicit.onchange();
  assert.equal(view.data().merge.updateEnabled,false);assert.equal(view.data().merge.explicitDraft.rows.length,0);
  assert.equal(f.calls.some(call=>['kb.merge.plan','kb.merge.apply','kb.item.update'].includes(call.method)),false);
});

test('merge explicit UI rejects substituted preview targets and plan unit bindings',async t=>{
  for(const kind of ['preview-target','preview-source-version','plan-target','plan-job-fields']) {
    const setup=explicitMergeFixture(t,{preview:reply=>{const r=structuredClone(reply);
      if(kind==='preview-target')r.target_changes[0].target_item_id=MERGE_CATEGORY_ID;
      if(kind==='preview-source-version')r.target_changes[0].source_revision=100;return r;},
      plan:reply=>{const r=structuredClone(reply);if(kind==='plan-target')r.units[0].target_id=MERGE_CATEGORY_ID;
        if(kind==='plan-job-fields')r.job.target_changes[0].replacements[0].after.excerpt='changed';return r;}});
    await chooseExplicitMapping(setup);setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();
    if(kind.startsWith('preview'))assert.equal(setup.view.data().merge.preview,null);
    else {setup.f.node('settings-kb-merge-plan').onclick();await mappingTicks();assert.equal(setup.view.data().merge.job,null);}
    setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
    assert.equal(setup.f.calls.some(call=>call.method==='kb.merge.apply'),false);
  }
});

test('merge explicit UI rejects old connection choices before a new plan and late target reads',async t=>{
  const setup=explicitMergeFixture(t);await chooseExplicitMapping(setup);const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();f.state.connectionEpoch++;
  f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  assert.equal(f.calls.some(call=>call.method==='kb.merge.plan'),false);assert.equal(view.data().merge.explicitDraft.rows.length,0);
  let release;const pending=explicitMergeFixture(t,{targetRead:()=>new Promise(resolve=>release=resolve)});
  await pending.view.load();const toggle=pending.f.node('settings-kb-merge-explicit-enable');toggle.checked=true;toggle.onchange();
  pending.f.node('settings-kb-merge-target-read').onclick();await mappingTicks();pending.f.state.connectionEpoch++;
  release({scope:'global',offset:0,limit:20,total:1,items:[{id:MERGE_TARGET_ITEM_ID,title:'Old target',revision:7,status:'active'}]});await mappingTicks();
  assert.equal(pending.view.data().merge.explicitDraft.targets.length,0);
});

test('merge explicit UI preserves the reconciliation barrier after an unknown apply',async t=>{
  const setup=explicitMergeFixture(t,{apply:()=>{throw Error('connection closed');}});await chooseExplicitMapping(setup);const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  f.node('settings-kb-merge-apply').onclick();await mappingTicks();assert.equal(view.data().merge.barrier.jobId,MERGE_JOB_ID);
  const toggle=f.node('settings-kb-merge-explicit-enable');toggle.checked=false;toggle.onchange();
  assert.equal(view.data().merge.explicitEnabled,true);assert.equal(toggle.checked,true);
  f.node('settings-kb-merge-preview').onclick();f.node('settings-kb-merge-apply').onclick();await mappingTicks();
  assert.equal(f.calls.filter(call=>call.method==='kb.merge.preview').length,1);
  assert.equal(f.calls.filter(call=>call.method==='kb.merge.apply').length,1);
});

function archivedMergeFixture(t, options = {}) {
  const policy={version:1,allow_archived_source:true,workspace_id:MERGE_SCOPE_ID,scope_id:MERGE_SCOPE_ID,
    workspace_revision:2,workspace_lifecycle:options.full ? 'archived' : 'active',kb_archived:!options.full};
  const selection={active_only:true,item_ids:[],source_policy:policy};
  const preview=mergePreview({selection});preview.source_snapshot.selection=selection;
  const plan=mergePlan({selection,job:mergeJob({selection}),source_snapshot:preview.source_snapshot});
  const f=fixture(t,[...KB_CAPABILITIES,KB_MERGE,KB_MERGE_APPLY],(method,params)=>{
    if(method==='grant.list')return {grants:[MERGE_READ_GRANT]};
    if(method==='kb.observe.summary')return {...kbBaseReply(method,params),archived:true,
      merge_source_modes:options.older ? undefined : ['current_v1','archived_v1'],merge_update_modes:['conservative_v1','explicit_v1']};
    const base=kbBaseReply(method,params);if(base!==undefined)return base;
    if(method==='kb.merge.preview')return options.preview ? options.preview(structuredClone(preview)) : structuredClone(preview);
    if(method==='kb.merge.plan')return options.plan ? options.plan(structuredClone(plan)) : structuredClone(plan);
    if(method==='kb.merge.list')return {scope:'workspace',source_scope:'workspace',target_scope:'global',source_scope_id:MERGE_SCOPE_ID,target_scope_id:MERGE_TARGET_ID,total:1,jobs:[structuredClone(plan.job)]};
    if(method==='kb.merge.get')return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:structuredClone(plan.job)};
    if(method==='kb.merge.apply'||method==='kb.merge.cancel') {
      if(options.mutation)return options.mutation(method,params,structuredClone(plan.job));
      const job=structuredClone(plan.job);job.status=method.endsWith('cancel')?'cancelled':'completed';job.revision=3;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job};
    }
    throw Error('Unexpected archived source RPC '+method);
  });
  return {f,view:createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}}),preview,plan};
}

function crossMergeFixture(t,options={}) {
  const source={workspace_id:MERGE_SCOPE_ID,source_scope_id:MERGE_SCOPE_ID,revision:2,lifecycle:'active',kb_archived:!!options.archived,
    workspace_dir:'/foreign/<script>unsafe()</script>',path_utf8:true,path_truncated:false};
  const sourceGrant={grant_id:'77777777-7777-4777-8777-777777777777',target:'workspace_kb',scope:'read',subject:'owner',created_by:'owner',created_at:'2026-11-09T00:00:00Z',
    consumer_workspace_id:MERGE_TARGET_ID,source_workspace_id:source.workspace_id,source_scope_id:source.source_scope_id,source_workspace_revision:2};
  let granted=false;
  const selection={active_only:true,item_ids:[],source_policy:{version:2,allow_archived_source:!!options.archived,
    workspace_id:source.workspace_id,scope_id:source.source_scope_id,workspace_revision:2,workspace_lifecycle:'active',kb_archived:!!options.archived}};
  let preview=mergePreview({selection}),plan=mergePlan({selection,job:mergeJob({selection})});
  if(options.explicit) {({preview,plan}=explicitMergeReply());for(const row of [preview,plan,plan.job])row.selection={...row.selection,source_policy:selection.source_policy};}
  preview.source_snapshot.selection=preview.selection;plan.source_snapshot=preview.source_snapshot;
  const caps=[...KB_CAPABILITIES,KB_MERGE,KB_MERGE_APPLY,...(options.older?[]:['kb.merge.sources','kb.merge.source.items'])];
  const f=fixture(t,caps,(method,params)=>{
    if(method==='grant.list')return {grants:[MERGE_READ_GRANT],workspace_kb:{grants:granted?[sourceGrant]:[]}};
    if(method==='grant.grant'&&params.target==='workspace_kb'){granted=true;return {target:'workspace_kb',grants:[sourceGrant]};}
    if(method==='grant.revoke'&&params.grant_id===sourceGrant.grant_id){granted=false;return {revoked:true,grant:sourceGrant};}
    if(method==='kb.observe.summary')return {...kbBaseReply(method,params),archived:!!options.consumerArchived,
      merge_source_modes:['current_v1','archived_v1','cross_workspace_v1'],merge_update_modes:['conservative_v1','explicit_v1']};
    if(method==='kb.merge.sources')return {current_workspace_id:MERGE_TARGET_ID,limit:20,sources:[source],next_after:null};
    if(method==='kb.merge.source.items')return {source_workspace_id:source.workspace_id,source_scope_id:source.source_scope_id,
      offset:0,limit:20,total:1,next_offset:null,items:[{id:MERGE_ITEM_ID,title:'Foreign mapping item',revision:1,status:'active'}]};
    if(method==='kb.item.list'&&params.scope==='global')return {scope:'global',offset:0,limit:20,total:1,items:[{id:MERGE_TARGET_ITEM_ID,title:'Global target',revision:7,status:'active'}]};
    const base=kbBaseReply(method,params);if(base!==undefined)return base;
    if(method==='kb.merge.preview')return options.preview?options.preview(structuredClone(preview)):structuredClone(preview);
    if(method==='kb.merge.plan')return structuredClone(plan);
    if(method==='kb.merge.list')return {scope:'workspace',source_scope:'workspace',target_scope:'global',jobs:[structuredClone(plan.job)],total:1};
    if(method==='kb.merge.get')return {scope:'workspace',source_scope:'workspace',target_scope:'global',job:structuredClone(plan.job)};
    if(method==='kb.merge.apply'||method==='kb.merge.cancel') {
      if(options.mutation)return options.mutation(method,params,structuredClone(plan.job));
      const job=structuredClone(plan.job);job.status=method.endsWith('cancel')?'cancelled':'completed';job.revision=3;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job};
    }
    throw Error('Unexpected cross workspace RPC '+method);
  });
  return {f,source,sourceGrant,preview,plan,view:createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}})};
}
async function chooseCrossSource(setup,{grant=true}={}) {
  const {f,view}=setup;assert.equal(await view.load(),true);
  f.node('settings-kb-merge-workspace-read').onclick();await mappingTicks();
  f.node('settings-kb-merge-workspace-choice').value=setup.source.workspace_id;f.node('settings-kb-merge-workspace-select').onclick();
  assert.equal(view.data().merge.foreign.selected.workspace_id,setup.source.workspace_id);
  if(grant){f.node('settings-kb-merge-workspace-grant').onclick();await mappingTicks();assert.equal(view.data().merge.foreign.readGranted,true);}
  if(setup.source.kb_archived){const toggle=f.node('settings-kb-merge-source-enable');toggle.checked=true;toggle.onchange();}
}

test('merge cross UI explicitly selects and grants source then binds every merge RPC to it',async t=>{
  const setup=crossMergeFixture(t);await chooseCrossSource(setup,{grant:false});const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();assert.equal(f.calls.some(c=>c.method==='kb.merge.preview'),false);
  f.node('settings-kb-merge-workspace-grant').onclick();await mappingTicks();
  await previewAndPlanArchived(setup);f.node('settings-kb-merge-apply').onclick();await mappingTicks();
  assert.equal(view.data().merge.job.status,'completed');
  for(const method of ['kb.merge.preview','kb.merge.plan','kb.merge.apply'])assert.equal(f.calls.find(c=>c.method===method).params.source_workspace_id,setup.source.workspace_id);
  assert.equal(f.calls.filter(c=>c.method==='grant.grant').length,1);assert.equal(f.calls.find(c=>c.method==='grant.grant').params.confirm,true);
  assert.equal(descendants(f.node('settings-kb-merge-workspace')).some(n=>n.tagName==='SCRIPT'),false);
});

test('merge cross UI archives only by explicit policy and ignores unrelated consumer archive state',async t=>{
  for(const options of [{archived:true},{consumerArchived:true}]) {
    const setup=crossMergeFixture(t,options);await chooseCrossSource(setup);await previewAndPlanArchived(setup);
    setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();assert.equal(setup.view.data().merge.job.status,'completed');
    assert.equal(setup.f.calls.find(c=>c.method==='kb.merge.plan').params.allow_archived_source,options.archived?true:undefined);
    assert.equal(setup.f.calls.some(c=>['workspace.restore','kb.scope.restore'].includes(c.method)),false);
  }
});

test('merge cross UI source revoke clears private drafts and keeps original source choice',async t=>{
  const setup=crossMergeFixture(t);await chooseCrossSource(setup);await previewAndPlanArchived(setup);const {f,view}=setup;
  assert.equal(view.noteGrantRevoked({target:'workspace_kb',scope:'read',grant_id:setup.sourceGrant.grant_id}),true);
  assert.equal(view.data().merge.foreign.selected.workspace_id,setup.source.workspace_id);assert.equal(view.data().merge.foreign.readGranted,false);
  assert.equal(view.data().merge.preview,null);assert.equal(view.data().merge.job,null);
  f.node('settings-kb-merge-preview').onclick();f.node('settings-kb-merge-apply').onclick();await mappingTicks();
  assert.equal(f.calls.filter(c=>c.method==='kb.merge.preview').length,1);assert.equal(f.calls.some(c=>c.method==='kb.merge.apply'),false);
});

test('merge cross UI step grant denial keeps original job barrier and clears source content',async t=>{
  for(const code of ['kb_source_grant_denied','kb_grant_denied']) {
    const setup=crossMergeFixture(t,{mutation:()=>{throw Object.assign(Error('grant changed'),{data:{code,phase:'step',job_id:MERGE_JOB_ID}});}});
    await chooseCrossSource(setup);await previewAndPlanArchived(setup);setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
    assert.equal(setup.view.data().merge.barrier.jobId,MERGE_JOB_ID,code);
    if(code==='kb_source_grant_denied'){assert.equal(setup.view.data().merge.job,null);assert.equal(setup.view.data().merge.foreign.readGranted,false);}
    setup.f.node('settings-kb-merge-workspace-choice').value='';setup.f.node('settings-kb-merge-workspace-select').onclick();
    assert.equal(setup.view.data().merge.foreign.selected.workspace_id,setup.source.workspace_id);
  }
});

test('merge cross UI reads selected foreign item metadata for explicit existing target mappings',async t=>{
  const setup=crossMergeFixture(t,{explicit:true});await chooseCrossSource(setup);const {f,view}=setup;
  const toggle=f.node('settings-kb-merge-explicit-enable');toggle.checked=true;toggle.onchange();
  f.node('settings-kb-merge-workspace-items').onclick();await mappingTicks();f.node('settings-kb-merge-target-read').onclick();await mappingTicks();
  f.node('settings-kb-merge-source-choice').value=MERGE_ITEM_ID;f.node('settings-kb-merge-target-choice').value=MERGE_TARGET_ITEM_ID;f.node('settings-kb-merge-map-add').onclick();
  assert.equal(view.data().merge.explicitDraft.rows.length,1);await previewAndPlanArchived(setup);
  assert.equal(f.calls.find(c=>c.method==='kb.merge.plan').params.item_mappings[0].target_item_id,MERGE_TARGET_ITEM_ID);
  assert.equal(f.calls.find(c=>c.method==='kb.merge.source.items').params.source_workspace_id,setup.source.workspace_id);
});

test('merge cross UI rejects substituted source identity and old connection without fallback',async t=>{
  const setup=crossMergeFixture(t,{preview:r=>{r.selection.source_policy.workspace_id=MERGE_TARGET_ID;return r;}});
  await chooseCrossSource(setup);setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();assert.equal(setup.view.data().merge.preview,null);
  setup.f.state.connectionEpoch++;setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();assert.equal(setup.f.calls.filter(c=>c.method==='kb.merge.preview').length,1);
  assert.equal(setup.view.data().merge.foreign.selected.workspace_id,setup.source.workspace_id);
  const old=crossMergeFixture(t,{older:true});await old.view.load();old.f.node('settings-kb-merge-workspace-read').onclick();await mappingTicks();assert.equal(old.f.calls.some(c=>c.method==='kb.merge.sources'),false);
});

test('merge cross UI list get and cancel remain bound to selected source and saved policy',async t=>{
  const setup=crossMergeFixture(t,{archived:true});await chooseCrossSource(setup);const {f,view}=setup;
  f.node('settings-kb-merge-refresh').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-jobs')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  f.node('settings-kb-merge-cancel').onclick();await mappingTicks();assert.equal(view.data().merge.job.status,'cancelled');
  for(const method of ['kb.merge.list','kb.merge.get','kb.merge.cancel'])assert.equal(f.calls.find(c=>c.method===method).params.source_workspace_id,setup.source.workspace_id);
});

test('merge cross UI rejects late apply and cancel payloads after source revocation',async t=>{
  for(const method of ['kb.merge.apply','kb.merge.cancel']) {
    let resolve;const setup=crossMergeFixture(t,{mutation:()=>new Promise(r=>resolve=r)});await chooseCrossSource(setup);await previewAndPlanArchived(setup);
    setup.f.node(method.endsWith('apply')?'settings-kb-merge-apply':'settings-kb-merge-cancel').onclick();await mappingTicks();
    setup.view.noteGrantRevoked({target:'workspace_kb',scope:'read',grant_id:setup.sourceGrant.grant_id});
    assert.equal(setup.view.data().merge.barrier.jobId,MERGE_JOB_ID,method);
    const job=structuredClone(setup.plan.job);job.status=method.endsWith('apply')?'completed':'cancelled';job.revision=3;
    resolve({scope:'workspace',source_scope:'workspace',target_scope:'global',job});await mappingTicks();
    assert.equal(setup.view.data().merge.job,null);assert.equal(setup.view.data().merge.foreign.readGranted,false);
    assert.equal(setup.view.data().merge.barrier.jobId,MERGE_JOB_ID);
  }
});
async function chooseArchivedSource(setup) {
  assert.equal(await setup.view.load(),true);
  const toggle=setup.f.node('settings-kb-merge-source-enable');toggle.checked=true;toggle.onchange();
  assert.equal(setup.view.data().merge.sourceEnabled,true);
}
async function previewAndPlanArchived(setup) {
  setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  assert.ok(setup.view.data().merge.preview);
  setup.f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  assert.ok(setup.view.data().merge.job);
}

test('merge archived UI explicitly opts in while ordinary KB writes remain blocked',async t=>{
  const setup=archivedMergeFixture(t);await setup.view.load();const {f,view}=setup;
  assert.equal(view.data().merge.sourceEnabled,false);
  f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  assert.equal(f.calls.some(c=>c.method==='kb.merge.plan'),false);
  await chooseArchivedSource(setup);await previewAndPlanArchived(setup);
  for(const method of ['kb.merge.preview','kb.merge.plan'])assert.equal(f.calls.find(c=>c.method===method).params.allow_archived_source,true);
  assert.equal(f.node('settings-kb-item-create').disabled,true);
  f.node('settings-kb-item-create').onclick();assert.equal(f.calls.some(c=>c.method==='kb.item.create'),false);
  assert.match(f.node('settings-kb-merge-source-state').textContent,/知识库已归档/);
  assert.match(f.node('settings-kb-merge-apply').textContent,/保留来源归档状态/);
  assert.equal(f.node('settings-kb-merge-apply').disabled,false);
  f.node('settings-kb-merge-apply').onclick();await mappingTicks();
  assert.equal(view.data().merge.job.status,'completed');
  assert.deepEqual(f.calls.find(c=>c.method==='kb.merge.apply').params,{job_id:MERGE_JOB_ID,plan_digest:MERGE_PLAN_DIGEST,confirm:true});
  assert.equal(f.calls.some(c=>['grant.grant','kb.scope.restore','workspace.restore'].includes(c.method)),false);
});

test('merge archived UI hides opt in on older Core and clears draft on source choice changes',async t=>{
  const old=archivedMergeFixture(t,{older:true});await old.view.load();
  const toggle=old.f.node('settings-kb-merge-source-enable');toggle.checked=true;toggle.onchange();
  assert.equal(old.view.data().merge.sourceEnabled,false);assert.equal(old.f.node('settings-kb-merge-source').hidden,true);
  const setup=archivedMergeFixture(t);await chooseArchivedSource(setup);await previewAndPlanArchived(setup);
  const source=setup.f.node('settings-kb-merge-source-enable');source.checked=false;source.onchange();
  assert.equal(setup.view.data().merge.preview,null);assert.equal(setup.view.data().merge.job,null);
  assert.equal(setup.f.node('settings-kb-merge-plan').disabled,true);
  assert.equal(setup.f.calls.some(c=>c.method==='kb.merge.cancel'),false);
});

test('merge archived UI rejects substituted source policies in preview plan and job',async t=>{
  for(const kind of ['preview-workspace','preview-state','plan-policy','job-policy']) {
    const setup=archivedMergeFixture(t,{preview:r=>{if(kind==='preview-workspace')r.source_snapshot.workspace_id=MERGE_TARGET_ID;
      if(kind==='preview-state')r.selection.source_policy.kb_archived=false;return r;},plan:r=>{
        if(kind==='plan-policy')r.selection.source_policy.workspace_revision++;
        if(kind==='job-policy')delete r.job.selection.source_policy;return r;}});
    await chooseArchivedSource(setup);setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();
    if(kind.startsWith('preview'))assert.equal(setup.view.data().merge.preview,null,kind);
    else {setup.f.node('settings-kb-merge-plan').onclick();await mappingTicks();assert.equal(setup.view.data().merge.job,null,kind);}
    setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
    assert.equal(setup.f.calls.some(c=>c.method==='kb.merge.apply'),false,kind);
  }
});

test('merge archived UI rejects old connection selection before sending preview or plan',async t=>{
  const setup=archivedMergeFixture(t);await chooseArchivedSource(setup);setup.f.state.connectionEpoch++;
  setup.f.node('settings-kb-merge-preview').onclick();setup.f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  assert.equal(setup.f.calls.some(c=>c.method==='kb.merge.preview'||c.method==='kb.merge.plan'),false);
});

test('merge archived UI can read and cancel a persisted full-workspace job without restoring it',async t=>{
  const setup=archivedMergeFixture(t,{full:true});await setup.view.load();const {f,view}=setup;
  f.node('settings-kb-merge-refresh').onclick();await mappingTicks();
  descendants(f.node('settings-kb-merge-jobs')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  assert.equal(view.data().merge.job.id,MERGE_JOB_ID);
  assert.equal(view.data().merge.sourceEnabled,false);
  assert.match(f.node('settings-kb-merge-source-state').textContent,/工作区已归档/);
  assert.equal(f.node('settings-kb-merge-cancel').disabled,false);
  f.node('settings-kb-merge-cancel').onclick();await mappingTicks();assert.equal(view.data().merge.job.status,'cancelled');
  assert.equal(f.node('settings-kb-item-create').disabled,true);
});

test('merge archived UI keeps uncertain application barrier and rejects policy downgrade in replies',async t=>{
  for(const kind of ['transport','downgrade']) {
    const setup=archivedMergeFixture(t,{mutation:(_method,_params,job)=>{
      if(kind==='transport')throw Error('closed');delete job.selection.source_policy;job.status='completed';job.revision=3;
      return {scope:'workspace',source_scope:'workspace',target_scope:'global',job};}});
    await chooseArchivedSource(setup);await previewAndPlanArchived(setup);
    setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
    assert.equal(setup.view.data().merge.barrier.jobId,MERGE_JOB_ID);
    const toggle=setup.f.node('settings-kb-merge-source-enable');toggle.checked=false;toggle.onchange();
    assert.equal(setup.view.data().merge.sourceEnabled,true);
    setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
    assert.equal(setup.f.calls.filter(c=>c.method==='kb.merge.apply').length,1);
  }
});

test('merge collection UI renders saved differences as literal text and clears them on read revocation',async t=>{
  const setup=explicitMergeFixture(t);const {f,view}=setup;
  const empty=()=>({total:0,counts:{add:0,update:0,unchanged:0,retain:0,conflict:0},limit:20,truncated:false,entries:[]});
  const text='<img src=x onerror=unsafe()> 私有标签';
  const value={excerpt:text,bytes:new TextEncoder().encode(text).length,sha256:'a'.repeat(64),truncated:false};
  const collections={version:1,tags:empty(),related_labels:empty(),evidence:empty(),relations:empty()};
  collections.related_labels={...empty(),total:1,counts:{...empty().counts,add:1},entries:[{source_ref:null,target_ref:null,action:'add',before:null,after:value}]};
  for(const response of [setup.replies.preview,setup.replies.plan,setup.replies.plan.job])response.target_changes[0].collection_changes=structuredClone(collections);
  await chooseExplicitMapping(setup);
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  const host=f.node('settings-kb-merge-target-change-rows');
  assert.match(host.textContent,/关联标签 · 新增 1/);assert.ok(host.textContent.includes(text));
  assert.equal(descendants(host).some(node=>node.tagName==='IMG'||node.tagName==='SCRIPT'),false);
  assert.equal(descendants(host).filter(node=>node.tagName==='DETAILS').length,4);
  const labels=()=>descendants(host).find(node=>node.tagName==='DETAILS'&&node.dataset.collection==='related_labels');
  labels().open=true;
  assert.equal(await view.reconcileGrants(),true);
  assert.equal(labels().open,true,'unchanged authority refresh must preserve the expanded collection');
  labels().open=false;view.render();
  assert.equal(labels().open,false,'an explicit close must survive rendering');
  labels().open=true;
  f.node('settings-kb-merge-plan').onclick();await mappingTicks();
  assert.deepEqual(view.data().merge.job.target_changes[0].collection_changes,collections);
  assert.equal(!!labels().open,false,'a different result starts with closed collection details');
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(f.node('settings-kb-merge-target-changes').hidden,true);
  assert.equal(host.textContent.includes(text),false);
});

test('merge collection UI rejects malformed details before planning or applying',async t=>{
  const setup=explicitMergeFixture(t,{preview:reply=>{const r=structuredClone(reply);r.target_changes[0].collection_changes={version:1};return r;}});
  await chooseExplicitMapping(setup);setup.f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  assert.equal(setup.view.data().merge.preview,null);
  setup.f.node('settings-kb-merge-plan').onclick();setup.f.node('settings-kb-merge-apply').onclick();await mappingTicks();
  assert.equal(setup.f.calls.some(call=>['kb.merge.plan','kb.merge.apply'].includes(call.method)),false);
});

test('merge collection UI reads saved pages only after planning and clears page text on revocation',async t=>{
  const text='<img src=x onerror=unsafe()> 末页';
  const entries=Array.from({length:21},(_,n)=>{const excerpt=n===20?text:'label '+n;return {source_ref:null,target_ref:null,action:'add',before:null,
    after:{excerpt,bytes:new TextEncoder().encode(excerpt).length,sha256:n.toString(16).padStart(64,'0'),truncated:false}};});
  const counts={add:21,update:0,unchanged:0,retain:0,conflict:0};
  let setup;
  setup=explicitMergeFixture(t,{collectionPage:params=>{
    const job=setup.replies.plan.job,row=job.target_changes[0];
    return {version:1,job_id:job.id,plan_digest:job.plan_digest,details_digest:job.collection_details.digest,
      source_workspace_id:MERGE_ITEM_ID,source_scope_id:job.source_scope_id,target_scope_id:job.target_scope_id,
      source_item_id:row.source_item_id,source_revision:row.source_revision,target_item_id:row.target_item_id,
      expected_target_revision:row.expected_target_revision,collection:'related_labels',counts,total:21,
      offset:params.offset,limit:20,next_offset:params.offset===0?20:null,entries:entries.slice(params.offset,params.offset+20)};
  }});
  setup.f.state.capabilities.add('kb.merge.collection.query');
  const empty=()=>({total:0,counts:{add:0,update:0,unchanged:0,retain:0,conflict:0},limit:20,truncated:false,entries:[]});
  const collections={version:1,tags:empty(),related_labels:{total:21,counts,limit:20,truncated:true,entries:entries.slice(0,20)},evidence:empty(),relations:empty()};
  for(const result of [setup.replies.preview,setup.replies.plan,setup.replies.plan.job])result.target_changes[0].collection_changes=structuredClone(collections);
  setup.replies.plan.job.collection_details={version:1,digest:'c'.repeat(64)};
  await chooseExplicitMapping(setup);const {f,view}=setup;
  f.node('settings-kb-merge-preview').onclick();await mappingTicks();
  const host=f.node('settings-kb-merge-target-change-rows');
  const button=kind=>descendants(host).find(node=>node.dataset.mergeCollectionAction===kind);
  assert.equal(button('read'),undefined);assert.match(host.textContent,/生成并保存计划后/);
  f.node('settings-kb-merge-plan').onclick();await mappingTicks();assert.ok(button('read'));
  assert.equal(f.calls.filter(call=>call.method==='kb.merge.collection.query').length,0);
  button('read').dispatch('click');await mappingTicks();assert.equal(button('next').disabled,false);
  button('next').dispatch('click');await mappingTicks();assert.ok(host.textContent.includes(text));
  assert.match(host.textContent,/当前 21–21 项/);assert.equal(button('next').disabled,true);
  assert.equal(descendants(host).some(node=>node.tagName==='IMG'||node.tagName==='SCRIPT'),false);
  assert.deepEqual(f.calls.filter(call=>call.method==='kb.merge.collection.query').map(call=>call.params.offset),[0,20]);
  view.noteGrantRevoked({target:'global',scope:'read',grant_id:MERGE_READ_GRANT.grant_id});
  assert.equal(host.textContent.includes(text),false);assert.equal(button('read'),undefined);
});


test('proposal review pages complete current and candidate text without RPC or editor changes',async t=>{
  const current='CURRENT '+'x'.repeat(3991)+'🙂'+'c'.repeat(7000)+' CURRENT_TAIL';
  const candidate='CANDIDATE '+'y'.repeat(3978)+'🙂'+'z'.repeat(4100)+' <script>candidateTail()</script>';
  const proposal=proposalBase('long-review',{candidate:{body:candidate}});
  const item={id:'item-1',category_id:'cat-1',title:'Old title',body:current,process:'p',structure:'s',relation_summary:'r',
    status:'active',confidence:0.5,revision:2,tags:['Tag One'],related_labels:[]};
  const f=fixture(t,[...KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE],(method,params)=>{
    const base=kbBaseReply(method,params,item);if(base!==undefined)return base;
    if(method==='kb.proposal.list')return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if(method==='kb.proposal.get')return {scope:'workspace',proposal};
    throw Error('unexpected '+method);
  });
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});
  assert.equal(await view.load(),true);await mappingTicks();
  descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  f.node('settings-kb-item-body').value='unrelated unsaved draft';
  const count=f.calls.length,host=f.node('settings-kb-review-diff');
  const box=key=>descendants(host).find(n=>n.dataset.reviewText===key);
  const control=(key,action)=>descendants(box(key)).find(n=>n.dataset.reviewTextAction===action);
  function read(key){
    control(key,'open').onclick();const parts=[];
    for(let n=0;n<10;n++){
      parts.push(descendants(box(key)).find(n=>n.dataset.reviewTextPage===key).textContent);
      if(control(key,'next').disabled)break;control(key,'next').onclick();
    }
    return parts.join('');
  }
  assert.equal(read('body/当前：'),current);assert.equal(read('body/候选：'),candidate);
  assert.equal(f.calls.length,count);assert.equal(f.node('settings-kb-item-body').value,'unrelated unsaved draft');
  view.render();assert.ok(box('body/候选：').textContent.includes('candidateTail()'));
  assert.equal(descendants(host).some(n=>n.tagName==='SCRIPT'),false);
  const old=control('body/候选：','previous');
  f.state.capabilities.delete(KB_REVIEW_READ);view.syncSession(false);view.render();
  assert.equal(view.data().selectedProposal,null);assert.equal(old.onclick(),false);
  assert.equal(f.calls.length,count);assert.equal(host.textContent.includes('candidateTail()'),false);
});

test('proposal collection review exposes complete evidence and relation text on both sides',async t=>{
  const endpoint='00000000-0000-4000-8000-000000000099';
  const evidence={id:'evidence-1',kind:'manual',locator:'locator '+'l'.repeat(1500),excerpt:'old '+'a'.repeat(4500)+' OLD_EVIDENCE_TAIL',captured_at:null};
  const relation={id:'relation-1',from_item_id:'item-1',to_item_id:endpoint,relation_type:'association',direction:'forward',
    process_note:'old process '+'p'.repeat(1500),structure_note:'old structure '+'s'.repeat(4500)+' OLD_RELATION_TAIL',confidence:0.5,evidence_ids:[]};
  const candidateEvidence={...evidence,excerpt:'new '+'b'.repeat(4500)+' <script>NEW_EVIDENCE_TAIL</script>'};
  const candidateRelation={...relation,process_note:'new process '+'q'.repeat(1500),structure_note:'new structure '+'t'.repeat(4500)+' NEW_RELATION_TAIL'};
  const proposal=proposalBase('collection-text',{candidate:{evidence:[candidateEvidence],relations:[candidateRelation],relation_endpoint_revisions:[{item_id:endpoint,revision:1}]}});
  const item={id:'item-1',category_id:'cat-1',title:'Current',body:'body',process:'p',structure:'s',relation_summary:'r',
    status:'active',confidence:0.5,revision:2,tags:[],related_labels:[],evidence:[evidence],relations:[relation]};
  const f=fixture(t,[...KB_CAPABILITIES,KB_REVIEW_READ],(method,params)=>{
    if(method==='kb.item.get')return {scope:'workspace',item};
    const base=kbBaseReply(method,params,item);if(base!==undefined)return base;
    if(method==='kb.proposal.list')return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if(method==='kb.proposal.get')return {scope:'workspace',proposal};
    throw Error('unexpected '+method);
  });
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});assert.equal(await view.load(),true);await mappingTicks();
  descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  const host=f.node('settings-kb-review-diff'),count=f.calls.length;
  assert.doesNotMatch(host.textContent,/候选没有字段/);
  for(const [key,expected] of [['evidence/0/locator',candidateEvidence.locator],['evidence/0/excerpt',candidateEvidence.excerpt],
    ['evidence/1/excerpt',evidence.excerpt],['relation/0/process_note',candidateRelation.process_note],
    ['relation/0/structure_note',candidateRelation.structure_note],['relation/1/structure_note',relation.structure_note]]) {
    const box=()=>descendants(host).find(n=>n.dataset.reviewText===key);
    const button=name=>descendants(box()).find(n=>n.dataset.reviewTextAction===name);
    button('open').onclick();const parts=[];
    for(let n=0;n<10;n++){
      parts.push(descendants(box()).find(n=>n.dataset.reviewTextPage===key).textContent);
      if(button('next').disabled)break;button('next').onclick();
    }
    assert.equal(parts.join(''),expected,key);
  }
  assert.equal(f.calls.length,count);assert.equal(descendants(host).some(n=>n.tagName==='SCRIPT'),false);
  assert.equal(f.node('settings-kb-review-approve').hidden,true);
});

test('proposal relation review blocks truncated comparison until all consistent pages are read',async t=>{
  const relations=Array.from({length:201},(_,i)=>relationRecord('00000000-0000-4000-8000-'+String(i+1).padStart(12,'0'),
    i===0?REL_OTHER:REL_TARGET,i===0?REL_TARGET:REL_OTHER,{process_note:i===200?'TAIL_CURRENT':'p'}));
  const last=relations.at(-1),item=relationItem(REL_TARGET,'Review collection',7,relations.slice(0,200));
  const proposal=proposalBase('full-relations',{target_item_id:REL_TARGET,base_revision:7,candidate:{relations:[{...last,process_note:'TAIL_CANDIDATE'}],relation_endpoint_revisions:[{item_id:REL_OTHER,revision:5}]}});
  const f=fixture(t,[...KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE,'kb.relation.query'],(method,params)=>{
    if(method==='kb.item.get')return {scope:'workspace',item};
    const base=kbBaseReply(method,params,item);if(base!==undefined)return base;
    if(method==='kb.proposal.list')return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
    if(method==='kb.proposal.get')return {scope:'workspace',proposal};
    if(method==='kb.relation.query')return {scope:'workspace',item_id:REL_TARGET,relation_type:null,direction:'all',
      offset:params.offset,limit:params.limit,total:relations.length,relations:relations.slice(params.offset,params.offset+params.limit),snapshot:'stable_snapshot',consistency:'scope_revision'};
    throw Error('unexpected '+method);
  });
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});assert.equal(await view.load(),true);await mappingTicks();
  descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  const host=f.node('settings-kb-review-diff');
  assert.match(host.textContent,/暂不标记新增/);assert.doesNotMatch(host.textContent,/added \d/);
  view.render();assert.equal(f.node('settings-kb-review-approve').disabled,true);assert.equal(f.node('settings-kb-review-reject').disabled,false);
  f.node('settings-kb-review-approve').onclick();await mappingTicks();assert.equal(f.calls.some(c=>c.method==='kb.proposal.approve'),false);
  descendants(host).find(n=>n.dataset.reviewRelationsAction==='read').onclick();await mappingTicks();
  assert.deepEqual(f.calls.filter(c=>c.method==='kb.relation.query').map(c=>c.params.offset),[0,100,200]);
  assert.match(host.textContent,/active 出边 200 条 · candidate 1 条 · added 0 · modified 1 · removed 199/);
  assert.match(host.textContent,/TAIL_CURRENT/);assert.match(host.textContent,/TAIL_CANDIDATE/);
  view.render();assert.equal(f.node('settings-kb-review-approve').disabled,false);
  f.state.capabilities.delete('kb.relation.query');view.render();
  assert.match(host.textContent,/暂不标记新增/);assert.equal(f.node('settings-kb-review-approve').disabled,true);
  assert.equal(f.calls.some(c=>['kb.item.update','kb.relation.create','kb.relation.delete'].includes(c.method)),false);
});

test('proposal relation review keeps approval closed for missing target and absent query capability',async t=>{
  for(const missing of [false,true]){
    const relations=Array.from({length:200},(_,i)=>relationRecord('00000000-0000-4000-8000-'+String(i+1).padStart(12,'0'),REL_TARGET,REL_OTHER));
    const item=relationItem(REL_TARGET,'Unavailable current',7,relations);
    const proposal=proposalBase('unavailable-relations',{target_item_id:REL_TARGET,base_revision:7,candidate:{relations:[],relation_endpoint_revisions:[]}});
    const f=fixture(t,[...KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE],(method,params)=>{
      if(method==='kb.item.get'){if(missing)throw {data:{code:'kb_item_not_found'}};return {scope:'workspace',item};}
      const base=kbBaseReply(method,params,item);if(base!==undefined)return base;
      if(method==='kb.proposal.list')return {scope:'workspace',total:1,offset:0,limit:20,proposals:[proposal]};
      if(method==='kb.proposal.get')return {scope:'workspace',proposal};throw Error('unexpected '+method);
    });
    const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});assert.equal(await view.load(),true);await mappingTicks();
    descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();view.render();
    assert.equal(f.node('settings-kb-review-approve').disabled,true);assert.equal(f.node('settings-kb-review-reject').disabled,false);
    assert.equal(descendants(f.node('settings-kb-review-diff')).find(n=>n.dataset.reviewRelationsAction==='read').disabled,true);
    assert.equal(f.calls.some(c=>c.method==='kb.relation.query'),false);
  }
});

test('proposal relation review uses global authority transport and clears private review on denial',async t=>{
  const relations=Array.from({length:200},(_,i)=>relationRecord('00000000-0000-4000-8000-'+String(i+1).padStart(12,'0'),REL_TARGET,REL_OTHER));
  const item=relationItem(REL_TARGET,'GLOBAL_PRIVATE_TARGET',7,relations);
  const proposal=proposalBase('global-relations',{scope:'global',target_item_id:REL_TARGET,base_revision:7,candidate:{body:'PRIVATE_REVIEW_TEXT',relations:[],relation_endpoint_revisions:[]}});
  const f=fixture(t,[...KB_CAPABILITIES,KB_REVIEW_READ,KB_REVIEW_WRITE,'kb.relation.query'],(method,params)=>{
    if(method==='grant.list')return {grants:[MERGE_READ_GRANT]};
    if(method==='kb.item.get')return {scope:params.scope,item};
    const base=kbBaseReply(method,params,item);if(base!==undefined)return base;
    if(method==='kb.proposal.list')return {scope:params.scope,total:params.scope==='global'?1:0,offset:0,limit:20,proposals:params.scope==='global'?[proposal]:[]};
    if(method==='kb.proposal.get')return {scope:'global',proposal};
    if(method==='kb.relation.query')throw {message:'denied',data:{scope:'global',code:'kb_grant_denied'}};
    throw Error('unexpected '+method);
  });
  const view=createKbView(f.state,{rpc:f.rpc,onStatus:()=>{}});assert.equal(await view.load(),true);await mappingTicks();
  f.node('settings-kb-scope').value='global';f.node('settings-kb-scope').onchange();await mappingTicks();
  descendants(f.node('settings-kb-review-list')).find(n=>n.tagName==='BUTTON').onclick();await mappingTicks();
  assert.match(f.node('settings-kb-review-diff').textContent,/PRIVATE_REVIEW_TEXT/);
  descendants(f.node('settings-kb-review-diff')).find(n=>n.dataset.reviewRelationsAction==='read').onclick();await mappingTicks();
  assert.equal(view.data().selectedProposal,null);assert.equal(f.node('settings-kb-review-diff').textContent,'');
  assert.equal(f.calls.filter(c=>c.method==='kb.relation.query').length,1);
  assert.equal(f.node('settings-kb-review-approve').disabled,true);
});
