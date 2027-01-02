import test from 'node:test';
import assert from 'node:assert/strict';
import {followReasoningOnOpen,latestReasoningLine,messageNode,renderPreview,toolCard,toolTitle,transcriptRows} from '../../static/renderers/messages.mjs';
import {formatDuration,formatTimeRange} from '../../static/time.mjs';
import {MAX_CHARS} from '../../static/renderers/safe.mjs';
import {doc,descendants} from './fake-dom.mjs';

// This test file runs in an isolated Node test process.
process.env.TZ='Asia/Shanghai';

const call=(id,name,args)=>({id,function:{name,arguments:JSON.stringify(args)}});
const message=(event_id,role,props)=>({event_id,seq:'1',message:{role,...props}});
const times=node=>descendants(node).filter(child=>child.tagName==='TIME');
const badges=node=>descendants(node).filter(child=>child.className==='badge').map(child=>child.textContent);

test('message metadata uses the browser clock and exact sequence, without rewriting the stored instant',()=>{
  const question={...message('question','user',{content:'开始'}),seq:'321',created_at:'2026-11-24T10:46:10.000000Z'};
  const reply={...message('reply','assistant',{content:'完成'}),seq:'9007199254740993',created_at:'2026-11-24T18:46:12.123456+08:00'};
  const reminder={...message('reminder','system',{content:'提醒'}),type:'progress.reminder',seq:'402',created_at:'2026-11-24T10:46:13Z'};
  const before=structuredClone([question,reply,reminder]);
  const render=records=>transcriptRows(records).map(({item})=>messageNode(doc,item));
  const [q,a,r]=render([question,reply,reminder]);
  assert.equal(times(q)[0].textContent,'11-24 18:46');
  assert.equal(times(q)[0].getAttribute('title'),'2026-11-24 18:46:10 · 序号 321');
  assert.equal(times(a).length,1,'only the answer footer shows its time');
  assert.equal(times(a)[0].textContent,'18:46');
  assert.equal(times(r)[0].getAttribute('title'),'2026-11-24 18:46:13 · 序号 402');
  for(const node of [q,a,r])assert.doesNotMatch(node.textContent,/序号/);
  assert.equal(times(a)[0].getAttribute('datetime'),reply.created_at);
  assert.equal(times(a)[0].getAttribute('title'),'2026-11-24 18:46:12 · 序号 9007199254740993');
  assert.equal(times(q)[0].getAttribute('datetime'),question.created_at);
  assert.equal(times(render([reply])[0])[0].getAttribute('title'),times(a)[0].getAttribute('title'));
  assert.deepEqual([question,reply,reminder],before,'rendering keeps the input records untouched');
});

test('a team capability notice is labeled as system activity, not a user message',()=>{
  const item={...message('mode','user',{content:'Main tools added: team.member.create'}),type:'team.mode.changed'};
  const card=messageNode(doc,item);
  assert.match(card.className,/\bmsg-system\b/);
  assert.match(card.textContent,/团队工具变更.*team\.member\.create/);
  assert.doesNotMatch(card.textContent,/用户/);
});

test('legacy records show whichever durable fields are valid without inventing the rest',()=>{
  const base={event_id:'legacy',message:{role:'user',content:'仍然可读'}};
  const missing=messageNode(doc,base);
  assert.deepEqual(badges(missing),[]);
  assert.equal(times(missing).length,0);
  assert.match(missing.textContent,/仍然可读/);
  assert.equal(messageNode(doc,{...base,seq:7,created_at:'2026-02-30T12:00:00Z'}).children[0].title,'序号 7');
  assert.equal(times(messageNode(doc,{...base,seq:'bad',created_at:'2026-11-24T10:46:14Z'}))[0].getAttribute('title'),'2026-11-24 18:46:14');
  assert.deepEqual(badges(messageNode(doc,{...base,seq:9007199254740992,created_at:'2026-11-24T10:46:14'})),[]);
});

