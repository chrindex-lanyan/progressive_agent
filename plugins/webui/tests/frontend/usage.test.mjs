import test from 'node:test';
import assert from 'node:assert/strict';
import {createState,selectSession,TRANSCRIPT_WINDOW} from '../../static/state.mjs';
import {createUsageView,usageWarning,tokenText,estimatedInputText,budgetSourceText,contextWindowSourceText,compactionView,sessionPulseView, compactTokens} from '../../static/views/usage.mjs';
import {readFileSync} from 'node:fs';
import {Node,doc} from './fake-dom.mjs';

const clone = value => JSON.parse(JSON.stringify(value));
function fixture(t, {usage, data = true, session = true} = {}) {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) {
      const created = new Node('div');
      created.style = {setProperty(key, value) { this[key] = value; }};
      created.hidden = false;
      created.textContent = '';
      nodes.set(id, created);
    }
    return nodes.get(id);
  };
  const originalDocument = Object.getOwnPropertyDescriptor(globalThis, 'document');
  Object.defineProperty(globalThis, 'document', {configurable: true, value: {...doc, getElementById: node}});
  t.after(() => {
    if (originalDocument) Object.defineProperty(globalThis, 'document', originalDocument);
    else delete globalThis.document;
  });
  const state = createState();
  state.authenticated = true;
  if (session) selectSession(state, {id: 'a'});
  state.data = data ? {usage} : null;
  const view = createUsageView(state);
  view.render();
  return {state, view, node, nodes};
}
const fullUsage = {
  requests: 3, missing_usage: 1,
  totals: {prompt_tokens: 100, completion_tokens: 40, total_tokens: 140,
    cached_tokens: 30, reasoning_tokens: 7, cache_hit_tokens: null},
  budget: {context_budget_tokens: 800, context_window: 800, last_prompt_tokens: 700,
    remaining_context_tokens: 100, source: 'declared', context_budget_source: 'operator_cap',
    configured_context_budget_tokens: 1000},
  last: {seq: '9', step_id: 'step-1', estimated_input_tokens: 321,
    usage: {prompt_tokens: 700, completion_tokens: 40, total_tokens: 740}},
  steps: [],
};
test('inspection advisory uses frozen byte counts and clears on session changes', t => {
  const usage = clone(fullUsage);
  usage.steps = [{purpose:'main',inspection_candidate:{version:1,reason:'canonical_reasoning_bytes_threshold',reasoning_bytes:9000,threshold_bytes:1024,advisory_only:true}}];
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-inspection').hidden, false);
  assert.match(f.node('usage-inspection').textContent, /9,000 \/ 1,024 B/);
  f.state.data = null;
  f.view.render();
  assert.equal(f.node('usage-inspection').hidden, true);
  assert.equal(f.node('usage-inspection').textContent, '');
  usage.steps[0].inspection_candidate.reasoning_bytes = '<img>';
  f.state.data = {usage};
  f.view.render();
  assert.equal(f.node('usage-inspection').hidden, true);
});

test('token and estimate formatting never fakes zero for unavailable values', () => {
  assert.equal(tokenText(null), '不可得');
  assert.equal(tokenText(undefined), '不可得');
  assert.equal(tokenText('7'), '不可得');
  assert.equal(tokenText(0), '0');
  assert.equal(tokenText(7), '7');
  assert.equal(estimatedInputText(null), '不可得');
  assert.equal(estimatedInputText(321), '321');
  assert.equal(estimatedInputText(0), '0');
  assert.equal(budgetSourceText('model_window'), '跟随模型');
  assert.equal(budgetSourceText('operator_cap'), '人工上限');
  assert.equal(budgetSourceText('unavailable'), '不可用');
  assert.equal(budgetSourceText('declared'), '不可用');
  assert.equal(contextWindowSourceText('declared'), '模型声明');
  assert.equal(contextWindowSourceText('default_fallback'), '通用回退（非模型声明）');
  assert.equal(contextWindowSourceText('legacy_harness_budget'), '人工上限');
});
test('full usage renders actual, estimated, budget and aggregate values', t => {
  const f = fixture(t, {usage: clone(fullUsage)});
  assert.equal(f.node('usage-empty').hidden, true);
  assert.equal(f.node('usage-body').hidden, false);
  assert.equal(f.node('usage-last-input').textContent, '700');
  assert.equal(f.node('usage-estimated-input').textContent, '321');
  assert.equal(f.node('usage-remaining').textContent, '100');
  assert.equal(f.node('usage-budget').textContent, '800');
  assert.equal(f.node('usage-window').textContent, '800');
  assert.equal(f.node('usage-prompt-total').textContent, '100');
  assert.equal(f.node('usage-completion-total').textContent, '40');
  assert.equal(f.node('usage-total').textContent, '140');
  assert.equal(f.node('usage-cached').textContent, '30');
  assert.equal(f.node('usage-cache-hit').textContent, '不可得');
  assert.equal(f.node('usage-reasoning').textContent, '7');
  assert.match(f.node('usage-requests').textContent, /3/);
  assert.match(f.node('usage-missing').textContent, /1/);
  assert.match(f.node('usage-source').textContent, /人工上限 1,000/);
  assert.match(f.node('usage-source').textContent, /窗口 模型声明/);
  assert.doesNotMatch(f.node('usage-source').textContent, /declared|operator_cap|model_window/);
  assert.equal(f.node('usage-warning').hidden, true);
  assert.equal(usageWarning(clone(fullUsage)), null);
});
test('null estimated input is shown as unavailable, not zero', t => {
  const usage = clone(fullUsage);
  usage.last.estimated_input_tokens = null;
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-estimated-input').textContent, '不可得');
  assert.equal(f.node('usage-last-input').textContent, '700');
  delete usage.last.estimated_input_tokens;
  f.state.data.usage = usage;
  f.view.render();
  assert.equal(f.node('usage-estimated-input').textContent, '不可得');
});
test('missing usage data shows an empty state without extra values', t => {
  for (const options of [{usage: undefined}, {usage: null}, {usage: undefined, data: false}, {session: false, data: false}]) {
    const f = fixture(t, options);
    assert.equal(f.node('usage-empty').hidden, false);
    assert.equal(f.node('usage-body').hidden, true);
    assert.equal(f.node('usage-details').hidden, true);
    assert.equal(f.node('usage-compaction-history').hidden, true);
    assert.equal(f.node('usage-warning').hidden, true);
  }
});
test('null usage totals and unavailable budget use 不可得 rather than 0', t => {
  const usage = {
    requests: 2, missing_usage: 2, totals: null,
    budget: {context_budget_tokens: 800, context_window: null, last_prompt_tokens: null,
      remaining_context_tokens: null, source: 'unavailable'},
    last: null, steps: [],
  };
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-last-input').textContent, '不可得');
  assert.equal(f.node('usage-estimated-input').textContent, '不可得');
  assert.equal(f.node('usage-remaining').textContent, '不可得');
  assert.equal(f.node('usage-window').textContent, '不可得');
  for (const id of ['usage-prompt-total', 'usage-completion-total']) {
    assert.equal(f.node(id).textContent, '—');
  }
  for (const id of ['usage-total',
    'usage-cached', 'usage-cache-hit', 'usage-reasoning']) {
    assert.equal(f.node(id).textContent, '不可得', id);
  }
  assert.match(f.node('usage-source').textContent, /不可用/);
  assert.doesNotMatch(f.node('usage-source').textContent, /unavailable/);
  assert.equal(f.node('usage-warning').hidden, true);
});
test('the composer and summary prefer compatible main usage over the next estimate', t => {
  const usage = clone(fullUsage);
  Object.assign(usage.budget, {context_window:1_000_000, context_budget_tokens:1_000_000,
    reported_input_tokens:799_118, current_input_tokens:812_000, current_input_estimated:true,
    input_limit_tokens:871_744, remaining_input_tokens:59_744});
  const f = fixture(t, {usage});
  assert.equal(f.node('pulse-context').textContent, '79.9%');
  assert.equal(f.node('usage-context-percent').textContent, '79.9%');
  assert.equal(f.node('usage-context-source').textContent, '最近主请求回传');
  assert.equal(f.node('usage-context-amount').textContent, '799K / 1M tok');
  assert.equal(f.node('usage-input-remaining').textContent, '59.7K');
  assert.match(f.node('usage-input-remaining-detail').textContent, /59,744/);
  assert.equal(f.node('usage-cache-rate').textContent, '30.0%');
  usage.budget.reported_input_tokens = null;
  f.view.render();
  assert.equal(f.node('pulse-context').textContent, '估算 81.2%');
  usage.budget.current_input_estimated = false;
  f.view.render();
  assert.equal(f.node('pulse-context').textContent, '—');
});

