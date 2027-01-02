import test from 'node:test';
import assert from 'node:assert/strict';
import {createComposerPickers} from '../../static/composer-pickers.mjs';
import {quotaSummary} from '../../static/subscription-quota.mjs';
import {createState} from '../../static/state.mjs';
import {Node} from './fake-dom.mjs';

const settle = () => new Promise(resolve => setImmediate(resolve));
const week = remaining_percent => ({period:'week', remaining_percent});
const monthly = {period:'month', remaining_percent:64};
const code = {period:'code_month', remaining_percent:12};
const hours = {period:'five_hour', remaining_percent:0};

test('one weekly value stays visible when a short limit is exhausted, Kimi keeps both month pools distinct', () => {
  const summary = (...rows) => quotaSummary('kimi-code', rows, 100);
  assert.deepEqual(summary(hours, week(76), monthly), {text:'周余 76%', exhausted:true, modelSpecific:false});
  assert.equal(summary(code, monthly).text, '月余 64%');
  assert.equal(summary(code).text, 'Code 月余 12%');
  assert.equal(summary(hours).text, '额度 —');
  assert.equal(quotaSummary('minimax-m-plan', [monthly], 100).text, '额度 —');
  const specific = {...week(21), model_specific:true};
  assert.deepEqual(summary(week(90), specific), {text:'周余 21%', exhausted:false, modelSpecific:true});
  assert.equal(summary({...week(58), reset_at_ms:100}).text, '额度 —');
  assert.equal(summary({...week(0), reset_at_ms:90}).exhausted, false);
  assert.equal(summary({...week(45), reset_at_ms:null}).text, '周余 45%');
  assert.equal(summary(week(null)).text, '额度 —');
  assert.equal(summary(week(0.03)).text, '周余 <1%');
  assert.equal(summary(week(0)).text, '周余 0%');
  assert.deepEqual(summary({...week(0), approximate:true}), {text:'周余 ≈0%', exhausted:false, modelSpecific:false});
  assert.equal(summary({period:'week',unlimited:true}).text, '周余 不限');
});

function fixture(t, kind='openai-oauth') {
  const doc = new Node('document');
  const nodes = {};
  doc.createElement = tag => new Node(tag);
  doc.getElementById = id => id.startsWith('composer-quota-') ? nodes[id.slice('composer-quota-'.length)] : null;
  for (const name of ['control','trigger','popover','refresh','rows','plan','owner','updated','note']) {
    nodes[name] = new Node(name === 'trigger' || name === 'refresh' ? 'button' : 'div');
  }
  const {control, trigger, popover, plan, owner, rows, updated, note, refresh} = nodes;
  control.hidden = popover.hidden = true;
  control.append(trigger, popover);
  popover.append(plan, owner, refresh, rows, note, updated);
  const selection = {provider_id:'saved',model_id:'flash'};
  const state = Object.assign(createState(), {
    authenticated:true, session:{id:'one'}, capabilities:new Set(['provider.quota']),
    data:{metadata:{selection}}, workspaceId:'workspace1',
    catalog:{providers:{
      saved:{name:'我的套餐', quota_kind:kind, models:{flash:{label:'Flash'}, second:{}}},
      direct:{name:'普通 API', models:{flash:{}}},
    }},
  });
  const requests = [];
  const request = (method, params) => new Promise((resolve, reject) => {
    requests.push({method, params, reject, respond: (windows, extra={}) => resolve({
      provider_id:params.provider_id, model_id:params.model_id, windows, ...extra,
    })});
  });
  const pickers = createComposerPickers(doc, {state, rpc:{host:request, call:request}});
  t.after(() => pickers.quota.clear());
  return {...nodes, state, requests, selection, pickers, doc, sync:pickers.sync};
}

test('the picker queries only supported saved models, never by model name, and uses workbench routing for SSH', async t => {
  const f = fixture(t, 'minimax-m-plan');
  f.selection.provider_id = 'direct';
  f.sync();
  assert.equal(f.control.hidden,true);
  f.selection.provider_id = 'saved';
  f.state.capabilities.clear();
  f.sync();
  assert.equal(f.requests.length,0);
  f.state.workbench = true;
  f.state.hostCapabilities.add('workbench.provider.quota');
  f.sync();
  assert.equal(f.requests[0].method, 'workbench.provider.quota');
  assert.deepEqual(f.requests[0].params, {provider_id:'saved',model_id:'flash'});
  assert.equal(f.trigger.textContent,'额度 —');
  f.requests[0].respond([week(46)]);
  await settle();
  assert.equal(f.trigger.textContent,'周余 46%');
  f.selection.model_id = 'second';
  f.sync();
  assert.equal(f.trigger.textContent,'额度 —');
  f.requests[1].respond([], {error:'unsupported'});
  await settle();
  assert.equal(f.control.hidden,true);
});

test('catalog saves, model changes, logout and account switches discard old replies', async t => {
  const f = fixture(t);
  f.sync();
  f.state.catalog = structuredClone(f.state.catalog);
  f.sync();
  f.pickers.quota.accountChanged();
  f.requests[2].respond([week(35)]);
  f.requests[1].respond([week(55)]);
  f.requests[0].respond([week(77)]);
  await settle();
  assert.equal(f.trigger.textContent,'周余 35%');
  f.trigger.click();
  f.refresh.click();
  f.requests[3].respond([week(80)]);
  f.state.modelOptimistic = {selection:{provider_id:'direct',model_id:'flash'}};
  f.sync();
  await settle();
  assert.equal(f.control.hidden,true);
  assert.equal(f.popover.hidden,true);
  f.state.modelOptimistic = null;
  f.sync();
  f.state.authenticated = false;
  f.sync();
  f.requests[4].respond([week(10)]);
  await settle();
  assert.equal(f.control.hidden,true);
  assert.equal(f.rows.textContent,'');
});