test('tool cards show their source and result stamps with one collapsed disclosure',()=>{
  const first=call('first','file_read',{path:'a'}), second=call('second','file_read',{path:'b'});
  const source={...message('reply','assistant',{tool_calls:[first,second]}),seq:'38',created_at:'2026-11-24T10:46:01Z'};
  const secondResult={...message('result-2','tool',{tool_call_id:'second',content:'b'}),seq:'43',created_at:'2026-11-24T10:46:03Z'};
  const firstResult={...message('result-1','tool',{tool_call_id:'first',content:'a'}),seq:'45',created_at:'2026-11-24T10:46:15Z'};
  const pending=toolCard(doc,transcriptRows([source])[1]);
  const [callFold]=descendants(pending).filter(child=>child.tagName==='DETAILS');
  assert.equal(callFold.open,false,'new tool cards start collapsed');
  callFold.open=true;
  assert.deepEqual(badges(pending),['调用记录 · 序号 38 · 2026-11-24 18:46:01']);
  const [,firstRow,secondRow]=transcriptRows([source,secondResult,firstResult]);
  const completed=toolCard(doc,firstRow,undefined,pending);
  assert.deepEqual(badges(completed),[
    '调用记录 · 序号 38 · 2026-11-24 18:46:01','结果记录 · 序号 45 · 2026-11-24 18:46:15',
  ]);
  const folds=descendants(completed).filter(child=>child.tagName==='DETAILS');
  assert.equal(folds.length,1);
  assert.equal(folds[0].open,true);
  assert.equal(callFold.open,true,'result update preserves the open state');
  assert.equal(folds[0].className,'tool-fold tool-card-fold');
  assert.equal(folds[0].dataset.foldKind,undefined);
  const controls=completed.children[1];
  assert.equal(controls.className,'tool-card-controls');
  assert.equal(controls.getAttribute('role'),'group');
  assert.equal(controls.getAttribute('aria-label'),'工具调用详情');
  const [summary]=folds[0].children;
  assert.equal(summary.className,'fold-icon');
  assert.equal(summary.textContent,'');
  assert.equal(summary.getAttribute('title'),'展开或收起工具调用详情');
  assert.equal(summary.getAttribute('aria-label'),'工具调用详情');
  assert.deepEqual(badges(toolCard(doc,secondRow)),[
    '调用记录 · 序号 38 · 2026-11-24 18:46:01','结果记录 · 序号 43 · 2026-11-24 18:46:03',
  ]);
  assert.deepEqual(badges(toolCard(doc,transcriptRows([firstResult])[0])),['结果记录 · 序号 45 · 2026-11-24 18:46:15']);
});

test('a local date can cross midnight without changing the stored nanosecond timestamp',()=>{
  const created_at='2026-11-29T17:04:32.123456789Z';
  const node=messageNode(doc,{...message('after-midnight','user',{content:'继续'}),created_at});
  assert.equal(times(node)[0].getAttribute('title'),'2026-11-30 01:04:32 · 序号 1');
  assert.equal(times(node)[0].getAttribute('datetime'),created_at);
});

test('the timezone offset follows the recorded instant across daylight saving changes',t=>{
  const before=process.env.TZ;
  t.after(()=>{process.env.TZ=before;});
  process.env.TZ='America/New_York';
  const timeEl=created_at=>times(messageNode(doc,{...message('dst','user',{content:'继续'}),created_at}))[0];
  // Local labels omit timezone suffixes while datetime fields preserve exact UTC instants across DST.
  const first=timeEl('2026-11-01T05:30:00Z'), second=timeEl('2026-11-01T06:30:00Z');
  assert.equal(timeEl('2026-11-01T04:30:00Z').textContent,'11-01 00:30');
  assert.equal(first.textContent,'11-01 01:30');
  assert.equal(second.textContent,'11-01 01:30');
  assert.equal(timeEl('2026-11-01T07:30:00Z').textContent,'11-01 02:30');
  assert.equal(first.getAttribute('datetime'),'2026-11-01T05:30:00Z');
  assert.equal(second.getAttribute('datetime'),'2026-11-01T06:30:00Z');
  assert.equal(formatTimeRange('2026-11-01T04:30:00Z','2026-11-01T07:30:00Z'),'2026-11-01 00:30:00 - 02:30:00');
  assert.equal(formatTimeRange('2026-11-01T03:50:00Z','2026-11-01T04:10:00Z'),'2026-10-31 23:50:00 - 2026-11-01 00:10:00');
  assert.equal(formatTimeRange('2026-11-01T04:30:00Z',null),'2026-11-01 00:30:00');
  assert.equal(formatTimeRange('2026-11-01T04:30:00Z','bad'),'2026-11-01 00:30:00 - —');
  assert.equal(formatTimeRange(null,null),null);
});

