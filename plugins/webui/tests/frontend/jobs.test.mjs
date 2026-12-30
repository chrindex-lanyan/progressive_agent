import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {emptyJobOutput,mergeJobOutput,jobOutputText,jobActive,jobStatus,mergeJobSnapshot,selectJobsForRefresh,createJobsView} from '../../static/jobs.mjs';

const b64=value=>Buffer.from(value).toString('base64');
const chunk=(seq,stream,offset,data)=>({seq,stream,offset,data_base64:b64(data)});
function page(chunks,next_seq,has_more=false,output_bytes=0) {
  return {chunks,next_seq,has_more,output_bytes,output_truncated:false};
}

test('background output merge preserves UTF-8 stream boundaries and monotonic cursor',()=>{
  const utf8=Buffer.from('你');
  let output=mergeJobOutput(emptyJobOutput(),page([chunk(4,'stdout',0,utf8.subarray(0,1))],4,true,1));
  output=mergeJobOutput(output,page([
    chunk(7,'stderr',0,'warning\n'),
    chunk(9,'stdout',1,utf8.subarray(1)),
  ],9,false,12));
  assert.equal(output.next_seq,9);
  assert.equal(output.chunks.length,3);
  assert.equal(jobOutputText(output),'标准输出\n你\n标准错误\nwarning\n');
  const before=output;
  output=mergeJobOutput(output,page([chunk(7,'stderr',0,'duplicate')],9,false,12));
  assert.notEqual(output,before);
  assert.deepEqual(output,before);
  assert.equal(output.chunks.length,3);
  assert.equal(jobActive({status:'running'}),true);
  assert.equal(jobActive({status:'cancelling'}),true);
  assert.equal(jobActive({status:'completed'}),false);
  assert.equal(jobStatus({status:'interrupted'}),'已中断');
});

test('invalid output page cannot partially mutate the last durable cursor',()=>{
  const previous=emptyJobOutput();
  assert.throws(()=>mergeJobOutput(previous,page([chunk(2,'stdout',0,'kept')],999,false,4)),/游标不一致/);
  assert.equal(previous.next_seq,0);
  assert.equal(previous.chunks.length,0);
  assert.throws(()=>mergeJobOutput(previous,page([chunk(2,'pty',0,'bad')],2,false,3)),/stream/);
  assert.throws(()=>mergeJobOutput(previous,page([chunk(2,'stdout',0,'bad')],-1,false,3)),/seq/);
});

test('large output display is bounded without changing persisted chunks',()=>{
  const length=1024*1024+100;
  const output=mergeJobOutput(emptyJobOutput(),page([chunk(1,'stdout',0,'x'.repeat(length))],1,false,length));
  const rendered=jobOutputText(output);
  assert.ok(rendered.length<1024*1024+100);
  assert.match(rendered,/仅显示末尾 1 MiB/);
  assert.equal(output.chunks[0].bytes.length,length);
  assert.equal(output.output_bytes,length);
});


test('stale list snapshots cannot overwrite newer notifications or drop changed jobs',()=>{
  const current=[
    {id:'a',status:'completed',created_at:'2026-01-01T00:00:00Z',updated_at:'2026-01-01T00:00:02Z'},
    {id:'changed-missing',status:'cancelled',created_at:'2026-01-01T00:00:01Z',updated_at:'2026-01-01T00:00:03Z'},
  ];
  const incoming=[
    {id:'a',status:'running',created_at:'2026-01-01T00:00:00Z',updated_at:'2026-01-01T00:00:01Z'},
    {id:'new',status:'running',created_at:'2026-01-01T00:00:02Z',updated_at:'2026-01-01T00:00:02Z'},
  ];
  const merged=mergeJobSnapshot(current,incoming,id=>id==='a'||id==='changed-missing');
  assert.deepEqual(merged.map(job=>[job.id,job.status]),[
    ['a','completed'],['changed-missing','cancelled'],['new','running'],
  ]);
  const reconciled=mergeJobSnapshot(current,incoming,()=>false);
  assert.deepEqual(reconciled.map(job=>[job.id,job.status]),[['a','running'],['new','running']]);
});