test('usage overview abbreviates tokens and keeps exact figures in details', t => {
  const usage = clone(fullUsage);
  usage.requests = 329;
  Object.assign(usage.budget, {context_window:1_000_000, context_budget_tokens:1_000_000,
    reported_input_tokens:165_109, input_limit_tokens:871_744, remaining_input_tokens:706_635});
  Object.assign(usage.totals, {prompt_tokens:110_498_061, completion_tokens:570_180});
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-context-track').dataset.level, 'ok');
  assert.equal(f.node('pulse-context-ring').dataset.level, 'ok');
  assert.equal(f.node('usage-context-amount').textContent, '165K / 1M tok');
  for (const [id, brief, exact] of [
    ['usage-prompt-total', '110M', '110,498,061'],
    ['usage-completion-total', '570K', '570,180'],
    ['usage-input-remaining', '707K', '706,635'],
  ]) {
    assert.equal(f.node(id).textContent, brief);
    assert.ok(f.node(id + '-detail').textContent.includes(exact));
  }
});

test('default usage view keeps history and diagnostics collapsed below the four key metrics', () => {
  const html = readFileSync(new URL('../../static/index.html', import.meta.url),'utf8');
  const overview = html.slice(html.indexOf('class="usage-overview"'),html.indexOf('<div class="overview-tools inspector-rows">'));
  assert.match(html, /<details id="usage-panel" open><summary>上下文用量<\/summary>/);
  assert.match(html, /id="usage-warning" class="sr-only" role="status"/);
  assert.equal(overview.match(/class="usage-key"/g)?.length, 4);
  assert.doesNotMatch(overview, /压缩记录|用量明细|摘要引用|L2 计划|估算费用/);
  assert.match(html, /<details id="usage-details" data-tab-collapsible="true" hidden><summary>.*用量明细/);
});

test('missing usage after compaction never brings the old input back into current metrics', t => {
  const usage = clone(fullUsage);
  Object.assign(usage.budget, {context_window:1000, current_input_tokens:200,
    current_input_estimated:true, last_prompt_tokens:700, remaining_context_tokens:600});
  const f = fixture(t, {usage});
  assert.equal(f.node('pulse-context').textContent, '估算 25.0%');
  assert.equal(f.node('usage-last-input').textContent, '700');
  assert.equal(f.node('usage-estimated-input').textContent, '200');
  assert.equal(f.node('usage-remaining-label').textContent, '有效窗口余量（估算）');
  assert.equal(f.node('usage-remaining').textContent, '600');
  Object.assign(usage.budget, {current_input_tokens:null, current_input_estimated:false,
    remaining_context_tokens:null});
  f.view.render();
  assert.equal(f.node('pulse-context').textContent, '—');
  assert.equal(f.node('usage-estimated-input').textContent, '不可得');
  assert.equal(f.node('usage-remaining').textContent, '不可得');
});

test('compacted context is an estimate until the next main request reports usage', t => {
  const usage = clone(fullUsage);
  Object.assign(usage.budget, {context_window: 1000, compacted_input_tokens: 200, remaining_context_tokens: 600});
  usage.compaction = {predicted_trigger: {unit: 'tokens', current_source: 'checkpoint_estimate',
    current_input_tokens: 200, soft_pressure_tokens: 500, soft_pressure_percent: 40}};
  const f = fixture(t, {usage});
  assert.match(f.node('usage-predicted-trigger').textContent, /当前 200 tok（压缩后估算，软阈值的 40.0%）/);
  assert.equal(f.node('pulse-context').textContent, '估算 25.0%');
  assert.equal(sessionPulseView({usage}).contextRatio, 25);
  assert.equal(f.node('usage-last-input').textContent, '700');
  assert.equal(f.node('usage-estimated-input-label').textContent, '压缩后估算输入');
  assert.equal(f.node('usage-estimated-input').textContent, '200');
  assert.equal(f.node('usage-remaining-label').textContent, '有效窗口余量（估算）');
  assert.equal(f.node('usage-remaining').textContent, '600');
  assert.equal(f.node('usage-warning').hidden, true);

  Object.assign(usage.budget, {compacted_input_tokens: null, last_prompt_tokens: 270, remaining_context_tokens: 530});
  delete usage.compaction;
  f.view.render();
  assert.equal(f.node('pulse-context').textContent, '33.8%');
  assert.equal(f.node('usage-last-input').textContent, '270');
  assert.equal(f.node('usage-estimated-input-label').textContent, '最近主请求估算');
  assert.equal(f.node('usage-estimated-input').textContent, '321');
  assert.equal(f.node('usage-remaining-label').textContent, '有效窗口余量');
  assert.equal(f.node('usage-remaining').textContent, '530');
});

test('a summary request cannot stand in for missing main usage', t => {
  const usage = clone(fullUsage);
  usage.last.purpose = 'compaction';
  Object.assign(usage.budget, {last_prompt_tokens: null, compacted_input_tokens: 0, remaining_context_tokens: 800});
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-last-input').textContent, '不可得');
  assert.equal(f.node('pulse-context').textContent, '估算 0.0%');
  assert.equal(f.node('usage-estimated-input').textContent, '0');
});