test('calls have useful titles and are paired with only their own result in one collapsed disclosure',()=>{
  const first=call('first','file_search',{query:'AAAA',glob:'*.rs'});
  const second=call('second','command_execute',{description:'运行定向测试',scripts:[{args:['cargo test']} ]});
  const rows=transcriptRows([
    message('m','assistant',{tool_calls:[first,second]}),
    message('r2','tool',{tool_call_id:'second',content:'{"output":"SECOND_RESULT"}'}),
    message('r1','tool',{tool_call_id:'first',content:'FIRST_RESULT'}),
    message('r3','tool',{tool_call_id:'missing',content:'orphan'}),
  ]);
  assert.equal(messageNode(doc,rows[0].item),null);
  const titles=['查找文件中的「AAAA」匹配项','运行命令：运行定向测试','工具调用'];
  const cards=rows.slice(1).map(row=>toolCard(doc,row));
  assert.deepEqual(cards.map(card=>descendants(card).find(node=>node.tagName==='H3').textContent),titles);
  const sections=descendants(cards[0]).filter(node=>node.tagName==='DETAILS');
  assert.equal(sections.length,1);
  assert.equal(sections[0].open,false,'new tool cards start collapsed');
  assert.equal(sections[0].className,'tool-fold tool-card-fold');
  assert.equal(sections[0].children[0].className,'fold-icon');
  assert.equal(sections[0].children[0].textContent,'');
  assert.equal(sections[0].children[0].getAttribute('aria-label'),'工具调用详情');
  assert.ok(cards[0].textContent.includes('FIRST_RESULT'));
  assert.ok(!cards[0].textContent.includes('SECOND_RESULT'));
  assert.equal(toolTitle(call('legacy','command.execute',{scripts:[]})),'运行命令');
});

test('any tool uses the projected model purpose even when arguments are clipped',()=>{
  const described=call('new','file_list',{limit:1});
  described.display_description='查看测试工作区';
  const clipped=call('clipped','document_write',{});
  clipped.function.arguments='{"content":"'+ 'x'.repeat(2048);
  clipped.display_description='准备 <b>演示</b> 文件';
  const rows=transcriptRows([message('response','assistant',{tool_calls:[described,clipped,call('legacy','file_list',{})]})]);
  const cards=rows.slice(1).map(row=>toolCard(doc,row));
  assert.deepEqual(cards.map(card=>descendants(card).find(node=>node.tagName==='H3').textContent),[
    '查看测试工作区','准备 <b>演示</b> 文件','列出目录',
  ]);
  assert.equal(descendants(cards[1]).some(node=>node.tagName==='B'),false);
});

test('V2 deterministic titles show file paths but hide sensitive queries and labels',()=>{
  for(const [name,args,title] of [
    ['file_read',{path:'private/customer-secret.txt'},'读取文件：private/customer-secret.txt'],
    ['git_diff',{base:'main'},'查看 Git 差异'],
    ['git_diff',{path:'src/example.rs'},'查看 Git 差异：src/example.rs'],
    ['file_list',{path:'docs/功能迭代'},'列出目录：docs/功能迭代'],
    ['skill_read',{id:'design-rules'},'读取技能：design-rules'],
    ['document_inspect',{path:'docs/方案.docx'},'检查文档：docs/方案.docx'],
    ['file_search',{query:'secret-token'},'查找文件中的匹配项'],
    ['web_read',{url:'https://example.org/?private=1'},'读取网页'],
    ['web_extract',{url:'https://example.org/?private=1'},'提取网页正文'],
    ['plugin_browser__browser',{action:'navigate',url:'https://example.org/'},'操作浏览器'],
    ['file_glob',{pattern:'**/private-*'},'按模式查找文件'],
    ['command_execute',{description:'raw-secret',scripts:[{args:['secret-command'],env:{TOKEN:'secret-env'}}]},'运行命令'],
    ['job_start',{description:'raw-secret',scripts:[]},'启动后台作业'],
  ]){
    const item=call('v2',name,args);
    item.display_title_policy='optional_v2';
    if(name.startsWith('file_'))item.display_description='undeclared-secret';
    const before=structuredClone(item);
    assert.equal(toolTitle(item),title);
    const row=transcriptRows([message('v2-response','assistant',{tool_calls:[item]})])[1];
    const card=toolCard(doc,row);
    assert.equal(descendants(card).find(node=>node.tagName==='H3').textContent,title);
    assert.deepEqual(item,before,'title rendering never rewrites persisted arguments');
  }
  assert.equal(toolTitle(call('old','file_read',{path:'legacy.txt'})),'读取文件：legacy.txt');
  assert.equal(toolTitle(call('old','command_execute',{description:'旧用途'})),'运行命令：旧用途');
});

test('Windows inline references preserve their spelling but open as relative workspace paths',()=>{
  const row=message('refs','assistant',{content:'`build\\parse_http.exe` `.\\src\\main.c:13` `C:\\tmp\\x.exe` `..\\other.txt` `\\\\host\\file.txt`'});
  const opened=[];
  const card=messageNode(doc,row,{fileLink:path=>opened.push(path)});
  const buttons=descendants(card).filter(node=>node.className==='file-reference');
  assert.deepEqual(buttons.map(b=>b.textContent),['build\\parse_http.exe','.\\src\\main.c:13']);
  buttons.forEach(b=>b.onclick());
  assert.deepEqual(opened,['build/parse_http.exe','./src/main.c']);
});

