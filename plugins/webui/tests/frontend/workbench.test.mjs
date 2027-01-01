import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {Node,descendants} from './fake-dom.mjs';
import {createRpc} from '../../static/rpc.mjs';
import {createEvents} from '../../static/events.mjs';
import {createState,workspaceWritable} from '../../static/state.mjs';
import {createWorkbenchClient,createWorkbenchView,parseWorkspaceHash,resolveWorkbenchLink,workspaceHash,tabWorkspaceDrafts} from '../../static/workbench.mjs';

const A='00000000-0000-4000-8000-000000000001', B=A.slice(0,-1)+'2', S=A.slice(0,-1)+'3';
const row=(id,path='/host/project')=>({id,path,name:path.split('/').at(-1),status:'ready'});
const defer=()=>{let resolve,reject;const promise=new Promise((a,b)=>{resolve=a;reject=b;});return {promise,resolve,reject};};
const settle=()=>new Promise(resolve=>setImmediate(resolve));
const memoryStorage=()=>{const data=new Map();return {data,getItem:key=>data.get(key)??null,setItem:(key,value)=>data.set(key,value),removeItem:key=>data.delete(key)};};

test('archive paging, restore on a migrated worker and deletion on its host route',async()=>{
  const archived={...row(A),archived:true,revision:2};
  const client=createWorkbenchClient({
    host:async(method,args)=>{
      if(method==='workbench.list'){
        assert.equal(args.archived_only,true);
        if(!args.after)return {workspaces:[archived],next_after:A};
        assert.equal(args.after,A);return {workspaces:[row(B)]};
      }
      if(method==='workbench.open')return {workspace:archived};
      assert.equal(method,'workbench.delete');
      assert.deepEqual(args,{workspace_id:A,expected_revision:2,confirm:true});
      return {workspace_id:A,cleaned:true};
    },
    callAt:async(id,method,args)=>{
      assert.equal(id,A);
      if(method==='workspace.get')return {workspace:{workspace_id:S,revision:2,lifecycle:'archived'}};
      assert.equal(method,'workspace.restore');
      assert.equal(args.workspace_id,S);assert.equal(args.expected_revision,2);assert.equal(args.confirm,true);
      return {operation_id:args.operation_id,workspace:{workspace_id:S,lifecycle:'active'}};
    },
  });
  assert.deepEqual((await client.list({archivedOnly:true})).map(row=>row.id),[A,B]);
  await assert.rejects(client.restore({...archived,revision:1}),/归档状态已变化/);
  await client.restore(archived);
  assert.equal((await client.deleteArchived(archived)).cleaned,true);
  const drafts=tabWorkspaceDrafts(memoryStorage());
  for(const id of [A,B])drafts.save(id,{messages:new Map([[S,id]]),images:new Map()});
  drafts.forget(A);
  assert.equal(drafts.get(A).messages.size,0);
  assert.equal(drafts.get(B).messages.get(S),B);
});

test('version, cookie auth and workbench host portal are unscoped; worker requests snapshot the header',async()=>{
  const seen=[],hold=defer();let workspace=null;
  const rpc=createRpc(async(url,init)=>{
    const body=init.body&&JSON.parse(init.body);
    seen.push({url,headers:init.headers,body});
    if(url==='/version')return {ok:true,json:async()=>({workbench:true})};
    if(url!=='/rpc')return {ok:true,status:204,json:async()=>({ok:true})};
    if(body.method==='session.list')await hold.promise;
    return {ok:true,json:async()=>({jsonrpc:'2.0',id:body.id,result:{workspaces:[]}})};
  },{workspace:()=>workspace});
  assert.deepEqual(await rpc.version(),{workbench:true});
  await rpc.login('fixture'); await rpc.logout();
  assert.deepEqual(await createWorkbenchClient(rpc).list(),[]);
  await assert.rejects(rpc.call('session.list'),/先打开工作区/);
  assert.throws(()=>rpc.host('session.list'),/宿主接口/);
  workspace=A; const old=rpc.call('session.list');workspace=B;await rpc.call('session.transcript',{});hold.resolve();await old;
  await rpc.callAt(A,'session.get',{session_id:S});
  assert.deepEqual(seen.map(x=>x.url),['/version','/api/login','/api/logout','/rpc','/rpc','/rpc','/rpc']);
  assert.deepEqual(seen.map(x=>x.headers['X-PA-Workspace']),[undefined,undefined,undefined,undefined,A,B,A]);
  assert.deepEqual(seen[3].body.params,{});
});

test('directory pages never use the active worker header and only explicit compatibility errors fall back',async()=>{
  const cancelled={code:-32021,message:'workspace unavailable'}, auth={status:401};
  const seen=[];let response={workspace:{...row(A),status:'stopped'},sessions:[{id:S,title:'summary'}],next_cursor:'second',has_more:true};
  const rpc=createRpc(async (url,init)=>{
    const body=JSON.parse(init.body);seen.push({url,headers:init.headers,body});
    if(response.status===401)return new Response(JSON.stringify({error:{code:-32601,message:'Authentication required'}}),{status:401});
    return {ok:true,json:async()=>({jsonrpc:'2.0',id:body.id,...response.code?{error:response}:{result:response}})};
  },{workspace:()=>B});
  const client=createWorkbenchClient(rpc);
  assert.equal((await client.directorySessions(A,'archived','first')).sessions[0].title,'summary');
  assert.equal(seen[0].headers['X-PA-Workspace'],undefined);
  assert.equal(seen[0].body.method,'workbench.sessions.page');
  assert.deepEqual(seen[0].body.params,{workspace_id:A,lifecycle:'archived',limit:50,cursor:'first'});
  for(const error of [{code:-32601},{code:-32012,data:{reason:'session_catalog_requires_open'}}]){
    response=error;assert.equal(await client.directorySessions(A,'active'),null);
  }
  response={workspace:row(B),sessions:[],next_cursor:null,has_more:false};
  await assert.rejects(client.directorySessions(A,'active'),/无效的工作区/);
  response=cancelled;await assert.rejects(client.directorySessions(A,'active'),error=>error.code===-32021);
  response={code:-32012};await assert.rejects(client.directorySessions(A,'active'),error=>error.code===-32012);
  response=auth;await assert.rejects(client.directorySessions(A,'active'),error=>error.status===401);
  assert.ok(seen.every(call=>call.body.method==='workbench.sessions.page'));
});

test('empty managed context never connects a worker socket; rollover closes and rejects old frames',()=>{
  const state=createState();state.authenticated=true;state.workbench=true;
  const sockets=[],seen=[],activity=[];
  class Socket{constructor(url){this.url=url;sockets.push(this);}close(){this.closed=true;}}
  const events=createEvents({state,rpc:{call(){assert.fail('unexpected RPC');}},onConnection(){},onChange(){},onError(){},
    onWorkspaceChanged:p=>seen.push(p.id),onRunActivity:()=>activity.push(state.workspaceId),WebSocketClass:Socket,
    location:{protocol:'https:',host:'test.invalid'},clock:{setTimeout(){},clearTimeout(){},setInterval(){},clearInterval(){}}});
  events.start();assert.deepEqual(sockets,[]);
  state.workspaceId=A;events.reconnect();const first=sockets.at(-1);assert.equal(first.url,'wss://test.invalid/ws?workspace_id='+A);
  state.workspaceId=B;events.reconnect();const second=sockets.at(-1);assert.equal(second.url,'wss://test.invalid/ws?workspace_id='+B);assert.equal(first.closed,true);
  const frame=id=>({data:JSON.stringify({method:'workspace.changed',params:{id}})});
  first.onmessage(frame(A));second.onmessage(frame(B));assert.deepEqual(seen,[B]);
  const run=(method,type)=>({data:JSON.stringify({method,params:{session_id:S,event:{type}}})});
  first.onmessage(run('session.event','run.started'));
  second.onmessage(run('session.event','run.started'));
  second.onmessage(run('session.event','model.response'));
  second.onmessage(run('session.state'));
  second.onmessage(run('session.event','run.finished'));
  assert.deepEqual(activity,[B,B,B]);
  events.stop();second.onmessage(frame(B));assert.deepEqual(seen,[B]);
});

test('scoped history links and tab-scoped draft persistence do not reuse session IDs across workspaces',()=>{
  assert.equal(workspaceHash(A,S),'#workspace='+A+'&session='+S);
  assert.deepEqual(parseWorkspaceHash(workspaceHash(B,S)),{workspace:B,session:S});
  const page = workspaceHash(B,S) + '&member=' + A + '&before=' + B;
  assert.deepEqual(resolveWorkbenchLink(page,[row(A),row(B)]),{workspace:B,session:S});
  assert.equal(parseWorkspaceHash(page.replace('&before='+B,'&before=wrong')),null);
  assert.equal(parseWorkspaceHash(workspaceHash(B)+'&member='+A),null);
  assert.deepEqual(parseWorkspaceHash(workspaceHash(A)),{workspace:A,session:null});
  for(const bad of ['#session='+S,'#workspace=bad','#workspace='+A+'&session=bad','#workspace='+A+'&session='+S+'&extra=1'])assert.equal(parseWorkspaceHash(bad),null);
  const storage=()=>{const data=new Map();return {getItem:key=>data.get(key)??null,setItem:(key,value)=>data.set(key,value),removeItem:key=>data.delete(key),data};};
  const tab=storage(),otherTab=storage(),drafts=tabWorkspaceDrafts(tab);
  drafts.save(A,{session:S,messages:new Map([[S,'仅 A 草稿']]),images:new Map([[S,'relative/path.png']]),title:'A draft title',
    pastes:new Map([[S,[{number:2,text:'仅 A 文本附件'}]]]),
    prompts:new Map([[S,{text:'仅 A 提示',mode:'append'}],[B,{text:'',mode:'override'}]]),
    inspectors:new Map([[S,{open:true,space:'session',tab:'task-panel'}],[B,{open:false,space:'files',tab:'usage-panel'}]]),
    retries:new Map([[S,{hasUploads:false,operation:A,signature:'text operation'}],[B,{hasUploads:true,operation:S,signature:'SECRET UPLOAD ID'}]])});
  drafts.save(B,{session:S,messages:new Map([[S,'仅 B 草稿']]),images:new Map(),title:''});
  const reloaded=tabWorkspaceDrafts(tab);
  assert.deepEqual(reloaded.get(A).pastes.get(S),[{number:2,text:'仅 A 文本附件'}]);
  assert.equal(reloaded.get(B).pastes.size,0);
  assert.deepEqual(reloaded.get(A).prompts.get(S),{text:'仅 A 提示',mode:'append'});
  assert.deepEqual(reloaded.get(A).prompts.get(B),{text:'',mode:'override'});
  assert.equal(reloaded.get(B).prompts.size,0);
  assert.deepEqual(reloaded.get(A).inspectors.get(S),{open:true,space:'session',tab:'task-panel'});
  assert.equal(reloaded.get(A).inspectors.get(B).open,false);
  assert.equal(reloaded.get(B).inspectors.size,0);
  assert.equal(reloaded.get(A).messages.get(S),'仅 A 草稿');assert.equal(reloaded.get(A).images.get(S),'relative/path.png');
  assert.equal(reloaded.get(B).messages.get(S),'仅 B 草稿');assert.equal(reloaded.get(A).title,'A draft title');
  assert.deepEqual(reloaded.get(A).retries.get(S),{operation:A,signature:'text operation',hasUploads:false});
  assert.doesNotMatch([...tab.data.values()].join(''),/SECRET UPLOAD ID/);
  assert.equal(tabWorkspaceDrafts(otherTab).get(A).session,null);
  reloaded.clear();assert.equal(reloaded.get(A).messages.size,0);
});