test('local input headroom, window balance and recent main estimates stay distinct', t => {
  const usage = clone(fullUsage);
  usage.budget = {context_window:1_000_000,context_budget_tokens:1_000_000,current_input_tokens:799_118,
    input_limit_tokens:800_000,remaining_input_tokens:882,remaining_context_tokens:200_882,last_prompt_tokens:799_118};
  usage.last = {purpose:'context_summary',estimated_input_tokens:101};
  usage.steps = [{purpose:'main',estimated_input_tokens:792_519},usage.last];
  usage.compaction = {history:[{seq:'8',mode:'automatic',outcome:'blocked',trigger:'hard_gate',reason:'l2_recent_window'}]};
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-input-limit').textContent,'800,000');
  assert.equal(f.node('usage-input-remaining').textContent,'882');
  assert.equal(f.node('usage-remaining').textContent,'200,882');
  assert.equal(f.node('usage-estimated-input').textContent,'792,519');
  assert.equal(f.node('usage-budget-card').hidden,true);
  assert.match(f.node('usage-warning').textContent,/本地发送余量不足/);
  assert.doesNotMatch(f.node('usage-warning').textContent,/compact/);
  assert.match(f.node('usage-compaction-history-list').children[0].textContent,/发送受阻.*强制压缩阈值.*近期保护窗口/);
  assert.equal(f.node('pulse-context-label').textContent,'上下文');
  assert.equal(f.node('pulse-context').textContent,'79.9%');
  for (const id of ['usage-context-track', 'pulse-context-ring']) {
    assert.equal(f.node(id).dataset.level, 'warn');
    assert.equal(f.node(id).style['--ctx-pct'], '79.9%');
  }
  Object.assign(usage.budget,{current_input_tokens:800_100,current_input_estimated:true,remaining_input_tokens:0});
  f.view.render();
  assert.match(f.node('usage-warning').textContent,/本地发送余量已耗尽/);
  for (const id of ['usage-context-track', 'pulse-context-ring']) {
    assert.equal(f.node(id).dataset.level, 'danger');
  }
  assert.equal(f.node('usage-input-remaining-label').textContent,'本地发送余量（估算）');
  Object.assign(usage.budget,{current_input_tokens:null,remaining_input_tokens:null});
  f.view.render();
  assert.equal(f.node('usage-warning').hidden,true);
  assert.equal(f.node('usage-input-remaining').textContent,'—');
  f.state.data.usage = clone(fullUsage);
  f.view.render();
  assert.equal(f.node('usage-input-remaining-card').hidden,true);
  assert.equal(f.node('usage-input-remaining-detail-card').hidden,true);
  assert.equal(f.node('pulse-context-label').textContent,'上下文');
  assert.equal(f.node('pulse-context').textContent,'87.5%');
});
test('zero remaining context is an exhausted, non-blocking warning', t => {
  const usage = clone(fullUsage);
  usage.budget.remaining_context_tokens = 0;
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-remaining').textContent, '0');
  assert.equal(f.node('usage-warning').hidden, false);
  assert.match(f.node('usage-warning').textContent, /已耗尽/);
  assert.equal(f.node('usage-context-track').dataset.level, 'danger');
});
test('near remaining context is a warning without changing controls', t => {
  const usage = clone(fullUsage);
  usage.budget.remaining_context_tokens = 50;
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-warning').hidden, false);
  assert.match(f.node('usage-warning').textContent, /剩余不足 10%/);
  assert.equal(f.node('usage-context-track').dataset.level, 'warn');
});
test('rerender reflects updated state without any RPC side effects', t => {
  const f = fixture(t, {usage: clone(fullUsage)});
  assert.equal(f.node('usage-warning').hidden, true);
  const changed = clone(fullUsage);
  changed.requests = 4;
  changed.budget.remaining_context_tokens = 0;
  f.state.data.usage = changed;
  f.view.render();
  assert.match(f.node('usage-requests').textContent, /4/);
  assert.equal(f.node('usage-warning').hidden, false);
  assert.match(f.node('usage-warning').textContent, /已耗尽/);
  assert.equal(f.node('usage-context-track').dataset.level, 'danger');
  Object.assign(changed.budget, {last_prompt_tokens:100, remaining_context_tokens:700});
  f.view.render();
  assert.equal(f.node('usage-context-track').dataset.level, 'ok');
  assert.equal(f.node('usage-warning').hidden, true);
});
test('usage warning helper handles missing budget and partial capacities', () => {
  assert.equal(usageWarning({}), null);
  assert.equal(usageWarning({budget: {remaining_context_tokens: null}}), null);
  assert.equal(usageWarning({budget: {context_budget_tokens: 0, context_window: null, remaining_context_tokens: 10}}), null);
  assert.equal(usageWarning({budget: {context_budget_tokens: 100, context_window: null, remaining_context_tokens: 50}}), null);
  assert.equal(usageWarning({budget: {context_budget_tokens: 100, context_window: null, remaining_context_tokens: 5}}).level, 'near');
  assert.equal(usageWarning({budget: {context_budget_tokens: 100, context_window: 50, remaining_context_tokens: 0}}).level, 'exhausted');
});

test('compaction projection renders automatic flat fields without summary body', t => {
  const usage = clone(fullUsage);
  usage.compaction = {mode: 'automatic', covered_count: 3, before: 1200, after: 400,
    l1: 2, l2: 1, keep: 4, summary_requests: 2,
    summary: {asset_id: 'asset-compaction-1', sha256: 'a'.repeat(64), text: 'SECRET SUMMARY BODY'}};
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-compaction').hidden, false);
  assert.equal(f.node('usage-compaction-mode').textContent, '自动');
  assert.equal(f.node('usage-compaction-covered').textContent, '3 条');
  assert.equal(f.node('usage-compaction-before').textContent, '1,200');
  assert.equal(f.node('usage-compaction-after').textContent, '400');
  assert.equal(f.node('usage-compaction-l1').textContent, '2');
  assert.equal(f.node('usage-compaction-l2').textContent, '1');
  assert.equal(f.node('usage-compaction-keep').textContent, '4 条');
  assert.match(f.node('usage-compaction-summary').textContent, /asset-compaction-1/);
  assert.doesNotMatch(f.node('usage-compaction-summary').textContent, /SECRET SUMMARY BODY/);
  assert.match(f.node('usage-compaction-requests').textContent, /2 次/);
  assert.equal(compactionView(usage).visible, true);
});
test('compaction projection accepts nested manual fields and units', t => {
  const usage = clone(fullUsage);
  usage.compaction = {summary: {mode: 'manual', covered_count: 5, before: {tokens: 900},
    after: {tokens: 300}, asset_ref: 'asset-manual', requests: 1},
    latest: {l1: {count: 3}, l2: {plans: 2}, keep: {recent_messages: 8}}};
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-compaction').hidden, false);
  assert.equal(f.node('usage-compaction-mode').textContent, '手动');
  assert.equal(f.node('usage-compaction-covered').textContent, '5 条');
  assert.equal(f.node('usage-compaction-before').textContent, '900 词元');
  assert.equal(f.node('usage-compaction-after').textContent, '300 词元');
  assert.equal(f.node('usage-compaction-l1').textContent, '3');
  assert.equal(f.node('usage-compaction-l2').textContent, '2');
  assert.equal(f.node('usage-compaction-keep').textContent, '8 条');
  assert.match(f.node('usage-compaction-summary').textContent, /asset-manual/);
  assert.match(f.node('usage-compaction-requests').textContent, /1 次/);
});
test('missing or old-Core compaction hides the section and never fakes values', t => {
  const f = fixture(t, {usage: clone(fullUsage)});
  assert.equal(f.node('usage-compaction').hidden, true);
  assert.equal(compactionView({}).visible, false);
  assert.equal(compactionView({compaction: {}}).visible, false);
  assert.equal(compactionView({compaction: {mode: null, summary_requests: 0,
    last_summary: null, plan: null}}).visible, false);
  const empty = fixture(t, {usage: {requests: 0, totals: null, budget: {}, last: null}});
  assert.equal(empty.node('usage-compaction').hidden, true);
});
test('compaction amount/count fields are unavailable rather than zero when malformed', () => {
  const view = compactionView({compaction: {mode: 'manual', covered_count: '3', before: -1,
    l1: {count: -1}, keep: {recent_messages: null}, summary_requests: null}});
  assert.equal(view.mode, '手动');
  assert.equal(view.covered, '不可得');
  assert.equal(view.before, '不可得');
  assert.equal(view.l1, '不可得');
  assert.equal(view.keep, '不可得');
  assert.equal(view.requests, '不可得');
});

