const encoder = new TextEncoder();
const plain = value => !!value && typeof value === 'object' && !Array.isArray(value);
const id = value => typeof value === 'string' && /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)
  && value !== '00000000-0000-0000-0000-000000000000';
const revision = value => Number.isSafeInteger(value) && value > 0;
const count = value => Number.isSafeInteger(value) && value >= 0;
const fields = new Set(['category','title','body','process','structure','relation_summary','confidence']);
const keys = (value, expected) => plain(value) && Object.keys(value).length === expected.length
  && expected.every(key => Object.hasOwn(value, key));
const mappingKeys = ['source_item_id','target_item_id','expected_target_revision'];
const groupKeys = ['source_item_ids','primary_source_item_id','target_item_id','expected_target_revision'];
export const EXPLICIT_MAPPING_LIMIT = 64;
export const TARGET_PAGE_SIZE = 20;

function mappingsValid(mappings) {
  if (!Array.isArray(mappings) || !mappings.length || mappings.length > EXPLICIT_MAPPING_LIMIT) return false;
  const sources = new Set(), targets = new Set();
  for (const row of mappings) {
    if (!keys(row, mappingKeys) || !id(row.source_item_id) || !id(row.target_item_id)
        || row.source_item_id === row.target_item_id || !revision(row.expected_target_revision)
        || sources.has(row.source_item_id) || targets.has(row.target_item_id)) return false;
    sources.add(row.source_item_id); targets.add(row.target_item_id);
  }
  return true;
}

function groupsValid(groups) {
  if (!Array.isArray(groups) || !groups.length || groups.length > EXPLICIT_MAPPING_LIMIT) return false;
  const sources = new Set(), targets = new Set();
  for (const group of groups) {
    if (!keys(group,groupKeys) || !id(group.target_item_id) || targets.has(group.target_item_id)
        || !revision(group.expected_target_revision) || !id(group.primary_source_item_id)
        || !Array.isArray(group.source_item_ids) || !group.source_item_ids.length
        || !group.source_item_ids.includes(group.primary_source_item_id)) return false;
    targets.add(group.target_item_id);
    for (const source of group.source_item_ids) {
      if (!id(source) || source === group.target_item_id || sources.has(source)) return false;
      sources.add(source); if (sources.size > EXPLICIT_MAPPING_LIMIT) return false;
    }
  }
  return true;
}

const primaryMappings = groups => groups.map(group => ({source_item_id:group.primary_source_item_id,
  target_item_id:group.target_item_id,expected_target_revision:group.expected_target_revision}));

function validGroupSelection(selection, request) {
  const expected = request.item_groups, actual = selection?.update?.item_groups;
  if (!groupsValid(expected) || !groupsValid(actual) || expected.length !== actual.length
      || !keys(selection.update,['item_groups']) || selection.active_only !== true
      || !Array.isArray(selection.item_ids)) return false;
  const selected = new Set(selection.item_ids), sources = expected.flatMap(group => group.source_item_ids);
  // An API job can save [] for the default all-active selection. The service
  // requires that selection to equal the group's complete membership, and job
  // units independently bind every member. A UI request with explicit IDs must
  // still reject that substitution.
  const all = !Object.hasOwn(request,'item_ids') && selection.item_ids.length === 0;
  if (!all && (selected.size !== sources.length || selection.item_ids.length !== sources.length
      || !sources.every(source => selected.has(source)))) return false;
  return expected.every(group => {
    const row = actual.find(row => row.target_item_id === group.target_item_id);
    return row?.primary_source_item_id === group.primary_source_item_id
      && row.expected_target_revision === group.expected_target_revision
      && row.source_item_ids.length === group.source_item_ids.length
      && row.source_item_ids.every(source => group.source_item_ids.includes(source));
  });
}

export function validMappingSelection(selection, request) {
  if (Object.hasOwn(request ?? {},'item_groups')) return !Object.hasOwn(request,'item_mappings') && validGroupSelection(selection,request);
  const expected = request?.item_mappings;
  if (!mappingsValid(expected) || !plain(selection) || selection.active_only !== true
      || !Array.isArray(selection.item_ids) || selection.item_ids.length !== expected.length
      || !keys(selection.update, ['item_mappings']) || !mappingsValid(selection.update.item_mappings)
      || selection.update.item_mappings.length !== expected.length) return false;
  const selected = new Set(selection.item_ids);
  if (selected.size !== expected.length || !expected.every(row => selected.has(row.source_item_id))) return false;
  const actual = new Map(selection.update.item_mappings.map(row => [row.source_item_id, row]));
  return expected.every(row => mappingKeys.every(key => actual.get(row.source_item_id)?.[key] === row[key]));
}