test('old links resolve only to the explicit unique default workspace',()=>{
  const legacy='#session='+S,scoped={workspace:B,session:S};
  assert.equal(resolveWorkbenchLink(legacy,[row(A)]),null);
  assert.deepEqual(resolveWorkbenchLink(legacy,[row(A),{...row(B),default:true}]),scoped);
  assert.equal(resolveWorkbenchLink(legacy,[{...row(A),default:true},{...row(B),default:true}]),null);
  assert.equal(resolveWorkbenchLink(legacy,[{...row(B),default:'true'}]),null);
  assert.equal(resolveWorkbenchLink(legacy+'&junk=true',[{...row(B),default:true}]),null);
  assert.deepEqual(resolveWorkbenchLink(workspaceHash(B,S),[{...row(A),default:true}]),scoped);
});

function picker(client,{beforeSelect=()=>{},newOperation=()=>S}={},viewOptions={}){
  const nodes=new Map(),state={live:true},selected=[],timers=new Set();
  const clock={setInterval(fn){timers.add(fn);return fn;},clearInterval(fn){timers.delete(fn);},setTimeout,clearTimeout};
  const doc={defaultView:{addEventListener(){}},addEventListener(){},getElementById(id){if(!nodes.has(id))nodes.set(id,doc.createElement('div'));return nodes.get(id);},createElement:tag=>{
    const node=new Node(tag);node.style={};node.classList={toggle(name,force){const set=new Set(node.className.split(/\s+/).filter(Boolean));const on=force===undefined?!set.has(name):!!force;if(on)set.add(name);else set.delete(name);node.className=[...set].join(' ');return on;},contains:name=>node.className.split(/\s+/).includes(name)};node.focus=()=>{doc.activeElement=node;};node.querySelectorAll=selector=>node.childNodes.flatMap(x=>{const child=x.childNodes[0];return selector==='button'&&child?.tagName==='BUTTON'?[child]:[];});
    Object.defineProperty(node,'firstElementChild',{get(){return this.childNodes[0];}});node.removeAttribute=key=>delete node.attributes[key];
    node.remove=()=>{const list=nodes.get('workbench-list');if(list)list.childNodes=list.childNodes.filter(child=>child!==node);};return node;
  }};
  doc.body=doc.createElement('body');
  const get=id=>doc.getElementById(id);const dialog=get('workbench-directory-dialog');dialog.showModal=()=>{dialog.open=true;};dialog.close=()=>{dialog.open=false;dialog.dispatch('close');};
  const storage=viewOptions.storage??memoryStorage();
  const view=createWorkbenchView({document:doc,clock,newOperation,storage,client:{open:async id=>row(id),directorySessions:async()=>null,activity:async()=>new Set(),
    sessions:async()=>({sessions:[],has_more:false,next_cursor:null}),...client},live:()=>state.live,beforeSelect,onSelect:(row,sid,options)=>selected.push(options.manage?[row.id,sid,'manage']:[row.id,sid]),...viewOptions}).bind();
  const tick=()=>{for(const timer of timers)timer();};
  return {doc,get,dialog,state,view,selected,tick,timers,storage};
}

test('host directory picker: cancel invalidates late reads, protected roots cannot be registered, fail then retry',async()=>{
  const pending=defer(),calls=[];let attempts=0;
  const f=picker({browse(directory){calls.push(['browse',directory]);return calls.length===1?pending.promise:
    Promise.resolve(directory==='/host'?{current:'/host',parent:null,selectable:false,directories:[{name:'A',path:'/host/project'}]}:
      directory?{current:directory,parent:'/host',selectable:true,directories:[]}:{current:null,parent:null,directories:[{name:'host',path:'/host'}]});},
    add(directory){calls.push(['add',directory]);return ++attempts===1?Promise.reject(Error('启动失败')):Promise.resolve(row(A,directory));}});
  f.view.initialize([],null);assert.equal(f.get('workbench-sessions').hidden,true);
  f.get('workbench-add').focus();f.get('workbench-add').onclick();
  f.dialog.dispatch('cancel',{preventDefault(){}});assert.equal(f.doc.activeElement,f.get('workbench-add'));
  pending.resolve({current:null,parent:null,directories:[{name:'old',path:'/old'}]});await settle();
  assert.equal(f.get('workbench-directory-list').children.length,0);assert.equal(f.selected.length,0);
  f.get('workbench-add').onclick();await settle();
  f.get('workbench-directory-list').children[0].firstElementChild.onclick();await settle();
  assert.equal(f.get('workbench-directory-confirm').disabled,true);
  f.get('workbench-directory-confirm').onclick();assert.equal(attempts,0);
  f.get('workbench-directory-list').children[0].firstElementChild.onclick();await settle();
  assert.equal(f.get('workbench-directory-confirm').disabled,false);
  f.get('workbench-directory-confirm').onclick();await settle();
  assert.match(f.get('workbench-directory-status').textContent,/启动失败/);assert.equal(f.dialog.open,true);assert.deepEqual(f.selected,[]);
  f.get('workbench-directory-confirm').onclick();await settle();
  assert.deepEqual(calls.filter(x=>x[0]==='add'),[['add','/host/project'],['add','/host/project']]);
  assert.deepEqual(f.selected,[]);
  const branch=f.get('workbench-list').children[0];
  assert.equal(branch.dataset.workspaceId,A);
  assert.ok(descendants(branch).some(n=>n.dataset.workspaceSessions!==undefined&&!n.hidden));
  const toggle=descendants(branch).find(n=>n.dataset.workspaceToggle!==undefined);
  assert.ok(toggle&&toggle.getAttribute('aria-expanded')==='true');
  assert.equal(f.dialog.open,false);
});

test('workspaces start collapsed and a refresh keeps the per-tab expand state',async()=>{
  const storage=memoryStorage();
  const branchOf=(f,id)=>f.get('workbench-list').children.find(node=>node.dataset.workspaceId===id);
  const toggleOf=branch=>descendants(branch).find(node=>node.dataset.workspaceToggle!==undefined);
  const first=picker({}, {}, {storage});
  first.view.initialize([row(A),row(B)],null);await settle();
  assert.equal(toggleOf(branchOf(first,A)).getAttribute('aria-expanded'),'false');
  assert.equal(toggleOf(branchOf(first,B)).getAttribute('aria-expanded'),'false');
  toggleOf(branchOf(first,A)).onclick();
  assert.equal(toggleOf(branchOf(first,A)).getAttribute('aria-expanded'),'true');

  const refreshed=picker({}, {}, {storage});
  refreshed.view.initialize([row(A),row(B)],null);await settle();
  assert.equal(toggleOf(branchOf(refreshed,A)).getAttribute('aria-expanded'),'true');
  assert.equal(toggleOf(branchOf(refreshed,B)).getAttribute('aria-expanded'),'false');
});

test('restoring the current workspace does not force its branch open',async()=>{
  const f=picker({});
  f.view.initialize([row(A)],null);await settle();
  f.view.setCurrent(row(A));await settle();
  const branch=f.get('workbench-list').children[0];
  const toggle=descendants(branch).find(node=>node.dataset.workspaceToggle!==undefined);
  const panel=descendants(branch).find(node=>node.dataset.workspaceSessions!==undefined);
  assert.equal(toggle.getAttribute('aria-expanded'),'false');
  assert.equal(panel.hidden,true);
});

test('absolute host path jumps only browse; rejected paths cannot add the last directory',async()=>{
  const calls=[],home='/home/user',target=home+'/other/deep/project';
  const f=picker({async browse(path){
    calls.push(['browse',path]);
    if(path===null)return {current:null,parent:null,selectable:false,directories:[{name:'user',path:home}]};
    if(path!==target)throw Error('outside allowed roots');
    return {current:target,parent:home+'/other/deep',selectable:true,directories:[]};
  },async add(path){calls.push(['add',path]);return row(A,path);}});
  f.view.initialize([],null);f.get('workbench-add').onclick();await settle();
  const input=f.get('workbench-directory-path'),confirm=f.get('workbench-directory-confirm');
  async function jump(path){input.value=path;input.oninput();f.get('workbench-directory-form').onsubmit({preventDefault(){}});await settle();}
  await jump('relative');assert.match(f.get('workbench-directory-status').textContent,/绝对路径/);
  await jump(target);assert.equal(confirm.disabled,false);assert.equal(f.get('workbench-directory-current').textContent,target);
  await jump('/outside');assert.equal(confirm.disabled,true);confirm.onclick();
  assert.match(f.get('workbench-directory-status').textContent,/不在允许范围/);
  assert.deepEqual(calls,[['browse',null],['browse',target],['browse','/outside']]);
  await jump(target);confirm.onclick();await settle();
  assert.deepEqual(calls.slice(-2),[['browse',target],['add',target]]);
});

test('opening a session signals loading before host RPC and releases it on failed verification',async()=>{
  const steps=[],pending=defer();
  const f=picker({
    open(id){steps.push('open');return row(id);},
    verifySession(){steps.push('verify');return pending.promise;}
  },{},{beginSessionOpen(sid,wid){assert.equal(sid,S);assert.equal(wid,A);steps.push('loading');return ()=>steps.push('done');}});
  f.view.initialize([row(A)],null);
  const result=f.view.switchTo(A,S);
  await settle();
  assert.deepEqual(steps,['loading','open','verify']);
  pending.reject(Error('missing'));
  assert.equal(await result,false);
  assert.equal(steps.at(-1),'done');
  assert.deepEqual(f.selected,[]);
});

