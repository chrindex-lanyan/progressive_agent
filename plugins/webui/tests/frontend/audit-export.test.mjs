import test from 'node:test';
import assert from 'node:assert/strict';
import {createAuditExport} from '../../static/audit-export.mjs';
import {createState,selectSession} from '../../static/state.mjs';

const uuid = n => '01234567-89ab-cdef-0123-'+String(n).padStart(12,'0');
const sessionId=uuid(1), workspaceId=uuid(2), foreign=uuid(9);
const row=(n,type='audit.note',extra={})=>({session_id:sessionId,event_id:uuid(n+10),seq:String(n),type,
  created_at:'2025-11-01T18:36:10.123456789+00:00',payload:{request:'RAW',credential:'SECRET'},checksum:'HASH',...extra});
const page=(events,after='0')=>({events,next_seq:events.at(-1)?.seq??after});
function fixture(respond,{workbench=true}={}) {
  const state=createState(), button={}, status={}, calls=[], downloads=[];
  const session={id:sessionId,workspace_id:workspaceId};
  selectSession(state,session);
  Object.assign(state,{authenticated:true,workbench,workspaceId:workbench?workspaceId:null,
    capabilities:new Set(['session.events','session.metadata']), data:{session,metadata:{lifecycle:'active'}}});
  function handle(scope,method,params,timeout){
    calls.push({scope,method,params,timeout});
    if(method==='session.metadata') return {session_id:sessionId,lifecycle:'active',system_prompt:'NEVER EXPORT'};
    return respond(params,calls.length);
  }
  const rpc={call:(...args)=>handle(null,...args),callAt:(...args)=>handle(...args)};
  const ui=createAuditExport({state,rpc,button,status,download:(report,name,current)=>{
    assert.equal(current(),true);downloads.push({report,name});return true;
  }}).bind();
  return {state,button,status,calls,downloads,ui};
}

test('pins workspace and session, reads durable pages, exports only allowlisted event metadata',async()=>{
  const f=fixture(({after_seq})=> after_seq==='0' ? page(Array.from({length:100},(_,i)=>
    row(i+1,i===0?'audit.note':i===1?'approval.decided':i===2?'audit.unknown':'request.snapshot')))
    : page([row(101,'model.response'),row(102,'control.stop'),row(103,'context.summary')]));
  assert.equal(f.button.disabled,false);
  assert.equal(await f.ui.start(),true);
  assert.deepEqual(f.calls.map(c=>[c.scope,c.method,c.params]),[
    [workspaceId,'session.events',{session_id:sessionId,after_seq:'0',limit:100}],
    [workspaceId,'session.events',{session_id:sessionId,after_seq:'100',limit:100}],
    [workspaceId,'session.metadata',{session_id:sessionId}],
  ]);
  const {report,name}=f.downloads[0];
  assert.equal(name,`session-audit-${sessionId}.json`);
  assert.equal(report.workspace_id,workspaceId);
  assert.equal(report.session_id,sessionId);
  assert.equal(report.scan_through_seq,'103');
  assert.equal(report.scan_limit_reached,false);
  assert.deepEqual(report.events.map(({seq,type})=>[seq,type]),[['1','audit.note'],['2','approval.decided'],['102','control.stop']]);
  assert.deepEqual(Object.keys(report.events[0]),['event_id','seq','type','created_at']);
  assert.doesNotMatch(JSON.stringify(report),/RAW|SECRET|HASH|NEVER EXPORT|payload/);
});

test('caps the scan, explicitly marks the possible partial result, and supports standalone scope',async()=>{
  const f=fixture(({after_seq,limit})=>page(Array.from({length:limit},(_,i)=>row(Number(after_seq)+i+1))),{workbench:false});
  assert.equal(await f.ui.start(),true);
  assert.equal(f.calls.filter(c=>c.method==='session.events').length,50);
  assert.ok(f.calls.every(c=>c.scope===null && c.timeout===5000));
  assert.equal(f.downloads[0].report.scan_through_seq,'5000');
  assert.equal(f.downloads[0].report.events.length,5000);
  assert.equal(f.downloads[0].report.scan_limit_reached,true);
  assert.match(f.status.textContent,/达 5000 条上限/);
  assert.match(f.status.textContent,/session-audit-.*\.json.*浏览器下载记录/);
});

test('rejects absent authority, deleted session and inconsistent selected state without RPC',async()=>{
  for(const change of [s=>s.authenticated=false,s=>s.capabilities.delete('session.events'),s=>s.capabilities.delete('session.metadata'),
    s=>s.sessionLifecycleRevocation={session_id:sessionId,epoch:s.epoch},s=>s.data.metadata.lifecycle='deleted',
    s=>s.workspaceId=foreign,s=>s.data.session={id:foreign,workspace_id:workspaceId},s=>selectSession(s,null)]) {
    const f=fixture(()=>page([])); change(f.state);
    f.ui.render(); assert.equal(f.button.disabled,true);
    assert.equal(await f.ui.start(),false); assert.equal(f.calls.length,0); assert.equal(f.downloads.length,0);
  }
});

test('fails closed for foreign rows even when filtered, invalid cursor/order/bounds and unsafe metadata',async()=>{
  for(const result of [page([row(1,'model.response',{session_id:foreign})]),page([row(1,'audit.note',{workspace_id:foreign})]),
    {events:[row(1)],next_seq:'2'},page([row(2),row(1)]),page([row(1,'audit.note',{created_at:'SECRET'})]),
    page(Array.from({length:101},(_,i)=>row(i+1))),page([row(1,'audit.note',{seq:'18446744073709551616'})])]) {
    const f=fixture(()=>result);
    assert.equal(await f.ui.start(),false);
    assert.equal(f.downloads.length,0);
    assert.match(f.status.textContent,/失败/);
    assert.doesNotMatch(f.status.textContent,/SECRET/);
  }
});