function summaryValid(value) {
  if (!keys(value, ['excerpt','bytes','sha256','truncated']) || typeof value.excerpt !== 'string'
      || !count(value.bytes) || typeof value.truncated !== 'boolean'
      || typeof value.sha256 !== 'string' || !/^[0-9a-f]{64}$/i.test(value.sha256)) return false;
  const bytes = encoder.encode(value.excerpt).length;
  return bytes <= 128 && bytes <= value.bytes && value.truncated === (bytes < value.bytes);
}

const collectionNames = ['tags','related_labels','evidence','relations'];
const collectionActions = ['add','update','unchanged','retain','conflict'];
const sameSummary = (a,b) => !!a && !!b && a.bytes === b.bytes && a.sha256 === b.sha256
  && a.excerpt === b.excerpt && a.truncated === b.truncated;

export function validCollectionChanges(value) {
  if (!keys(value,['version',...collectionNames]) || value.version !== 1) return false;
  for (const name of collectionNames) {
    const page = value[name];
    if (!keys(page,['total','counts','limit','truncated','entries']) || !count(page.total)
        || page.limit !== 20 || page.truncated !== (page.total > 20)
        || !keys(page.counts,collectionActions) || !collectionActions.every(key => count(page.counts[key]))
        || collectionActions.reduce((sum,key) => sum+page.counts[key],0) !== page.total
        || !Array.isArray(page.entries) || page.entries.length !== Math.min(page.total,20)) return false;
    if (!validCollectionEntries(name,page.entries,page.counts,!page.truncated)) return false;
  }
  return true;
}

export function validCollectionEntries(name, entries, counts, complete = false) {
  if (!collectionNames.includes(name) || !Array.isArray(entries) || entries.length > 20
      || !keys(counts,collectionActions) || !collectionActions.every(key => count(counts[key]))) return false;
  const seen = new Set(), actual = Object.fromEntries(collectionActions.map(key => [key,0]));
  for (const row of entries) {
    if (!keys(row,['source_ref','target_ref','action','before','after']) || !collectionActions.includes(row.action)
        || !(row.before === null || summaryValid(row.before)) || !summaryValid(row.after)) return false;
    if (name === 'related_labels') {
      if (row.source_ref !== null || row.target_ref !== null || ['update','conflict'].includes(row.action)) return false;
    } else if (!id(row.target_ref) || (row.action === 'retain' ? row.source_ref !== null : !id(row.source_ref))) return false;
    if (name === 'tags' && ['update','conflict'].includes(row.action)) return false;
    if (row.action === 'add' && row.before !== null) return false;
    if (row.action === 'update' && (!row.before || sameSummary(row.before,row.after))) return false;
    if (['unchanged','retain'].includes(row.action) && !sameSummary(row.before,row.after)) return false;
    const identity = name === 'related_labels' ? row.after.sha256 : row.target_ref;
    if (seen.has(identity)) return false;
    seen.add(identity);actual[row.action]++;
    if (actual[row.action] > counts[row.action]) return false;
  }
  if (complete && collectionActions.some(key => actual[key] !== counts[key])) return false;
  return true;
}

export function validTargetChanges(changes, request) {
  if (Object.hasOwn(request ?? {},'item_groups')) return !Object.hasOwn(request,'item_mappings') && validGroupChanges(changes,request);
  if (!mappingsValid(request?.item_mappings) || !Array.isArray(changes)
      || changes.length !== request.item_mappings.length) return false;
  const expected = new Map(request.item_mappings.map(row => [row.source_item_id, row])), seen = new Set();
  for (const row of changes) {
    const expectedKeys = ['source_item_id','source_revision','target_item_id','expected_target_revision',
      'replacements','append_source','collection_policy'];
    if (Object.hasOwn(row ?? {},'collection_changes')) {
      expectedKeys.push('collection_changes');
      if (!validCollectionChanges(row.collection_changes)) return false;
    }
    if (!keys(row,expectedKeys) || !revision(row.source_revision)
        || typeof row.append_source !== 'boolean' || seen.has(row.source_item_id)) return false;
    const mapping = expected.get(row.source_item_id);
    if (!mapping || !mappingKeys.every(key => mapping[key] === row[key])) return false;
    seen.add(row.source_item_id);
    if (!keys(row.collection_policy, ['tags','related_labels','evidence','relations'])
        || row.collection_policy.tags !== 'union' || row.collection_policy.related_labels !== 'union'
        || row.collection_policy.evidence !== 'upsert' || row.collection_policy.relations !== 'upsert'
        || !Array.isArray(row.replacements) || row.replacements.length > fields.size) return false;
    const replaced = new Set();
    for (const change of row.replacements) {
      if (!keys(change, ['field','before','after']) || !fields.has(change.field) || replaced.has(change.field)
          || !summaryValid(change.before) || !summaryValid(change.after)) return false;
      replaced.add(change.field);
    }
  }
  return true;
}

