import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';
import {createState,selectSession} from '../../static/state.mjs';
import {createQuestionsView,normalizeQuestionAnswer,questionOperationId,sortQuestionsChronologically} from '../../static/views/questions.mjs';
import {Node,doc,descendants} from './fake-dom.mjs';

function record(kind='multi_choice') {
  return {id:'q',session_id:'a',status:'pending',request:{question:'Choose <img src=x onerror=alert(1)>',kind,
    options:kind==='text'?[]:[{id:'opt_1',label:'<b>alpha</b>'},{id:'opt_2',label:'beta'},{id:'opt_3',label:'gamma'}],
    allow_text:kind!=='text',deadline_utc:'2026-11-07T12:00:00Z',timeout_seconds:30}};
}
function fixture(value=record()) {
  const nodes=new Map(),node=id=>{if(!nodes.has(id))nodes.set(id,Object.assign(new Node('div'),{value:'',disabled:false,hidden:false}));return nodes.get(id);};
  globalThis.document={...doc,getElementById:node};Object.defineProperty(globalThis,'crypto',{value:webcrypto,configurable:true});
  const state=createState();state.authenticated=true;selectSession(state,{id:'a'});
  state.info={model_runtime:{configured:true,ready:true,storage_poisoned:false}};
  state.data={session:{id:'a',pending_question_id:value.status==='pending'?'q':null},pending_question_id:value.status==='pending'?'q':null,
    metadata:{lifecycle:'active'},controls:{}};
  state.capabilities=new Set(['question.answer','question.cancel']);state.questions=[value];
  const answers=[],cancels=[];
  const actions={answerQuestion:async(id,answer)=>{answers.push({id,answer});return {accepted:true,question:{id}};},
    cancelQuestion:async id=>{cancels.push(id);return {question:{id,status:'cancelled'}};}};
  const render=createQuestionsView(state,actions);render();
  return {state,node,answers,cancels,render,value};
}
function inputs(f,type) {return descendants(f.node('questions-list')).filter(node=>node.tagName==='INPUT'&&(!type||node.type===type));}
function button(f,label) {return descendants(f.node('questions-list')).find(node=>node.tagName==='BUTTON'&&node.textContent===label);}

test('question answer normalization has no default and preserves request option order',()=>{
  const value=record('multi_choice');
  assert.throws(()=>normalizeQuestionAnswer(value,{mode:'options',selected:new Set()}),/至少选择/);
  assert.deepEqual(normalizeQuestionAnswer(value,{mode:'options',selected:new Set(['opt_3','opt_1'])}),{text:null,option_ids:['opt_1','opt_3']});
  assert.deepEqual(normalizeQuestionAnswer(value,{mode:'text',text:'  raw\ntext  '}),{text:'  raw\ntext  ',option_ids:[]});
  assert.throws(()=>normalizeQuestionAnswer(value,{mode:'text',text:' '.repeat(2)}),/非空/);
  assert.throws(()=>normalizeQuestionAnswer(value,{mode:'text',text:'x'.repeat(8001)}),/8000/);
  const single=record('single_choice');
  assert.throws(()=>normalizeQuestionAnswer(single,{mode:'options',selected:new Set()}),/没有默认/);
});