test('sidebar passes the target workspace to the draft guard before opening a session',async()=>{
  const targets=[];
  const f=picker({open:async id=>row(id),verifySession:async()=>({id:S})},{
    beforeSelect:id=>{targets.push(id);if(id!==A)throw Error('未保存附件');},
  });
  f.view.initialize([row(A),row(B)],row(A));await settle();
  assert.equal(await f.view.switchTo(A,S),true);
  assert.equal(await f.view.switchTo(B,S),false);
  assert.deepEqual(targets,[A,B]);
  assert.deepEqual(f.selected,[[A,S]]);
});

test('invalid cross-workspace session, late previous navigation and unsaved edits cannot switch the visible view',async()=>{
  const first=defer();let dirty=false,failed=0,opens=0,delay=false;
  const f=picker({open(id){opens++;if(delay){delay=false;return first.promise;}return Promise.resolve(row(id));},
    verifySession(_row,_id){return Promise.reject(Error('未找到会话'));}},{beforeSelect:()=>{if(dirty)throw Error('未保存附件');}});
  f.view.initialize([row(A),row(B)],row(A));await settle();delay=true;
  const old=f.view.switchTo(B,null,()=>{},()=>true);
  assert.equal(await f.view.switchTo(A,S,()=>failed++,()=>true),false);
  first.resolve(row(B));assert.equal(await old,false);assert.equal(failed,1);
  assert.equal(f.get('workbench-current').dataset.workspaceId,A);assert.deepEqual(f.selected,[]);
  const beforeDirty=opens;
  dirty=true;assert.equal(await f.view.switchTo(B,null),false);assert.equal(opens,beforeDirty);
  assert.match(f.get('workbench-status').textContent,/未保存附件/);
  const state=createState();state.workbench=true;state.workspaceId=null;assert.equal(workspaceWritable(state),false);
  state.workspaceId=B;state.workbenchArchived=true;assert.equal(workspaceWritable(state),false);
});

test('same-name workspace branches keep their own sessions; create and manage by row UUID',async()=>{
  const calls=[];
  const rows=[row(A,'/a/project'),row(B,'/b/project')];let attempts=0;
  const f=picker({open:async id=>rows.find(x=>x.id===id),
    sessions:async(id,lifecycle,cursor)=>{calls.push(['sessions',id,lifecycle,cursor]);return {sessions:id===A?[{id:S,title:'Session in A'}]:[],next_cursor:id===A&&!cursor?'a-cursor':null,has_more:id===A&&!cursor};},
    verifySession:async(row,id)=>{calls.push(['verify',row.id,id]);return {id,title:'Session in A'};},
    create:async(row,op)=>{calls.push(['create',row.id,op]);if(++attempts===1)throw Error('reply lost');return {id:S,title:'新会话'};}});
  f.view.initialize(rows,null);
  const [a,b]=f.get('workbench-list').children;
  const control=(branch,key)=>descendants(branch).find(n=>key in n.dataset);
  assert.equal(control(a,'workspaceToggle')?.getAttribute('aria-expanded'),'false');
  assert.equal(control(b,'workspaceToggle')?.getAttribute('aria-expanded'),'false');
  control(a,'workspaceToggle').onclick();control(b,'workspaceToggle').onclick();
  await settle();
  assert.deepEqual(f.selected,[]);assert.ok(!control(a,'workspaceSessions').hidden&&!control(b,'workspaceSessions').hidden);
  assert.equal(control(a,'workspaceToggle').title,'/a/project');
  assert.equal(control(b,'workspaceToggle').title,'/b/project');
  assert.ok(!descendants(a).some(n=>n.textContent==='/a/project'),'workspace path is hover-only, not printed inline');
  assert.ok(!descendants(b).some(n=>n.textContent==='/b/project'),'workspace path is hover-only, not printed inline');
  assert.equal(control(a,'sessionId').textContent,'Session in A');assert.equal(control(b,'sessionId'),undefined);
  descendants(a).find(n=>n.textContent==='加载更多'&&n.tagName==='BUTTON').onclick();await settle();
  assert.ok(calls.some(x=>x[0]==='sessions'&&x[1]===A&&x[3]==='a-cursor'));
  const plus=control(b,'workspaceNewSession');plus.onclick();await settle();assert.deepEqual(f.selected,[]);
  plus.onclick();await settle();assert.deepEqual(f.selected,[[B,S]]);
  assert.deepEqual(calls.filter(x=>x[0]==='create'),[['create',B,S],['create',B,S]]);
  control(a,'sessionId').onclick();await settle();
  assert.deepEqual(calls.filter(x=>x[0]==='verify'),[['verify',A,S]]);assert.deepEqual(f.selected,[[B,S],[A,S]]);
  const manage=control(b,'workspaceManage');assert.equal(manage.getAttribute('aria-controls'),'workbench-management-dialog');
  manage.onclick();await settle();assert.deepEqual(f.selected.at(-1),[B,null,'manage']);
});

test('automatic branch reads are bounded and a queued refresh does not duplicate an in-flight branch read',async()=>{
  const ids=Array.from({length:9},(_,i)=>A.slice(0,-1)+(i+1)),rows=ids.map(id=>row(id));
  const pending=[],active=new Set();let peak=0;
  const f=picker({list:async()=>rows,sessions(id){
    assert.ok(!active.has(id),'one session-list request per workspace');
    active.add(id);peak=Math.max(peak,active.size);
    const next=defer();pending.push(()=>{active.delete(id);next.resolve({sessions:[{id:S,title:id}],next_cursor:null});});
    return next.promise;
  }});
  f.view.initialize(rows,null);await settle();
  assert.equal(f.get('workbench-list').children.length,9);assert.equal(active.size,4);
  await f.view.refresh();assert.equal(active.size,4);
  let count=0;
  while(pending.length){assert.ok(count++<15,'the queue should drain');pending.shift()();await settle();}
  assert.equal(peak,4);
  assert.deepEqual(f.get('workbench-list').children.map(branch=>descendants(branch).find(n=>n.dataset.sessionId===S)?.textContent),ids);
});

test('cold directory summaries fill the tree without any worker open, activity poll or selected session',async()=>{
  const rows=[A,B].map(id=>({...row(id),status:'stopped'})),slow=defer(),seen=[];
  const f=picker({
    open:id=>assert.fail('automatic open '+id),sessions:id=>assert.fail('scoped list '+id),
    activity:id=>assert.fail('activity for stopped worker '+id),
    directorySessions:async id=>{seen.push(id);if(id===A)await slow.promise;return {workspace:rows.find(row=>row.id===id),sessions:[{id:S,title:id}],next_cursor:null};},
  });
  f.view.initialize(rows,null);await settle();
  const [first,second]=f.get('workbench-list').children;
  assert.deepEqual(seen,[A,B]);
  assert.ok(!descendants(first).some(node=>node.dataset.sessionId));
  assert.equal(descendants(second).find(node=>node.dataset.sessionId===S)?.textContent,B);
  assert.deepEqual(f.selected,[]);
  slow.resolve();await settle();f.tick();await settle();
  assert.equal(descendants(first).find(node=>node.dataset.sessionId===S)?.textContent,A);
  assert.deepEqual(f.selected,[]);
});

test('fallback is per branch, reuses an explicit open and retains active source summaries through archival filtering',async()=>{
  const calls=[],published=[],cold={...row(B),status:'stopped'},next={id:S,title:'old store'};
  const f=picker({
    open:id=>assert.fail('already open or not needed '+id),
    directorySessions:async(id,lifecycle)=>{calls.push(['directory',id,lifecycle]);return id===A?null:{workspace:cold,sessions:[],next_cursor:null};},
    sessions:async(id,lifecycle)=>{calls.push(['scoped',id,lifecycle]);return {sessions:lifecycle==='active'?[next]:[],next_cursor:null};},
  },{}, {onSessionsChange:(id,sessions)=>published.push([id,sessions])});
  f.view.initialize([row(A),cold],row(A));await settle();
  assert.deepEqual(calls,[['directory',A,'active'],['directory',B,'active'],['scoped',A,'active']]);
  assert.deepEqual(published.at(-1),[A,[next]]);
  const [first]=f.get('workbench-list').children;
  descendants(first).find(n=>n.tagName==='BUTTON'&&n.textContent==='已归档会话').onclick();await settle();
  assert.deepEqual(calls.slice(3),[['scoped',A,'archived']]);
  assert.deepEqual(published.at(-1),[A,[next]]);
});

test('explicit archive browsing retains the scoped expiry path without opening workers at startup',async()=>{
  const calls=[],cold={...row(A),status:'stopped'},summary={id:S,title:'active summary'},archived={id:S,title:'archived summary'};
  let opened=false;
  const f=picker({
    directorySessions:async(id,lifecycle)=>{calls.push(['directory',id,lifecycle]);return {workspace:opened?row(A):cold,sessions:[summary],next_cursor:null};},
    open:async id=>{calls.push(['open',id]);opened=true;return row(A);},
    sessions:async(id,lifecycle)=>{calls.push(['scoped',id,lifecycle]);return {sessions:[archived],next_cursor:null};},
  });
  f.view.initialize([cold],null);await settle();
  assert.deepEqual(calls,[['directory',A,'active']]);
  const [branch]=f.get('workbench-list').children;
  const toggle=text=>descendants(branch).find(n=>n.tagName==='BUTTON'&&n.textContent===text);
  toggle('已归档会话').onclick();await settle();
  assert.deepEqual(calls,[['directory',A,'active'],['open',A],['scoped',A,'archived']]);
  assert.equal(descendants(branch).find(n=>n.dataset.sessionId===S)?.textContent,archived.title);
  assert.deepEqual(f.selected,[]);
  toggle('返回活动会话').onclick();await settle();
  assert.deepEqual(calls.slice(3),[['directory',A,'active']]);
  assert.equal(descendants(branch).find(n=>n.dataset.sessionId===S)?.textContent,summary.title);
});

