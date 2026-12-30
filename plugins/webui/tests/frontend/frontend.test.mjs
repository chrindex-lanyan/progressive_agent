import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto,createHash} from 'node:crypto';
import {createState,context,current,selectSession,LIVE_EVENTS,operationId,decimal,mergeRecords,submission,acceptPreview,clearPreview,eligibility} from '../../static/state.mjs';
import {markdown,highlight,safeUrl,clipped,MAX_CHARS,MAX_NODES,HIGHLIGHT_MAX_TOKENS} from '../../static/renderers/safe.mjs';
import {messageNode} from '../../static/renderers/messages.mjs';
import {readPages} from '../../static/events.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {collectArchive,createExports,showDownload,finishDownload} from '../../static/exports.mjs';
import {doc,descendants} from './fake-dom.mjs';
function selected(id='a'){const s=createState();s.authenticated=true;selectSession(s,{id,title:id});return s;}
const hostile='<img src="https://evil.test/pixel" onerror="evil()"><script>evil()</script><iframe src="https://evil.test"></iframe>';
test('safe Markdown renders hostile HTML as literal text, not executable elements',()=>{
  const tree=markdown(doc,hostile+'\n[danger](javascript:evil)\n[ok](https://example.com/path)\n[mail](mailto:user@example.com)');
  const all=descendants(tree);assert.ok(tree.textContent.includes(hostile));
  assert.equal(all.some(n=>['SCRIPT','IMG','IFRAME','OBJECT','EMBED'].includes(n.tagName)),false);
  const anchors=all.filter(n=>n.tagName==='A');assert.equal(anchors.length,2);
  for(const a of anchors)assert.equal(a.getAttribute('rel'),'noopener noreferrer');
  assert.ok(tree.textContent.includes('[danger](javascript:evil)'));
});
test('links accept only absolute http https mailto without controls',()=>{
  for(const input of ['javascript:alert(1)','data:text/html,x','file:///tmp/x','//example.org','/relative','https://a.test/\nq',' https://a.test'])assert.equal(safeUrl(input),null);
  for(const input of ['https://example.org','http://example.org','mailto:a@example.org'])assert.ok(safeUrl(input));
});
test('local highlighting never changes code text and unknown languages are plain',()=>{
  const source='def f():\n    print("<safe>")\n    return 1';
  const code=highlight(doc,source,'python');assert.equal(code.textContent,source);assert.ok(descendants(code).some(n=>n.className==='code-keyword'));
  assert.equal(highlight(doc,source,'unknown').childNodes.length,0);
  assert.equal(highlight(doc,'return '.repeat(Math.ceil(MAX_CHARS/7)+1),'python').childNodes.length,0);
});
test('syntax aliases tokenize strings and comments before keywords, preserving raw source',()=>{
  for(const [aliases,source,keyword,string,comment] of [
    [['python','py'],'def f(): "return # x" # return','def','"return # x"','# return'],
    [['sh','bash','shell'],'if test "# then"; then # if','if','"# then"','# if'],
    [['bat','cmd','batch'],'@REM if "literal"\r\nIF "REM" == "X" ECHO hi','IF','"REM"','@REM if "literal"'],
    [['powershell','pwsh','ps1'],'FUNCTION Test { \'It\'\'s # if\' # return','FUNCTION',"'It''s # if'",'# return'],
    [['json'],'{"true":"<script>","enabled":true}','true','"<script>"',null],
  ])for(const alias of aliases){
    const tree=highlight(doc,source,alias.toUpperCase());assert.equal(tree.textContent,source);
    const tokens=kind=>descendants(tree).filter(n=>n.className==='code-'+kind).map(n=>n.textContent);
    assert.ok(tokens('keyword').includes(keyword));assert.ok(tokens('string').includes(string));
    assert.deepEqual(tokens('comment'),comment===null?[]:[comment]);
  }
  const crowded=highlight(doc,'return '.repeat(HIGHLIGHT_MAX_TOKENS+200),'py');
  assert.equal(descendants(crowded).filter(n=>n.className==='code-keyword').length,HIGHLIGHT_MAX_TOKENS);
  assert.equal(crowded.textContent,'return '.repeat(HIGHLIGHT_MAX_TOKENS+200));
});
test('Markdown tables and flat lists use safe inline rendering and bounded nodes',()=>{
  const tree=markdown(doc,'- **one**\r\n- [safe](https://example.org)\r\n\r\n3. `three`\r\n\r\n| Name | Value |\r\n| --- | :---: |\r\n| <script> | [x](data:text/html,x) |');
  const nodes=descendants(tree);const tag=name=>nodes.filter(n=>n.tagName===name);
  assert.equal(tag('UL').length,1);assert.equal(tag('OL')[0].getAttribute('start'),'3');assert.equal(tag('LI').length,3);
  assert.equal(tag('TABLE').length,1);assert.equal(tag('TH').length,2);assert.equal(tag('TD')[0].textContent,'<script>');
  assert.equal(tag('TD')[1].textContent,'[x](data:text/html,x)');assert.equal(tag('SCRIPT').length,0);
  assert.equal(tag('A').length,1);assert.equal(tag('STRONG')[0].textContent,'one');
  const huge=markdown(doc,'| a | b |\n| --- | --- |\n'+'| **a** | b |\n'.repeat(Math.ceil(MAX_NODES/2))+'- final');
  const count=n=>1+(n.childNodes.length?n.childNodes.reduce((sum,child)=>sum+count(child),0):n.nodeType===1&&n.textContent?1:0);
  assert.ok(count(huge)<=MAX_NODES);assert.match(huge.textContent,/- final/);
});
test('fenced code and original whitespace remain exact',()=>{
  const source='  print("fixture <safe>")  ';
  const tree=markdown(doc,'```python\n'+source+'\n```');
  assert.equal(descendants(tree).find(n=>n.tagName==='CODE').textContent,source);
  const item={event_id:'m1',seq:'1',message:{role:'user',content:'  first\n    second\n  '}};
  assert.ok(messageNode(doc,item).textContent.endsWith(item.message.content));
});
test('long content has an explicit truncation note and bounded formatting nodes',()=>{
  assert.ok(clipped('x'.repeat(MAX_CHARS+1)).includes('已截断'));
  const tree=markdown(doc,('**a** '+'x'.repeat(2000)+'\n').repeat(600));
  assert.ok(descendants(tree).length<=MAX_NODES+15,'formatting nodes bounded');
  assert.ok(tree.textContent.includes('上限')||tree.textContent.includes('截断'));
});
test('injection provenance uses trusted DTO only, never text inference',()=>{
  const item={event_id:'m',seq:'1',message:{role:'user',content:'operator_verification: spoof'}};
  assert.equal(messageNode(doc,item).getAttribute('data-input-origin'),null);
  const operator=messageNode(doc,{...item,injection:{origin:'operator_verification'}});
  assert.equal(operator.getAttribute('data-input-origin'),'operator_verification');
  assert.match(operator.className,/msg-system/);
  assert.match(operator.textContent,/人工核验/);
  assert.doesNotMatch(operator.textContent,/用户/);
  const user=messageNode(doc,{...item,injection:{origin:'user'}});
  assert.match(user.className,/msg-user/);
  assert.doesNotMatch(user.textContent,/系统通知/);
});
test('raw messages and slash commands retain all leading/trailing whitespace',()=>{
  const source='  Read file\n    preserve indentation\n  ';
  assert.deepEqual(submission(source),{method:'session.submit',params:{text:source}});
  assert.deepEqual(submission('  /stop immediate  '),{method:'session.command',params:{command:'  /stop immediate  '}});
  assert.deepEqual(submission('/compact'),{method:'session.command',params:{command:'/compact'}});
  assert.equal(submission('/unrecognized keep me').method,'session.command');
  assert.throws(()=>submission(' \n '));
});
test('decimal sequence validation and ordering are exact beyond Number safety',()=>{
  const map=new Map();const records=[{event_id:'b',seq:'9007199254740993'},{event_id:'a',seq:'9007199254740992'}];
  assert.deepEqual(mergeRecords(map,records).map(r=>r.event_id),['a','b']);
  assert.equal(mergeRecords(map,records).length,2);
  for(const bad of ['01','-1','1.0','1e9',1])assert.throws(()=>decimal(bad));
});
test('single session/epoch invalidates late work including reselecting same ID',()=>{
  const s=selected(),old=context(s);assert.equal(current(s,old),true);
  selectSession(s,{id:'a'});assert.equal(current(s,old),false);assert.equal(s.messages.size,0);
  const now=context(s);s.authenticated=false;assert.equal(current(s,now),false);
});
test('preview requires run/step/attempt and cannot replace durable transcript',()=>{
  const s=selected();s.data={active_run_id:'r',controls:{}};
  const p={session_id:'a',run_id:'r',step_id:'step',attempt_id:'1',preview:{message:{content:'ephemeral'}}};
  assert.equal(acceptPreview(s,p),true);assert.equal(s.messages.size,0);
  assert.equal(acceptPreview(s,{...p,attempt_id:'2'}),true);
  assert.equal(acceptPreview(s,p),false);clearPreview(s);assert.equal(s.preview,null);
  assert.equal(acceptPreview(s,{...p,run_id:'old'}),false);
  assert.equal(acceptPreview(s,{...p,attempt_id:null}),false);
});
test('management and resume are gated by active lifecycle storage and review state',()=>{
  const s=selected();s.info={model_runtime:{storage_poisoned:false,configured:true,ready:true}};
  s.data={metadata:{lifecycle:'active'},controls:{needs_review:true}};
  assert.equal(eligibility(s).manage,true);assert.equal(eligibility(s).resume,false);
  s.data.metadata.lifecycle='archived';assert.equal(eligibility(s).send,false);
  s.info.model_runtime.storage_poisoned=true;assert.equal(eligibility(s).manage,false);
});
test('events paginate with no has_more, merge duplicates and preserve BigInt cursor',async()=>{
  const s=selected(),ctx=context(s);let calls=0;const base=9007199254740992n;
  const records=Array.from({length:100},(_,i)=>({event_id:String(i),seq:String(base+BigInt(i))}));
  const rpc={async call(method,p){calls++;assert.equal(method,'session.events');return calls===1?{events:records,next_seq:records.at(-1).seq}:{events:[],next_seq:p.after_seq};}};
  assert.equal(await readPages({rpc,state:s,ctx,method:'session.events',field:'events',map:'events',cursor:'eventCursor'}),false);
  assert.equal(calls,2);assert.equal(s.events.size,100);assert.equal(s.eventCursor,String(base+99n));
});
test('late pagination response cannot update newly selected session',async()=>{
  const s=selected(),ctx=context(s);const rpc={async call(){selectSession(s,{id:'b'});return {events:[{event_id:'old',seq:'1'}],next_seq:'1'};}};
  await readPages({rpc,state:s,ctx,method:'session.events',field:'events',map:'events',cursor:'eventCursor'});
  assert.equal(s.events.size,0);assert.equal(s.eventCursor,'0');
});
test('non-progressing pages fail instead of looping',async()=>{
  const s=selected();const rpc={async call(){return {events:[{event_id:'bad',seq:'1'}],next_seq:'0'};}};
  await assert.rejects(readPages({rpc,state:s,ctx:context(s),method:'session.events',field:'events',map:'events',cursor:'eventCursor'}),/未推进/);
});