test('inline file references become accessible workspace-open actions',()=>{
  const row=message('refs','assistant',{content:'查看 `docs/功能迭代/第一次功能迭代.md` 与 `src/main.rs:12`，命令 `cargo test` 不是文件。'});
  const opened=[];
  const card=messageNode(doc,row,{fileLink:path=>opened.push(path)});
  const buttons=descendants(card).filter(node=>node.tagName==='BUTTON'&&node.className==='file-reference');
  assert.deepEqual(buttons.map(node=>node.textContent),['docs/功能迭代/第一次功能迭代.md','src/main.rs:12']);
  buttons[0].onclick();
  buttons[1].onclick();
  assert.deepEqual(opened,['docs/功能迭代/第一次功能迭代.md','src/main.rs']);
  assert.equal(descendants(card).some(node=>node.className==='file-reference'&&node.textContent==='cargo test'),false);
});

test('V2 command and job titles retain approved short Chinese and English text when clipped',()=>{
  for(const [name,label] of [['command.execute','检查构建'],['job_start','Run focused tests']]){
    const item=call('v2',name,{});
    item.function.arguments='{"scripts":['+'x'.repeat(2048);
    item.display_title_policy='optional_v2';
    item.display_description=label;
    assert.equal(toolTitle(item),name==='command.execute'?'运行命令：'+label:'启动后台作业：'+label);
  }
});

test('tool cards mark failed calls before expansion and clear the mark when reused',()=>{
  const row={call:call('t','execute',{}),source:message('s','assistant',{})};
  const card=toolCard(doc,row);
  assert.equal(card.dataset.toolFailed,undefined);
  const update=(value,name='execute')=>toolCard(doc,{...row,call:call('t',name,{}),
    result:{...message('r','tool',{tool_call_id:'t',content:JSON.stringify(value)}),type:'tool.result'}},undefined,card);
  update({status:'failed',result:{code:'unknown_tool',format_error:true}});
  assert.equal(card.dataset.toolFailed,'true');
  assert.equal(card.children[1].children[0].open,false);
  assert.match(card.textContent,/失败.*unknown_tool/);
  update({ok:true,result:{status:'blocked',stderr:'error'}});
  assert.equal(card.dataset.toolFailed,undefined);
  const clipped={event_id:'clipped',type:'tool.result',tool_failed:true,body_truncated:true,
    message:{role:'tool',tool_call_id:'t',content:'{"status":"completed","result":{'}};
  toolCard(doc,{...row,result:clipped},{expandTranscript(){}},card);
  assert.equal(card.dataset.toolFailed,'true');
  toolCard(doc,{...row,result:{...clipped,tool_failed:undefined}},undefined,card);
  assert.equal(card.dataset.toolFailed,undefined);
  update({ok:false});
  assert.equal(card.dataset.toolFailed,'true');
  toolCard(doc,row,undefined,card);
  assert.equal(card.dataset.toolFailed,undefined);
  for(const result of [{business_success:false},{exit_code:2},{scripts:[{exit_code:0},{exit_code:1}]}]){
    update({status:'completed',result},'command.execute');
    assert.equal(card.dataset.toolFailed,'true');
  }
  update({status:'completed',result:{output_complete:false,exit_code:0}},'command.execute');
  assert.equal(card.dataset.toolFailed,undefined);
});