test('selecting the initial workspace shares a legacy open and preserves branch updates during hydration',async()=>{
  const opened=defer(),calls=[],cold={...row(A),status:'stopped'};
  const f=picker({
    open:id=>{calls.push(['open',id]);return opened.promise;},
    directorySessions:async(id)=>{calls.push(['directory',id]);return id===A?null:{workspace:{...row(B),status:'archived'},sessions:[],next_cursor:null};},
    sessions:async id=>{calls.push(['scoped',id]);return {sessions:[{id:S,title:'selected'}],next_cursor:null};},
  });
  f.view.initialize([cold,row(B)],null);const explicit=f.view.open(A);await settle();
  assert.deepEqual(calls,[['directory',A],['directory',B],['open',A]]);
  assert.deepEqual(f.get('workbench-list').children.map(n=>n.dataset.workspaceId),[A]);
  opened.resolve(row(A));f.view.setCurrent(await explicit);await settle();
  assert.deepEqual(calls,[['directory',A],['directory',B],['open',A],['scoped',A]]);
  assert.deepEqual(f.get('workbench-list').children.map(n=>n.dataset.workspaceId),[A]);
  assert.equal(f.get('workbench-current').dataset.workspaceId,A);
});

test('workspace activity uses the scoped read and supports migrated route aliases and older workers',async()=>{
  const s='00000000-0000-4000-8000-00000000000a';
  const seen=[];let snapshot={workspace:{workspace_id:A},running_session_ids:[s,s.toUpperCase()],pending_approval_session_ids:[S,S.toUpperCase()]};
  const client=createWorkbenchClient({callAt:async(...args)=>{seen.push(args);return snapshot;}});
  assert.deepEqual(await client.activity(A),{running:new Set([s]),pendingApproval:new Set([S])});
  assert.deepEqual(seen,[[A,'workspace.get',{},5000]]);
  snapshot={workspace:{workspace_id:A}};
  assert.deepEqual(await client.activity(A),{running:new Set(),pendingApproval:new Set()});
  snapshot.running_session_ids=['invalid'];
  await assert.rejects(client.activity(A),/无效的运行状态/);
  snapshot={workspace:{workspace_id:A},pending_approval_session_ids:['invalid']};
  await assert.rejects(client.activity(A),/无效的运行状态/);
  // The server maps the registered route A to the internal UUID B on migrated workspaces.
  snapshot={workspace:{workspace_id:B},running_session_ids:[S],pending_approval_session_ids:[]};
  assert.deepEqual(await client.activity(A),{running:new Set([S]),pendingApproval:new Set()});
  snapshot.workspace.workspace_id='invalid';
  await assert.rejects(client.activity(A),/无效的运行状态/);
});

test('running markers are workspace-scoped and update without replacing the focused session or pages',async()=>{
  const offPage='00000000-0000-4000-8000-00000000000a';
  const active=new Map([[A,[offPage]],[B,[]]]),reads=[];
  const f=picker({activity:async id=>new Set(active.get(id)),sessions:async(id,lifecycle,cursor)=>{
    reads.push([id,lifecycle,cursor]);
    if(lifecycle==='archived')return {sessions:[],next_cursor:null};
    return {sessions:cursor?[{id:offPage,title:'下页会话'}]:[{id:S,title:'会话',status:'active'}],next_cursor:id===A&&!cursor?'next':null};
  }});
  f.view.initialize([row(A),row(B)],row(A));f.view.setSession(S);await settle();
  const [a,b]=f.get('workbench-list').children;
  const open=(root,id)=>descendants(root).find(node=>node.dataset.sessionId===id);
  const showing=root=>descendants(root).filter(node=>node.getAttribute('aria-label')==='运行中'&&!node.hidden).length;
  const current=f.get('workbench-current');
  assert.equal(showing(a),1);assert.equal(showing(open(a,S)),0);assert.equal(showing(b),0);assert.equal(showing(current),1);
  active.set(A,[S,offPage]);f.view.refreshActivity(A);await settle();
  assert.equal(showing(a),2);assert.equal(showing(open(a,S)),1);
  assert.equal(open(a,S).getAttribute('aria-current'),'page');
  assert.equal(open(b,S).getAttribute('aria-current'),null);
  descendants(a).find(n=>n.textContent==='加载更多'&&n.tagName==='BUTTON').onclick();await settle();
  assert.equal(showing(open(a,offPage)),1);
  const focused=open(a,S);focused.focus();
  const before=reads.length;
  active.set(A,[offPage]);active.set(B,[S]);f.tick();await settle();
  assert.equal(showing(open(a,S)),0);assert.equal(showing(a),2);assert.equal(showing(b),2);
  assert.equal(showing(current),1);assert.equal(open(a,S),focused);assert.equal(f.doc.activeElement,focused);
  assert.equal(reads.length,before,'activity refresh must not reload session pages');
  descendants(a).find(n=>n.textContent==='已归档会话'&&n.tagName==='BUTTON').onclick();await settle();
  assert.equal(showing(a),1,'a running session not in the current list still marks its workspace');
  active.set(A,[]);f.view.refreshActivity(A);await settle();
  assert.equal(showing(a),0);assert.equal(showing(current),0);assert.equal(showing(b),2);
  f.view.showLegacy();assert.equal(f.timers.size,0);
});

test('late cold directory cannot undo an explicit open, but subsequent stop observations clear the badge',async()=>{
  const pending=defer(),cold={...row(A),status:'stopped'};let reads=0,unavailable=false;
  const f=picker({directorySessions:()=>pending.promise,activity:async()=>{
    reads++;if(unavailable)throw Object.assign(Error('workspace is not ready'),{code:-32012});return new Set([S]);
  }});
  const marks=()=>descendants(f.get('workbench-current')).filter(n=>n.getAttribute('aria-label')==='运行中'&&!n.hidden).length;
  f.view.initialize([cold],null);f.view.setCurrent(await f.view.open(A));
  assert.equal(reads,0,'activity is serialized behind the pending directory page');
  pending.resolve({workspace:cold,sessions:[{id:S,title:'old directory'}],next_cursor:null});await settle();
  assert.equal(reads,1,'the old page must not disarm newly confirmed activity');assert.equal(marks(),1);
  f.tick();await settle();assert.equal(reads,2);
  unavailable=true;f.tick();await settle();assert.equal(reads,3);assert.equal(marks(),0);
  f.tick();await settle();assert.equal(reads,3,'a definite NOT_READY disarms polling');
  unavailable=false;f.view.setCurrent(await f.view.open(A));await settle();assert.equal(reads,4);assert.equal(marks(),1);
  f.view.refreshCurrent();await settle();f.tick();await settle();
  assert.equal(reads,4,'a stopped page started after the open is authoritative');assert.equal(marks(),0);
});

test('a scoped activity read is serialized with branch loads and ignored after logout',async()=>{
  const dropped=defer();let hits=0;
  const f=picker({activity:async()=>{hits+=1;return dropped.promise;}});
  f.view.initialize([row(A)],row(A));await settle();
  f.tick();f.tick();assert.equal(hits,1);
  f.view.reset();dropped.resolve(new Set([S]));await settle();
  assert.equal(f.get('workbench-list').children.length,0);
  assert.equal(f.get('workbench-current').hidden,true);
  f.tick();assert.equal(hits,1);
});

test('settings and top bar contain no directory edit, while managed and legacy keep separate conversation affordances',()=>{
  const html=readFileSync(new URL('../../static/index.html',import.meta.url),'utf8');
  assert.doesNotMatch(html,/id="workspace-entry"|id="settings-workspace-dir"|下次启动目录/);
  assert.match(html,/id="workbench-add"[^>]+aria-label="添加工作区"/);
  assert.match(html,/id="create-session-toggle"[^>]+>新建会话<[/]button>/);
  assert.match(html,/id="workbench-legacy-note"[^>]+>单目录模式/);
  assert.match(html,/<dialog id="workbench-management-dialog"[^>]+aria-labelledby="workbench-management-title"/);
  assert.match(html,/<details id="workbench-management"[^>]+hidden>/);
});

test('archiving removes the whole branch without blocking archived links or management; restore repopulates sessions',async()=>{
  const a={...row(A),default:true},b={...row(B),archived:true};
  const late=defer(),calls=[];let registered=[a,b];
  const f=picker({list:async()=>registered,open:async id=>registered.find(x=>x.id===id),
    sessions:async id=>{calls.push(id);return calls.length===1?late.promise:{sessions:[{id:S,title:'Restored session'}],next_cursor:null};},
    verifySession:async(_row,id)=>({id,title:'Archived session'})});
  f.view.initialize(registered,a);await settle();
  assert.deepEqual(calls,[A]);
  assert.equal(f.get('workbench-list').children.length,1);
  registered=[{...a,status:'archived'},b];
  f.view.noteCurrentLifecycle('archived');
  assert.equal(f.get('workbench-list').children.length,0);
  assert.equal(f.get('workbench-empty').hidden,false);
  late.resolve({sessions:[{id:S,title:'Stale session'}],next_cursor:null});await settle();
  assert.equal(f.get('workbench-list').children.length,0);
  assert.deepEqual(f.view.resolveLink('#session='+S),{workspace:A,session:S});
  assert.deepEqual(f.view.resolveLink(workspaceHash(B,S)),{workspace:B,session:S});
  assert.equal(await f.view.switchTo(B,S),true);
  assert.equal(await f.view.manage(A),true);
  assert.deepEqual(f.selected,[[B,S],[A,null,'manage']]);
  assert.deepEqual(calls,[A]);
  registered=[a,b];f.view.noteCurrentLifecycle('active');await settle();
  assert.equal(f.get('workbench-empty').hidden,true);
  assert.deepEqual(calls,[A,A]);
  assert.ok(descendants(f.get('workbench-list')).some(n=>n.dataset.sessionId===S));
});

test('current-workspace chrome reflects the registry and a not-yet-opened workspace', () => {
  const alpha = {...row(A, '/host/alpha'), name: 'alpha'}, beta = {...row(B, '/host/beta'), name: 'beta'};
  const f = picker({});
  f.view.initialize([alpha], alpha);
  assert.equal(f.get('workbench-current').hidden, false);
  assert.match(f.get('workbench-current').textContent, /当前工作区：alpha/);
  assert.match(f.get('workbench-current').textContent, /活动/);
  assert.equal(f.get('workbench-current').dataset.workspaceId, A);
  const currentRow = descendants(f.get('workbench-list')).find(node => node.dataset.workspaceId === A);
  assert.equal(currentRow.getAttribute('aria-current'), 'true');
  assert.deepEqual(f.view.chrome(), {total: 1, names: ['alpha'], current: {...alpha, archived: false}});

  f.view.initialize([alpha, beta], null);
  assert.equal(f.get('workbench-current').hidden, false);
  assert.match(f.get('workbench-current').textContent, /未打开工作区（已登记 2 个）/);
  assert.deepEqual(f.view.chrome(), {total: 2, names: ['alpha', 'beta'], current: null});
  f.view.reset();
  assert.equal(f.get('workbench-current').hidden, true);
});

