import test from 'node:test';
import assert from 'node:assert/strict';
import {fromHarnessResponse,toHarnessSettings,validateHarness} from '../../static/views/harness-settings.mjs';
import {cumulativeView} from '../../static/views/usage.mjs';

const response = {effective:{runtime:{cumulative:{max_requests:2,max_tokens:null,prices:[]}}},schema:{fields:{
  'runtime.cumulative.max_requests':{min:1,max:1000000000},
  'runtime.cumulative.max_tokens':{min:1,max:1000000000000},
  'runtime.cumulative.prices':{max_items:64},
}}};

test('budget drafts round trip nullable caps and frozen-price configuration',()=>{
  const draft=fromHarnessResponse(response);
  assert.equal(draft.runtime.cumulative.supported,true);
  assert.equal(draft.runtime.cumulative.max_tokens,'');
  assert.deepEqual(toHarnessSettings(draft).runtime.cumulative,response.effective.runtime.cumulative);
  draft.runtime.cumulative.max_requests='';
  assert.equal(toHarnessSettings(draft).runtime.cumulative.max_requests,null);
});

test('older Core never receives an invented cumulative configuration',()=>{
  const draft=fromHarnessResponse({effective:{runtime:{}}});
  assert.equal(draft.runtime.cumulative.supported,false);
  assert.equal(Object.hasOwn(toHarnessSettings(draft).runtime,'cumulative'),false);
});

test('invalid budget draft cannot be submitted as zero or malformed prices',()=>{
  const draft=fromHarnessResponse(response);
  draft.runtime.cumulative.max_requests='0';
  draft.runtime.cumulative.pricesText='broken';
  const errors=validateHarness(draft,{schema:response.schema});
  assert(errors.some(e=>e.includes('累计请求上限')));
  assert(errors.some(e=>e.includes('模型价格 JSON')));
});

test('unknown cost never renders zero and currency labels cannot become markup',()=>{
  const c={requests:2,max_requests:2,reported_tokens:10,estimated_tokens:90,charged_tokens:100,max_tokens:200,unknown_usage_requests:1,pending_requests:0,cost_status:'unknown',cost_estimates:[{currency:'USD',total:0}]};
  assert.match(cumulativeView(c).cost,/费用未知/);
  assert.match(cumulativeView(c).tokens,/预留\/估算 90/);
  c.cost_status='estimated';
  assert.match(cumulativeView(c).cost,/USD 0.000000/);
  c.cost_estimates=[{currency:'<script>',total:10}];
  assert(!cumulativeView(c).cost.includes('<script>'));
  assert.equal(cumulativeView(null).visible,false);
});