function validGroupChanges(changes, request) {
  const groups=request.item_groups;
  if (!groupsValid(groups) || !Array.isArray(changes) || changes.length !== groups.length) return false;
  const stripped=[];
  for (const row of changes) {
    const group=groups.find(group=>group.primary_source_item_id === row?.source_item_id);
    if (!group || !Array.isArray(row.group_sources) || row.group_sources.length !== group.source_item_ids.length) return false;
    const seen=new Set();
    for(const member of row.group_sources) {
      if (!keys(member,['source_item_id','source_revision','append_source']) || !group.source_item_ids.includes(member.source_item_id)
          || seen.has(member.source_item_id) || !revision(member.source_revision) || typeof member.append_source !== 'boolean') return false;
      if (member.source_item_id === group.primary_source_item_id && member.source_revision !== row.source_revision) return false;
      seen.add(member.source_item_id);
    }
    if (row.append_source !== row.group_sources.some(member=>member.append_source)) return false;
    const {group_sources,...rest}=row; stripped.push(rest);
  }
  return validTargetChanges(stripped,{item_mappings:primaryMappings(groups)});
}

export function validMappingUnits(units, request, exactItems = false) {
  if (Object.hasOwn(request ?? {},'item_groups')) {
    if (Object.hasOwn(request,'item_mappings') || !groupsValid(request.item_groups) || !Array.isArray(units)) return false;
    const items=units.filter(unit=>unit?.kind==='item');
    if (items.length !== request.item_groups.reduce((sum,group)=>sum+group.source_item_ids.length,0)) return false;
    return request.item_groups.every(group=>{
      const members=group.source_item_ids.map(source=>items.filter(unit=>unit.source_ref===source));
      if (!members.every(rows=>rows.length===1)) return false;
      const first=members[0][0];
      return members.every(([unit])=>unit.action==='update' && unit.target_id===group.target_item_id
        && unit.base_target_revision===group.expected_target_revision && unit.status===first.status
        && (unit.applied_revision??null)===(first.applied_revision??null));
    });
  }
  if (!mappingsValid(request?.item_mappings) || !Array.isArray(units)) return false;
  const items = units.filter(unit => unit?.kind === 'item');
  if (exactItems && items.length !== request.item_mappings.length) return false;
  if (new Set(items.map(unit => unit.target_id)).size !== items.length) return false;
  return request.item_mappings.every(mapping => {
    const matches = items.filter(unit => unit.source_ref === mapping.source_item_id);
    return matches.length === 1 && matches[0].action === 'update'
      && matches[0].target_id === mapping.target_item_id
      && matches[0].base_target_revision === mapping.expected_target_revision;
  });
}

function metadataValid(item) {
  return plain(item) && id(item.id) && revision(item.revision) && item.status === 'active'
    && typeof item.title === 'string' && encoder.encode(item.title).length <= 4096;
}
function pageValid(page, offset) {
  if (!plain(page) || page.scope !== 'global' || page.offset !== offset || page.limit !== TARGET_PAGE_SIZE
      || !count(page.total) || !Array.isArray(page.items)
      || page.items.length !== Math.min(TARGET_PAGE_SIZE, Math.max(0, page.total - offset))
      || !page.items.every(metadataValid)) return false;
  return new Set(page.items.map(item => item.id)).size === page.items.length;
}
const metadata = item => ({id:item.id, title:item.title.slice(0, 256), revision:item.revision});