test('command cards distinguish terminated processes from unknown effects and partial streams',()=>{
  const row={call:call('t','command.execute',{scripts:[{executor:'bash',args:['-lc','make']}]}),source:message('s','assistant',{})};
  const card=toolCard(doc,row);
  const update=(result,effect='unknown',status='failed')=>{
    const content=JSON.stringify({status,effect,result});
    toolCard(doc,{...row,result:{...message('r','tool',{tool_call_id:'t',content}),type:'tool.result'}},undefined,card);
    return descendants(card.children[0]).find(node=>node.className?.includes('tool-outcome'));
  };
  const pretty=()=>descendants(card).find(node=>node.className==='tool-card-pretty').textContent;
  const script={ordinal:0,timed_out:true,reaped:true,signal:9,stderr:'warning: unused variable'};
  const timeout={code:'timeout',business_success:false,output_complete:false,scripts:[script]};
  const badge=update(timeout);
  assert.equal(badge.textContent,'执行超时');
  assert.match(badge.title,/已回收.*部分改动/);
  assert.equal(card.dataset.toolTone,'is-warn');
  assert.match(pretty(),/warning: unused variable/);
  assert.doesNotMatch(pretty(),/结果未确认|输出不完整|失败|timeout|已超时/);
  assert.equal(update({...timeout,scripts:[{...script,code:'timeout',stderr_truncated:true}]},'none').textContent,'执行超时');
  assert.match(pretty(),/输出已截断/);
  assert.doesNotMatch(pretty(),/timeout/);
  assert.equal(update({...timeout,scripts:[{...script,reaped:false}]}).textContent,'超时 · 进程状态未知');
  assert.equal(card.dataset.toolTone,'is-error');
  const prior={...timeout,scripts:[{ordinal:0,exit_code:0,reaped:true}],not_started:[{ordinal:2}]};
  assert.equal(update(prior,'unknown','interrupted').textContent,'超时 · 进程状态未知');
  assert.equal(update(prior,'confirmed','completed').textContent,'批次超时');
  assert.equal(update({code:'cancelled',scripts:[{cancelled:true,code:'cancelled',reaped:true}]},'unknown','cancelled').textContent,'已取消');
  assert.equal(card.dataset.toolTone,'is-muted');
  assert.equal(update({code:'remote_effect_unknown'}).textContent,'执行结果未知');
  assert.match(pretty(),/SSH 连接中断/);
  assert.equal(update({scripts:[{exit_code:2}]},'confirmed','completed').textContent,'执行失败');
  assert.equal(update({scripts:[{exit_code:0,stderr:script.stderr}]},'confirmed','completed'),undefined);
  assert.equal(card.dataset.toolTone,undefined);
  assert.equal(card.dataset.toolFailed,undefined);
});

test('clipped commands use the same process evidence even when the JSON preview is incomplete',()=>{
  const row={call:call('t','command.execute',{scripts:[{executor:'bash',args:['-lc','make']}]})};
  const full=JSON.stringify({status:'failed',effect:'unknown',result:{code:'timeout',scripts:[{stderr:'x'.repeat(100000),timed_out:true,reaped:true}]}});
  const result={...message('r','tool',{tool_call_id:'t',content:full.slice(0,96000)}),
    type:'tool.result',body_truncated:true,tool_effect:'unknown',tool_failed:true};
  const title=(receipt,effect='unknown')=>{
    const card=toolCard(doc,{...row,result:{...result,tool_effect:effect,command_receipt:receipt}},{expandTranscript(){}});
    return descendants(card.children[0]).find(n=>n.className?.includes('tool-outcome'))?.textContent;
  };
  assert.equal(title({code:'timeout',scripts:[{timed_out:true,reaped:true}]}),'执行超时');
  assert.equal(title({code:'timeout',scripts:[{timed_out:true,reaped:false}]}),'超时 · 进程状态未知');
  assert.equal(title({code:'cancelled',scripts:[{cancelled:true,reaped:true}]}),'已取消');
  assert.equal(title({code:'timeout',scripts:[],has_not_started:true},'none'),'批次超时');
  assert.equal(title({business_success:false,scripts:[{exit_code:2}]},'confirmed'),'执行失败');
  assert.equal(title(undefined),'结果未确认');
});

test('job cards distinguish a successful read or elapsed wait from the actual job outcome',()=>{
  const row={source:message('s','assistant',{})};
  let card;
  function update(name,payload,clipped=false){
    const args=name.includes('read')?{job_id:'job1'}:{scripts:[{executor:'make'}]};
    const content=clipped?'{"status":"completed","result":{':JSON.stringify({status:'completed',effect:'read',result:payload});
    const result={...message('r','tool',{tool_call_id:'t',content}),type:'tool.result',
      body_truncated:clipped,job_receipt:clipped?payload:undefined};
    card=toolCard(doc,{...row,call:call('t',name,args),result},{expandTranscript(){}},card);
    return descendants(card.children[0]).find(node=>node.className?.includes('tool-outcome'))?.textContent;
  }
  const pretty=()=>descendants(card).find(node=>node.className==='tool-card-pretty').textContent;
  const running={id:'job1',status:'running',request:{source:'ssh'}};
  assert.equal(update('job_start',{code:'job_accepted',job:running}),'已受理');
  assert.match(pretty(),/job1/);
  assert.equal(update('job.start',{job:{job_id:'job1',state:'running'}}),'已受理');
  assert.equal(update('job.read',{job:running,timed_out:true,output:{chunks:[
    {stream:'stdout',text:'log'},{stream:'stdout',text:' line'}
  ]}}),'运行中');
  assert.match(pretty(),/合并输出.*log line/);
  assert.doesNotMatch(pretty(),/已超时|标准输出/);
  assert.equal(update('job.read',{state:'failed',reason:'timeout',exit_code:null,output:'partial'}),'执行超时');
  assert.equal(card.dataset.toolFailed,'true');
  assert.match(pretty(),/partial/);
  assert.equal(update('job.read',{job:{status:'failed',reason:'timeout',effect:'unknown'}},true),'执行超时');
  assert.equal(card.dataset.toolTone,'is-error');
  assert.equal(update('job_read',{state:'exited',exit_code:1,output:''}),'执行失败');
  assert.equal(update('job.read',{job:{status:'completed',result:{business_success:false,scripts:[{exit_code:7}]}},
    output:{chunks:[{stream:'stderr',text:'compile error'}]}}),'执行失败');
  assert.match(pretty(),/exit 7.*标准错误.*compile error/);
  assert.equal(update('job.read',{job:{status:'failed',effect:'unknown',reason:'remote_disconnected'}}),'执行结果未知');
  assert.equal(update('job.read',{state:'cancelled',signal:9}),'已取消');
  assert.equal(update('job.read',{job:{status:'completed',result:{business_success:true}}}),'已完成');
  assert.equal(card.dataset.toolFailed,undefined);
});