test('compaction projection matches task-34 last_summary/plan shape', () => {
  const hash = 'b'.repeat(64);
  const view = compactionView({compaction: {
    mode: 'manual', summary_requests: 1,
    last_summary: {mode: 'manual', covered_count: 3, before_estimate_tokens: 1200,
      after_estimate_tokens: 400, summary_asset: {sha256: hash, bytes: 99}, usage: {requests: 1}},
    plan: {projection_version: 4, before_estimate_tokens: 1200, after_estimate_tokens: 400,
      l1: {applied: [{}, {}], replaced_bytes: 700},
      // The Core projection still carries count=covered_count for older
      // consumers. The UI must not present that coverage as a plan count.
      l2: {count: 3, covered_count: 3, insertion_index: 1, keep_recent_messages: 8,
        l1_keep_recent_messages: 4, summary_asset: {sha256: hash}}},
  }});
  assert.equal(view.visible, true);
  assert.equal(view.mode, '手动');
  assert.equal(view.covered, '3 条');
  assert.equal(view.before, '1200');
  assert.equal(view.after, '400');
  assert.equal(view.l1, '2');
  assert.equal(view.l2, '1');
  assert.equal(view.keep, '8 条');
  assert.match(view.summaryRef, new RegExp('^' + hash + '$'));
  assert.equal(view.requests, '1 次');
  assert.equal(compactionView({compaction: {plan: {projection_version: 3, l1: {applied: []}, l2: null}}}).l2, '0');
});

test('a fresh checkpoint shows actual uncovered history even before its summary audit arrives', t => {
  const l2 = {covered_count: 7, remaining_count: 11, keep_recent_messages: 8, summary_asset: {sha256: 'new'}};
  const plan = {l2, before_estimate_tokens: 800, after_estimate_tokens: 200};
  const last_summary = {covered_count: 5, before_estimate_tokens: 1000, after_estimate_tokens: 300,
    summary_asset: {sha256: 'old'}};
  const f = fixture(t, {usage: {compaction: {plan, last_summary}}});
  assert.equal(f.node('usage-compaction-before').textContent, '800');
  assert.equal(f.node('usage-compaction-after').textContent, '200');
  assert.match(f.node('usage-compaction-summary').textContent, /new/);
  assert.equal(f.node('usage-compaction-covered').textContent, '7 条');
  assert.equal(f.node('usage-compaction-remaining').textContent, '11 条');
  assert.equal(f.node('usage-compaction-keep').textContent, '8 条');
  l2.remaining_count = 0;
  f.view.render();
  assert.equal(f.node('usage-compaction-remaining-card').hidden, false);
  assert.equal(f.node('usage-compaction-remaining').textContent, '0 条');
  delete l2.remaining_count;
  f.view.render();
  assert.equal(f.node('usage-compaction-remaining-card').hidden, true);
});

test('compaction use of a saved summary does not claim a new request', () => {
  const compaction = {summary_requests: 1, last_summary: {reused: true}};
  assert.equal(compactionView({compaction}).requests, '1 次（已复用摘要）');
  assert.equal(compactionView({compaction: {...compaction, last_summary: {reused: 'true'}}}).requests, '1 次');
});

test('session pulse combines durable runs and latest main request metrics', t => {
  const usage = clone(fullUsage);
  usage.steps = [
    {purpose: 'main', request_duration_ms: 1000, usage: {completion_tokens: 10}},
    {purpose: 'auto_approval', request_duration_ms: 100, usage: {completion_tokens: 100}},
    {purpose: 'main', request_duration_ms: 2000, usage: {completion_tokens: 40}},
  ];
  const f = fixture(t, {usage});
  f.state.data.runs = [{steps: 2}, {steps: 3}];
  f.view.render();
  assert.equal(f.node('session-pulse').hidden, false);
  assert.equal(f.node('pulse-rounds').textContent, '2');
  assert.equal(f.node('pulse-steps').textContent, '5');
  assert.equal(f.node('pulse-tps').textContent, '20.0');
  assert.equal(f.node('pulse-total-tokens').textContent, '140');
  assert.equal(f.node('pulse-cache-rate').textContent, '30.0%');
  assert.equal(f.node('pulse-context').textContent, '87.5%');
  for (const id of ['pulse-rounds-metric', 'pulse-steps-metric', 'pulse-tps-metric', 'pulse-total-metric', 'pulse-cache-metric', 'pulse-context-metric']) {
    assert.equal(f.node(id).getAttribute('title'), null, `${id} must not render hover tooltip`);
  }
});

test('session pulse does not substitute auxiliary or stale main TPS', t => {
  const usage = clone(fullUsage);
  usage.steps = [
    {purpose: 'main', request_duration_ms: 1000, usage: {completion_tokens: 10}},
    {purpose: 'main', request_duration_ms: null, usage: {completion_tokens: 40}},
    {purpose: 'auto_approval', request_duration_ms: 100, usage: {completion_tokens: 100}},
  ];
  const f = fixture(t, {usage});
  assert.equal(f.node('pulse-tps').textContent, '—');
  assert.equal(f.node('pulse-tps-metric').getAttribute('title'), null);
  assert.equal(sessionPulseView({usage: {steps: [{request_duration_ms: 1000, usage: {completion_tokens: 10}}]}}).tps, '—');
});

