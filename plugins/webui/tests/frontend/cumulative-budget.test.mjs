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

test('unknown cost never renders zero, currency labels cannot become markup, and healthy zeros stay hidden',()=>{
  const c={requests:2,max_requests:2,reported_tokens:10,estimated_tokens:90,charged_tokens:100,max_tokens:200,unknown_usage_requests:1,pending_requests:0,cost_status:'unknown',cost_estimates:[{currency:'USD',total:0}]};
  assert.equal(cumulativeView(c).costValue,'未计价');
  assert.equal(cumulativeView(c).requests,'2 / 2');
  assert.equal(cumulativeView(c).tokensValue,'100 / 200');
  assert.match(cumulativeView(c).tokens,/预留估算 90/);
  c.cost_status='estimated';
  assert.equal(cumulativeView(c).costValue,'USD 0.000000');
  c.cost_estimates=[{currency:'<script>',total:10}];
  assert(!cumulativeView(c).costValue.includes('<script>'));
  assert.equal(cumulativeView(c).costValue,'未计价');
  const partial={...c,requests:4,not_sent_requests:1,unpriced_requests:1,observed_wall_ms:269084,
    cost_status:'unknown',cost_estimates:[{currency:'USD',known_subtotal:0,total:null},{currency:'CNY',known_subtotal:0.0000004,total:null}]};
  const view=cumulativeView(partial);
  assert.equal(view.costValue,'USD 0.000000 · CNY 4e-7（部分）');
  assert.match(view.cost,/部分已计价 2\/3.*完整费用未知/);
  assert.equal(view.duration,'4 m 29 s');
  const unpriced=cumulativeView({...partial,unpriced_requests:3,cost_estimates:[]});
  assert.equal(unpriced.costValue,'未计价');
  assert.match(unpriced.costTitle,/已计价 0\/3/);
  const healthy=cumulativeView({requests:28,max_requests:null,pending_requests:0,failed_requests:0,not_sent_requests:0,recorded_retry_requests:0,by_purpose:{main:28},legacy_requests:0,legacy_reported_tokens:0,legacy_unknown_usage_requests:0,reported_tokens:1694288,estimated_tokens:0,charged_tokens:1694288,max_tokens:null,unknown_usage_requests:0,observed_wall_ms:269084,cost_status:'unknown',cost_estimates:[]});
  assert.equal(healthy.requests,'28');
  assert.equal(healthy.tokensValue,'1694288');
  assert.equal(healthy.duration,'4 m 29 s');
  assert.equal(healthy.costValue,'未计价');
  assert.equal(healthy.counts,'');
  assert.equal(healthy.tokens,'');
  assert.equal(healthy.cost,'');
  assert.equal(cumulativeView(null).visible,false);
});