test('a clipped tool result uses its own durable effect, without guessing from preview text',()=>{
  const result = {...message('truncated','tool',{content:'{"effect":"unknown","result":{"content":"partial'}),type:'tool.result',truncated:true};
  const row={result};
  const outcome=card=>descendants(card).find(node=>node.className==='badge is-warn')?.textContent;
  assert.equal(outcome(toolCard(doc,row)),undefined,'incomplete JSON is not an effect signal');
  assert.equal(outcome(toolCard(doc,row,{toolEffect:id=>id==='truncated'?'unknown':undefined})),'结果未确认');
  assert.equal(outcome(toolCard(doc,row,{toolEffect:()=> 'none'})),undefined);
  const timeout = {...result,truncated:false,message:{content:'{"effect":"unknown","result":{"code":"timeout"}}'}};
  const card=toolCard(doc,{result:timeout});
  assert.equal(outcome(card),'结果未确认 · 执行超时');
  const headerOutcome=()=>descendants(card.children[0]).find(node=>node.className?.includes('tool-outcome'))?.textContent;
  assert.equal(headerOutcome(),'超时 · 结果未确认');
  toolCard(doc,{result:timeout},{toolEffect:()=> 'none'},card);
  assert.equal(headerOutcome(),undefined);
  toolCard(doc,row,{toolEffect:()=> 'unknown'},card);
  assert.equal(headerOutcome(),'结果未确认');
  const disconnected={...timeout,message:{content:'{"effect":"unknown","result":{"code":"remote_effect_unknown"}}'}};
  toolCard(doc,{result:disconnected},{},card);
  assert.equal(headerOutcome(),'断连 · 结果未确认');
});

test('formatDuration handles exact boundaries and rejects invalid values',()=>{
  assert.equal(formatDuration(0),'0 ms');
  assert.equal(formatDuration(42),'42 ms');
  assert.equal(formatDuration(999),'999 ms');
  assert.equal(formatDuration(1000),'1 s');
  assert.equal(formatDuration(1240),'1.2 s');
  assert.equal(formatDuration(1250),'1.3 s');
  assert.equal(formatDuration(59949),'59.9 s');
  assert.equal(formatDuration(59950),'1 m');
  assert.equal(formatDuration(72400),'1 m 12 s');
  assert.equal(formatDuration(3600000),'1 h');
  assert.equal(formatDuration(3900000),'1 h 5 m');
  for(const bad of [null,undefined,-1,1.5,NaN,Infinity,'10'])assert.equal(formatDuration(bad),null);
});

test('collapsed tool and reasoning headers show titles and durations while deferring stamps into details',()=>{
  const inv=call('c1','command_execute',{description:'运行定向测试',scripts:[]});
  const src={...message('m1','assistant',{tool_calls:[inv]}),seq:'10',created_at:'2026-11-24T10:00:00Z'};
  const pending=toolCard(doc,transcriptRows([src])[1]);
  const header=pending.children[0];
  assert.equal(header.children[0].textContent,'运行命令：运行定向测试');
  assert.equal(header.children[1].textContent,'等待结果');
  assert.doesNotMatch(header.textContent,/序号 10/);
  const details=descendants(pending).find(node=>node.tagName==='DETAILS');
  assert.match(details.children[1].children[0].textContent,/调用记录 · 序号 10/);
  assert.equal(header.getAttribute('role'),'button');
  assert.equal(details.open,false);
  header.onclick({target:{closest:()=>null}});
  assert.equal(details.open,true);
  header.onclick({target:{closest:()=>null}});
  assert.equal(details.open,false);

  const res={...message('r1','tool',{tool_call_id:'c1',content:'ok'}),seq:'11',created_at:'2026-11-24T10:00:05Z',duration_ms:1240};
  const done=toolCard(doc,transcriptRows([src,res])[1],undefined,pending);
  assert.equal(done.children[0].children[0].textContent,'运行命令：运行定向测试');
  assert.equal(done.children[0].children[1].textContent,'1.2 s');
  assert.doesNotMatch(done.children[0].textContent,/序号/);
  assert.match(details.children[1].children[0].textContent,/结果记录 · 序号 11/);

  const missingDur={...message('r2','tool',{tool_call_id:'c1',content:'ok'}),seq:'12',created_at:'2026-11-24T10:00:06Z'};
  const doneNoDur=toolCard(doc,transcriptRows([src,missingDur])[1]);
  assert.equal(doneNoDur.children[0].children.length,1,'missing duration stays omitted instead of faking 0 ms');
});