export function createMergeMappingDraft({rpc, context, onChange = () => {}, onRender = () => {}, sourceValid = metadataValid}) {
  let binding = null, sequence = 0, rows = [], targets = [], page = null, busy = false, message = '';
  const primaries = new Map();
  const key = ctx => JSON.stringify([ctx.key, !!ctx.enabled, !!ctx.supported, !!ctx.ready, !!ctx.readGranted,!!ctx.grouped]);
  function clear(next = '') { sequence++; rows = []; primaries.clear(); targets = []; page = null; busy = false; message = next; }
  function sync() {
    const next = key(context());
    if (binding === next) return false;
    clear(); binding = next; return true;
  }
  function eligible() {
    sync(); const ctx = context();
    return !!(ctx.enabled && ctx.supported && ctx.ready && ctx.readGranted && !ctx.locked);
  }
  function params() {
    if (!eligible() || busy || !rows.length) return null;
    if (context().grouped) {
      const grouped=new Map();
      for (const {source,target} of rows) {
        if (!grouped.has(target.id)) grouped.set(target.id,{source_item_ids:[],target_item_id:target.id,expected_target_revision:target.revision});
        grouped.get(target.id).source_item_ids.push(source.id);
      }
      const groups=[...grouped.values()].sort((a,b)=>a.target_item_id.localeCompare(b.target_item_id));
      for(const group of groups) {
        group.source_item_ids.sort();
        group.primary_source_item_id=group.source_item_ids.length===1 ? group.source_item_ids[0] : primaries.get(group.target_item_id);
      }
      if (!groupsValid(groups)) return null;
      return {item_ids:groups.flatMap(group=>group.source_item_ids).sort(),item_groups:groups};
    }
    const mappings = rows.map(({source, target}) => ({source_item_id:source.id, target_item_id:target.id,
      expected_target_revision:target.revision})).sort((a, b) => a.source_item_id.localeCompare(b.source_item_id));
    if (!mappingsValid(mappings)) return null;
    return {item_ids:mappings.map(row => row.source_item_id), item_mappings:mappings};
  }
  function add(sourceId, targetId) {
    if (!eligible() || busy || rows.length >= EXPLICIT_MAPPING_LIMIT) return false;
    const source = (context().sources ?? []).find(item => item.id === sourceId && sourceValid(item));
    const target = targets.find(item => item.id === targetId);
    if (!source || !target || sourceId === targetId
        || rows.some(row => row.source.id === sourceId || (row.target.id === targetId
          && (!context().grouped || row.target.revision !== target.revision)))) {
      message = context().grouped ? '源条目不能重复；同一目标必须使用相同的已读版本。' : '请选择当前源条目与已读取的目标；同批源和目标都不能重复。'; onRender(); return false;
    }
    rows.push({source:metadata(source), target:{...target}});
    primaries.delete(targetId);
    message = context().grouped ? '来源已加入；同一目标有多个来源时，请明确选择主来源。' : '映射已加入，预览和计划已清空；目标版本变化时需要重新读取并选择。';
    onChange(); onRender(); return true;
  }
  function remove(sourceId) {
    if (!eligible() || busy) return false;
    const removed=rows.find(row=>row.source.id===sourceId);
    const next = rows.filter(row => row.source.id !== sourceId);
    if (next.length === rows.length) return false;
    primaries.delete(removed.target.id);
    rows = next; message = '映射已移除，请重新选择主来源并预览。'; onChange(); onRender(); return true;
  }
  function choosePrimary(targetId, sourceId) {
    if (!eligible() || busy || !context().grouped || !rows.some(row=>row.target.id===targetId && row.source.id===sourceId)) return false;
    primaries.set(targetId,sourceId); message='主来源已选择；标题、正文等单值字段采用此来源，集合合并。请重新预览。';
    onChange();onRender();return true;
  }
  async function read(offset = 0) {
    if (!eligible() || busy || !count(offset)) return false;
    const token = ++sequence, expected = binding;
    targets = []; page = null; busy = true; message = '正在读取全局 active 目标元数据。'; onRender();
    const current = () => token === sequence && expected === key(context());
    try {
      const result = await rpc.call('kb.item.list', {scope:'global', status:'active', offset, limit:TARGET_PAGE_SIZE});
      if (!current()) return false;
      if (!pageValid(result, offset)) { message = '目标列表的范围、身份、版本或分页不匹配；整页已拒绝。'; return false; }
      targets = result.items.map(metadata); page = {offset, total:result.total, limit:result.limit};
      message = '目标元数据已读取；选择仅保存 UUID 与版本，不会自动执行合并。'; return true;
    } catch (error) {
      if (!current()) return false;
      if (['kb_grant_denied','kb_grant_required'].includes(error?.data?.code)) {
        rows = []; primaries.clear(); onChange();
      }
      message = String(error?.message ?? error).slice(0, 600) + '；未自动重试或授权。'; return false;
    } finally {
      if (current()) { busy = false; onRender(); }
    }
  }
  return {sync, params, add, remove, read, choosePrimary,
    reset(next = '') { clear(next); binding = key(context()); },
    snapshot() { sync(); return {rows:rows.map(row => ({source:{...row.source},target:{...row.target}})),
      grouped:!!context().grouped,primaries:Object.fromEntries(primaries),
      targets:targets.map(item => ({...item})),page:page && {...page},busy,message}; },
  };
}