test('refresh slots prioritize recently opened jobs before older active jobs',()=>{
  const jobs=Array.from({length:10},(_,index)=>({id:'j'+index,status:index===9?'completed':'running'}));
  const open=new Set(['j9']);
  let selected=selectJobsForRefresh(jobs,open);
  assert.equal(selected.length,8);
  assert.equal(selected[0].id,'j9');
  open.add('j8');
  selected=selectJobsForRefresh(jobs,open);
  assert.deepEqual(selected.slice(0,2).map(job=>job.id),['j8','j9']);
  assert.ok(selected.every(job=>job.id!=='j0'&&job.id!=='j1'));
});

test('an older reconcile response is discarded after a newer reconcile completes',async()=>{
  const previousDocument=globalThis.document;
  const nodes=new Map();
  const makeNode=tag=>({tag,children:[],dataset:{},textContent:'',className:'',hidden:false,disabled:false,
    open:false,isConnected:true,append(...children){this.children.push(...children);},
    replaceChildren(...children){this.children=children;},
    insertBefore(child,before){child.remove?.();const i=before?this.children.indexOf(before):this.children.length;this.children.splice(i,0,child);child.remove=()=>{const index=this.children.indexOf(child);if(index>=0)this.children.splice(index,1);};},
    setAttribute(){},focus(){}});
  const document={
    getElementById(id){if(!nodes.has(id))nodes.set(id,makeNode('div'));return nodes.get(id);},
    createElement:makeNode,createTextNode:text=>({nodeType:3,textContent:text}),
  };
  globalThis.document=document;
  const state={session:{id:'s'},epoch:1,authenticated:true,capabilities:new Set(['job.list'])};
  const pending=[];
  const rpc={call(method){assert.equal(method,'job.list');return new Promise(resolve=>pending.push(resolve));}};
  let view;
  const onChange=()=>view.render();
  try {
    view=createJobsView(state,{rpc,onChange,onError:error=>assert.fail(error)});
    const first=view.reconcile();
    const second=view.reconcile();
    assert.equal(pending.length,2);
    const job=id=>({id,session_id:'s',status:'completed',created_at:'2026-01-01T00:00:00Z',
      output_bytes:0,output_truncated:false,request:{summary:id}});
    pending[1]({jobs:[job('newer')]});
    assert.equal(await second,false);
    assert.deepEqual(nodes.get('jobs-list').children.map(node=>node.dataset.jobId),['newer']);
    pending[0]({jobs:[job('older')]});
    assert.equal(await first,false);
    assert.deepEqual(nodes.get('jobs-list').children.map(node=>node.dataset.jobId),['newer']);
  } finally {
    if(previousDocument===undefined)delete globalThis.document;else globalThis.document=previousDocument;
  }
});