test('reasoning uses the bounded tail, never tool arguments or HTML',()=>{
  const row={...message('m','assistant',{content:'最终回复',reasoning_content:'old'.repeat(Math.ceil(MAX_CHARS/3)+100)+'\n<script>tail</script>',tool_calls:[call('t','sample',{privateArg:'not in assistant reply'})]}),request_duration_ms:3420};
  const card=messageNode(doc,row);
  assert.ok(card.textContent.includes('最终回复'));
  assert.ok(!card.textContent.includes('privateArg'));
  const details=descendants(card).find(node=>node.tagName==='DETAILS');
  const summary=details.children[0];
  assert.equal(summary.className,'reasoning-summary');
  assert.equal(summary.children[0].textContent,'助手');
  assert.equal(summary.children[1].className,'reasoning-trigger');
  assert.equal(summary.children[1].textContent,'思考');
  assert.equal(summary.children[2].className,'card-duration');
  assert.equal(summary.children[2].textContent,'3.4 s');
  assert.equal(summary.children[3].className,'reasoning-fold-icon');
  assert.equal(summary.children[3].getAttribute('aria-hidden'),'true');
  assert.doesNotMatch(summary.textContent,/序号 1/,'collapsed summary hides seq/timestamp');
  assert.equal(details.children[1].className,'msg-head reasoning-meta');
  assert.match(details.children[1].textContent,/序号 1/);
  // Clicking role label or inline duration cancels <details> toggle so text stays selectable.
  let rolePrevented=false,durPrevented=false;
  summary.children[0].onclick({preventDefault(){rolePrevented=true;}});
  summary.children[2].onclick({preventDefault(){durPrevented=true;}});
  assert.equal(rolePrevented,true);
  assert.equal(durPrevented,true);
  const reasoning=descendants(card).find(node=>node.className==='reasoning-viewport');
  assert.match(reasoning.textContent,/仅显示最近的思考/);
  assert.ok(reasoning.textContent.endsWith('<script>tail</script>'));
  assert.equal(descendants(card).some(node=>node.tagName==='SCRIPT'),false);
});

test('live preview defaults reasoning collapsed with trailing summary and follows only when opened',()=>{
  const nodes=['section','pre','details','pre','p'].map(tag=>doc.createElement(tag));
  const [box,reply,thoughtBox,thought,meta]=nodes;
  const summaryNode=doc.createElement('span');
  summaryNode.scrollWidth=320;summaryNode.clientWidth=120;summaryNode.scrollLeft=0;
  followReasoningOnOpen(thoughtBox,thought,summaryNode);
  const at=(attempt_id,text,content='答案')=>({session_id:'session',run_id:'r',step_id:'s',attempt_id,preview:{message:{content,reasoning_content:text}}});
  thought.scrollHeight=600;thought.clientHeight=100;thought.scrollTop=0;
  // Reasoning-only frames stay single-line collapsed without outer preview chrome.
  renderPreview(...nodes,at('a','第一行\n第二行思考  ',''),{summaryNode});
  assert.equal(box.hidden,false);assert.equal(box.dataset.reasoningOnly,'true');
  assert.equal(meta.hidden,true);assert.equal(thoughtBox.hidden,false);assert.equal(thoughtBox.open,false);
  assert.equal(summaryNode.hidden,false);assert.equal(summaryNode.textContent,'第二行思考');
  assert.equal(summaryNode.dataset.overflow,'true');assert.equal(summaryNode.scrollLeft,320);
  // Expanding manually hides the single-line summary and scrolls viewport to tail.
  thoughtBox.open=true;thoughtBox.dispatch('toggle');
  assert.equal(thought.scrollTop,600);assert.equal(summaryNode.hidden,true);
  // Scrolling up inside the opened thought viewport holds scrollTop across updates.
  thought.scrollTop=80;
  renderPreview(...nodes,at('a','第一行\n第二行思考\n第三行'),{summaryNode});
  assert.equal(thought.scrollTop,80);assert.equal(reply.textContent,'答案');
  assert.equal(box.dataset.reasoningOnly,'false');assert.equal(meta.hidden,false);
  // Collapsing restores the latest-line summary immediately.
  thoughtBox.open=false;thoughtBox.dispatch('toggle');
  assert.equal(summaryNode.hidden,false);assert.equal(summaryNode.textContent,'第三行');
  renderPreview(...nodes,at('a','第一行\n第二行思考\n第三行\n第四行'),{summaryNode});
  assert.equal(thoughtBox.open,false);assert.equal(thought.textContent,'第一行\n第二行思考\n第三行\n第四行');
  assert.equal(summaryNode.textContent,'第四行');
  // A new attempt stays collapsed by default, or opens when caller passes preferOpen.
  renderPreview(...nodes,at('b','新尝试默认收起'),{summaryNode,preferOpen:false});
  assert.equal(thoughtBox.open,false);assert.equal(summaryNode.textContent,'新尝试默认收起');
  renderPreview(...nodes,at('c','保留手动展开'),{summaryNode,preferOpen:true});
  assert.equal(thoughtBox.open,true);assert.equal(thought.scrollTop,600);assert.equal(summaryNode.hidden,true);
  renderPreview(...nodes,{...at('c','   ',''),preview:{message:{reasoning_content:'   ',tool_calls:[call('t','file_read',{})],encrypted_content:'private data'}}},{summaryNode});
  assert.equal(box.hidden,true);assert.equal(thoughtBox.hidden,true);assert.equal(thought.textContent,'');assert.equal(summaryNode.hidden,true);
  assert.equal(latestReasoningLine('line 1\n\n  last   line \n  '),'last line');
});

