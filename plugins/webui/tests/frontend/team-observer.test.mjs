import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {Node,doc,descendants} from './fake-dom.mjs';
import {createState,selectSession,context} from '../../static/state.mjs';
import {createTeamView} from '../../static/views/team.mjs';
import {createRpc} from '../../static/rpc.mjs';

const observe = 'team.member.observe';
const roster = [{id:'leader',name:'Leader',role:'leader'}, {id:'a',name:'Alpha',role:'member'}, {id:'b',name:'Beta',role:'member'}];
const message = (id, content, truncated = false) => ({id,content,truncated,role:'assistant',created_at:'2026-11-24T04:00:00Z'});
const dto = ({member='a',session='parent',messages=[],next=null,runs=[],tools=[]}={}) => ({session_id:session,
  member:{id:member,name:roster.find(item=>item.id===member)?.name,status:'active'}, history:{messages,before_message_id:next},runs,tools});
const ids = ['activity','activity-icon','activity-label','title','state','member','status','freshness','history','runs','tools','older','newer','latest','refresh','close','back','steps'];
function fakeClock() {
  let now = 0, id = 0;
  const tasks = new Map();
  return {
    setTimeout(fn, ms) { tasks.set(++id, {fn, at:now+ms}); return id; },
    clearTimeout(key) { tasks.delete(key); },
    tick(ms) {
      const end = now+ms;
      for (;;) {
        const next = [...tasks].sort((a,b)=>a[1].at-b[1].at).find(([,t])=>t.at<=end);
        if (!next) break;
        const [key, {fn, at}] = next;
        tasks.delete(key); now = at; fn();
      }
      now = end;
    },
    count:()=>tasks.size,
  };
}
function fixture({capability=true,lifecycle='active',onUnauthorized,nonModal=false}={}) {
  const nodes = new Map(ids.map(id=>['team-observer-'+id,new Node(id==='member'?'select':'div')]));
  const dialog = new Node('dialog'), cards = new Node('ul');
  dialog.open=false;
  dialog.showCount=0; dialog.showModalCount=0;
  if (nonModal) dialog.show=()=>{dialog.showCount++; dialog.open=true;};
  dialog.showModal=()=>{dialog.showModalCount++; dialog.open=true;};
  dialog.close=()=>{dialog.open=false;dialog.dispatch('close');};
  nodes.set('team-member-observer',dialog);
  nodes.set('settings-team-members',cards);
  nodes.set('settings-team-refresh',new Node('button'));
  cards.querySelectorAll=selector=>descendants(cards).filter(node=>'.'+node.className===selector);
  globalThis.document={...doc,getElementById:id=>nodes.get(id)??null};
  const get=id=>nodes.get('team-observer-'+id);
  Object.defineProperty(get('member'),'options',{get(){return this.children;}});
  const state=createState();
  state.authenticated=true; state.workspaceId='w';
  state.capabilities=new Set(['team.get','team.message.list',...(capability?[observe]:[])]);
  selectSession(state,{id:'parent'}); state.data={metadata:{lifecycle}};
  const reads=[], operations=[], notices=[], clock=fakeClock();
  const team=createTeamView(state,{clock,onUnauthorized,onStatus:msg=>notices.push(msg),rpc:{call(method,params){
    operations.push({method,params});
    if(method==='team.get') return Promise.resolve({session_id:params.session_id,members:roster});
    if(method==='team.message.list') return Promise.resolve([]);
    if(method==='team.completion.report') return Promise.resolve({untrusted_report:'full report body',report_truncated:false});
    assert.equal(method,observe);
    return new Promise((resolve,reject)=>reads.push({params,resolve,reject}));
  }}});
  team.syncSession();
  return {team,dialog,state,reads,operations,notices,clock,get,entry:id=>cards.querySelectorAll('.team-member-observe').find(node=>node.dataset.memberId===id)};
}
const settle=()=>new Promise(resolve=>setImmediate(resolve));
const expected=(member,before)=>({session_id:'parent',member_id:member,limit:64,...(before?{before_message_id:before}:{})});

test('capability and member gating; opening an archived member reads only that member and preserves parent state', async()=>{
  const f=fixture({capability:false,lifecycle:'archived'}); await f.team.load();
  assert.equal(f.entry('a'),undefined);
  f.state.capabilities.add(observe); f.team.syncSession(); await f.team.load();
  assert.equal(f.entry('leader'),undefined); assert.ok(f.entry('a')); assert.ok(f.entry('b'));
  assert.equal(f.reads.length,0);
  f.state.drafts.set('parent','untouched'); const original={session:f.state.session,messages:f.state.messages,approvals:f.state.approvals};
  f.entry('a').onclick();
  assert.deepEqual(f.reads.map(item=>item.params),[expected('a')]);
  assert.equal(f.dialog.open,true); assert.equal(f.get('close').focused,true);
  assert.deepEqual(f.get('member').options.map(item=>item.value),['a','b']);
  f.reads[0].resolve(dto()); await settle();
  assert.equal(f.get('history').textContent,'暂无消息');
  let cancelled=false;
  f.dialog.dispatch('cancel',{preventDefault(){cancelled=true;}});
  assert.equal(cancelled,true); assert.equal(f.dialog.open,false); assert.equal(f.entry('a').focused,true);
  for(const [key,val] of Object.entries(original)) assert.equal(f.state[key],val);
  assert.equal(f.state.drafts.get('parent'),'untouched');
  assert.deepEqual(f.operations.slice(-1).map(item=>item.method),[observe]);
});