test('an older output response cannot merge after a newer reconcile advances the cursor',async()=>{
  const previousDocument=globalThis.document,nodes=new Map(),lists=[],outputs=[];
  const makeNode=tag=>({tag,children:[],dataset:{},textContent:'',className:'',hidden:false,disabled:false,
    open:false,isConnected:true,append(...children){this.children.push(...children);},
    replaceChildren(...children){this.children=children;},
    insertBefore(child,before){child.remove?.();const i=before?this.children.indexOf(before):this.children.length;this.children.splice(i,0,child);child.remove=()=>{const index=this.children.indexOf(child);if(index>=0)this.children.splice(index,1);};},
    setAttribute(){},focus(){}});
  globalThis.document={
    getElementById(id){if(!nodes.has(id))nodes.set(id,makeNode('div'));return nodes.get(id);},
    createElement:makeNode,createTextNode:text=>({nodeType:3,textContent:text}),
  };
  const state={session:{id:'s'},epoch:1,authenticated:true,capabilities:new Set(['job.list'])};
  const rpc={call(method){
    if(method==='job.list')return new Promise(resolve=>lists.push(resolve));
    assert.equal(method,'job.output');return new Promise(resolve=>outputs.push(resolve));
  }};
  let view;
  const running={id:'a',session_id:'s',status:'running',created_at:'2026-01-01T00:00:00Z',
    output_bytes:0,output_truncated:false,request:{summary:'active'}};
  const flush=()=>new Promise(resolve=>setImmediate(resolve));
  try {
    view=createJobsView(state,{rpc,onChange:()=>view.render(),onError:error=>assert.fail(error)});
    const first=view.reconcile();
    lists[0]({jobs:[running]});await flush();
    assert.equal(outputs.length,1);
    const second=view.reconcile();
    lists[1]({jobs:[{...running,output_bytes:1}]});await flush();
    assert.equal(outputs.length,2);
    outputs[1]({job_id:'a',session_id:'s',chunks:[chunk(1,'stdout',0,'n'),chunk(2,'stdout',1,'ew')],
      next_seq:2,has_more:false,output_bytes:3,output_truncated:false});
    assert.equal(await second,false);
    outputs[0]({job_id:'a',session_id:'s',chunks:[chunk(1,'stdout',0,'n')],
      next_seq:1,has_more:true,output_bytes:1,output_truncated:false});
    assert.equal(await first,false);
    const row=nodes.get('jobs-list').children[0],details=row.children.at(-1);
    assert.match(row.children[1].textContent,/ · 3 B$/,'output page advances beyond the job list');
    assert.equal(details.children[2].textContent,'','closed output stays unrendered');
    details.open=true;view.render();
    assert.equal(details.children[0].title,'输出序号 2');
    assert.equal(details.children[1].hidden,true);
    assert.equal(details.children[2].textContent,'标准输出\nnew');
    const refresh=view.refresh();
    assert.equal(nodes.get('jobs-refresh-btn').ariaBusy,'true');
    lists[2]({jobs:[{...running,output_bytes:4}]});await flush();
    view.render();
    assert.match(row.children[1].textContent,/ · 4 B$/,'newer list wins while output is pending');
    outputs[2]({job_id:'a',session_id:'s',chunks:[chunk(3,'stdout',3,'er')],
      next_seq:3,has_more:true,output_bytes:5,output_truncated:false});
    await refresh;
    assert.match(row.children[1].textContent,/ · 5 B$/);
    assert.equal(nodes.get('jobs-refresh-btn').ariaBusy,'false');
    assert.equal(details.children[1].hidden,false);
    assert.equal(details.children[2].textContent,'标准输出\nnewer');
  } finally {
    if(previousDocument===undefined)delete globalThis.document;else globalThis.document=previousDocument;
  }
});

test('an older operate output cannot overwrite a newer reconcile output',async()=>{
  const previousDocument=globalThis.document,nodes=new Map(),lists=[],outputs=[],waits=[];
  const makeNode=tag=>({tag,children:[],dataset:{},textContent:'',className:'',hidden:false,disabled:false,
    open:false,isConnected:true,append(...children){this.children.push(...children);},
    replaceChildren(...children){this.children=children;},
    insertBefore(child,before){child.remove?.();const i=before?this.children.indexOf(before):this.children.length;this.children.splice(i,0,child);child.remove=()=>{const index=this.children.indexOf(child);if(index>=0)this.children.splice(index,1);};},
    setAttribute(){},focus(){}});
  globalThis.document={
    getElementById(id){if(!nodes.has(id))nodes.set(id,makeNode('div'));return nodes.get(id);},
    createElement:makeNode,createTextNode:text=>({nodeType:3,textContent:text}),
  };
  const state={session:{id:'s'},epoch:1,authenticated:true,capabilities:new Set(['job.list','job.wait'])};
  const rpc={call(method){
    if(method==='job.list')return new Promise(resolve=>lists.push(resolve));
    if(method==='job.wait')return new Promise(resolve=>waits.push(resolve));
    assert.equal(method,'job.output');return new Promise(resolve=>outputs.push(resolve));
  }};
  let view;
  const running={id:'a',session_id:'s',status:'running',created_at:'2026-01-01T00:00:00Z',
    output_bytes:0,output_truncated:false,request:{summary:'active'}};
  const flush=()=>new Promise(resolve=>setImmediate(resolve));
  try {
    view=createJobsView(state,{rpc,onChange:()=>view.render(),onError:error=>assert.fail(error)});
    view.note(running);
    const operation=view.operate(running,'job.wait');
    assert.equal(waits.length,1);
    waits[0]({job:running,timed_out:true});await flush();
    assert.equal(outputs.length,1);
    const reconciliation=view.reconcile();
    lists[0]({jobs:[running]});await flush();
    assert.equal(outputs.length,2);
    outputs[1]({job_id:'a',session_id:'s',chunks:[chunk(1,'stdout',0,'n'),chunk(2,'stdout',1,'ew')],
      next_seq:2,has_more:false,output_bytes:3,output_truncated:false});
    assert.equal(await reconciliation,false);
    outputs[0]({job_id:'a',session_id:'s',chunks:[chunk(1,'stdout',0,'n')],
      next_seq:1,has_more:true,output_bytes:1,output_truncated:true});
    await operation;
    const details=nodes.get('jobs-list').children[0].children.at(-1);
    details.open=true;view.render();
    assert.equal(details.children[0].title,'输出序号 2');
    assert.doesNotMatch(nodes.get('jobs-list').children[0].children[1].textContent,/已截断/);
    assert.equal(details.children[2].textContent,'标准输出\nnew');
  } finally {
    if(previousDocument===undefined)delete globalThis.document;else globalThis.document=previousDocument;
  }
});

