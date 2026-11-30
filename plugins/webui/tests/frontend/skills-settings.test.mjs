import test from 'node:test';
import assert from 'node:assert/strict';
import {Node,descendants} from './fake-dom.mjs';
import {createState,HARNESS_CAPABILITIES} from '../../static/state.mjs';
import {createHarnessView,fromHarnessResponse,toHarnessSettings,validateHarness}
  from '../../static/views/harness-settings.mjs';

const clone = value => JSON.parse(JSON.stringify(value));
const integer = (min,max) => ({type:'integer',min,max});
function baseResult() {
  return {
    source:'settings', file:'harness-settings.json', version:1, revision:7,
    effective:{
      runtime:{max_steps:40,max_tool_calls:80,max_requests:120,max_turn_seconds:900,
        context_budget_tokens:65536,empty_reply_limit:2,model_retry_limit:3,
        approval_timeout_seconds:600,
        compaction:{enabled:true,l1_enabled:true,l2_enabled:true,l1_keep_recent_messages:10,
          l1_min_result_bytes:4096,l1_preview_bytes:1024,l1_head_ratio_pct:70,
          l1_max_transforms:20,l1_min_savings_bytes:512},
        skills:{extra_dirs:{team:'/srv/team-skills'},disabled:['user:old']}},
      prompts:{global:null,workspace:'Workspace instructions'},
      tools:{executors:{runner:{program:'/usr/bin/runner',env_allowlist:['HOME']}},
        timeout_ms:20000,preview_bytes:4096,max_output_bytes:65536,max_file_bytes:1048576},
    },
    editable:['runtime','prompts','tools'],
    apply:{runtime:'next_step',prompts:'next_step',tools:'restart_required'},
    restart_required:['tools'], read_only:{data_dir:'/var/lib/pa',workspace_dir:'/srv/ws',max_clients:4,ingress:{name:'loopback'}},
    warnings:[],
    defaults:{runtime:{max_steps:32,max_tool_calls:64,max_requests:96,max_turn_seconds:1800,
      context_budget_tokens:32768,empty_reply_limit:3,model_retry_limit:2,
      approval_timeout_seconds:86400,compaction:{enabled:false,l1_enabled:true,l2_enabled:true,
        l1_keep_recent_messages:8,l1_min_result_bytes:2048,l1_preview_bytes:2048,
        l1_head_ratio_pct:75,l1_max_transforms:64,l1_min_savings_bytes:1024}},
      prompts:{global:null,workspace:null},
      tools:{executors:{},timeout_ms:30000,preview_bytes:16384,max_output_bytes:1048576,max_file_bytes:8388608}},
    schema:{version:1,fields:{
      'runtime.max_steps':integer(1,10000),'runtime.max_tool_calls':integer(1,100000),
      'runtime.max_requests':integer(1,100000),'runtime.max_turn_seconds':integer(1,604800),
      'runtime.context_budget_tokens':integer(1,16777216),'runtime.empty_reply_limit':integer(1,100),
      'runtime.model_retry_limit':integer(0,10),'runtime.approval_timeout_seconds':integer(1,2592000),
      'runtime.compaction.l2_enabled':{type:'boolean'},
      'runtime.compaction.l1_keep_recent_messages':integer(2,64),
      'runtime.compaction.l1_min_result_bytes':integer(512,16777216),
      'runtime.compaction.l1_preview_bytes':integer(256,65536),
      'runtime.compaction.l1_head_ratio_pct':integer(50,90),
      'runtime.compaction.l1_max_transforms':integer(1,64),
      'runtime.compaction.l1_min_savings_bytes':integer(1,1048576),
      'runtime.skills.extra_dirs':{type:'object',max_items:8},
      'runtime.skills.disabled':{type:'array'},
      'prompts.global':{type:['string','null'],max_bytes:131072,nullable:true},
      'prompts.workspace':{type:['string','null'],max_bytes:131072,nullable:true},
      'tools.timeout_ms':integer(1,300000),'tools.preview_bytes':integer(1,16777216),
      'tools.max_output_bytes':integer(1,16777216),'tools.max_file_bytes':integer(1,67108864),
      'tools.executors':{type:'object',max_entries:64},
      'tools.executors.*.env_allowlist':{type:'array',max_items:64},
    }},
  };
}
function fixture(t, result = baseResult(), handler = null) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      Object.assign(created,{value:'',disabled:false,hidden:false,checked:false,open:false});
      nodes.set(id,created);
    }
    return nodes.get(id);
  };
  const original = Object.getOwnPropertyDescriptor(globalThis,'document');
  Object.defineProperty(globalThis,'document',{configurable:true,value:{
    createElement:tag => new Node(tag), createElementNS:(_ns,tag) => new Node(tag),
    createTextNode:value => new Node('#text',String(value)), getElementById:id => node(id),
  }});
  t.after(() => { if (original) Object.defineProperty(globalThis,'document',original); else delete globalThis.document; });
  const state = createState(); state.authenticated = true; state.capabilities = new Set(HARNESS_CAPABILITIES);
  const calls = [], errors = [];
  const rpc = {async call(method, params) {
    calls.push({method, params});
    if (handler) return handler(method, params);
    if (method === 'harness.settings.get') return clone(result);
    if (method === 'harness.settings.save') {
      const next = clone(result); next.effective = clone(params.settings); next.revision = result.revision + 1;
      return next;
    }
    if (method === 'harness.settings.reset') return clone(result);
    throw new Error('unexpected ' + method);
  }};
  const view = createHarnessView(state,{rpc,onError(error){errors.push(error);},
    onStatus(text,kind){node('settings-status').textContent = text; node('settings-status').className = 'status ' + (kind ?? '');},
    onDirty(){}, onBusyChange(){}});
  return {state,view,calls,errors,node,nodes};
}