test('the detail presents remaining windows and reset times, warns on stale data and supports keyboard dismissal', async t => {
  const f = fixture(t, 'kimi-code');
  f.sync();
  f.trigger.click();
  const reset = new Date(2037, 5, 3, 14, 5).getTime();
  f.requests[0].respond([{...monthly, reset_at_ms:reset}, code, hours],
    {credits:6, updated_at_ms:Date.now(), stale:true, error:'timeout'});
  await settle();
  assert.equal(f.trigger.textContent,'月余 64%');
  assert.equal(f.trigger.dataset.exhausted,'true');
  assert.equal(f.trigger.dataset.stale,'true');
  assert.match(f.rows.textContent, /会员月总额64%06-03 14:05 重置Code 月额12%5 小时额度0% · 已用尽可用积分6/);
  assert.match(f.note.textContent,/超时/);
  assert.match(f.updated.textContent,/上次成功/);
  assert.equal(f.owner.textContent,'我的套餐 · Flash');
  f.doc.dispatch('click',{target:f.refresh});
  assert.equal(f.popover.hidden,false);
  f.doc.dispatch('keydown',{key:'Escape'});
  assert.equal(f.popover.hidden,true);
  assert.equal(f.trigger.focused,true);
  f.trigger.click();
  f.doc.dispatch('click',{target:f.doc});
  assert.equal(f.popover.hidden,true);
});

test('queries only on visibility, run completion or refresh, never on streaming renders', async t => {
  const f = fixture(t);
  f.doc.hidden = true;
  f.sync();
  assert.equal(f.requests.length,0);
  f.doc.hidden = false;
  f.sync();
  assert.equal(f.requests[0].method,'provider.quota');
  f.requests[0].respond([week(82)]);
  await settle();
  f.state.data.active_run_id = 'run';
  for (let n = 0; n < 200; n++) f.sync();
  assert.equal(f.requests.length,1);
  f.state.data.active_run_id = null;
  f.sync();
  f.sync();
  f.trigger.click();
  f.refresh.click();
  assert.equal(f.requests.length,2);
  f.requests[1].respond([week(78)], {updated_at_ms:Date.now()});
  await settle();
  f.refresh.click();
  assert.deepEqual(f.requests[2].params,{provider_id:'saved',model_id:'flash',refresh:true});
  f.requests[2].reject(Object.assign(new Error('private upstream body'), {code:'network_unreachable'}));
  await settle();
  assert.equal(f.trigger.textContent,'周余 78%');
  assert.equal(f.trigger.dataset.stale,'true');
  assert.doesNotMatch(f.popover.textContent,/private/);
  assert.deepEqual([...f.state.busy],[]);
  f.refresh.click();
  f.requests[3].respond([], {error:'rate_limited',retry_at_ms:Date.now()+30000});
  await settle();
  assert.equal(f.refresh.disabled,true);
  assert.match(f.note.textContent,/频繁/);
  assert.equal(f.trigger.dataset.exhausted,'false');
  f.refresh.click();
  assert.equal(f.requests.length,4);
});

test('a rejected selection cannot retain the previous account’s balance', async t => {
  const f = fixture(t);
  f.sync();
  f.requests[0].respond([week(76)], {updated_at_ms:Date.now()});
  await settle();
  f.trigger.click();
  f.refresh.click();
  f.requests[1].reject({code:-32020});
  await settle();
  assert.equal(f.trigger.textContent,'额度 —');
  assert.doesNotMatch(f.popover.textContent,/76%/);
  f.refresh.click();
  f.requests[2].reject({code:-32602});
  await settle();
  assert.equal(f.control.hidden,true);
  assert.equal(f.popover.hidden,true);
});

test('reset and retry deadlines expire locally without a polling loop', async t => {
  const now = new Date(2027, 0, 12, 4).getTime();
  t.mock.timers.enable({apis:['setTimeout','Date'], now});
  const f = fixture(t);
  f.sync();
  f.requests[0].respond([{...week(0), reset_at_ms:now + 2000}],
    {updated_at_ms:now - 10000, stale:true, error:'rate_limited', retry_at_ms:now + 3000});
  await settle();
  assert.equal(f.trigger.textContent,'周余 0%');
  t.mock.timers.tick(2000);
  assert.equal(f.trigger.textContent,'额度 —');
  assert.equal(f.trigger.dataset.exhausted,'false');
  f.trigger.click();
  assert.match(f.rows.textContent,/已到重置时间/);
  assert.match(f.note.textContent,/04:00:03 后可重试/);
  assert.equal(f.refresh.disabled,true);
  t.mock.timers.tick(1000);
  assert.equal(f.refresh.disabled,false);
  assert.equal(f.requests.length,1);
  f.refresh.click();
  f.requests[1].respond([], {error:'unauthorized'});
  await settle();
  assert.equal(f.control.hidden,false);
  assert.match(f.note.textContent,/当前账号/);
  assert.equal(f.refresh.disabled,false);
});