test('question operation id is stable across refresh and changes with the answer',async()=>{
  const answer={text:null,option_ids:['opt_1','opt_3']};
  const first=await questionOperationId('q',answer),restarted=await questionOperationId('q',answer);
  assert.equal(first,restarted);
  assert.match(first,/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.notEqual(await questionOperationId('q',{text:null,option_ids:['opt_2']}),first);
  assert.notEqual(await questionOperationId('other',answer),first);
});

test('inline multi-choice card is safe native accessible and submits once with normalized ids',async()=>{
  const f=fixture(),all=descendants(f.node('questions-list'));
  assert.equal(f.node('questions-panel').hidden,false);
  assert.ok(all.some(node=>node.className.startsWith('badge ')&&node.textContent==='待回答'));
  assert.ok(f.node('questions-list').textContent.includes('<img src=x onerror=alert(1)>'));
  assert.ok(f.node('questions-list').textContent.includes('<b>alpha</b>'));
  assert.ok(!all.some(node=>node.tagName==='IMG'||node.tagName==='B'));
  const checkboxes=inputs(f,'checkbox');
  assert.equal(checkboxes.length,4,'three options plus custom-text choice');
  assert.ok(checkboxes.every(input=>input.checked===false),'no option or custom text is selected by default');
  assert.ok(all.some(node=>node.tagName==='FIELDSET'&&node.getAttribute('aria-label')===null));
  assert.ok(all.some(node=>node.tagName==='TEXTAREA'&&node.getAttribute('aria-label').includes('自定义回答文本')));
  const third=checkboxes.find(input=>input.value==='opt_3'),first=checkboxes.find(input=>input.value==='opt_1');
  third.checked=true;third.onchange();first.checked=true;first.onchange();
  await button(f,'提交回答').onclick();
  assert.deepEqual(f.answers,[{id:'q',answer:{text:null,option_ids:['opt_1','opt_3']}}]);
  assert.equal(f.cancels.length,0);
});

test('single choice custom text clears native option selection and never becomes approval',async()=>{
  const f=fixture(record('single_choice')),radios=inputs(f,'radio');
  assert.equal(radios.length,4);
  const option=radios.find(input=>input.value==='opt_2');option.checked=true;option.onchange();
  const text=descendants(f.node('questions-list')).find(node=>node.tagName==='TEXTAREA');
  text.value='<script>alert(1)</script>';text.oninput();
  assert.ok(radios.filter(input=>input.value.startsWith('opt_')).every(input=>input.checked===false));
  assert.equal(radios.find(input=>input.value==='__custom_text__').checked,true);
  await button(f,'提交回答').onclick();
  assert.deepEqual(f.answers[0].answer,{text:'<script>alert(1)</script>',option_ids:[]});
  assert.ok(!descendants(f.node('questions-list')).some(node=>node.tagName==='SCRIPT'));
});

test('empty single choice is rejected locally and stopped question is disabled',async()=>{
  const f=fixture(record('single_choice'));
  await button(f,'提交回答').onclick();assert.equal(f.answers.length,0);
  assert.match(f.node('questions-status').textContent,/没有默认/);
  f.state.data.controls.user_stopped=true;f.render();
  assert.equal(button(f,'提交回答').disabled,true);assert.equal(button(f,'取消问题').disabled,true);
  assert.ok(inputs(f).every(input=>input.disabled));
  assert.equal(f.node('question-chip').textContent,'等待回答');
});

test('terminal answer is read-only text and selecting a session clears question state',()=>{
  const value=record('text');value.status='answered';value.answer={answer_id:'answer-stable',answer:{text:'<b>safe text</b>',option_ids:[]}};
  const f=fixture(value);f.render();
  assert.equal(button(f,'提交回答'),undefined);
  assert.match(f.node('questions-list').textContent,/已回答/);
  assert.ok(f.node('questions-list').textContent.includes('<b>safe text</b>'));
  assert.ok(!descendants(f.node('questions-list')).some(node=>node.tagName==='B'));
  assert.equal(f.state.questions.length,1);selectSession(f.state,{id:'b'});assert.deepEqual(f.state.questions,[]);
});


test('question controls disable for budget and review and state fallback announces one pending card',()=>{
  for(const flag of ['budget_exhausted','needs_review']){
    const f=fixture();f.state.data.controls={[flag]:true};f.render();
    assert.equal(button(f,'提交回答').disabled,true,flag);
    assert.equal(button(f,'取消问题').disabled,true,flag);
    assert.ok(inputs(f).every(input=>input.disabled));
  }
  const f=fixture();f.state.questions=[];
  f.state.data.pending_question=f.value;f.node('questions-panel').scrollIntoView=()=>{};
  f.render();assert.equal(f.node('questions-panel').hidden,false);
  assert.equal(f.node('question-chip').textContent,'等待回答');
  assert.equal(descendants(f.node('questions-list')).filter(node=>node.className==='question-card').length,1);
});

test('new pending question announces and scrolls once without replacing the live form region',()=>{
  const f=fixture(),next=record();next.id='q2';f.state.questions.push(next);
  f.state.data.pending_question_id='q2';f.state.data.session.pending_question_id='q2';f.state.data.pending_question=next;
  let scrolls=0;
  Node.prototype.scrollIntoView=function(options){scrolls++;assert.equal(this.className,'question-title');assert.deepEqual(options,{block:'start'});};
  try{
    f.render();assert.equal(scrolls,1);
    assert.match(f.node('questions-announcement').textContent,/新的结构化问题/);
    f.render();assert.equal(scrolls,1);
  }finally{delete Node.prototype.scrollIntoView;}
});

test('new question announces and shows urgency while history is held without stealing scroll or focus',()=>{
  const f=fixture(),next={...record(),id:'q2'};
  f.state.questions.push(next);f.state.data.pending_question_id=next.id;
  const originalFocus=Node.prototype.focus;
  Node.prototype.focus=()=>assert.fail('question stole focus');
  Node.prototype.scrollIntoView=()=>assert.fail('question scrolled away from history');
  try{
    f.render({autoScroll:false});
    assert.match(f.node('questions-announcement').textContent,/新的结构化问题/);
    assert.equal(f.node('question-chip').textContent,'等待回答');
    assert.match(f.node('question-chip').className,/is-warn/);
    assert.equal(f.node('questions-panel').hidden,false);
    f.render({autoScroll:true}); // returning to live does not replay the announcement/scroll
  }finally{Node.prototype.focus=originalFocus;delete Node.prototype.scrollIntoView;}
});

test('single native option and pure text answers normalize distinctly and clear custom draft',async()=>{
  const single=fixture(record('single_choice')),radios=inputs(single,'radio');
  const text=descendants(single.node('questions-list')).find(node=>node.tagName==='TEXTAREA');
  text.value='draft that would be ignored';text.oninput();
  const option=radios.find(input=>input.value==='opt_2');option.checked=true;option.onchange();
  assert.equal(text.value,'');
  await button(single,'提交回答').onclick();
  assert.deepEqual(single.answers[0].answer,{text:null,option_ids:['opt_2']});
  const pure=record('text');
  assert.deepEqual(normalizeQuestionAnswer(pure,{mode:'text',text:'literal answer'}),{text:'literal answer',option_ids:[]});
  const noninteractive=record('text');noninteractive.status='needs_input';
  const f=fixture(noninteractive);
  assert.ok(f.node('questions-list').textContent.includes('非交互会话需要用户输入'));
  assert.ok(f.node('questions-list').textContent.includes('non_interactive'));
});

test('resolved questions sort chronologically ascending, auto-collapse, preserve open state, and group >= 3',()=>{
  const q1={...record('text'),id:'q1',status:'answered',created_at:'2026-12-08T13:00:00Z',
    request:{...record('text').request,question:'First question'},answer:{answer_id:'a1',answer:{text:'First answer',option_ids:[]}}};
  const q2={...record('text'),id:'q2',status:'answered',created_at:'2026-12-08T13:05:00Z',
    request:{...record('text').request,question:'Second question'},answer:{answer_id:'a2',answer:{text:'Second answer',option_ids:[]}}};
  const q3={...record('text'),id:'q3',status:'pending',created_at:'2026-12-08T13:10:00Z',
    request:{...record('text').request,question:'Active question'}};
  // Core returns newest-first (rowid DESC).
  const sorted=sortQuestionsChronologically([q3,q2,q1],'q3');
  assert.deepEqual(sorted.map(q=>q.id),['q1','q2','q3']);
  // Without timestamps, reverse Core DESC order restores rowid ASC with pending last.
  const noTs=sortQuestionsChronologically([{...q2,created_at:undefined,request:{kind:'text',question:'b'}},{...q1,created_at:undefined,request:{kind:'text',question:'a'}}],null);
  assert.deepEqual(noTs.map(q=>q.id),['q1','q2']);

  const f=fixture(q3);
  f.state.data.pending_question_id='q3';f.state.data.session.pending_question_id='q3';
  f.state.questions=[q3,q2,q1];
  f.render({autoScroll:false});
  const list=f.node('questions-list');
  const cards=descendants(list).filter(n=>n.dataset?.questionId);
  assert.deepEqual(cards.map(n=>n.dataset.questionId),['q1','q2','q3']);
  assert.equal(cards[0].tagName,'DETAILS');
  assert.equal(cards[0].open,false,'resolved card defaults collapsed');
  assert.equal(cards[1].tagName,'DETAILS');
  assert.equal(cards[1].open,false);
  assert.equal(cards[2].tagName,'ARTICLE','active pending card stays expanded');

  // Expanding a resolved card persists across re-render (e.g. busy toggle).
  cards[0].open=true;cards[0].ontoggle();
  f.state.busy.add('other');f.render({autoScroll:false});
  const after=descendants(list).filter(n=>n.dataset?.questionId);
  assert.equal(after[0].open,true,'expanded resolved card stays open');
  assert.equal(after[1].open,false);

  // 3+ resolved questions collapse into a single history group by default.
  const q0={...q1,id:'q0',created_at:'2026-12-08T12:55:00Z',request:{kind:'text',question:'Zeroth question'}};
  f.state.questions=[q3,q2,q1,q0];
  f.render({autoScroll:false});
  const group=descendants(list).find(n=>n.className==='questions-history-group');
  assert.ok(group,'3 resolved questions wrap in a collapsed history group');
  assert.equal(group.tagName,'DETAILS');
  assert.equal(group.open,false);
  assert.match(group.textContent,/历史提问（3 条）/);
});