test('read-only steps page keeps exact reported totals, paginates and fences a switched run', async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  const runs=[{run_id:'first',step_usage:{prepared:21,reported:1}},{run_id:'second',step_usage:{prepared:1,reported:0}},{run_id:'legacy',status:'failed',step_usage:null}];
  f.reads[0].resolve(dto({runs})); await settle();
  const buttons=()=>descendants(f.get('runs')).filter(node=>node.className==='team-observer-run-steps');
  assert.equal(buttons().length,0); // A Core advertising only the original contract.
  f.state.capabilities.add(observe+'.steps');
  const latestPage=dto({runs,messages:[message('current','latest')],next:'current'});
  f.get('refresh').onclick(); f.reads.at(-1).resolve(latestPage); await settle();
  assert.equal(buttons().length,3);
  assert.equal(buttons()[2].textContent,'查看失败记录');
  const step=(index,status,reported_total_tokens)=>({index,status,reported_total_tokens,created_at:'2026-11-24T04:00:00Z',completed_at:null});
  const page=(run_id,steps,next_after_step=null)=>({session_id:'parent',member_id:'a',run_id,steps,next_after_step});
  const panel=f.get('steps'), control=name=>descendants(panel).find(node=>node.tagName==='BUTTON' && node.textContent===name);
  buttons()[0].onclick();
  assert.deepEqual(f.reads.at(-1).params,{session_id:'parent',member_id:'a',run_id:'first',limit:20});
  f.reads.at(-1).resolve(page('first',[
    {...step(1,'responded','18446744073709551615'),completed_at:'2026-11-24T04:00:00.250Z',
      reported_prompt_tokens:'100',reported_completion_tokens:'5',reported_cached_tokens:'30'},
    {...step(2,'responded','2'),reported_prompt_tokens:'300'},step(3,'failed',null)],3)); await settle();
  assert.match(panel.textContent,/本页已报总 token 小计 18446744073709551617（2\/3 步有报告）/);
  assert.match(panel.textContent,/本页缓存命中\/输入 token 30\/100（30\.0%），有成对计数 1\/3 步/);
  assert.match(panel.textContent,/准备至回执 250 ms.*准备至回执的平均输出速率 20\.0 token\/秒/);
  assert.match(panel.textContent,/已收到回复.*回执报告总 token 18446744073709551615/);
  control('下一页步骤').onclick();
  assert.equal(f.reads.at(-1).params.after_step,3);
  f.reads.at(-1).resolve(page('first',[step(4,'prepared',null),
    {...step(5,'responded','0'),reported_prompt_tokens:'12',reported_cached_tokens:'0',reported_completion_tokens:'0',
      completed_at:'2026-11-24T04:00:01Z'}])); await settle();
  assert.match(panel.textContent,/本页已报总 token 小计 0（1\/2 步有报告）/);
  assert.match(panel.textContent,/0\/12（0\.0%），有成对计数 1\/2 步/);
  assert.match(panel.textContent,/准备至回执的平均输出速率 0\.0 token\/秒/);
  assert.match(panel.textContent,/尚无用量回执/); assert.equal(control('下一页步骤'),undefined);
  control('上一页步骤').onclick(); const late=f.reads.at(-1); assert.equal(late.params.after_step,undefined);
  const olderWhileReading=f.get('older').getAttribute('aria-disabled');
  f.get('older').onclick();
  buttons()[1].onclick(); assert.equal(f.reads.at(-1),late); // The newest intent shares the one physical RPC slot.
  late.resolve(page('first',[step(1,'responded','999')])); await settle();
  assert.equal(f.reads.at(-1).params.run_id,'second');
  const failure={record_id:'failed-receipt',kind:'http',code:'http_status',http_status:429};
  f.reads.at(-1).resolve({...page('second',[{...step(1,'failed',null),failure}]),
    record:{status:'failed',task_id:'task-evidence',failure:{...failure,record_id:'second'}}}); await settle();
  assert.match(panel.textContent,/运行终态 · 记录 ID second.*已记录失败.*回执未报告总 token/);
  assert.match(panel.textContent,/关联任务 task-evidence.*步骤回执 · 记录 ID failed-receipt.*http_status.*HTTP 429/);
  assert.match(panel.textContent,/本页已报总 token 小计 不可得（0\/1 步有报告）/);
  assert.match(panel.textContent,/本页缓存命中\/输入 token 不可得，有成对计数 0\/1 步/);
  assert.doesNotMatch(panel.textContent,/first|999/);
  const beforePoll=f.reads.length; f.clock.tick(14_000);
  assert.equal(f.reads.length,beforePoll+1,'latest member page must still poll after switching runs');
  assert.deepEqual(f.reads.at(-1).params,expected('a'));
  assert.equal(olderWhileReading,'true');
  f.reads.at(-1).resolve(latestPage); await settle();
  const older=f.get('older').onclick();
  assert.deepEqual(f.reads.at(-1).params,expected('a','current'));
  f.reads.at(-1).resolve(dto({runs,messages:[message('past','earlier message')]})); await older;
  assert.match(f.get('history').textContent,/earlier message/);
  control('刷新步骤').onclick(); f.reads.at(-1).reject({code:-32021}); await settle();
  assert.match(panel.textContent,/不在此成员最近十次/); assert.equal(f.dialog.open,true);
  control('刷新步骤').onclick(); f.reads.at(-1).reject({status:403}); await settle();
  assert.equal(f.dialog.open,false); assert.equal(panel.hidden,true); assert.match(f.notices.at(-1),/没有权限/);
});

