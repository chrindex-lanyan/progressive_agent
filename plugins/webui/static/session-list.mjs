import {context,current} from './state.mjs';
import {$,status} from './views/dom.mjs';

// The sidebar has its own pagination state; a cursor never selects a session.
export function createSessionList(state,{rpc,onChange,onLoaded=()=>{},onError}) {
  let query='',cursor=null,loading=false,timer=null,connection=state.connectionEpoch,support=state.capabilities.has('session.list.page');
  const paged=()=>state.capabilities.has('session.list.page');
  function render() {
    if(connection!==state.connectionEpoch||support!==paged()) {
      connection=state.connectionEpoch;support=paged();state.listRequest++;cursor=null;loading=false;
      clearTimeout(timer);timer=null;
    }
    const more=$('sessions-more');
    more.hidden=!state.authenticated||!paged()||cursor===null;
    more.disabled=loading;
  }
  function clear() {
    clearTimeout(timer);timer=null;query='';state.sessionQuery='';cursor=null;loading=false;state.listRequest++;render();
  }
  async function load(more=false) {
    clearTimeout(timer);timer=null;render();
    if(!state.authenticated||(!paged()&&!state.capabilities.has('session.list'))||(more&&(loading||!cursor||!paged())))return;
    const ctx=context(state),generation=state.connectionEpoch,request=++state.listRequest;
    const filter=state.filter,needle=query,server=paged(),after=more?cursor:null;
    if(!more)cursor=null;
    loading=true;render();status('sessions-status',more?'正在加载更多…':'正在加载…');
    const valid=()=>current(state,ctx)&&generation===state.connectionEpoch&&request===state.listRequest
      &&filter===state.filter&&(!server||needle===query)&&server===paged();
    try {
      const params=server?{lifecycle:filter,query:needle,limit:100,...(after?{cursor:after}:{})}:{lifecycle:filter};
      const result=await rpc.call(server?'session.list.page':'session.list',params);
      if(!valid())return;
      if(!Array.isArray(result?.sessions)||result.sessions.some(row=>!row||typeof row.id!=='string'||typeof row.title!=='string'))throw Error('会话列表响应无效');
      let next=null;
      if(server) {
        if(typeof result.has_more!=='boolean'||(result.has_more&&(typeof result.next_cursor!=='string'||!result.next_cursor||result.next_cursor.length>4096||result.next_cursor===after))
          ||(!result.has_more&&result.next_cursor!==null))throw Error('会话分页响应无效，请刷新列表');
        next=result.has_more?result.next_cursor:null;
      }
      const rows=new Map((more?state.sessions:[]).map(row=>[row.id,row]));
      for(const row of result.sessions)rows.set(row.id,row);
      state.sessions=[...rows.values()];cursor=next;
      onChange(server?'':query);
      status('sessions-status',`已加载 ${state.sessions.length} 个会话${cursor?' · 可继续加载':server?' · 已到末页':result.truncated?' · 旧版服务端列表已截断，搜索仅限已加载项':''}`);
      await onLoaded({more,query,filter});
    } catch(error) {
      if(valid())onError(error,'sessions-status');
    } finally {
      if(request===state.listRequest){loading=false;render();}
    }
  }
  function search(value) {
    const next=String(value??'');
    if(next===query)return;
    query=next;state.sessionQuery=next;
    clearTimeout(timer);timer=null;
    if(paged()) {
      state.listRequest++;loading=false;cursor=null;
      state.sessions=[];onChange('');render();status('sessions-status','正在搜索…');
      timer=setTimeout(()=>{timer=null;void load();},200);
    } else {onChange(query);render();}
  }
  return {load,search,clear,render};
}
