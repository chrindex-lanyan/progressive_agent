// Source identity metadata is distinct from the authority to read its KB.
import {operationId} from '../state.mjs';
const plain = value => !!value && typeof value === 'object' && !Array.isArray(value);
const id = value => typeof value === 'string' && /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)
  && value !== '00000000-0000-0000-0000-000000000000';
const revision = value => Number.isSafeInteger(value) && value > 0;
const count = value => Number.isSafeInteger(value) && value >= 0;
const bytes = value => new TextEncoder().encode(value).length;
export const MERGE_SOURCES = 'kb.merge.sources';
export const MERGE_SOURCE_ITEMS = 'kb.merge.source.items';
export function sourceMetadataValid(row) {
  return plain(row) && id(row.workspace_id) && id(row.source_scope_id) && revision(row.revision)
    && ['active','archived'].includes(row.lifecycle) && typeof row.kb_archived === 'boolean'
    && typeof row.workspace_dir === 'string' && bytes(row.workspace_dir) <= 1024
    && typeof row.path_utf8 === 'boolean' && typeof row.path_truncated === 'boolean';
}
export function sourceGrantValid(grant) {
  return plain(grant) && id(grant.grant_id) && grant.target === 'workspace_kb' && grant.scope === 'read'
    && typeof grant.subject === 'string' && !!grant.subject && typeof grant.created_at === 'string'
    && typeof grant.created_by === 'string' && id(grant.consumer_workspace_id) && id(grant.source_workspace_id)
    && grant.consumer_workspace_id !== grant.source_workspace_id && id(grant.source_scope_id)
    && revision(grant.source_workspace_revision);
}
const metadataSame = (a,b) => !!a && !!b && ['workspace_id','source_scope_id','revision','lifecycle','kb_archived'].every(k => a[k] === b[k]);