test('member run detail exposes the full completion report when capable', async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.state.capabilities.add(observe+'.steps');
  f.state.capabilities.add('team.completion.report');
  f.reads[0].resolve(dto({runs:[{run_id:'run',status:'completed',step_usage:{prepared:1,reported:0}}]})); await settle();
  const button=descendants(f.get('runs')).find(node=>node.className==='team-observer-run-steps');
  assert.ok(button);
  button.onclick();
  f.reads.at(-1).resolve({session_id:'parent',member_id:'a',run_id:'run',steps:[],next_after_step:null,
    record:{status:'completed',completion_id:'completion-1'}}); await settle();
  const report=descendants(f.get('steps')).find(node=>node.className==='team-observer-report');
  assert.ok(report,'the run detail must expose the report entry');
  report.open=true; report.dispatch('toggle'); await settle();
  const call=f.operations.find(operation=>operation.method==='team.completion.report');
  assert.deepEqual(call.params,{session_id:'parent',completion_id:'completion-1'});
  assert.match(report.textContent,/full report body/);
});

test('one page at a time, latest and same-page refresh; exact safe field rendering',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  const latest=Array.from({length:64},(_,i)=>message('m'+i,i===0?'<img src=x onerror=alert(1)>':'latest-'+i,i===0));
  f.reads[0].resolve(dto({messages:latest,next:'m0',runs:[{run_id:'run',status:'completed',steps:10_000,requests:10_000,active_ms:null,usage_tokens:12,
    dispatch_attempt:2,step_usage:{prepared:10_000,reported:9_999},input:'PRIVATE'}, {run_id:'old',steps:0,finished_at:'2026-11-24T04:00:00Z',step_usage:null}],
    tools:[{run_id:'run',name:'kb.search',status:'completed',params:'PRIVATE',output:'PRIVATE'}]})); await settle();
  assert.equal(f.get('history').children.length,64);
  assert.match(f.get('history').textContent,/<img src=x onerror=alert\(1\)>.*正文已截断/);
  assert.equal(descendants(f.get('history')).some(node=>node.tagName==='IMG'),false);
  assert.match(f.get('runs').textContent,/步骤：0 · 请求：不可得 · 工具调用：不可得 · 活跃耗时 \(ms\)：不可得/);
  assert.match(f.get('runs').children[0].textContent,/第 2 次任务派发.*9999\/10000（99\.99%）.*末次结算总 token 12/);
  assert.match(f.get('runs').children[1].textContent,/逐步用量记录不可得.*末次结算总 token 未报告/);
  assert.match(f.get('tools').textContent,/kb\.search/);
  assert.doesNotMatch(f.get('tools').textContent+f.get('runs').textContent,/PRIVATE/);
  const paged=f.get('older').onclick();
  assert.deepEqual(f.reads[1].params,expected('a','m0'));
  f.reads[1].resolve(dto({messages:[message('old','earliest')]})); await paged;
  assert.match(f.get('status').textContent,/较早一页/);
  assert.equal(f.get('history').children.length,1);
  assert.doesNotMatch(f.get('history').textContent,/latest/);
  assert.equal(f.get('older').getAttribute('aria-disabled'),'true');
  const refreshed=f.get('refresh').onclick();
  assert.deepEqual(f.reads[2].params,expected('a','m0'));
  f.reads[2].resolve(dto({messages:[message('middle','refreshed page')],next:'middle'})); await refreshed;
  const oldest=f.get('older').onclick();
  assert.deepEqual(f.reads.at(-1).params,expected('a','middle'));
  f.reads.at(-1).resolve(dto({messages:[message('old','earliest')]})); await oldest;
  const middle=f.get('newer').onclick();
  assert.deepEqual(f.reads.at(-1).params,expected('a','m0'));
  f.reads.at(-1).resolve(dto({messages:[message('middle','refreshed page')],next:'middle'})); await middle;
  const newerRead=f.get('newer').onclick();
  assert.deepEqual(f.reads.at(-1).params,expected('a'));
  f.reads.at(-1).resolve(dto({messages:[message('new','new latest')]})); await newerRead;
  assert.equal(f.get('newer').getAttribute('aria-disabled'),'true');
  assert.match(f.get('history').textContent,/new latest/);
  assert.doesNotMatch(f.get('history').textContent,/earliest/);
  assert.equal(f.get('latest').getAttribute('aria-disabled'),'true');
});

test('rejects wrong DTO scope and contract overflow; stale selection cannot render', async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.get('member').value='b'; f.get('member').onchange(); f.clock.tick(150);
  assert.equal(f.reads.length,1);
  f.reads[0].resolve(dto({messages:[message('x','late alpha')]})); await settle();
  assert.equal(f.get('history').textContent,'');
  assert.deepEqual(f.reads[1].params,expected('b'));
  f.reads[1].resolve(dto({member:'a',messages:[message('x','cross-member')]})); await settle();
  assert.match(f.get('status').textContent,/不符合/);
  for(const malformed of [dto({member:'b',session:'other'}),dto({member:'b',messages:Array.from({length:65},(_,i)=>message(String(i),'overflow'))}),dto({member:'b',messages:[message('big','你'.repeat(11_000))]})]){
    const refreshed=f.get('refresh').onclick(); f.reads.at(-1).resolve(malformed); await refreshed;
    assert.match(f.get('status').textContent,/不符合/);
  }
  const refreshed=f.get('refresh').onclick();
  f.reads.at(-1).resolve(dto({member:'b',messages:[message('b1','valid beta')]})); await refreshed;
  assert.match(f.get('history').textContent,/valid beta/);
});