test('session pulse keeps explicit zero and unavailable values distinct', t => {
  const usage = {
    missing_usage: 0,
    totals: {prompt_tokens: 100, completion_tokens: 0, total_tokens: 0, cached_tokens: 0},
    budget: {context_budget_tokens: 1000, context_window: 800, last_prompt_tokens: 0},
    steps: [{purpose: 'main', request_duration_ms: 1000, usage: {completion_tokens: 0}}],
  };
  const f = fixture(t, {usage});
  f.state.data.runs = [];
  f.view.render();
  assert.equal(f.node('pulse-rounds').textContent, '0');
  assert.equal(f.node('pulse-steps').textContent, '0');
  assert.equal(f.node('pulse-tps').textContent, '0.0');
  assert.equal(f.node('pulse-total-tokens').textContent, '0');
  assert.equal(f.node('pulse-cache-rate').textContent, '0.0%');
  assert.equal(f.node('pulse-context').textContent, '0.0%');
  for (const malformed of [
    {totals: {prompt_tokens: 0, cached_tokens: 0}},
    {totals: {prompt_tokens: 100, cached_tokens: null}},
    {totals: {prompt_tokens: 100, cached_tokens: 101}},
    {totals: null},
  ]) assert.equal(sessionPulseView({usage: malformed}).cacheRate, '—');
  for (const budget of [
    {context_budget_tokens: 1000, context_window: null, last_prompt_tokens: 100},
    {context_budget_tokens: null, context_window: 800, last_prompt_tokens: 100},
    {context_budget_tokens: 1000, context_window: 800, last_prompt_tokens: 100},
  ]) {
    const expected = budget.context_budget_tokens === 1000 && budget.context_window === 800 ? '12.5%' : '—';
    assert.equal(sessionPulseView({usage: {budget}}).context, expected);
  }
});

test('pulse follows the global user turn index, independent of runs, loaded pages and state arrival order', t => {
  const {state, view, node} = fixture(t, {usage: clone(fullUsage)});
  state.capabilities.add(TRANSCRIPT_WINDOW);
  state.data.window = {rounds: 57, steps: 1403};
  const rounds = () => {
    view.render();
    return node('pulse-rounds').textContent;
  };
  assert.equal(rounds(), '—'); // Session state arrived before the transcript.
  state.timeline.messageReady = true;
  state.timeline.recentTurns = Array.from({length: 10}, (_, i) => ({turn_index: 42 + i}));
  assert.equal(rounds(), '51');
  assert.equal(node('pulse-steps').textContent, '1,403');
  state.data.window.rounds++;
  assert.equal(rounds(), '51'); // Resume or team notification without a new user message.
  state.timeline.recentTurns.push({turn_index: 52}, {turn_index: 53});
  assert.equal(rounds(), '53'); // Two user messages in one run, no usage update.
  state.timeline.turnNeighbors.set(12, {turn_index: 12});
  assert.equal(rounds(), '53');
  selectSession(state, {id: 'b'});
  assert.equal(rounds(), '—');
  state.timeline.messageReady = true;
  state.data = {window: {rounds: 1, steps: 1}};
  assert.equal(rounds(), '0');
});

test('session pulse hides without a session and degrades partial old-Core data', t => {
  const missing = fixture(t, {usage: null});
  assert.equal(missing.node('session-pulse').hidden, false);
  for (const id of ['pulse-rounds', 'pulse-steps', 'pulse-tps', 'pulse-total-tokens', 'pulse-cache-rate', 'pulse-context']) {
    assert.equal(missing.node(id).textContent, '—', id);
  }
  const none = fixture(t, {session: false, data: false});
  assert.equal(none.node('session-pulse').hidden, true);
  const partial = fixture(t, {usage: clone(fullUsage)});
  partial.state.data.runs = [{steps: 2}, {steps: '3'}];
  partial.view.render();
  assert.equal(partial.node('pulse-rounds').textContent, '2');
  assert.equal(partial.node('pulse-steps').textContent, '—');
});