test('large history pages are bounded per pass and resume without gaps',async()=>{
  const s=selected(),ctx=context(s);const base=9007199254740992n;
  const all=Array.from({length:2000},(_,i)=>({event_id:'e'+i,seq:String(base+BigInt(i))}));
  let calls=0;
  const rpc={async call(method,p){calls++;assert.equal(method,'session.events');assert.equal(p.limit,100);
    const after=BigInt(p.after_seq);const start=after<base?0:Number(after-base+1n);
    const page=all.slice(start,start+100);
    return {events:page,next_seq:page.length?page.at(-1).seq:String(base+BigInt(all.length))};}};
  const args={rpc,state:s,ctx,method:'session.events',field:'events',map:'events',cursor:'eventCursor'};
  assert.equal(await readPages(args),true);assert.equal(calls,8);assert.equal(s.events.size,Math.min(800,LIVE_EVENTS.count));
  assert.equal(await readPages(args),true);assert.equal(calls,16);assert.equal(s.events.size,LIVE_EVENTS.count);
  assert.equal(await readPages(args),false);assert.equal(calls,21);assert.equal(s.events.size,LIVE_EVENTS.count);
  assert.equal([...s.events.keys()][0],'e'+(2000-LIVE_EVENTS.count));assert.equal([...s.events.keys()].at(-1),'e1999');
  assert.equal(s.eventCursor,String(base+2000n));
});
test('RPC sends once, preserves raw params and does not retry network failure',async()=>{
  let calls=0,payload;const rpc=createRpc(async(url,options)=>{calls++;assert.equal(url,'/rpc');payload=JSON.parse(options.body);throw new Error('connection lost');});
  await assert.rejects(rpc.call('session.submit',{text:'  raw  '}),/connection lost/);
  assert.equal(calls,1);assert.equal(payload.params.text,'  raw  ');
});
test('RPC retries a 503 once for an explicit read and preserves its scope',async()=>{
  let scope='original';const seen=[];
  const rpc=createRpc(async(_url,options)=>{
    seen.push([options.headers['X-PA-Workspace'],options.body]);scope='changed';
    const request=JSON.parse(options.body);
    return seen.length===1?{ok:false,status:503}:{ok:true,json:async()=>({jsonrpc:'2.0',id:request.id,result:{ok:true}})};
  },{workspace:()=>scope});
  assert.deepEqual(await rpc.call('provider.settings.get'),{ok:true});
  assert.equal(seen.length,2);assert.deepEqual(seen[1],seen[0]);assert.equal(seen[1][0],'original');
});
test('RPC never replays writes after 503 and tells the user to verify the outcome',async()=>{
  for(const method of ['provider.settings.save','approval.decide','session.submit']){
    let calls=0;const rpc=createRpc(async()=>{calls++;return {ok:false,status:503};});
    await assert.rejects(rpc.call(method),error=>error.status===503&&/核对操作是否已生效/.test(error.message));
    assert.equal(calls,1);
  }
});
test('RPC checks response identity and rejects errors',async()=>{
  const rpc=createRpc(async()=>({ok:true,json:async()=>({jsonrpc:'2.0',id:999,result:{}})}));
  await assert.rejects(rpc.call('system.info'),/标识不匹配/);
});
test('job wait and cancellation RPCs survive the bridge result window without retry',async(t)=>{
  t.mock.timers.enable({apis:['setTimeout']});
  for(const method of ['job.wait','job.cancel','session.stop']) {
    let signal,finish,calls=0;
    const rpc=createRpc((_url,options)=>{
      calls++;signal=options.signal;
      const request=JSON.parse(options.body);
      return new Promise((resolve,reject)=>{
        finish=()=>resolve({ok:true,json:async()=>({jsonrpc:'2.0',id:request.id,result:{timed_out:true}})});
        signal.addEventListener('abort',()=>reject(new DOMException('aborted','AbortError')),{once:true});
      });
    });
    const pending=rpc.call(method);
    t.mock.timers.tick(41000);
    assert.equal(signal.aborted,false,method+' must allow the bridge to return its result');
    finish();
    assert.deepEqual(await pending,{timed_out:true});
    assert.equal(calls,1);
  }
  const rpc=createRpc((_url,options)=>new Promise((_resolve,reject)=>{
    options.signal.addEventListener('abort',()=>reject(new DOMException('aborted','AbortError')),{once:true});
  }));
  const overridden=assert.rejects(rpc.call('job.wait',{},500),/请求超时/);
  t.mock.timers.tick(500);
  await overridden;
  const ordinary=assert.rejects(rpc.call('system.info'),/请求超时/);
  t.mock.timers.tick(35000);
  await ordinary;
});
const bytes=Buffer.from('export fixture');const sha=createHash('sha256').update(bytes).digest('hex');
const meta={archive:{bytes:bytes.length,sha256:sha}};
function assetRpc(effect=()=>{}){return {async call(method){assert.equal(method,'session.asset');effect();return {data_base64:bytes.toString('base64'),eof:true};}};}
test('archive bytes and SHA-256 are verified before returning download bytes',async()=>{
  const result=await collectArchive({rpc:assetRpc(),meta,ctx:{session_id:'a'},isCurrent:()=>true,digest:webcrypto.subtle});
  assert.deepEqual(Buffer.from(result),bytes);
  await assert.rejects(collectArchive({rpc:assetRpc(),meta:{archive:{...meta.archive,sha256:'0'.repeat(64)}},ctx:{session_id:'a'},isCurrent:()=>true,digest:webcrypto.subtle}),/SHA-256/);
});
test('late asset responses and cancellation cannot create a download',async()=>{
  let live=true;const result=await collectArchive({rpc:assetRpc(()=>{live=false;}),meta,ctx:{session_id:'a'},isCurrent:()=>live,digest:webcrypto.subtle});assert.equal(result,null);
  let called=false;const cancelled=await collectArchive({rpc:assetRpc(()=>{called=true;}),meta,ctx:{session_id:'a',cancel_requested:true},isCurrent:()=>true,digest:webcrypto.subtle});
  assert.equal(cancelled,null);assert.equal(called,false);
});
test('missing WebCrypto still verifies bytes and rejects a forged archive',async()=>{
  const verified=await collectArchive({rpc:assetRpc(),meta,ctx:{session_id:'a'},isCurrent:()=>true,digest:null});
  assert.deepEqual(Buffer.from(verified),bytes);
  await assert.rejects(collectArchive({rpc:assetRpc(),meta:{archive:{...meta.archive,sha256:'0'.repeat(64)}},ctx:{session_id:'a'},isCurrent:()=>true,digest:null}),/SHA-256/);
});