test('registering the same directory again reports that it was already registered', async () => {
  const calls = [];
  const f = picker({
    browse: async () => ({current: '/host/project', parent: null, selectable: true, directories: []}),
    add: async directory => { calls.push(directory); return row(A, directory); },
  });
  f.view.initialize([], null);
  f.get('workbench-add').onclick(); await settle();
  f.get('workbench-directory-confirm').onclick(); await settle();
  assert.match(f.get('workbench-status').textContent, /已登记工作区「project」/);
  f.get('workbench-add').onclick(); await settle();
  f.get('workbench-directory-confirm').onclick(); await settle();
  assert.match(f.get('workbench-status').textContent, /该目录已登记为「project」；未重复添加/);
  assert.deepEqual(calls, ['/host/project', '/host/project']);
  assert.equal(f.get('workbench-list').children.length, 1);
});

test('session.create keeps title optional and the view passes the no-model fallback', async () => {
  const seen = [];
  const client = createWorkbenchClient({callAt: async (id, method, params) => {
    assert.equal(id, A); assert.equal(method, 'session.create'); seen.push(params);
    return {id: S, title: params.title ?? 'Untitled'};
  }});
  await client.create(row(A), S, '新会话 10:00:00');
  await client.create(row(A), S, '');
  assert.deepEqual(seen[0], {operation_id: S, title: '新会话 10:00:00'});
  assert.deepEqual(seen[1], {operation_id: S});

  const created = [];
  const f = picker({create: async (_row, operation, title) => { created.push({operation, title}); return {id: S, title}; }},
    {}, {defaultTitle: () => '新会话 19:30:00'});
  f.view.initialize([row(A)], null); await settle();
  const plus = descendants(f.get('workbench-list')).find(node => 'workspaceNewSession' in node.dataset);
  plus.onclick(); await settle();
  assert.deepEqual(created, [{operation: S, title: '新会话 19:30:00'}]);
});

test('workspace search hides non-matching branches without re-creating them', async () => {
  const a = {...row(A, '/a/alpha'), name: 'alpha'};
  const b = {...row(B, '/b/beta'), name: 'beta'};
  const f = picker({list: async () => [a, b], open: async id => [a, b].find(item => item.id === id)});
  f.view.initialize([a, b], null); await settle();
  const search = f.get('workbench-search');
  const branches = f.get('workbench-list').children;
  assert.equal(branches.length, 2);
  search.value = 'ALP'; search.oninput();
  assert.deepEqual(branches.map(branch => branch.hidden), [false, true]);
  assert.equal(f.get('workbench-empty').hidden, true);
  search.value = 'nope'; search.oninput();
  assert.ok(branches.every(branch => branch.hidden));
  assert.equal(f.get('workbench-empty').hidden, false);
  assert.equal(f.get('workbench-empty').textContent, '无匹配');
  search.value = ''; search.oninput();
  assert.ok(branches.every(branch => !branch.hidden));
  assert.equal(f.get('workbench-empty').hidden, true);
  assert.equal(f.get('workbench-list').children, branches);
});

test('session row menu exposes fix-title, copy-id, archive, and stop disabled when stopped', async () => {
  const archived = [], stopped = [], fixed = [];
  let running = new Set();
  const f = picker({
    list: async () => [row(A)],
    open: async () => row(A),
    sessions: async () => ({sessions: [{id: S, title: 'demo'}], next_cursor: null, has_more: false}),
    activity: async () => running,
    archiveSession: async (wid, sid, op) => { archived.push({wid, sid, op}); return {}; },
    stopSession: async (wid, sid, mode) => { stopped.push({wid, sid, mode}); return {}; },
  }, {}, {onSessionFixTitle: (wid, sid, session) => fixed.push({wid, sid, title: session?.title})});
  f.view.initialize([row(A)], row(A)); await settle();
  const menuBtn = descendants(f.get('workbench-list')).find(node => node.dataset.sessionMenu === S);
  assert.ok(menuBtn, 'session row must expose a menu trigger');
  assert.equal(menuBtn.getAttribute('aria-haspopup'), 'menu');
  menuBtn.getBoundingClientRect = () => ({left: 220, right: 246, top: 180, bottom: 206, width: 26, height: 26});
  menuBtn.onclick();
  const menu = descendants(f.doc.body).find(node => node.className.includes('workbench-session-menu'));
  assert.ok(menu && !menu.hidden);
  assert.equal(menu.style.right, 'auto', 'floating session menu must reset inherited .app-menu right:0');
  const [fixItem, forkItem, copyItem, archiveItem, stopItem] = menu.childNodes;
  assert.equal(fixItem.dataset.sessionAction, 'fix-title');
  assert.equal(fixItem.textContent, '修改标题');
  assert.equal(fixItem.disabled, false);
  assert.equal(forkItem.dataset.sessionAction, 'fork');
  assert.equal(forkItem.textContent, '分叉会话');
  assert.equal(forkItem.disabled, false);
  assert.equal(copyItem.dataset.sessionAction, 'copy-id');
  assert.equal(copyItem.title, S);
  assert.equal(archiveItem.dataset.sessionAction, 'archive');
  assert.equal(archiveItem.disabled, false);
  assert.equal(stopItem.dataset.sessionAction, 'stop');
  assert.equal(stopItem.disabled, true, 'stop must be disabled when session is not running');

  await fixItem.onclick();
  assert.deepEqual(fixed, [{wid: A, sid: S, title: 'demo'}]);
  assert.equal(menu.hidden, true);
  menuBtn.onclick();
  running = new Set([S]);
  await f.view.refreshActivity();
  assert.equal(stopItem.disabled, false, 'stop becomes enabled when session is running');
  await stopItem.onclick();
  assert.deepEqual(stopped, [{wid: A, sid: S, mode: 'immediate'}]);
  assert.equal(menu.hidden, true);

  menuBtn.onclick();
  await archiveItem.onclick();
  assert.equal(archived.length, 1);
  assert.equal(archived[0].wid, A);
  assert.equal(archived[0].sid, S);
});

test('sidebar forks the chosen session in its workspace without selecting the source', async()=>{
  const rows=[row(A,'/a'),row(B,'/b')],calls=[],forkId=A.slice(0,-1)+'4';
  const client=createWorkbenchClient({callAt:async (...args)=>{
    calls.push(args);
    if(calls.length===1)throw Object.assign(new Error('no answer'),{data:{reason:'no_completed_answer'}});
    return {id:forkId,title:'分支 · demo'};
  }});
  const f=picker({
    open:async id=>rows.find(item=>item.id===id),
    sessions:async id=>({sessions:id===B?[{id:S,title:'demo'}]:[],has_more:false}),
    forkSession:client.forkSession,
  },{newOperation:()=>A});
  f.view.initialize(rows,rows[0]);await settle();
  const branch=f.get('workbench-list').children[1];
  descendants(branch).find(n=>'workspaceToggle' in n.dataset).onclick();
  await settle();
  const fork=()=>{
    descendants(branch).find(n=>n.dataset.sessionMenu===S).onclick();
    return descendants(f.doc.body).find(n=>n.dataset.sessionAction==='fork').onclick();
  };
  await fork();
  assert.match(f.get('workbench-status').textContent,/还没有完整的助手回复/);
  assert.deepEqual(f.selected,[]);
  await fork();
  assert.deepEqual(calls[1],[B,'session.fork',{session_id:S,operation_id:A}]);
  assert.deepEqual(f.selected,[[B,forkId]]);
});

test('clicking a workspace heading collapses and expands its sessions independently, closing open menus and auto-expanding on create or switch', async () => {
  const S2 = A.slice(0, -1) + '4';
  const rows = [row(A, '/a/alpha'), row(B, '/b/beta')];
  let runningA = new Set([S]);
  const f = picker({
    list: async () => rows,
    open: async id => rows.find(x => x.id === id),
    sessions: async id => ({sessions: [{id: id === A ? S : S2, title: id === A ? 'Session A' : 'Session B'}], next_cursor: null, has_more: false}),
    verifySession: async (_row, id) => ({id, title: id === S ? 'Session A' : 'Session B'}),
    create: async (_row, _op) => ({id: S2, title: 'New Session'}),
    activity: async id => (id === A ? runningA : new Set()),
  });
  f.view.initialize(rows, rows[0]);
  f.view.setSession(S);
  await settle();

  const [a, b] = f.get('workbench-list').children;
  const control = (branch, key) => descendants(branch).find(n => key in n.dataset);
  const toggleA = control(a, 'workspaceToggle'), panelA = control(a, 'workspaceSessions');
  const toggleB = control(b, 'workspaceToggle'), panelB = control(b, 'workspaceSessions');

  assert.equal(toggleA.children.length, 1);
  assert.match(toggleA.children[0].className, /workbench-project-name/);
  assert.equal(toggleA.getAttribute('aria-expanded'), 'true', 'show the owner of the initial session');
  assert.equal(toggleB.getAttribute('aria-expanded'), 'false');
  assert.equal(toggleA.getAttribute('aria-controls'), panelA.id);
  assert.equal(panelA.hidden, false);
  assert.equal(panelB.hidden, true);
  toggleB.onclick();
  assert.equal(toggleA.getAttribute('aria-expanded'), 'true');
  assert.equal(panelA.hidden, false);
  assert.equal(panelB.hidden, false);

  // Open a session menu inside workspace A, then collapse A -> menu closes and B stays expanded.
  const menuBtn = descendants(a).find(n => n.dataset.sessionMenu === S);
  menuBtn.getBoundingClientRect = () => ({left: 200, right: 226, top: 120, bottom: 146, width: 26, height: 26});
  menuBtn.onclick();
  const menu = descendants(f.doc.body).find(n => n.className.includes('workbench-session-menu'));
  assert.equal(menu.hidden, false);

  toggleA.onclick();
  assert.equal(panelA.hidden, true);
  assert.equal(toggleA.getAttribute('aria-expanded'), 'false');
  assert.equal(a.className.split(/\s+/).includes('is-collapsed'), true);
  assert.equal(menu.hidden, true, 'collapsing a branch must close its floating session menu');
  assert.equal(panelB.hidden, false, 'collapsing A must not affect B');
  const locate = descendants(a).find(node => node.title === '定位当前会话');
  assert.equal(locate.hidden, false);
  locate.onclick();
  assert.equal(panelA.hidden, false);
  assert.equal(locate.hidden, true);
  toggleA.onclick();

  // Running spinner on workspace A heading stays visible even when collapsed.
  const runningSpinnerOnHeading = descendants(toggleA).find(n => n.getAttribute('aria-label') === '运行中');
  assert.ok(runningSpinnerOnHeading && !runningSpinnerOnHeading.hidden);

  // Refreshing list, activity, and search preserves collapsed state on A.
  await f.view.refresh();
  await f.view.refreshActivity(A);
  await settle();
  assert.equal(panelA.hidden, true);
  assert.equal(toggleA.getAttribute('aria-expanded'), 'false');

  const search = f.get('workbench-search');
  search.value = 'alpha'; search.oninput();
  search.value = ''; search.oninput();
  assert.equal(panelA.hidden, true);

  // Clicking toggleA again expands A.
  toggleA.onclick();
  assert.equal(panelA.hidden, false);
  assert.equal(toggleA.getAttribute('aria-expanded'), 'true');
  assert.equal(a.className.split(/\s+/).includes('is-collapsed'), false);

  // Collapse B, then creating a session in B auto-expands B.
  toggleB.onclick();
  assert.equal(panelB.hidden, true);
  control(b, 'workspaceNewSession').onclick();
  await settle();
  assert.equal(panelB.hidden, false);
  assert.equal(toggleB.getAttribute('aria-expanded'), 'true');

  // Collapse A, then switching to a session in A auto-expands A.
  toggleA.onclick();
  assert.equal(panelA.hidden, true);
  await f.view.switchTo(A, S);
  assert.equal(panelA.hidden, false);
  assert.equal(toggleA.getAttribute('aria-expanded'), 'true');
});