export function createMergeWorkspaceSource({rpc,context,onInvalidate = () => {},onRender = () => {}}) {
  let binding = null, sequence = 0, selected = null, selectedCurrent = false, consumer = null;
  let sources = [], next = null, grants = [], items = [], page = null, busy = null, message = '';
  let revoked = new Set(), revocationOverflow = false;
  function sync() {
    const key = context().key;
    if (binding === key) return;
    binding = key; sequence++; selectedCurrent = false; consumer = null;
    sources = []; next = null; grants = []; items = []; page = null; busy = null;
    revoked = new Set(); revocationOverflow = false;
    if (selected) message = '连接或上下文已变化；保留来源选择，请重新读取来源列表并确认读取权限。';
  }
  function activeGrant() {
    return !revocationOverflow && selected && selectedCurrent && grants.find(g => g.consumer_workspace_id === consumer
      && g.source_workspace_id === selected.workspace_id && g.source_scope_id === selected.source_scope_id);
  }
  function supported() { return !!context().supported; }
  function ready() { sync(); return !selected || (supported() && selectedCurrent && !!activeGrant()); }
  function invalidate(nextMessage) {
    sequence++; items = []; page = null; busy = null; message = nextMessage;
    onInvalidate(nextMessage); onRender();
  }
  function deny(nextMessage = '来源读取授权已失效；内容已清空。请明确重新授权，再读取原任务。') {
    sync(); grants = grants.filter(g => g.source_workspace_id !== selected?.workspace_id); invalidate(nextMessage);
  }
  function setGrants(value) {
    sync(); const before = activeGrant()?.grant_id;
    const incoming = value?.grants;
    const valid = Array.isArray(incoming) && incoming.length <= 64 && incoming.every(sourceGrantValid)
      && new Set(incoming.map(g => g.grant_id)).size === incoming.length;
    grants = valid && !revocationOverflow ? incoming.filter(g => !revoked.has(g.grant_id)).map(g => ({...g})) : [];
    if (before && activeGrant()?.grant_id !== before) invalidate('来源读取授权已撤销或替换；内容已清空，请明确重新读取。');
    return valid;
  }
  function noteRevoked(payload) {
    if (payload?.target !== 'workspace_kb' || payload?.scope !== 'read' || !id(payload?.grant_id)) return false;
    sync(); const selectedGrant = activeGrant()?.grant_id;
    if (revocationOverflow) return true;
    if (revoked.size === 128 && !revoked.has(payload.grant_id)) {
      revocationOverflow = true; grants = []; invalidate('来源撤权记录已达到当前页面上限；请重新登录并确认权限。'); return true;
    }
    revoked.add(payload.grant_id);
    grants = grants.filter(g => g.grant_id !== payload.grant_id);
    if (selectedGrant === payload.grant_id || busy === 'grant') invalidate('来源读取授权已在当前登录的窗口中撤销；内容已清空。');
    onRender(); return true;
  }
  function choose(workspace) {
    sync(); if (busy || context().locked || (!supported() && (!selected || workspace))) return false;
    if (!workspace) { selected = null; selectedCurrent = false; invalidate('已明确选择当前工作区，请重新预览。'); return true; }
    const row = sources.find(row => row.workspace_id === workspace); if (!row) return false;
    selected = {...row}; selectedCurrent = true; invalidate('已选择来源工作区；读取其内容需要单独确认。'); return true;
  }
  const requestCurrent = (request,key,workspace) => {
    sync(); return request === sequence && binding === key && supported() && selected?.workspace_id === workspace;
  };
  async function catalog(after = null) {
    sync(); if (!supported() || busy || (after !== null && after !== next)) return false;
    const request = ++sequence, key = binding, workspace = selected?.workspace_id;
    busy = 'catalog'; message = '正在读取来源身份列表；不读取知识库内容。'; onRender();
    try {
      const result = await rpc.call(MERGE_SOURCES,{limit:20,...(after ? {after} : {})});
      if (!requestCurrent(request,key,workspace)) return false;
      if (!id(result?.current_workspace_id) || result.limit !== 20 || !Array.isArray(result.sources)
          || result.sources.length > 20 || !result.sources.every(sourceMetadataValid)
          || result.sources.some(row => row.workspace_id === result.current_workspace_id)
          || new Set(result.sources.map(row => row.workspace_id)).size !== result.sources.length
          || !result.sources.every((row,i) => (!after || row.workspace_id > after) && (!i || row.workspace_id > result.sources[i-1].workspace_id))
          || !(result.next_after === null || (result.sources.length === 20 && result.next_after === result.sources.at(-1)?.workspace_id))) throw Error('来源列表响应无效');
      consumer = result.current_workspace_id; sources = result.sources.map(row => ({...row})); next = result.next_after;
      const fresh = sources.find(row => row.workspace_id === selected?.workspace_id);
      if (fresh) {
        if (selectedCurrent && !metadataSame(selected,fresh)) {
          selected = {...fresh}; selectedCurrent = true; invalidate('来源版本或归档状态已变化；请重新预览和生成计划。'); return true;
        }
        selected = {...fresh}; selectedCurrent = true;
      }
      message = '已读取 ' + sources.length + ' 个来源身份；选择后单独确认读取权限。'; return true;
    } catch (error) {
      if (requestCurrent(request,key,workspace)) { sources = []; next = null; message = '来源列表读取失败；保留原选择，不会切回当前工作区。' + (error?.message ?? ''); }
      return false;
    } finally { if (requestCurrent(request,key,workspace)) { busy = null; onRender(); } }
  }
  async function grant() {
    sync(); if (!supported() || busy || revocationOverflow || !selected || !selectedCurrent || !consumer) return false;
    const request = ++sequence, key = binding, workspace = selected.workspace_id, expected = {...selected};
    busy = 'grant'; message = '正在确认此来源的读取权限…'; onRender();
    try {
      const result = await rpc.call('grant.grant',{target:'workspace_kb',scopes:['read'],source_workspace_id:workspace,
        source_scope_id:expected.source_scope_id,expected_source_revision:expected.revision,confirm:true,operation_id:operationId()});
      if (!requestCurrent(request,key,workspace)) return false;
      const grant = result?.grants?.[0];
      if (result?.target !== 'workspace_kb' || result.grants.length !== 1 || !sourceGrantValid(grant)
          || grant.consumer_workspace_id !== consumer || grant.source_workspace_id !== workspace
          || grant.source_scope_id !== expected.source_scope_id || revoked.has(grant.grant_id)) throw Error('来源授权响应无效');
      grants = grants.filter(g => g.source_workspace_id !== workspace); grants.push({...grant});
      message = '已确认此来源的读取权限；全局读写仍需分别授权。'; return true;
    } catch (error) {
      if (requestCurrent(request,key,workspace)) { deny('来源授权未确认；请显式刷新授权状态，不自动重试。' + (error?.message ?? '')); }
      return false;
    } finally { if (requestCurrent(request,key,workspace)) { busy = null; onRender(); } }
  }
  async function revoke() {
    sync(); const grant = activeGrant(); if (!grant || busy) return false;
    // Revoke remains available while a merge is in flight. Clear local content
    // before sending; a prior response may no longer populate any surface.
    deny('正在撤销此来源读取权；内容已清空。');
    const request = ++sequence, key = binding, workspace = selected?.workspace_id;
    busy = 'revoke'; onRender();
    try {
      const result = await rpc.call('grant.revoke',{grant_id:grant.grant_id});
      if (!requestCurrent(request,key,workspace)) return false;
      if (result?.revoked !== true || result.grant?.grant_id !== grant.grant_id || result.grant?.target !== 'workspace_kb') throw Error('撤权响应无效');
      noteRevoked({grant_id:grant.grant_id,target:'workspace_kb',scope:'read'});
      message = '来源读取权已撤销；再次读取需明确确认。'; return true;
    } catch {
      if (requestCurrent(request,key,workspace)) message = '撤权结果未确认；内容保持清空，请显式刷新授权状态。';
      return false;
    } finally { if (requestCurrent(request,key,workspace)) { busy = null; onRender(); } }
  }
  async function readItems(offset = 0) {
    sync(); if (!selected || !ready() || busy || context().locked || !count(offset)) return false;
    const request = ++sequence, key = binding, workspace = selected.workspace_id, scope = selected.source_scope_id;
    busy = 'items'; onRender();
    try {
      const result = await rpc.call(MERGE_SOURCE_ITEMS,{source_workspace_id:workspace,offset,limit:20});
      if (!requestCurrent(request,key,workspace) || !ready()) return false;
      if (result?.source_workspace_id !== workspace || result.source_scope_id !== scope || result.offset !== offset
          || result.limit !== 20 || !count(result.total) || !Array.isArray(result.items)
          || result.items.length !== Math.min(20,Math.max(0,result.total-offset))
          || !result.items.every(row => id(row?.id) && revision(row.revision) && row.status === 'active' && typeof row.title === 'string' && bytes(row.title) <= 4096)
          || new Set(result.items.map(row => row.id)).size !== result.items.length
          || result.next_offset !== (offset+result.items.length < result.total ? offset+result.items.length : null)) throw Error('来源条目响应无效');
      items = result.items.map(row => ({id:row.id,title:row.title,revision:row.revision,status:'active'}));
      page = {offset,limit:20,total:result.total,next_offset:result.next_offset}; message = '已读取此来源的条目元数据，可明确选择已有全局目标。'; return true;
    } catch (error) {
      if (requestCurrent(request,key,workspace)) { items = []; page = null; message = '来源条目读取失败；没有重试。' + (error?.message ?? ''); }
      return false;
    } finally { if (requestCurrent(request,key,workspace)) { busy = null; onRender(); } }
  }
  function snapshot() {
    sync(); return {selected,selectedCurrent,consumer,sources,next,items,page,busy,message,
      readGranted:!!activeGrant(),grantId:activeGrant()?.grant_id ?? null,supported:supported(),ready:ready()};
  }
  return {snapshot,ready,choose,catalog,grant,revoke,readItems,setGrants,noteRevoked,deny};
}
