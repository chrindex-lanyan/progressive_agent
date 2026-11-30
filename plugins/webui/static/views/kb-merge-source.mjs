const fields = ['version','allow_archived_source','workspace_id','scope_id','workspace_revision','workspace_lifecycle','kb_archived'];
const plain = value => !!value && typeof value === 'object' && !Array.isArray(value);
const id = value => typeof value === 'string' && /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value)
  && value !== '00000000-0000-0000-0000-000000000000';

export function validSourcePolicy(policy, scopeId) {
  return plain(policy) && Object.keys(policy).length === fields.length && fields.every(key => Object.hasOwn(policy,key))
    && ((policy.version === 1 && policy.allow_archived_source === true)
      || (policy.version === 2 && typeof policy.allow_archived_source === 'boolean'))
    && id(policy.workspace_id) && id(policy.scope_id) && policy.scope_id === scopeId
    && Number.isSafeInteger(policy.workspace_revision) && policy.workspace_revision > 0
    && ['active','archived'].includes(policy.workspace_lifecycle) && typeof policy.kb_archived === 'boolean';
}

export function sameSourcePolicy(first, second) {
  if (first === undefined || second === undefined) return first === second;
  return validSourcePolicy(first,first?.scope_id) && validSourcePolicy(second,second?.scope_id)
    && fields.every(key => first[key] === second[key]);
}

export function validSourcePreview(result, opted, archived, foreign = null) {
  const policy = result?.selection?.source_policy;
  if (!opted && !foreign) return policy === undefined;
  const snapshot = result?.source_snapshot;
  return validSourcePolicy(policy,result?.source_scope_id)
    && policy.version === (foreign ? 2 : 1) && policy.allow_archived_source === opted
    && (!foreign || (policy.workspace_id === foreign.workspace_id && policy.scope_id === foreign.source_scope_id
      && policy.workspace_revision === foreign.revision && policy.workspace_lifecycle === foreign.lifecycle
      && policy.kb_archived === foreign.kb_archived))
    && snapshot?.workspace_id === policy.workspace_id && snapshot?.scope_id === policy.scope_id
    && snapshot.digest === result.source_digest
    && sameSourcePolicy(snapshot.selection?.source_policy,policy)
    && (policy.kb_archived || policy.workspace_lifecycle === 'archived') === archived;
}

export function sourcePolicyText(policy) {
  if (!validSourcePolicy(policy,policy?.scope_id)) return '';
  return '来源工作区 ' + policy.workspace_id + ' · 版本 ' + policy.workspace_revision
    + ' · 工作区' + (policy.workspace_lifecycle === 'archived' ? '已归档' : '活动')
    + ' · 知识库' + (policy.kb_archived ? '已归档' : '未单独归档')
    + '；源内容和归档状态保持不变。';
}