test('local run fallback repaints when active_run_id clears', async () => {
  let active = true;
  const f = picker({sessions:async()=>({sessions:[{id:S,title:'session'}],has_more:false,next_cursor:null})}, {}, {
    isSessionRunning:(wid,sid)=>wid===A&&sid===S&&active,
  });
  f.view.initialize([row(A)], row(A));
  f.view.setSession(S);
  await settle();
  const showing=()=>descendants(f.get('workbench-list')).filter(n=>n.getAttribute('aria-label')==='运行中'&&!n.hidden).length;
  assert.equal(showing(),2,'the current run is visible on both workspace heading and session row before the activity snapshot');
  active=false;
  f.view.refreshSessionStatus();
  assert.equal(showing(),0,'clearing the local run must repaint the session row');
});

test('session rows show compact last activity beside the title and refresh relative labels', async () => {
  const S2 = A.slice(0, -1) + '4', S3 = A.slice(0, -1) + '5';
  const now = {value: Date.parse('2026-12-17T12:00:00Z')};
  const recent = new Date(now.value - 30_000).toISOString();
  const older = new Date(now.value - 3 * 86_400_000).toISOString();
  const f = picker({
    sessions: async () => ({sessions: [
      {id: S, title: '最近会话', updated_at: recent},
      {id: S2, title: '较早会话', updated_at: older},
      {id: S3, title: '旧版会话'},
    ], next_cursor: null, has_more: false}),
  }, {}, {now: () => now.value});
  f.view.initialize([row(A)], row(A)); await settle();
  const branch = f.get('workbench-list').children[0];
  const open = id => descendants(branch).find(node => node.dataset.sessionId === id);
  const time = id => descendants(open(id)).find(node => node.tagName === 'TIME');
  assert.equal(time(S).textContent, '刚刚');
  assert.equal(time(S).hidden, false);
  assert.match(time(S).getAttribute('datetime'), /^2026-12-17T/);
  assert.match(time(S).title, /^最后活动：\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$/);
  assert.equal(time(S2).textContent, '3天');
  assert.equal(time(S3).hidden, true);
  assert.equal(time(S3).textContent, '');
  now.value += 2 * 60_000;
  f.tick(); await settle();
  assert.equal(time(S).textContent, '2分钟');
});

test('noteSessionActivity updates cached sidebar timestamp without full session reload', async () => {
  const a = row(A, '/host/alpha');
  let listCalls = 0;
  const f = picker({
    sessions: async () => {
      listCalls++;
      return {sessions: [{id: S, title: 'Active chat', updated_at: '2026-12-16T12:00:00Z'}], next_cursor: null};
    },
  });
  f.view.initialize([a], a);
  await settle();
  assert.equal(listCalls, 1);
  f.view.noteSessionActivity(A, {id: S, updated_at: '2026-12-18T11:59:30Z'});
  assert.equal(listCalls, 1);
  const time = descendants(f.get('workbench-list')).find(n => n.tagName === 'TIME');
  assert.ok(time);
  assert.equal(time.getAttribute('datetime'), '2026-12-18T11:59:30Z');
});

test('pending approval sessions show an amber dot instead of the running spinner and keep stop enabled', async () => {
  let activityA = {running: new Set([S]), pendingApproval: new Set()};
  let localPending = false;
  const f = picker({
    sessions: async () => ({sessions: [{id: S, title: '审批中会话'}], next_cursor: null, has_more: false}),
    activity: async id => (id === A ? activityA : {running: new Set(), pendingApproval: new Set()}),
  }, {}, {
    isSessionPendingApproval: (wid, sid) => localPending && wid === A && sid === S,
  });
  f.view.initialize([row(A)], row(A));
  f.view.setSession(S);
  await settle();
  const branchA = f.get('workbench-list').children[0];
  const open = descendants(branchA).find(n => n.dataset.sessionId === S);
  const dot = root => descendants(root).find(n => n.getAttribute('aria-label') === '待审批');
  const spinner = root => descendants(root).find(n => n.getAttribute('aria-label') === '运行中');
  const current = f.get('workbench-current');
  assert.equal(dot(open).hidden, true);
  assert.equal(spinner(open).hidden, false);
  // Worker reports pending approval (takes precedence over running spinner).
  activityA = {running: new Set(), pendingApproval: new Set([S])};
  f.view.refreshActivity(A);
  await settle();
  assert.equal(dot(open).hidden, false);
  assert.equal(spinner(open).hidden, true);
  assert.equal(dot(current).hidden, false);
  assert.equal(open.classList.contains('is-pending-approval'), true);
  // Session row menu still permits stopping a session blocked on approval.
  const menuBtn = descendants(branchA).find(n => n.dataset.sessionMenu === S);
  menuBtn.onclick({stopPropagation() {}});
  const stopItem = descendants(f.doc.body).find(n => n.dataset.sessionAction === 'stop');
  assert.equal(stopItem.disabled, false);
  // Local signal works immediately before activity poll catches up.
  activityA = {running: new Set(), pendingApproval: new Set()};
  f.view.refreshActivity(A);
  await settle();
  assert.equal(dot(open).hidden, true);
  localPending = true;
  f.view.refreshSessionStatus();
  assert.equal(dot(open).hidden, false);
  assert.equal(dot(current).hidden, false);
  localPending = false;
  f.view.refreshSessionStatus();
  assert.equal(dot(open).hidden, true);
});

test('workspace search matches uppercase-starting workspaces and fuzzy-searches session titles and IDs across collapsed branches', async () => {
  const S2 = '8475b0ce-ef1a-4460-9685-115dd4e45b6b';
  const S3 = 'c0de1234-5678-4abc-9def-0123456789ab';
  const a = {...row(A, '/home/lanyan/github/AlphaRepo'), name: 'AlphaRepo'};
  const b = {...row(B, '/home/lanyan/github/andren'), name: 'andren'};
  const sessionsByWs = {
    [A]: [{id: S, title: 'Initialize Core Pipeline'}],
    [B]: [
      {id: S2, title: '评估http、websocket实现的可行性'},
      {id: S3, title: 'andren 多智能体代码审核'},
    ],
  };
  const f = picker({
    list: async () => [a, b],
    open: async id => [a, b].find(item => item.id === id),
    directorySessions: async id => ({workspace: [a, b].find(item => item.id === id), sessions: sessionsByWs[id] ?? [], next_cursor: null, has_more: false}),
    sessions: async id => ({sessions: sessionsByWs[id] ?? [], next_cursor: null, has_more: false}),
  });
  f.view.initialize([a, b], null);
  await settle();

  const search = f.get('workbench-search');
  const [branchA, branchB] = f.get('workbench-list').children;
  const panelOf = branch => descendants(branch).find(n => 'workspaceSessions' in n.dataset);
  const sessionRowsOf = branch => descendants(panelOf(branch)).filter(n => n.className === 'workbench-session-row');
  const panelA = panelOf(branchA), panelB = panelOf(branchB);

  // Both start collapsed by default on a fresh session.
  assert.equal(panelA.hidden, true);
  assert.equal(panelB.hidden, true);

  // Uppercase-starting workspace matching: exact, lowercase, uppercase, full-width, CamelCase initials.
  for (const q of ['Alpha', 'alpha', 'ALPHA', 'Ａｌｐｈａ', 'AR']) {
    search.value = q; search.oninput();
    assert.equal(branchA.hidden, false, `AlphaRepo should match ${q}`);
    assert.equal(branchB.hidden, true, `andren should not match ${q}`);
  }

  // Fuzzy session title search auto-expands collapsed branchB and shows only the matching session row.
  search.value = '多智审'; search.oninput();
  assert.equal(branchA.hidden, true);
  assert.equal(branchB.hidden, false);
  assert.equal(panelB.hidden, false, 'matching session should auto-expand its collapsed branch');
  assert.deepEqual(sessionRowsOf(branchB).map(r => r.hidden), [true, false]);

  // Fuzzy / case-insensitive / hyphen-stripped session ID search.
  search.value = '8475B0ceef1a'; search.oninput();
  assert.equal(branchA.hidden, true);
  assert.equal(branchB.hidden, false);
  assert.equal(panelB.hidden, false);
  assert.deepEqual(sessionRowsOf(branchB).map(r => r.hidden), [false, true]);

  // Combined workspace + session multi-token query.
  search.value = 'andren http'; search.oninput();
  assert.equal(branchA.hidden, true);
  assert.equal(branchB.hidden, false);
  assert.equal(panelB.hidden, false);
  assert.deepEqual(sessionRowsOf(branchB).map(r => r.hidden), [false, true]);

  // Clearing search restores all branches, all session rows, and the persisted collapsed state.
  search.value = ''; search.oninput();
  assert.equal(branchA.hidden, false);
  assert.equal(branchB.hidden, false);
  assert.equal(panelA.hidden, true);
  assert.equal(panelB.hidden, true);
  assert.deepEqual(sessionRowsOf(branchB).map(r => r.hidden), [false, false]);
});