test('human-readable tool view renders by default for commands and edits and toggles to raw JSON', () => {
  const cmdCall = {id: 'c1', display_title_policy: 'optional_v2', display_description: '运行测试',
    function: {name: 'command.execute', arguments: JSON.stringify({executor: 'cargo', argv: ['test', '--lib'], cwd: '/repo'})}};
  const cmdResult = {event_id: 'r1', seq: '12', type: 'tool.result', duration_ms: 420,
    message: {role: 'tool', tool_call_id: 'c1', content: JSON.stringify({ok: true, result: {exit_code: 0, stdout: 'line1\nline2', stderr: ''}})}};
  const card = toolCard(doc, {call: cmdCall, source: {event_id: 's1', seq: '11', type: 'model.response'}, result: cmdResult, index: 0});
  // Collapsed title still obeys optional_v2 without leaking argv or cwd.
  assert.equal(card.children[0].children[0].textContent, '运行命令：运行测试');
  const content = card.children[1].children[0].children[1];
  assert.equal(content.dataset.viewMode, 'pretty');
  const pretty = content.children.find(n => n.className === 'tool-card-pretty');
  assert.ok(pretty && pretty.hidden === false);
  assert.match(pretty.textContent, /cargo test --lib/);
  assert.match(pretty.textContent, /exit 0/);
  assert.ok(pretty.textContent.includes('line1\nline2'), 'real newlines preserved in stdout');
  const rawCall = content.children.find(n => n.dataset?.toolPart === 'call');
  const rawResult = content.children.find(n => n.dataset?.toolPart === 'result');
  assert.equal(rawCall.hidden, true);
  assert.equal(rawResult.hidden, true);
  const toggle = content.children[0].children.find(n => n.className === 'tool-raw-toggle');
  assert.equal(toggle.textContent, '原始 JSON');
  toggle.onclick();
  assert.equal(content.dataset.viewMode, 'raw');
  assert.equal(toggle.textContent, '可读视图');
  assert.equal(pretty.hidden, true);
  assert.equal(rawCall.hidden, false);
  assert.equal(rawResult.hidden, false);
  // Rerendering the same card preserves the user raw/pretty choice.
  toolCard(doc, {call: cmdCall, source: {event_id: 's1', seq: '11', type: 'model.response'}, result: cmdResult, index: 0}, undefined, card);
  assert.equal(content.dataset.viewMode, 'raw');
  assert.equal(content.children.find(n => n.className === 'tool-card-pretty').hidden, true);

  // file_edit renders old/new diff blocks safely without HTML execution.
  const editCall = {id: 'c2', function: {name: 'file.edit', arguments: JSON.stringify({path: 'a.rs', old_text: '<b>old</b>', new_text: 'new'})}};
  const editCard = toolCard(doc, {call: editCall, source: {event_id: 's2', seq: '13', type: 'model.response'}, index: 0});
  const editPretty = editCard.children[1].children[0].children[1].children.find(n => n.className === 'tool-card-pretty');
  assert.ok(editPretty.textContent.includes('<b>old</b>'));
  assert.ok(editPretty.textContent.includes('new'));
});