test('many highlighted fences share one total DOM budget including text nodes',()=>{
  const fence='```python\n'+'return '.repeat(400)+'\n```\n';
  const tree=markdown(doc,fence.repeat(8));
  const actual=descendants(tree).reduce((n,node)=>n+1+(node.nodeType===1&&node.value?1:0),0);
  assert.ok(actual<=MAX_NODES+15,'total nodes including implicit text children: '+actual);
});
test('preview of a durably completed step is rejected even if never seen before',()=>{
  const s=selected();s.data={active_run_id:'r',controls:{}};s.events.set('final',{event_id:'final',seq:'9',type:'model.response',payload:{run_id:'r',step_id:'step'}});
  assert.equal(acceptPreview(s,{session_id:'a',run_id:'r',step_id:'step',attempt_id:'late',preview:{message:{content:'late'}}}),false);
});
test('operation UUID has a cryptographic fallback where randomUUID is unavailable',()=>{
  const id=operationId({getRandomValues:bytes=>bytes.fill(171)});
  assert.match(id,/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.throws(()=>operationId({}),/安全随机数/);
});

test('desktop exports bind save, copy, cancel and failure to the visible download only',async t=>{
  const oldDoc=globalThis.document;
  const copied=[];
  const makeStatus=()=>({
    set textContent(text){this.firstChild=text?{text}:null;this.action=null;},
    get textContent(){return this.firstChild?.text??'';},
    append(button){this.action=button;}
  });
  const session=makeStatus(),audit=makeStatus();
  globalThis.document={...doc,documentElement:{dataset:{desktopShell:'true'}},
    defaultView:{navigator:{clipboard:{writeText:async text=>copied.push(text)}}},
    getElementById:id=>id==='export-status'?session:audit};
  t.after(()=>{globalThis.document=oldDoc;});
  const finish=(url,status,path)=>finishDownload({detail:{url,result:{status,path}}});
  showDownload(session,'blob:1','session.json');
  showDownload(audit,'blob:2','audit.json',' · 18 条');
  assert.match(session.textContent,/已发起下载.*session\.json/);
  assert.doesNotMatch(session.textContent,/请选择保存位置|已保存|已导出/);
  finish('blob:2','saved','/home/测试 1/<日志>.json');
  assert.equal(audit.textContent,'已保存到 /home/测试 1/<日志>.json · 18 条');
  assert.equal(audit.action.getAttribute('aria-label'),'复制文件路径');
  await audit.action.onclick();
  assert.deepEqual(copied,['/home/测试 1/<日志>.json']);
  showDownload(audit,'blob:5','next.json');
  assert.equal(audit.action,null);
  finish('blob:5','unconfirmed','D:\\logs\\next.json');
  assert.match(audit.textContent,/未确认.*D:\\logs\\next\.json/);
  assert.doesNotMatch(audit.textContent,/已保存|未能保存/);
  await audit.action.onclick();
  assert.equal(copied.at(-1),'D:\\logs\\next.json');
  finish('blob:1','cancelled');
  assert.equal(session.textContent,'已取消保存');
  showDownload(session,'blob:3','session.json');
  finish('blob:1','saved','old.json');
  assert.doesNotMatch(session.textContent,/old/);
  finish('blob:3','failed');
  assert.match(session.textContent,/未能保存/);
  assert.equal(session.className,'status is-error');
  showDownload(session,'blob:4','session.json');
  session.textContent='';
  finish('blob:4','saved','other-session.json');
  assert.equal(session.textContent,'');
});

test('lightweight session export downloads verified json or markdown archive',async t=>{
  const nodes=new Map();
  const oldDoc=globalThis.document;
  const oldUrl=globalThis.URL;
  const created=[];
  globalThis.document={...doc,createElement(tag){const e=doc.createElement(tag);e.click=()=>{created.push({download:e.download,href:e.href});};return e;},body:{append(){}},getElementById(id){
    if(!nodes.has(id))nodes.set(id,doc.createElement('div'));
    return nodes.get(id);
  }};
  globalThis.URL={createObjectURL:()=>'blob:test',revokeObjectURL(){}};
  t.after(()=>{globalThis.document=oldDoc;globalThis.URL=oldUrl;});
  const state=selected();
  state.capabilities=new Set(['session.export','session.asset']);
  const payload=Buffer.from('# Session\n');
  const crypto=await import('node:crypto');
  const sha=crypto.createHash('sha256').update(payload).digest('hex');
  const formats=[];
  const rpc={async call(method,params){
    if(method==='session.export'){formats.push(params.format);return {export_id:'e1',filename:'session-1.md',media_type:'text/markdown; charset=utf-8',archive:{sha256:sha,bytes:payload.length}};}
    if(method==='session.asset')return {data_base64:payload.toString('base64'),next_offset:payload.length,eof:true,bytes:payload.length};
    throw new Error('unexpected '+method);
  }};
  const fmt=document.getElementById('export-format');
  fmt.value='markdown';
  const exports=createExports({state,rpc,render(){},onError:assert.fail});
  await exports.start();
  assert.deepEqual(formats,['markdown']);
  assert.equal(created.length,1);
  assert.equal(created[0].download,'session-1.md');
  assert.match(document.getElementById('export-status').textContent,/已发起下载 · session-1\.md，.*浏览器下载记录/);
});

test('markdown renders thematic breaks as hr without affecting fences, tables, or indented text',()=>{
  const tree=markdown(doc,[
    '- 列表项',
    '',
    '---',
    '',
    '### 八、最终判断',
    '***',
    '  _ _ _  ',
    '- - -',
    '```text',
    '---',
    '```',
    '    ---',
    '--',
    '--- text',
    '| A | B |',
    '| --- | --- |',
    '| 1 | 2 |',
  ].join('\n'));
  const hrs=descendants(tree).filter(n=>n.tagName==='HR');
  assert.equal(hrs.length,4,'---, ***, _ _ _, and - - - each render an hr');
  const pres=descendants(tree).filter(n=>n.tagName==='PRE');
  assert.deepEqual(pres.map(n=>n.textContent),['---'],'fenced --- stays literal code');
  const paragraphs=descendants(tree).filter(n=>n.tagName==='P').map(n=>n.textContent);
  assert.deepEqual(paragraphs,['    ---','--','--- text']);
  assert.equal(descendants(tree).filter(n=>n.tagName==='TABLE').length,1);
});

test('long markdown answers near 1 MiB render fully instead of falling back to plain text',()=>{
  const lines=Array.from({length:3000},(_,i)=>`- **item ${i}** with \`code-${i}\` and an explanation that keeps the answer readable. ${'detail '.repeat(35)}`);
  const source=lines.join('\n');
  assert.ok(source.length>960*1024&&source.length<=MAX_CHARS,'fixture should sit just under the 1 MiB answer budget');
  const tree=markdown(doc,source);
  assert.doesNotMatch(tree.textContent,/格式节点达到上限|已截断/);
  assert.match(tree.textContent,/item 2999/);
  const count=n=>1+(n.childNodes.length?n.childNodes.reduce((sum,child)=>sum+count(child),0):n.nodeType===1&&n.textContent?1:0);
  assert.ok(count(tree)<=MAX_NODES);
});