test('active workbench search refreshes when async sessions arrive and branch loading toggles data-loading', async () => {
  const S2 = '8475b0ce-ef1a-4460-9685-115dd4e45b6b';
  const a = {...row(A, '/home/lanyan/github/AlphaRepo'), name: 'AlphaRepo'};
  let resolveSessions;
  const f = picker({
    list: async () => [a],
    open: async () => a,
    directorySessions: () => new Promise(resolve => { resolveSessions = resolve; }),
  });
  f.view.initialize([a], null);
  const [branchA] = f.get('workbench-list').children;
  const noteNode = descendants(branchA).find(n => n.className === 'workbench-branch-note');
  assert.equal(noteNode.dataset.loading, 'true', 'loading branch should mark data-loading="true"');

  // Type a session ID before sessions have resolved.
  const search = f.get('workbench-search');
  search.value = '8475b0'; search.oninput();
  assert.equal(branchA.hidden, true);
  assert.equal(f.get('workbench-empty').hidden, false);

  // Resolve sessions asynchronously; the active filter must reveal the match immediately.
  resolveSessions({workspace: a, sessions: [{id: S2, title: '延迟到达的会话'}], next_cursor: null, has_more: false});
  await settle();
  assert.equal(noteNode.dataset.loading, 'false');
  assert.equal(branchA.hidden, false);
  assert.equal(f.get('workbench-empty').hidden, true);
});

test('only SSH workspaces show connection dots across activity polling and reconnect', async () => {
  const localOk = {...row(A, '/host/local'), location: 'local', connection_state: 'connected'};
  let remote = {...row(B, 'ssh://u@host:22/srv/app'), status: 'stopped', location: 'remote', connection_state: 'disconnected'};
  let activityConn = 'connecting';
  const reconnectCalls = [];
  const f = picker({
    directorySessions: async id => ({workspace: id === A ? localOk : remote, sessions: [], next_cursor: null, has_more: false}),
    open: async id => {
      if (id === B) {
        remote = {...remote, status: 'ready', connection_state: 'connecting'};
        return remote;
      }
      return localOk;
    },
    activity: async id => (id === B
      ? {running: new Set(), pendingApproval: new Set(), connectionState: activityConn}
      : {running: new Set(), pendingApproval: new Set(), connectionState: 'connected'}),
    sshReconnect: async id => {
      reconnectCalls.push(id);
      remote = {...remote, status: 'ready', connection_state: 'connected'};
      activityConn = 'connected';
      return {workspace_id: id, reconnected: true, state: 'ready'};
    },
  });
  f.view.initialize([localOk, remote], null);
  await settle();

  const [branchA, branchB] = f.get('workbench-list').children;
  const dotOf = branch => descendants(branch).find(n => n.className === 'workbench-conn-dot');
  assert.equal(dotOf(branchA).hidden, true);
  assert.equal(dotOf(branchA).dataset.conn, undefined);
  assert.equal(dotOf(branchB).hidden, false);
  assert.equal(dotOf(branchB).dataset.conn, 'disconnected');

  // Opening remote workspace flips dot to yellow ('connecting') and marks branch ready so
  // activity polling transitions to green ('connected') even without setCurrent().
  const opened = await f.view.open(B);
  assert.equal(opened.connection_state, 'connecting');
  assert.equal(dotOf(branchB).dataset.conn, 'connecting');
  activityConn = 'connected';
  f.view.refreshActivity(B);
  await settle();
  assert.equal(dotOf(branchB).dataset.conn, 'connected');
  f.view.setCurrent({...opened, connection_state: 'connected'});

  // Passive disconnect updates dot back to red ('disconnected') and reveals reconnect action.
  activityConn = 'disconnected';
  f.view.refreshActivity(B);
  await settle();
  assert.equal(dotOf(branchB).dataset.conn, 'disconnected');
  const reconnectBtn = descendants(branchB).find(n => 'workspaceReconnect' in n.dataset);
  assert.ok(reconnectBtn && !reconnectBtn.hidden);
  const notice = descendants(branchB).find(n => n.className === 'workbench-branch-note');
  assert.match(notice.textContent, /重新连接/);
  reconnectBtn.onclick();
  await settle();
  assert.deepEqual(reconnectCalls, [B]);
  assert.equal(dotOf(branchB).dataset.conn, 'connected');
  assert.equal(reconnectBtn.hidden, true);
  assert.doesNotMatch(notice.textContent, /重新连接/);
});

test('hanging remote workspace open never freezes sidebar controls or blocks switching to another workspace', async () => {
  const hanging = defer();
  const remoteA = {...row(A, 'ssh://u@dead:22/srv/app'), status: 'stopped', location: 'remote', connection_state: 'disconnected'};
  const localB = {...row(B, '/host/healthy'), status: 'ready', location: 'local', connection_state: 'connected'};
  const f = picker({
    directorySessions: async id => ({
      workspace: id === A ? remoteA : localB,
      sessions: id === B ? [{id: S, title: 'Healthy Session'}] : [],
      next_cursor: null,
      has_more: false,
    }),
    open: id => (id === A ? hanging.promise : Promise.resolve(localB)),
    verifySession: async (_row, sid) => ({id: sid, title: 'Healthy Session'}),
  });
  f.view.initialize([remoteA, localB], null);
  await settle();

  const [branchA, branchB] = f.get('workbench-list').children;
  const dotA = descendants(branchA).find(n => n.className === 'workbench-conn-dot');
  const slowSwitch = f.view.switchTo(A, null);
  assert.equal(dotA.dataset.conn, 'connecting', 'in-flight open shows yellow dot');

  // Other workspace actions and add-workspace button must stay enabled while A is hanging.
  assert.equal(f.get('workbench-add').disabled, false);
  const addB = descendants(branchB).find(n => 'workspaceNewSession' in n.dataset);
  const manageB = descendants(branchB).find(n => 'workspaceManage' in n.dataset);
  assert.equal(addB.disabled, false);
  assert.equal(manageB.disabled, false);

  // Clicking a session in B immediately preempts the hanging open on A.
  const sessionB = descendants(branchB).find(n => n.dataset.sessionId === S);
  sessionB.onclick();
  await settle();
  assert.deepEqual(f.selected, [[B, S]]);

  // When the hanging open eventually fails, A turns red and does not clobber B.
  hanging.reject(new Error('SSH timeout'));
  assert.equal(await slowSwitch, false);
  assert.equal(dotA.dataset.conn, 'disconnected');
});

test('missing local workspace folder shows a text status and inline notice without spawning a worker or blocking others', async () => {
  const missingLocal = {...row(A, '/host/deleted'), status: 'stopped', location: 'local', connection_state: 'disconnected'};
  const healthyLocal = {...row(B, '/host/alive'), status: 'ready', location: 'local', connection_state: 'connected'};
  const opened = [], errors = [];
  let dirRestored = false;
  const f = picker({
    open: async id => { opened.push(id); return id === B ? healthyLocal : {...missingLocal, connection_state: 'connected'}; },
    directorySessions: async id => {
      if (id === A) {
        if (!dirRestored) throw Object.assign(new Error('directory is unavailable'), {code: -32602});
        return {workspace: {...missingLocal, connection_state: 'connected'}, sessions: [{id: S, title: 'Recovered'}], next_cursor: null, has_more: false};
      }
      return {workspace: healthyLocal, sessions: [], next_cursor: null, has_more: false};
    },
  }, {}, {onError: err => errors.push(err)});
  f.view.initialize([missingLocal, healthyLocal], null);
  await settle();

  assert.deepEqual(opened, [], 'missing local workspace must not trigger worker open on startup');
  assert.deepEqual(errors, [], 'missing local folder must not fire global error toasts');
  const [branchA] = f.get('workbench-list').children;
  const dotA = descendants(branchA).find(n => n.className === 'workbench-conn-dot');
  const noteA = descendants(branchA).find(n => n.className === 'workbench-branch-note');
  const retryA = descendants(branchA).find(n => n.tagName === 'BUTTON' && n.textContent === '重试');
  const archiveA = descendants(branchA).find(n => n.tagName === 'BUTTON' && n.textContent === '已归档会话');
  const statusA = descendants(branchA).find(n => n.className === 'workbench-project-status');
  assert.equal(dotA.hidden, true);
  assert.equal(statusA.textContent, '目录不可用');
  assert.match(noteA.textContent, /目录不存在/);
  assert.equal(retryA.hidden, false);
  assert.equal(archiveA.hidden, true, 'archive filter button must stay hidden when local directory is missing');

  // Restoring the folder and clicking Retry clears the warning and loads sessions.
  dirRestored = true;
  retryA.onclick();
  await settle();
  assert.equal(dotA.hidden, true);
  assert.equal(statusA.textContent, '');
  assert.equal(archiveA.hidden, false);
  assert.equal(descendants(branchA).find(n => n.dataset.sessionId === S)?.textContent, 'Recovered');
});

test('adding a workspace via directory picker succeeds even while a slow remote switch is hanging', async () => {
  const hanging = defer();
  const C = A.slice(0, -1) + '9';
  const remoteA = {...row(A, 'ssh://u@dead:22/srv/app'), status: 'stopped', location: 'remote', connection_state: 'disconnected'};
  const addedC = {...row(C, '/host/new-proj'), status: 'ready', location: 'local', connection_state: 'connected'};
  const added = [];
  const f = picker({
    directorySessions: async id => ({workspace: id === A ? remoteA : addedC, sessions: [], next_cursor: null, has_more: false}),
    open: id => (id === A ? hanging.promise : Promise.resolve(addedC)),
    browse: async () => ({current: '/host/new-proj', parent: '/host', selectable: true, directories: []}),
    add: async dir => { added.push(dir); return addedC; },
  });
  f.view.initialize([remoteA], null);
  await settle();

  const slowSwitch = f.view.switchTo(A, null);
  f.get('workbench-add').onclick();
  await settle();
  assert.equal(f.dialog.open, true);
  assert.equal(f.get('workbench-directory-confirm').disabled, false);
  f.get('workbench-directory-confirm').onclick();
  await settle();
  assert.deepEqual(added, ['/host/new-proj']);
  assert.equal(f.dialog.open, false);

  hanging.reject(new Error('timeout'));
  assert.equal(await slowSwitch, false);
});