test('clears the modal and discards late content across every scope change', async()=>{
  const changes = [
    f=>selectSession(f.state,{id:'other'}),
    f=>{selectSession(f.state,{id:'other'});selectSession(f.state,{id:'parent'});},
    f=>{f.state.workspaceId='other';},
    f=>{f.state.authenticated=false;},
    f=>{f.state.sessionLifecycleRevocation={...context(f.state),lifecycle:'deleted'};},
    f=>{f.state.capabilities.delete(observe);},
    f=>{f.get('close').onclick();},
  ];
  for(const mutate of changes){
    const f=fixture(); await f.team.load(); f.entry('a').onclick();
    mutate(f); f.team.syncSession();
    assert.equal(f.dialog.open,false);
    assert.equal(f.get('member').options.length,0);
    f.reads[0].resolve(dto({messages:[message('old','late content')]})); await settle();
    assert.equal(f.get('history').textContent,'');
    assert.equal(f.get('status').textContent,'');
  }
});

test('not found, deleted and denied close with different notices; read errors remain retryable', async()=>{
  for(const [error, copy] of [[{code:-32021},/不存在/],[{data:{code:'team_observe_session_deleted'}},/已删除/],[{status:403},/没有权限/],[{code:-32012},/没有权限/]]){
    const f=fixture(); await f.team.load(); f.entry('a').onclick();
    f.reads[0].reject(error); await settle();
    assert.equal(f.dialog.open,false); assert.match(f.notices.at(-1),copy);
  }
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.reads[0].reject(new Error('PRIVATE SERVER DETAILS')); await settle();
  assert.equal(f.dialog.open,true); assert.match(f.get('status').textContent,/读取失败/);
  assert.doesNotMatch(f.get('status').textContent,/PRIVATE/);
  const refreshing=f.get('refresh').onclick(); assert.deepEqual(f.reads[1].params,expected('a'));
  f.reads[1].resolve(dto()); await refreshing;
  assert.equal(f.get('history').textContent,'暂无消息');
});

const activity = (extra={})=>({session_id:'parent',member_id:'a',kind:'run',...extra});

test('aggregates only targeted activity; while reading, keeps a single follow-up and never projects events',async()=>{
  const f=fixture(); await f.team.load();
  f.team.noteActivity(activity()); f.clock.tick(1000); assert.equal(f.reads.length,0);
  f.entry('a').onclick(); f.reads[0].resolve(dto()); await settle();
  for (const payload of [activity({session_id:'other'}),activity({member_id:'b'}),activity({member_id:undefined}),activity({kind:'mode'})]) f.team.noteActivity(payload);
  f.clock.tick(701); assert.equal(f.reads.length,1);
  for (const kind of ['run','tool','completion','member','dispatch','message']) {
    f.team.noteActivity(activity({kind, content:'not from the read'})); f.clock.tick(100);
  }
  assert.equal(f.clock.count(),1); assert.equal(f.reads.length,1);
  f.clock.tick(100); assert.equal(f.reads.length,2);
  assert.doesNotMatch(f.get('history').textContent,/not from the read/);
  f.team.noteActivity(activity()); f.clock.tick(700);
  f.team.noteActivity(activity()); f.clock.tick(700);
  assert.equal(f.reads.length,2);
  f.reads[1].resolve(dto()); await settle(); assert.equal(f.reads.length,3);
  f.reads[2].resolve(dto({messages:[message('verified','confirmed by the read')]})); await settle();
  assert.match(f.get('history').textContent,/confirmed by the read/);
  assert.equal(f.clock.count(),1);
  assert.deepEqual(f.operations.slice(-3).map(op=>op.method),[observe,observe,observe]);
});

test('periodic HTTP recovers a lost notification; old pages remain stable and only hint latest',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.reads[0].resolve(dto({messages:[message('n1','first')]})); await settle();
  f.clock.tick(13_999); assert.equal(f.reads.length,1);
  f.clock.tick(1); assert.equal(f.reads.length,2);
  f.reads[1].resolve(dto({messages:[message('n2','lost notification')], next:'n2'})); await settle();
  assert.match(f.get('history').textContent,/lost notification/);
  const older=f.get('older').onclick();
  f.reads[2].resolve(dto({messages:[message('n1','stable older')]})); await older;
  f.team.noteActivity(activity({kind:'message'})); f.clock.tick(45_000);
  assert.equal(f.clock.count(),0); assert.equal(f.reads.length,3);
  assert.match(f.get('history').textContent,/stable older/);
  assert.match(f.get('freshness').textContent,/有新活动.*最新一页/);
  const manual=f.get('refresh').onclick();
  assert.deepEqual(f.reads[3].params,expected('a','n2'));
  f.reads[3].resolve(dto({messages:[message('n1','stable older')]})); await manual;
  assert.match(f.get('freshness').textContent,/有新活动/);
  const latest=f.get('latest').onclick();
  assert.deepEqual(f.reads[4].params,expected('a'));
  f.reads[4].resolve(dto({messages:[message('n3','actual latest')]})); await latest;
  assert.match(f.get('history').textContent,/actual latest/); assert.equal(f.get('freshness').hidden,true);
});