test('composer centers quick usage before send while overview separates activity and background jobs', () => {
  const html = readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  const chat = html.slice(html.indexOf('<main id="chat-section"'),html.indexOf('</main>'));
  const inspector = html.slice(html.indexOf('<aside id="inspector"'), html.indexOf('</aside>', html.indexOf('<aside id="inspector"')));
  assert.ok(inspector.includes('<details id="activity-details" data-tab-collapsible="true">'), 'activity starts collapsed inside session tools');
  const activity = inspector.split('<details id="activity-details" data-tab-collapsible="true">')[1].split('</details>')[0];
  const composerForm = chat.split('<form id="composer-form"')[1].split('</form>')[0];
  const footer = composerForm.split('<div class="composer-footer">')[1].split('<p id="composer-blocked-note"')[0];
  for (const id of ['session-pulse','pulse-rounds','pulse-steps','pulse-tps','pulse-total-tokens','pulse-cache-rate','pulse-context']) {
    assert.ok(composerForm.includes('id="'+id+'"'),id+' belongs in composer');
    assert.ok(!activity.includes('id="'+id+'"'),id+' must not be duplicated in activity');
    assert.equal(html.split('id="'+id+'"').length-1,1,id+' stays unique');
  }
  assert.ok(composerForm.indexOf('id="send-btn"')<composerForm.indexOf('id="session-pulse"'));
  for (const id of ['queue-heading','activity-state','activity-content','queue-list','runs-list']) {
    assert.ok(activity.includes('id="'+id+'"'),id);assert.ok(!chat.includes('id="'+id+'"'),id+' must not remain in chat');
  }
  const jobs=inspector.split('<details id="jobs-section"')[1].split('</details>')[0];
  for (const id of ['jobs-list','jobs-refresh-btn']) {
    assert.ok(jobs.includes('id="'+id+'"') && !activity.includes('id="'+id+'"'));
  }
  const sidebar = html.slice(html.indexOf('<aside id="session-sidebar"'), html.indexOf('</aside>', html.indexOf('<aside id="session-sidebar"')));
  const sidebarFooter = sidebar.slice(sidebar.indexOf('<div class="sidebar-footer"'));
  for (const id of ['connection-status','app-menu-btn','theme-toggle']) {
    assert.ok(sidebarFooter.includes('id="'+id+'"'),id+' belongs in the sidebar footer row');
    assert.ok(!chat.includes('id="'+id+'"'),id+' must not remain in the composer');
    assert.ok(!activity.includes('id="'+id+'"'),id+' must not require scrolling inspector');
  }
  const runMenu = composerForm.slice(composerForm.indexOf('id="run-actions-menu"'));
  for (const id of ['stop-boundary-btn','stop-immediate-btn','reset-budget','resume-btn']) {
    assert.ok(runMenu.includes('id="'+id+'"'),id+' belongs in the send-button run-actions popover');
    assert.ok(!activity.includes('id="'+id+'"'),id+' must not require scrolling inspector');
  }
  assert.ok(composerForm.includes('id="run-actions-toggle"'),'composer exposes the run-action expander');
  assert.match(runMenu,/class="settings-toggle-row run-budget-toggle"/,'budget reset uses the shared switch row');
  assert.match(runMenu,/id="reset-budget"[^>]*class="settings-toggle-input"[^>]*type="checkbox"[^>]*role="switch"/,'budget reset is a shared toggle switch');
  assert.ok(runMenu.indexOf('id="reset-budget"')<runMenu.indexOf('id="stop-boundary-btn"'),'budget switch sits above the action buttons');
  assert.ok(!runMenu.includes('run-budget-hint')&&!runMenu.includes('run-action-hint'),'popover keeps action labels concise without explanatory copy');
  assert.ok(!html.includes('id="app-bottom-bar"'),'no dedicated bottom bar consumes vertical space');
  assert.ok(footer.includes('id="composer-resume-btn"'));assert.ok(chat.includes('/stop'));
  const css = readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  assert.match(css,/\.session-pulse\{display:flex;[^}]*flex-wrap:wrap/);
  assert.match(css,/\.composer-controls>\.composer-footer\{[^}]*flex:1 1 28rem;min-width:0/);
  assert.match(css,/#composer-form>#session-pulse\{width:100%;max-width:var\(--measure-chat\);margin:2px auto 0;justify-content:center;text-align:center\}/);
  assert.doesNotMatch(css,/#activity-details \.session-pulse/);
  assert.doesNotMatch(css,/#activity-content\{[^}]*height:/,'inspector scrolls as one page');
});


test('usage source distinguishes model following, fallback and optional output capabilities', t => {
  const usage = clone(fullUsage);
  usage.budget.context_budget_source = 'model_window';
  usage.budget.source = 'default_fallback';
  usage.budget.max_output_tokens = 128000;
  usage.budget.max_output_source = 'default_fallback';
  const f = fixture(t, {usage});
  const text = f.node('usage-source').textContent;
  assert.match(text, /窗口 通用回退（非模型声明）/);
  assert.match(text, /最大输出 128,000/);
  assert.doesNotMatch(text, /来源 跟随模型/);
  assert.doesNotMatch(text, /model_window|default_fallback/);
  delete usage.budget.max_output_tokens;
  delete usage.budget.max_output_source;
  f.state.data = {usage};
  f.view.render();
  assert.doesNotMatch(f.node('usage-source').textContent, /最大输出/);
});


test('configured input cap distinguishes unset, numeric, absent and invalid audit values', t => {
  const usage = clone(fullUsage);
  usage.budget.configured_context_budget_tokens = null;
  const f = fixture(t, {usage});
  assert.match(f.node('usage-source').textContent, /人工上限 未设置/);
  assert.equal(f.node('usage-budget').textContent, '800');
  for (const [value, expected] of [[64000, '64,000'], [undefined, '不可用'], [-1, '不可用'], [1.5, '不可用'], ['64000', '不可用']]) {
    if (value === undefined) delete usage.budget.configured_context_budget_tokens;
    else usage.budget.configured_context_budget_tokens = value;
    f.state.data = {usage};
    f.view.render();
    assert.ok(f.node('usage-source').textContent.includes('人工上限 ' + expected));
    assert.equal(f.node('usage-budget').textContent, '800', 'effective budget must remain unchanged');
  }
  usage.budget.context_budget_source = 'model_window';
  usage.budget.configured_context_budget_tokens = null;
  f.state.data = {usage};
  f.view.render();
  assert.doesNotMatch(f.node('usage-source').textContent, /上限 未设置/, 'default model-following omits unset cap noise');
});


test('large usage amounts use compact totals and a single exact figure in details', t => {
  const usage = clone(fullUsage);
  usage.totals.total_tokens = 39736008;
  usage.totals.prompt_tokens = 100000000;
  usage.last.estimated_input_tokens = 195704.123456;
  usage.compaction = {mode:'automatic',covered_count:142,before:{tokens:1632684},after:{bytes:914147},l1:64,l2:142,keep:8,summary_requests:10000,summary_asset_ref:'<img src=123456789>'};
  const f = fixture(t, {usage});
  assert.equal(f.node('usage-total').textContent, '39,736,008');
  assert.equal(f.node('usage-prompt-total').textContent, '100M');
  assert.equal(f.node('usage-prompt-total-detail').textContent, '100,000,000');
  assert.equal(f.node('usage-estimated-input').textContent, '195,704.123456');
  assert.equal(f.node('usage-compaction-before').textContent, '1,632,684 词元');
  assert.equal(f.node('usage-compaction-after').textContent, '914,147 字节');
  assert.equal(f.node('usage-compaction-covered').textContent, '142 条');
  assert.equal(f.node('usage-compaction-keep').textContent, '8 条');
  assert.equal(f.node('usage-compaction-requests').textContent, '摘要请求：10,000 次');
  assert.equal(f.node('usage-compaction-summary').textContent, '摘要引用：<img src=123456789>');
  assert.equal(f.node('usage-compaction-summary').childNodes.length, 0, 'references stay literal');
  const exact = f.node('usage-total').childNodes.filter(node => node.className === 'usage-exact');
  assert.equal(exact.length, 0, 'details present the exact number once');
  assert.equal(f.node('pulse-total-tokens').textContent, '39.7M', 'composer quick total uses compact unit');
  assert.equal(f.node('pulse-total-metric').getAttribute?.('title') ?? null, null, 'composer pulse omits hover tooltips');
  f.view.render();
  assert.equal(f.node('usage-total').textContent, '39,736,008', 'rerenders do not accumulate annotations');
  for (const [value, expected] of [[9999,'9,999'],[10000,'10,000'],[0,'0'],[null,'不可得'],[-1,'不可得'],[Number.MAX_SAFE_INTEGER+1,'不可得']]) {
    usage.totals.total_tokens=value;f.view.render();assert.equal(f.node('usage-total').textContent,expected);
  }
  for (const value of [1e-7,1e21,Number.MAX_VALUE]) {
    usage.last.estimated_input_tokens=value;f.view.render();
    assert.equal(f.node('usage-estimated-input').textContent,String(value),'never partially rewrite scientific notation');
  }
});

test('large usage counts and cumulative budgets preserve all exact values and currency precision', t => {
  const usage = clone(fullUsage);
  usage.requests=12000;usage.missing_usage=10001;
  usage.budget.configured_context_budget_tokens=1000000;
  usage.cumulative={requests:12000,max_requests:20000,pending_requests:2,failed_requests:4,not_sent_requests:2,recorded_retry_requests:6,by_purpose:{main:8,title:1,member:2},legacy_requests:11989,legacy_reported_tokens:37,legacy_unknown_usage_requests:1,reported_tokens:39736008,estimated_tokens:12000,charged_tokens:39748008,max_tokens:100000000,unknown_usage_requests:1,cost_status:'estimated',cost_estimates:[{currency:'USD',total:12345.123456}]};
  const f=fixture(t,{usage});
  assert.equal(f.node('usage-requests').hidden,true,'hides duplicate request count when cumulative card matches');
  assert.equal(f.node('usage-missing').hidden,false);
  assert.equal(f.node('usage-missing').textContent,'缺用量响应 10,001');
  assert.ok(f.node('usage-source').textContent.includes('人工上限 1,000,000'));
  assert.equal(f.node('usage-cumulative-requests').textContent,'12,000 / 20,000');
  assert.equal(f.node('usage-cumulative-tokens-value').textContent,'39,748,008 / 100,000,000');
  assert.equal(f.node('usage-cumulative-counts').hidden,false);
  assert.match(f.node('usage-cumulative-counts').textContent,/主模型 8 · 自动标题 1 · 团队成员 2.*未结算 2.*失败 4.*未发出 2.*重试 6.*预算前结转 11,989/);
  assert.equal(f.node('usage-cumulative-tokens').hidden,false);
  assert.match(f.node('usage-cumulative-tokens').textContent,/预算前：已报告 37，缺用量 1 次/);
  for(const exact of ['39,736,008','12,000'])assert.ok(f.node('usage-cumulative-tokens').textContent.includes(exact));
  assert.equal(f.node('usage-cumulative-cost-value').textContent,'USD 12345.123456');
  assert.equal(f.node('usage-cumulative-cost').hidden,true);
});

test('cache rate uses paired reported counts, not independent totals', t => {
  const totals = {prompt_tokens: 500, cached_tokens: 75,
    cache_rate_tokens: {prompt_tokens: 100, cached_tokens: 25}};
  assert.equal(sessionPulseView({usage: {totals}}).cacheRate, '25.0%');
  assert.equal(sessionPulseView({usage: {totals: {...totals, cache_rate_tokens: null}}}).cacheRate, '—');
  const f = fixture(t, {usage: {totals}});
  assert.equal(f.node('usage-cache-rate').title, '主请求命中 25 / 100 tok');
  assert.equal(f.node('usage-cached').textContent, '75');
  f.state.data.usage.totals.cache_rate_tokens = null;
  f.view.render();
  assert.equal(f.node('usage-cache-rate').title, '');
});

test('compactTokens formats readable units with clean rollover', () => {
  assert.equal(compactTokens(null), '—');
  assert.equal(compactTokens(0), '0');
  assert.equal(compactTokens(999), '999');
  assert.equal(compactTokens(1000), '1K');
  assert.equal(compactTokens(12400), '12.4K');
  assert.equal(compactTokens(999999), '1M');
  assert.equal(compactTokens(39533973), '39.5M');
  assert.equal(compactTokens(260123456), '260M');
  assert.equal(compactTokens(1250000000), '1.3B');
});

test('compaction history stays collapsed by default, paginates 5 at a time, and renders predicted trigger', t => {
  const rows = Array.from({length: 7}, (_, i) => ({
    seq: String(100 - i),
    created_at: '2026-12-08T13:00:00Z',
    mode: i === 0 ? 'manual' : 'automatic',
    trigger: i === 0 ? 'manual' : i === 1 ? 'hard_gate' : 'soft_pressure',
    outcome: i === 2 ? 'reused' : 'applied',
    before_bytes: 900_000,
    after_bytes: 300_000,
    l1_transforms: 4,
    l2_covered_count: 20,
  }));
  const f = fixture(t, {usage: {
    requests: 10, missing_usage: 0, totals: null, budget: {},
    compaction: {
      mode: 'manual', summary_requests: 3, covered_count: 20, before: 900_000, after: 300_000,
      predicted_trigger: {enabled: true, strict_limit_bytes: 1_000_000, soft_pressure_bytes: 900_000, current_request_bytes: 450_000, soft_pressure_percent: 50.0},
      history_total: 7, history: rows,
    },
  }});
  assert.match(f.node('usage-compaction-trigger').textContent, /软阈值 900K B/);
  assert.match(f.node('usage-compaction-trigger').textContent, /50\.0%/);
  const details = f.node('usage-compaction-history');
  assert.equal(details.hidden, false);
  assert.equal(details.open, false);
  assert.equal(f.node('usage-compaction-history-summary').textContent, '共 7 条');
  assert.equal(f.node('usage-details').hidden, false);
  assert.equal(f.node('usage-compaction-history-list').children.length, 5);
  const more = f.node('usage-compaction-history-more');
  assert.equal(more.hidden, false);
  assert.match(more.textContent, /剩余 2 条/);
  more.onclick();
  assert.equal(f.node('usage-compaction-history-list').children.length, 7);
  assert.equal(more.hidden, true);

  // Switching to a new session (epoch++) resets historyLimit and allows
  // expanding "显示更多" again without hitting a stale memoization signature.
  f.state.epoch += 1;
  f.state.session = {id: 'session-2'};
  f.state.data = null;
  f.view.render();
  f.state.data = {usage: {
    requests: 10, missing_usage: 0, totals: null, budget: {},
    compaction: {
      mode: 'manual', summary_requests: 3, covered_count: 20, before: 900_000, after: 300_000,
      history_total: 7, history: rows,
    },
  }};
  f.view.render();
  assert.equal(f.node('usage-compaction-history-list').children.length, 5);
  assert.equal(more.hidden, false);
  more.onclick();
  assert.equal(f.node('usage-compaction-history-list').children.length, 7);
});

test('only fresh manual results appear near the composer, including quick skips between refreshes', t => {
  const f = fixture(t, {usage:{compaction:{history:[]}}});
  const feedback = f.node('manual-compact-feedback');
  const history = f.state.data.usage.compaction.history;
  history.unshift({seq:'1', mode:'manual', outcome:'skipped', reason:'l2_no_legal_coverage'});
  f.view.render();
  assert.match(feedback.textContent, /手动压缩已跳过.*暂无可压缩的历史/);
  history.unshift({seq:'2', mode:'manual', outcome:'applied', before_bytes:900, after_bytes:300, unit:'tokens'});
  f.view.render();
  assert.match(feedback.textContent, /压缩完成.*估算 900 → 300 tok/);
  feedback.textContent = '';
  history[0].reused_steps = 1;
  f.view.render();
  assert.equal(feedback.textContent, '');
  history.unshift({seq:'3', mode:'automatic', outcome:'applied'});
  f.view.render();
  assert.equal(feedback.textContent, '');
  history.unshift({seq:'5', mode:'automatic', outcome:'applied', l1_transforms:1},
    {seq:'4', mode:'manual', outcome:'skipped', reason:'l2_disabled'});
  f.view.render();
  assert.match(feedback.textContent, /手动压缩已跳过.*L2 摘要压缩已关闭/);
  selectSession(f.state, {id:'b'});
  f.state.data = {usage:{compaction:{history:history.slice(1)}}};
  f.view.render();
  assert.equal(feedback.textContent, '');
});

test('manual compaction explains the same skip reason in feedback and history', t => {
  const history = [];
  const f = fixture(t, {usage: {compaction: {history}}});
  for (const [reason, label] of [
    ['l2_protected_tool', '历史中有执行效果未知的工具'],
    ['l2_input_limit', '超出摘要输入预算'],
    ['l2_summary_wire_limit', '未发送摘要请求'],
    ['l2_recent_window', '近期保护窗口'],
    ['l2_no_new_history', '没有新增可摘要的历史'],
  ]) {
    history.unshift({seq: String(history.length + 1), mode: 'manual', outcome: 'skipped', reason});
    f.view.render();
    assert.ok(f.node('manual-compact-feedback').textContent.includes(label));
    assert.ok(f.node('usage-compaction-history-list').children[0].textContent.includes(label));
  }
});

test('manual compaction shows the pending request and protected history reason', t => {
  const f = fixture(t, {usage: {
    requests: 2, missing_usage: 0, totals: null, budget: {},
    compaction: {manual_pending:true,history:[{seq:'8',mode:'manual',outcome:'skipped',reason:'provider_continuation_protected'}]},
  }});
  f.view.render();
  assert.match(f.node('usage-compact-state').textContent,/当前步骤结束后处理/);
  assert.match(f.node('usage-compaction-history-list').children[0].textContent,/必须保留的模型续接信息/);
});

test('compaction predicted trigger renders token units with protocol provenance and token history rows', t => {
  const f = fixture(t, {usage: {
    requests: 2, missing_usage: 0, totals: null, budget: {},
    compaction: {
      mode: 'automatic', summary_requests: 1, covered_count: 12, before: 820_000, after: 180_000,
      predicted_trigger: {
        enabled: true,
        unit: 'tokens',
        strict_limit_tokens: 868_672,
        soft_pressure_tokens: 781_805,
        current_input_tokens: 31_686,
        current_source: 'protocol',
        soft_pressure_percent: 4.0,
      },
      history_total: 1,
      history: [{
        seq: '42', created_at: '2026-12-09T02:00:00Z',
        mode: 'automatic', trigger: 'soft_pressure', outcome: 'applied',
        unit: 'tokens', before_bytes: 820_000, after_bytes: 180_000, l1_transforms: 2, l2_covered_count: 12,
      }],
    },
  }});
  const trigger = f.node('usage-compaction-trigger').textContent;
  assert.match(trigger, /软阈值 782K tok/);
  assert.match(trigger, /强制压缩阈值 869K tok/);
  assert.match(trigger, /当前 31\.7K tok（协议回传，软阈值的 4\.0%）/);
  const rowText = f.node('usage-compaction-history-list').children[0].textContent;
  assert.match(rowText, /820K → 180K tok \(-78%\)/);

  const f2 = fixture(t, {usage: {
    requests: 0, missing_usage: 0, totals: null, budget: {},
    compaction: {
      predicted_trigger: {
        enabled: true,
        unit: 'tokens',
        strict_limit_tokens: 868_672,
        soft_pressure_tokens: 781_805,
        current_input_tokens: 210_000,
        current_source: 'script_heuristic',
        soft_pressure_percent: 26.8,
      },
    },
  }});
  assert.match(f2.node('usage-predicted-trigger').textContent, /分语种估算，软阈值的 26\.8%/);
});

test('compaction history splits visible L1 previews only when both counts are known', t => {
  const history = [
    {l1_transforms: 54, l1_added: 3, l1_reused: 51, reused_steps: 5},
    {l1_transforms: 8, l1_added: 2, l1_reused: 0, l2_covered_count: 12},
    {projection_version: 3, l1_transforms: 9, l1_added: 0, l1_reused: 9},
    {l1_transforms: 4, l1_added: 0, l1_reused: 0, l2_covered_count: 18, l2_excerpted: true},
    {l1_transforms: 10, l1_added: null, l1_reused: 4},
  ].map((row, i) => ({seq: String(5 - i), mode: 'automatic', outcome: 'applied', ...row}));
  const f = fixture(t, {usage: {compaction: {history}}});
  const rows = f.node('usage-compaction-history-list').children;
  assert.match(rows[2].textContent, /已沿用/);
  assert.deepEqual(Array.from(rows, row => row.children[1].textContent), [
    'L1 新增 3 · 沿用 51 · 后续沿用 5 步',
    'L1 新增 2 · L2 12 条',
    'L1 沿用 9',
    'L2 18 条 · 超限摘录 · 部分细节已省略',
    'L1 10',
  ]);
});

test('compaction history distinguishes L1 reuse from L2 summary reuse and shows folded reuse step count', t => {
  const f = fixture(t, {usage: {
    requests: 8, missing_usage: 0, totals: null, budget: {},
    compaction: {
      mode: 'automatic', summary_requests: 0, before: 590_000, after: 430_000,
      history_total: 3,
      history: [
        {
          seq: '50', created_at: '2026-12-23T01:57:00Z',
          projection_version: 3, mode: 'automatic', trigger: 'soft_pressure', outcome: 'applied',
          unit: 'tokens', before_bytes: 590_000, after_bytes: 430_000, l1_transforms: 56, reused_steps: 5, l2_skip: 'l2_protected_tool',
        },
        {
          seq: '42', created_at: '2026-12-23T01:55:00Z',
          projection_version: 3, mode: 'automatic', trigger: 'soft_pressure', outcome: 'reused',
          unit: 'tokens', before_bytes: 580_000, after_bytes: 425_000, l1_transforms: 56,
        },
        {
          seq: '30', created_at: '2026-12-23T01:50:00Z',
          projection_version: 4, mode: 'automatic', trigger: 'soft_pressure', outcome: 'reused',
          unit: 'tokens', before_bytes: 650_000, after_bytes: 220_000, l1_transforms: 4, l2_covered_count: 18,
          l1_added: 0, l1_reused: 3,
        },
      ],
    },
  }});
  const items = f.node('usage-compaction-history-list').children;
  assert.equal(items.length, 3);
  assert.match(items[0].textContent, /已应用/);
  assert.match(items[0].textContent, /后续沿用 5 步/);
  assert.match(items[0].textContent, /L2 已跳过.*历史中有执行效果未知的工具.*完整的工具调用和结果/);
  assert.match(items[1].textContent, /沿用 L1/);
  assert.match(items[1].textContent, /L1 56/);
  assert.doesNotMatch(items[1].textContent, /复用摘要/);
  assert.match(items[2].textContent, /复用摘要/);
  assert.match(items[2].textContent, /L1 沿用 3 · L2 18 条/);
});


test('repeated automatic skips show a single reason and count without a failure toast', t => {
  const f = fixture(t, {usage: {
    requests: 3, budget: {}, compaction: {summary_requests: 0, history: [
      {seq: '4', mode: 'automatic', outcome: 'skipped', reason: 'l2_recent_window', skip_count: 3},
    ]},
  }});
  const rows = f.node('usage-compaction-history-list').children;
  assert.equal(rows.length, 1);
  assert.match(rows[0].textContent, /已跳过.*连续 3 次.*近期保护/);
  assert.doesNotMatch(rows[0].textContent, /失败/);
});