test('client.activity forwards connection_state only when present and valid', async () => {
  let payload = {workspace: {workspace_id: A, connection_state: 'connecting'}, running_session_ids: [], pending_approval_session_ids: []};
  const client = createWorkbenchClient({callAt: async () => payload});
  assert.deepEqual(await client.activity(A), {running: new Set(), pendingApproval: new Set(), connectionState: 'connecting'});
  payload = {workspace: {workspace_id: A, connection_state: 'bogus'}, running_session_ids: [], pending_approval_session_ids: []};
  assert.deepEqual(await client.activity(A), {running: new Set(), pendingApproval: new Set()});
  payload = {
    workspace: {
      workspace_id: A,
      connection_state: 'disconnected',
      remote_state: 'helper_version_mismatch',
      remote_detail: 'installed pa-helper versions ["0.2.6"] do not match expected 0.2.9',
    },
    running_session_ids: [],
    pending_approval_session_ids: [],
  };
  assert.deepEqual(await client.activity(A), {
    running: new Set(),
    pendingApproval: new Set(),
    connectionState: 'disconnected',
    remoteState: 'helper_version_mismatch',
    remoteDetail: 'installed pa-helper versions ["0.2.6"] do not match expected 0.2.9',
  });
});

test('client.sshInstallHelperForWorkspace sends workspace_id with explicit confirm_install and extended timeout', async () => {
  const calls = [];
  const client = createWorkbenchClient({
    host: async (method, params, timeout) => {
      calls.push({method, params, timeout});
      return {installed: true, helper_version: '0.2.9', workspace_id: A, reconnected: true};
    },
  });
  await assert.rejects(() => client.sshInstallHelperForWorkspace(''), /工作区/);
  const res = await client.sshInstallHelperForWorkspace(A, 'SHA256:abc');
  assert.equal(res.reconnected, true);
  assert.deepEqual(calls, [{
    method: 'workbench.ssh.install_helper',
    params: {workspace_id: A, confirm_install: true, trust_host_key_sha256: 'SHA256:abc'},
    timeout: 140000,
  }]);
});

test('reconnect helper version mismatch reveals inline upgrade action that installs and reconnects', async () => {
  let remote = {...row(B, 'ssh://u@host:22/srv/app'), status: 'ready', location: 'remote', connection_state: 'disconnected'};
  const installDeferred = defer();
  const installCalls = [];
  let sessionListLoads = 0;
  const f = picker({
    directorySessions: async () => ({
      workspace: remote,
      sessions: [{id: S, title: 'Existing Remote Session'}],
      next_cursor: null,
      has_more: false,
    }),
    sessions: async () => {
      sessionListLoads++;
      return {sessions: [{id: S, title: 'Existing Remote Session'}], next_cursor: null, has_more: false};
    },
    activity: async () => ({running: new Set(), pendingApproval: new Set(), connectionState: remote.connection_state}),
    sshReconnect: async id => ({
      workspace_id: id,
      reconnected: false,
      state: 'helper_version_mismatch',
      detail: 'installed pa-helper versions ["0.2.6"] do not match expected 0.2.9; upgrade confirmation required',
    }),
    sshInstallHelperForWorkspace: id => {
      installCalls.push(id);
      return installDeferred.promise;
    },
  });
  f.view.initialize([remote], null);
  await settle();

  const [branchB] = f.get('workbench-list').children;
  const dot = descendants(branchB).find(n => n.className === 'workbench-conn-dot');
  const noteNode = descendants(branchB).find(n => n.className === 'workbench-branch-note');
  const reconnectBtn = descendants(branchB).find(n => 'workspaceReconnect' in n.dataset);
  const installBtn = descendants(branchB).find(n => 'workspaceInstallHelper' in n.dataset);
  assert.equal(installBtn.hidden, true, 'upgrade button stays hidden until mismatch is detected');

  // Reconnect detects helper_version_mismatch and surfaces inline "升级 helper" action.
  reconnectBtn.onclick();
  await settle();
  assert.equal(dot.dataset.conn, 'disconnected');
  assert.equal(installBtn.hidden, false);
  assert.equal(installBtn.textContent, '升级 helper');
  assert.match(noteNode.textContent, /版本不匹配.*升级 helper/);
  assert.match(f.get('workbench-status').textContent, /升级 helper/);

  // Clicking "升级 helper" switches dot yellow and disables button while uploading.
  installBtn.onclick();
  assert.deepEqual(installCalls, [B]);
  assert.equal(dot.dataset.conn, 'connecting');
  assert.equal(installBtn.hidden, false);
  assert.equal(installBtn.disabled, true);
  assert.equal(installBtn.textContent, '正在安装 helper…');

  // Resolving install+reconnect flips dot green, hides actions, clears notice and reloads sessions.
  remote = {...remote, status: 'ready', connection_state: 'connected'};
  installDeferred.resolve({workspace_id: B, installed: true, helper_version: '0.2.9', reconnected: true});
  await settle();
  assert.equal(dot.dataset.conn, 'connected');
  assert.equal(installBtn.hidden, true);
  assert.equal(reconnectBtn.hidden, true);
  assert.equal(noteNode.textContent, '');
  assert.match(f.get('workbench-status').textContent, /已安装并连接远端 pa-helper 0\.2\.9/);
  assert.equal(sessionListLoads, 0, 'directorySessions handles reload cleanly');
});

test('background activity helper_missing reveals install action and failure keeps it retryable', async () => {
  const remote = {...row(B, 'ssh://u@host:22/srv/app'), status: 'ready', location: 'remote', connection_state: 'connecting'};
  let activityReply = {
    running: new Set(),
    pendingApproval: new Set(),
    connectionState: 'disconnected',
    remoteState: 'helper_missing',
    remoteDetail: 'pa-helper 0.2.9 is not installed',
  };
  const errors = [];
  let installAttempt = 0;
  const f = picker({
    directorySessions: async () => ({workspace: remote, sessions: [], next_cursor: null, has_more: false}),
    activity: async () => activityReply,
    sshReconnect: async () => ({workspace_id: B, reconnected: false, state: 'helper_missing'}),
    sshInstallHelperForWorkspace: async () => {
      installAttempt++;
      if (installAttempt === 1) throw new Error('远端磁盘空间不足');
      return {
        workspace_id: B,
        installed: true,
        helper_version: '0.2.9',
        reconnected: false,
        reconnect_state: 'unreachable',
        reconnect_detail: 'ssh closed',
      };
    },
  }, {}, {onError: err => errors.push(err)});
  f.view.initialize([remote], null);
  await settle();

  const [branchB] = f.get('workbench-list').children;
  const dot = descendants(branchB).find(n => n.className === 'workbench-conn-dot');
  const noteNode = descendants(branchB).find(n => n.className === 'workbench-branch-note');
  const installBtn = descendants(branchB).find(n => 'workspaceInstallHelper' in n.dataset);
  assert.equal(dot.dataset.conn, 'disconnected');
  assert.equal(installBtn.hidden, false);
  assert.equal(installBtn.textContent, '安装 helper');
  assert.match(noteNode.textContent, /未安装 pa-helper/);

  // First install attempt fails: dot returns to red and button stays visible for retry.
  installBtn.onclick();
  await settle();
  assert.equal(dot.dataset.conn, 'disconnected');
  assert.equal(installBtn.hidden, false);
  assert.equal(installBtn.disabled, false);
  assert.match(f.get('workbench-status').textContent, /安装远端 helper 失败：远端磁盘空间不足/);
  assert.equal(errors.length, 1);

  // Second attempt uploads helper but post-install reconnect reports unreachable:
  // surfaces diagnostic without hanging and hides helper install button.
  installBtn.onclick();
  await settle();
  assert.equal(dot.dataset.conn, 'disconnected');
  assert.equal(installBtn.hidden, true);
  assert.match(f.get('workbench-status').textContent, /已安装 pa-helper 0\.2\.9，但重连未就绪：ssh closed/);
});

test('setCurrent force-reloads a remote branch that settled with needsOpen while deep-link open was in flight', async () => {
  const remoteA = {...row(A, 'ssh://u@host:22/srv/app'), status: 'stopped', location: 'remote', connection_state: 'disconnected'};
  const readyA = {...remoteA, status: 'ready', connection_state: 'connected'};
  let listCalls = 0;
  const f = picker({
    directorySessions: async () => null,
    sessions: async () => {
      listCalls++;
      return {sessions: [{id: S, title: 'Remote Session'}], next_cursor: null, has_more: false};
    },
  });
  f.view.initialize([remoteA], null);
  await settle();

  const [branchA] = f.get('workbench-list').children;
  const noteA = descendants(branchA).find(n => n.className === 'workbench-branch-note');
  const archiveA = descendants(branchA).find(n => n.tagName === 'BUTTON' && n.textContent === '已归档会话');
  assert.match(noteA.textContent, /尚未连接/);
  assert.equal(archiveA.hidden, true);
  assert.equal(listCalls, 0);

  // When bootstrap's workbench.open() resolves and calls setCurrent(readyA),
  // bindCurrentBranch must force-reload sessions instead of staying stuck on needsOpen.
  f.view.setCurrent(readyA);
  await settle();
  assert.equal(listCalls, 1);
  assert.equal(archiveA.hidden, false);
  assert.equal(descendants(branchA).find(n => n.dataset.sessionId === S)?.textContent, 'Remote Session');
});

test('reset and initialize clear pickerSelecting so logout mid-add does not permanently lock buttons', async () => {
  const hangingAdd = defer();
  const localA = {...row(A, '/host/alpha'), status: 'ready', location: 'local', connection_state: 'connected'};
  const f = picker({
    directorySessions: async () => ({workspace: localA, sessions: [], next_cursor: null, has_more: false}),
    browse: async () => ({current: '/host/new', parent: '/host', selectable: true, directories: []}),
    add: () => hangingAdd.promise,
  });
  f.view.initialize([localA], localA);
  await settle();

  f.get('workbench-add').onclick();
  await settle();
  f.get('workbench-directory-confirm').onclick();
  assert.equal(f.get('workbench-add').disabled, true, 'pickerSelecting disables add button while add is in flight');

  // Simulate logout before add resolves, then resolve the stale add and re-login.
  f.view.reset();
  hangingAdd.resolve(localA);
  await settle();
  f.view.initialize([localA], localA);
  await settle();
  assert.equal(f.get('workbench-add').disabled, false, 'add button must be re-enabled after reset/initialize');
});