test('A/B/A clears prior content, never overlaps reads, and collapses a queued member selection',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.reads[0].resolve(dto({messages:[message('a1','shown alpha')]})); await settle();
  f.get('refresh').onclick();
  const select=id=>{ f.get('member').value=id; f.get('member').onchange(); };
  select('b'); assert.equal(f.get('history').textContent,''); f.clock.tick(150);
  select('a'); f.clock.tick(150);
  assert.equal(f.reads.length,2);
  f.reads[1].resolve(dto({messages:[message('a2','invalid old intent')]})); await settle();
  assert.equal(f.get('history').textContent,'');
  assert.deepEqual(f.reads.map(read=>read.params),[expected('a'),expected('a'),expected('a')]);
  f.reads[2].resolve(dto({messages:[message('a3','latest alpha intent')]})); await settle();
  assert.match(f.get('history').textContent,/latest alpha intent/);
  select('b'); f.clock.tick(80); select('a'); f.clock.tick(149);
  assert.equal(f.reads.length,3); f.clock.tick(1);
  assert.deepEqual(f.reads[3].params,expected('a'));
  f.get('close').onclick(); assert.equal(f.clock.count(),0);
  f.reads[3].resolve(dto({messages:[message('a4','late after close')]})); await settle();
  assert.equal(f.get('history').textContent,''); assert.equal(f.clock.count(),0);
});

test('disconnect clears records, HTTP fallback retains an old cursor, and WS reconnect rereads it',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.reads[0].resolve(dto({messages:[message('n2','newest')],next:'n2'})); await settle();
  const older=f.get('older').onclick();
  f.reads[1].resolve(dto({messages:[message('n1','old snapshot')]})); await older;
  f.state.connectionEpoch++; f.team.syncSession();
  assert.equal(f.dialog.open,true); assert.equal(f.get('member').value,'a');
  assert.equal(f.get('history').textContent,''); assert.match(f.get('freshness').textContent,/连接待确认/);
  f.clock.tick(1999); assert.equal(f.reads.length,2);
  f.clock.tick(1); assert.deepEqual(f.reads[2].params,expected('a','n2'));
  f.reads[2].resolve(dto({messages:[message('n1','HTTP stayed usable')]})); await settle();
  assert.match(f.get('history').textContent,/HTTP stayed usable/); assert.equal(f.get('freshness').hidden,true);
  f.state.connectionEpoch++; f.team.syncSession(); f.team.reconnectObservation();
  assert.equal(f.get('history').textContent,''); assert.deepEqual(f.reads[3].params,expected('a','n2'));
  f.clock.tick(14_000); assert.equal(f.reads.length,4);
  f.reads[3].resolve(dto({messages:[message('n1','WS confirmed read')]})); await settle();
  assert.match(f.get('history').textContent,/WS confirmed read/);
  assert.match(f.get('status').textContent,/较早一页/); assert.equal(f.clock.count(),0);
});

test('known activity on older history survives a reconnect until latest is read',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.reads[0].resolve(dto({messages:[message('n2','newest')],next:'n2'})); await settle();
  f.get('older').onclick(); f.reads[1].resolve(dto({messages:[message('n1','older')]})); await settle();
  f.team.noteActivity(activity());
  assert.match(f.get('freshness').textContent,/有新活动/);
  f.state.connectionEpoch++; f.team.syncSession();
  assert.equal(f.get('history').textContent,'');
  f.state.connectionEpoch++; f.team.syncSession(); f.team.reconnectObservation();
  assert.deepEqual(f.reads[2].params,expected('a','n2'));
  f.reads[2].resolve(dto({messages:[message('n1','older after reconnect')]})); await settle();
  f.clock.tick(60_000); assert.equal(f.reads.length,3);
  assert.match(f.get('freshness').textContent,/有新活动/);
  f.get('latest').onclick(); assert.deepEqual(f.reads[3].params,expected('a'));
  f.reads[3].resolve(dto({messages:[message('n3','now latest')]})); await settle();
  assert.equal(f.get('freshness').hidden,true);
});

for (const [button, cursor, recover] of [['older','n2','socket'],['latest',null,'http']]) {
  test(`connection loss honors a pending ${button} click via ${recover}`,async()=>{
    const f=fixture(); await f.team.load(); f.entry('a').onclick();
    f.reads[0].resolve(dto({messages:[message('n2','latest page')],next:'n2'})); await settle();
    if (button === 'latest') {
      f.get('older').onclick(); f.reads[1].resolve(dto()); await settle();
    }
    f.get(button).onclick(); const pending=f.reads.at(-1), count=f.reads.length;
    assert.deepEqual(pending.params,expected('a',cursor));
    f.state.connectionEpoch++; f.team.syncSession();
    if (recover === 'socket') {
      f.state.connectionEpoch++; f.team.syncSession(); f.team.reconnectObservation();
    } else f.clock.tick(2000);
    assert.equal(f.reads.length,count); // Old read still occupies the sole physical slot.
    pending.resolve(dto({messages:[message('discard','discarded response')]})); await settle();
    assert.equal(f.get('history').textContent,'');
    assert.equal(f.reads.length,count+1); assert.deepEqual(f.reads.at(-1).params,expected('a',cursor));
    f.reads.at(-1).resolve(dto({messages:[message('fresh','recovered intent')]})); await settle();
    assert.match(f.get('history').textContent,/recovered intent/);
    assert.match(f.get('status').textContent,cursor ? /较早一页/ : /最新一页/);
  });
}