test('skills projection edits extra dirs and disabled only when both schema and effective fields exist', () => {
  const result = baseResult();
  const draft = fromHarnessResponse(clone(result));
  assert.equal(draft.runtime.skills.supported, true);
  assert.equal(draft.runtime.skills.extra.length, 1);
  assert.equal(draft.runtime.skills.extra[0].alias, 'team');
  assert.equal(draft.runtime.skills.extra[0].path, '/srv/team-skills');
  assert.equal(draft.runtime.skills.disabledText, 'user:old');
  assert.deepEqual(validateHarness(draft,{schema:result.schema}),[]);
  let payload = toHarnessSettings(draft).runtime.skills;
  assert.deepEqual(payload,{extra_dirs:{team:'/srv/team-skills'},disabled:['user:old']});
  draft.runtime.skills.extra.push({key:'x',alias:'tools',path:'/srv/tools'});
  draft.runtime.skills.disabledText = 'user:old\nproject:legacy\nextra.team:beta';
  payload = toHarnessSettings(draft).runtime.skills;
  assert.deepEqual(payload.extra_dirs,{team:'/srv/team-skills',tools:'/srv/tools'});
  assert.deepEqual(payload.disabled,['user:old','project:legacy','extra.team:beta']);
});

test('skills validation rejects count, aliases, paths and non-source-qualified disabled ids', () => {
  const result = baseResult();
  const draft = fromHarnessResponse(clone(result));
  for (let i = 0; i < 8; i++) draft.runtime.skills.extra.push({key:'x'+i,alias:'a'+i,path:'/srv/a'+i});
  let errors = validateHarness(draft,{schema:result.schema}).join(' ');
  assert.match(errors,/不能超过 8 项/);
  draft.runtime.skills.extra = [
    {key:'a',alias:'bad alias',path:'relative/path'},
    {key:'b',alias:'ok',path:'/ok'},
    {key:'c',alias:'ok',path:'/duplicate'},
  ];
  draft.runtime.skills.disabledText = 'bare-name\nuser:ok\nuser:ok';
  errors = validateHarness(draft,{schema:result.schema}).join(' ');
  assert.match(errors,/alias/);
  assert.match(errors,/绝对路径/);
  assert.match(errors,/重复/);
  assert.match(errors,/带来源的标识/);
});

test('skills are never injected when effective or schema is missing, and raw fields are preserved', () => {
  const missing = baseResult();
  delete missing.effective.runtime.skills;
  const noEffective = fromHarnessResponse(missing);
  assert.equal(noEffective.runtime.skills.supported, false);
  assert.equal(Object.hasOwn(toHarnessSettings(noEffective).runtime,'skills'),false);
  assert.deepEqual(validateHarness(noEffective,{schema:missing.schema}),[]);

  const noSchema = baseResult();
  delete noSchema.schema.fields['runtime.skills.extra_dirs'];
  delete noSchema.schema.fields['runtime.skills.disabled'];
  const unsupported = fromHarnessResponse(noSchema);
  assert.equal(unsupported.runtime.skills.supported, false);
  assert.deepEqual(toHarnessSettings(unsupported).runtime.skills,
    {extra_dirs:{team:'/srv/team-skills'},disabled:['user:old']});
  assert.deepEqual(validateHarness(unsupported,{schema:noSchema.schema}),[]);

  const noEffectiveSchema = baseResult();
  delete noEffectiveSchema.effective.runtime.skills;
  delete noEffectiveSchema.schema.fields['runtime.skills.extra_dirs'];
  delete noEffectiveSchema.schema.fields['runtime.skills.disabled'];
  const absent = fromHarnessResponse(noEffectiveSchema);
  assert.equal(Object.hasOwn(toHarnessSettings(absent).runtime,'skills'),false);
});