test('older operate state cannot overwrite a newer notification or list snapshot',async()=>{
  for(const {channel,method} of [{channel:'notification',method:'job.wait'},
    {channel:'list',method:'job.wait'},{channel:'notification',method:'job.cancel'}]) {
    const previousDocument=globalThis.document,nodes=new Map(),waits=[];
    const makeNode=tag=>({tag,children:[],dataset:{},textContent:'',className:'',hidden:false,disabled:false,
      open:false,isConnected:true,append(...children){this.children.push(...children);},
      replaceChildren(...children){this.children=children;},
    insertBefore(child,before){child.remove?.();const i=before?this.children.indexOf(before):this.children.length;this.children.splice(i,0,child);child.remove=()=>{const index=this.children.indexOf(child);if(index>=0)this.children.splice(index,1);};},
    setAttribute(){},focus(){}});
    globalThis.document={
      getElementById(id){if(!nodes.has(id))nodes.set(id,makeNode('div'));return nodes.get(id);},
      createElement:makeNode,createTextNode:text=>({nodeType:3,textContent:text}),
    };
    const running={id:'a',session_id:'s',status:'running',created_at:'2026-01-01T00:00:00Z',
      updated_at:'2026-01-01T00:00:01Z',output_bytes:0,output_truncated:false,request:{summary:'active'}};
    const finished={...running,status:method==='job.cancel'?'cancelled':'completed',updated_at:'2026-01-01T00:00:02Z',
      finished_at:'2026-01-01T00:00:02Z',result:{business_success:true,reaped:true}};
    const state={session:{id:'s'},epoch:1,authenticated:true,capabilities:new Set(['job.list',method])};
    const rpc={call(method){
      if(method==='job.wait'||method==='job.cancel')return new Promise(resolve=>waits.push(resolve));
      if(method==='job.list')return Promise.resolve({jobs:[finished]});
      assert.equal(method,'job.output');
      return Promise.resolve({job_id:'a',session_id:'s',chunks:[],next_seq:0,has_more:false,
        output_bytes:0,output_truncated:false});
    }};
    let view;
    try {
      view=createJobsView(state,{rpc,onChange:()=>view.render(),onError:error=>assert.fail(error)});
      view.note(running);
      const operation=view.operate(running,method);
      assert.equal(waits.length,1);
      if(channel==='notification')view.note(finished);else assert.equal(await view.reconcile(),false);
      waits[0]({job:running,timed_out:true});
      await operation;
      const badge=nodes.get('jobs-list').children[0].children[0].children[1];
      assert.equal(badge.textContent,method==='job.cancel'?'已取消':'已完成',channel);
      assert.doesNotMatch(nodes.get('jobs-status').textContent,/仍在运行/,channel);
      if(method==='job.cancel') {
        assert.match(nodes.get('jobs-status').textContent,/已取消/);
        assert.match(nodes.get('jobs-status').textContent,/已回收/);
      }
    } finally {
      if(previousDocument===undefined)delete globalThis.document;else globalThis.document=previousDocument;
    }
  }
});