test('current observer HTTP 401 reaches the auth handler; obsolete 401 and local RPC closure do not',async()=>{
  const failure=await createRpc(async()=>new Response(null,{status:401})).call(observe,expected('a')).catch(error=>error);
  assert.equal(failure.status,401);
  const seen=[];
  const f=fixture({onUnauthorized:error=>{seen.push(error); f.state.authenticated=false; f.team.clear();}});
  await f.team.load(); f.entry('a').onclick();
  f.state.connectionEpoch++; f.team.reconnectObservation();
  f.reads[0].reject(failure); await settle();
  assert.deepEqual(seen,[]); assert.equal(f.dialog.open,true);
  f.reads[1].resolve(dto()); await settle();
  f.clock.tick(14_000); f.reads[2].reject(failure); await settle();
  assert.deepEqual(seen,[failure]); assert.equal(f.state.authenticated,false);
  assert.equal(f.dialog.open,false); assert.equal(f.clock.count(),0);
  assert.equal(f.get('history').textContent,'');

  const g=fixture({onUnauthorized:error=>seen.push(error)}); await g.team.load(); g.entry('a').onclick();
  g.reads[0].reject({code:-32011}); await settle();
  assert.equal(g.dialog.open,false); assert.equal(g.state.authenticated,true);
  assert.match(g.notices.at(-1),/连接已失效/); assert.deepEqual(seen,[failure]);
});

test('disconnect fences an outstanding read; logout discards its pending connection timer and rows',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.state.connectionEpoch++; f.team.syncSession(); f.team.reconnectObservation();
  assert.equal(f.reads.length,1);
  f.reads[0].resolve(dto({messages:[message('n1','old connection data')]})); await settle();
  assert.equal(f.get('history').textContent,''); assert.equal(f.reads.length,2);
  f.reads[1].resolve(dto({messages:[message('new','new connection data')]})); await settle();
  assert.match(f.get('history').textContent,/new connection data/);
  f.state.connectionEpoch++; f.team.syncSession(); assert.equal(f.clock.count(),1);
  f.state.authenticated=false; f.team.clear(); f.clock.tick(45_000);
  assert.equal(f.clock.count(),0); assert.equal(f.reads.length,2); assert.equal(f.dialog.open,false);
  for (const id of ['history','runs','tools','status','freshness']) assert.equal(f.get(id).textContent,'');
});

test('automatic failure marks retained data stale and cannot cause a burst retry loop',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  f.reads[0].resolve(dto({messages:[message('n1','last confirmed')]})); await settle();
  f.team.noteActivity(activity()); f.clock.tick(700);
  f.team.noteActivity(activity()); f.clock.tick(700);
  f.reads[1].reject(new Error('private automatic failure')); await settle();
  assert.equal(f.reads.length,2);
  assert.match(f.get('history').textContent,/last confirmed/);
  assert.match(f.get('freshness').textContent,/已过时/);
  assert.doesNotMatch(f.get('status').textContent,/private/);
  f.team.noteActivity(activity()); f.clock.tick(13_999); assert.equal(f.reads.length,2);
  f.clock.tick(1); assert.equal(f.reads.length,3);
  f.reads[2].resolve(dto()); await settle(); assert.equal(f.get('freshness').hidden,true);
  f.team.noteActivity(activity()); assert.equal(f.clock.count(),1);
  f.get('close').onclick(); f.clock.tick(45_000); assert.equal(f.clock.count(),0); assert.equal(f.reads.length,3);
});

test('subagent session page uses non-modal show(), supports direct member switching, reflects live run status and closes via back button', async()=>{
  const f=fixture({nonModal:true}); await f.team.load();
  f.entry('a').onclick();
  assert.equal(f.dialog.open,true);
  assert.equal(f.dialog.showCount,1); assert.equal(f.dialog.showModalCount,0);
  assert.equal(f.get('title').textContent,'Alpha');
  assert.equal(f.entry('a').textContent,'查看中');
  assert.equal(f.entry('a').getAttribute('aria-current'),'page');
  assert.equal(f.entry('b').textContent,'查看子会话');
  assert.equal(f.entry('b').getAttribute('aria-current'),null);

  // Clicking member B directly while A is still loading fences A and loads B cleanly.
  f.entry('b').onclick();
  assert.equal(f.get('title').textContent,'Beta');
  assert.equal(f.get('member').value,'b');
  assert.equal(f.entry('b').textContent,'查看中');
  assert.equal(f.entry('b').getAttribute('aria-current'),'page');
  assert.equal(f.entry('a').textContent,'查看子会话');
  assert.equal(f.entry('a').getAttribute('aria-current'),null);
  assert.match(f.get('status').textContent,/正在读取子会话/);

  f.reads[0].resolve(dto({member:'a',messages:[message('stale-a','stale A reply')]})); await settle();
  assert.equal(f.get('history').textContent,'');
  assert.equal(f.reads.length,2);
  assert.deepEqual(f.reads[1].params,expected('b'));
  f.reads[1].resolve(dto({
    member:'b',
    messages:[{id:'u1',role:'user',content:'inspect module',truncated:false,created_at:'2026-11-24T04:00:00Z'},message('a1','working on it')],
    runs:[{run_id:'r-live',status:'running',task_id:'t1',dispatch_id:'d1',steps:2,requests:2,tool_calls:1,active_ms:120}],
  })); await settle();
  assert.equal(f.get('state').hidden,false);
  assert.equal(f.get('state').textContent,'运行中');
  assert.match(f.get('state').className,/is-running/);
  assert.match(f.get('history').textContent,/主控.*inspect module/);
  assert.match(f.get('history').textContent,/子智能体.*working on it/);

  f.get('back').onclick();
  assert.equal(f.dialog.open,false);
  assert.equal(f.get('state').hidden,true);
  assert.equal(f.get('title').textContent,'成员子会话');
  assert.equal(f.entry('b').textContent,'查看子会话');
  assert.equal(f.entry('b').getAttribute('aria-current'),null);
});