test('workspace saves omit undeclared runtime settings but preserve other unedited fields', () => {
  const result = baseResult();
  result.effective.runtime.future_field = {keep:true};
  result.effective.runtime.compaction.future_compaction = 42;
  result.effective.runtime.skills.future_skills = ['keep'];
  result.effective.prompts.future_prompt = 'keep';
  result.effective.tools.future_tool = 'keep';
  result.effective.tools.executors.runner.future_executor = 'keep';
  const draft = fromHarnessResponse(clone(result));
  const settings = toHarnessSettings(draft);
  assert.equal(Object.hasOwn(settings.runtime, 'future_field'), false);
  assert.equal(settings.runtime.compaction.future_compaction,42);
  assert.deepEqual(settings.runtime.skills.future_skills,['keep']);
  assert.equal(settings.prompts.future_prompt,'keep');
  assert.equal(settings.tools.future_tool,'keep');
  assert.equal(settings.tools.executors.runner.future_executor,'keep');
});

test('harness view renders skills controls, edits dirty draft and saves full payload', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.toggleRuntimeEditing();
  assert.equal(f.node('settings-skills-fields').hidden, false);
  assert.equal(f.node('settings-skills-disabled').value, 'user:old');
  assert.match(f.node('settings-skills-note').textContent, /技能来源和停用列表/);
  const extra = descendants(f.node('settings-skills-extra-list')).filter(node => node.tagName === 'INPUT');
  assert.equal(extra.length, 2);
  assert.equal(extra[0].value, 'team');
  assert.equal(extra[1].value, '/srv/team-skills');
  extra[1].value = '/srv/renamed';
  extra[1].oninput();
  f.node('settings-skills-disabled').value = 'user:old\nproject:legacy';
  f.node('settings-skills-disabled').oninput();
  assert.equal(f.view.isDirty(), true);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'harness.settings.save');
  assert.deepEqual(save.params.settings.runtime.skills,
    {extra_dirs:{team:'/srv/renamed'},disabled:['user:old','project:legacy']});
  assert.equal(save.params.settings.runtime.future_field, undefined);
  assert.equal(f.node('settings-skills-fields').hidden, false);
});


test('skills diagnostics use only the settings draft and explicit workspace, and clear on teardown', async t => {
  const f = fixture(t);
  f.state.workspaceId = 'workspace-1';
  await f.view.load();
  f.view.toggleRuntimeEditing();
  const scope = f.node('settings-skills-diagnostic-scope');
  const list = f.node('settings-skills-diagnostics');
  const text = () => descendants(list).map(node => node.textContent).join(' ');
  assert.match(scope.textContent, /workspace-1.*未保存修改/);
  assert.match(text(), /附加来源：1 项；停用条目：1 项/);
  const disabled = f.node('settings-skills-disabled');
  disabled.value = 'extra.missing:one\nbare-name';
  disabled.oninput();
  assert.match(text(), /未配置的附加来源 extra.missing/);
  assert.match(text(), /须使用带来源的标识/);
  assert.deepEqual(f.calls.map(call => call.method), ['harness.settings.get']);
  f.view.clear();
  assert.equal(scope.textContent, '');
  assert.equal(list.children.length, 0);
});

test('skills extra rows can be added, edited and removed without touching disabled list', async t => {
  const f = fixture(t);
  await f.view.load();
  f.view.toggleRuntimeEditing();
  f.node('settings-add-skill-extra').onclick();
  assert.equal(f.view.draft().runtime.skills.extra.length, 2);
  const cards = descendants(f.node('settings-skills-extra-list')).filter(node => node.tagName === 'ARTICLE');
  assert.equal(cards.length, 2);
  const inputs = descendants(cards[1]).filter(node => node.tagName === 'INPUT');
  assert.equal(inputs.length, 2);
  inputs[0].value = 'tools';
  inputs[0].oninput();
  inputs[1].value = '/srv/tools';
  inputs[1].oninput();
  const remove = descendants(cards[1]).find(node => node.tagName === 'BUTTON' && node.textContent.includes('删除目录'));
  assert.ok(remove);
  assert.equal(f.view.draft().runtime.skills.disabledText, 'user:old');
  remove.onclick();
  assert.equal(f.view.draft().runtime.skills.extra.length, 1);
  assert.equal(f.view.draft().runtime.skills.extra[0].alias, 'team');
});

test('harness view does not inject skills when only schema is present', async t => {
  const result = baseResult();
  delete result.effective.runtime.skills;
  const f = fixture(t,result);
  await f.view.load();
  assert.equal(f.node('settings-skills-fields').hidden, true);
  assert.match(f.node('settings-skills-note').textContent, /技能设置不完整/);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'harness.settings.save');
  assert.equal(Object.hasOwn(save.params.settings.runtime,'skills'),false);
});

test('harness view hides skills for old Core and leaves raw object untouched on save', async t => {
  const result = baseResult();
  delete result.schema.fields['runtime.skills.extra_dirs'];
  delete result.schema.fields['runtime.skills.disabled'];
  const f = fixture(t,result);
  await f.view.load();
  assert.equal(f.node('settings-skills-fields').hidden, true);
  assert.match(f.node('settings-skills-note').textContent, /未声明附加目录和停用列表/);
  await f.view.save();
  const save = f.calls.find(call => call.method === 'harness.settings.save');
  assert.deepEqual(save.params.settings.runtime.skills,
    {extra_dirs:{team:'/srv/team-skills'},disabled:['user:old']});
});