test('deduplicates a busy click and suppresses late completion after session, workspace, connection, or logout changes',async()=>{
  for(const change of [s=>{const data=s.data;selectSession(s,null);selectSession(s,data.session);s.data=data;},
    s=>s.workspaceId=foreign,s=>s.connectionEpoch++,s=>s.authenticated=false]) {
    let resolve;
    const f=fixture(()=>new Promise(done=>resolve=done));
    const pending=f.ui.start();
    assert.equal(f.button.disabled,true);
    assert.equal(f.button.ariaBusy,'true');
    assert.equal(await f.ui.start(),false);
    change(f.state);f.ui.render();
    assert.equal(f.button.ariaBusy,'false');
    resolve(page([row(1)]));
    assert.equal(await pending,false);
    assert.equal(f.calls.length,1);
    assert.equal(f.downloads.length,0);
    assert.equal(f.status.textContent,'');
  }
});

test('permits a still-readable archived session and projects only enumerated approval facts',async()=>{
  const f=fixture(()=>page([]));
  f.state.data.metadata.lifecycle='archived';
  f.state.sessionLifecycleRevocation={session_id:sessionId,epoch:f.state.epoch};
  const run=uuid(20),step=uuid(21),call=uuid(22),approval=uuid(23);
  const evidence=[row(1,'audit.note',{payload:{action:'approval_evaluation',phase:'human',category:'high_risk',decision:'allow',run_id:run,step_id:step,call_id:call,
    reason:'CREDENTIAL IN REASON',args:['RAW ARGS'],authorization:'TOKEN',nested:{approved:true}}}),
    row(2,'approval.decided',{payload:{approved:false,approval_id:approval,record:{request:'PRIVATE REQUEST'}}}),
    row(3,'audit.note',{payload:{action:'approval_evaluation',phase:'automatic_decided',category:'workspace_builtin_policy',decision:'allow',plan_hash:'PRIVATE PLAN',risk_reasons:['RISK DETAIL']}}),
    row(4,'audit.note',{payload:{action:'UNKNOWN ACTION',type:'UNKNOWN TYPE',decision:'UNKNOWN DECISION',category:'UNKNOWN CATEGORY',call_id:'FAKE UUID'}}),
    row(5,'audit.note',{payload:{action:'approval_evaluation',category:'normal',decision:'allow'}}),
    row(6,'audit.note',{payload:{action:'member_session_grant',member_id:uuid(24),run_id:run,call_id:call,grant_scope:'session',plan_hash:'PRIVATE PLAN',reason:'CREDENTIAL'}}),
    row(7,'audit.note',{payload:{action:'member_session_grant',member_id:'FAKE UUID',grant_scope:'UNKNOWN'}})];
  const rpc={async callAt(scope,method){assert.equal(scope,workspaceId);return method==='session.events'?page(evidence):{session_id:sessionId,lifecycle:'archived'};}};
  let report;
  const ui=createAuditExport({state:f.state,rpc,button:f.button,status:f.status,download:value=>{report=value;return true;}}).bind();
  assert.equal(f.button.disabled,false);
  assert.equal(await ui.start(),true);
  assert.deepEqual(report.events[0],{event_id:uuid(11),seq:'1',type:'audit.note',created_at:evidence[0].created_at,
    run_id:run,step_id:step,call_id:call,action:'approval_evaluation',category:'high_risk',phase:'human'});
  assert.equal(report.events[1].decision,'deny');
  assert.equal(report.events[1].approval_id,approval);
  assert.equal(report.events[2].decision,'allow');
  assert.equal(report.events[2].phase,'automatic_decided');
  assert.equal(report.events[2].category,'workspace_builtin_policy');
  assert.equal(report.events[4].decision,undefined,'without a recorded phase, it is not an effective approval');
  assert.deepEqual(report.events[5],{event_id:uuid(16),seq:'6',type:'audit.note',created_at:evidence[5].created_at,
    action:'member_session_grant',member_id:uuid(24),run_id:run,call_id:call,grant_scope:'session'});
  assert.doesNotMatch(JSON.stringify(report),/CREDENTIAL|RAW ARGS|TOKEN|PRIVATE REQUEST|PRIVATE PLAN|RISK DETAIL|UNKNOWN|FAKE UUID|nested|authorization|payload|reason|record/);
});

test('requires server lifecycle confirmation; sanitized errors and stale checks cannot download',async()=>{
  for(const response of [{session_id:sessionId,lifecycle:'deleted'},{session_id:foreign,lifecycle:'active'},Error('SECRET')]) {
    const f=fixture(()=>{if(response instanceof Error)throw response;return page([row(1)]);});
    // Intercept the final check at its workspace-bound call.
    const rpc={async callAt(_,method){if(method==='session.events')return page([row(1)]);if(response instanceof Error)throw response;return response;}};
    const ui=createAuditExport({state:f.state,rpc,button:f.button,status:f.status,download:()=>assert.fail('unexpected download')}).bind();
    assert.equal(await ui.start(),false);
    assert.match(f.status.textContent,/失败/);
    assert.doesNotMatch(f.status.textContent,/SECRET/);
  }
  const f=fixture(()=>page([]));let finish;
  const rpc={async callAt(_,method){return method==='session.events'?page([row(1)]):new Promise(resolve=>finish=resolve);}};
  const ui=createAuditExport({state:f.state,rpc,button:f.button,status:f.status,download:()=>assert.fail('unexpected download')}).bind();
  const pending=ui.start();await Promise.resolve();
  f.state.connectionEpoch++;finish({session_id:sessionId,lifecycle:'active'});
  assert.equal(await pending,false);
  assert.equal(f.status.textContent,'');
});