test('background jobs are embedded and wired into activity, render and notifications',()=>{
  const read=path=>readFileSync(new URL(path,import.meta.url),'utf8');
  const index=read('../../static/index.html');
  for(const id of ['activity-details','jobs-section','jobs-count','jobs-refresh-btn','jobs-status','jobs-list']) {
    assert.match(index,new RegExp('id="'+id+'"'));
  }
  const app=read('../../static/app.mjs');
  assert.ok(app.includes("import {createJobsView} from './jobs.mjs'"));
  for(const render of ['workspace.render({beforeTail:renderTimelineAdjuncts})','jobs.render()','usage.render()'])assert.ok(app.includes(render));
  assert.ok(app.includes('onJob:payload=>jobs.note(payload)'));
  assert.ok(app.includes('reconcileJobs:()=>jobs.reconcile()'));
  const events=read('../../static/events.mjs');
  assert.ok(events.includes("frame.method==='job.started'||frame.method==='job.finished'"));
  assert.ok(events.includes('await read(reconcileJobs)'));
  const assets=read('../../src/assets.rs');
  assert.ok(assets.includes('path: "/static/jobs.mjs"'));
  assert.ok(assets.includes('include_str!("../static/jobs.mjs")'));
});

test('review: session switch during output load keeps the new session status',async()=>{
  const previousDocument=globalThis.document,nodes=new Map(),outputs=[];
  const makeNode=tag=>({tag,children:[],dataset:{},textContent:'',className:'',hidden:false,
    open:false,isConnected:true,append(...children){this.children.push(...children);},
    replaceChildren(...children){this.children=children;},
    insertBefore(child,before){child.remove?.();const i=before?this.children.indexOf(before):this.children.length;this.children.splice(i,0,child);child.remove=()=>{const index=this.children.indexOf(child);if(index>=0)this.children.splice(index,1);};},
    setAttribute(){},focus(){}});
  globalThis.document={getElementById(id){if(!nodes.has(id))nodes.set(id,makeNode('div'));return nodes.get(id);},
    createElement:makeNode,createTextNode:text=>({nodeType:3,textContent:text})};
  const state={session:{id:'old'},epoch:1,authenticated:true,capabilities:new Set(['job.list','job.wait'])};
  const job={id:'a',session_id:'old',status:'completed',created_at:'2026-01-01T00:00:00Z',result:{reaped:true}};
  let view;
  try {
    view=createJobsView(state,{rpc:{call(method){
      if(method==='job.wait')return Promise.resolve({job,timed_out:false});
      assert.equal(method,'job.output');return new Promise(resolve=>outputs.push(resolve));
    }},onChange:()=>view.render(),onError:error=>assert.fail(error)});
    view.note(job);
    const operation=view.operate(job,'job.wait');
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(outputs.length,1);
    state.session={id:'new'};state.epoch++;view.render();
    document.getElementById('jobs-status').textContent='new session status';
    outputs[0]({job_id:'a',session_id:'old',chunks:[],next_seq:0,has_more:false,output_bytes:0,output_truncated:false});
    await operation;
    assert.equal(nodes.get('jobs-status').textContent,'new session status');
  } finally {
    if(previousDocument===undefined)delete globalThis.document;else globalThis.document=previousDocument;
  }
});

test('review: stale refresh failure is silent after a session switch',async()=>{
  const state={session:{id:'old'},epoch:1,authenticated:true,capabilities:new Set(['job.list'])};
  let reject;const errors=[];
  const view=createJobsView(state,{rpc:{call(){return new Promise((_,fail)=>{reject=fail;});}},
    onChange(){},onError:error=>errors.push(error)});
  const refresh=view.refresh();
  state.session={id:'new'};state.epoch++;
  reject(new Error('old session failed'));
  await refresh;
  assert.deepEqual(errors,[]);
});