test('observer back button follows parent approvals without deciding or fetching them', async()=>{
  const f=fixture({nonModal:true}); await f.team.load();
  f.state.data.pending_approval_id='existing';
  f.entry('a').onclick();
  const back=f.get('back');
  assert.equal(back.textContent,'返回主会话处理审批');
  f.reads[0].resolve(dto()); await settle();
  const requests=f.operations.length;
  f.state.data.pending_approval_id=null; f.team.syncSession();
  assert.equal(back.textContent,'返回主会话');
  f.state.data.pending_approval_id='other-member'; f.team.syncSession();
  assert.equal(back.textContent,'返回主会话处理审批');
  assert.equal(f.dialog.open,true);
  back.onclick();
  assert.equal(f.dialog.open,false);
  assert.equal(f.state.data.pending_approval_id,'other-member');
  assert.equal(f.operations.length,requests);
});

test('index.html mounts subagent session page inside chat-section without composer and hides redundant Team sections', ()=>{
  const html=readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  const styles=readFileSync(new URL('../../static/styles.css',import.meta.url),'utf8');
  const chat=html.match(/<main id="chat-section"[^>]*>([\s\S]*?)<\/main>/)?.[1] ?? '';
  const dialog=chat.match(/<dialog id="team-member-observer"[\s\S]*?<\/dialog>/)?.[0] ?? '';
  assert.ok(dialog,'subagent session page must live inside #chat-section');
  assert.match(dialog,/id="team-observer-back"/);
  assert.match(dialog,/子智能体会话只读/);
  assert.doesNotMatch(dialog,/<(?:textarea|input|form)\b|contenteditable/i);
  const backingStart=html.indexOf('<div id="team-internal-backing"');
  assert.ok(backingStart>=0,'redundant Team sections must live inside #team-internal-backing');
  const backingHead=html.slice(backingStart,html.indexOf('>',backingStart)+1);
  assert.match(backingHead,/\bhidden\b/);
  const backing=html.slice(backingStart,html.indexOf('<details id="management-panel"',backingStart));
  assert.match(backing,/id="settings-team-activity-details"/);
  assert.match(backing,/id="settings-team-messages-details"/);
  assert.match(backing,/<summary>能力状态<\/summary>/);
  assert.match(styles,/\.workspace:has\(#team-member-observer\[open\]\)\s+#inspector\{[\s\S]*?display:none/);
});

test('team cards show member model/thinking, drop legacy task queue UI, and settings HTML exposes max_team_members', ()=>{
  const html=readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  const teamJs=readFileSync(new URL('../../static/views/team.mjs',import.meta.url),'utf8');
  const hsJs=readFileSync(new URL('../../static/views/harness-settings.mjs',import.meta.url),'utf8');
  assert.match(html,/id="settings-runtime-max-team-members"/);
  assert.doesNotMatch(html,/id="settings-team-tasks"/);
  assert.match(hsJs,/runtime\.max_team_members/);
  assert.match(teamJs,/settings-team-member-model/);
});

test('member activity keeps three recent rows, preserves expansion on refresh and stops on stale reads',async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  const run={run_id:'r',status:'running',truncated:false,steps:[]};
  const add=index=>run.steps.push({index,status:'responded',created_at:'2026-11-24T04:00:01Z',
    completed_at:null,finish_reason:null,content:'work-'+index,reasoning_content:null,
    content_truncated:false,reasoning_truncated:false,truncated:false,tools:[]});
  for(let i=1;i<=6;i++)add(i);
  const page=()=>dto({runs:[{run_id:'r',status:'running'}],messages:[{...message('u','check'),role:'user',run}]});
  const find=cls=>descendants(f.get('history')).find(n=>n.className===cls);
  f.reads[0].resolve(page()); await settle();
  const tail=find('team-observer-run-steps-timeline'),details=find('turn-work-details');
  assert.equal(details.open,false);
  assert.equal(tail.children.length,3);
  assert.match(tail.textContent,/work-4.*work-6/);
  assert.doesNotMatch(tail.textContent,/work-3/);
  assert.equal(f.get('activity').hidden,false);
  assert.equal(f.get('activity-label').textContent,'正在运行…');
  const sweep=f.get('activity-icon').children[0];
  details.open=true;details.ontoggle();
  assert.equal(find('turn-work-body').children.length,6);
  add(7);f.clock.tick(14000);f.reads[1].resolve(page());await settle();
  assert.equal(find('turn-work-details').open,true);
  assert.equal(find('turn-work-body').children.length,7);
  assert.equal(f.get('activity-icon').children[0],sweep);
  f.clock.tick(14000);f.reads[2].reject(new Error('offline'));await settle();
  assert.equal(f.get('activity').hidden,true);
});

test('tool-only member steps count visible cards and keep the execution frontier in view',async()=>{
  const f=fixture();await f.team.load();f.entry('a').onclick();
  const time='2026-11-24T04:00:01Z';
  const tools=Array.from({length:6},(_,i)=>({
    provider_tool_id:'call-'+i,name:'file_read',arguments:JSON.stringify({path:'note-'+i+'.txt'}),
    result:i<3?'done':null,status:i<3?'completed':'pending',effect:null,created_at:time,
    started_at:null,finished_at:null,arguments_truncated:false,result_truncated:false,
  }));
  const run={run_id:'jobs',status:'running',truncated:false,steps:[{
    index:1,status:'responded',created_at:time,completed_at:time,finish_reason:'tool_calls',
    content:'',reasoning_content:null,content_truncated:false,reasoning_truncated:false,truncated:false,tools,
  }]};
  f.reads[0].resolve(dto({messages:[{...message('u','inspect'),role:'user',run}]}));await settle();
  const rows=descendants(f.get('history'));
  assert.match(rows.find(n=>n.className==='turn-work-label').textContent,/共 6 步/);
  const tail=rows.find(n=>n.className==='team-observer-run-steps-timeline');
  assert.equal(tail.children.length,3);
  tail.children.forEach((node,i)=>assert.ok(node.textContent.includes('note-'+(i+1)+'.txt')));
  assert.doesNotMatch(tail.textContent,/note-4|note-5/);
});

test('failure without a step remains with its run, isolated from the next turn and model messages',async()=>{
  const f=fixture();await f.team.load();f.entry('a').onclick();
  const failure={record_id:'e',kind:'http',code:'http_status',http_status:429};
  const run={run_id:'r',status:'failed',failure,steps:[],truncated:false};
  const messages=[{...message('u','job'),role:'user',run},message('a','next answer')];
  const data=dto({messages,runs:[{run_id:'r',status:'failed'}]});
  const original=JSON.stringify(data);
  f.reads[0].resolve(data);await settle();
  const history=f.get('history');
  assert.match(history.textContent,/job.*本轮运行失败.*HTTP 429.*next answer/);
  assert.equal(descendants(history).filter(n=>n.className==='run-notice is-error').length,1);
  assert.equal(f.get('activity').hidden,true);
  assert.equal(f.state.messages.size,0);
  assert.equal(JSON.stringify(data),original);
  run.failure={record_id:'e',kind:'cancelled',code:'member_stopped'};
  f.clock.tick(14000);f.reads[1].resolve(data);await settle();
  assert.match(history.textContent,/运行已停止/);
  assert.doesNotMatch(history.textContent,/本轮运行失败/);
});

test('member history renders durable run steps with the main reasoning and tool card components', async()=>{
  const f=fixture(); await f.team.load(); f.entry('a').onclick();
  const run={run_id:'run-1',status:'completed',truncated:false,steps:[
    {index:1,status:'responded',created_at:'2026-11-24T04:00:01Z',completed_at:'2026-11-24T04:00:02Z',
      finish_reason:'tool_calls',content:'先检查文件',reasoning_content:'内部思考',content_truncated:false,
      reasoning_truncated:false,failure:null,truncated:false,tools:[
        {provider_tool_id:'call-1',name:'file_read',arguments:'{"path":"note.txt"}',result:'{"content":"hello"}',
          status:'completed',effect:null,created_at:'2026-11-24T04:00:01Z',started_at:'2026-11-24T04:00:01Z',
          finished_at:'2026-11-24T04:00:02Z',arguments_truncated:false,result_truncated:false},
      ]},
    {index:2,status:'responded',created_at:'2026-11-24T04:00:03Z',completed_at:'2026-11-24T04:00:04Z',
      finish_reason:'stop',content:'最终回答',reasoning_content:null,content_truncated:false,
      reasoning_truncated:false,failure:null,truncated:false,tools:[]},
  ]};
  const final={...message('a1','最终回答'),run};
  f.reads[0].resolve(dto({messages:[final]})); await settle();
  const history=f.get('history');
  const timeline=descendants(history).find(node=>node.className==='team-observer-run-steps-timeline');
  assert.ok(timeline, 'run steps timeline is rendered');
  assert.equal(timeline.dataset.runId,'run-1');
  const fold=descendants(timeline).find(node=>node.tagName==='DETAILS'&&node.className==='message-reasoning');
  assert.ok(fold); assert.match(fold.textContent,/内部思考/);
  assert.match(timeline.textContent,/先检查文件/);
  const card=descendants(timeline).find(node=>node.className.includes('tool-card'));
  assert.ok(card); assert.match(card.textContent,/读取文件：note\.txt/);
  assert.match(card.textContent,/hello/);
  assert.doesNotMatch(timeline.textContent,/最终回答/,'final content is shown in the answer card, not duplicated in history');
  assert.match(history.textContent,/最终回答/);
});
