// Knowledge-base panel. Every read/write is an explicit Core kb.*/grant.* RPC;
// the browser never opens the KB database, workspace files or URLs.
import {el,boundedPre,clipped} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';
import {appendReadSummary} from './kb-read-summary.mjs';
import {createReviewTextPages} from './kb-review-text.mjs';
import {createReviewRelations} from './kb-review-relations.mjs';
import {operationId,eligibility,hostKbOnly,kbSupported,KB_MERGE} from '../state.mjs';
import {sha256} from '../sha256.mjs';
import {$,status,option} from './dom.mjs';
import {parseGrantHistory,renderGrantHistory} from './grant-history.mjs';
import {createRevisionDetail,REVISION_GET,REVISION_CONTENT} from './kb-revision-detail.mjs';
import {createMergeMappingDraft,validMappingSelection,validTargetChanges,validMappingUnits} from './kb-merge-mapping.mjs';
import {createMergeCollectionPages,validCollectionMetadata,MERGE_COLLECTION_QUERY} from './kb-merge-collections.mjs';
import {createMergeCandidates,CANDIDATE_LIST,CANDIDATE_PREVIEW,CANDIDATE_ACTIVE} from './kb-merge-candidates.mjs';
import {createMergeCandidateContent,CANDIDATE_CONTENT} from './kb-merge-candidate-content.mjs';
import {CANDIDATE_PLAN,CANDIDATE_EDITS,validCandidateJob,candidatePlanMatches} from './kb-merge-candidate-plan.mjs';
import {createMergeCandidateReview,CANDIDATE_REVIEW,CANDIDATE_REVIEW_CONTENT,TARGET_FIELDS} from './kb-merge-candidate-review.mjs';
import {createMergeCandidateTargets} from './kb-merge-candidate-targets.mjs';
import {CANDIDATE_APPLY,createCandidateConfirmations,candidateApplyMatches,candidateReconciliationMatches} from './kb-merge-candidate-apply.mjs';
import {validSourcePolicy,sameSourcePolicy,validSourcePreview,sourcePolicyText} from './kb-merge-source.mjs';
import {createMergeWorkspaceSource,MERGE_SOURCES,MERGE_SOURCE_ITEMS} from './kb-merge-workspace.mjs';
import {createKbOrganization,ORGANIZATION_CAPABILITIES} from './kb-organization.mjs';

export {KB_CAPABILITIES,KB_MERGE,kbSupported} from '../state.mjs';
export const KB_REVIEW_READ = 'kb.proposals';
export const KB_REVIEW_WRITE = 'kb.review';
export const KB_MERGE_APPLY = 'kb.merge.apply';
export const KB_SCOPE_ARCHIVE = 'kb.scope.archive';
export const KB_AUDIT_ACTOR_FILTER = 'kb.audit.actor_filter';
export const KB_RELATION_QUERY = 'kb.relation.query';
export const KB_REVISION_QUERY = 'kb.revision.query';
export const KB_GRAPH = 'kb.relation.graph';
const KB_SCOPE_ARCHIVE_ACTION = 'kb.scope.archive';
const KB_SCOPE_RESTORE_ACTION = 'kb.scope.restore';
const ITEM_STATUSES = ['draft', 'active'];
const CANDIDATE_FIELD_LABELS={title:'标题',body:'正文',process:'过程',structure:'结构',relation_summary:'关系说明',confidence:'置信度',status:'候选状态',category_id:'来源分类',category_path:'分类路径',tags:'标签',related_labels:'关联标签',evidence:'证据',relations:'关系',relation_endpoint_revisions:'关系端点版本',reason:'提案原因'};
const EVIDENCE_KINDS = Object.freeze(['file', 'url', 'session', 'tool_output', 'manual']);
const RELATION_TYPES = Object.freeze(['causal', 'composition', 'dependency', 'association', 'evolution']);
const RELATION_DIRECTIONS = Object.freeze(['forward', 'reverse', 'bidirectional']);
const DEFAULT_RELATION_CONFIDENCE = 0.5;
const shortNumber = new Intl.NumberFormat('zh-CN', {maximumSignificantDigits:4, useGrouping:false});
function percentage(value) { return Number.isFinite(value) ? shortNumber.format(value) + '%' : '—'; }
function text(value, fallback = '') { return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value); }
function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function list(value) { return Array.isArray(value) ? value : []; }
function bytes(value) { return typeof TextEncoder === 'function' ? new TextEncoder().encode(String(value ?? '')).length : String(value ?? '').length; }
function json(value) { try { return JSON.stringify(value ?? null, null, 2); } catch { return 'null'; } }
function splitList(value) { return text(value).split(/[,\n]/).map(x => x.trim()).filter(Boolean); }
function itemLabel(item) { return (item?.title || item?.id || '未命名') + ' · ' + text(item?.status, '?'); }
function confidenceNumber(value) {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 1 ? value : null;
}
function confidenceHasField(rev, field) {
  return !!rev && typeof rev === 'object' && Object.prototype.hasOwnProperty.call(rev, field);
}
function confidenceUnavailableReason(rev, expectedItemId) {
  if (!rev || rev.item_id !== expectedItemId) return 'revision.item_id 与选中条目不一致';
  const before = confidenceHasField(rev, 'confidence_before');
  const after = confidenceHasField(rev, 'confidence_after');
  if (!before && !after) return '旧 Core 未返回 confidence_before/confidence_after';
  if (!before) return 'confidence_before 缺失或不可得';
  if (!after) return 'confidence_after 缺失或不可得';
  return 'confidence_before/confidence_after 非数值、非有限或超出 0..1';
}
function confidenceFixed(value) { return value.toFixed(4); }
function confidenceDelta(value) {
  if (value === 0) return '0.0000（持平）';
  return (value > 0 ? '+' : '') + confidenceFixed(value) + (value > 0 ? '（上升）' : '（下降）');
}

export function createKbView(state, {rpc, onStatus = (value, kind) => status('settings-kb-status', value, kind)} = {}) {
  const initialScope = () => 'global';
  let scope = initialScope(), summary = null, categories = [], tags = [], items = [], searchHits = [];
  let selected = null, grants = [], loaded = false, busy = null, sequence = 0;
  let authorityGeneration = 0, grantRequest = 0, grantAction = 0;
  let authorityConnection = state.connectionEpoch;
  let grantReconcile = null;
  let grantHistory = null, grantHistoryError = '', grantHistoryStale = false;
  function clearGrantHistory() { grantHistory = null; grantHistoryError = ''; grantHistoryStale = false; }
  let confidenceContext = null;
  let historyItem = null, historyOrigin = 'detail', historyBinding = null;
  let itemHistoryBinding = null, searchHistoryBinding = null;
  let revisionPage = null, revisionPaged = false, revisionBusy = false, revisionSequence = 0, revisionStatus = '';
  let revisionCapability = revisionQuerySupported();
  let incidentContext = null;
  let incidentMode = 'snapshot', incidentPage = null, incidentPageBusy = false;
  let incidentPageAttempt = null;
  let incidentPageSequence = 0, incidentPageSize = INCIDENT_DEFAULT_PAGE_SIZE;
  let incidentPageStatus = '';
  let incidentFilters = {relation_type:null, direction:'all'};
  let incidentCapability = incidentQueryMethod();
  let auditPage = null, auditBusy = false, auditAttempt = null, auditSequence = 0;
  let auditPageSize = AUDIT_DEFAULT_PAGE_SIZE, auditStatus = '', auditMessage = '尚未读取审计元数据。';
  let auditDetail = null, auditDetailBusy = false, auditDetailSequence = 0, auditDetailStatus = '';
  let auditCapabilitySignature = (state.capabilities?.has?.(KB_AUDIT_QUERY) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(KB_AUDIT_GET) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(KB_AUDIT_ACTOR_FILTER) ? '1' : '0');
  let itemOffset = 0, itemLimitActual = 0, itemTotal = 0, itemPageSize = '';
  let itemCategoryFilter = '', itemTagFilter = [], selectionSequence = 0;
  let searchOffset = 0, searchLimitActual = 0, searchTotal = 0, searchPageSize = '';
  let searchCategoryFilter = '', searchTagFilter = [];
  let proposals = [], proposalStatus = 'pending_review', proposalOffset = 0, proposalLimitActual = 0;
  let proposalTotal = 0, proposalPageSize = '', selectedProposal = null, proposalTarget = null;
  const reviewTextPages=createReviewTextPages();
  let proposalNeedsReload = false, reviewSequence = 0, reviewBusy = null;
  let proposalSessionId = state.session?.id ?? null;
  let proposalQueueLoaded = false, reviewActive = false;
  let evidenceDraftEnabled = false, evidenceDraftRows = [], evidenceDraftSeq = 0, evidenceDraftDirty = false;
  let evidenceDraftMessage = '';
  let relationDraftEnabled = false, relationDraftRows = [], relationDraftSeq = 0, relationDraftDirty = false;
  let relationDraftMessage = '', relationDraftSeqId = 0, relationContextToken = 0;
  let relationCollectionReady = false, relationCollectionLoading = false, relationCollectionError = '';
  const relationEndpointCache = new Map(), relationEndpointPending = new Map();
  let proposalCapabilitySignature = (state.capabilities?.has?.(KB_REVIEW_READ) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(KB_REVIEW_WRITE) ? '1' : '0');
  const GRAPH_TYPES = Object.freeze(['causal','composition','dependency','association','evolution']);
  const GRAPH_MAX_NODES = 64, GRAPH_MAX_EDGES = 200;
  let graph = null, graphDepth = 1, graphBusy = false, graphSequence = 0;
  let graphTypes = new Set(GRAPH_TYPES), graphStatusMessage = '';
  let graphCapability = graphMethod(), graphBinding = null;
  const MERGE_STATUSES = new Set(['planned','applying','partial','completed','conflict','cancelled','failed']);
  const MERGE_MAX_ROWS = 80;
  let mergePreview = null, mergePlan = null, mergeJob = null, mergeJobs = [];
  let mergeBusy = null, mergeSequence = 0, mergeApplyUncertain = false, mergeJobReloadRequired = false;
  let mergeUpdateEnabled = false, mergeExplicitEnabled = false, mergeGroupedEnabled = false;
  let mergeSourceEnabled = false, mergeSourceBinding = null, sourceAuthorityGeneration = 0;
  let mergeBarrier = null, mergeApplyInFlight = null;
  let mergeCollectionRendered = null;
  let mergeCandidateRendered = null;
  let candidatePlanAttempt = null, candidateReviewRendered = null;
  let candidateTargetMode = 'new';
  let mergeCandidateContentButtons = [];
  let mergeStatusMessage = '';
  let organizationModelSignature = '';
  let mergeCapabilitySignature = (state.capabilities?.has?.(KB_MERGE) ? '1' : '0')
    + ':' + (state.capabilities?.has?.(KB_MERGE_APPLY) ? '1' : '0');
  let archiveStatus = '', archiveStatusPendingRead = false, archiveSequence = 0, archiveOperation = null;
  let archiveDataScope = null, archiveDataSession = null;
  let archiveCapabilitySignature = state.capabilities?.has?.(KB_SCOPE_ARCHIVE) ? '1' : '0';
  const setStatus = (value, kind) => onStatus(value, kind);
  const transport = rpc;
  const call = (method, params) => hostKbOnly(state)
    ? transport.host('workbench.' + method, params) : transport.call(method, params);
  // Responses received under an obsolete client/connection or revoked read
  // authority must not repopulate any KB surface, including merge/export.
  rpc = {...transport, call(method, params = {}) {
    const generation = authorityGeneration, connection = state.connectionEpoch, sourceGeneration = sourceAuthorityGeneration;
    const epoch = state.epoch, session = state.session?.id ?? null, selectedScope = scope;
    const knowledge = method.startsWith('kb.');
    const global = params.scope === 'global' || method.startsWith('kb.merge.')
      || (method.startsWith('kb.export.') && selectedScope === 'global');
    if (!global) return call(method, params);
    const stillCurrent = () => state.authenticated && connection === state.connectionEpoch
      && epoch === state.epoch && session === (state.session?.id ?? null) && selectedScope === scope
      && (!global || (generation === authorityGeneration && sourceGeneration === sourceAuthorityGeneration));
    return (async () => { try {
      const result = await call(method, params);
      if (knowledge && !stillCurrent()) throw Error('授权或上下文已变化；旧响应已丢弃。已发出的写入须显式对账');
      return result;
    } catch (error) {
      if (knowledge && !['kb.merge.apply','kb.merge.cancel',CANDIDATE_APPLY].includes(method) && stillCurrent()
          && error?.data?.code === 'kb_source_grant_denied') foreignSource.deny();
      // Merge apply/cancel have an authoritative write-Grant preflight error
      // path. It must preserve valid read data and must not create uncertainty.
      if (knowledge && !['kb.merge.apply','kb.merge.cancel',CANDIDATE_APPLY].includes(method) && stillCurrent()
          && ['kb_grant_required','kb_grant_denied'].includes(error?.data?.code)) {
        grants = [];
        invalidateGlobalRead('Core 已拒绝授权；全局缓存已清空，请显式重新读取授权状态。');
        if (method.startsWith('kb.merge.')) setMergeStatus(mergeErrorText(error) + '；全局缓存已清空，没有自动 Grant 或重试。', 'is-error');
        render();
      }
      throw error;
    } })();
  }};
  const reviewRelations=createReviewRelations({rpc,validPage:incidentPageValid,onRender:renderReview,
    context:()=>({key:JSON.stringify([historyContextKey(),selectedProposal?.id,selectedProposal?.revision,
      selectedProposal?.candidate_digest,selectedProposal?.status]),scope,target:proposalTarget,
      ready:state.authenticated&&loaded&&proposalReadSupported()&&!!selectedProposal,supported:state.capabilities?.has?.(KB_RELATION_QUERY)})});
  const kbExport = createKbExportView(state, {rpc, getScope: () => scope});
  const revisionDetail = createRevisionDetail({rpc, context: () => ({
    key:JSON.stringify([scope,historyItem?.id,revisionSequence,state.session?.id,
      state.epoch,state.connectionEpoch,authorityGeneration,state.authenticated,
      state.capabilities?.has?.(REVISION_GET),state.capabilities?.has?.(REVISION_CONTENT)]),
    scope,item_id:historyItem?.id,
    ready:kbSupported(state) && historyBinding === historyContextKey()
      && !!confidenceContext && confidenceContext.itemId === historyItem?.id
      && confidenceContext.scope === scope && confidenceContext.sessionId === (state.session?.id ?? null)
      && !busy && !revisionBusy,
    get:state.capabilities?.has?.(REVISION_GET),content:state.capabilities?.has?.(REVISION_CONTENT),
    revisionIds:(revisionPaged ? revisionPage?.revisions ?? [] : list(historyItem?.revisions)).map(row => row?.id),
  })});
  const foreignSource = createMergeWorkspaceSource({rpc,context:() => ({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated]),
    supported:mergeForeignSupported(),locked:!loaded || !!mergeBusy || !!mergeBarrier || !!mergeApplyInFlight
      || mergeApplyUncertain || mergeJobReloadRequired || (!!mergeJob && ['applying','partial'].includes(mergeJob.status)),
  }),onInvalidate:invalidateMergeSource,onRender:renderMerge});
  const mappingDraft = createMergeMappingDraft({rpc, context: () => ({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,authorityGeneration,sourceAuthorityGeneration,foreignSource.snapshot().selected?.workspace_id,state.authenticated]),
    enabled:mergeExplicitEnabled,grouped:mergeGroupedEnabled,
    supported:mergeGroupedEnabled ? mergeGroupsSupported() : mergeExplicitSupported(),readGranted:mergeReadGranted(),
    ready:kbSupported(state) && loaded && scope === 'workspace' && foreignSource.ready() && (!mergeSourceArchived() || mergeSourceOpted()),
    locked:mergeModeLocked(),sources:mergeMappingSources(),
  }),onChange:mappingDraftChanged,onRender:renderMerge});
  const collectionPages = createMergeCollectionPages({rpc,context:()=>({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,
      authorityGeneration,sourceAuthorityGeneration,mergeSequence]),
    ready:state.authenticated && loaded && scope==='workspace' && foreignSource.ready() && mergeReadGranted() && !mergeBusy,
    supported:state.capabilities?.has?.(MERGE_COLLECTION_QUERY),
    source_workspace_id:foreignSource.snapshot().selected?.workspace_id,
    job:mergeJob ?? mergePlan?.job,
  }),onRender:renderMerge});
  const mergeCandidates=createMergeCandidates({rpc,context:()=>({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,authorityGeneration,sourceAuthorityGeneration]),
    ready:kbSupported(state) && loaded && scope==='workspace' && foreignSource.ready() && (!mergeSourceArchived() || mergeSourceOpted()),
    supported:state.capabilities?.has?.(CANDIDATE_LIST) && state.capabilities?.has?.(CANDIDATE_PREVIEW),
    activeSupported:state.capabilities?.has?.(CANDIDATE_ACTIVE),
    source:foreignSource.snapshot().selected,allowArchived:mergeSourceOpted(),
    locked:!!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier,
  }),onRender:renderMerge});
  const candidateTargets=createMergeCandidateTargets({rpc,context:()=>({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,authorityGeneration,sourceAuthorityGeneration]),
    preview:mergeCandidates.snapshot().preview,mode:candidateTargetMode,
    ready:kbSupported(state) && loaded && mergeReadSupported() && !!state.capabilities?.has?.(CANDIDATE_PLAN) && mergeCandidates.available(),
    readGranted:mergeReadGranted(),mappingSupported:mergeExplicitSupported(),groupsSupported:mergeGroupsSupported(),
    locked:mergeModeLocked(),
  }),onChange:()=>{candidatePlanAttempt=null;},onRender:renderMerge});
  const mergeCandidateContent=createMergeCandidateContent({rpc,context:()=>({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,authorityGeneration,sourceAuthorityGeneration]),
    supported:state.capabilities?.has?.(CANDIDATE_CONTENT),source_workspace_id:foreignSource.snapshot().selected?.workspace_id,
    preview:mergeCandidates.snapshot().preview,locked:!!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier,
  }),onRender:renderMerge,onStale:message=>mergeCandidates.invalidate(message)});
  const candidateConfirmations=createCandidateConfirmations({context:()=>({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,authorityGeneration,sourceAuthorityGeneration,
      grants.map(g=>[g.grant_id,g.scope]).sort(),!!state.capabilities?.has?.(CANDIDATE_REVIEW),!!state.capabilities?.has?.(CANDIDATE_REVIEW_CONTENT),!!state.capabilities?.has?.(CANDIDATE_ACTIVE),!!state.capabilities?.has?.(CANDIDATE_EDITS)]),
    ready:kbSupported(state)&&loaded&&scope==='workspace'&&mergeReadSupported()&&foreignSource.ready()
      &&(!mergeSourceArchived()||mergeJobAllowsArchive())&&candidateKindsSupported(mergeJob),
    supported:state.capabilities?.has?.(CANDIDATE_APPLY)&&state.capabilities?.has?.(CANDIDATE_REVIEW),
    readGranted:mergeReadGranted(),writeGranted:list(grants).some(g=>g.scope==='write'),
    source_workspace_id:foreignSource.snapshot().selected?.workspace_id,job:mergeJob,
    locked:!!mergeBusy||!!mergeApplyInFlight||!!mergeBarrier||mergeApplyUncertain||mergeJobReloadRequired||kbOrganization.blocks(mergeJob),
  }),onRender:renderMerge});
  const mergeCandidateReview=createMergeCandidateReview({rpc,context:()=>({
    key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,authorityGeneration,sourceAuthorityGeneration]),
    ready:kbSupported(state) && loaded && scope==='workspace' && mergeReadSupported() && mergeReadGranted() && foreignSource.ready() && candidateKindsSupported(mergeJob) && !kbOrganization.blocks(mergeJob),
    supported:state.capabilities?.has?.(CANDIDATE_REVIEW),contentSupported:state.capabilities?.has?.(CANDIDATE_REVIEW_CONTENT),
    source_workspace_id:foreignSource.snapshot().selected?.workspace_id,job:mergeJob,
    locked:!!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier,
  }),onRender:renderMerge,onInvalidate:target=>candidateConfirmations.invalidate(target)});
  function organizationModels(){
    const models=[];
    for(const [provider_id,provider] of Object.entries(state.catalog?.providers??{}).slice(0,100)){
      if(provider.enabled===false)continue;
      for(const [model_id,model] of Object.entries(provider.models??{}).slice(0,300)){
        if(model.enabled!==false)models.push({provider_id,model_id,label:clipped(provider.name||provider_id,100)+' / '+clipped(model.label||model_id,100)});
      }
    }
    return models;
  }
  const kbOrganization=createKbOrganization({rpc,context:()=>{
    const source=foreignSource.snapshot().selected,accounting=eligibility(state),controls=state.data?.controls;
    return {key:JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,authorityGeneration,sourceAuthorityGeneration]),
      ready:kbSupported(state)&&loaded&&scope==='workspace'&&mergeReadSupported()&&mergeReadGranted()&&foreignSource.ready(),
      capabilities:state.capabilities,source_workspace_id:source?.workspace_id,
      source:{workspace_id:source?.workspace_id??state.data?.session?.workspace_id,scope_id:source?.source_scope_id??mergeJob?.source_scope_id},
      session_id:state.session?.id,job:mergeJob,models:organizationModels(),
      organizeSupported:candidateKindsSupported(mergeJob)&&[CANDIDATE_EDITS,CANDIDATE_REVIEW,CANDIDATE_REVIEW_CONTENT].every(cap=>state.capabilities?.has(cap)),
      accountingReady:state.data?.session?.id===state.session?.id&&accounting.active&&accounting.settled
        &&!!controls&&!controls.user_stopped&&!controls.needs_review&&!controls.budget_exhausted,
      locked:!!mergeBusy||!!mergeApplyInFlight||!!mergeBarrier||mergeApplyUncertain||mergeJobReloadRequired,
    };
  },onRender:renderMerge,onInvalidate:()=>{candidateConfirmations.reset();mergeCandidateReview.reset();},onOpen:selectMergeJob});
  function current(request) { return request === sequence && state.authenticated; }
  function value(id) { return text($(id)?.value); }
  function setValue(id, next) { const node = $(id); if (node) node.value = text(next); }
  function setText(id, next) { const node = $(id); if (node) node.textContent = text(next); }
  function setHidden(id, hidden) { const node = $(id); if (node) node.hidden = !!hidden; }
  function scopeParams(extra = {}) { return {scope, ...extra}; }
  function setStatusMessage(value, kind) { setStatus(value, kind); }
  function archiveCapability() { return state.capabilities?.has?.(KB_SCOPE_ARCHIVE) === true; }
  function archiveDataCurrent() {
    return scope === 'workspace' && archiveDataScope === scope
      && archiveDataSession === (state.session?.id ?? null);
  }
  function archived() { return archiveDataCurrent() && summary?.archived === true; }
  function archiveBlockedMessage() {
    return '当前工作区知识库已归档，只读；该写入未发送。恢复知识库后才能继续写入。';
  }
  function archiveBlocked() {
    if (!archived()) return false;
    setStatus(archiveBlockedMessage(), 'is-error');
    return true;
  }
  function writeHandler(handler) {
    return () => {
      if (archiveBlocked()) return undefined;
      return handler();
    };
  }
  function resetArchiveState(message = '') {
    archiveSequence++; archiveOperation = null; archiveDataScope = null; archiveDataSession = null;
    archiveStatus = message; archiveStatusPendingRead = !!message;
  }
  function invalidateGlobalRead(message) {
    authorityGeneration++;
    const keepUpdateMode = scope === 'workspace' && mergeUpdateEnabled;
    const keepExplicitMode = scope === 'workspace' && mergeExplicitEnabled;
    const keepGroupedMode = keepExplicitMode && mergeGroupedEnabled;
    const workspacePreview = scope === 'workspace' && !mergeUpdateEnabled && !mergeExplicitEnabled
      && !mergePreview?.selection?.source_policy ? mergePreview : null;
    resetMergeState(message); // Retains uncertain mutation reconciliation barriers.
    // A create-only preview contains only the authorized workspace source;
    // changing Grants must not turn a user's update choice into create-only.
    mergeUpdateEnabled = keepUpdateMode;
    mergeExplicitEnabled = keepExplicitMode; mergeGroupedEnabled = keepGroupedMode;
    if (workspacePreview) mergePreview = workspacePreview;
    renderMerge();
    if (scope !== 'global') return;
    sequence++; selectionSequence++;
    summary = null; categories = []; tags = []; items = []; selected = null;
    confidenceContext = null; historyItem = null; historyBinding = null; incidentContext = null; loaded = false; busy = null;
    itemOffset = 0; itemTotal = 0; itemLimitActual = 0;
    resetSearch(); resetReviewState(); resetGraphState(message);
    resetRevisionPager(); resetIncidentPager(message); resetAudit(message, {resetInputs:true}); resetArchiveState(message);
    kbExport.clear();
    clearItemInputs();
    render();
  }
  function clearItemInputs() {
    // Detail rendering copies source values into editable controls. Hiding the
    // detail alone would leave those values in the form and in the DOM.
    for (const id of ['settings-kb-item-title','settings-kb-item-body','settings-kb-item-process',
      'settings-kb-item-structure','settings-kb-item-relation','settings-kb-item-tags',
      'settings-kb-item-labels','settings-kb-item-category','settings-kb-item-confidence',
      'settings-kb-category-rename-name','settings-kb-category-move-parent',
      'settings-kb-evidence-locator','settings-kb-evidence-excerpt',
      'settings-kb-relation-process','settings-kb-relation-structure']) setValue(id, '');
  }
  function invalidateGrantRead(message) {
    const pendingGrant = ['grant', 'grant-read'].includes(busy) ? busy : null;
    invalidateGlobalRead(message);
    // A notification may precede this window's revoke HTTP response. Keep its
    // mutation controls locked until that request settles; never resend it.
    if (pendingGrant) busy = pendingGrant;
    renderGrantControls();
  }
  function noteGrantRevoked(payload) {
    if (state.authenticated && foreignSource.noteRevoked(payload)) { grantRequest++; return true; }
    if (!state.authenticated || !plain(payload) || !identifier(payload.grant_id)
        || payload.target !== 'global' || !['read','write'].includes(payload.scope)) return false;
    grantRequest++; grantHistoryStale = true;
    grants = grants.filter(grant => grant.grant_id !== payload.grant_id);
    if (payload.scope === 'read') invalidateGrantRead('读取授权已在当前登录的其他窗口或本窗口撤销；全局缓存已清空。');
    renderGrants(); renderMerge();
    return true;
  }
  function reconcileGrants() {
    if (!kbSupported(state) || ['grant', 'grant-read'].includes(busy)
        || (!grants.length && !foreignSource.snapshot().readGranted && !(scope === 'global' && loaded) && !mergeJob && !mergePlan && !mergeJobs.length)) return Promise.resolve(false);
    if (grantReconcile) return grantReconcile;
    const operation = loadGrants()
      .finally(() => { if (grantReconcile === operation) grantReconcile = null; });
    grantReconcile = operation;
    return operation;
  }
  function archiveActionCurrent(request, expectedScope, expectedSession) {
    return request === archiveSequence && expectedScope === 'workspace' && scope === expectedScope
      && (state.session?.id ?? null) === expectedSession && state.authenticated;
  }
  setValue('settings-kb-review-status-filter', proposalStatus);
  for (const type of GRAPH_TYPES) {
    const input = $('settings-kb-graph-type-' + type);
    if (input) input.checked = true;
  }
  if ($('settings-kb-graph-depth') && !value('settings-kb-graph-depth')) setValue('settings-kb-graph-depth', '1');

  function renderSelect(id, entries, selectedValue = '', placeholder = '') {
    const node = $(id); if (!node) return;
    const choices = [];
    if (placeholder !== null) choices.push(option('', placeholder || '不选择'));
    for (const [v, label] of entries) choices.push(option(v, label));
    if (selectedValue && !entries.some(([v]) => v === selectedValue)) choices.push(option(selectedValue, selectedValue.slice(0, 8) + '（当前）'));
    node.replaceChildren(...choices);
    node.value = selectedValue || '';
  }
  function categoryName(id) { return categories.find(c => c.id === id)?.name ?? (id ? id.slice(0, 8) : '未分类'); }
  function tagName(id) { return tags.find(t => t.id === id)?.name ?? id.slice(0, 8); }
  function tagLabel(tag) { return typeof tag === 'string' ? tag : text(tag?.name ?? tag?.id, '?'); }
  function tagIdsForInput(values) {
    return list(values).map(tag => {
      if (plain(tag) && tag.id) return tag.id;
      const raw = text(tag).trim();
      const known = tags.find(item => item.name === raw) || tags.find(item => item.id === raw);
      // Unknown names stay as text so Core can reject them explicitly; never drop silently.
      return known ? known.id : raw;
    }).filter(Boolean).join(', ');
  }
  function resolveTagIds(values) {
    return list(values).map(raw => {
      const token = text(raw).trim();
      if (!token) return null;
      const known = tags.find(tag => tag.id === token) || tags.find(tag => tag.name === token);
      return known ? known.id : token;
    }).filter(Boolean);
  }
  function optionalNumber(id) {
    const raw = value(id).trim();
    if (!raw) return null;
    const parsed = Number(raw);
    return Number.isFinite(parsed) ? parsed : null;
  }
  function positivePageSize(id) {
    const raw = value(id).trim();
    if (!raw) return null;
    const parsed = Number(raw);
    return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null;
  }
  function recordArchiveSupported() { return summary?.record_archive_v1 === true; }
  function recordArchiveParams(forDetail = false) {
    if (!recordArchiveSupported()) return {};
    const mode = value('settings-kb-record-archive-mode');
    if (!mode) return {};
    return mode === 'only' && !forDetail ? {archived_only:true} : {include_archived:true};
  }
  function itemListParams() {
    const params = scopeParams(recordArchiveParams());
    if (itemCategoryFilter) params.category_id = itemCategoryFilter;
    if (itemTagFilter.length) params.tag_ids = [...itemTagFilter];
    if (itemOffset > 0) params.offset = itemOffset;
    const limit = positivePageSize('settings-kb-item-page-size');
    if (limit !== null) params.limit = limit;
    return params;
  }
  function applyItemPage(result, binding) {
    items = list(result?.items);
    itemHistoryBinding = result?.scope === scope ? binding : null;
    itemOffset = Number.isSafeInteger(Number(result?.offset)) ? Number(result.offset) : 0;
    itemLimitActual = Number.isSafeInteger(Number(result?.limit)) ? Number(result.limit) : 0;
    itemTotal = Number.isSafeInteger(Number(result?.total)) ? Number(result.total) : 0;
  }
  function renderItemPagination() {
    const first = itemTotal ? itemOffset + 1 : 0;
    const last = itemTotal ? Math.min(itemOffset + itemLimitActual, itemTotal) : 0;
    setText('settings-kb-item-page-info', itemTotal
      ? '第 ' + first + '–' + last + ' / 共 ' + itemTotal + ' 条 · 当前页 ' + items.length + ' 条'
      : '共 0 条');
    const prev = $('settings-kb-item-prev'), next = $('settings-kb-item-next');
    if (prev) prev.disabled = !!busy || itemOffset <= 0;
    if (next) next.disabled = !!busy || itemLimitActual <= 0 || itemOffset + itemLimitActual >= itemTotal;
  }
  function resetSearch() {
    searchHits = [];
    searchOffset = 0; searchLimitActual = 0; searchTotal = 0; searchPageSize = '';
    searchCategoryFilter = ''; searchTagFilter = [];
    for (const id of ['settings-kb-search-query', 'settings-kb-search-category',
      'settings-kb-search-tag-filter', 'settings-kb-search-page-size']) setValue(id, '');
  }
  function searchParams() {
    const params = scopeParams({query: value('settings-kb-search-query'),
      category_id: searchCategoryFilter || null, tag_ids: [...searchTagFilter], ...recordArchiveParams()});
    if (searchOffset > 0) params.offset = searchOffset;
    const limit = positivePageSize('settings-kb-search-page-size');
    if (limit !== null) params.limit = limit;
    return params;
  }
  function applySearchPage(result, binding) {
    searchHits = list(result?.hits);
    searchHistoryBinding = result?.scope === scope ? binding : null;
    searchOffset = Number.isSafeInteger(Number(result?.offset)) ? Number(result.offset) : 0;
    searchLimitActual = Number.isSafeInteger(Number(result?.limit)) ? Number(result.limit) : 0;
    searchTotal = Number.isSafeInteger(Number(result?.total)) ? Number(result.total) : 0;
  }
  function renderSearchPagination() {
    const first = searchTotal ? searchOffset + 1 : 0;
    const last = searchTotal ? Math.min(searchOffset + searchLimitActual, searchTotal) : 0;
    setText('settings-kb-search-page-info', searchTotal
      ? '第 ' + first + '–' + last + ' / 共 ' + searchTotal + ' 条 · 当前页 ' + searchHits.length + ' 条'
      : '无结果');
    const prev = $('settings-kb-search-prev'), next = $('settings-kb-search-next');
    if (prev) prev.disabled = !!busy || searchOffset <= 0;
    if (next) next.disabled = !!busy || searchLimitActual <= 0 || searchOffset + searchLimitActual >= searchTotal;
  }
  function renderGrants() {
    renderGrantHistory(document, grantHistory, {error:grantHistoryError, stale:grantHistoryStale});
    const listNode = $('settings-kb-grants'); if (!listNode) return;
    listNode.replaceChildren();
    if (!grants.length) listNode.append(el(document, 'li', 'empty', '当前客户端没有 global grant；global 读取/写入会被 Core 拒绝。'));
    for (const grant of grants) {
      const li = el(document, 'li', 'card settings-kb-grant');
      li.append(el(document, 'strong', '', grant.scope === 'write' ? '全局资料写入' : '全局资料读取'));
      li.append(el(document, 'p', 'hint', 'grant_id：' + grant.grant_id + ' · target：' + grant.target + ' · 创建：' + (formatLocalTime(grant.created_at) ?? '不可得')));
      li.append(el(document, 'p', 'hint', '授权对象：' + clipped(text(grant.subject, '未知'), 256) + ' · 创建者：' + clipped(text(grant.created_by, '未知'), 256)));
      listNode.append(li);
    }
    const selectedGrant = value('settings-kb-grant-select');
    renderSelect('settings-kb-grant-select', grants.map(g => [g.grant_id, (g.scope === 'write' ? '写入' : '读取') + ' · ' + g.grant_id.slice(0, 8)]), grants.some(g => g.grant_id === selectedGrant) ? selectedGrant : '', '选择 grant');
  }
  function renderSummary() {
    setHidden('settings-kb-summary', !summary && busy === 'load');
    if (!summary) { setText('settings-kb-summary', '尚未读取。'); return; }
    const c = plain(summary.counts) ? summary.counts : {};
    const u = plain(summary.usage) ? summary.usage : {};
    setText('settings-kb-summary', '范围：' + scope + ' · schema ' + text(summary.schema_version, '?')
      + ' · 分类 ' + text(c.categories, '?') + ' · 标签 ' + text(c.tags, '?') + ' · 条目 ' + text(c.items, '?')
      + '（active ' + text(c.active_items, '?') + ' / draft ' + text(c.draft_items, '?') + '）'
      + ' · evidence ' + text(c.evidence, '?') + ' · relations ' + text(c.relations, '?')
      + ' · revisions ' + text(c.revisions, '?')
      + ' · 用量 ' + text(u.used_bytes, '?') + '/' + text(u.limit_bytes, '?') + ' 字节 (' + percentage(u.percent) + ')'
      + (summary.archived === true ? ' · 已归档（只读）' : ''));
    const warning = $('settings-kb-warning');
    if (warning) {
      const words = list(summary.warnings);
      warning.hidden = !words.length;
      warning.textContent = words.length ? 'Core 容量警告：' + words.join('、') : '';
    }
  }
  function renderArchive() {
    const available = archiveCapability() && scope === 'workspace';
    const isArchived = archived();
    const banner = $('settings-kb-archive-banner');
    if (banner) {
      banner.hidden = !isArchived;
      banner.textContent = isArchived
        ? '当前工作区知识库已归档：只读。阅读、搜索、修订、提案、审计和导出仍可用；归档/恢复以外的写入不会发送。恢复后保留全部 UUID、revision、proposal 状态与 Grant 情况。'
        : '';
    }
    setHidden('settings-kb-archive-actions', !available);
    const archive = $('settings-kb-archive');
    const restore = $('settings-kb-restore');
    if (archive) {
      archive.hidden = !available || isArchived;
      archive.disabled = !available || !loaded || !!busy || isArchived;
    }
    if (restore) {
      restore.hidden = !available || !isArchived;
      restore.disabled = !available || !loaded || !!busy || !isArchived;
    }
    setText('settings-kb-archive-status', available ? archiveStatus : '');
    if (!available && archiveStatus && scope === 'global') {
      setText('settings-kb-archive-status', '归档/恢复仅适用于当前 workspace；global 不提供本地归档。');
    }
  }
  function renderCategories() {
    const node = $('settings-kb-categories'); if (!node) return;
    node.replaceChildren();
    if (!categories.length) node.append(el(document, 'li', 'empty', '尚无分类；创建条目之前需要先创建分类。'));
    for (const category of categories) {
      const li = el(document, 'li', 'card settings-kb-category');
      li.append(el(document, 'strong', '', category.name));
      li.append(el(document, 'p', 'hint', 'id：' + category.id + ' · depth ' + category.depth + ' · revision ' + category.revision));
      node.append(li);
    }
    const entries = categories.map(c => [c.id, ' '.repeat(Math.max(0, (c.depth || 1) - 1) * 2) + c.name]);
    renderSelect('settings-kb-category-parent', entries, value('settings-kb-category-parent'), '根分类');
    renderSelect('settings-kb-category-select', entries, value('settings-kb-category-select'), '选择分类');
    renderSelect('settings-kb-category-move-parent', entries, value('settings-kb-category-move-parent'), '根分类（顶层）');
    renderSelect('settings-kb-item-category', entries, value('settings-kb-item-category'), '选择分类');
    renderSelect('settings-kb-item-filter-category', entries, itemCategoryFilter, '全部分类');
    renderSelect('settings-kb-search-category', entries, searchCategoryFilter, '全部分类');
  }
  function renderTags() {
    const node = $('settings-kb-tags'); if (!node) return;
    node.replaceChildren();
    if (!tags.length) node.append(el(document, 'li', 'empty', '尚无标签。'));
    for (const tag of tags) {
      const li = el(document, 'li', 'card settings-kb-tag');
      li.append(el(document, 'strong', '', tag.name));
      li.append(el(document, 'p', 'hint', 'id：' + tag.id + ' · revision ' + tag.revision));
      node.append(li);
    }
    renderSelect('settings-kb-tag-select', tags.map(t => [t.id, t.name]), value('settings-kb-tag-select'), '选择标签');
  }
  function proposalReadSupported() { return state.capabilities?.has?.(KB_REVIEW_READ) === true; }
  function proposalReviewSupported() { return state.capabilities?.has?.(KB_REVIEW_WRITE) === true; }
  function reviewCurrent(request, expectedScope, expectedSession) {
    return request === reviewSequence && state.authenticated
      && scope === expectedScope && (state.session?.id ?? null) === expectedSession;
  }
  function proposalStatusLabel(value) {
    return ({pending_review:'待审', approved:'已批准', rejected:'已拒绝'})[value] ?? text(value, '?');
  }
  function proposalIdentityValid(proposal, expectedScope) {
    return plain(proposal) && proposal.scope === expectedScope
      && typeof proposal.id === 'string' && proposal.id.length > 0
      && typeof proposal.target_item_id === 'string' && proposal.target_item_id.length > 0
      && Number.isSafeInteger(proposal.revision) && proposal.revision > 0;
  }
  function validProposalPage(result, expectedScope, statusFilter) {
    if (!plain(result) || result.scope !== expectedScope || !Array.isArray(result.proposals)
        || !Number.isSafeInteger(Number(result.total))) return false;
    const statuses = new Set(['pending_review','approved','rejected']);
    return result.proposals.every(proposal => plain(proposal) && proposal.scope === expectedScope
      && statuses.has(proposal.status) && (!statusFilter || proposal.status === statusFilter));
  }
  function proposalTitle(proposal) {
    const title = proposal?.candidate?.title;
    return typeof title === 'string' && title ? title : '未命名候选 · ' + text(proposal?.target_item_id, '?').slice(0, 8);
  }
  function diffText(value) {
    if (value === '') return '（空串）';
    if (Array.isArray(value)) return value.length ? value.map(item => tagLabel(item)).join('、') : '（空列表）';
    return text(value, '（空）');
  }
  function proposalErrorText(error) {
    const data = plain(error?.data) ? error.data : {};
    if (data.scope && data.scope !== scope) return null;
    const code = data.code;
    const current = Number.isSafeInteger(data.current_revision) ? ' Core 当前 revision=' + data.current_revision + '。' : '';
    const messages = {
      kb_proposal_conflict: '提案 revision 冲突，expected_revision 已过期。' + current + '请重新读取当前提案后再决定；不会自动重试或覆盖。',
      kb_proposal_base_mismatch: '目标条目 revision 已变化（base_revision 过期）。' + current + '请重新读取目标条目和提案，重新整理候选。',
      kb_proposal_not_pending: '提案已不是待审状态。' + current + '请重新读取队列/详情；不会猜测新状态或自动重试。',
      kb_proposal_pending: '目标条目已有待审提案；不会自动覆盖或合并。请刷新队列查看现有提案。',
      kb_proposal_candidate_empty: '候选至少需要一个字段，且必须与当前条目不同。',
      kb_proposal_title_required: '候选标题不能为空。',
      kb_proposal_base_required: '修改已有条目必须携带 base_revision；请重新打开条目。',
      kb_proposal_base_invalid: '新条目候选不能携带 base_revision。',
      kb_proposal_reason_required: '变更原因不能为空。',
      kb_proposal_reason_too_long: '变更原因不能超过 4096 字节。',
      kb_proposal_reason_invalid: '变更原因不能包含 NUL。',
      kb_proposal_digest_mismatch: '候选摘要校验失败；请重新读取提案，不会自动覆盖。',
      kb_scope_archived: '当前知识库已归档，只读；审核写入被拒绝。',
      kb_item_archived: '目标条目已归档，不能批准。可以拒绝或归档此提案。',
      kb_item_not_found: '目标条目不存在（可能已删除）；请重新读取提案。',
    };
    return messages[code] ?? (String(error?.message ?? error).slice(0, 700) + '；没有自动重试。');
  }
  function proposalMeta(proposal) {
    return 'scope：' + text(proposal?.scope, '?') + ' · id：' + text(proposal?.id, '?')
      + ' · 状态：' + proposalStatusLabel(proposal?.status) + ' · revision ' + text(proposal?.revision, '?')
      + ' · target：' + text(proposal?.target_item_id, '?')
      + ' · base_revision：' + (proposal?.base_revision === null ? '新建条目，无基准版本' : text(proposal?.base_revision, '不可得'))
      + ' · created_by：' + text(proposal?.created_by, '?') + ' · created_at：' + (formatLocalTime(proposal?.created_at) ?? '?')
      + (proposal?.reviewed_by ? ' · reviewed_by：' + text(proposal.reviewed_by) : '')
      + (proposal?.reviewed_at ? ' · reviewed_at：' + (formatLocalTime(proposal.reviewed_at) ?? '不可得') : '')
      + (Number.isSafeInteger(proposal?.applied_revision) ? ' · applied_revision：' + proposal.applied_revision : '');
  }
  function proposalValue(proposal, key) {
    const candidate = plain(proposal?.candidate) ? proposal.candidate : {};
    if (!Object.hasOwn(candidate, key)) return undefined;
    const value = candidate[key];
    if (key === 'category_id') return categoryName(value);
    if (key === 'tags') return Array.isArray(value) ? (value.length ? value.map(tag => tagName(tag)).join('、') : '（空列表）') : diffText(value);
    return diffText(value);
  }
  function targetValue(item, key) {
    if (!item) return '（新增条目，无当前值）';
    if (key === 'category_id') return categoryName(item.category_id);
    if (key === 'tags') return diffText(item.tags);
    if (key === 'confidence') return text(item.confidence, '?');
    return diffText(item[key]);
  }
  function renderProposalDiff() {
    const host = $('settings-kb-review-diff');
    if (!host) return;
    host.replaceChildren();
    const proposal = selectedProposal;
    if (!proposal) return;
    const candidate = plain(proposal.candidate) ? proposal.candidate : {};
    const fields = [
      ['title','标题'], ['body','正文'], ['process','process'], ['structure','structure'],
      ['relation_summary','relation_summary'], ['confidence','confidence'], ['status','状态'],
      ['category_id','分类'], ['tags','标签'], ['related_labels','related labels'],
    ];
    reviewTextPages.begin(JSON.stringify([scope,state.session?.id,state.connectionEpoch,state.epoch,authorityGeneration,
      proposal.id,proposal.revision,proposal.candidate_digest,proposalTarget?.revision]));
    function appendDiffValue(card, prefix, value, key) {
      reviewTextPages.append(document,card,key+'/'+prefix,prefix,value===undefined?'（未提供）':value,
        {previewLimit:proposal.base_revision===null?8192:4000,className:prefix==='当前：'?'hint':'',label:key+' '+prefix});
    }
    let shown = 0;
    for (const [key, label] of fields) {
      if (!Object.hasOwn(candidate, key)) continue;
      shown++;
      const card = el(document, 'div', 'card settings-kb-proposal-diff');
      card.append(el(document, 'strong', '', label));
      appendDiffValue(card, '当前：', targetValue(proposalTarget, key), key);
      appendDiffValue(card, '候选：', proposalValue(proposal, key), key);
      host.append(card);
    }
    if (!shown&&!Object.hasOwn(candidate,'evidence')&&!Object.hasOwn(candidate,'relations')) host.append(el(document, 'p', 'hint', '候选没有字段（Core 会拒绝）。'));
    renderEvidenceDiff(host, proposal);
    renderRelationDiff(host, proposal);
    const stale = !!(proposalTarget && Number.isSafeInteger(proposal?.base_revision)
      && proposalTarget.revision !== proposal.base_revision);
    if (stale) host.append(el(document, 'p', 'notice', '目标条目当前 revision ' + text(proposalTarget.revision)
      + ' ≠ base_revision ' + text(proposal.base_revision) + '；批准会被 Core 拒绝，请重新整理候选。'));
    if (!proposalTarget && proposal && proposal.base_revision !== null && proposal.base_revision !== undefined) {
      host.append(el(document, 'p', 'notice', '目标条目无法读取；当前没有可用于 diff 的生效版本。'));
    }
  }
  function renderProposalDetail() {
    const box = $('settings-kb-review-detail');
    if (!box) return;
    box.hidden = !selectedProposal;
    if (!selectedProposal) {
      reviewTextPages.clear();
      for(const id of ['settings-kb-review-diff','settings-kb-review-meta','settings-kb-review-proposal-reason',
        'settings-kb-review-proposal-note','settings-kb-review-result']) $(id)?.replaceChildren();
      setText('settings-kb-review-detail-status', '');return;
    }
    setText('settings-kb-review-meta', proposalMeta(selectedProposal));
    const detail = $('settings-kb-review-detail-status');
    if (detail) {
      const stale = proposalTarget && Number.isSafeInteger(selectedProposal.base_revision)
        && proposalTarget.revision !== selectedProposal.base_revision;
      detail.className = proposalNeedsReload || stale ? 'status is-error' : 'status';
      detail.textContent = proposalNeedsReload
        ? '上次审核操作发生冲突/状态变化；请先重新读取当前提案，成功后才允许再次批准/拒绝。'
        : (stale ? '目标条目 revision 与 base_revision 不一致；批准会失败，请重新整理候选。'
          : selectedProposal.base_revision === null && selectedProposal.status === 'pending_review'
            ? '新建提案尚未生效；批准后按预留标识创建条目，拒绝不会创建条目。' : '');
    }
    renderProposalDiff();
    renderEvidenceCandidate();
    renderRelationCandidate();
    const reason = $('settings-kb-review-proposal-reason');
    if (reason) reason.textContent = text(selectedProposal.reason, '');
    const note = $('settings-kb-review-proposal-note');
    if (note) note.textContent = selectedProposal.review_note ? '审核说明：' + selectedProposal.review_note : '';
    const result = $('settings-kb-review-result');
    if (result) {
      const resultValue = selectedProposal.result ?? selectedProposal.error ?? null;
      result.hidden = resultValue === null || resultValue === undefined;
      result.replaceChildren(boundedPre(document, clipped(json(resultValue), 12000), 'settings-prompt-view'));
    }
  }
  function renderProposalList() {
    const node = $('settings-kb-review-list'); if (!node) return;
    node.replaceChildren();
    if (!proposals.length) { node.append(el(document, 'li', 'empty', proposalPageSize ? '当前筛选没有提案。' : '当前筛选没有提案；可刷新队列。')); return; }
    for (const proposal of proposals) {
      const li = el(document, 'li', 'card settings-kb-proposal');
      li.dataset.proposalId = text(proposal.id);
      const head = el(document, 'div', 'settings-team-task-head');
      head.append(el(document, 'strong', '', proposalTitle(proposal)));
      head.append(el(document, 'span', 'badge', proposalStatusLabel(proposal.status)));
      if (proposal.archived) head.append(el(document, 'span', 'badge', '已归档'));
      head.append(el(document, 'span', 'badge', 'rev ' + text(proposal.revision, '?')));
      li.append(head);
      li.append(el(document, 'p', 'hint', 'target：' + text(proposal.target_item_id, '?')
        + ' · base_revision：' + (proposal.base_revision === null ? '新建条目，无基准版本' : text(proposal.base_revision, '不可得'))
        + ' · created：' + (formatLocalTime(proposal.created_at) ?? '?')));
      li.append(el(document, 'p', 'hint', '原因：' + text(proposal.reason, '（空）')));
      const open = el(document, 'button', '', '打开提案');
      open.type = 'button'; open.onclick = () => void selectProposal(proposal.id);
      li.append(open); node.append(li);
    }
  }
  function renderReview() {
    reviewRelations.sync();
    const read = proposalReadSupported(), write = proposalReviewSupported();
    setHidden('settings-kb-review-details', !read);
    setHidden('settings-kb-proposal-from-item', !read);
    setText('settings-kb-review-capability-note', !read
      ? '当前 Core 未声明 kb.proposals；审核队列隐藏，原有 KB 功能仍可用，不发送任何提案 RPC。'
      : (write ? 'kb.proposals 与 kb.review 已声明；队列、详情和审核可用。'
        : 'kb.proposals 已声明；当前 Core 未声明 kb.review，队列/详情只读，批准/拒绝不可用。'));
    renderProposalList();
    renderProposalDetail();
    const first = proposalTotal ? proposalOffset + 1 : 0;
    const last = proposalTotal ? Math.min(proposalOffset + proposalLimitActual, proposalTotal) : 0;
    setText('settings-kb-review-page-info', proposalTotal
      ? '第 ' + first + '–' + last + ' / 共 ' + proposalTotal + ' 条 · 当前页 ' + proposals.length + ' 条'
      : '共 0 条');
    const disabled = !read || !!reviewBusy;
    for (const id of ['settings-kb-review-status-filter', 'settings-kb-review-page-size', 'settings-kb-review-refresh']) {
      const node = $(id); if (node) node.disabled = disabled;
    }
    const prev = $('settings-kb-review-prev'), next = $('settings-kb-review-next');
    if (prev) prev.disabled = disabled || proposalOffset <= 0;
    if (next) next.disabled = disabled || proposalLimitActual <= 0 || proposalOffset + proposalLimitActual >= proposalTotal;
    const pending = selectedProposal?.status === 'pending_review' && !selectedProposal.archived;
    const archiveButton = $('settings-kb-review-archive');
    if (archiveButton) {
      archiveButton.hidden = !recordArchiveSupported() || !write;
      archiveButton.disabled = !selectedProposal || selectedProposal.archived || !loaded || !!busy || !!reviewBusy || archived();
    }
    setHidden('settings-kb-review-tag-label', !recordArchiveSupported());
    const actionDisabled = !write || !loaded || !!busy || !!reviewBusy || !pending || proposalNeedsReload || archived();
    for (const id of ['settings-kb-review-approve', 'settings-kb-review-reject']) {
      const node = $(id); if (node) { node.hidden = !write; node.disabled = actionDisabled || (id==='settings-kb-review-approve'&&!reviewRelationsComplete()); }
    }
    const reload = $('settings-kb-review-reload-proposal');
    if (reload) { reload.hidden = !read || !selectedProposal; reload.disabled = !read || !!reviewBusy || !selectedProposal; }
    const create = $('settings-kb-proposal-create');
    if (create) { create.hidden = !read; create.disabled = !read || !selected || selected.archived || !!reviewBusy || archived(); }
  }
  function resetProposalDetail() {
    selectedProposal = null; proposalTarget = null; reviewTextPages.clear(); proposalNeedsReload = false;
    setValue('settings-kb-review-reject-reason', '');
    setValue('settings-kb-proposal-reason', '');
    renderReview();
  }
  function renderItems() {
    const node = $('settings-kb-items'); if (!node) return;
    node.replaceChildren();
    if (!items.length) node.append(el(document, 'li', 'empty', '当前范围没有条目。'));
    for (const item of items) {
      const li = el(document, 'li', 'card settings-kb-item');
      li.dataset.itemId = item.id;
      const head = el(document, 'div', 'settings-team-task-head');
      head.append(el(document, 'strong', '', text(item.title, '未命名')));
      head.append(el(document, 'span', 'badge', item.archived ? '已归档' : text(item.status, '?')));
      head.append(el(document, 'span', 'badge', 'rev ' + text(item.revision, '?')));
      li.append(head);
      li.append(el(document, 'p', 'hint', 'id：' + item.id + ' · 分类：' + categoryName(item.category_id) + ' · confidence ' + text(item.confidence, '?')));
      if (list(item.tags).length) li.append(el(document, 'p', 'hint', 'tags：' + item.tags.map(tagLabel).join('、')));
      if (list(item.related_labels).length) li.append(el(document, 'p', 'hint', 'labels：' + item.related_labels.join('、')));
      const actions = el(document, 'div', 'actions');
      const open = el(document, 'button', '', '打开详情');
      open.type = 'button'; open.onclick = () => void selectItem(item.id);
      actions.append(open);
      const history = historyButton(item); if (history) actions.append(history);
      li.append(actions); node.append(li);
    }
    renderSelect('settings-kb-item-filter', items.map(i => [i.id, itemLabel(i)]), selected?.id ?? value('settings-kb-item-filter'), '选择条目');
    const relationEntries = items.filter(i => !i.archived && (!selected || i.id !== selected.id)).map(i => [i.id, itemLabel(i)]);
    renderSelect('settings-kb-relation-to', relationEntries, value('settings-kb-relation-to'), '选择目标条目');
  }
  function evidenceCandidateSupported() {
    return list(summary?.proposal_candidate_fields).includes('evidence');
  }
  function evidenceActiveRows() {
    return list(selected?.evidence).filter(ev => plain(ev) && typeof ev.id === 'string' && ev.id.length > 0);
  }
  function evidenceFields(ev) {
    return {kind:text(ev?.kind), locator:text(ev?.locator), excerpt:text(ev?.excerpt), captured_at:text(ev?.captured_at)};
  }
  function evidenceEqual(a, b) {
    const left = evidenceFields(a), right = evidenceFields(b);
    return left.kind === right.kind && left.locator === right.locator
      && left.excerpt === right.excerpt && left.captured_at === right.captured_at;
  }
  function evidenceRfc3339(value) {
    return typeof value === 'string'
      && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/.test(value)
      && Number.isFinite(Date.parse(value));
  }
  function nextEvidenceUid() { return 'ev' + (++evidenceDraftSeq); }
  function resetEvidenceCandidateDraft(message = '') {
    evidenceDraftMessage = evidenceDraftDirty ? message : '';
    evidenceDraftEnabled = false; evidenceDraftRows = []; evidenceDraftDirty = false;
  }
  function syncEvidenceDraftFromActive(message = '') {
    evidenceDraftRows = evidenceActiveRows().map(ev => ({uid:nextEvidenceUid(), id:ev.id, ...evidenceFields(ev)}));
    evidenceDraftDirty = false; evidenceDraftMessage = message;
  }
  function setEvidenceDraftEnabled(enabled) {
    if (!evidenceCandidateSupported() || !selected) {
      evidenceDraftEnabled = false; evidenceDraftRows = []; evidenceDraftDirty = false;
      evidenceDraftMessage = '当前 Core 未声明候选证据字段或未选择条目；不启用证据修改。';
      renderEvidenceCandidate(); return;
    }
    evidenceDraftEnabled = !!enabled;
    if (evidenceDraftEnabled) syncEvidenceDraftFromActive('已显式启用证据候选修改；默认仅修改选中条目的 active 证据集。');
    else {
      evidenceDraftRows = []; evidenceDraftDirty = false;
      evidenceDraftMessage = '未启用证据修改；不会发送 candidate.evidence 字段。';
    }
    renderEvidenceCandidate();
  }
  function evidenceDraftPayload() {
    const active = evidenceActiveRows();
    const activeById = new Map(active.map(ev => [ev.id, ev]));
    const seen = new Set(), rows = [];
    for (let index = 0; index < evidenceDraftRows.length; index++) {
      const row = evidenceDraftRows[index];
      const kind = text(row.kind);
      const locator = text(row.locator).trim();
      const excerpt = text(row.excerpt);
      const captured = text(row.captured_at).trim();
      const id = row.id === null || row.id === undefined ? null : text(row.id);
      if (!EVIDENCE_KINDS.includes(kind)) return {ok:false,error:'证据第 ' + (index + 1) + ' 行 kind 非法；未发送提案。'};
      if (!locator) return {ok:false,error:'证据第 ' + (index + 1) + ' 行 locator 不能为空；未发送提案。'};
      if (bytes(locator) > 2048) return {ok:false,error:'证据第 ' + (index + 1) + ' 行 locator 超过 2048 字节；未发送提案。'};
      if (bytes(excerpt) > 1024 * 1024) return {ok:false,error:'证据第 ' + (index + 1) + ' 行 excerpt 过长；未发送提案。'};
      if (captured && !evidenceRfc3339(captured)) return {ok:false,error:'证据第 ' + (index + 1) + ' 行 captured_at 必须是 RFC 3339；未发送提案。'};
      if (id) {
        if (!activeById.has(id)) return {ok:false,error:'证据第 ' + (index + 1) + ' 行 ID 不属于当前 active 证据；未发送提案。'};
        if (seen.has(id)) return {ok:false,error:'证据 ID 重复：' + id + '；未发送提案。'};
        seen.add(id);
      }
      const entry = {kind, locator};
      if (id) entry.id = id;
      if (excerpt) entry.excerpt = excerpt;
      if (captured) entry.captured_at = captured;
      rows.push(entry);
    }
    if (rows.length !== active.length || rows.some(row => !row.id)) return {ok:true,rows,include:true};
    const byId = new Map(rows.map(row => [row.id, row]));
    const unchanged = active.every(ev => {
      const row = byId.get(ev.id);
      return !!row && evidenceEqual(row, ev);
    });
    return {ok:true,rows,include:!unchanged};
  }
  function evidenceDraftStatus() {
    if (!evidenceCandidateSupported()) return '当前 Core 的 kb.observe.summary 未声明 proposal_candidate_fields 含 evidence；不显示也不发送证据候选。';
    if (!selected) return '选择条目后可显式启用证据候选修改。';
    if (!evidenceDraftEnabled) return '未启用证据修改；提交候选不会包含 candidate.evidence。';
    const activeCount = evidenceActiveRows().length;
    return '已启用：active ' + activeCount + ' 条，草稿 ' + evidenceDraftRows.length + ' 条。'
      + (evidenceDraftDirty ? ' 有未提交修改；服务端错误不会清空草稿。' : ' 当前草稿与 active 一致，不会发送 evidence 字段。');
  }
  function updateEvidenceDraftStatus() {
    setText('settings-kb-candidate-evidence-status', evidenceDraftMessage || evidenceDraftStatus());
  }
  function evidenceRowInput(row, field, tag, label, attrs = {}) {
    const id = 'settings-kb-candidate-evidence-' + row.uid + '-' + field;
    const wrap = el(document, 'div', 'settings-field');
    const labelNode = el(document, 'label', '', label); labelNode.setAttribute('for', id);
    const input = el(document, tag);
    input.id = id;
    input.value = text(row[field]);
    Object.assign(input, attrs);
    input.dataset.evidenceField = field;
    input.disabled = archived();
    if (field === 'kind') {
      input.replaceChildren(...EVIDENCE_KINDS.map(kind => option(kind, kind)));
      input.value = EVIDENCE_KINDS.includes(row.kind) ? row.kind : 'manual';
    }
    const onInput = () => {
      row[field] = field === 'kind' ? input.value : input.value;
      evidenceDraftDirty = true; evidenceDraftMessage = '';
      updateEvidenceDraftStatus();
    };
    input.oninput = onInput;
    input.onchange = onInput;
    wrap.append(labelNode, input);
    return wrap;
  }
  function renderEvidenceCandidate() {
    const host = $('settings-kb-candidate-evidence');
    if (!host) return;
    const supported = evidenceCandidateSupported() && proposalReadSupported();
    host.hidden = !supported || !selected;
    if (!supported || !selected) {
      evidenceDraftEnabled = false; evidenceDraftRows = []; evidenceDraftDirty = false;
      const checkbox = $('settings-kb-candidate-evidence-enable');
      if (checkbox) checkbox.checked = false;
      const rowsHost = $('settings-kb-candidate-evidence-rows');
      if (rowsHost) rowsHost.replaceChildren();
      setText('settings-kb-candidate-evidence-status', '');
      return;
    }
    const readOnly = mergeSourceArchived();
    const checkbox = $('settings-kb-candidate-evidence-enable');
    if (checkbox) { checkbox.checked = evidenceDraftEnabled; checkbox.disabled = !!busy || !!reviewBusy || readOnly; }
    const rowsHost = $('settings-kb-candidate-evidence-rows');
    if (rowsHost) rowsHost.hidden = !evidenceDraftEnabled;
    const add = $('settings-kb-candidate-evidence-add');
    if (add) { add.hidden = !evidenceDraftEnabled; add.disabled = !!busy || !!reviewBusy || !evidenceDraftEnabled || readOnly; }
    const reset = $('settings-kb-candidate-evidence-reset');
    if (reset) { reset.hidden = !evidenceDraftEnabled; reset.disabled = !!busy || !!reviewBusy || !evidenceDraftEnabled || readOnly; }
    const activeCount = evidenceActiveRows().length;
    setText('settings-kb-candidate-evidence-note', '只读 active 证据 ' + activeCount + ' 条。'
      + (evidenceDraftEnabled ? ' 已显式启用：提交时按当前草稿完整替换 candidate.evidence；全部移除会发送 []。'
        : ' 默认不修改证据；提交候选省略 candidate.evidence。'));
    updateEvidenceDraftStatus();
    if (!rowsHost) return;
    rowsHost.replaceChildren();
    if (!evidenceDraftEnabled) return;
    if (!evidenceDraftRows.length) {
      rowsHost.append(el(document, 'li', 'empty', '草稿没有证据行；提交候选会显式发送 evidence: []。'));
      return;
    }
    for (let index = 0; index < evidenceDraftRows.length; index++) {
      const row = evidenceDraftRows[index];
      const li = el(document, 'li', 'card settings-kb-evidence-draft-row');
      li.dataset.evidenceUid = row.uid;
      const head = el(document, 'div', 'settings-team-task-head');
      head.append(el(document, 'strong', '', row.id
        ? '已有证据 #' + (index + 1) + ' · id ' + row.id
        : '新增证据 #' + (index + 1) + ' · 本地草稿序号 ' + row.uid));
      li.append(head);
      li.append(el(document, 'p', 'hint', row.id
        ? 'ID 由 Core 持久分配，浏览器不修改；修改内容保留该 ID。'
        : '新行不生成 ID，由 Core 在批准/应用时分配；相同内容的新行不会被去重。'));
      const grid = el(document, 'div', 'settings-grid');
      grid.append(evidenceRowInput(row, 'kind', 'select', 'kind'));
      grid.append(evidenceRowInput(row, 'locator', 'input', 'locator（必填，≤2048 bytes）', {maxLength:2048}));
      grid.append(evidenceRowInput(row, 'excerpt', 'textarea', 'excerpt（可空）', {rows:2}));
      grid.append(evidenceRowInput(row, 'captured_at', 'input', 'captured_at（可空，RFC 3339）', {placeholder:'2026-11-03T12:00:00Z'}));
      li.append(grid);
      const remove = el(document, 'button', 'danger', '移除该证据行');
      remove.type = 'button'; remove.disabled = !!busy || !!reviewBusy || archived();
      remove.onclick = () => {
        if (archiveBlocked()) return;
        evidenceDraftRows = evidenceDraftRows.filter(item => item.uid !== row.uid);
        evidenceDraftDirty = true; evidenceDraftMessage = '';
        renderEvidenceCandidate();
      };
      li.append(remove);
      rowsHost.append(li);
    }
  }
  function renderEvidenceDiff(host, proposal) {
    if (!host || !proposal) return;
    const candidate = plain(proposal.candidate) ? proposal.candidate : {};
    if (!evidenceCandidateSupported() && !Object.hasOwn(candidate, 'evidence')) return;
    const active = list(proposalTarget?.evidence);
    const card = el(document, 'div', 'card settings-kb-proposal-diff settings-kb-evidence-diff');
    card.append(el(document, 'strong', '', '证据（active vs candidate）'));
    if (!Object.hasOwn(candidate, 'evidence')) {
      card.append(el(document, 'p', 'hint', 'candidate 未提供 evidence 字段；保留 active 证据 ' + active.length + ' 条。'));
      host.append(card); return;
    }
    if (!Array.isArray(candidate.evidence)) {
      card.append(el(document, 'p', 'notice', 'candidate.evidence 不是数组；不猜测差异。'));
      host.append(card); return;
    }
    const activeMap = new Map(), candidateIds = new Set();
    for (const row of active) if (plain(row) && typeof row.id === 'string') activeMap.set(row.id, row);
    const added = [], modified = [], unchanged = [], invalid = [];
    for (const row of candidate.evidence) {
      if (!plain(row) || !EVIDENCE_KINDS.includes(text(row.kind)) || !text(row.locator).trim()) { invalid.push(row); continue; }
      const id = text(row.id);
      if (!id) { added.push({row, why:'新增（无持久 ID）'}); continue; }
      if (candidateIds.has(id)) { invalid.push(row); continue; }
      candidateIds.add(id);
      const current = activeMap.get(id);
      if (!current) added.push({row, why:'新增 ID（active 中不存在）'});
      else if (evidenceEqual(row, current)) unchanged.push(row);
      else modified.push({row, current});
    }
    const removed = active.filter(row => !candidateIds.has(text(row.id)));
    card.append(el(document, 'p', 'hint', 'active ' + active.length + ' 条 · candidate ' + candidate.evidence.length
      + ' 条 · added ' + added.length + ' · modified ' + modified.length + ' · removed ' + removed.length
      + ' · unchanged ' + unchanged.length + '。已有 ID 按 ID 分类，顺序变化不算修改；新无 ID 行始终 added。'));
    if (invalid.length) card.append(el(document, 'p', 'notice', 'candidate 含重复/非法行 ' + invalid.length + ' 条；不猜测其差异。'));
    let evidenceTextOrdinal=0;
    function rowLine(prefix, row, why = '') {
      const rowKey='evidence/'+(evidenceTextOrdinal++);
      card.append(el(document,'p','hint',prefix+(why?' · '+why:'')+' · id='+text(row.id,'（无 ID）')
        +' · kind='+text(row.kind)+' · captured='+(formatLocalTime(row.captured_at) ?? text(row.captured_at,'（无）'))));
      for(const field of ['locator','excerpt'])reviewTextPages.append(document,card,rowKey+'/'+field,
        field+'=',text(row[field],'（无）'),{previewLimit:1000,label:'证据 '+prefix+' '+field});
    }
    for (const item of added) rowLine('added', item.row, item.why);
    for (const row of unchanged) rowLine('unchanged', row);
    for (const item of modified) {
      rowLine('modified', item.row, 'id 不变');
      rowLine('当前',item.current);
    }
    for (const row of removed) rowLine('removed', row);
    if (!added.length && !modified.length && !removed.length && !unchanged.length) card.append(el(document, 'p', 'hint', 'candidate 为空数组：清空 active 证据。'));
    host.append(card);
  }
  function relationCandidateSupported() {
    return list(summary?.proposal_candidate_fields).includes('relations');
  }
  function relationUuid(value) {
    return graphIsId(value) && !/^00000000-0000-0000-0000-000000000000$/i.test(value);
  }
  function relationActiveRows() {
    return relationCollectionReady
      ? list(selected?.relations).filter(rel => plain(rel) && rel.from_item_id === selected?.id)
      : [];
  }
  function nextRelationUid() { return 'rel' + (++relationDraftSeqId); }
  function relationFields(row) {
    return {
      to_item_id:text(row?.to_item_id),
      relation_type:text(row?.relation_type),
      direction:text(row?.direction, 'forward'),
      process_note:text(row?.process_note),
      structure_note:text(row?.structure_note),
      confidence:Number(row?.confidence),
      evidence_ids:list(row?.evidence_ids).map(id => text(id)).sort(),
    };
  }
  function relationContentEqual(left, right) {
    const a = relationFields(left), b = relationFields(right);
    return a.to_item_id === b.to_item_id && a.relation_type === b.relation_type
      && a.direction === b.direction && a.process_note === b.process_note
      && a.structure_note === b.structure_note && a.confidence === b.confidence
      && JSON.stringify(a.evidence_ids) === JSON.stringify(b.evidence_ids);
  }
  function resetRelationEndpointCache() {
    relationContextToken++; relationEndpointCache.clear(); relationEndpointPending.clear();
  }
  function resetRelationCandidateDraft(message = '') {
    relationDraftMessage = relationDraftDirty ? message : '';
    relationDraftEnabled = false; relationDraftRows = []; relationDraftDirty = false;
    relationCollectionReady = false; relationCollectionLoading = false; relationCollectionError = '';
    resetRelationEndpointCache();
  }
  function relationEndpointDisplay(id) {
    const endpoint = relationEndpointCache.get(id);
    if (endpoint) return endpoint;
    const item = items.find(entry => entry.id === id);
    return item && Number.isSafeInteger(item.revision) ? {revision:item.revision, evidenceIds:null} : null;
  }
  function ensureRelationEndpoint(id) {
    if (!relationUuid(id)) return null;
    if (relationEndpointCache.has(id)) return relationEndpointCache.get(id);
    if (relationEndpointPending.has(id)) return null;
    const token = relationContextToken, expectedScope = scope, expectedSession = state.session?.id ?? null;
    if (!selected?.id) return null;
    const expectedTarget = selected.id;
    const promise = rpc.call('kb.item.get', {scope:expectedScope, id, ...recordArchiveParams(true)}).then(result => {
      if (token !== relationContextToken || scope !== expectedScope
          || (state.session?.id ?? null) !== expectedSession || selected?.id !== expectedTarget) return null;
      if (!plain(result) || result.scope !== expectedScope || !plain(result.item) || result.item.id !== id
          || !Number.isSafeInteger(result.item.revision)) {
        relationDraftMessage = '目标条目 revision 读取响应不匹配；不会伪造端点基准。';
        renderRelationCandidate();
        return null;
      }
      const endpoint = {revision:result.item.revision,
        evidenceIds:list(result.item.evidence).map(ev => text(ev.id)).filter(relationUuid)};
      relationEndpointCache.set(id, endpoint);
      for (const row of relationDraftRows) if (row.to_item_id === id) row.to_base_revision = endpoint.revision;
      relationDraftMessage = '';
      renderRelationCandidate();
      return endpoint;
    }).catch(error => {
      if (token === relationContextToken) {
        relationDraftMessage = '目标条目基准读取失败：' + String(error?.message ?? error).slice(0, 300) + '；提交将被阻止，不会猜测 revision。';
        renderRelationCandidate();
      }
      return null;
    }).finally(() => {
      if (relationEndpointPending.get(id) === promise) relationEndpointPending.delete(id);
    });
    relationEndpointPending.set(id, promise);
    renderRelationCandidate();
    return null;
  }
  function relationDraftStatus() {
    if (!relationCandidateSupported()) return '当前 Core 的 kb.observe.summary 未声明 proposal_candidate_fields 含 relations；不显示也不发送关系候选。';
    if (!selected) return '选择条目后可显式启用出边关系候选修改。';
    if (!relationDraftEnabled) return '未启用关系修改；提交候选不会包含 candidate.relations，入边永不参与。';
    if (relationCollectionLoading) return '正在读取 selected.relations；读取完成前禁止提交，不会把截断集合当完整替换集。';
    if (relationCollectionError) return relationCollectionError + ' 入边永不参与；禁止提交。';
    if (!relationCollectionReady) return '关系集合尚未就绪；禁止提交，不会猜测完整出边。';
    const active = relationActiveRows();
    const pending = [...relationEndpointPending.keys()].length;
    return '已启用：仅 active 出边 ' + active.length + ' 条，草稿 ' + relationDraftRows.length + ' 条；入边不参与。'
      + (pending ? ' 正在读取 ' + pending + ' 个新目标条目 revision…' : '')
      + (relationDraftDirty ? ' 有未提交修改；服务端错误不会清空草稿。' : ' 当前草稿与 active 一致，不会发送 relations 字段。');
  }
  function updateRelationDraftStatus() {
    setText('settings-kb-candidate-relations-status', relationDraftMessage || relationDraftStatus());
  }
  function failRelationCollection(message) {
    relationCollectionReady = false; relationCollectionLoading = false; relationCollectionError = message;
    relationDraftRows = []; relationDraftDirty = false; relationDraftMessage = message;
    renderRelationCandidate();
  }
  function startRelationCollection() {
    const target = selected?.id;
    if (!target || !relationDraftEnabled) return;
    resetRelationEndpointCache();
    relationCollectionReady = false; relationCollectionLoading = false; relationCollectionError = '';
    relationDraftRows = []; relationDraftDirty = false; relationDraftMessage = '';
    const all = list(selected?.relations);
    if (all.length >= 200) {
      failRelationCollection('selected.relations 达到存储上限 200，无法确认完整出边集合；不能作为完整替换集，已禁止提交。');
      return;
    }
    const outgoing = [], seen = new Set();
    for (const rel of all) {
      if (!plain(rel) || !relationUuid(rel.id) || !relationUuid(rel.from_item_id) || !relationUuid(rel.to_item_id)) {
        failRelationCollection('selected.relations 含非法行；不能确认完整出边集合，已禁止提交。');
        return;
      }
      if (seen.has(rel.id)) { failRelationCollection('selected.relations 出现重复 relation id；已禁止提交。'); return; }
      seen.add(rel.id);
      if (rel.from_item_id !== target) continue;
      outgoing.push(rel);
    }
    relationDraftRows = outgoing.map(rel => {
      const endpoint = relationEndpointDisplay(rel.to_item_id);
      return {uid:nextRelationUid(), id:rel.id, ...relationFields(rel),
        to_base_revision:endpoint && Number.isSafeInteger(endpoint.revision) ? endpoint.revision : null,
        evidence_ids_input:list(rel.evidence_ids).join(', ')};
    });
    relationCollectionReady = true; relationCollectionLoading = false; relationDraftDirty = false;
    relationDraftMessage = '已从 selected.relations 载入 target 出边 ' + outgoing.length + ' 条；入边不进入草稿。';
    for (const id of new Set(relationDraftRows.map(row => row.to_item_id))) ensureRelationEndpoint(id);
    renderRelationCandidate();
  }
  function setRelationDraftEnabled(enabled) {
    if (!relationCandidateSupported() || !selected) {
      relationDraftEnabled = false; relationDraftRows = []; relationDraftDirty = false;
      relationDraftMessage = '当前 Core 未声明候选关系字段或未选择条目；不启用关系修改。';
      renderRelationCandidate(); return;
    }
    relationDraftEnabled = !!enabled;
    resetRelationEndpointCache();
    if (relationDraftEnabled) {
      startRelationCollection();
    } else {
      relationDraftRows = []; relationDraftDirty = false; relationCollectionReady = false;
      relationCollectionLoading = false; relationCollectionError = '';
      relationDraftMessage = '未启用关系修改；不会发送 candidate.relations 字段。';
      renderRelationCandidate();
    }
  }
  function relationDraftPayload() {
    if (!relationCollectionReady || relationCollectionLoading || relationCollectionError) {
      return {ok:false,error:(relationCollectionError || '关系集合未就绪/可能截断；不能构造完整替换集，未发送提案。')};
    }
    const active = relationActiveRows();
    const activeById = new Map(active.map(rel => [rel.id, rel]));
    const seenIds = new Set(), seenTuples = new Set(), rows = [];
    for (let index = 0; index < relationDraftRows.length; index++) {
      const row = relationDraftRows[index];
      const id = row.id === null || row.id === undefined ? null : text(row.id);
      const to = text(row.to_item_id);
      const relationType = text(row.relation_type);
      const direction = text(row.direction, 'forward');
      const processNote = text(row.process_note);
      const structureNote = text(row.structure_note);
      const confidence = Number(row.confidence);
      if (id) {
        if (!activeById.has(id)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 ID 不属于当前 target 出边；未发送提案。'};
        if (seenIds.has(id)) return {ok:false,error:'关系 ID 重复：' + id + '；未发送提案。'};
        seenIds.add(id);
      }
      if (!relationUuid(to)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行目标条目不是有效 UUID；未发送提案。'};
      if (to === selected.id) return {ok:false,error:'关系第 ' + (index + 1) + ' 行不能指向 target 自身；未发送提案。'};
      const endpoint = relationEndpointCache.get(to);
      if (!endpoint || !Number.isSafeInteger(endpoint.revision)) {
        return {ok:false,error:'关系第 ' + (index + 1) + ' 行的目标条目 revision 尚未从 Core 读取；未发送提案。'};
      }
      if (!RELATION_TYPES.includes(relationType)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 relation_type 非法；未发送提案。'};
      if (!RELATION_DIRECTIONS.includes(direction)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 direction 非法；未发送提案。'};
      if (!processNote.trim()) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 process_note 不能为空；未发送提案。'};
      if (!structureNote.trim()) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 structure_note 不能为空；未发送提案。'};
      if (bytes(processNote) > 1024 * 1024 || bytes(structureNote) > 1024 * 1024) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 note 过长；未发送提案。'};
      if (!Number.isFinite(confidence) || confidence < 0 || confidence > 1) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 confidence 必须在 0..1；未发送提案。'};
      const tuple = [to, relationType, direction].join('|');
      if (seenTuples.has(tuple)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行与其它行重复（to_item_id/relation_type/direction）；未发送提案。'};
      seenTuples.add(tuple);
      const evidenceIds = splitList(text(row.evidence_ids_input)).map(id => id.trim()).filter(Boolean);
      const seenEvidence = new Set();
      for (const evidenceId of evidenceIds) {
        if (!relationUuid(evidenceId)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 evidence_ids 含无效 UUID；未发送提案。'};
        if (seenEvidence.has(evidenceId)) return {ok:false,error:'关系第 ' + (index + 1) + ' 行 evidence_ids 重复；未发送提案。'};
        seenEvidence.add(evidenceId);
      }
      const payload = {to_item_id:to, relation_type:relationType,
        direction, process_note:processNote, structure_note:structureNote, confidence,
        evidence_ids:evidenceIds};
      if (id) payload.id = id;
      rows.push(payload);
    }
    let include = rows.length !== active.length || rows.some(row => !row.id);
    if (!include) {
      const byId = new Map(rows.map(row => [row.id, row]));
      include = !active.every(rel => {
        const row = byId.get(rel.id);
        return !!row && relationContentEqual(row, rel);
      });
    }
    if (!include) return {ok:true,rows,include:false,endpoints:[]};
    const required = new Set(active.map(rel => text(rel.to_item_id)));
    for (const row of rows) required.add(text(row.to_item_id));
    required.delete(selected.id);
    const endpoints = [];
    for (const itemId of [...required].sort()) {
      if (!relationUuid(itemId)) return {ok:false,error:'关系端点表中含无效 UUID；未发送提案。'};
      const endpoint = relationEndpointCache.get(itemId);
      if (!endpoint || !Number.isSafeInteger(endpoint.revision)) {
        return {ok:false,error:'关系端点 ' + itemId + ' 的 revision 尚未从 Core 读取；缺少端点 CAS 表，未发送提案。'};
      }
      endpoints.push({item_id:itemId, revision:endpoint.revision});
    }
    return {ok:true,rows,include:true,endpoints};
  }
  function relationEditorField(row, field, tag, label, options = null, attrs = {}) {
    const id = 'settings-kb-candidate-relation-' + row.uid + '-' + field;
    const wrap = el(document, 'div', 'settings-field');
    const labelNode = el(document, 'label', '', label); labelNode.setAttribute('for', id);
    const input = el(document, tag);
    input.id = id; input.dataset.relationField = field;
    Object.assign(input, attrs);
    input.disabled = archived();
    if (options) {
      input.replaceChildren(...options.map(([value, textValue]) => option(value, textValue)));
      input.value = options.some(([value]) => value === text(row[field])) ? text(row[field]) : options[0]?.[0] ?? '';
    } else {
      input.value = field === 'evidence_ids' ? text(row.evidence_ids_input) : text(row[field]);
    }
    const update = () => {
      if (field === 'to_item_id') {
        row.to_item_id = input.value;
        row.to_base_revision = relationEndpointDisplay(input.value)?.revision ?? null;
        ensureRelationEndpoint(input.value);
      } else if (field === 'evidence_ids') row.evidence_ids_input = input.value;
      else row[field] = field === 'confidence' ? Number(input.value) : input.value;
      relationDraftDirty = true; relationDraftMessage = '';
      updateRelationDraftStatus();
    };
    input.oninput = update;
    input.onchange = update;
    wrap.append(labelNode, input);
    return wrap;
  }
  function renderRelationCandidate() {
    const host = $('settings-kb-candidate-relations');
    if (!host) return;
    const supported = relationCandidateSupported() && proposalReadSupported();
    host.hidden = !supported || !selected;
    if (!supported || !selected) {
      relationDraftEnabled = false; relationDraftRows = []; relationDraftDirty = false;
      const checkbox = $('settings-kb-candidate-relations-enable');
      if (checkbox) checkbox.checked = false;
      const rowsHost = $('settings-kb-candidate-relations-rows');
      if (rowsHost) rowsHost.replaceChildren();
      setText('settings-kb-candidate-relations-status', '');
      return;
    }
    const readOnly = archived();
    const checkbox = $('settings-kb-candidate-relations-enable');
    if (checkbox) { checkbox.checked = relationDraftEnabled; checkbox.disabled = !!busy || !!reviewBusy || readOnly; }
    const rowsHost = $('settings-kb-candidate-relations-rows');
    if (rowsHost) rowsHost.hidden = !relationDraftEnabled;
    const collectionBlocked = relationCollectionLoading || !!relationCollectionError || !relationCollectionReady;
    const add = $('settings-kb-candidate-relations-add');
    if (add) { add.hidden = !relationDraftEnabled; add.disabled = !!busy || !!reviewBusy || !relationDraftEnabled || collectionBlocked || readOnly; }
    const reset = $('settings-kb-candidate-relations-reset');
    if (reset) { reset.hidden = !relationDraftEnabled; reset.disabled = !!busy || !!reviewBusy || !relationDraftEnabled || collectionBlocked || readOnly; }
    const outgoing = relationActiveRows().length;
    const incoming = list(selected?.relations).filter(rel => plain(rel) && rel.from_item_id !== selected.id && rel.to_item_id === selected.id).length;
    setText('settings-kb-candidate-relations-note', '只编辑 selected target 的出边：' + (relationCollectionReady ? 'selected.relations 出边 ' + outgoing + ' 条' : '出边集合尚未确认')
      + '；入边 ' + incoming + ' 条保持不参与。' + (relationDraftEnabled
        ? (relationCollectionLoading ? ' 正在读取 selected.relations；读取完成前不能提交。'
          : relationCollectionError ? ' ' + relationCollectionError : ' 提交时 relations 完整替换出边集合；显式[]删除全部出边。')
        : ' 默认省略 relations，不修改关系。'));
    updateRelationDraftStatus();
    if (!rowsHost) return;
    rowsHost.replaceChildren();
    if (!relationDraftEnabled) return;
    if (collectionBlocked) {
      rowsHost.append(el(document, 'li', 'empty', relationCollectionLoading ? '正在读取 selected.relations，不能编辑或提交…' : '关系集合未就绪/可能截断；禁止提交，不会静默删边。'));
      return;
    }
    if (!relationDraftRows.length) {
      rowsHost.append(el(document, 'li', 'empty', '草稿没有出边关系；提交候选会显式发送 relations: []，入边保持不变。'));
      return;
    }
    const options = items.filter(item => item.id !== selected.id).map(item => [item.id, itemLabel(item)]);
    for (const row of relationDraftRows) if (row.to_item_id && !options.some(([value]) => value === row.to_item_id)) options.push([row.to_item_id, text(row.to_item_id).slice(0, 8) + '（当前端点）']);
    for (let index = 0; index < relationDraftRows.length; index++) {
      const row = relationDraftRows[index];
      const li = el(document, 'li', 'card settings-kb-relation-draft-row');
      li.dataset.relationUid = row.uid;
      const head = el(document, 'div', 'settings-team-task-head');
      head.append(el(document, 'strong', '', row.id
        ? '已有出边 #' + (index + 1) + ' · id ' + text(row.id)
        : '新增出边 #' + (index + 1) + ' · 本地草稿序号 ' + row.uid));
      li.append(head);
      li.append(el(document, 'p', 'hint', row.id
        ? 'ID 由 Core 持久分配；编辑保留 id/created_at；端点基准由自动 relation_endpoint_revisions 表提交。'
        : '新行不生成 relation UUID；由 Core 在 approve 时分配 id。'));
      const grid = el(document, 'div', 'settings-grid');
      grid.append(relationEditorField(row, 'to_item_id', 'select', '目标条目（to_item_id）', options, {}));
      const base = el(document, 'input', 'settings-kb-relation-base');
      base.readOnly = true; base.disabled = true;
      base.value = Number.isSafeInteger(row.to_base_revision) ? String(row.to_base_revision) : '读取中/不可用';
      const baseWrap = el(document, 'div', 'settings-field');
      const baseLabel = el(document, 'label', '', '当前端点 revision（Core 只读；自动 CAS 表，不逐行提交）'); baseLabel.setAttribute('for', 'settings-kb-candidate-relation-' + row.uid + '-base');
      base.id = 'settings-kb-candidate-relation-' + row.uid + '-base';
      baseWrap.append(baseLabel, base);
      grid.append(baseWrap);
      grid.append(relationEditorField(row, 'relation_type', 'select', 'relation_type', RELATION_TYPES.map(type => [type, type])));
      grid.append(relationEditorField(row, 'direction', 'select', 'direction', RELATION_DIRECTIONS.map(direction => [direction, direction])));
      grid.append(relationEditorField(row, 'confidence', 'input', 'confidence（0..1）', null, {type:'number', min:'0', max:'1', step:'0.1'}));
      grid.append(relationEditorField(row, 'evidence_ids', 'input', 'evidence_ids（UUID，逗号分隔）', null, {autocomplete:'off'}));
      li.append(grid);
      const notes = el(document, 'div', 'settings-grid');
      notes.append(relationEditorField(row, 'process_note', 'textarea', 'process_note（必填）', null, {rows:2}));
      notes.append(relationEditorField(row, 'structure_note', 'textarea', 'structure_note（必填）', null, {rows:2}));
      li.append(notes);
      const remove = el(document, 'button', 'danger', '移除该出边');
      remove.type = 'button'; remove.disabled = !!busy || !!reviewBusy || archived();
      remove.onclick = () => {
        if (archiveBlocked()) return;
        relationDraftRows = relationDraftRows.filter(item => item.uid !== row.uid);
        relationDraftDirty = true; relationDraftMessage = '';
        renderRelationCandidate();
      };
      li.append(remove);
      rowsHost.append(li);
    }
  }
  function reviewRelationsComplete() {
    if(!Object.hasOwn(selectedProposal?.candidate??{},'relations'))return true;
    if(selectedProposal?.base_revision===null&&!proposalTarget)return true;
    return !!proposalTarget&&(reviewRelations.snapshot().complete||(Array.isArray(proposalTarget.relations)&&proposalTarget.relations.length<200));
  }
  function renderRelationDiff(host, proposal) {
    if (!host || !proposal) return;
    const candidate = plain(proposal.candidate) ? proposal.candidate : {};
    if (!relationCandidateSupported() && !Object.hasOwn(candidate, 'relations')) return;
    const targetId = proposalTarget?.id ?? proposal.target_item_id;
    const collection=reviewRelations.snapshot();
    const activeAll = collection.complete?collection.rows:list(proposalTarget?.relations);
    const active = activeAll.filter(rel => plain(rel) && rel.from_item_id === targetId);
    const incoming = activeAll.filter(rel => plain(rel) && rel.from_item_id !== targetId && rel.to_item_id === targetId).length;
    const card = el(document, 'div', 'card settings-kb-proposal-diff settings-kb-relation-diff');
    let relationTextOrdinal=0;
    card.append(el(document, 'strong', '', '关系（仅出边，active vs candidate）'));
    card.append(el(document, 'p', 'hint', (reviewRelationsComplete()?'':'快照中')+'入边 ' + incoming + ' 条明确不参与；不替换/删除 to_item_id=target 的入边。'));
    if (!Object.hasOwn(candidate, 'relations')) {
      card.append(el(document, 'p', 'hint', 'candidate 未提供 relations 字段；保留所有出边，当前详情显示 ' + active.length + ' 条。'));
      host.append(card); return;
    }
    if (!Array.isArray(candidate.relations)) {
      card.append(el(document, 'p', 'notice', 'candidate.relations 不是数组；不猜测差异。'));
      host.append(card); return;
    }
    if(!reviewRelationsComplete()) {
      card.append(el(document,'p','notice','当前关系尚未完整读取，暂不标记新增、修改或删除；完整比较前不能批准，仍可拒绝提案。'));
      card.append(el(document,'p','hint',collection.message||'详情只提供最多 200 条关系快照。'));
      const read=el(document,'button','','读取完整关系差异');read.type='button';read.dataset.reviewRelationsAction='read';
      read.disabled=!reviewRelations.available()||collection.busy||!!reviewBusy;
      const shown=selectedProposal,shownContext=historyContextKey();
      const current=()=>shown===selectedProposal&&shownContext===historyContextKey();
      read.onclick=()=>{if(current()&&!reviewBusy)void reviewRelations.read();};card.append(read);
      if(collection.busy){const cancel=el(document,'button','','取消读取');cancel.type='button';cancel.dataset.reviewRelationsAction='cancel';cancel.onclick=()=>{if(current())reviewRelations.cancel();};card.append(cancel);}
      if(!reviewRelations.available())card.append(el(document,'p','hint','当前连接没有完整关系查询能力或目标不可读，请重新读取提案。'));
      for(const row of candidate.relations)if(plain(row))rowLine('候选（待完整比对）',row);
      for(const row of active)rowLine('当前快照',row);
      host.append(card);return;
    }
    if(collection.complete)card.append(el(document,'p','hint',collection.message));
    const activeMap = new Map(active.map(rel => [rel.id, rel]));
    const candidateIds = new Set(), added = [], modified = [], unchanged = [], invalid = [];
    for (const row of candidate.relations) {
      if (!plain(row) || !relationUuid(row.to_item_id) || !RELATION_TYPES.includes(text(row.relation_type))
          || !RELATION_DIRECTIONS.includes(text(row.direction, 'forward'))) { invalid.push(row); continue; }
      const id = text(row.id);
      if (!id) { added.push({row, why:'新增（无持久 ID）'}); continue; }
      if (candidateIds.has(id)) { invalid.push(row); continue; }
      candidateIds.add(id);
      const current = activeMap.get(id);
      if (!current) added.push({row, why:'新增 ID（active 出边不存在）'});
      else if (relationContentEqual(row, current)) unchanged.push(row);
      else modified.push({row, current});
    }
    const removed = active.filter(rel => !candidateIds.has(text(rel.id)));
    card.append(el(document, 'p', 'hint', 'active 出边 ' + active.length + ' 条 · candidate ' + candidate.relations.length
      + ' 条 · added ' + added.length + ' · modified ' + modified.length + ' · removed ' + removed.length
      + ' · unchanged ' + unchanged.length + '。按 ID 分类；顺序变化不算修改。'));
    if (invalid.length) card.append(el(document, 'p', 'notice', 'candidate 含重复/非法关系行 ' + invalid.length + ' 条；不猜测其差异。'));
    if (Object.hasOwn(candidate, 'relation_endpoint_revisions')) {
      const endpointRows = Array.isArray(candidate.relation_endpoint_revisions) ? candidate.relation_endpoint_revisions : null;
      card.append(el(document, 'p', 'hint', endpointRows
        ? '端点 CAS 表：' + endpointRows.map(row => text(row.item_id) + '@' + text(row.revision)).sort().join('、')
        : 'relation_endpoint_revisions 不是数组；不猜测端点 CAS。'));
    } else {
      card.append(el(document, 'p', 'notice', 'candidate.relations 存在但缺少 relation_endpoint_revisions；不能据此判断端点 CAS。'));
    }
    function rowLine(prefix, row, why = '') {
      const rowKey='relation/'+(relationTextOrdinal++);
      const p = el(document, 'p', 'hint');
      p.textContent = prefix + (why ? ' · ' + why : '') + ' · id=' + text(row.id, '（无 ID）')
        + ' · to=' + text(row.to_item_id)
        + ' · type=' + text(row.relation_type) + ' · direction=' + text(row.direction, 'forward')
        + ' · confidence=' + text(row.confidence) + ' · evidence_ids=' + (list(row.evidence_ids).join(',') || '（空）');
      card.append(p);
      if(text(row.process_note))reviewTextPages.append(document,card,rowKey+'/'+'process_note','process：',text(row.process_note),{previewLimit:1000,className:'settings-kb-relation-diff-note',label:'关系 '+prefix+' process_note'});
      if(text(row.structure_note))reviewTextPages.append(document,card,rowKey+'/'+'structure_note','structure：',text(row.structure_note),{previewLimit:1000,className:'settings-kb-relation-diff-note',label:'关系 '+prefix+' structure_note'});
    }
    for (const item of added) rowLine('added', item.row, item.why);
    for (const item of modified) { rowLine('modified', item.row, 'id 不变'); rowLine('当前', item.current); }
    for (const row of removed) rowLine('removed', row);
    for (const row of unchanged) rowLine('unchanged', row);
    if (!added.length && !modified.length && !removed.length && !unchanged.length) card.append(el(document, 'p', 'hint', 'candidate 为空数组：删除 active 全部出边，入边保留。'));
    host.append(card);
  }
  function historyContextKey() {
    return JSON.stringify([scope,state.session?.id ?? null,state.epoch,state.connectionEpoch,authorityGeneration,
      state.authenticated,kbSupported(state)]);
  }
  function historySource(id) {
    const key = historyContextKey();
    return (itemHistoryBinding === key ? items.find(item => item.id === id) : null)
      ?? (searchHistoryBinding === key ? searchHits.find(item => item.id === id) : null);
  }
  function historyButton(item) {
    if (!revisionQuerySupported() || !graphIsId(item?.id)) return null;
    const button = el(document,'button','','历史记录');
    button.type = 'button'; button.disabled = !loaded || !!busy || !historySource(item.id);
    button.setAttribute('data-history-item-id',item.id);
    button.onclick = () => selectHistory(item.id);
    return button;
  }
  async function selectHistory(id) {
    if (!kbSupported(state) || !revisionQuerySupported() || !loaded || busy || !graphIsId(id)) return false;
    const source = historySource(id);
    if (!source) return false;
    resetRevisionPager();
    historyItem = {id:source.id,title:text(source.title,source.id),revisions:[]};
    historyOrigin = 'summary'; historyBinding = historyContextKey();
    confidenceContext = {scope,sessionId:state.session?.id ?? null,itemId:id};
    revisionPaged = true;
    renderConfidenceHistory();
    $('settings-kb-history-section')?.scrollIntoView?.({block:'nearest'});
    return loadRevisionPage();
  }
  function revisionQuerySupported() {
    return !!state.authenticated && state.capabilities?.has?.(KB_REVISION_QUERY);
  }
  function resetRevisionPager() {
    revisionSequence++; revisionPage = null; revisionPaged = false;
    revisionBusy = false; revisionStatus = '';
    revisionDetail.clear();
  }
  function renderRevisionControls() {
    const supported = revisionQuerySupported();
    if (supported !== revisionCapability) {
      revisionCapability = supported;
      if (!supported && historyOrigin === 'summary') { confidenceContext = null; historyItem = null; historyBinding = null; }
      resetRevisionPager();
    }
    const controls = $('settings-kb-revision-pager');
    if (controls) controls.hidden = !supported || !historyItem || !confidenceContext;
    const blocked = !!busy || revisionBusy;
    const page = revisionPage;
    for (const [id, disabled] of [
      ['settings-kb-revision-read',blocked || !historyItem],
      ['settings-kb-revision-prev',blocked || !page || page.offset === 0],
      ['settings-kb-revision-next',blocked || !page || page.offset + page.limit >= page.total],
      ['settings-kb-revision-return',blocked || !revisionPaged || historyOrigin !== 'detail'],
    ]) { const button = $(id); if (button) button.disabled = !supported || disabled; }
    setHidden('settings-kb-revision-return',historyOrigin !== 'detail');
    setText('settings-kb-revision-read', revisionPaged ? '重新读取保留历史' : '读取保留历史');
    setText('settings-kb-revision-status', revisionStatus);
    let info = '详情快照只显示最近 20 条修订；可显式读取当前保留的其他记录。';
    if (revisionPaged && !page) info = revisionBusy ? '正在读取修订历史…' : '尚无可显示的分页记录。';
    if (page) {
      const r = page.retention;
      info = '当前保留 ' + page.total + ' 条修订，本页 '
        + (page.revisions.length ? (page.offset + 1) + '–' + (page.offset + page.revisions.length) : '0')
        + '；当前版本 ' + page.item_revision + '。'
        + (r.oldest_seq !== null ? '保留版本范围 ' + r.oldest_seq + '–' + r.newest_seq + '。' : '')
        + (r.complete_from_creation ? '记录覆盖从创建至当前版本。' : '部分历史已不在保留范围，不能据此还原全部演进。');
    }
    setText('settings-kb-revision-page-info', info);
    $('settings-kb-confidence-history')?.setAttribute('data-history-source', revisionPaged ? KB_REVISION_QUERY : 'kb.item.get');
  }
  function revisionPageValid(result, params) {
    if (!plain(result) || result.scope !== params.scope || result.item_id !== params.item_id
        || result.offset !== params.offset || result.limit !== params.limit
        || !Number.isSafeInteger(result.item_revision) || result.item_revision < 1
        || (params.expected_item_revision !== undefined && result.item_revision !== params.expected_item_revision)
        || !Number.isSafeInteger(result.total) || result.total < 0 || result.total > result.item_revision
        || result.projection !== 'revision_metadata' || result.consistency !== 'item_revision'
        || !Array.isArray(result.revisions)
        || result.revisions.length !== Math.max(0, Math.min(params.limit, result.total - params.offset))) return false;
    const r = result.retention;
    if (!plain(r) || !Number.isSafeInteger(r.configured_limit) || r.configured_limit < 1 || r.configured_limit > 1000
        || typeof r.complete_from_creation !== 'boolean') return false;
    if (result.total === 0) {
      if (r.oldest_seq !== null || r.newest_seq !== null || r.complete_from_creation) return false;
    } else {
      if (!Number.isSafeInteger(r.oldest_seq) || !Number.isSafeInteger(r.newest_seq)
          || r.oldest_seq < 1 || r.newest_seq < r.oldest_seq || r.newest_seq > result.item_revision
          || result.total > r.newest_seq - r.oldest_seq + 1
          || r.complete_from_creation !== (result.total === result.item_revision && r.oldest_seq === 1 && r.newest_seq === result.item_revision)) return false;
    }
    let previous = Infinity;
    const ids = new Set();
    for (const row of result.revisions) {
      if (!plain(row) || !graphIsId(row.id) || ids.has(row.id) || row.item_id !== params.item_id
          || !Number.isSafeInteger(row.seq) || row.seq < r.oldest_seq || row.seq > r.newest_seq || row.seq >= previous
          || confidenceNumber(row.confidence_before) === null || confidenceNumber(row.confidence_after) === null
          || typeof row.change_summary !== 'string' || row.change_summary.length > 8192
          || typeof row.actor !== 'string' || row.actor.length > 1024
          || typeof row.created_at !== 'string' || row.created_at.length > 128) return false;
      previous = row.seq; ids.add(row.id);
    }
    return true;
  }
  async function loadRevisionPage({offset = 0, expectedItemRevision, limit = 20} = {}) {
    if (!kbSupported(state) || historyBinding !== historyContextKey()) {
      renderConfidenceHistory(); return false;
    }
    if (!revisionQuerySupported() || !historyItem || !confidenceContext || busy || revisionBusy) return false;
    if (!Number.isSafeInteger(offset) || offset < 0 || offset > 1000000
        || !Number.isSafeInteger(limit) || limit < 1 || limit > 100
        || (offset > 0 && !Number.isSafeInteger(expectedItemRevision))) return false;
    const params = {scope, item_id:historyItem.id, offset, limit,
      ...(expectedItemRevision !== undefined ? {expected_item_revision:expectedItemRevision} : {})};
    const session = state.session?.id ?? null, authority = historyContextKey(), request = ++revisionSequence;
    revisionPaged = true; revisionPage = null; revisionBusy = true; revisionStatus = '正在读取修订历史…';
    renderConfidenceHistory();
    const current = () => request === revisionSequence && revisionPaged && revisionQuerySupported()
      && authority === historyContextKey() && historyBinding === authority
      && scope === params.scope && historyItem?.id === params.item_id && (state.session?.id ?? null) === session;
    try {
      const result = await rpc.call(KB_REVISION_QUERY, params);
      if (!current()) return false;
      if (!revisionPageValid(result, params)) throw new Error('修订响应与本次查询不一致');
      revisionPage = result; revisionStatus = '已读取保留历史；条目变更后请重新读取。';
      return true;
    } catch (error) {
      if (!current()) return false;
      revisionPage = null;
      revisionStatus = error?.data?.code === 'kb_revision_query_changed'
        ? '条目已变化，旧分页已清空，请重新读取保留历史。'
        : '修订历史读取失败：' + String(error?.message ?? error).slice(0, 300);
      return false;
    } finally {
      if (current()) { revisionBusy = false; renderConfidenceHistory(); }
    }
  }
  function moveRevisionPage(delta) {
    if (!revisionPage || revisionBusy || busy) return false;
    const offset = revisionPage.offset + delta * revisionPage.limit;
    if (offset < 0 || offset >= revisionPage.total) return false;
    return loadRevisionPage({offset, limit:revisionPage.limit, expectedItemRevision:revisionPage.item_revision});
  }

  function renderConfidenceHistory() {
    if (historyBinding !== null && historyBinding !== historyContextKey()) {
      confidenceContext = null; historyItem = null; historyBinding = null; resetRevisionPager();
    }
    renderRevisionControls();
    setHidden('settings-kb-history-section',!historyItem);
    setText('settings-kb-history-target',historyItem
      ? '历史条目：' + text(historyItem.title,historyItem.id) + ' · ' + historyItem.id + '。此区域只读；编辑内容以条目详情为准。'
      : '尚未选择历史条目。');
    revisionDetail.render();
    if ($('settings-kb-revisions')) $('settings-kb-revisions').hidden = historyOrigin === 'detail' && revisionPaged;
    const timeline = $('settings-kb-confidence-rows');
    const summaryNode = $('settings-kb-confidence-summary');
    const warning = $('settings-kb-confidence-warning');
    if (!timeline) return;
    timeline.replaceChildren();
    const currentSession = state.session?.id ?? null;
    if (!historyItem || !confidenceContext || confidenceContext.itemId !== historyItem.id
        || confidenceContext.scope !== scope || confidenceContext.sessionId !== currentSession) {
      if (summaryNode) summaryNode.textContent = '尚未选择当前上下文中的条目；不展示旧置信度历史。';
      if (warning) { warning.hidden = true; warning.textContent = ''; }
      return;
    }
    const revisions = revisionPaged ? (revisionPage?.revisions ?? []) : list(historyItem.revisions);
    if (revisionPaged && !revisions.length) {
      if (summaryNode) summaryNode.textContent = revisionPage ? '当前没有保留的修订记录。' : revisionStatus;
      if (warning) { warning.hidden = true; warning.textContent = ''; }
      return;
    }
    if (!revisions.length) {
      if (summaryNode) summaryNode.textContent = '置信度变化历史：当前返回为空（0 条 revisions）；有效记录 0 条 · 上升 0 · 下降 0 · 持平 0 · 当前返回记录净变化 不可得（无有效记录）。详情快照最多显示最近 20 条修订；不宣称全量历史。';
      if (warning) {
        warning.hidden = false;
        warning.textContent = '当前 revisions 为空；不把空结果当作全量历史。';
      }
      return;
    }
    // Sort a copy only; the existing revisions list/order and source array stay untouched.
    const ordered = revisions.slice().sort((a, b) => {
      const left = Number(a?.seq), right = Number(b?.seq);
      return Number.isFinite(left) && Number.isFinite(right) ? left - right : 0;
    });
    let valid = 0, up = 0, down = 0, flat = 0, invalid = 0, mismatched = 0, net = 0;
    for (const rev of ordered) {
      const li = el(document, 'li', 'card settings-kb-confidence-card');
      li.dataset.revSeq = text(rev?.seq, '');
      li.setAttribute('data-rev-seq', text(rev?.seq, ''));
      const itemMatches = rev?.item_id === historyItem.id;
      const before = confidenceNumber(rev?.confidence_before);
      const after = confidenceNumber(rev?.confidence_after);
      const available = itemMatches && before !== null && after !== null;
      if (!itemMatches) mismatched++;
      li.append(el(document, 'strong', '', 'rev ' + text(rev?.seq, '?') + ' · '
        + text(rev?.change_summary, '（无变更摘要）')));
      if (available) {
        const delta = after - before;
        valid++;
        net += delta;
        if (delta > 0) up++;
        else if (delta < 0) down++;
        else flat++;
        li.dataset.confidenceBefore = String(before);
        li.dataset.confidenceAfter = String(after);
        li.dataset.confidenceDelta = String(delta);
        li.setAttribute('data-confidence-before', String(before));
        li.setAttribute('data-confidence-after', String(after));
        li.setAttribute('data-confidence-delta', String(delta));
        li.append(el(document, 'p', 'settings-kb-confidence-change',
          'confidence：' + confidenceFixed(before) + ' → ' + confidenceFixed(after)
          + ' · delta ' + confidenceDelta(delta)));
        const direction = delta > 0 ? '上升' : delta < 0 ? '下降' : '持平';
        const meter = el(document, 'meter', 'settings-kb-confidence-meter',
          'after ' + confidenceFixed(after) + ' / 1.0000');
        meter.setAttribute('min', '0');
        meter.setAttribute('max', '1');
        meter.setAttribute('low', '0.33');
        meter.setAttribute('high', '0.67');
        meter.setAttribute('optimum', '1');
        meter.setAttribute('value', String(after));
        meter.setAttribute('role', 'meter');
        meter.setAttribute('aria-valuemin', '0');
        meter.setAttribute('aria-valuemax', '1');
        meter.setAttribute('aria-valuenow', String(after));
        meter.setAttribute('aria-valuetext', confidenceFixed(after) + '，' + direction);
        meter.setAttribute('aria-label', '置信度 after ' + confidenceFixed(after) + '，' + direction);
        li.append(meter);
      } else {
        invalid++;
        li.className = 'card settings-kb-confidence-card is-unavailable';
        li.append(el(document, 'p', 'notice settings-kb-confidence-unavailable',
          '置信度不可得：' + confidenceUnavailableReason(rev, historyItem.id) + '；未计入摘要，不伪造 0。'));
      }
      li.append(el(document, 'p', 'hint settings-kb-confidence-meta',
        'seq ' + text(rev?.seq, '?') + ' · actor ' + text(rev?.actor, '不可得')
        + ' · created_at ' + (formatLocalTime(rev?.created_at) ?? '不可得')));
      if (itemMatches && graphIsId(rev?.id) && state.capabilities?.has?.(REVISION_GET)) {
        const read = el(document, 'button', '', '查看保存的变更');
        read.type = 'button'; read.disabled = !!busy || revisionBusy;
        read.setAttribute('data-revision-detail-id', rev.id);
        read.onclick = () => revisionDetail.open(rev.id);
        li.append(read);
      }
      timeline.append(li);
    }
    if (summaryNode) {
      const netText = valid ? confidenceDelta(net) : '不可得（无有效记录）';
      summaryNode.textContent = '有效记录 ' + valid + ' 条 · 上升 ' + up + ' · 下降 ' + down
        + ' · 持平 ' + flat + (invalid ? ' · 不可得 ' + invalid + ' 条' : '')
        + ' · 当前返回记录净变化 ' + netText
        + (revisionPaged ? '。以上仅汇总本页置信度变化；保留范围见上方。'
          : '。详情快照最多显示最近 20 条修订；仅基于当前返回记录，不宣称全量历史。');
    }
    if (warning) {
      const allMissing = !mismatched && ordered.every(rev => !confidenceHasField(rev, 'confidence_before')
        && !confidenceHasField(rev, 'confidence_after'));
      if (mismatched) {
        warning.hidden = false;
        warning.textContent = '当前返回有 ' + mismatched + ' 行 revision.item_id 与选中条目不一致；这些行标记为不可得，未计入摘要。';
      } else if (allMissing) {
        warning.hidden = false;
        warning.textContent = '当前返回缺少 confidence_before/confidence_after（可能是旧 Core）；未将缺失值当作 0，也未计入摘要。';
      } else if (invalid) {
        warning.hidden = false;
        warning.textContent = '当前返回有 ' + invalid + ' 行 confidence 字段不可用；这些行标记为不可得，未计入摘要。';
      } else {
        warning.hidden = true;
        warning.textContent = '';
      }
    }
  }
  function incidentItemLabel(id) {
    const item = selected?.id === id
      ? selected
      : items.find(entry => entry.id === id) ?? null;
    if (!item) return text(id);
    const title = text(item.title, '') || text(item.id);
    return title + (item.status ? ' · ' + text(item.status) : '');
  }
  function incidentClassify(rel, selectedId) {
    if (!plain(rel) || !graphIsId(rel.id) || !graphIsId(rel.from_item_id) || !graphIsId(rel.to_item_id)) {
      return {available:false, reason:'关系行不是有效的 id/from_item_id/to_item_id UUID'};
    }
    const from = rel.from_item_id, to = rel.to_item_id;
    if (from === to) {
      return {available:false, id:rel.id, from, to, direction:text(rel.direction, '?'),
        reason:'自环端点异常（后端约束禁止 from_item_id === to_item_id）'};
    }
    if (from !== selectedId && to !== selectedId) {
      return {available:false, id:rel.id, from, to, direction:text(rel.direction, '?'),
        reason:'当前条目不是该关系的端点'};
    }
    if (!RELATION_DIRECTIONS.includes(rel.direction)) {
      return {available:false, id:rel.id, from, to, direction:text(rel.direction, '?'),
        reason:'存储 direction 未知'};
    }
    if (!RELATION_TYPES.includes(rel.relation_type)) {
      return {available:false, id:rel.id, from, to, direction:rel.direction,
        reason:'relation_type 未知'};
    }
    const storageRole = from === selectedId ? 'outgoing' : 'incoming';
    let logicalRole = storageRole;
    if (rel.direction === 'reverse') logicalRole = storageRole === 'outgoing' ? 'incoming' : 'outgoing';
    else if (rel.direction === 'bidirectional') logicalRole = 'bidirectional';
    return {available:true, id:rel.id, from, to, direction:rel.direction,
      storageRole, logicalRole, other:from === selectedId ? to : from};
  }
  function incidentLogicalText(rel, info) {
    const current = incidentItemLabel(selected.id), other = incidentItemLabel(info.other);
    if (info.logicalRole === 'incoming') return other + ' → ' + current;
    if (info.logicalRole === 'outgoing') return current + ' → ' + other;
    return current + ' ↔ ' + other;
  }
  function incidentEvidenceText(rel) {
    if (!Array.isArray(rel?.evidence_ids)) {
      return ['evidence IDs 不可得（响应缺少 evidence_ids 或不是数组）'];
    }
    const ids = rel.evidence_ids;
    if (!ids.length) return ['无 evidence ID'];
    const byId = new Map(list(selected?.evidence).map(ev => [text(ev?.id), ev]));
    return ids.map(id => {
      const key = text(id);
      const ev = byId.get(key);
      if (!ev) return key + '（未在当前条目 evidence 中内联）';
      return key + ' · kind ' + text(ev.kind, '?') + ' · locator ' + clipped(text(ev.locator, '?'), 300)
        + (ev.excerpt ? ' · excerpt ' + clipped(text(ev.excerpt), 300) : '');
    });
  }
  function clearIncidentProjection(message = '尚未选择当前上下文中的条目。') {
    const section = $('settings-kb-incidents');
    const listNode = $('settings-kb-relations');
    if (section) {
      section.setAttribute('data-incident-mode', 'snapshot');
      section.setAttribute('data-incident-source', 'kb.item.get');
      section.setAttribute('data-incident-returned', '0');
      section.setAttribute('data-incident-total', '');
      section.setAttribute('data-incident-offset', '0');
      section.setAttribute('data-incident-limit', '');
      section.setAttribute('data-incident-complete', 'degraded');
    }
    if (listNode) listNode.replaceChildren();
    const summaryNode = $('settings-kb-incident-summary');
    if (summaryNode) summaryNode.textContent = message;
    const warning = $('settings-kb-incident-warning');
    if (warning) { warning.hidden = true; warning.textContent = ''; }
  }
  function incidentQuerySupported() {
    return !!state?.authenticated && !!incidentQueryMethod();
  }
  function incidentQueryMethod() {
    if (!state?.authenticated) return null;
    if (state.capabilities?.has?.(KB_RELATION_QUERY)) return KB_RELATION_QUERY;
    return state.capabilities?.has?.(KB_INCIDENT_QUERY) ? KB_INCIDENT_QUERY : null;
  }
  function resetIncidentPager(message = '尚未选择当前上下文中的条目。') {
    incidentPageSequence++;
    incidentPageBusy = false;
    incidentPage = null;
    incidentPageAttempt = null;
    incidentMode = 'snapshot';
    incidentPageStatus = '';
    incidentFilters = {relation_type:null, direction:'all'};
    clearIncidentProjection(message);
    renderIncidentControls();
  }
  function incidentPageInfoText() {
    if (incidentMode !== 'paged') return '当前显示 kb.item.get 快照；读取分页关系以获取精确 total。';
    if (!incidentPage) {
      return incidentPageBusy ? '正在读取分页关系…' : '尚未读取分页关系。';
    }
    if (incidentPage.total === 0) return '共 0 条 · 当前页 0 条';
    if (incidentPage.offset >= incidentPage.total) {
      return 'offset ' + incidentPage.offset + ' 超出或位于 total ' + incidentPage.total + ' 之外；共 '
        + incidentPage.total + ' 条，请上一页或刷新。';
    }
    if (!incidentPage.returned) {
      return '当前页无记录 · 共 ' + incidentPage.total + ' 条 · offset ' + incidentPage.offset;
    }
    const first = incidentPage.offset + 1;
    const last = Math.min(incidentPage.offset + incidentPage.returned, incidentPage.total);
    const pages = Math.max(1, Math.ceil(incidentPage.total / incidentPage.limit));
    const page = Math.floor(incidentPage.offset / incidentPage.limit) + 1;
    const boundary = incidentNextBoundary(incidentPage);
    return '第 ' + first + '–' + last + ' / 共 ' + incidentPage.total + ' 条 · 当前页 '
      + incidentPage.returned + ' 条 · 第 ' + page + '/' + pages + ' 页'
      + (boundary ? '；' + boundary : '');
  }
  function renderIncidentControls() {
    const pager = $('settings-kb-incident-pager');
    if (!pager) return;
    const supported = incidentQuerySupported();
    pager.hidden = !supported || !selected || !incidentContext;
    const filtered = incidentQueryMethod() === KB_RELATION_QUERY;
    const filters = $('settings-kb-incident-filters');
    if (filters) filters.hidden = !filtered || pager.hidden;
    setText('settings-kb-incident-help', filtered
      ? '可按类型和逻辑方向查询直接关系。入向和出向均包含双向关系；翻页期间资料变化时请重新查询。'
      : '当前快照最多包含 200 条直接关系。读取分页关系可以继续查看更多；翻页期间资料变化时应刷新。');
    if (pager.hidden) return;
    const paged = incidentMode === 'paged';
    const blocked = !!busy || incidentPageBusy;
    const read = $('settings-kb-incident-read');
    const refresh = $('settings-kb-incident-refresh');
    const back = $('settings-kb-incident-return');
    const prev = $('settings-kb-incident-prev');
    const next = $('settings-kb-incident-next');
    const size = $('settings-kb-incident-page-size');
    if (read) {
      read.disabled = (paged && (!filtered || !!incidentPage)) || blocked || !incidentContext;
      read.textContent = filtered ? '查询关系' : '读取分页关系';
    }
    if (refresh) refresh.disabled = !paged || (!incidentPage && !incidentPageAttempt) || blocked;
    if (refresh) refresh.textContent = filtered ? '重新查询' : '刷新当前页';
    if (back) back.disabled = !paged || blocked;
    if (size) {
      size.disabled = blocked;
      size.value = String(incidentPageSize);
    }
    for (const [id, value] of [['settings-kb-incident-type', incidentFilters.relation_type ?? ''],
      ['settings-kb-incident-direction', incidentFilters.direction]]) {
      const input = $(id);
      if (input) { input.disabled = blocked || !filtered; input.value = value; }
    }
    const page = incidentPage;
    if (prev) prev.disabled = !paged || !page || blocked || page.offset <= 0;
    if (next) next.disabled = !paged || !page || blocked
      || page.limit <= 0 || page.offset + page.limit >= page.total
      || page.offset + page.limit > INCIDENT_MAX_OFFSET;
    setText('settings-kb-incident-page-info', incidentPageInfoText());
    setText('settings-kb-incident-page-status', incidentPageStatus);
  }
  function renderIncidents() {
    const section = $('settings-kb-incidents');
    const listNode = $('settings-kb-relations');
    if (!section || !listNode) return;
    const capability = incidentQueryMethod();
    if (capability !== incidentCapability) {
      incidentCapability = capability;
      incidentPageSequence++; incidentPage = null; incidentPageAttempt = null;
      incidentPageBusy = false; incidentMode = 'snapshot'; incidentPageStatus = '';
      incidentFilters = {relation_type:null, direction:'all'};
    }
    if (!selected || !incidentContext || incidentContext.itemId !== selected.id
        || incidentContext.scope !== scope || incidentContext.sessionId !== (state.session?.id ?? null)) {
      incidentMode = 'snapshot'; incidentPage = null; incidentPageAttempt = null;
      incidentPageBusy = false; incidentPageStatus = '';
      clearIncidentProjection();
      renderIncidentControls();
      return;
    }
    if (!incidentQuerySupported()) {
      if (incidentMode !== 'snapshot' || incidentPage) {
        incidentPageSequence++; incidentPage = null; incidentPageAttempt = null;
        incidentPageBusy = false;
      }
      incidentMode = 'snapshot'; incidentPageStatus = '';
      renderSnapshotIncidents();
      renderIncidentControls();
      return;
    }
    if (incidentMode === 'paged') {
      renderPagedIncidents();
      renderIncidentControls();
      return;
    }
    renderSnapshotIncidents();
    renderIncidentControls();
  }
  function renderSnapshotIncidents() {
    const section = $('settings-kb-incidents');
    const listNode = $('settings-kb-relations');
    if (!section || !listNode) return;
    listNode.replaceChildren();
    const summaryNode = $('settings-kb-incident-summary');
    const warning = $('settings-kb-incident-warning');
    const setState = (returned, complete, summary, warningText = '') => {
      section.setAttribute('data-incident-mode', 'snapshot');
      section.setAttribute('data-incident-source', 'kb.item.get');
      section.setAttribute('data-incident-returned', String(returned));
      section.setAttribute('data-incident-total', '');
      section.setAttribute('data-incident-offset', '0');
      section.setAttribute('data-incident-limit', '');
      section.setAttribute('data-incident-complete', complete);
      if (summaryNode) summaryNode.textContent = summary;
      if (warning) {
        warning.hidden = !warningText;
        warning.textContent = warningText;
      }
    };
    const raw = selected.relations;
    if (!Array.isArray(raw)) {
      setState(0, 'degraded', '当前 item.get 响应未提供 relations 数组；关系投影 degraded，不能当作无关系。',
        '当前响应缺少 relations 数组；未渲染、未删除，也不能声称没有关系。');
      return;
    }
    const returned = raw.length;
    if (returned > 200) {
      setState(returned, 'degraded', '当前 item.get 返回 ' + returned + ' 条关系，超过 200 条上限；关系投影 fail closed，没有渲染行或删除操作。',
        '返回数超过 200 条上限；不能证明完整，已 fail closed。');
      return;
    }
    const seenIds = new Set();
    let duplicate = false;
    for (const rel of raw) {
      if (!plain(rel) || typeof rel.id !== 'string' || !rel.id) continue;
      if (seenIds.has(rel.id)) duplicate = true;
      seenIds.add(rel.id);
    }
    if (duplicate) {
      setState(returned, 'degraded', '当前 item.get 返回 ' + returned + ' 条关系但含重复 relation id；关系投影 fail closed，没有渲染行或删除操作。',
        '检测到重复 relation id；不能证明端点集合无歧义，已 fail closed。');
      return;
    }
    const complete = returned === 200 ? 'possible_truncated' : 'snapshot';
    let storageIncoming = 0, storageOutgoing = 0, logicalIncoming = 0;
    let logicalOutgoing = 0, logicalBidirectional = 0, unavailable = 0;
    for (const rel of raw) {
      const info = incidentClassify(rel, selected.id);
      const li = el(document, 'li', 'card settings-kb-incident-row');
      if (info.available) {
        li.setAttribute('data-relation-id', info.id);
        li.setAttribute('data-stored-from', info.from);
        li.setAttribute('data-stored-to', info.to);
        li.setAttribute('data-direction', info.direction);
        li.setAttribute('data-storage-role', info.storageRole);
        li.setAttribute('data-logical-role', info.logicalRole);
        li.setAttribute('data-other-item-id', info.other);
        li.append(el(document, 'strong', '', text(rel.relation_type) + ' · ' + (info.logicalRole === 'incoming' ? '入边' : info.logicalRole === 'outgoing' ? '出边' : '双向（同时入/出）')));
        li.append(el(document, 'p', 'settings-kb-incident-role', '逻辑方向：' + incidentLogicalText(rel, info)));
        li.append(el(document, 'p', 'hint', '存储端点：' + info.from + '（' + incidentItemLabel(info.from) + '） → '
          + info.to + '（' + incidentItemLabel(info.to) + '） · direction ' + info.direction));
        li.append(el(document, 'p', 'hint', '其他条目：' + info.other + '（' + incidentItemLabel(info.other) + '）'));
        const confidence = typeof rel.confidence === 'number' && Number.isFinite(rel.confidence)
          && rel.confidence >= 0 && rel.confidence <= 1 ? rel.confidence.toFixed(4) : '不可得';
        li.append(el(document, 'p', 'hint', 'confidence：' + confidence));
        li.append(el(document, 'p', '', 'process：' + (rel.process_note ? clipped(text(rel.process_note), 2000) : '（空）')));
        li.append(el(document, 'p', '', 'structure：' + (rel.structure_note ? clipped(text(rel.structure_note), 2000) : '（空）')));
        for (const evidenceLine of incidentEvidenceText(rel)) {
          li.append(el(document, 'p', 'hint settings-kb-incident-evidence', 'evidence：' + evidenceLine));
        }
        if (info.storageRole === 'incoming') storageIncoming++; else storageOutgoing++;
        if (info.logicalRole === 'incoming') logicalIncoming++;
        else if (info.logicalRole === 'outgoing') logicalOutgoing++;
        else logicalBidirectional++;
        const remove = el(document, 'button', 'danger', '删除关系');
        remove.type = 'button'; remove.disabled = !!busy || incidentPageBusy || archived();
        remove.onclick = () => { if (archiveBlocked()) return; void removeRelation(rel.id); };
        li.append(remove);
      } else {
        unavailable++;
        li.setAttribute('data-logical-role', 'unavailable');
        li.append(el(document, 'strong', '', '关系不可用'));
        li.append(el(document, 'p', 'notice settings-kb-incident-unavailable', '不可用：' + info.reason
          + '；不计入正常入/出，不提供删除。'));
        if (plain(rel)) {
          li.append(el(document, 'p', 'hint', '存储字段：' + text(rel.from_item_id, '?') + ' → '
            + text(rel.to_item_id, '?') + ' · direction ' + text(rel.direction, '?')));
        }
      }
      listNode.append(li);
    }
    let summary = '当前 kb.item.get 返回 ' + returned + ' 条关系；存储：出边 ' + storageOutgoing
      + ' · 入边 ' + storageIncoming + '；逻辑：出边 ' + logicalOutgoing + ' · 入边 ' + logicalIncoming
      + ' · 双向 ' + logicalBidirectional + '；不可用 ' + unavailable + '。';
    if (!returned) summary += ' 当前快照无直接关系。';
    summary += returned === 200
      ? ' 已达 200 条上限，可能截断；不能声称完整。'
      : ' 未达 200 条上限；仅表示当前 item.get 快照，不是遍历/完整查询。';
    let warningText = '';
    if (returned === 200) warningText = '当前返回达到 200 条 item.get 直连关系上限；可能截断，不能声称完整。';
    if (unavailable) warningText += (warningText ? ' ' : '') + '有 ' + unavailable
      + ' 行端点/方向不可用；未计入正常入/出，也不提供删除。';
    setState(returned, complete, summary, warningText);
    if (!returned) {
      const empty = el(document, 'li', 'empty', '当前 item.get 快照无直接关系。');
      listNode.append(empty);
    }
  }
  function incidentPageValid(result, expectedScope, itemId, offset, limit, query = null) {
    if (!plain(result) || result.scope !== expectedScope || result.item_id !== itemId
        || result.offset !== offset || result.limit !== limit
        || !Number.isSafeInteger(result.total) || result.total < 0
        || !Number.isSafeInteger(result.offset) || result.offset < 0
        || !Number.isSafeInteger(result.limit) || result.limit < 1 || result.limit > 100
        || !Array.isArray(result.relations) || result.relations.length > result.limit) return null;
    if (query && (result.relation_type !== query.relation_type || result.direction !== query.direction
        || result.consistency !== 'scope_revision' || typeof result.snapshot !== 'string'
        || !/^[A-Za-z0-9_-]{1,2048}$/.test(result.snapshot)
        || (query.snapshot && result.snapshot !== query.snapshot))) return null;
    const expectedRows = result.offset >= result.total
      ? 0
      : Math.min(result.limit, result.total - result.offset);
    if (result.relations.length !== expectedRows) return null;
    const ids = new Set();
    let previous = null;
    for (const rel of result.relations) {
      const info = incidentClassify(rel, itemId);
      if (!info.available || typeof rel.created_at !== 'string' || !rel.created_at
          || ids.has(info.id)) return null;
      if (query && ((query.relation_type && rel.relation_type !== query.relation_type)
          || (query.direction !== 'all' && info.logicalRole !== query.direction
              && !(info.logicalRole === 'bidirectional' && ['incoming','outgoing'].includes(query.direction))))) return null;
      if (previous && (previous.created_at > rel.created_at
          || (previous.created_at === rel.created_at && previous.id > info.id))) return null;
      ids.add(info.id);
      previous = {created_at:rel.created_at, id:info.id};
    }
    return {offset:result.offset, limit:result.limit, total:result.total,
      returned:result.relations.length, relations:result.relations,
      snapshot:query ? result.snapshot : null, source:query ? KB_RELATION_QUERY : KB_INCIDENT_QUERY};
  }
  function renderPagedIncidents() {
    const section = $('settings-kb-incidents');
    const listNode = $('settings-kb-relations');
    if (!section || !listNode) return;
    listNode.replaceChildren();
    const summaryNode = $('settings-kb-incident-summary');
    const warning = $('settings-kb-incident-warning');
    const setState = (returned, total, offset, limit, complete, summary, warningText = '') => {
      section.setAttribute('data-incident-mode', 'paged');
      section.setAttribute('data-incident-source', incidentQueryMethod());
      section.setAttribute('data-incident-returned', String(returned));
      section.setAttribute('data-incident-total', total === null ? '' : String(total));
      section.setAttribute('data-incident-offset', offset === null ? '' : String(offset));
      section.setAttribute('data-incident-limit', limit === null ? '' : String(limit));
      section.setAttribute('data-incident-complete', complete);
      if (summaryNode) summaryNode.textContent = summary;
      if (warning) { warning.hidden = !warningText; warning.textContent = warningText; }
    };
    const page = incidentPage;
    if (!page) {
      const busy = incidentPageBusy;
      const text = busy ? '正在读取分页关系…' : (incidentPageStatus || '尚未读取分页关系。');
      setState(0, null, null, null, 'degraded', text,
        !busy && incidentPageStatus ? incidentPageStatus : '');
      return;
    }
    let storageIncoming = 0, storageOutgoing = 0, logicalIncoming = 0;
    let logicalOutgoing = 0, logicalBidirectional = 0;
    for (const rel of page.relations) {
      const info = incidentClassify(rel, selected.id);
      const li = el(document, 'li', 'card settings-kb-incident-row');
      li.setAttribute('data-relation-id', info.id);
      li.setAttribute('data-stored-from', info.from);
      li.setAttribute('data-stored-to', info.to);
      li.setAttribute('data-direction', info.direction);
      li.setAttribute('data-storage-role', info.storageRole);
      li.setAttribute('data-logical-role', info.logicalRole);
      li.setAttribute('data-other-item-id', info.other);
      li.append(el(document, 'strong', '', text(rel.relation_type) + ' · ' + (info.logicalRole === 'incoming'
        ? '入边' : info.logicalRole === 'outgoing' ? '出边' : '双向（同时入/出）')));
      li.append(el(document, 'p', 'settings-kb-incident-role', '逻辑方向：' + incidentLogicalText(rel, info)));
      li.append(el(document, 'p', 'hint', '存储端点：' + info.from + '（' + incidentItemLabel(info.from) + '） → '
        + info.to + '（' + incidentItemLabel(info.to) + '） · direction ' + info.direction));
      li.append(el(document, 'p', 'hint', '其他条目：' + info.other + '（' + incidentItemLabel(info.other) + '）'));
      const confidence = typeof rel.confidence === 'number' && Number.isFinite(rel.confidence)
        && rel.confidence >= 0 && rel.confidence <= 1 ? rel.confidence.toFixed(4) : '不可得';
      li.append(el(document, 'p', 'hint', 'confidence：' + confidence));
      li.append(el(document, 'p', '', 'process：' + (rel.process_note ? clipped(text(rel.process_note), 2000) : '（空）')));
      li.append(el(document, 'p', '', 'structure：' + (rel.structure_note ? clipped(text(rel.structure_note), 2000) : '（空）')));
      for (const evidenceLine of incidentEvidenceText(rel)) {
        li.append(el(document, 'p', 'hint settings-kb-incident-evidence', 'evidence：' + evidenceLine));
      }
      if (info.storageRole === 'incoming') storageIncoming++; else storageOutgoing++;
      if (info.logicalRole === 'incoming') logicalIncoming++;
      else if (info.logicalRole === 'outgoing') logicalOutgoing++;
      else logicalBidirectional++;
      const remove = el(document, 'button', 'danger', '删除关系');
      remove.type = 'button'; remove.disabled = !!busy || incidentPageBusy || archived();
      remove.onclick = () => { if (archiveBlocked()) return; void removeRelation(rel.id); };
      li.append(remove);
      listNode.append(li);
    }
    const returned = page.relations.length;
    const outOfRange = page.total > 0 && page.offset >= page.total;
    let summary = '分页来源 ' + KB_INCIDENT_QUERY + ' · 当前页返回 ' + returned + ' 条 · 共 ' + page.total + ' 条；存储：出边 '
      + storageOutgoing + ' · 入边 ' + storageIncoming + '；逻辑：出边 ' + logicalOutgoing
      + ' · 入边 ' + logicalIncoming + ' · 双向 ' + logicalBidirectional
      + '（当前页计数，不是全局方向总数）。';
    let warningText = '';
    if (page.total === 0) {
      summary = '分页来源 ' + KB_INCIDENT_QUERY + ' · 共 0 条 · 当前页 0 条；存储：出边 0 · 入边 0；逻辑：出边 0 · 入边 0 · 双向 0（当前页计数，不是全局方向总数）；该条目没有直接关系。';
      listNode.append(el(document, 'li', 'empty', '当前分页结果没有直接关系。'));
    } else if (outOfRange) {
      warningText = '当前 offset ' + page.offset + ' 超出或位于 total ' + page.total
        + ' 之外；没有自动跳页，请上一页或刷新。';
      listNode.append(el(document, 'li', 'empty', '当前页超出范围；请上一页或刷新。'));
    } else if (!returned) {
      summary = '分页来源 ' + KB_INCIDENT_QUERY + ' · 当前页为空 · 共 ' + page.total + ' 条；没有自动跳页。';
      listNode.append(el(document, 'li', 'empty', '当前页为空。'));
    }
    if (page.source === KB_RELATION_QUERY) {
      summary = '当前筛选共 ' + page.total + ' 条关系，本页 ' + returned + ' 条；逻辑入边 '
        + logicalIncoming + '、出边 ' + logicalOutgoing + '、双向 ' + logicalBidirectional + '。';
      if (!page.total) summary += ' 没有符合筛选的直接关系。';
      if (outOfRange) warningText = '本页没有关系，请返回上一页或重新查询。';
    }
    setState(returned, page.total, page.offset, page.limit, 'paged', summary, warningText);
  }
  async function loadIncidentPage({offset = 0, limit = incidentPageSize, snapshot = null} = {}) {
    if (!incidentQuerySupported() || !selected || !incidentContext || incidentPageBusy || busy) return false;
    if (!Number.isSafeInteger(offset) || offset < 0 || offset > INCIDENT_MAX_OFFSET
        || !Number.isSafeInteger(limit) || limit < 1 || limit > 100) return false;
    const method = incidentQueryMethod(), filtered = method === KB_RELATION_QUERY;
    if (filtered && offset > 0 && !snapshot) return false;
    const expectedScope = scope, expectedSession = state.session?.id ?? null, itemId = selected.id;
    const params = {scope:expectedScope, item_id:itemId, offset, limit,
      ...(filtered ? {...incidentFilters, ...(snapshot ? {snapshot} : {})} : {})};
    const request = ++incidentPageSequence;
    incidentMode = 'paged'; incidentPage = null; incidentPageBusy = true;
    incidentPageAttempt = {offset, limit}; incidentPageStatus = '正在读取分页关系…';
    renderIncidents();
    const stillPaged = () => request === incidentPageSequence && incidentMode === 'paged'
      && incidentQueryMethod() === method && state.authenticated && scope === expectedScope
      && (state.session?.id ?? null) === expectedSession && selected?.id === itemId;
    try {
      const result = await rpc.call(method, params);
      if (!stillPaged()) return false;
      const page = incidentPageValid(result, expectedScope, itemId, offset, limit, filtered ? params : null);
      if (!page) {
        incidentPage = null;
        incidentPageStatus = filtered ? '关系响应与本次查询不一致，请重新查询。'
          : '分页关系响应未通过 strict 校验；当前页已失败关闭，没有行或删除操作。';
        renderIncidents();
        return false;
      }
      incidentPage = page;
      incidentPageStatus = filtered ? '已读取关系；资料库变化后需要重新查询。' : '已读取分页关系（精确 total）。';
      renderIncidents();
      return true;
    } catch (error) {
      if (!stillPaged()) return false;
      incidentPage = null;
      incidentPageStatus = filtered && error?.data?.code === 'kb_relation_snapshot_changed'
        ? '资料库已变化，旧分页已清空，请重新查询。'
        : '分页关系读取失败：' + String(error?.message ?? error).slice(0, 700)
          + '；没有自动重试，也不会自动回退快照。';
      renderIncidents();
      return false;
    } finally {
      if (stillPaged()) { incidentPageBusy = false; renderIncidents(); }
    }
  }
  function readIncidentPage() {
    if (!incidentQuerySupported() || !selected || !incidentContext || incidentPageBusy || busy) return false;
    incidentMode = 'paged'; incidentPage = null; incidentPageStatus = '';
    return loadIncidentPage({offset:0, limit:incidentPageSize});
  }
  function incidentFiltersChanged() {
    if (incidentQueryMethod() !== KB_RELATION_QUERY) return false;
    if (busy || incidentPageBusy) { renderIncidentControls(); return false; }
    const type = value('settings-kb-incident-type'), direction = value('settings-kb-incident-direction');
    if ((type && !RELATION_TYPES.includes(type)) || !['all','incoming','outgoing','bidirectional'].includes(direction)) {
      renderIncidentControls(); return false;
    }
    incidentFilters = {relation_type:type || null, direction};
    incidentPageSequence++; incidentPage = null; incidentMode = 'paged';
    incidentPageAttempt = {offset:0, limit:incidentPageSize};
    incidentPageStatus = '筛选已变化，请查询关系。';
    renderIncidents();
    return true;
  }
  function refreshIncidentPage() {
    if (!incidentQuerySupported() || incidentMode !== 'paged' || incidentPageBusy || busy) return false;
    const page = incidentPage ?? incidentPageAttempt;
    if (!page) return false;
    return loadIncidentPage({offset:incidentQueryMethod() === KB_RELATION_QUERY ? 0 : page.offset, limit:page.limit});
  }
  function returnIncidentSnapshot() {
    if (!incidentQuerySupported() || incidentPageBusy || busy) return false;
    incidentPageSequence++; incidentPage = null; incidentPageAttempt = null;
    incidentPageBusy = false; incidentMode = 'snapshot'; incidentPageStatus = '';
    renderIncidents();
    return true;
  }
  function incidentPagePrev() {
    if (!incidentPage || incidentPageBusy || busy || incidentPage.offset <= 0) return false;
    return loadIncidentPage({offset:Math.max(0, incidentPage.offset - incidentPage.limit), limit:incidentPage.limit, snapshot:incidentPage.snapshot});
  }
  function incidentPageNext() {
    if (!incidentPage || incidentPageBusy || busy) return false;
    const nextOffset = incidentPage.offset + incidentPage.limit;
    if (nextOffset >= incidentPage.total) return false;
    const boundary = incidentNextBoundary(incidentPage);
    if (boundary) {
      incidentPageStatus = boundary;
      renderIncidentControls();
      return false;
    }
    return loadIncidentPage({offset:nextOffset, limit:incidentPage.limit, snapshot:incidentPage.snapshot});
  }
  function incidentPageSizeChanged() {
    if (busy || incidentPageBusy) {
      const size = $('settings-kb-incident-page-size');
      if (size) size.value = String(incidentPageSize);
      return false;
    }
    const next = Number(value('settings-kb-incident-page-size'));
    if (!INCIDENT_PAGE_SIZES.includes(next)) return false;
    incidentPageSize = next;
    if (incidentMode === 'paged' && !incidentPageBusy) {
      return loadIncidentPage({offset:0, limit:next});
    }
    renderIncidentControls();
    return true;
  }
  function auditIsUuid(value) {
    return typeof value === 'string'
      && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value);
  }
  function auditActionValid(value) {
    return typeof value === 'string' && value.length > 0 && bytes(value) <= 128
      && /^[a-z0-9._-]+$/.test(value);
  }
  function auditSupported() {
    return !!state?.authenticated && !!state?.capabilities?.has?.(KB_AUDIT_QUERY);
  }
  function auditDetailSupported() {
    return !!state?.authenticated && !!state?.capabilities?.has?.(KB_AUDIT_GET);
  }
  function auditActorFilterSupported() {
    return !!state?.authenticated && !!state?.capabilities?.has?.(KB_AUDIT_ACTOR_FILTER);
  }
  function auditActorRaw() {
    return auditActorFilterSupported() ? value('settings-kb-audit-actor') : '';
  }
  function auditActorValid(raw) {
    return raw === '' || (Array.from(raw).length <= 128 && bytes(raw) <= 512);
  }
  function auditDetailActionSupported(action) {
    return ['proposal.create','proposal.approve','proposal.reject','scope.archive','scope.restore'].includes(action);
  }
  function clearAuditDetailState(message = '') {
    auditDetailSequence++;
    auditDetail = null; auditDetailBusy = false; auditDetailStatus = message;
  }
  function auditFilterValues() {
    const itemId = value('settings-kb-audit-item-id').trim();
    const action = value('settings-kb-audit-action').trim();
    if (itemId && !auditIsUuid(itemId)) {
      return {ok:false, message:'item_id 过滤必须是 UUID；未发送审计 RPC，也不会自动授权、重试或回退。'};
    }
    if (action && !auditActionValid(action)) {
      return {ok:false, message:'action 过滤仅允许 1–128 字节的 ASCII 小写字母、数字、点、下划线和连字符；已拒绝发送，且不回显无效输入。'};
    }
    const actor = auditActorRaw();
    if (actor !== '' && !auditActorValid(actor)) {
      return {ok:false, message:'actor 过滤必须非空且最多 128 个 Unicode scalar values / 512 UTF-8 bytes；原样精确匹配，已拒绝发送，且不回显 actor。'};
    }
    return {ok:true, itemId:itemId || null, action:action || null, actor:actor === '' ? null : actor};
  }
  function auditPageSizeNow() {
    const next = Number(value('settings-kb-audit-page-size'));
    return AUDIT_PAGE_SIZES.includes(next) ? next : auditPageSize;
  }
  function auditSectionState(mode, page, returned) {
    const details = $('settings-kb-audit-details');
    if (!details) return;
    details.setAttribute('data-audit-mode', mode);
    details.setAttribute('data-audit-source', KB_AUDIT_QUERY);
    details.setAttribute('data-audit-returned', String(returned));
    details.setAttribute('data-audit-total', page ? String(page.total) : '');
    details.setAttribute('data-audit-offset', page ? String(page.offset) : '');
    details.setAttribute('data-audit-limit', page ? String(page.limit) : '');
    details.setAttribute('data-audit-complete', page ? 'paged' : 'degraded');
    details.setAttribute('data-audit-filter-item-id', page?.itemId ?? '');
    details.setAttribute('data-audit-filter-action', page?.action ?? '');
    details.setAttribute('data-audit-filter-actor', page?.actor ?? '');
    details.setAttribute('data-audit-actor-filter', auditActorFilterSupported() ? '1' : '0');
  }
  function auditMessageText(page, returned) {
    const filters = [];
    if (page.itemId) filters.push('item_id=' + page.itemId + '（精确相等；不代表该条目完整历史）');
    if (page.action) filters.push('action=' + page.action);
    if (page.actor !== null) filters.push('actor=' + clipped(page.actor, 300)
      + '（精确相等、区分大小写、不 trim、不做模糊搜索）');
    let message = '审计来源 ' + KB_AUDIT_QUERY + ' · 当前页返回 ' + returned + ' 条 · 共 ' + page.total
      + ' 条；只读六字段（id / operation_id / item_id / action / actor / created_at），不含内容、摘要或原始结果。';
    message += filters.length
      ? ' 过滤：' + filters.join(' · ') + '。'
      : ' 未设置过滤（全部 action 与 item_id；relation.create/delete 仅记录起点端点，部分 action 的 item_id 为 null）。';
    if (page.total === 0) message += ' 当前过滤没有匹配记录。';
    return message;
  }
  function auditPageInfoText() {
    if (auditBusy) return '正在读取审计元数据…';
    const page = auditPage;
    if (!page) return auditStatus || auditMessage;
    if (page.offset > 0 && page.offset >= page.total) {
      return 'offset ' + page.offset + ' 超出或位于 total ' + page.total + ' 之外；共 '
        + page.total + ' 条，请上一页或刷新。没有自动跳页。';
    }
    if (page.total === 0) return '共 0 条 · 当前页 0 条';
    if (!page.returned) return '当前页无记录 · 共 ' + page.total + ' 条 · offset ' + page.offset;
    const first = page.offset + 1;
    const last = Math.min(page.offset + page.returned, page.total);
    const pages = Math.max(1, Math.ceil(page.total / page.limit));
    const current = Math.floor(page.offset / page.limit) + 1;
    const boundary = auditNextBoundary(page);
    return '第 ' + first + '–' + last + ' / 共 ' + page.total + ' 条 · 当前页 '
      + page.returned + ' 条 · 第 ' + current + '/' + pages + ' 页' + (boundary ? '；' + boundary : '');
  }
  function renderAuditRows(rows) {
    const listNode = $('settings-kb-audits');
    if (!listNode) return;
    listNode.replaceChildren();
    for (const row of rows) {
      const li = el(document, 'li', 'card settings-kb-audit-row');
      li.setAttribute('data-audit-id', row.id);
      li.setAttribute('data-audit-action', row.action);
      li.setAttribute('data-audit-actor', row.actor);
      if (row.operation_id !== null) li.setAttribute('data-audit-operation-id', row.operation_id);
      if (row.item_id !== null) li.setAttribute('data-audit-item-id', row.item_id);
      li.setAttribute('data-audit-created-at', row.created_at);
      li.append(el(document, 'strong', '', row.action));
      li.append(el(document, 'p', 'hint', 'created_at：' + (formatLocalTime(row.created_at) ?? clipped(text(row.created_at), 80))));
      li.append(el(document, 'p', 'hint', 'actor：' + clipped(text(row.actor), 300)));
      li.append(el(document, 'p', 'hint', 'id：' + row.id));
      li.append(el(document, 'p', 'hint', 'operation_id：'
        + (row.operation_id === null ? 'null（可空）' : row.operation_id)));
      li.append(el(document, 'p', 'hint', 'item_id：' + (row.item_id === null
        ? 'null（该审计操作没有条目端点）'
        : row.item_id + '（精确过滤，不代表该条目完整历史）')));
      if (auditDetailSupported() && auditDetailActionSupported(row.action)) {
        const open = el(document, 'button', '', '打开审核记录');
        open.type = 'button'; open.disabled = !!busy || auditBusy || auditDetailBusy;
        open.onclick = () => void openAuditDetail(row);
        li.append(open);
      } else if (auditDetailSupported()) {
        li.append(el(document, 'p', 'hint', 'v1 仅支持五类 proposal/scope 记录；此 action 无详情，不发送 kb.audit.get。'));
      }
      listNode.append(li);
    }
    if (!rows.length) listNode.append(el(document, 'li', 'empty', '当前页没有审计元数据。'));
  }
  function auditNonNilUuid(value) {
    return auditIsUuid(value) && !/^0{8}-0{4}-0{4}-0{4}-0{12}$/i.test(value);
  }
  function auditDetailResultValid(action, result) {
    if (!plain(result) || bytes(JSON.stringify(result)) > 65536) return false;
    const keys = Object.keys(result).sort().join(',');
    const ids = (names) => names.every(name => auditNonNilUuid(result[name]));
    const positive = (names) => names.every(name => Number.isSafeInteger(result[name]) && result[name] > 0);
    if (action === 'proposal.create') {
      return keys === 'base_revision,candidate_digest,proposal_id,status,target_item_id'
        && ids(['proposal_id','target_item_id'])
        && (result.base_revision === null || (Number.isSafeInteger(result.base_revision) && result.base_revision >= 0))
        && /^[0-9a-f]{64}$/.test(result.candidate_digest) && result.status === 'pending_review';
    }
    if (action === 'proposal.approve') {
      return keys === 'applied_revision,proposal_id,proposal_revision,target_item_id'
        && ids(['proposal_id','target_item_id']) && positive(['proposal_revision','applied_revision']);
    }
    if (action === 'proposal.reject') {
      return keys === 'proposal_id,revision,target_item_id'
        && ids(['proposal_id','target_item_id']) && positive(['revision']);
    }
    if (action === 'scope.archive' || action === 'scope.restore') {
      return keys === 'archived,changed'
        && typeof result.archived === 'boolean' && typeof result.changed === 'boolean';
    }
    return false;
  }
  function auditDetailValid(result, expected) {
    if (!plain(result) || Object.keys(result).sort().join(',') !== 'audit,digest,digest_coverage,integrity,result,scope'
        || result.scope !== expected.scope || result.integrity !== 'verified'
        || !/^[0-9a-f]{64}$/.test(result.digest)
        || JSON.stringify(result.digest_coverage) !== JSON.stringify(['action','scope_id','item_id','actor','result','scope'])) return null;
    const row = result.audit;
    if (!plain(row) || Object.keys(row).sort().join(',') !== 'action,actor,created_at,id,item_id,operation_id'
        || !auditNonNilUuid(row.id) || row.id.toLowerCase() !== expected.row.id.toLowerCase()
        || row.action !== expected.row.action || row.actor !== expected.row.actor
        || row.created_at !== expected.row.created_at) return null;
    for (const field of ['operation_id','item_id']) {
      const before = expected.row[field], after = row[field];
      if (before === null ? after !== null
        : !auditNonNilUuid(after) || after.toLowerCase() !== before.toLowerCase()) return null;
    }
    if (!auditDetailActionSupported(row.action) || !auditDetailResultValid(row.action, result.result)) return null;
    return {row, result:result.result, digest:result.digest, scope:result.scope, sessionId:expected.sessionId};
  }
  async function openAuditDetail(row) {
    if (!auditSupported() || !auditDetailSupported() || busy || auditBusy || auditDetailBusy
        || !plain(row) || !auditNonNilUuid(row.id) || !auditDetailActionSupported(row.action)) return false;
    const expected = {row, scope, sessionId:state.session?.id ?? null};
    const request = ++auditDetailSequence;
    auditDetail = null; auditDetailBusy = true; auditDetailStatus = '正在读取单条审核记录…';
    renderAudit();
    const stillCurrent = () => request === auditDetailSequence && auditSupported() && auditDetailSupported()
      && state.authenticated && scope === expected.scope && (state.session?.id ?? null) === expected.sessionId;
    try {
      const result = await rpc.call(KB_AUDIT_GET, {scope:expected.scope, id:row.id});
      if (!stillCurrent()) return false;
      const detail = auditDetailValid(result, expected);
      if (!detail) {
        auditDetail = null;
        auditDetailStatus = '审核详情响应未通过 exact row/result/digest_coverage 校验；已失败关闭，不会重试或回退。';
        renderAudit();
        return false;
      }
      auditDetail = detail;
      auditDetailStatus = '已读取并校验单条审核记录；完整性声明仅限固定 digest_coverage。';
      renderAudit();
      return true;
    } catch (error) {
      if (!stillCurrent()) return false;
      auditDetail = null;
      auditDetailStatus = '审核详情读取失败：' + String(error?.message ?? error).slice(0, 700)
        + '；没有自动重试、自动授权或回退。';
      renderAudit();
      return false;
    } finally {
      if (stillCurrent()) { auditDetailBusy = false; renderAudit(); }
    }
  }
  function reloadAuditDetail() {
    if (!auditDetail || auditDetailBusy || busy || auditBusy) return false;
    return openAuditDetail(auditDetail.row);
  }
  function renderAuditDetail() {
    const box = $('settings-kb-audit-detail');
    if (!box) return;
    const available = auditSupported() && auditDetailSupported();
    box.hidden = !available || (!auditDetail && !auditDetailBusy && !auditDetailStatus);
    if (!available) return;
    const meta = auditDetail ? 'id：' + auditDetail.row.id + ' · action：' + clipped(auditDetail.row.action, 128)
      + ' · operation_id：' + text(auditDetail.row.operation_id, 'null')
      + ' · item_id：' + text(auditDetail.row.item_id, 'null')
      + ' · actor：' + clipped(auditDetail.row.actor, 300)
      + ' · created_at：' + (formatLocalTime(auditDetail.row.created_at) ?? clipped(auditDetail.row.created_at, 80)) : '';
    setText('settings-kb-audit-detail-meta', meta);
    setText('settings-kb-audit-detail-integrity', auditDetail
      ? 'integrity=verified 仅表示 action / scope_id / item_id / actor / result / scope 与 legacy digest 一致；id / operation_id / created_at 不在 digest 内。这不是防伪签名，也不证明 active 当前状态、提案仍待审或记录仍对应现有条目。'
      : '仅五类 proposal/scope 记录支持详情；验证范围不包括 id、operation_id、created_at 或 active 当前状态。');
    setText('settings-kb-audit-detail-digest', auditDetail ? 'digest：' + auditDetail.digest : '');
    const result = $('settings-kb-audit-detail-result');
    if (result) result.replaceChildren(auditDetail
      ? boundedPre(document, clipped(json(auditDetail.result), 12000), 'settings-prompt-view')
      : boundedPre(document, '', 'settings-prompt-view'));
    const statusNode = $('settings-kb-audit-detail-status');
    if (statusNode) {
      statusNode.textContent = auditDetailStatus;
      statusNode.className = 'status' + (/失败|未通过|拒绝/.test(auditDetailStatus) ? ' is-error' : auditDetail ? ' is-ok' : '');
    }
    const reload = $('settings-kb-audit-reload-detail');
    if (reload) {
      reload.hidden = !auditDetail;
      reload.disabled = !auditDetail || auditDetailBusy || !!busy || auditBusy;
      reload.onclick = () => void reloadAuditDetail();
    }
  }
  function renderAuditControls() {
    const details = $('settings-kb-audit-details');
    if (!details || details.hidden) return;
    const blocked = !!busy || auditBusy;
    const page = auditPage;
    const read = $('settings-kb-audit-read');
    const refresh = $('settings-kb-audit-refresh');
    const prev = $('settings-kb-audit-prev');
    const next = $('settings-kb-audit-next');
    const size = $('settings-kb-audit-page-size');
    const item = $('settings-kb-audit-item-id');
    const action = $('settings-kb-audit-action');
    const actor = $('settings-kb-audit-actor');
    if (read) read.disabled = blocked;
    if (refresh) refresh.disabled = blocked || (!page && !auditAttempt);
    if (prev) prev.disabled = blocked || !page || page.offset <= 0;
    if (next) next.disabled = blocked || !page || page.limit <= 0
      || page.offset + page.limit >= page.total
      || page.offset + page.limit > AUDIT_MAX_OFFSET;
    if (size) { size.disabled = blocked; size.value = String(auditPageSize); }
    if (item) item.disabled = blocked;
    if (action) action.disabled = blocked;
    if (actor) actor.disabled = blocked || !auditActorFilterSupported();
    setText('settings-kb-audit-page-info', auditPageInfoText());
    setText('settings-kb-audit-status', auditStatus);
    const statusNode = $('settings-kb-audit-status');
    if (statusNode) statusNode.className = 'status' + (/失败|未通过|无效|错误|拒绝|必须|仅允许/.test(auditStatus) ? ' is-error' : '');
  }
  function renderAudit() {
    const details = $('settings-kb-audit-details');
    const listNode = $('settings-kb-audits');
    if (!details) return;
    // Keep the actor bit current for direct render() as well as syncSession().
    // Only loss invalidates state; restoring the optional capability preserves
    // an ordinary unfiltered list-only page and re-arms a future loss.
    const actorCapabilityBefore = auditCapabilitySignature.endsWith(':1');
    const actorCapabilityNow = auditActorFilterSupported();
    if (actorCapabilityBefore !== actorCapabilityNow) {
      auditCapabilitySignature = auditCapabilitySignature.slice(0, -1) + (actorCapabilityNow ? '1' : '0');
      if (!actorCapabilityNow) {
        auditSequence++; auditPage = null; auditAttempt = null; auditBusy = false;
        clearAuditDetailState();
        auditStatus = 'actor 过滤能力已不可用；当前页、attempt、详情和 actor 输入已清除，需显式刷新。';
        auditMessage = 'actor 过滤能力已不可用；没有保留失效页面，也不会发送 actor。';
      } else if (auditStatus.startsWith('actor 过滤能力已不可用')) {
        // Do not leave a stale loss warning after a direct capability restore.
        // Only replace our own message; unrelated RPC/validation errors stay.
        auditStatus = 'actor 过滤能力已恢复；请显式读取（不会自动查询）。';
        auditMessage = auditStatus;
      }
    }
    if (!auditSupported()) {
      details.hidden = true;
      const actorField = $('settings-kb-audit-actor-field');
      if (actorField) actorField.hidden = true;
      setValue('settings-kb-audit-actor', '');
      if (listNode) listNode.replaceChildren();
      if (auditPage || auditAttempt || auditBusy) {
        auditSequence++; auditPage = null; auditAttempt = null; auditBusy = false;
      }
      if (auditDetail || auditDetailBusy || auditDetailStatus) clearAuditDetailState();
      auditStatus = '';
      auditMessage = '当前 Core 未声明 kb.audit.list 能力；审计元数据不可用，且不会发送审计 RPC。';
      auditSectionState('hidden', null, 0);
      setText('settings-kb-audit-summary', '当前 Core 未声明 kb.audit.list 能力；整个审计元数据区隐藏，且不会发送审计 RPC。');
      setText('settings-kb-audit-page-info', '');
      setText('settings-kb-audit-status', '');
      const warning = $('settings-kb-audit-warning');
      if (warning) { warning.hidden = true; warning.textContent = ''; }
      return;
    }
    details.hidden = false;
    const actorField = $('settings-kb-audit-actor-field');
    if (actorField) actorField.hidden = !auditActorFilterSupported();
    if (!actorCapabilityNow) setValue('settings-kb-audit-actor', '');
    if (!auditDetailSupported() && (auditDetail || auditDetailBusy || auditDetailStatus)) clearAuditDetailState();
    const currentSession = state.session?.id ?? null;
    if (auditPage && (auditPage.scope !== scope || auditPage.sessionId !== currentSession)) {
      auditSequence++; auditPage = null; auditAttempt = null; auditBusy = false;
      clearAuditDetailState();
      auditStatus = 'scope 或会话已变化；旧审计结果已丢弃，需显式重新读取。';
    }
    const mode = auditBusy ? 'loading' : auditPage ? 'paged' : auditStatus ? 'error' : 'idle';
    auditSectionState(mode, auditPage, auditPage ? auditPage.returned : 0);
    if (listNode) {
      if (auditPage) renderAuditRows(auditPage.audits);
      else {
        listNode.replaceChildren();
        listNode.append(el(document, 'li', 'empty',
          auditBusy ? '正在读取审计元数据…' : (auditMessage || '尚未读取审计元数据。')));
      }
    }
    setText('settings-kb-audit-summary', auditPage
      ? auditMessageText(auditPage, auditPage.returned)
      : (auditBusy ? '正在读取审计元数据…' : auditMessage));
    const warning = $('settings-kb-audit-warning');
    let warningText = '';
    if (auditPage && auditPage.offset > 0 && auditPage.offset >= auditPage.total) {
      warningText = '当前 offset ' + auditPage.offset + ' 超出或位于 total ' + auditPage.total
        + ' 之外；没有自动跳页或重试，请上一页或刷新。';
    }
    if (warning) { warning.hidden = !warningText; warning.textContent = warningText; }
    renderAuditControls();
    renderAuditDetail();
  }
  function auditPageValid(result, expected) {
    if (!plain(result)) return null;
    if (Object.keys(result).sort().join(',') !== 'audits,limit,offset,scope,total') return null;
    if (result.scope !== expected.scope) return null;
    if (!Number.isSafeInteger(result.total) || result.total < 0) return null;
    if (!Number.isSafeInteger(result.offset) || result.offset !== expected.offset
        || result.offset < 0 || result.offset > AUDIT_MAX_OFFSET) return null;
    if (!Number.isSafeInteger(result.limit) || result.limit !== expected.limit
        || result.limit < 1 || result.limit > 100) return null;
    if (!Array.isArray(result.audits) || result.audits.length > result.limit) return null;
    const expectedRows = result.offset >= result.total
      ? 0
      : Math.min(result.limit, result.total - result.offset);
    if (result.audits.length !== expectedRows) return null;
    const ids = new Set();
    let previous = null;
    for (const row of result.audits) {
      if (!plain(row)) return null;
      if (Object.keys(row).sort().join(',') !== 'action,actor,created_at,id,item_id,operation_id') return null;
      if (!auditIsUuid(row.id)) return null;
      if (row.operation_id !== null && !auditIsUuid(row.operation_id)) return null;
      if (row.item_id !== null && !auditIsUuid(row.item_id)) return null;
      if (!auditActionValid(row.action)) return null;
      if (expected.itemId !== null && (row.item_id === null
          || row.item_id.toLowerCase() !== expected.itemId.toLowerCase())) return null;
      if (expected.action !== null && row.action !== expected.action) return null;
      if (typeof row.actor !== 'string') return null;
      if (expected.actor !== null && row.actor !== expected.actor) return null;
      if (typeof row.created_at !== 'string' || !row.created_at) return null;
      const id = row.id.toLowerCase();
      if (ids.has(id)) return null;
      ids.add(id);
      if (previous && (previous.created_at < row.created_at
          || (previous.created_at === row.created_at && previous.id < id))) return null;
      previous = {created_at:row.created_at, id};
    }
    return {scope:result.scope, total:result.total, offset:result.offset, limit:result.limit,
      returned:result.audits.length, audits:result.audits,
      itemId:expected.itemId, action:expected.action, actor:expected.actor, sessionId:expected.sessionId};
  }
  function resetAudit(message = '尚未读取审计元数据。', {resetInputs = false} = {}) {
    auditSequence++;
    clearAuditDetailState();
    auditPage = null; auditAttempt = null; auditBusy = false;
    auditStatus = ''; auditMessage = message;
    if (resetInputs) {
      setValue('settings-kb-audit-item-id', '');
      setValue('settings-kb-audit-action', '');
      setValue('settings-kb-audit-actor', '');
      auditPageSize = AUDIT_DEFAULT_PAGE_SIZE;
      setValue('settings-kb-audit-page-size', String(AUDIT_DEFAULT_PAGE_SIZE));
    }
    renderAudit();
  }
  function auditFiltersChanged() {
    if (busy) { renderAudit(); return false; }
    // Invalidate any in-flight audit response even when auditBusy is true: a
    // changed actor/filter must never allow the old response to repopulate a
    // page that no longer matches the input. No RPC is issued here.
    auditSequence++;
    clearAuditDetailState();
    auditPage = null; auditAttempt = null; auditBusy = false;
    auditStatus = '';
    auditMessage = '过滤条件已变更；下一次读取从 offset 0 开始（不会自动查询，也不做本地过滤）。';
    renderAudit();
    return true;
  }
  function auditPageSizeChanged() {
    if (busy || auditBusy) {
      const size = $('settings-kb-audit-page-size');
      if (size) size.value = String(auditPageSize);
      return false;
    }
    const next = Number(value('settings-kb-audit-page-size'));
    if (!AUDIT_PAGE_SIZES.includes(next)) {
      const size = $('settings-kb-audit-page-size');
      if (size) size.value = String(auditPageSize);
      return false;
    }
    if (next !== auditPageSize) {
      auditPageSize = next;
      auditSequence++;
      clearAuditDetailState();
      auditPage = null; auditAttempt = null;
      auditStatus = '';
      auditMessage = '每页条数已改为 ' + next + '；下一次读取从 offset 0 开始（不会自动查询）。';
    }
    renderAudit();
    return true;
  }
  async function loadAuditPage({offset = 0, limit = auditPageSize, itemId = null, action = null,
    actor = null} = {}) {
    if (!auditSupported() || auditBusy || busy) return false;
    if (!Number.isSafeInteger(offset) || offset < 0 || offset > AUDIT_MAX_OFFSET) return false;
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > 100) return false;
    if (itemId !== null && !auditIsUuid(itemId)) return false;
    if (action !== null && !auditActionValid(action)) return false;
    if (actor !== null && (typeof actor !== 'string' || actor === '' || !auditActorValid(actor))) return false;
    if (actor !== null && !auditActorFilterSupported()) return false;
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    clearAuditDetailState();
    const request = ++auditSequence;
    auditBusy = true; auditPage = null; auditStatus = '正在读取审计元数据…';
    auditAttempt = {offset, limit, itemId, action, actor};
    auditMessage = '正在读取审计元数据…';
    renderAudit();
    const params = {scope:expectedScope, offset, limit};
    if (itemId !== null) params.item_id = itemId;
    if (action !== null) params.action = action;
    if (actor !== null) params.actor = actor;
    const stillCurrent = () => request === auditSequence && auditSupported() && state.authenticated
      && scope === expectedScope && (state.session?.id ?? null) === expectedSession;
    try {
      const result = await rpc.call(KB_AUDIT_QUERY, params);
      if (!stillCurrent()) return false;
      const page = auditPageValid(result, {scope:expectedScope, itemId, action, actor, offset, limit,
        sessionId:expectedSession});
      if (!page) {
        auditPage = null;
        auditStatus = '审计元数据响应未通过 strict 校验；已失败关闭，没有渲染行，也不会重试或回退。';
        auditMessage = '审计元数据响应未通过 strict 校验；未渲染任何行。';
        renderAudit();
        return false;
      }
      auditPage = page;
      auditStatus = '已读取审计元数据（精确 total；只读六字段）。';
      auditMessage = auditMessageText(page, page.returned);
      renderAudit();
      return true;
    } catch (error) {
      if (!stillCurrent()) return false;
      auditPage = null;
      auditStatus = '审计元数据读取失败：' + String(error?.message ?? error).slice(0, 700)
        + '；没有自动重试、自动授权或自动回退。';
      auditMessage = '审计元数据读取失败；未渲染任何行。';
      renderAudit();
      return false;
    } finally {
      if (stillCurrent()) { auditBusy = false; renderAudit(); }
    }
  }
  function readAuditPage() {
    if (!auditSupported() || auditBusy || busy) return false;
    const filters = auditFilterValues();
    if (!filters.ok) {
      auditPage = null; auditAttempt = null;
      auditStatus = filters.message;
      auditMessage = '过滤条件无效；未发送审计 RPC。';
      renderAudit();
      return false;
    }
    const limit = auditPageSizeNow();
    auditPageSize = limit;
    return loadAuditPage({offset:0, limit, itemId:filters.itemId, action:filters.action, actor:filters.actor});
  }
  function refreshAuditPage() {
    if (!auditSupported() || auditBusy || busy || !auditAttempt) return false;
    return loadAuditPage({...auditAttempt});
  }
  function auditPagePrev() {
    if (!auditPage || auditBusy || busy || auditPage.offset <= 0) return false;
    return loadAuditPage({offset:Math.max(0, auditPage.offset - auditPage.limit),
      limit:auditPage.limit, itemId:auditPage.itemId, action:auditPage.action, actor:auditPage.actor});
  }
  function auditPageNext() {
    if (!auditPage || auditBusy || busy) return false;
    const nextOffset = auditPage.offset + auditPage.limit;
    if (nextOffset >= auditPage.total) return false;
    const boundary = auditNextBoundary(auditPage);
    if (boundary) {
      auditStatus = boundary;
      renderAuditControls();
      return false;
    }
    return loadAuditPage({offset:nextOffset, limit:auditPage.limit,
      itemId:auditPage.itemId, action:auditPage.action, actor:auditPage.actor});
  }
  function renderDetail() {
    const box = $('settings-kb-item-detail');
    if (!selected) {
      if (box) box.hidden = true;
      setText('settings-kb-item-detail-json', '');
      for (const id of ['settings-kb-evidence','settings-kb-revisions']) $(id)?.replaceChildren();
      renderConfidenceHistory(); clearIncidentProjection(); return;
    }
    if (box) box.hidden = false;
    setText('settings-kb-item-detail-json', json(selected));
    const evidence = $('settings-kb-evidence'); if (evidence) {
      evidence.replaceChildren();
      if (!list(selected.evidence).length) evidence.append(el(document, 'li', 'empty', '无 evidence。'));
      for (const ev of list(selected.evidence)) {
        const li = el(document, 'li', 'card');
        li.append(el(document, 'strong', '', text(ev.kind) + ' · ' + text(ev.locator)));
        if (ev.excerpt) li.append(el(document, 'p', '', ev.excerpt));
        li.append(el(document, 'p', 'hint', 'id：' + ev.id + ' · captured：' + (formatLocalTime(ev.captured_at) ?? text(ev.captured_at))));
        const remove = el(document, 'button', 'danger', '移除 evidence');
        remove.type = 'button'; remove.disabled = archived();
        remove.onclick = () => { if (archiveBlocked()) return; void removeEvidence(ev.id); };
        li.append(remove); evidence.append(li);
      }
    }
    renderIncidents();
    const revisions = $('settings-kb-revisions'); if (revisions) {
      revisions.replaceChildren();
      if (!list(selected.revisions).length) revisions.append(el(document, 'li', 'empty', '无修订记录（或未读取）。'));
      for (const rev of list(selected.revisions)) {
        const li = el(document, 'li', 'card');
        li.append(el(document, 'strong', '', 'rev ' + text(rev.seq) + ' · ' + text(rev.change_summary)));
        li.append(el(document, 'p', 'hint', 'id：' + rev.id + ' · ' + (formatLocalTime(rev.created_at) ?? '不可得') + ' · actor ' + text(rev.actor)));
        revisions.append(li);
      }
    }
    renderConfidenceHistory();
    if (selected) {
      setValue('settings-kb-item-title', selected.title);
      setValue('settings-kb-item-body', selected.body);
      setValue('settings-kb-item-process', selected.process);
      setValue('settings-kb-item-structure', selected.structure);
      setValue('settings-kb-item-relation', selected.relation_summary);
      setValue('settings-kb-item-confidence', selected.confidence);
      setValue('settings-kb-item-status', selected.status);
      setValue('settings-kb-item-category', selected.category_id);
      setValue('settings-kb-item-tags', tagIdsForInput(selected.tags));
      setValue('settings-kb-item-labels', list(selected.related_labels).join(', '));
    }
  }
  function graphMethod() {
    return state.capabilities?.has?.(KB_GRAPH) ? KB_GRAPH : 'kb.relation.list';
  }
  function graphReadContext() {
    return JSON.stringify([scope,selected?.id,state.session?.id,state.epoch,state.connectionEpoch,
      authorityGeneration,graphMethod(),
      ...(graphMethod() === KB_GRAPH ? GRAPH_TYPES.filter(type => graphTypes.has(type)) : [])]);
  }
  function filteredGraphValid(result, types) {
    if (result.projection !== 'topology' || result.consistency !== 'read_transaction'
        || bytes(JSON.stringify(result)) > 512 * 1024
        || JSON.stringify(result.relation_types) !== JSON.stringify(types)
        || !plain(result.limits) || result.limits.nodes !== 64 || result.limits.edges !== 200
        || result.limits.examined_relations !== 4096
        || !Number.isSafeInteger(result.examined_relations) || result.examined_relations < result.edges.length
        || result.examined_relations > 4096 || !plain(result.truncation)
        || !Number.isSafeInteger(result.depth_boundary_nodes) || result.depth_boundary_nodes < 0
        || result.depth_boundary_nodes > result.nodes.length) return false;
    const cut = result.truncation;
    if (['node_limit','edge_limit','work_limit'].some(key => typeof cut[key] !== 'boolean')
        || result.within_depth_complete !== !(cut.node_limit || cut.edge_limit || cut.work_limit)
        || (cut.node_limit && result.nodes.length !== 64) || (cut.edge_limit && result.edges.length !== 200)
        || (cut.work_limit && result.examined_relations !== 4096)) return false;
    for (const node of result.nodes) {
      if (typeof node.title !== 'string' || bytes(node.title) > 1024 || !['draft','active'].includes(node.status)
          || !Number.isSafeInteger(node.revision) || node.revision < 1 || confidenceNumber(node.confidence) === null) return false;
    }
    for (const edge of result.edges) {
      if (!types.includes(edge.relation_type) || edge.from_item_id === edge.to_item_id || confidenceNumber(edge.confidence) === null) return false;
    }
    const reachable = new Set([result.item_id]);
    for (let depth = 0; depth < result.depth; depth++) {
      const prior = new Set(reachable);
      for (const edge of result.edges) {
        if (edge.direction !== 'reverse' && prior.has(edge.from_item_id)) reachable.add(edge.to_item_id);
        if (edge.direction !== 'forward' && prior.has(edge.to_item_id)) reachable.add(edge.from_item_id);
      }
    }
    return result.nodes.every(node => reachable.has(node.id));
  }

  function graphIsId(value) {
    return typeof value === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value);
  }
  function graphLabel(node) { return text(node?.title, '') || text(node?.id, '未命名'); }
  function graphCurrent(request, expectedScope, expectedSession, itemId, context) {
    return request === graphSequence && kbSupported(state) && scope === expectedScope
      && context === graphReadContext()
      && (state.session?.id ?? null) === expectedSession && (selected?.id ?? null) === itemId;
  }
  function graphFilterTypes() {
    const checked = new Set();
    for (const type of GRAPH_TYPES) {
      const node = $('settings-kb-graph-type-' + type);
      if (!node || node.checked !== false) checked.add(type);
    }
    return checked;
  }
  function graphFilteredEdges(source) {
    return list(source?.edges).filter(edge => graphTypes.has(edge.relation_type));
  }
  function graphValidate(result, expectedScope, itemId, depth) {
    if (!plain(result) || result.scope !== expectedScope || result.item_id !== itemId || result.depth !== depth) return false;
    if (!Array.isArray(result.nodes) || !Array.isArray(result.edges)) return false;
    if (result.nodes.length > GRAPH_MAX_NODES || result.edges.length > GRAPH_MAX_EDGES) return false;
    const nodeIds = new Set();
    for (const node of result.nodes) {
      if (!plain(node) || !graphIsId(node.id) || nodeIds.has(node.id)) return false;
      nodeIds.add(node.id);
    }
    if (!nodeIds.has(itemId)) return false;
    const edgeIds = new Set();
    for (const edge of result.edges) {
      if (!plain(edge) || !graphIsId(edge.id) || edgeIds.has(edge.id)) return false;
      if (!graphIsId(edge.from_item_id) || !graphIsId(edge.to_item_id)) return false;
      if (!nodeIds.has(edge.from_item_id) || !nodeIds.has(edge.to_item_id)) return false;
      if (!GRAPH_TYPES.includes(edge.relation_type) || !['forward','reverse','bidirectional'].includes(edge.direction)) return false;
      edgeIds.add(edge.id);
    }
    return true;
  }
  function graphSvg(name, attributes = {}) {
    const node = typeof document.createElementNS === 'function'
      ? document.createElementNS('http://www.w3.org/2000/svg', name)
      : document.createElement(name);
    for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, String(value));
    return node;
  }
  function renderGraph() {
    if (graphCapability !== graphMethod() || (graphBinding !== null && graphBinding !== graphReadContext())) {
      graphCapability = graphMethod(); graphBinding = null; graphSequence++; graphBusy = false; graph = null;
      setText('settings-kb-graph-status','关系图上下文或能力已变化，请显式重新读取。');
    }
    setText('settings-kb-graph-type-help',graphMethod() === KB_GRAPH
      ? '关系类型在服务端遍历前筛选；修改后请显式刷新。'
      : '当前 Core 仅支持客户端类型过滤；不能由过滤后的图判断完整关系。');
    const section = $('settings-kb-graph-details');
    if (section) section.hidden = !kbSupported(state);
    const available = kbSupported(state) && !!selected && !graphBusy;
    for (const id of ['settings-kb-graph-open', 'settings-kb-graph-refresh']) {
      const node = $(id); if (node) node.disabled = !available;
    }
    const svgHost = $('settings-kb-graph-svg');
    const nodesHost = $('settings-kb-graph-nodes');
    const edgesHost = $('settings-kb-graph-edges');
    if (!graph) {
      if (svgHost) svgHost.replaceChildren();
      if (nodesHost) nodesHost.replaceChildren();
      if (edgesHost) edgesHost.replaceChildren();
      setText('settings-kb-graph-meta', selected ? '尚未读取该条目的关系图；请显式打开或刷新。' : '先选择条目，再打开只读关系图。');
      return;
    }
    const visibleEdges = graphFilteredEdges(graph);
    const nodes = list(graph.nodes), edges = list(graph.edges);
    const byId = new Map(nodes.map(node => [node.id, node]));
    const root = byId.get(graph.item_id) ?? nodes[0];
    setText('settings-kb-graph-meta', '根：' + graphLabel(root) + ' · depth ' + text(graph.depth)
      + ' · nodes ' + nodes.length + ' · edges ' + visibleEdges.length + ' / ' + edges.length
      + '（类型过滤 ' + [...graphTypes].join('、') + '）'
      + (graph.projection === 'topology'
        ? '。' + (graph.within_depth_complete ? '所选深度内完整。' : '结果有省略：'
          + [['node_limit','节点上限'],['edge_limit','关系上限'],['work_limit','遍历预算']]
            .filter(([key]) => graph.truncation[key]).map(([,label]) => label).join('、') + '。')
          + '深度边界上有 ' + graph.depth_boundary_nodes + ' 个节点仍有未展开关系。'
          + '节点下方显示三要素摘要；完整字段与证据请打开条目。'
        : '。当前 Core 未提供截断信息，不能将此图当作完整关系。'));
    if (svgHost) {
      const svg = graphSvg('svg', {viewBox:'0 0 720 420', role:'img', 'aria-label':'只读关系图'});
      const defs = graphSvg('defs');
      const arrow = graphSvg('marker',{id:'kb-graph-arrow',viewBox:'0 0 10 10',refX:'9',refY:'5',
        markerWidth:'7',markerHeight:'7',orient:'auto-start-reverse'});
      arrow.append(graphSvg('path',{d:'M 0 0 L 10 5 L 0 10 z',fill:'context-stroke'}));
      defs.append(arrow); svg.append(defs);
      const centerX = 360, centerY = 210;
      const positions = new Map();
      positions.set(root.id, {x:centerX, y:centerY});
      const others = nodes.filter(node => node.id !== root.id);
      const radius = others.length ? Math.min(170, 80 + others.length * 5) : 0;
      others.forEach((node, index) => {
        const angle = (Math.PI * 2 * index) / Math.max(1, others.length) - Math.PI / 2
          + (others.length === 2 ? Math.PI / 6 : 0);
        positions.set(node.id, {x:centerX + Math.cos(angle) * radius, y:centerY + Math.sin(angle) * radius});
      });
      const pairs = new Map();
      for (const edge of visibleEdges) {
        const key = [edge.from_item_id,edge.to_item_id].sort().join(':');
        if (!pairs.has(key)) pairs.set(key,[]);
        pairs.get(key).push(edge.id);
      }
      for (const edge of visibleEdges) {
        const from = positions.get(edge.from_item_id), to = positions.get(edge.to_item_id);
        if (!from || !to) continue;
        const dx = to.x - from.x, dy = to.y - from.y, length = Math.hypot(dx,dy) || 1;
        const fromGap = edge.from_item_id === root.id ? 29 : 24, toGap = edge.to_item_id === root.id ? 29 : 24;
        const pairIds = [edge.from_item_id,edge.to_item_id].sort();
        const pair = pairs.get(pairIds.join(':')), index = pair.indexOf(edge.id);
        const sign = edge.from_item_id === pairIds[0] ? 1 : -1;
        const nx = -dy / length * sign, ny = dx / length * sign;
        const midX = (from.x + to.x) / 2, midY = (from.y + to.y) / 2;
        const t = Math.max(0,Math.min(1,((centerX-from.x)*dx+(centerY-from.y)*dy)/(length*length)));
        const distance = Math.hypot(from.x+t*dx-centerX,from.y+t*dy-centerY);
        const fraction = pair.length > 1 ? index / (pair.length-1) : 0.5;
        const spread = Math.min(48,(pair.length-1)*14);
        let bend = (fraction*2-1)*spread;
        if (edge.from_item_id !== root.id && edge.to_item_id !== root.id && distance < 65) {
          const away = (centerX-midX)*nx+(centerY-midY)*ny > 0 ? -1 : 1;
          bend = away*(90+fraction*Math.min(60,(pair.length-1)*20));
        }
        const x1 = from.x + dx/length*fromGap, y1 = from.y + dy/length*fromGap;
        const x2 = to.x - dx/length*toGap, y2 = to.y - dy/length*toGap;
        const line = graphSvg('path', {d:'M '+x1+' '+y1+' Q '+(midX+nx*bend)+' '+(midY+ny*bend)+' '+x2+' '+y2,
          class:'settings-kb-graph-edge type-' + edge.relation_type, 'data-edge-id':edge.id,
          'data-logical-direction':edge.direction});
        if (edge.direction !== 'reverse') line.setAttribute('marker-end','url(#kb-graph-arrow)');
        if (edge.direction !== 'forward') line.setAttribute('marker-start','url(#kb-graph-arrow)');
        svg.append(line);
      }
      for (const node of nodes) {
        const position = positions.get(node.id);
        const group = graphSvg('g', {class:'settings-kb-graph-node' + (node.id === root.id ? ' is-root' : ''),
          role:'button', tabindex:'0', 'aria-label':'打开条目 ' + graphLabel(node), 'data-node-id':node.id});
        const circle = graphSvg('circle', {cx:position.x, cy:position.y, r:node.id === root.id ? 25 : 20});
        group.append(circle);
        const label = graphSvg('text', {x:position.x, y:position.y + 4});
        label.textContent = clipped(graphLabel(node), 28);
        group.append(label);
        group.setAttribute('title', clipped(graphLabel(node), 512));
        group.addEventListener('click', () => void selectItem(node.id));
        group.addEventListener('keydown', event => {
          if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); void selectItem(node.id); }
        });
        svg.append(group);
      }
      svgHost.replaceChildren(svg);
    }
    if (nodesHost) {
      nodesHost.replaceChildren();
      for (const node of nodes) {
        const li = el(document, 'li', 'card settings-kb-graph-node-row');
        li.append(el(document, 'strong', '', (node.id === root.id ? '根 · ' : '') + clipped(graphLabel(node), 120)));
        li.append(el(document, 'p', 'hint', 'id：' + node.id + ' · status ' + text(node.status, '?')
          + ' · revision ' + text(node.revision, '?')));
        appendReadSummary(document, li, node);
        const open = el(document, 'button', '', '打开条目');
        open.type = 'button'; open.onclick = () => void selectItem(node.id);
        li.append(open); nodesHost.append(li);
      }
    }
    if (edgesHost) {
      edgesHost.replaceChildren();
      if (!visibleEdges.length) edgesHost.append(el(document, 'li', 'empty', '当前类型过滤没有边。'));
      for (const edge of visibleEdges) {
        const from = byId.get(edge.from_item_id), to = byId.get(edge.to_item_id);
        const li = el(document, 'li', 'card settings-kb-graph-edge-row');
        li.append(el(document, 'strong', '', text(edge.relation_type) + ' · ' + text(edge.direction)));
        li.append(el(document, 'p', 'hint', 'from：' + edge.from_item_id + '（' + clipped(graphLabel(from), 80)
          + '）→ to：' + edge.to_item_id + '（' + clipped(graphLabel(to), 80) + '）'));
        li.append(el(document,'p','hint','逻辑方向：' + (edge.direction === 'reverse'
          ? graphLabel(to) + ' → ' + graphLabel(from)
          : graphLabel(from) + (edge.direction === 'bidirectional' ? ' ↔ ' : ' → ') + graphLabel(to))));
        if (edge.process_note) li.append(el(document, 'p', '', 'process：' + clipped(edge.process_note, 2000)));
        if (edge.structure_note) li.append(el(document, 'p', '', 'structure：' + clipped(edge.structure_note, 2000)));
        edgesHost.append(li);
      }
    }
  }
  function resetGraphState(message = '') {
    graphSequence++; graphBusy = false; graph = null; graphBinding = null; graphStatusMessage = message;
    setText('settings-kb-graph-status', message);
    renderGraph();
  }
  async function loadGraph() {
    if (!kbSupported(state)) { setGraphStatus('当前 Core 未声明完整本知识库能力。', 'is-error'); return false; }
    if (!selected) { setGraphStatus('请先选择条目。', 'is-error'); return false; }
    if (graphBusy) return false;
    const itemId = selected.id, expectedScope = scope, expectedSession = state.session?.id ?? null;
    const depth = value('settings-kb-graph-depth') === '2' ? 2 : 1;
    graphTypes = graphFilterTypes();
    const method = graphMethod(), context = graphReadContext();
    const types = GRAPH_TYPES.filter(type => graphTypes.has(type));
    const request = ++graphSequence; graphBinding = context;
    graphBusy = true; graph = null; graphStatusMessage = '';
    renderGraph(); setGraphStatus('正在读取关系图（只读）… 不会自动重试。');
    try {
      const result = await rpc.call(method, {scope:expectedScope,item_id:itemId,depth,
        ...(method === KB_GRAPH ? {relation_types:types} : {})});
      if (!graphCurrent(request, expectedScope, expectedSession, itemId, context)) return false;
      if (!graphValidate(result, expectedScope, itemId, depth)
          || (method === KB_GRAPH && !filteredGraphValid(result, types))) {
        graph = null; graphBusy = false; renderGraph();
        setGraphStatus('关系图响应未通过 scope/item/depth/数组/ID/悬挂边/上限校验；已失败关闭。', 'is-error');
        return false;
      }
      graph = result; graphDepth = depth; graphBusy = false; renderGraph();
      setGraphStatus('已读取关系图；节点和边均来自 Core，点击节点会在同 scope 选择条目。', 'is-ok');
      return true;
    } catch (error) {
      if (!graphCurrent(request, expectedScope, expectedSession, itemId, context)) return false;
      graph = null; graphBusy = false; renderGraph();
      setGraphStatus((proposalErrorText(error) ?? String(error?.message ?? error)).slice(0, 700) + '；关系图已关闭，没有自动重试。', 'is-error');
      return false;
    } finally {
      if (graphCurrent(request, expectedScope, expectedSession, itemId, context)) { graphBusy = false; renderGraph(); }
    }
  }
  function setGraphStatus(value, kind = '') {
    graphStatusMessage = value;
    setText('settings-kb-graph-status', value);
    const node = $('settings-kb-graph-status');
    if (node) node.className = 'status' + (kind ? ' ' + kind : '');
  }
  function mergeGroupsSupported() { return mergeExplicitSupported() && summary?.merge_update_modes?.includes('primary_groups_v1') === true; }
  function mergeExplicitSupported() {
    return mergeReadSupported() && Array.isArray(summary?.merge_update_modes)
      && summary.merge_update_modes.includes('explicit_v1');
  }
  function mergeForeignSupported() {
    return mergeReadSupported() && state.capabilities?.has?.(MERGE_SOURCES) && state.capabilities?.has?.(MERGE_SOURCE_ITEMS)
      && summary?.merge_source_modes?.includes?.('cross_workspace_v1');
  }
  function mergeForeignParams() { const source=foreignSource.snapshot().selected; return source ? {source_workspace_id:source.workspace_id} : {}; }
  function mergeSourceArchived() { const source=foreignSource.snapshot().selected; return source ? source.kb_archived || source.lifecycle === 'archived' : archived(); }
  function mergeMappingSources() { const foreign=foreignSource.snapshot(); return foreign.selected ? foreign.readGranted ? foreign.items : [] : itemHistoryBinding === historyContextKey() ? items : []; }
  function invalidateMergeSource(message) {
    sourceAuthorityGeneration++;
    const update=mergeUpdateEnabled, explicit=mergeExplicitEnabled, grouped=mergeGroupedEnabled, archivedChoice=mergeSourceOpted();
    resetMergeState(message);
    mergeUpdateEnabled=update; mergeExplicitEnabled=explicit; mergeGroupedEnabled=grouped;
    mergeSourceEnabled=archivedChoice; mergeSourceBinding=archivedChoice ? mergeSourceKey() : null;
    renderMerge();
  }
  function renderForeignSource() {
    const foreign=foreignSource.snapshot(), supported=mergeForeignSupported(), selected=foreign.selected;
    setHidden('settings-kb-merge-workspace',!supported && !selected);
    const choose=$('settings-kb-merge-workspace-choice');
    if (choose) {
      const prior=choose.value; choose.replaceChildren();choose.append(option('','当前工作区'));
      const rows=[...foreign.sources]; if (selected && !rows.some(row=>row.workspace_id===selected.workspace_id)) rows.push(selected);
      for (const row of rows) choose.append(option(row.workspace_id,row.workspace_dir+' · '+row.workspace_id));
      choose.value=rows.some(row=>row.workspace_id===prior) ? prior : selected?.workspace_id ?? '';
      choose.disabled=(!supported && !selected) || !!foreign.busy || !!mergeBusy || !!mergeBarrier || !!mergeApplyInFlight || mappingDraft.snapshot().busy;
    }
    for (const [nodeId,disabled] of [
      ['settings-kb-merge-workspace-read',!supported || !!foreign.busy],
      ['settings-kb-merge-workspace-next',!supported || !!foreign.busy || !foreign.next],
      ['settings-kb-merge-workspace-select',(!supported && !selected) || !!foreign.busy || !!mergeBusy || !!mergeBarrier || !!mergeApplyInFlight || mergeApplyUncertain || mergeJobReloadRequired || mappingDraft.snapshot().busy],
      ['settings-kb-merge-workspace-grant',!supported || !!foreign.busy || !selected || !foreign.selectedCurrent || foreign.readGranted],
      ['settings-kb-merge-workspace-revoke',!!foreign.busy || !foreign.readGranted],
      ['settings-kb-merge-workspace-items',!foreign.ready || !!foreign.busy || mergeModeLocked()],
      ['settings-kb-merge-workspace-items-prev',!foreign.ready || !!foreign.busy || mergeModeLocked() || !foreign.page || foreign.page.offset===0],
      ['settings-kb-merge-workspace-items-next',!foreign.ready || !!foreign.busy || mergeModeLocked() || !Number.isSafeInteger(foreign.page?.next_offset)],
    ]) { const node=$(nodeId);if(node)node.disabled=disabled; }
    setHidden('settings-kb-merge-workspace-items-panel',!selected || !mergeExplicitEnabled);
    setText('settings-kb-merge-workspace-selected',selected ? '当前来源：'+selected.workspace_dir+' · '+selected.workspace_id
      +(foreign.selectedCurrent ? '' : '（待重新核对）')+'；'+(foreign.readGranted ? '读取已授权' : '读取未授权') : '当前来源：当前工作区');
    setText('settings-kb-merge-workspace-status',!supported && selected ? '当前 Core 不支持其他工作区来源；已保留选择，可明确选择当前工作区。' : foreign.message);
    setText('settings-kb-merge-workspace-page',foreign.page ? '来源条目 '+(foreign.page.offset+1)+'–'+(foreign.page.offset+foreign.items.length)+' / '+foreign.page.total : '尚未读取来源条目元数据。');
  }
  function mergeSourceSupported() {
    return mergeReadSupported() && Array.isArray(summary?.merge_source_modes) && summary.merge_source_modes.includes('archived_v1');
  }
  function mergeSourceKey() { return JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,foreignSource.snapshot().selected?.workspace_id]); }
  function mergeSourceOpted() { return mergeSourceEnabled && mergeSourceSupported() && mergeSourceBinding === mergeSourceKey(); }
  function mergeJobSourceValid(job) {
    const foreign=foreignSource.snapshot().selected, policy=job?.selection?.source_policy;
    if (foreign && (job?.source_scope_id!==foreign.source_scope_id || (policy && policy.workspace_id!==foreign.workspace_id))) return false;
    return policy===undefined || validSourcePolicy(policy,job?.source_scope_id);
  }
  function mergeJobAllowsArchive(job = mergeJob) { return mergeSourceSupported() && mergeJobSourceValid(job) && job?.selection?.source_policy?.allow_archived_source===true; }
  function mergeSourceRequestCurrent() {
    if (!foreignSource.ready()) { setMergeStatus('请先核对已选择的来源并确认独立读取权限；不会切回当前工作区。','is-error'); return false; }
    if (!mergeSourceEnabled || mergeSourceOpted()) return true;
    setMergeStatus('来源选择的上下文或能力已变化，请刷新后重新选择。','is-error'); return false;
  }
  function mergeWriteBlocked(action) {
    if (!loaded || !mergeSourceRequestCurrent()) return true;
    const allowed = action === 'plan' ? mergeSourceOpted()
      : action === 'cancel' ? mergeSourceOpted() || mergeJobAllowsArchive() : mergeJobAllowsArchive();
    if (!mergeSourceArchived() || allowed) return false;
    setMergeStatus('来源已归档；请明确选择归档来源后重新预览和生成计划。普通编辑仍为只读。','is-error'); return true;
  }
  function setMergeSourceEnabled(next) {
    if (!loaded || !mergeSourceSupported() || mergeBusy || mappingDraft.snapshot().busy || mergeBarrier || mergeApplyInFlight
        || mergeApplyUncertain || mergeJobReloadRequired || (mergeJob && ['applying','partial'].includes(mergeJob.status))) return false;
    if (next === mergeSourceEnabled && (!next || mergeSourceOpted())) return true;
    mergeSourceEnabled = next; mergeSourceBinding = next ? mergeSourceKey() : null;
    mappingDraft.reset(); mappingDraftChanged();
    setMergeStatus(next ? '已选择允许归档来源，请重新预览。源内容和归档状态保持不变。' : '已关闭归档来源，请重新预览。');
    renderMerge(); return true;
  }
  function mergeModeLocked() {
    return !loaded || !foreignSource.ready() || (mergeSourceArchived() && !mergeSourceOpted()) || !!mergeBusy || !!mergeBarrier || !!mergeApplyInFlight
      || mergeApplyUncertain || mergeJobReloadRequired
      || (!!mergeJob && ['applying','partial'].includes(mergeJob.status));
  }
  function mappingDraftChanged() {
    mergeSequence++; mergePreview = null; mergePlan = null; mergeJob = null;
  }
  function setMergeExplicitEnabled(next) {
    if ((next && !mergeExplicitSupported()) || mergeModeLocked() || mappingDraft.snapshot().busy) return false;
    if (mergeExplicitEnabled === next) return true;
    mappingDraftChanged(); mergeExplicitEnabled = next; mergeUpdateEnabled = false; mergeGroupedEnabled = false;
    mappingDraft.reset();
    setMergeStatus(next ? '请明确选择源条目和已有目标，再预览变更。' : '已关闭目标选择，请重新预览。');
    renderMerge(); return true;
  }
  function setMergeGroupedEnabled(next) {
    if ((next && !mergeGroupsSupported()) || !mergeExplicitEnabled || mergeModeLocked() || mappingDraft.snapshot().busy) return false;
    if (mergeGroupedEnabled === next) return true;
    mergeGroupedEnabled=next; mappingDraft.reset();mappingDraftChanged();
    setMergeStatus(next ? '已开启同批多源合并；选择来源和目标后，为每个目标明确指定主来源。' : '已关闭同批多源合并，请重新选择映射。');
    renderMerge();return true;
  }
  function mappingReplyValid(result, request) {
    if (!validMappingSelection(result?.selection, request) || !validTargetChanges(result?.target_changes, request)
        || !Array.isArray(result?.source_snapshot?.items)) return false;
    const source = new Map(result.source_snapshot.items.map(item => [item.id,item.revision]));
    return result.target_changes.every(row => source.get(row.source_item_id) === row.source_revision
      && (!row.group_sources || row.group_sources.every(member=>source.get(member.source_item_id)===member.source_revision)));
  }
  function renderExplicitMappings(modeLocked) {
    const supported = mergeExplicitSupported(), draft = mappingDraft.snapshot();
    setHidden('settings-kb-merge-explicit', !supported);
    setHidden('settings-kb-merge-explicit-choices', !mergeExplicitEnabled);
    setHidden('settings-kb-merge-groups',!mergeGroupsSupported() && !mergeGroupedEnabled);
    const groupedToggle=$('settings-kb-merge-groups-enable');
    if(groupedToggle){groupedToggle.checked=mergeGroupedEnabled;groupedToggle.disabled=modeLocked || draft.busy;}
    const toggle = $('settings-kb-merge-explicit-enable');
    if (toggle) { toggle.checked = mergeExplicitEnabled; toggle.disabled = modeLocked || draft.busy; }
    const fill = (nodeId, records, prompt) => {
      const node = $(nodeId); if (!node) return;
      const prior = node.value; node.replaceChildren(); node.append(option('',prompt));
      for (const row of records) node.append(option(row.id, text(row.title).slice(0,256) + ' · v' + row.revision));
      node.value = records.some(row => row.id === prior) ? prior : '';
      node.disabled = modeLocked || draft.busy || !mergeReadGranted();
    };
    const sources = mergeMappingSources().filter(item => item.status === 'active' && graphIsId(item.id) && Number.isSafeInteger(item.revision) && item.revision > 0);
    fill('settings-kb-merge-source-choice', sources, '选择当前列表中的 active 源条目');
    fill('settings-kb-merge-target-choice', draft.targets, '先读取并选择全局目标');
    const locked = modeLocked || draft.busy || !mergeReadGranted();
    for (const nodeId of ['settings-kb-merge-target-read','settings-kb-merge-map-add']) {
      const node = $(nodeId); if (node) node.disabled = locked || (nodeId.endsWith('map-add') && draft.rows.length >= 64);
    }
    const previous = $('settings-kb-merge-target-prev'), next = $('settings-kb-merge-target-next');
    if (previous) previous.disabled = locked || !draft.page || draft.page.offset === 0;
    if (next) next.disabled = locked || !draft.page || draft.page.offset + draft.page.limit >= draft.page.total;
    setText('settings-kb-merge-target-page', draft.page
      ? '目标 ' + (draft.page.offset + (draft.targets.length ? 1 : 0)) + '–' + (draft.page.offset + draft.targets.length)
        + ' / ' + draft.page.total + '；每页独立读取，选择时保留该版本。' : '尚未读取全局目标。');
    setText('settings-kb-merge-explicit-status', !mergeReadGranted()
      ? '读取目标需要全局读取授权；请在授权区明确授予。' : mergeGroupedEnabled && !mergeGroupsSupported() ? '当前 Core 不支持同批多源合并；请恢复支持后重新读取，或明确关闭此模式。' : draft.message);
    const host = $('settings-kb-merge-explicit-rows');
    if (host) {
      host.replaceChildren();
      for (const row of draft.rows) {
        const li = el(document,'li','card');
        li.append(el(document,'strong','',row.source.title + ' → ' + row.target.title));
        li.append(el(document,'p','hint settings-team-context',row.source.id + ' → ' + row.target.id + ' · 目标版本 ' + row.target.revision));
        if (mergeGroupedEnabled) {
          const members=draft.rows.filter(member=>member.target.id===row.target.id);
          const primary=members.length===1 ? row.source.id : draft.primaries[row.target.id];
          const chosen=primary===row.source.id;
          li.append(el(document,'p','hint',chosen ? '主来源：采用标题、正文、分类等单值字段，并合并所有来源的集合。' : primary ? '集合来源：并入标签、证据和关系。' : '此目标尚未指定主来源，不能生成计划。'));
          if(members.length>1){
            const choose=el(document,'button','',chosen ? '已选为主来源' : '选为主来源');choose.type='button';
            choose.dataset.mergePrimarySource=row.source.id;choose.disabled=locked || chosen;
            choose.onclick=()=>mappingDraft.choosePrimary(row.target.id,row.source.id);li.append(choose);
          }
        }
        const remove = el(document,'button','','移除映射'); remove.type = 'button'; remove.disabled = locked;
        remove.onclick = () => mappingDraft.remove(row.source.id); li.append(remove); host.append(li);
      }
      if (!draft.rows.length) host.append(el(document,'li','empty',mergeGroupedEnabled ? '尚未选择来源；同一目标可接收多个来源，每组需指定主来源，全批最多 64 个来源。' : '尚未选择映射；同批源和目标各只能出现一次，最多 64 项。'));
    }
  }
  function renderMergeCollectionChanges(host, value, item, disclosures) {
    if (!value) {
      host.append(el(document,'p','hint','此计划未保存逐项集合差异；标签取并集，证据和关系按来源映射合并，目标独立内容保留。'));
      return;
    }
    const names = {tags:'标签',related_labels:'关联标签',evidence:'证据',relations:'关系'};
    const actions = {add:'新增',update:'更新',unchanged:'已有相同内容',retain:'保留目标内容',conflict:'冲突'};
    for (const [name,label] of Object.entries(names)) {
      const saved = value[name], paging = collectionPages.snapshot();
      const selected = paging.selected?.sourceItemId===item.source_item_id && paging.selected?.collection===name;
      const page = selected && paging.page ? paging.page : saved;
      const details = el(document,'details','settings-kb-merge-collection');
      details.dataset.collection = name;
      details.dataset.sourceItemId = item.source_item_id;
      const key = item.source_item_id + ':' + name;
      details.open = disclosures.has(key) ? disclosures.get(key) : selected;
      details.append(el(document,'summary','',label + ' · ' + Object.entries(actions)
        .map(([key,text]) => text + ' ' + page.counts[key]).join(' · ')));
      details.append(el(document,'p','hint',selected && paging.page
        ? '共 ' + page.total + ' 项 · 当前 ' + (page.total ? page.offset+1 : 0) + '–' + (page.offset+page.entries.length) + ' 项'
        : saved.truncated ? '共 ' + saved.total + ' 项，摘要显示前 20 项；计数包含未显示项。'
          : '共 ' + saved.total + ' 项；显示本次结果记录的差异。'));
      if (saved.truncated) {
        if (collectionPages.available()) {
          const controls=el(document,'div','button-row');
          const button=(label,offset,kind,disabled=false)=>{
            const node=el(document,'button','',label);node.type='button';node.disabled=paging.busy || disabled;
            node.dataset.mergeCollectionAction=kind;node.dataset.mergeCollection=name;
            node.addEventListener('click',()=>collectionPages.read(item.source_item_id,name,offset));controls.append(node);
          };
          button('读取完整明细',0,'read');
          if(selected && paging.page){
            button('上一页',Math.max(0,page.offset-20),'previous',page.offset===0);
            button('下一页',page.next_offset??page.offset,'next',page.next_offset===null);
          }
          details.append(controls);
        } else details.append(el(document,'p','hint',!(mergeJob ?? mergePlan?.job)
          ? '生成并保存计划后可分页读取全部明细。'
          : !state.capabilities?.has?.(MERGE_COLLECTION_QUERY) ? '当前 Core 不支持完整集合明细分页。'
            : '此任务未保存可分页的完整明细；不能从当前目标重建历史。'));
      }
      if(selected && paging.message) details.append(el(document,'p','hint',paging.message));
      if (name === 'relations') details.append(el(document,'p','hint','包含此条目的入边和出边；同一关系可能同时列在两个端点下，不能跨条目相加。'));
      for (const row of page.entries) {
        const card = el(document,'div','card');
        card.append(el(document,'strong','',actions[row.action]));
        if (row.target_ref) card.append(el(document,'p','hint settings-team-context',
          (row.source_ref ? row.source_ref + ' → ' : '目标 ') + row.target_ref));
        for (const [key,text] of [['before','计划前'],['after',row.action === 'conflict' ? '候选（冲突未解决）' : '计划后']]) {
          const summary = row[key]; if (!summary) continue;
          card.append(el(document,'p','hint settings-team-context',text + ' · ' + summary.bytes + ' 字节 · SHA-256 ' + summary.sha256
            + (summary.truncated ? ' · 以下为有界摘录' : '')));
          card.append(boundedPre(document,summary.excerpt,'settings-team-context'));
        }
        details.append(card);
      }
      host.append(details);
    }
  }

  function renderMergeTargetChanges() {
    collectionPages.sync();
    const current = mergeJob ?? mergePlan ?? mergePreview;
    const mappingRequest = current?.selection?.update;
    const changes = current?.target_changes;
    const valid = validTargetChanges(changes,mappingRequest);
    setHidden('settings-kb-merge-target-changes', !valid);
    const host = $('settings-kb-merge-target-change-rows'); if (!host) return;
    const disclosures = new Map();
    if (valid && current === mergeCollectionRendered) {
      for (const row of host.children) for (const node of row.children) {
        if (node.tagName === 'DETAILS') disclosures.set(node.dataset.sourceItemId + ':' + node.dataset.collection,!!node.open);
      }
    }
    mergeCollectionRendered = valid ? current : null;
    host.replaceChildren(); if (!valid) return;
    const labels = {category:'分类路径',title:'标题',body:'正文',process:'过程',structure:'结构',relation_summary:'关系说明',confidence:'置信度'};
    for (const row of changes) {
      const li = el(document,'li','card');
      li.append(el(document,'strong','',(row.group_sources ? '主来源 ' : '') + row.source_item_id + ' → ' + row.target_item_id));
      if(row.group_sources){
        li.append(el(document,'p','hint','此目标合并 '+row.group_sources.length+' 个来源；单值字段采用主来源，标签、证据和关系合并。'));
        for(const member of row.group_sources) li.append(el(document,'p','hint settings-team-context',member.source_item_id+' · 源版本 '+member.source_revision+(member.append_source ? ' · 追加来源记录' : ' · 已有来源记录')));
      }
      li.append(el(document,'p','hint settings-team-context','源版本 ' + row.source_revision + ' · 目标版本 ' + row.expected_target_revision
        + (row.append_source ? ' · 将追加这项来源记录。' : ' · 已有该来源记录。')));
      for (const change of row.replacements) {
        li.append(el(document,'strong','',labels[change.field] + '：替换'));
        for (const [key,label] of [['before','当前'],['after','计划']]) {
          const value = change[key];
          li.append(el(document,'p','hint settings-team-context',label + ' · ' + value.bytes + ' 字节 · SHA-256 ' + value.sha256
            + (value.truncated ? ' · 下方仅显示前 128 字节以内的摘录' : '')));
          li.append(boundedPre(document,value.excerpt,'settings-team-context'));
        }
      }
      if (!row.replacements.length) li.append(el(document,'p','hint','这些标量字段无需替换。'));
      renderMergeCollectionChanges(li,row.collection_changes,row,disclosures);
      host.append(li);
    }
  }

  function renderMergeCandidateContent(){
    const data=mergeCandidateContent.snapshot(),supported=!!state.capabilities?.has?.(CANDIDATE_CONTENT);
    const locked=!mergeCandidateContent.available() || data.busy || !!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier;
    for(const button of mergeCandidateContentButtons){button.hidden=!supported;button.disabled=!!locked;}
    setHidden('settings-kb-merge-candidate-content',!data.chosen);
    setText('settings-kb-merge-candidate-content-title',data.chosen ? ({draft:'草稿',proposal:'待审提案',active:'已生效条目'}[data.chosen.kind])+' · '+(CANDIDATE_FIELD_LABELS[data.chosen.field]??data.chosen.field)+' · '+data.chosen.id : '');
    setText('settings-kb-merge-candidate-content-status',data.message);
    setText('settings-kb-merge-candidate-content-range',data.part ? '原文字节 '+data.part.offset+'–'+data.part.next_offset+' / '+data.part.fingerprint.bytes+(data.part.eof?'，已到末尾。':'，仍有后续内容。') : '每次读取最多 16 KiB；分片不会自动读取或拼接。');
    setText('settings-kb-merge-candidate-content-text',data.part?.text??'');
    for(const [name,disabled]of [['read',locked||!data.chosen],['prev',locked||!data.part||!data.hasPrevious],['next',locked||!data.part||data.part.eof]]){
      const button=$('settings-kb-merge-candidate-content-'+name);if(button)button.disabled=!!disabled;
    }
  }
  function renderMergeCandidates(){
    const data=mergeCandidates.snapshot(),available=mergeCandidates.available();
    renderMergeCandidateContent();
    renderCandidateTargets();
    const planSupported=state.capabilities?.has?.(CANDIDATE_PLAN);
    setHidden('settings-kb-merge-candidate-plan',!planSupported);
    setHidden('settings-kb-merge-candidate-plan-note',!planSupported);
    const planButton=$('settings-kb-merge-candidate-plan');
    if(planButton)planButton.disabled=!planSupported || !available || !data.preview || !!data.busy || !!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier
      || !mergeReadGranted() || !candidateTargets.params() || candidateTargets.snapshot().busy
      || (!!mergeJob && ['planned','applying','partial'].includes(mergeJob.status))
      || (candidatePlanAttempt?.preview===data.preview && candidatePlanAttempt.saved);
    if(planButton)planButton.textContent=candidateTargetMode==='new'?'保存新目标待审方案':'保存所选目标待审方案';
    setText('settings-kb-merge-candidate-plan-note',candidateTargetMode==='new'
      ? '将所选候选分别作为新目标保存待审方案，需要全局读取权限。保存后源草稿和提案保持原状态。'
      : '为本次全部候选选择目标后保存待审方案；已有目标保留身份和独立集合。保存后请核对目标变更及完整内容，源草稿和提案保持原状态。');
    const supported=state.capabilities?.has?.(CANDIDATE_LIST) && state.capabilities?.has?.(CANDIDATE_PREVIEW);
    setHidden('settings-kb-merge-candidates',!supported || scope!=='workspace');
    const locked=!available || !!data.busy || !!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier;
    const activeSupported=!!state.capabilities?.has?.(CANDIDATE_ACTIVE);
    const kind=$('settings-kb-merge-candidate-kind');if(kind){
      kind.replaceChildren(option('draft','草稿'),option('proposal','待审提案'));
      if(activeSupported||data.kind==='active')kind.append(option('active',activeSupported?'已生效条目':'已生效条目（当前不可用）'));
      kind.value=data.kind;kind.disabled=locked;
    }
    for(const [name,disabled] of [['read',locked],['prev',locked || !data.page || data.page.offset===0],
      ['next',locked || !data.page || data.page.next_offset===null],['preview',locked || !data.selected.length]]){
      const button=$('settings-kb-merge-candidate-'+name);if(button)button.disabled=!!disabled||(data.kind==='active'&&!activeSupported);
    }
    setText('settings-kb-merge-candidate-status',data.message || (available ? '尚未读取候选。逐项选择后可预览；不会批准源提案或发布草稿。' : '当前来源尚不可读，请核对上方来源选择、归档选项与读取权限。'));
    setText('settings-kb-merge-candidate-page',data.page ? '共 '+data.page.total+' 项 · 当前 '+(data.page.candidates.length ? data.page.offset+1 : 0)+'–'+(data.page.offset+data.page.candidates.length)+' 项' : '候选按类型分别分页读取。');
    const names={draft:'草稿',proposal:'待审提案',active:'已生效条目'};
    const rows=$('settings-kb-merge-candidate-rows');
    if(rows){rows.replaceChildren();for(const row of data.page?.candidates??[]){
      const li=el(document,'li','card'),label=el(document,'label','check'),check=el(document,'input');check.type='checkbox';
      check.dataset.mergeCandidateKind=row.kind;check.dataset.mergeCandidateId=row.id;check.disabled=locked;
      check.checked=data.selected.some(r=>r.kind===row.kind && r.id===row.id);
      check.onchange=()=>mergeCandidates.choose(row.kind,row.id);
      label.append(check,el(document,'span','',names[row.kind]+' · '+(row.title.excerpt || '未命名候选')+' · 版本 '+row.revision));
      li.append(label,el(document,'p','hint settings-team-context',row.id));rows.append(li);
    }}
    const selection=$('settings-kb-merge-candidate-selected');
    if(selection){selection.replaceChildren();selection.append(el(document,'li','hint','已选 '+data.selected.length+' / 64 项；可切换类型继续选择。'));
      for(const row of data.selected){const li=el(document,'li','card');li.append(el(document,'span','',names[row.kind]+' · '+(row.title.excerpt || row.id)+' · 版本 '+row.revision));
        const remove=el(document,'button','','移除候选');remove.type='button';remove.disabled=locked;remove.onclick=()=>mergeCandidates.choose(row.kind,row.id);li.append(remove);selection.append(li);}}
    const preview=$('settings-kb-merge-candidate-result');if(!preview)return;
    if(data.preview===mergeCandidateRendered && preview.hidden===!data.preview)return;
    mergeCandidateRendered=data.preview;
    mergeCandidateContentButtons=[];
    preview.replaceChildren();preview.hidden=!data.preview;if(!data.preview)return;
    const excluded=data.preview.excluded;
    preview.append(el(document,'p','hint','本次只读预览 '+data.preview.candidates.length+' 项。未纳入：正式条目 '+excluded.active_items+'、草稿 '+excluded.draft_items+'、待审提案 '+excluded.pending_proposals+'、其他条目 '+excluded.other_items+'、已审核提案 '+excluded.reviewed_proposals+'。'));
    for(const row of data.preview.candidates){
      const card=el(document,'div','card');card.append(el(document,'strong','',names[row.kind]+' · '+row.id+' · 版本 '+row.revision));
      card.append(el(document,'p','hint',row.kind==='proposal' ? '显示提案明确提出的字段；未列字段保持原值。源提案仍待审核。'
        :row.kind==='active'?'显示所选已生效版本的快照；整理不会改写源条目。':'显示所选草稿快照；预览不会让草稿生效。'));
      if(row.base)card.append(el(document,'p','hint settings-team-context',row.base.expected_revision===null ? '新增条目提案；来源中尚未创建对应条目。' : '源提案基准版本 '+row.base.expected_revision+' · 当前版本 '+(row.base.current_revision??'条目不存在')));
      if(row.review_issues.length)card.append(el(document,'p','status is-error','源提案的基准已变化，需要重新整理并审核。'));
      for(const [name,value] of Object.entries({...row.fields,...(row.reason?{reason:row.reason}:{})})){
        const detail=el(document,'details');detail.dataset.mergeCandidateField=name;detail.dataset.mergeCandidateId=row.id;
        detail.append(el(document,'summary','',CANDIDATE_FIELD_LABELS[name]??name));
        detail.append(el(document,'p','hint settings-team-context',value.bytes+' 字节 · SHA-256 '+value.sha256+(value.truncated ? ' · 有界摘录' : '')));
        detail.append(boundedPre(document,value.excerpt,'settings-team-context'));
        if(value.truncated){
          const read=el(document,'button','','读取完整内容');read.type='button';read.dataset.mergeCandidateContentField=name;read.dataset.mergeCandidateId=row.id;
          read.onclick=async()=>{if(await mergeCandidateContent.open(row.kind,row.id,name))$('settings-kb-merge-candidate-content')?.scrollIntoView?.({block:'nearest'});};
          detail.append(read);mergeCandidateContentButtons.push(read);
        }
        card.append(detail);
      }
      preview.append(card);
    }
    renderMergeCandidateContent();
  }

  function mergeReadSupported() { return !!state.capabilities?.has?.(KB_MERGE); }
  function mergeApplySupported() { return !!state.capabilities?.has?.(KB_MERGE_APPLY); }
  function mergeUpdateSupported() {
    const modes = plain(summary) ? summary.merge_update_modes : null;
    return mergeReadSupported() && Array.isArray(modes) && modes.includes('conservative_v1');
  }
  function mergeReadGranted() {
    return list(grants).some(grant => plain(grant) && grant.scope === 'read');
  }
  function mergeDigestValid(value) { return typeof value === 'string' && /^[0-9a-f]{64}$/i.test(value); }
  function mergeDigestText(value) { return mergeDigestValid(value) ? value.slice(0, 12) + '…' : '不可得'; }
  function mergeActionCounts(value) {
    const candidate = plain(value?.actions) ? value.actions : null;
    if (!candidate) return null;
    const counts = {};
    for (const key of ['create','update','conflict']) {
      if (!Object.hasOwn(candidate, key)) continue;
      const count = candidate[key];
      if (typeof count !== 'number' || !Number.isSafeInteger(count) || count < 0) return null;
      counts[key] = count;
    }
    return counts;
  }
  function mergeActionCountText(value) {
    const counts = mergeActionCounts(value);
    if (!counts) return 'action 计数不可得';
    const groups=value?.selection?.update?.item_groups;
    const prefix=Array.isArray(groups) ? groups.length+' 个目标组 · '+groups.reduce((sum,group)=>sum+(group.source_item_ids?.length??0),0)+' 个来源；以下为来源/关系单元计数：' : '';
    return prefix + [['create','create'],['update','update'],['conflict','conflict']]
      .filter(([key]) => Object.hasOwn(counts, key))
      .map(([key, label]) => label + ' ' + counts[key]).join(' · ');
  }
  function mergeCurrent(request, expectedSession) {
    return request === mergeSequence && state.authenticated && scope === 'workspace'
      && (state.session?.id ?? null) === expectedSession && mergeReadSupported();
  }
  function mergeBarrierText() {
    if (!mergeBarrier) return '';
    return '对账屏障：原 merge job_id ' + mergeBarrier.jobId + ' · plan_digest ' + mergeDigestText(mergeBarrier.planDigest)
      + ' · ' + (mergeBarrier.listConfirmed
        ? 'list 已确认；仍需 get 原 job 完整详情且 units/mappings 绑定该 job 才解除'
        : '需先 list 确认原 job，再 get 原 job 完整详情')
      + '；preview/plan/apply/cancel 已禁用，不自动重试/取消/Grant。';
  }
  function installMergeBarrier(jobId, digest, {uncertain = false} = {}) {
    if (!graphIsId(jobId) || !mergeDigestValid(digest)) return false;
    if (!mergeBarrier) {
      mergeBarrier = {jobId, planDigest:digest, listConfirmed:false};
    }
    if (mergeBarrier.jobId===jobId && mergeApplyInFlight?.jobId===jobId && mergeApplyInFlight.candidate) {
      mergeBarrier.candidate=mergeApplyInFlight.candidate;
    }
    mergeJobReloadRequired = true;
    if (uncertain) mergeApplyUncertain = true;
    return true;
  }
  function installMergeBarrierForJob(job, options = {}) {
    return !!job && installMergeBarrier(job.id, job.plan_digest, options);
  }
  function mergeBarrierBlocks(action) {
    if (!mergeBarrier) return false;
    setMergeStatus('存在对账屏障，' + action + '被拒绝：' + mergeBarrierText(), 'is-error');
    return true;
  }
  function mergeScopesValid(value, withIds = true) {
    if (!(plain(value) && value.scope === 'workspace' && value.source_scope === 'workspace'
        && value.target_scope === 'global')) return false;
    return !withIds || (graphIsId(value.source_scope_id) && graphIsId(value.target_scope_id));
  }
  function mergeUnitValid(unit, jobId = null) {
    if (!plain(unit)) return false;
    const action = text(unit.action), base = unit.base_target_revision;
    const updateAction = action === 'update' && (mergeUpdateSupported() || mergeExplicitSupported());
    const actionOk = action === 'create' || updateAction;
    const baseOk = updateAction && unit.kind === 'item'
      ? (Number.isSafeInteger(base) && base > 0)
      : (base === null || base === undefined);
    return graphIsId(unit.id) && graphIsId(unit.job_id) && (!jobId || unit.job_id === jobId)
      && Number.isSafeInteger(unit.ordinal)
      && ['item','relation'].includes(unit.kind) && actionOk
      && graphIsId(unit.source_ref) && graphIsId(unit.target_id) && mergeDigestValid(unit.source_digest)
      && mergeDigestValid(unit.unit_digest) && ['pending','applied','skipped','failed','conflict'].includes(unit.status)
      && (unit.error === null || plain(unit.error))
      && (unit.applied_revision === null || Number.isSafeInteger(unit.applied_revision))
      && baseOk;
  }
  function mergeMappingValid(mapping, jobId = null) {
    if (!plain(mapping)) return false;
    const action = mapping.action === undefined || mapping.action === null ? null : text(mapping.action);
    const updateAction = action === 'update' && (mergeUpdateSupported() || mergeExplicitSupported());
    const actionOk = action === null || action === 'create' || updateAction;
    const base = mapping.base_target_revision;
    const baseOk = updateAction && mapping.kind === 'item'
      ? (Number.isSafeInteger(base) && base > 0)
      : (base === null || base === undefined);
    return graphIsId(mapping.job_id) && (!jobId || mapping.job_id === jobId)
      && ['category','tag','evidence','relation'].includes(mapping.kind)
      && graphIsId(mapping.source_ref) && graphIsId(mapping.target_id)
      && ['pending','applied','skipped','failed','conflict'].includes(mapping.status)
      && (mapping.error === null || plain(mapping.error)) && actionOk && baseOk;
  }
  function mergeJobValid(job, full = false) {
    if (!plain(job) || job.scope !== 'workspace' || job.source_scope !== 'workspace'
        || job.target_scope !== 'global' || !graphIsId(job.id)
        || !graphIsId(job.source_scope_id) || !graphIsId(job.target_scope_id)
        || !mergeDigestValid(job.plan_digest) || !mergeDigestValid(job.source_digest)
        || !mergeDigestValid(job.target_digest) || !MERGE_STATUSES.has(job.status)
        || !Number.isSafeInteger(job.revision) || job.revision < 1
        || !plain(job.counts) || !plain(job.selection) || !Array.isArray(job.conflicts)
        || !(job.error === null || plain(job.error))) return false;
    if (!mergeJobSourceValid(job) || !validCollectionMetadata(job.collection_details) || !validCandidateJob(job,full) || !candidateKindsSupported(job)) return false;
    if (!full) return true;
    const mappingRequest=job.selection?.update;
    if (mappingRequest?.item_mappings !== undefined || mappingRequest?.item_groups !== undefined) {
      if (!(mappingRequest.item_groups !== undefined ? mergeGroupsSupported() : mergeExplicitSupported())
          || (mappingRequest.item_groups !== undefined && !validMappingSelection(job.selection.candidate_source ? {...job.selection,active_only:true} : job.selection,mappingRequest))
          || !validTargetChanges(job.target_changes,mappingRequest)
          || !validMappingUnits(job.units,mappingRequest)) return false;
    }
    if (!Array.isArray(job.units) || !Array.isArray(job.mappings)) return false;
    if (!job.units.every(unit => mergeUnitValid(unit, job.id))
        || !job.mappings.every(mapping => mergeMappingValid(mapping, job.id))) return false;
    return true;
  }
  function candidateKindsSupported(job){
    const source=job?.selection?.candidate_source;
    return (!source?.candidates?.some(r=>r.kind==='active')||!!state.capabilities?.has?.(CANDIDATE_ACTIVE))
      &&(!source?.content_edits||!!state.capabilities?.has?.(CANDIDATE_EDITS));
  }
  function mergePreviewValid(result, mappingRequest = null) {
    const baseValid = mergeScopesValid(result) && mergeDigestValid(result.source_digest)
      && plain(result.source_snapshot) && plain(result.counts) && plain(result.excluded)
      && plain(result.selection) && plain(result.busy) && plain(result.capacity)
      && result.selection.active_only === true && Array.isArray(result.selection.item_ids)
      && typeof result.busy.busy === 'boolean' && typeof result.busy.authoritative === 'boolean'
      && Number.isSafeInteger(Number(result.counts.items));
    if (!baseValid || !validSourcePreview(result,mergeSourceOpted(),mergeSourceArchived(),foreignSource.snapshot().selected)) return false;
    if (mergeExplicitEnabled && !mappingReplyValid(result,mappingRequest)) return false;
    if (!mergeUpdateEnabled && !mergeExplicitEnabled) return true;
    const actions = mergeActionCounts(result);
    return !!actions && Object.hasOwn(actions, 'create') && Object.hasOwn(actions, 'update')
      && Object.hasOwn(actions, 'conflict') && Array.isArray(result.conflicts);
  }
  function mergePlanValid(result, mappingRequest = null) {
    if (!mergeScopesValid(result) || !mergeDigestValid(result.plan_digest)
        || !mergeDigestValid(result.source_digest) || !mergeDigestValid(result.target_digest)
        || !mergeJobValid(result.job, true) || result.job.status !== 'planned'
        || result.job.plan_digest !== result.plan_digest || result.job.source_digest !== result.source_digest
        || !Array.isArray(result.units) || !Array.isArray(result.mappings)
        || !plain(result.counts) || !Array.isArray(result.conflicts) || !plain(result.target_snapshot)
        || !plain(result.selection) || !plain(result.excluded) || !plain(result.busy)) return false;
    if (!validSourcePreview(result,mergeSourceOpted(),mergeSourceArchived(),foreignSource.snapshot().selected)
        || !sameSourcePolicy(result.selection.source_policy,result.job.selection.source_policy)
        || !sameSourcePolicy(result.selection.source_policy,mergePreview?.selection?.source_policy)) return false;
    if (mergePreview && result.source_digest !== mergePreview.source_digest) return false;
    if (mergeExplicitEnabled && (!mappingReplyValid(result,mappingRequest)
        || !validMappingSelection(result.job.selection,mappingRequest)
        || !validMappingUnits(result.units,mappingRequest,true)
        || !validMappingUnits(result.job.units,mappingRequest,true)
        || JSON.stringify(result.target_changes) !== JSON.stringify(result.job.target_changes))) return false;
    if (mergeUpdateEnabled || mergeExplicitEnabled) {
      const actions = mergeActionCounts(result);
      if (!actions || !Object.hasOwn(actions, 'create') || !Object.hasOwn(actions, 'update')
          || !Object.hasOwn(actions, 'conflict') || !Array.isArray(result.conflicts)) return false;
    }
    return result.units.every(unit => mergeUnitValid(unit, result.job.id))
      && result.mappings.every(mapping => mergeMappingValid(mapping, result.job.id));
  }
  function mergeSavedChoiceValid(job) {
    const request=mergeJob?.selection?.update;
    return !(request?.item_groups || request?.item_mappings) || (JSON.stringify(job?.selection?.update) === JSON.stringify(request)
      && JSON.stringify(job.selection.item_ids) === JSON.stringify(mergeJob.selection.item_ids)
      && JSON.stringify(job.target_changes) === JSON.stringify(mergeJob.target_changes));
  }
  function mergeApplyResponseValid(result, jobId, digest) {
    return mergeScopesValid(result, false) && mergeJobValid(result.job, true)
      && result.job.id === jobId && result.job.plan_digest === digest && mergeSavedChoiceValid(result.job)
      && sameSourcePolicy(result.job.selection.source_policy,mergeJob?.selection?.source_policy)
      && ['completed','partial','conflict','cancelled','failed'].includes(result.job.status);
  }
  function mergeCancelResponseValid(result, jobId, expectedRevision, digest) {
    return mergeScopesValid(result, false) && mergeJobValid(result.job, true)
      && result.job.id === jobId && result.job.plan_digest === digest && mergeSavedChoiceValid(result.job)
      && sameSourcePolicy(result.job.selection.source_policy,mergeJob?.selection?.source_policy)
      && result.job.revision >= expectedRevision
      && ['cancelled','completed','conflict','failed'].includes(result.job.status);
  }
  function mergeErrorText(error) {
    const data = plain(error?.data) ? error.data : null;
    const code = data?.code;
    if (code === 'kb_grant_required' || code === 'kb_grant_denied') {
      return '需要 global 读取/写入 Grant；请在现有 KB Grant 区显式授权后重试，UI 不会自动授权。';
    }
    if (code === 'kb_merge_group_relation_conflict') {
      const rows=Array.isArray(data.conflicts) ? data.conflicts.slice(0,20).filter(row=>graphIsId(row?.source_ref)) : [];
      return '分组使关系变为自指、多个关系重合或产生不允许的有向环；请调整分组后重新预览。冲突 '+(Number.isSafeInteger(data.total) ? data.total : '?')+' 项。'
        + rows.map(row=>' '+row.source_ref+'（'+(row.code==='kb_merge_group_self_relation' ? '自指' : row.code==='kb_merge_group_relation_cycle' ? '有向环' : '重合')+'）').join('');
    }
    if (code === 'kb_merge_group_invalid') return '来源分组无效；请核对主来源、唯一来源成员和目标版本。';
    if (code === 'kb_merge_source_policy_stale') return '来源归档状态或工作区版本已变化；请重新预览和生成计划，不会自动恢复来源。';
    if (code === 'kb_merge_source_policy_invalid') return '保存的来源策略无效；已停止应用，请核对原任务。';
    if (code === 'kb_merge_plan_stale') {
      return '源 workspace 已变化（current_source_digest=' + text(data.current_source_digest, '?') + '）；请重新 preview 再 plan。';
    }
    if (code === 'kb_merge_source_busy') {
      const busy = plain(data?.busy) ? data.busy : {};
      return '源工作区忙（主会话 ' + text(busy.active_runs, '?') + '，待处理输入 ' + text(busy.unconsumed_inputs, '?')
        + '，成员 ' + text(busy.active_members, '?') + '，派发 ' + text(busy.active_dispatches, '?')
        + '，后台作业 ' + text(busy.active_jobs, '?') + '）'
        + (busy.admission_busy === true ? '；另有执行或管理操作尚未结束' : '')
        + '。活动结束后请明确重试。';
    }
    if (code === 'kb_merge_mapping_revision_mismatch') return '目标版本已变化；请移除旧映射，重新读取目标并选择，再预览。';
    if (code === 'kb_merge_mapping_target_missing' || code === 'kb_merge_mapping_target_inactive') return '目标不存在或已非 active；请重新读取并选择目标。';
    if (code === 'kb_merge_mapping_invalid') return '映射无效：请选择互不重复的源和目标，以及读取到的目标版本。';
    if (code === 'kb_merge_target_stale') {
      return 'global 目标已变化或计划目标被外部修改（field=' + text(data.field, '?') + '）；任务已不可继续，请刷新任务并重新 preview/plan。';
    }
    if (code === 'kb_merge_revision_mismatch') {
      return '任务 revision 已变化（current_revision=' + text(data.current_revision, '?') + '）；请先刷新选中任务，再重新确认取消。';
    }
    if (code === 'kb_merge_digest_mismatch' || code === 'kb_merge_digest_invalid') {
      return 'plan_digest 与服务端计划不一致；只能使用服务端返回的 digest，已停止，不本地重算。';
    }
    if (code === 'kb_merge_confirm_required') return '应用需要确认：请求必须带 confirm=true。';
    if (code === 'kb_merge_scope_unsupported') return '只支持 source=workspace、target=global；merge 不跨其他 scope。';
    if (code === 'kb_merge_history_busy') {
      return '检测到其他 active merge job，历史映射暂时 busy；请先刷新并完成或取消原 job，再重新 preview/plan。UI 不会自动重试，也不会自动取消旧 job。';
    }
    if (code === 'kb_merge_update_unsupported') return 'v1 为 create-only，不支持 item_mappings/update 目标。';
    if (code === 'kb_merge_selection_empty') return 'merge 选择为空；v1 使用全部 active 条目。';
    if (code === 'kb_merge_item_not_active') return '选择中包含已删除/非 active 条目；请重新 preview。';
    if (code === 'kb_merge_quota') return 'merge 配额或计划规模超限（jobs/items/units/mappings）。';
    if (code === 'kb_merge_not_found') return 'merge 任务不存在，或不属于当前 workspace。';
    if (code === 'kb_operation_reused') return '相同 operation_id 使用了不同参数；请使用新的操作或读取原 job。';
    if (code === 'kb_operation_receipt_truncated') return '该操作已成功执行并记录，但服务端保留的回执已截断；请刷新任务列表查看最新状态，请勿使用同一 operation_id 重试。';
    if (code === 'kb_merge_partial') return '部分 unit 未完成（partial）；可显式继续 apply，不会自动重试。';
    if (code === 'kb_merge_source_changed') return '完成后源 workspace 已变化（partial）；源未被删除，可重新 preview/plan。';
    if (code === 'kb_merge_unit_failed' || code === 'kb_merge_conflict' || code === 'kb_merge_relation_conflict') {
      return '合并冲突/unit 失败：' + text(code, '?') + '；终态，请查看 job units/conflicts 并重新 plan。';
    }
    return String(error?.message ?? error ?? 'merge 请求失败').slice(0, 700);
  }
  function setMergeStatus(value, kind = '') {
    mergeStatusMessage = value;
    setText('settings-kb-merge-status', value);
    const node = $('settings-kb-merge-status');
    if (node) node.className = 'status' + (kind ? ' ' + kind : '');
  }
  function resetMergeState(message = '') {
    if (mergeApplyInFlight) {
      installMergeBarrier(mergeApplyInFlight.jobId, mergeApplyInFlight.planDigest, {uncertain:true});
    } else if (mergeJob && (mergeApplyUncertain || mergeJobReloadRequired)) {
      installMergeBarrierForJob(mergeJob, {uncertain:mergeApplyUncertain});
    }
    if (mergeBarrier) mergeBarrier.listConfirmed = false;
    mergeSequence++; mergeBusy = null; mergePreview = null; mergePlan = null; mergeJob = null; mergeJobs = [];
    mergeUpdateEnabled = false; mergeExplicitEnabled = false; mergeGroupedEnabled = false; mergeSourceEnabled = false; mergeSourceBinding = null; mappingDraft.reset();
    candidatePlanAttempt = null; candidateReviewRendered = null;
    candidateTargetMode = 'new';candidateTargets.reset();
    candidateConfirmations.reset();mergeCandidateReview.reset();
    mergeCandidates.reset();
    mergeCandidateContent.reset();
    mergeApplyInFlight = null;
    mergeApplyUncertain = false; mergeJobReloadRequired = false;
    const next = message + (mergeBarrier ? ' ' + mergeBarrierText() : '');
    mergeStatusMessage = next;
    setText('settings-kb-merge-status', next);
    renderMerge();
  }
  function setMergeUpdateEnabled(next, message = '') {
    if (next && !mergeUpdateSupported()) return false;
    if (mergeBusy || mappingDraft.snapshot().busy || mergeBarrier || mergeApplyInFlight || mergeApplyUncertain || mergeJobReloadRequired) {
      setMergeStatus('当前有在途/未知/对账状态或对账屏障，不能切换 merge 模式；请先完成显式对账。', 'is-error');
      return false;
    }
    if (mergeUpdateEnabled === next) return true;
    mergeSequence++;
    mergeUpdateEnabled = next;
    if (next) { mergeExplicitEnabled = false; mergeGroupedEnabled = false; mappingDraft.reset(); }
    mergePreview = null; mergePlan = null; mergeJob = null;
    setMergeStatus(message || (next
      ? '已显式启用 conservative_v1 更新模式；本地 preview/plan 已清空，请重新 preview。'
      : '已切回 create-only；本地 preview/plan 已清空，请重新 preview。'), 'is-ok');
    renderMerge();
    return true;
  }
  function mergeRowHost(host, values, render) {
    if (!host) return;
    host.replaceChildren();
    if (!values.length) { host.append(el(document, 'li', 'empty', '无记录。')); return; }
    for (const value of values.slice(0, MERGE_MAX_ROWS)) host.append(render(value));
    if (values.length > MERGE_MAX_ROWS) {
      host.append(el(document, 'li', 'empty', '显示前 ' + MERGE_MAX_ROWS + ' 条，共 ' + values.length + ' 条；完整数据以 Core job.get 为准。'));
    }
  }
  function mergeJobCounts(job) {
    const counts = plain(job?.counts) ? job.counts : {};
    return 'units ' + text(counts.units, '?') + ' · pending ' + text(counts.pending, '?')
      + ' · applied ' + text(counts.applied, '?') + ' · skipped ' + text(counts.skipped, '?')
      + ' · failed ' + text(counts.failed, '?') + ' · conflict ' + text(counts.conflict, '?')
      + ' · mappings ' + text(counts.mappings, '?');
  }
  function renderMerge() {
    renderForeignSource();
    renderMergeCandidates();
    renderOrganization();
    const read = mergeReadSupported(), canApply = mergeApplySupported();
    const visible = read && scope === 'workspace';
    setHidden('settings-kb-merge-details', !visible);
    if (!visible) { renderCandidateTargetReview(); renderCandidateApplication(); return; }
    const updateSupported = mergeUpdateSupported();
    if (!updateSupported && mergeUpdateEnabled) {
      mergeUpdateEnabled = false; mergeSequence++;
      mergePreview = null; mergePlan = null; mergeJob = null;
    }
    if (!mergeExplicitSupported() && mergeExplicitEnabled) {
      mergeExplicitEnabled = false; mappingDraft.reset(); mappingDraftChanged();
    }
    const updateEnabled = (updateSupported && mergeUpdateEnabled) || mergeExplicitEnabled;
    const readGranted = mergeReadGranted();
    if ((updateEnabled || mergeJob?.selection?.candidate_source) && !readGranted && !mergeBusy && !mergeApplyInFlight
        && (mergePreview || mergePlan || mergeJob)) {
      mergeSequence++;
      mergePreview = null; mergePlan = null; mergeJob = null;
    }
    setHidden('settings-kb-merge-update', !updateSupported);
    const updateBox = $('settings-kb-merge-update-enable');
    if (updateBox) updateBox.checked = mergeUpdateEnabled;
    setText('settings-kb-merge-grant-note', updateSupported
      ? 'create-only preview 不需要 Grant；显式开启 update 后，preview/plan 需要 global read Grant；apply/cancel 仍需要 global write Grant。UI 只用本地 grant 提示/禁用，服务端拒绝仍是权威，绝不自动授权。'
      : '预览 active workspace 不需要 Grant；生成计划/读取任务需要 global 读取 Grant；应用/取消需要 global 写入 Grant。UI 不自动授权，不本地计算或保存计划 digest。');
    setText('settings-kb-merge-summary', updateSupported
      ? '合并到全局（默认 create-only；update 可选）'
      : '合并到全局（create-only；独立能力）');
    setText('settings-kb-merge-notice', updateSupported
      ? '默认 create-only；显式开启 update 后，Core 只对唯一历史映射目标保守更新，未映射/多映射/目标改删则冲突。新建 target 仍使用 Core 预分配 UUID；不提供 target 选择/本地映射/本地 digest。'
      : '把所选来源的有效条目、关系、分类、标签和证据创建到全局；草稿与待审提案默认排除。此模式由 Core 分配新目标 UUID。');
    setText('settings-kb-merge-update-note', updateSupported
      ? (updateEnabled && !readGranted
        ? '更新 preview/plan 需要 global 读取 Grant；请先在上方 Grant 区显式授权。未授权时不会发送 update RPC，也不会自动授予。'
        : 'conservative_v1：标量字段与 category 替换，tags/labels 并集，evidence/relation upsert；源删除不传播；目标独立数据与关系保留。更新单元只读展示 target_id、base_target_revision。')
      : '');
    setText('settings-kb-merge-capability-note', canApply
      ? 'preview 不需要 Grant；生成计划/读取任务（plan/list/get）需要 global read Grant；应用/取消需要 global write Grant。UI 不自动授权。'
      : 'kb.merge 已声明但 kb.merge.apply 未声明；只显示计划/任务读取，应用/取消不可用。preview 不需要 Grant；plan/list/get 需要 global read Grant。');
    if (mergeExplicitSupported()) {
      setText('settings-kb-merge-notice','默认新建副本；可选择历史映射更新，或明确选择已有目标。选择目标时保存其 UUID 和版本，先预览、再生成计划和确认应用。');
      if (mergeExplicitEnabled) {
        setText('settings-kb-merge-summary','合并到全局（选择已有目标）');
        setText('settings-kb-merge-grant-note','读取目标、预览和计划都需要全局读取授权；应用仍需要写入授权和确认。目标保留 UUID，源内容保持不变。');
        setText('settings-kb-merge-update-note','当前使用明确选择的目标；切换回历史映射模式会清空当前选择、预览和计划。');
        setText('settings-kb-merge-capability-note',canApply ? '预览字段变更后生成计划，再明确确认应用。页面不会自动授权或执行。' : '当前 Core 未提供应用能力；可读取和核对计划。');
      }
    }
    if (foreignSource.snapshot().selected) {
      setText('settings-kb-merge-grant-note','读取此来源和预览均需单独的来源读取授权；读取目标、更新预览及生成计划需要全局读取授权；应用和取消需要全局写入授权。源内容保持不变。');
      setText('settings-kb-merge-capability-note',canApply
        ? '来源与全局权限分别确认。预览、生成计划和应用是独立步骤；撤销来源权限后，需重新授权并读取原任务。'
        : '当前 Core 未提供应用能力；确认来源及全局读取权限后可核对计划。');
    }
    const busy = !!mergeBusy, barrier = !!mergeBarrier;
    const readOnly = archived();
    // An archive response whose cache cannot be reconciled leaves loaded=false.
    // Merge writes must fail closed then, just like item/category/tag writes;
    // preview/list/get stay read-only projections and are not blocked here.
    const writeBlocked = !loaded || !foreignSource.ready() || (readOnly && !mergeSourceOpted());
    const sourceToggle = $('settings-kb-merge-source-enable');
    setHidden('settings-kb-merge-source',!mergeSourceSupported());
    if (sourceToggle) { sourceToggle.checked = mergeSourceOpted(); sourceToggle.disabled = !loaded || busy || barrier || !!mergeApplyInFlight
      || mergeApplyUncertain || mergeJobReloadRequired || mappingDraft.snapshot().busy || (!!mergeJob && ['applying','partial'].includes(mergeJob.status)); }
    setText('settings-kb-merge-source-state',sourcePolicyText((mergeJob ?? mergePlan ?? mergePreview)?.selection?.source_policy));
    const modeLocked = writeBlocked || busy || barrier || !!mergeApplyInFlight || mergeApplyUncertain || mergeJobReloadRequired
      || (!!mergeJob && ['applying','partial'].includes(mergeJob.status));
    if (updateBox) updateBox.disabled = modeLocked || mappingDraft.snapshot().busy;
    renderExplicitMappings(modeLocked);
    renderMergeTargetChanges();
    renderCandidateReview();
    renderCandidateTargetReview();
    renderCandidateApplication();
    // Preview/list/get/open job are read-only projections and stay available
    // while the KB is archived. Plan/apply/cancel and update drafts are writes.
    const previewDisabled = !foreignSource.ready() || busy || barrier || (updateEnabled && !readGranted)
      || (mergeExplicitEnabled && !mappingDraft.params());
    for (const id of ['settings-kb-merge-preview', 'settings-kb-merge-refresh']) {
      const node = $(id); if (node) node.disabled = !foreignSource.ready() || busy || barrier && id === 'settings-kb-merge-preview'
        || (id === 'settings-kb-merge-preview' && previewDisabled);
    }
    const plan = $('settings-kb-merge-plan');
    if (plan) plan.disabled = writeBlocked || busy || !mergePreview || barrier || (updateEnabled && !readGranted)
      || (mergeExplicitEnabled && !mappingDraft.params());
    const refreshJob = $('settings-kb-merge-refresh-job'); if (refreshJob) refreshJob.disabled = busy || !mergeJob;
    const job = mergeJob;
    const mutable = canApply && !!job && ['planned','applying','partial'].includes(job.status)
      && !busy && !barrier && !mergeApplyUncertain && !mergeJobReloadRequired && !kbOrganization.blocks(job);
    for (const id of ['settings-kb-merge-apply', 'settings-kb-merge-cancel']) {
      const node = $(id); if (node) { node.hidden = !canApply || (id.endsWith('apply') && !!job?.selection?.candidate_source); node.disabled = !foreignSource.ready() || !mutable || !loaded || (readOnly && !(mergeJobAllowsArchive(job) || (id.endsWith('cancel') && mergeSourceOpted()))); }
    }
    setText('settings-kb-merge-apply',mergeJobAllowsArchive(job) ? '确认应用，保留来源归档状态' : '确认应用计划');
    if (mergePreview) {
      const counts = plain(mergePreview.counts) ? mergePreview.counts : {};
      const excluded = plain(mergePreview.excluded) ? mergePreview.excluded : {};
      const busyValue = plain(mergePreview.busy) ? mergePreview.busy : {};
      const capacity = plain(mergePreview.capacity) ? mergePreview.capacity : {};
      const actionText = updateEnabled
        ? ' · ' + mergeActionCountText(mergePreview) + ' · conflicts ' + list(mergePreview.conflicts).length
        : '';
      setText('settings-kb-merge-preview-meta', 'source_digest ' + mergeDigestText(mergePreview.source_digest)
        + ' · active ' + text(counts.items, '?') + ' · categories ' + text(counts.categories, '?')
        + ' · tags ' + text(counts.tags, '?') + ' · evidence ' + text(counts.evidence, '?')
        + ' · relations ' + text(counts.relations, '?') + ' · excluded drafts ' + text(excluded.drafts, '?')
        + ' / proposals ' + text(excluded.pending_proposals, '?') + ' · busy ' + (busyValue.busy ? '是' : '否')
        + '（主会话 ' + text(busyValue.active_runs, '?') + '，待处理输入 ' + text(busyValue.unconsumed_inputs, '?')
        + '，成员 ' + text(busyValue.active_members, '?') + '，派发 ' + text(busyValue.active_dispatches, '?')
        + '，后台作业 ' + text(busyValue.active_jobs, '?') + '；生成和应用计划时重新检查） · capacity '
        + text(capacity.used_bytes, '?') + '/' + text(capacity.limit_bytes, '?') + ' 字节 ('
        + percentage(capacity.percent) + ')' + actionText);
    } else setText('settings-kb-merge-preview-meta', '尚未 preview active workspace。');
    if (mergePlan) {
      const target = plain(mergePlan.target_snapshot) ? mergePlan.target_snapshot : {};
      const actionText = updateEnabled ? ' · ' + mergeActionCountText(mergePlan) : '';
      setText('settings-kb-merge-plan-meta', 'plan_digest ' + mergeDigestText(mergePlan.plan_digest)
        + ' · source_digest ' + mergeDigestText(mergePlan.source_digest)
        + ' · target_digest ' + mergeDigestText(mergePlan.target_digest)
        + ' · units ' + list(mergePlan.units).length + ' · mappings ' + list(mergePlan.mappings).length
        + ' · conflicts ' + list(mergePlan.conflicts).length + actionText + ' · target counts '
        + text(target.counts?.items, '?') + ' items / ' + text(target.counts?.relations, '?') + ' relations');
    } else setText('settings-kb-merge-plan-meta', mergeJob ? '当前为已读取 job；计划摘要仅由 plan 响应生成。' : '尚未生成 plan。');
    if (job) {
      setText('settings-kb-merge-job-meta', 'job_id ' + job.id + ' · status ' + job.status + ' · revision ' + job.revision
        + ' · plan_digest ' + mergeDigestText(job.plan_digest) + ' · source_digest ' + mergeDigestText(job.source_digest)
        + ' · target_digest ' + mergeDigestText(job.target_digest) + ' · ' + mergeJobCounts(job)
        + ' · cancel_requested ' + (job.cancel_requested ? 'true' : 'false')
        + ' · error ' + text(job.error?.code, '无')
        + (mergeApplyUncertain ? ' · 应用结果未知：禁止自动重发/取消，请按对账屏障 list→get 原 job。' : '')
        + (mergeJobReloadRequired ? ' · 任务已变化：需对账原 job。' : ''));
    } else setText('settings-kb-merge-job-meta', mergeBarrier ? mergeBarrierText() : '尚未选择 merge job。');
    if (mergeBarrier && job) setText('settings-kb-merge-job-meta', ($('settings-kb-merge-job-meta')?.textContent || '') + ' · ' + mergeBarrierText());
    const conflicts = list(mergePlan?.conflicts ?? job?.conflicts
      ?? (updateEnabled ? mergePreview?.conflicts : []));
    mergeRowHost($('settings-kb-merge-conflicts'), conflicts, conflict => {
      const li = el(document, 'li', 'card');
      li.append(el(document, 'strong', '', text(conflict.kind) + ' · ' + text(conflict.code)));
      li.append(el(document, 'p', 'hint', 'source_ref ' + text(conflict.source_ref) + ' · target_ref ' + text(conflict.target_ref, '无')));
      return li;
    });
    const units = list(job?.units ?? mergePlan?.units);
    mergeRowHost($('settings-kb-merge-units'), units, unit => {
      const li = el(document, 'li', 'card settings-kb-merge-unit');
      const explicitJob = Array.isArray((job ?? mergePlan)?.selection?.update?.item_mappings) || Array.isArray((job ?? mergePlan)?.selection?.update?.item_groups);
      const actionLabel = unit.action === 'update' ? (explicitJob ? 'update（选定已有目标）' : 'update（保守更新既有目标）') : text(unit.action);
      const targetLabel = unit.action === 'update' ? (explicitJob ? '已选 target_id' : '历史映射 target_id') : '计划 target_id';
      li.append(el(document, 'strong', '', text(unit.kind) + ' · ' + actionLabel + ' · ' + text(unit.status)));
      li.append(el(document, 'p', 'hint', 'ordinal ' + text(unit.ordinal) + ' · source_ref ' + text(unit.source_ref) + ' → ' + targetLabel + ' ' + text(unit.target_id)));
      if (updateEnabled || unit.action === 'update') {
        li.append(el(document, 'p', 'hint', 'base_target_revision ' + text(unit.base_target_revision, '无')
          + (explicitJob ? '（只读；按选择时的版本冻结' : '（只读；由 Core 计划绑定，UI 不提交/不修改') + (unit.action === 'create' ? '；create 为 null' : '') + '）'));
      }
      li.append(el(document, 'p', 'hint', 'source_digest ' + mergeDigestText(unit.source_digest) + ' · unit_digest ' + mergeDigestText(unit.unit_digest)
        + ' · applied_revision ' + text(unit.applied_revision, '无') + ' · error ' + text(unit.error?.code, '无')));
      return li;
    });
    const mappings = list(job?.mappings ?? mergePlan?.mappings);
    mergeRowHost($('settings-kb-merge-mappings'), mappings, mapping => {
      const li = el(document, 'li', 'card settings-kb-merge-mapping');
      li.append(el(document, 'strong', '', text(mapping.kind) + ' · ' + text(mapping.status)));
      li.append(el(document, 'p', 'hint', 'source_ref ' + text(mapping.source_ref) + ' · target_id ' + text(mapping.target_id)
        + ' · source_key ' + clipped(mapping.source_key, 300) + ' → target_key ' + clipped(mapping.target_key, 300)
        + ' · error ' + text(mapping.error?.code, '无')));
      return li;
    });
    const jobsHost = $('settings-kb-merge-jobs');
    if (jobsHost) {
      jobsHost.replaceChildren();
      if (!mergeJobs.length) jobsHost.append(el(document, 'li', 'empty', '尚未读取任务列表；list 不自动轮询。'));
      for (const summary of mergeJobs) {
        const li = el(document, 'li', 'card settings-kb-merge-job');
        const head = el(document, 'div', 'settings-kb-merge-job-head');
        head.append(el(document, 'strong', '', text(summary.status) + ' · ' + mergeJobCounts(summary)));
        li.append(head);
        li.append(el(document, 'p', 'hint', 'job_id ' + summary.id + ' · revision ' + text(summary.revision)
          + ' · plan_digest ' + mergeDigestText(summary.plan_digest) + ' · source ' + mergeDigestText(summary.source_digest)
          + ' · target ' + mergeDigestText(summary.target_digest) + ' · error ' + text(summary.error?.code, '无')));
        const open = el(document, 'button', '', '打开任务');
        open.type = 'button'; open.disabled = busy; open.onclick = () => void selectMergeJob(summary.id);
        li.append(open); jobsHost.append(li);
      }
    }
  }
  async function previewMerge() {
    if (!mergeReadSupported()) { setMergeStatus('当前 Core 未声明 kb.merge；merge 不可用。', 'is-error'); return false; }
    if (!mergeSourceRequestCurrent()) return false;
    if (mergeBarrierBlocks('preview')) return false;
    if (mergeBusy) return false;
    if (mergeUpdateEnabled && !mergeUpdateSupported()) {
      setMergeStatus('当前 summary 未声明 conservative_v1；不能发送 update preview。', 'is-error'); return false;
    }
    if (mergeUpdateEnabled && !mergeReadGranted()) {
      setMergeStatus('更新 preview 需要 global 读取 Grant；请先在上方显式授权，UI 不会自动授予。', 'is-error'); return false;
    }
    const mappingRequest = mergeExplicitEnabled ? mappingDraft.params() : null;
    if (mergeExplicitEnabled && !mappingRequest) { setMergeStatus('请选择当前已授权的源与目标映射后再预览。','is-error'); return false; }
    const request = ++mergeSequence, expectedSession = state.session?.id ?? null;
    const params = {source_scope:'workspace',...mergeForeignParams(),...(mappingRequest ?? {})};
    if (mergeSourceOpted()) params.allow_archived_source = true;
    if (mergeExplicitEnabled) { mergePreview = null; mergePlan = null; mergeJob = null; }
    if (mergeUpdateEnabled) params.update = {};
    mergeBusy = 'preview'; renderMerge();
    setMergeStatus(mergeExplicitEnabled ? '正在按选择的映射预览目标变更…' : mergeUpdateEnabled
      ? '正在 preview update（conservative_v1）… 只发送 update:{}；不本地推断映射/digest。'
      : '正在 preview active workspace… 不自动应用，不计算本地 digest。');
    try {
      const result = await rpc.call('kb.merge.preview', params);
      if (!mergeCurrent(request, expectedSession)) return false;
      if (!mergePreviewValid(result,mappingRequest)) {
        setMergeStatus('merge preview 响应未通过 scope/source/target/digest/counts/selection/busy 校验；未应用。', 'is-error');
        return false;
      }
      mergePreview = result; mergePlan = null; mergeJob = null;
      mergeBusy = null; renderMerge();
      setMergeStatus('已 preview active workspace：' + text(result.counts?.items, '?') + ' items；不含 drafts/pending proposals。', 'is-ok');
      return true;
    } catch (error) {
      if (!mergeCurrent(request, expectedSession)) return false;
      setMergeStatus(mergeErrorText(error) + '；没有自动重试，也不会自动 Grant。', 'is-error');
      return false;
    } finally {
      if (mergeCurrent(request, expectedSession)) { mergeBusy = null; renderMerge(); }
    }
  }
  function renderCandidateReview() {
    const review=mergeJob?.candidate_review;
    setHidden('settings-kb-merge-candidate-review',!review);
    const host=$('settings-kb-merge-candidate-review-fields');if(!host || candidateReviewRendered===review)return;
    candidateReviewRendered=review;host.replaceChildren();if(!review)return;
    for(const row of review.projections){
      const card=el(document,'div','card');card.append(el(document,'strong','settings-team-context','来源 '+row.source_ref));
      for(const [name,value] of Object.entries(row.fields)){
        const details=el(document,'details');details.dataset.candidatePlanField=name;
        details.append(el(document,'summary','',CANDIDATE_FIELD_LABELS[name]??name));
        details.append(el(document,'p','hint settings-team-context',value.bytes+' 字节 · SHA-256 '+value.sha256+(value.truncated?' · 内容已截取，审核前需核对完整内容。':'')));
        details.append(boundedPre(document,value.excerpt,'settings-team-context'));card.append(details);
      }
      const edited=mergeJob.selection.candidate_source.content_edits?.items.find(item=>item.source_item_id===row.source_ref);
      if(edited){
        card.append(el(document,'p','hint','以下文本已整理为待审目标内容；上方保留原来源。确认前请核对完整目标，标签、证据和关系继续按所选来源合并。'));
        for(const [name,value] of Object.entries(edited.fields)){
          const details=el(document,'details');details.dataset.candidateEditedField=name;
          details.append(el(document,'summary','',(CANDIDATE_FIELD_LABELS[name]??name)+' · 整理后'));
          details.append(el(document,'p','hint settings-team-context',value.bytes+' 字节 · SHA-256 '+value.sha256+(value.truncated?' · 完整内容见目标阅读。':'')));
          details.append(boundedPre(document,value.excerpt,'settings-team-context'));card.append(details);
        }
      }
      host.append(card);
    }
  }
  function renderCandidateTargetReview(){
    const data=mergeCandidateReview.snapshot(),available=mergeCandidateReview.available();
    const locked=!available || data.busy || !!mergeBusy || !!mergeApplyInFlight || !!mergeBarrier;
    setHidden('settings-kb-merge-target-review',!available && !data.target);
    const targets=$('settings-kb-merge-target-review-choices');
    if(targets){
      targets.replaceChildren();
      if(available)for(const target of new Set(mergeJob.units.filter(unit=>unit.kind==='item').map(unit=>unit.target_id))){
        const confirmed=candidateConfirmations.snapshot().reviews.some(r=>r.target_item_id===target);
        const button=el(document,'button','settings-team-context',(confirmed?'已确认，重新核对目标 ':'核对完整目标 ')+target);button.type='button';button.disabled=!!locked;
        button.dataset.candidateReviewTarget=target;button.onclick=()=>void mergeCandidateReview.open(target);targets.append(button);
      }
    }
    setText('settings-kb-merge-target-review-status',data.message);
    setText('settings-kb-merge-target-review-meta',data.review ? '目标 '+data.target+' · 主来源 '+data.review.primary_source_item_id
      +' · '+data.review.source_item_ids.length+' 个来源 · '+(data.review.action==='create'?'创建新目标':'更新目标版本 '+data.review.expected_target_revision)
      +(data.review.conflicts.length?'；方案仍有 '+data.review.conflicts.length+' 项冲突。':'') : '');
    const host=$('settings-kb-merge-target-review-fields');
    if(host){
      const same=host.dataset.reviewDigest===data.review?.review_digest;
      const opened=new Set(same?[...host.children].filter(node=>node.open).map(node=>node.dataset.candidateTargetField):[]);
      host.replaceChildren();host.dataset.reviewDigest=data.review?.review_digest??'';
      if(data.review)for(const name of TARGET_FIELDS){
        const value=data.review.fields[name],details=el(document,'details');details.dataset.candidateTargetField=name;details.open=opened.has(name);
        details.append(el(document,'summary','',CANDIDATE_FIELD_LABELS[name]??name));
        details.append(el(document,'p','hint settings-team-context',value.bytes+' 字节 · SHA-256 '+value.sha256+(value.truncated?' · 以下为摘录。':'')));
        details.append(boundedPre(document,value.excerpt,'settings-team-context'));
        if(state.capabilities?.has?.(CANDIDATE_REVIEW_CONTENT)){
          const button=el(document,'button','','读取完整字段');button.type='button';button.disabled=!!locked;
          button.dataset.candidateTargetRead=name;button.onclick=()=>void mergeCandidateReview.read(name);details.append(button);
        }
        host.append(details);
      }
    }
    setHidden('settings-kb-merge-target-review-content',!data.field);
    setText('settings-kb-merge-target-review-field',data.field ? (CANDIDATE_FIELD_LABELS[data.field]??data.field)+' · 目标 '+data.target : '');
    setText('settings-kb-merge-target-review-range',data.part ? '目标内容字节 '+data.part.offset+'–'+data.part.next_offset+' / '+data.part.fingerprint.bytes
      +(data.part.eof?'，已到末尾。':'，仍有后续内容。') : '每次读取最多 16 KiB；请逐片核对。');
    setText('settings-kb-merge-target-review-text',data.part?.text??'');
    for(const [name,disabled]of [['first',!data.review],['prev',!data.part||!data.hasPrevious],['next',!data.part||data.part.eof]]){
      const button=$('settings-kb-merge-target-review-'+name);if(button){button.disabled=!!(locked||disabled||!state.capabilities?.has?.(CANDIDATE_REVIEW_CONTENT));
        button.onclick=()=>void mergeCandidateReview.read(data.field,name);}
    }
    const confirm=$('settings-kb-merge-target-confirm');
    if(confirm){confirm.hidden=!state.capabilities?.has?.(CANDIDATE_APPLY)||mergeJob?.status!=='planned';
      confirm.disabled=locked||!candidateConfirmations.canConfirm(data);
      confirm.onclick=()=>candidateConfirmations.confirm(mergeCandidateReview.snapshot());}
    setText('settings-kb-merge-target-read-progress',!data.review?'':data.remaining.length
      ?'确认前请读完：'+data.remaining.map(name=>CANDIDATE_FIELD_LABELS[name]??name).join('、')
      :'完整字段已展示；请核对内容后确认本目标。');
  }
  function renderOrganization(){
    const available=kbOrganization.available(),data=kbOrganization.snapshot(),models=organizationModels();
    const supported=kbSupported(state)&&scope==='workspace'&&ORGANIZATION_CAPABILITIES.every(cap=>state.capabilities?.has(cap));
    setHidden('settings-kb-organization',!supported);
    const modelNode=$('settings-kb-organization-model'),signature=JSON.stringify(models);
    if(modelNode){
      if(signature!==organizationModelSignature){modelNode.replaceChildren(option('','选择整理模型'));
        for(const model of models)modelNode.append(option(JSON.stringify({provider_id:model.provider_id,model_id:model.model_id}),model.label));
        organizationModelSignature=signature;
      }
      modelNode.value=data.selection?JSON.stringify(data.selection):'';modelNode.disabled=!available||!!data.busy;
    }
    const instructions=$('settings-kb-organization-instructions');
    if(instructions){if(instructions.value!==data.instructions)instructions.value=data.instructions;instructions.disabled=!available||!!data.busy;}
    setText('settings-kb-organization-accounting',available
      ?'记入当前会话：'+text(state.session?.title||state.data?.session?.title||state.session?.id,'未选择')+'。输入输出保留，可在会话导出中回放。'
      :'请先读取知识库并确认全局及来源读取权限。');
    setText('settings-kb-organization-parent',mergeJob?.selection?.candidate_source
      ?data.record?.status==='completed'&&data.record.parent_job_id===mergeJob.id
        ?'原方案 '+mergeJob.id+' 已由新待审方案替换，旧内容保留。请打开新方案审核。'
        :'当前方案 '+mergeJob.id+' · '+(mergeJob.status==='planned'?'待审':'已结束')+'。整理成功会保存新方案并取消本方案，保留旧内容。'
      :'请先保存或打开一个无冲突的候选方案，再选择整理模型。');
    setText('settings-kb-organization-size',bytes(data.instructions)+' / 4096 字节'+(bytes(data.instructions)>4096?'；请缩短整理要求。':''));
    const disabled=!available||!!data.busy||!!mergeBusy||!!mergeApplyInFlight||!!mergeBarrier||mergeApplyUncertain||mergeJobReloadRequired;
    for(const [name,off] of [['start',!kbOrganization.canStart()],['list',disabled],['next',disabled||!data.page?.next_after],
      ['refresh',disabled||!(data.unknown||data.record)],['cancel',disabled||!data.canCancel],['open',disabled||!data.canOpen]]){
      const button=$('settings-kb-organization-'+name);if(button)button.disabled=off;
    }
    const names={prepared:'已准备',requesting:'正在整理',ready:'正在保存',completed:'新方案待审核',cancelled:'已停止',failed:'失败',interrupted:'已中断'};
    setText('settings-kb-organization-status',data.message||'尚未发起整理或读取记录。');
    const row=data.record;
    setText('settings-kb-organization-record',row?'操作 '+row.operation_id+' · '+names[row.status]+' · 会话 '+row.session_id
      +' · '+row.selection.provider_id+' / '+row.selection.model_id+(row.failure_code?' · '+row.failure_code:'')
      :(data.unknown?'操作 '+data.unknown.operation_id+' 的结果尚未核对。':''));
    setText('settings-kb-organization-page',data.page?'本页 '+data.page.operations.length+' 条，共 '+data.page.total+' 条；按操作编号排序。':'');
    const host=$('settings-kb-organization-records');if(host){host.replaceChildren();for(const row of data.page?.operations??[]){
      const li=el(document,'li','card');li.append(el(document,'strong','',names[row.status]+' · '+(formatLocalTime(row.created_at)??'不可得')));
      li.append(el(document,'p','hint','操作 '+row.operation_id+' · 原方案 '+row.parent_job_id+' · 会话 '+row.session_id));
      const open=el(document,'button','','查看状态');open.type='button';open.disabled=disabled;open.onclick=()=>void kbOrganization.get(row.operation_id);li.append(open);host.append(li);
    }}
  }
  function renderCandidateApplication(){
    // A lost capability can invalidate a write without changing the legacy merge capability.
    if(mergeApplyInFlight?.candidate && mergeApplyInFlight.binding!==candidateConfirmations.binding()){
      installMergeBarrier(mergeApplyInFlight.jobId,mergeApplyInFlight.planDigest,{uncertain:true});
      mergeApplyInFlight=null;mergeBusy=null;mergeSequence++;
      setMergeStatus('确认上下文已变化；应用结果须通过任务列表和原任务详情核对。','is-error');
    }
    const job=mergeJob,visible=kbSupported(state)&&scope==='workspace'&&mergeReadSupported()&&mergeReadGranted()
      &&foreignSource.ready()&&!!job?.selection?.candidate_source;
    const receipt=visible?job.candidate_application:null,data=candidateConfirmations.snapshot();
    setHidden('settings-kb-merge-candidate-application',!visible);
    const targets=visible?new Set(job.units.filter(u=>u.kind==='item').map(u=>u.target_id)).size:0;
    setText('settings-kb-merge-candidate-confirmations',!visible?'':receipt
      ?'已完成 '+receipt.target_reviews.length+' 个目标；来源草稿和提案状态保持不变。'
      :job.status==='cancelled'?'方案已取消，不能应用。':job.conflicts.length
        ?'方案有冲突；请调整来源或分组，再保存新方案。'
        :kbOrganization.blocks(job)?'整理结果尚待核对；请刷新整理状态并打开新方案后重新审核。'
          :'已确认 '+data.reviews.length+' / '+targets+' 个目标。'+(!list(grants).some(g=>g.scope==='write')?' 应用前需要全局写入授权。':''));
    setText('settings-kb-merge-candidate-receipt',receipt?'确认时间 '+receipt.confirmed_at+' · 操作编号 '+receipt.operation_id+' · 任务版本 '+receipt.job_revision:'');
    setHidden('settings-kb-merge-candidate-receipt',!receipt);
    const rows=$('settings-kb-merge-candidate-confirmed-targets');
    if(rows){rows.replaceChildren();if(visible&&!receipt)for(const review of data.reviews){
      const row=el(document,'li','card settings-team-context','已确认目标 '+review.target_item_id);
      const button=el(document,'button','','撤回确认');button.type='button';button.disabled=!!mergeBusy||!!mergeBarrier||!!mergeApplyInFlight;
      button.dataset.candidateUnconfirm=review.target_item_id;button.onclick=()=>{if(button.disabled)return;candidateConfirmations.invalidate(review.target_item_id);renderMerge();};
      row.append(button);rows.append(row);
    }}
    const apply=$('settings-kb-merge-candidate-apply');if(apply){apply.hidden=!visible||!state.capabilities?.has?.(CANDIDATE_APPLY)||job.status!=='planned';
      apply.disabled=!data.complete||mergeCandidateReview.snapshot().busy;}
  }
  function setCandidateTargetMode(next){
    if(!['new','existing','grouped'].includes(next)||mergeModeLocked()||candidateTargets.snapshot().busy
      ||(next==='existing'&&!mergeExplicitSupported())||(next==='grouped'&&!mergeGroupsSupported()))return false;
    if(next===candidateTargetMode)return true;
    candidateTargetMode=next;candidateTargets.reset();candidatePlanAttempt=null;renderMerge();return true;
  }
  function renderCandidateTargets(){
    const data=candidateTargets.snapshot(),preview=mergeCandidates.snapshot().preview;
    const supported=!!state.capabilities?.has?.(CANDIDATE_PLAN),locked=mergeModeLocked()||data.busy||!preview||!mergeReadGranted();
    setHidden('settings-kb-merge-candidate-targets',!supported||scope!=='workspace');
    const mode=$('settings-kb-merge-candidate-target-mode');
    if(mode){
      mode.replaceChildren();mode.append(option('new','每个来源新建一个目标'));
      if(mergeExplicitSupported()||candidateTargetMode==='existing')mode.append(option('existing','分别选择已有目标'));
      if(mergeGroupsSupported()||candidateTargetMode==='grouped')mode.append(option('grouped','同一目标接收多个来源'));
      mode.value=candidateTargetMode;mode.disabled=!!(mergeModeLocked()||data.busy);
      mode.onchange=()=>setCandidateTargetMode(mode.value);
    }
    setHidden('settings-kb-merge-candidate-target-choices',candidateTargetMode==='new');
    const supportedMode=candidateTargetMode==='grouped'?mergeGroupsSupported():mergeExplicitSupported();
    const disabled=locked||!supportedMode||!!data.issue;
    function choices(nodeId,rows,prompt,label){const node=$(nodeId);if(!node)return;const prior=node.value;
      node.replaceChildren();node.append(option('',prompt));for(const row of rows)node.append(option(row.id,label(row)));
      node.value=rows.some(row=>row.id===prior)?prior:'';node.disabled=!!disabled;}
    choices('settings-kb-merge-candidate-source-choice',data.sources,'选择本次预览中的来源',
      row=>({draft:'草稿',proposal:'待审提案',active:'已生效条目'}[row.kind])+' · '+row.title+' · v'+row.revision);
    choices('settings-kb-merge-candidate-target-choice',data.targets,'读取并选择已有全局目标',row=>row.title+' · v'+row.revision);
    for(const [name,blocked,action]of [
      ['read',false,()=>candidateTargets.read(0)],
      ['prev',!data.page||data.page.offset===0,()=>candidateTargets.read(Math.max(0,data.page.offset-20))],
      ['next',!data.page||data.page.offset+20>=data.page.total,()=>candidateTargets.read(data.page.offset+20)],
      ['add',data.rows.length>=64,()=>candidateTargets.add(value('settings-kb-merge-candidate-source-choice'),value('settings-kb-merge-candidate-target-choice'))],
    ]){const button=$('settings-kb-merge-candidate-target-'+name);if(button){button.disabled=!!(disabled||blocked);button.onclick=()=>void action();}}
    setText('settings-kb-merge-candidate-target-page',data.page?'目标 '+(data.page.offset+(data.targets.length?1:0))+'–'+(data.page.offset+data.targets.length)+' / '+data.page.total:'尚未读取目标列表。');
    setText('settings-kb-merge-candidate-target-status',data.issue||(!mergeReadGranted()?'选择目标需要全局读取授权。':candidateTargetMode!=='new'&&!supportedMode
      ?'当前 Core 不支持已选目标模式；请恢复能力或明确选择其他模式。':candidateTargetMode==='new'?'每个候选单独新建目标。'
      :data.message+(data.rows.length!==data.sources.length?'；已映射 '+data.rows.length+' / '+data.sources.length+' 个来源，全部选定后才能保存。':'')));
    const host=$('settings-kb-merge-candidate-target-rows');if(host){host.replaceChildren();for(const row of data.rows){
      const card=el(document,'li','card');card.append(el(document,'strong','',row.source.title+' → '+row.target.title));
      card.append(el(document,'p','hint settings-team-context',row.source.id+' → '+row.target.id+' · 目标版本 '+row.target.revision));
      if(candidateTargetMode==='grouped'){
        const members=data.rows.filter(r=>r.target.id===row.target.id),primary=members.length===1?row.source.id:data.primaries[row.target.id];
        card.append(el(document,'p','hint',primary===row.source.id?'主来源：采用标题、正文等单值字段；合并所有来源的集合。'
          :primary?'集合来源：并入标签、证据和关系。':'此目标尚未指定主来源。'));
        if(members.length>1){const choose=el(document,'button','',primary===row.source.id?'已选为主来源':'选为主来源');choose.type='button';
          choose.dataset.candidatePrimarySource=row.source.id;choose.disabled=!!(disabled||primary===row.source.id);
          choose.onclick=()=>candidateTargets.choosePrimary(row.target.id,row.source.id);card.append(choose);}
      }
      const remove=el(document,'button','','移除映射');remove.type='button';remove.disabled=!!disabled;remove.dataset.candidateTargetRemove=row.source.id;
      remove.onclick=()=>candidateTargets.remove(row.source.id);card.append(remove);host.append(card);
    }}
  }
  function candidatePlanBinding(){return JSON.stringify([scope,state.session?.id,state.epoch,state.connectionEpoch,state.authenticated,
    authorityGeneration,sourceAuthorityGeneration,foreignSource.snapshot().selected,mergeSourceOpted(),!!state.capabilities?.has?.(CANDIDATE_PLAN),candidateTargets.signature()]);}
  async function planCandidates(){
    const preview=mergeCandidates.snapshot().preview;
    if(!state.capabilities?.has?.(CANDIDATE_PLAN) || !mergeReadSupported() || !mergeCandidates.available() || !preview
      || mergeCandidates.snapshot().busy || mergeBusy || mergeApplyInFlight || !mergeReadGranted() || mergeBarrierBlocks('保存待审方案') || mergeWriteBlocked('plan'))return false;
    const update=candidateTargets.params();
    if(!update||candidateTargets.snapshot().busy||!!mergeJob&&['planned','applying','partial'].includes(mergeJob.status))return false;
    const binding=candidatePlanBinding();
    if(candidatePlanAttempt?.preview!==preview || candidatePlanAttempt.binding!==binding){
      candidatePlanAttempt={preview,binding,saved:false,params:{...mergeForeignParams(),allow_archived_source:mergeSourceOpted(),
        expected_source_scope_id:preview.source_scope_id,expected_source_policy:preview.source_policy,
        expected_preview_digest:preview.preview_digest,candidates:preview.selection,...update,operation_id:operationId()}};
    }
    if(candidatePlanAttempt.saved)return false;
    const attempt=candidatePlanAttempt,request=++mergeSequence,expectedSession=state.session?.id??null;
    mergeBusy='candidate-plan';renderMerge();setMergeStatus('正在冻结候选来源、目标和版本，保存待审方案。');
    const current=()=>mergeCurrent(request,expectedSession) && candidatePlanBinding()===binding && mergeCandidates.snapshot().preview===preview;
    try{
      const result=await rpc.call(CANDIDATE_PLAN,attempt.params);
      if(!current())return false;
      if(!mergeScopesValid(result) || !mergeJobValid(result.job,true) || !candidatePlanMatches(result,preview,update))throw Error('待审方案与已选择的来源、版本或目标不匹配');
      attempt.saved=true;mergePreview=null;mergePlan=result;mergeJob=result.job;
      setMergeStatus('已保存待审方案 '+result.job.id+'；源内容和提案状态未改变，目标尚未写入。','is-ok');return true;
    }catch(error){
      if(current())setMergeStatus(mergeErrorText(error)+'；未应用方案。若保存结果未知，可再次点击，使用同一操作编号核对结果。','is-error');return false;
    }finally{if(mergeCurrent(request,expectedSession)){mergeBusy=null;renderMerge();}}
  }
  async function planMerge() {
    if (!mergeReadSupported()) { setMergeStatus('当前 Core 未声明 kb.merge；不能 plan。', 'is-error'); return false; }
    if (!loaded) { setMergeStatus('KB 尚未加载或归档状态未对账；plan 未发送，请先显式刷新。', 'is-error'); return false; }
    if (mergeWriteBlocked('plan')) return false;
    if (mergeBarrierBlocks('plan')) return false;
    if (mergeBusy) return false;
    if (!mergePreview || !mergeDigestValid(mergePreview.source_digest)) {
      setMergeStatus('请先 preview active workspace；plan 只使用服务端返回的 source_digest。', 'is-error'); return false;
    }
    if (mergeUpdateEnabled && !mergeUpdateSupported()) {
      setMergeStatus('当前 summary 未声明 conservative_v1；不能发送 update plan。', 'is-error'); return false;
    }
    if (mergeUpdateEnabled && !mergeReadGranted()) {
      setMergeStatus('更新 plan 需要 global 读取 Grant；请先在上方显式授权，UI 不会自动授予。', 'is-error'); return false;
    }
    const mappingRequest = mergeExplicitEnabled ? mappingDraft.params() : null;
    if (mergeExplicitEnabled && (!mappingRequest || !validMappingSelection(mergePreview.selection,mappingRequest))) {
      setMergeStatus('映射或授权已变化，请重新选择并预览。','is-error'); return false;
    }
    const request = ++mergeSequence, expectedSession = state.session?.id ?? null;
    const params = {source_scope:'workspace', target_scope:'global',...mergeForeignParams(),
      expected_source_digest:mergePreview.source_digest,...(mappingRequest ?? {})};
    if (mergeSourceOpted()) params.allow_archived_source = true;
    if (mergeUpdateEnabled) params.update = {};
    mergeBusy = 'plan'; renderMerge();
    setMergeStatus(mergeExplicitEnabled ? '正在冻结已选目标、版本和变更摘要…' : mergeUpdateEnabled
      ? '正在生成 update 计划… 需要 global 读取 Grant；只发送 update:{}，不写 target。'
      : '正在生成计划… 需要 global 读取 Grant；不写 global 目标。');
    try {
      const result = await rpc.call('kb.merge.plan', params);
      if (!mergeCurrent(request, expectedSession)) return false;
      if (!mergePlanValid(result,mappingRequest)) {
        setMergeStatus('merge plan 响应未通过 scope/job/digest/status/units/mappings 校验；未选中。', 'is-error');
        return false;
      }
      mergePlan = result; mergeJob = result.job;
      mergeBusy = null; renderMerge();
      setMergeStatus('计划已生成：' + list(result.units).length + ' units / ' + list(result.mappings).length
        + ' mappings；job ' + result.job.id + ' 仍为 planned，global 目标尚未写入。', 'is-ok');
      return true;
    } catch (error) {
      if (!mergeCurrent(request, expectedSession)) return false;
      setMergeStatus(mergeErrorText(error) + '；保留当前 preview，计划未应用。', 'is-error');
      return false;
    } finally {
      if (mergeCurrent(request, expectedSession)) { mergeBusy = null; renderMerge(); }
    }
  }
  async function refreshMergeJobs() {
    if (!mergeSourceRequestCurrent()) return false;
    if (!mergeReadSupported()) { setMergeStatus('当前 Core 未声明 kb.merge；不能 list。', 'is-error'); return false; }
    if (mergeBusy) return false;
    const request = ++mergeSequence, expectedSession = state.session?.id ?? null;
    if (mergeBarrier) mergeBarrier.listConfirmed = false;
    mergeBusy = 'list'; renderMerge(); setMergeStatus('正在读取 merge 任务列表… 不轮询、不自动重试。');
    try {
      const result = await rpc.call('kb.merge.list', {source_scope:'workspace',...mergeForeignParams()});
      if (!mergeCurrent(request, expectedSession)) return false;
      if (!mergeScopesValid(result, false) || !Array.isArray(result.jobs)
          || !Number.isSafeInteger(Number(result.total)) || Number(result.total) !== result.jobs.length
          || !result.jobs.every(job => mergeJobValid(job, false))) {
        setMergeStatus('merge list 响应未通过 scope/job/id/digest/revision/status 校验；整页拒绝。', 'is-error');
        return false;
      }
      mergeJobs = result.jobs;
      const original = mergeBarrier
        ? mergeJobs.find(job => job.id === mergeBarrier.jobId && job.plan_digest === mergeBarrier.planDigest)
        : null;
      if (mergeBarrier) mergeBarrier.listConfirmed = !!original;
      const current = mergeJob ? mergeJobs.find(job => job.id === mergeJob.id) : null;
      if (current && (current.revision !== mergeJob.revision || current.status !== mergeJob.status)) {
        installMergeBarrierForJob(mergeJob, {uncertain:false});
      }
      mergeBusy = null; renderMerge();
      if (mergeBarrier) {
        setMergeStatus(original
          ? 'list 已确认对账屏障原 job（id/plan_digest 匹配）；仍需显式打开该 job 的 get 详情才解除。'
          : 'list 未确认对账屏障原 job（id/plan_digest 不匹配或未返回）；barrier 保留，禁止 preview/plan/apply/cancel。',
        original ? 'is-ok' : 'is-error');
      } else {
        setMergeStatus('已读取 ' + mergeJobs.length + ' 个任务（summary 无 units/mappings；完整内容需打开任务）。', 'is-ok');
      }
      return true;
    } catch (error) {
      if (!mergeCurrent(request, expectedSession)) return false;
      setMergeStatus(mergeErrorText(error) + '；保留当前任务/草稿，不自动刷新。', 'is-error');
      return false;
    } finally {
      if (mergeCurrent(request, expectedSession)) { mergeBusy = null; renderMerge(); }
    }
  }
  async function selectMergeJob(id) {
    if (!mergeSourceRequestCurrent()) return false;
    if (!mergeReadSupported()) { setMergeStatus('当前 Core 未声明 kb.merge；不能 get。', 'is-error'); return false; }
    if (mergeBusy || !graphIsId(id)) return false;
    const request = ++mergeSequence, expectedSession = state.session?.id ?? null;
    mergeBusy = 'detail'; renderMerge(); setMergeStatus('正在读取 merge job 完整详情…');
    try {
      const result = await rpc.call('kb.merge.get', {source_scope:'workspace',...mergeForeignParams(), job_id:id});
      if (!mergeCurrent(request, expectedSession)) return false;
      if (!mergeScopesValid(result, false) || !mergeJobValid(result.job, true) || result.job.id !== id) {
        setMergeStatus('merge get 响应未通过 scope/job/id/digest/status/units-job 绑定校验；整页拒绝。', 'is-error');
        return false;
      }
      if (mergeBarrier && id === mergeBarrier.jobId && result.job.plan_digest !== mergeBarrier.planDigest) {
        setMergeStatus('get 返回的原对账 job plan_digest 不匹配；barrier 保留，禁止恢复写入。', 'is-error');
        return false;
      }
      if(mergeBarrier?.jobId===id && mergeBarrier.candidate && !candidateReconciliationMatches(result.job,mergeBarrier.candidate)){
        setMergeStatus('原候选任务的版本、确认范围或应用记录不匹配；结果尚未核对，继续禁止写入。','is-error');return false;
      }
      candidateConfirmations.reset();mergeCandidateReview.reset();
      mergeJob = result.job; mergePlan = null;
      if (mergeBarrier && id === mergeBarrier.jobId) {
        if (mergeBarrier.listConfirmed) {
          mergeBarrier = null; mergeApplyUncertain = false; mergeJobReloadRequired = false;
          mergeBusy = null; renderMerge();
          setMergeStatus('对账完成：list 已确认原 job，get 返回同 id/plan_digest 且 units/mappings 全部绑定；屏障解除。', 'is-ok');
        } else {
          mergeApplyUncertain = true; mergeJobReloadRequired = true;
          mergeBusy = null; renderMerge();
          setMergeStatus('已读取原 job 详情，但尚未由一次合法 list 确认（同 id+plan_digest）；barrier 保留，不能 apply/cancel。', 'is-error');
        }
        return true;
      }
      if (mergeBarrier) {
        mergeApplyUncertain = true; mergeJobReloadRequired = true;
        mergeBusy = null; renderMerge();
        setMergeStatus('已只读打开其它 job；原对账屏障仍保留（' + mergeBarrier.jobId + '），不会因此解除。', 'is-error');
        return true;
      }
      mergeApplyUncertain = false; mergeJobReloadRequired = false;
      mergeBusy = null; renderMerge();
      setMergeStatus('已读取 job ' + result.job.id + '；status ' + result.job.status + '，revision ' + result.job.revision + '。', 'is-ok');
      return true;
    } catch (error) {
      if (!mergeCurrent(request, expectedSession)) return false;
      setMergeStatus(mergeErrorText(error) + '；未自动重试。', 'is-error');
      return false;
    } finally {
      if (mergeCurrent(request, expectedSession)) { mergeBusy = null; renderMerge(); }
    }
  }
  function replaceMergeJobSummary(job) {
    const index = mergeJobs.findIndex(item => item.id === job.id);
    if (index >= 0) mergeJobs[index] = job;
  }
  async function applyCandidates(){
    if(mergeBusy||mergeApplyInFlight||mergeCandidateReview.snapshot().busy||!candidateConfirmations.complete()
      ||mergeBarrierBlocks('应用候选方案')||mergeWriteBlocked('apply'))return false;
    const before=mergeJob,jobId=before.id,digest=before.plan_digest,binding=candidateConfirmations.binding();
    const params={...mergeForeignParams(),job_id:jobId,plan_digest:digest,expected_revision:before.revision,
      target_reviews:candidateConfirmations.snapshot().reviews,operation_id:operationId(),confirm:true};
    const expectedSession=state.session?.id??null,request=++mergeSequence;
    mergeApplyInFlight={jobId,planDigest:digest,binding,candidate:{job_id:jobId,plan_digest:digest,
      source_digest:before.source_digest,target_digest:before.target_digest,expected_revision:before.revision,target_reviews:params.target_reviews}};
    mergeBusy='candidate-apply';renderMerge();setMergeStatus('正在应用已确认的全部目标；来源保持原状态。');
    const current=()=>mergeCurrent(request,expectedSession)&&candidateConfirmations.binding()===binding;
    try{
      const result=await rpc.call(CANDIDATE_APPLY,params);
      if(!current())return false;
      if(!mergeJobValid(result.job,true)||!candidateApplyMatches(result,before,params))throw Error('应用响应的目标、确认记录或任务版本不匹配');
      mergeApplyInFlight=null;mergeBusy=null;mergeJob=result.job;mergePlan=null;replaceMergeJobSummary(result.job);
      candidateConfirmations.reset();mergeCandidateReview.reset();mergeApplyUncertain=false;mergeJobReloadRequired=false;
      renderMerge();setMergeStatus('已应用全部确认目标，源草稿和待审提案保持原状态。','is-ok');return true;
    }catch(error){
      if(!current())return false;
      const code=error?.data?.code;
      if(['kb_grant_required','kb_grant_denied','kb_source_grant_denied'].includes(code)){
        mergeApplyInFlight=null;mergeBusy=null;candidateConfirmations.reset();
        if(code==='kb_source_grant_denied')foreignSource.deny();
        else{grants=[];invalidateGlobalRead('应用前的授权核对被拒绝；请重新读取授权并核对原方案。');}
        setMergeStatus('授权前置检查未通过，未发送目标写入；请重新授权并确认。','is-error');
      }else{
        installMergeBarrier(jobId,digest,{uncertain:true});candidateConfirmations.reset();
        setMergeStatus(mergeErrorText(error)+'；请刷新任务列表并打开原任务核对结果，再决定后续操作。','is-error');
      }
      return false;
    }finally{
      if(request===mergeSequence){
        if(mergeApplyInFlight && !current()){
          installMergeBarrier(jobId,digest,{uncertain:true});
          setMergeStatus('确认上下文已变化；请刷新任务列表并打开原任务核对应用结果。','is-error');
        }
        mergeApplyInFlight=null;mergeBusy=null;renderMerge();
      }
    }
  }
  async function applyMerge() {
    if (!mergeApplySupported()) { setMergeStatus('当前 Core 未声明 kb.merge.apply；应用不可用。', 'is-error'); return false; }
    if (!loaded) { setMergeStatus('KB 尚未加载或归档状态未对账；apply 未发送，请先显式刷新。', 'is-error'); return false; }
    if (mergeWriteBlocked('apply')) return false;
    if (mergeBarrierBlocks('apply')) return false;
    if (mergeBusy) return false;
    if (!mergeJob) { setMergeStatus('请先生成或读取 merge job。', 'is-error'); return false; }
    if (mergeJob.selection?.candidate_source) { setMergeStatus('待审目标方案需要独立审核，不能通过已生效条目的合并入口应用。','is-error'); return false; }
    if (mergeApplyUncertain) { setMergeStatus('上次 apply 结果未知；禁止自动重发/取消，请先刷新选中任务。', 'is-error'); return false; }
    if (mergeJobReloadRequired) { setMergeStatus('任务 revision/status 已变化；请先刷新选中任务。', 'is-error'); return false; }
    if (!['planned','applying','partial'].includes(mergeJob.status)) {
      setMergeStatus('job 已处于终态 ' + mergeJob.status + '，只读；不会自动重复 apply。', 'is-error'); return false;
    }
    if (!mergeDigestValid(mergeJob.plan_digest)) { setMergeStatus('缺少服务端 plan_digest，拒绝 apply。', 'is-error'); return false; }
    const jobId = mergeJob.id, digest = mergeJob.plan_digest, expectedSession = state.session?.id ?? null;
    const request = ++mergeSequence;
    mergeApplyInFlight = {jobId, planDigest:digest};
    mergeBusy = 'apply'; renderMerge();
    setMergeStatus('正在 apply（confirm=true）… 服务端会同步执行 unit；较大计划可能耗时，结果未知时禁止自动重发/取消。');
    try {
      const result = await rpc.call('kb.merge.apply', {...mergeForeignParams(),job_id:jobId, plan_digest:digest, confirm:true});
      if (!mergeCurrent(request, expectedSession)) return false;
      if (!mergeApplyResponseValid(result, jobId, digest)) {
        installMergeBarrier(jobId, digest, {uncertain:true});
        mergeBusy = null; renderMerge();
        setMergeStatus('apply 响应未通过 scope/job_id/plan_digest/status/units-job 绑定校验；结果按未知处理，对账屏障已设置。', 'is-error');
        return false;
      }
      if (mergeJob && result.job.revision < mergeJob.revision) {
        installMergeBarrier(jobId, digest, {uncertain:true});
        mergeBusy = null; renderMerge();
        setMergeStatus('apply 返回了较旧的 job revision；结果未知，对账屏障已设置。', 'is-error'); return false;
      }
      mergeApplyInFlight = null;
      mergeJob = result.job; mergePlan = null; replaceMergeJobSummary(result.job);
      mergeApplyUncertain = false; mergeJobReloadRequired = false; mergeBusy = null; renderMerge();
      if (result.job.status === 'completed') setMergeStatus('apply 已完成；源内容保持不变，目标按计划新增或更新。重复 apply 不再写新对象。', 'is-ok');
      else if (result.job.status === 'partial') setMergeStatus('apply 返回 partial（' + text(result.job.error?.code, '待续') + '）；可显式再次 apply 继续 pending，不自动重试。', 'is-error');
      else if (result.job.status === 'conflict' || result.job.status === 'failed') setMergeStatus('apply 返回终态 ' + result.job.status + '；只读，需重新 preview/plan。', 'is-error');
      else if (result.job.status === 'cancelled') setMergeStatus('job 已取消；pending unit 已 skipped，已应用目标不回滚。', 'is-ok');
      else setMergeStatus('apply 返回 status ' + result.job.status + '；请刷新任务核对，未自动重试。', 'is-error');
      return result.job.status === 'completed';
    } catch (error) {
      if (!mergeCurrent(request, expectedSession)) return false;
      const code = plain(error?.data) ? error.data.code : undefined;
      const grantPreflight = ['kb_grant_required','kb_grant_denied','kb_source_grant_denied'].includes(code) && error?.data?.phase !== 'step';
      if (code==='kb_source_grant_denied') {
        mergeApplyInFlight=null;
        if (!grantPreflight) installMergeBarrier(jobId,digest,{uncertain:false});
        foreignSource.deny(); return false;
      }
      mergeApplyInFlight = null;
      if (grantPreflight) {
        mergeApplyUncertain = false; mergeJobReloadRequired = false;
        setMergeStatus(mergeErrorText(error) + '；这是显式授权前置拒绝，可在授权区授权后重试，未设置对账屏障。', 'is-error');
      } else {
        installMergeBarrier(jobId, digest, {uncertain:true});
        setMergeStatus(mergeErrorText(error) + '；apply 错误不能从 Err 推断未写入，已设置对账屏障；禁止自动重发/取消，必须 list→get 原 job。', 'is-error');
      }
      return false;
    } finally {
      if (mergeCurrent(request, expectedSession)) { mergeApplyInFlight = null; mergeBusy = null; renderMerge(); }
    }
  }
  async function cancelMerge() {
    if(kbOrganization.blocks(mergeJob)){setMergeStatus('请先核对整理结果；进行中的整理可在整理区域停止。','is-error');return false;}
    if (!mergeApplySupported()) { setMergeStatus('当前 Core 未声明 kb.merge.apply；取消不可用。', 'is-error'); return false; }
    if (!loaded) { setMergeStatus('KB 尚未加载或归档状态未对账；cancel 未发送，请先显式刷新。', 'is-error'); return false; }
    if (mergeWriteBlocked('cancel')) return false;
    if (mergeBarrierBlocks('cancel')) return false;
    if (mergeBusy) return false;
    if (!mergeJob) { setMergeStatus('请先生成或读取 merge job。', 'is-error'); return false; }
    if (mergeApplyUncertain) { setMergeStatus('上次 apply 结果未知；禁止自动取消，请先刷新选中任务。', 'is-error'); return false; }
    if (mergeJobReloadRequired) { setMergeStatus('任务 revision/status 已变化；请先刷新选中任务。', 'is-error'); return false; }
    if (!['planned','applying','partial'].includes(mergeJob.status)) {
      setMergeStatus('job 已处于终态 ' + mergeJob.status + '，不能取消；终态只读。', 'is-error'); return false;
    }
    const jobId = mergeJob.id, expectedRevision = mergeJob.revision, digest = mergeJob.plan_digest;
    const expectedSession = state.session?.id ?? null;
    const request = ++mergeSequence;
    mergeApplyInFlight = {jobId,planDigest:digest};
    mergeBusy = 'cancel'; renderMerge();
    setMergeStatus('正在取消 job ' + jobId + '（expected_revision=' + expectedRevision + '）…');
    try {
      const result = await rpc.call('kb.merge.cancel', {source_scope:'workspace',...mergeForeignParams(), job_id:jobId, expected_revision:expectedRevision});
      if (!mergeCurrent(request, expectedSession)) return false;
      if (!mergeCancelResponseValid(result, jobId, expectedRevision, digest)) {
        installMergeBarrier(jobId, digest, {uncertain:true});
        mergeBusy = null; renderMerge();
        setMergeStatus('cancel 响应未通过 scope/job_id/plan_digest/revision/status/units-job 绑定校验；已设置对账屏障，不自动重试。', 'is-error');
        return false;
      }
      mergeApplyInFlight = null;
      mergeJob = result.job; mergePlan = null; replaceMergeJobSummary(result.job);
      mergeApplyUncertain = false; mergeJobReloadRequired = false; mergeBusy = null; renderMerge();
      setMergeStatus(result.job.status === 'cancelled'
        ? 'job 已取消：pending unit 变 skipped，已应用目标不回滚，源不变。'
        : 'cancel 返回终态 ' + result.job.status + '；未自动重试。', result.job.status === 'cancelled' ? 'is-ok' : 'is-error');
      return true;
    } catch (error) {
      if (!mergeCurrent(request, expectedSession)) return false;
      const code = plain(error?.data) ? error.data.code : undefined;
      mergeApplyInFlight = null;
      if (code === 'kb_source_grant_denied') { foreignSource.deny(); return false; }
      if (code === 'kb_grant_required' || code === 'kb_grant_denied') {
        mergeJobReloadRequired = false;
        setMergeStatus(mergeErrorText(error) + '；这是显式授权前置拒绝，可在授权区授权后重试，未设置对账屏障。', 'is-error');
      } else {
        installMergeBarrier(jobId, digest, {uncertain:true});
        setMergeStatus(mergeErrorText(error) + '；cancel 结果不能从 Err 推断，已设置对账屏障；禁止自动重试，必须 list→get 原 job。', 'is-error');
      }
      return false;
    } finally {
      if (mergeCurrent(request, expectedSession)) { mergeApplyInFlight = null; mergeBusy = null; renderMerge(); }
    }
  }
  function renderSearch() {
    const node = $('settings-kb-search-results'); if (!node) return;
    node.replaceChildren();
    for (const hit of searchHits) {
      const li = el(document, 'li', 'card settings-kb-search-hit');
      li.append(el(document, 'strong', '', hit.title));
      if (hit.archived) li.append(el(document, 'span', 'badge', '已归档'));
      li.append(el(document, 'p', '', hit.snippet));
      appendReadSummary(document, li, hit, {relations:true});
      const score = Number.isFinite(hit.score) ? shortNumber.format(hit.score) : '—';
      li.append(el(document, 'p', 'hint', 'id：' + hit.id + ' · score ' + score + ' · tags ' + list(hit.tags).join('、')));
      const open = el(document, 'button', '', '打开条目');
      open.type = 'button'; open.onclick = () => void selectItem(hit.id);
      li.append(open);
      const history = historyButton(hit); if (history) li.append(history);
      node.append(li);
    }
  }
  function render() {
    const scopeField = $('settings-kb-scope');
    if (scopeField) { scopeField.value = scope; scopeField.disabled = hostKbOnly(state); }
    renderSummary(); renderGrants(); renderCategories(); renderTags(); renderItems(); renderDetail(); renderEvidenceCandidate(); renderRelationCandidate(); renderSearch(); renderReview(); renderAudit(); renderGraph(); renderMerge(); renderArchive();
    kbExport.render();
    renderItemPagination(); renderSearchPagination();
    const disabled = !loaded || !!busy;
    const readOnly = archived();
    const writeDisabled = disabled || readOnly;
    setHidden('settings-kb-record-archive-filter', !recordArchiveSupported());
    const archiveMode = $('settings-kb-record-archive-mode');
    if (archiveMode) archiveMode.disabled = disabled || !!reviewBusy;
    const archiveButton = $('settings-kb-item-archive');
    if (archiveButton) archiveButton.hidden = !recordArchiveSupported();
    for (const id of ['settings-kb-category-create', 'settings-kb-category-rename', 'settings-kb-category-move',
      'settings-kb-tag-create', 'settings-kb-tag-rename', 'settings-kb-tag-delete',
      'settings-kb-item-create', 'settings-kb-item-update', 'settings-kb-item-delete',
      'settings-kb-item-import-btn', 'settings-kb-evidence-add',
      'settings-kb-relation-create', 'settings-kb-proposal-create']) {
      const node = $(id); if (node) node.disabled = writeDisabled;
    }
    for (const id of ['settings-kb-item-update', 'settings-kb-item-delete', 'settings-kb-item-archive']) {
      const node = $(id); if (node) node.disabled = writeDisabled || !selected || selected.archived;
    }
    for (const id of ['settings-kb-evidence-add', 'settings-kb-relation-create']) {
      const node = $(id); if (node) node.disabled = writeDisabled || !!selected?.archived;
    }
    for (const id of ['settings-kb-item-filter-apply', 'settings-kb-search']) {
      const node = $(id); if (node) node.disabled = disabled;
    }
    for (const id of ['settings-kb-category-name', 'settings-kb-category-parent', 'settings-kb-category-select',
      'settings-kb-category-rename-name', 'settings-kb-category-move-parent',
      'settings-kb-tag-name', 'settings-kb-tag-select',
      'settings-kb-item-category', 'settings-kb-item-status', 'settings-kb-item-title',
      'settings-kb-item-confidence', 'settings-kb-item-body', 'settings-kb-item-process',
      'settings-kb-item-structure', 'settings-kb-item-relation', 'settings-kb-item-tags',
      'settings-kb-item-labels', 'settings-kb-item-import',
      'settings-kb-evidence-kind', 'settings-kb-evidence-locator', 'settings-kb-evidence-excerpt',
      'settings-kb-relation-to', 'settings-kb-relation-type', 'settings-kb-relation-direction',
      'settings-kb-relation-process', 'settings-kb-relation-structure',
      'settings-kb-proposal-reason', 'settings-kb-review-reject-reason']) {
      const node = $(id); if (node) node.disabled = readOnly;
    }
    if (hostKbOnly(state)) {
      for (const id of ['settings-kb-item-import', 'settings-kb-item-import-btn']) {
        const field = $(id); if (field) field.disabled = true;
      }
    }
    renderGrantControls();
  }
  function renderGrantControls() {
    for (const id of ['settings-kb-refresh', 'settings-kb-grants-refresh', 'settings-kb-grant-read', 'settings-kb-grant-write', 'settings-kb-grant-revoke']) {
      const node = $(id); if (node) node.disabled = !!busy;
    }
  }
  function proposalListParams() {
    const params = scopeParams(recordArchiveParams());
    if (recordArchiveSupported()) {
      const tags = resolveTagIds(splitList(value('settings-kb-review-tag-filter')));
      if (tags.length) params.tag_ids = tags;
    }
    if (proposalStatus) params.status = proposalStatus;
    if (proposalOffset > 0) params.offset = proposalOffset;
    const limit = positivePageSize('settings-kb-review-page-size');
    if (limit !== null) params.limit = limit;
    return params;
  }
  function applyProposalPage(result) {
    proposals = list(result?.proposals);
    proposalOffset = Number.isSafeInteger(Number(result?.offset)) ? Number(result.offset) : 0;
    proposalLimitActual = Number.isSafeInteger(Number(result?.limit)) ? Number(result.limit) : 0;
    proposalTotal = Number.isSafeInteger(Number(result?.total)) ? Number(result.total) : 0;
  }
  async function loadProposals({reset = false, quiet = false} = {}) {
    if (!proposalReadSupported()) { renderReview(); return false; }
    if (reviewBusy) return false;
    if (reset) proposalOffset = 0;
    proposalStatus = value('settings-kb-review-status-filter');
    proposalPageSize = value('settings-kb-review-page-size');
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const request = ++reviewSequence;
    reviewBusy = 'proposals'; renderReview();
    if (!quiet) setStatus('正在读取 ' + scope + ' 提案队列…');
    try {
      const result = await rpc.call('kb.proposal.list', proposalListParams());
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      if (!validProposalPage(result, expectedScope, proposalStatus)) {
        setStatus('提案队列包含不属于当前 scope/status 或非对象的条目；整页拒绝，未应用 total/列表。', 'is-error');
        return false;
      }
      applyProposalPage(result);
      proposalQueueLoaded = true;
      reviewBusy = null; renderReview();
      if (!quiet) setStatus('提案队列已读取：共 ' + proposalTotal + ' 条。', 'is-ok');
      return true;
    } catch (error) {
      if (reviewCurrent(request, expectedScope, expectedSession)) setStatus(proposalErrorText(error) ?? '提案队列响应的 scope 与当前请求不一致，已忽略。', 'is-error');
      return false;
    } finally {
      if (reviewCurrent(request, expectedScope, expectedSession)) { reviewBusy = null; renderReview(); }
    }
  }
  async function selectProposal(id, {explicit = false} = {}) {
    if (!proposalReadSupported()) { setStatus('当前 Core 未声明 kb.proposals；审核队列不可用。', 'is-error'); return false; }
    if (!id || reviewBusy) return false;
    const previousId = selectedProposal?.id ?? null;
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const request = ++reviewSequence;
    reviewBusy = 'detail'; renderReview(); setStatus('正在读取提案…');
    try {
      const result = await rpc.call('kb.proposal.get', {scope:expectedScope, proposal_id:id, ...recordArchiveParams(true)});
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      if (!plain(result) || result.scope !== expectedScope || !plain(result.proposal)
          || result.proposal.scope !== expectedScope || result.proposal.id !== id) {
        setStatus('提案详情的 scope/id 与当前请求不一致，已忽略。', 'is-error'); return false;
      }
      const proposal = result.proposal;
      let target = null, targetWarning = '';
      if (proposal.target_item_id && (proposal.base_revision !== null || proposal.status === 'approved')) {
        try {
          const itemResult = await rpc.call('kb.item.get', {scope:expectedScope, id:proposal.target_item_id});
          if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
          if (itemResult?.scope === expectedScope && itemResult?.item?.id === proposal.target_item_id) target = itemResult.item;
          else targetWarning = '目标条目响应的 scope/id 不匹配，未采用当前值。';
        } catch (error) {
          if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
          const code = plain(error?.data) ? error.data.code : null;
          if (code !== 'kb_item_not_found') targetWarning = proposalErrorText(error) ?? '目标条目读取失败。';
        }
      }
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      selectedProposal = proposal;
      proposalTarget = target;
      if (previousId !== id) setValue('settings-kb-review-reject-reason', '');
      if (explicit || previousId !== id) proposalNeedsReload = false;
      reviewBusy = null; renderReview();
      setStatus(targetWarning || '已读取提案；批准/拒绝使用提案当前 revision 作 expected_revision。', targetWarning ? 'is-error' : 'is-ok');
      return true;
    } catch (error) {
      if (reviewCurrent(request, expectedScope, expectedSession)) setStatus(proposalErrorText(error) ?? '提案响应不属于当前 scope，已忽略。', 'is-error');
      return false;
    } finally {
      if (reviewCurrent(request, expectedScope, expectedSession)) { reviewBusy = null; renderReview(); }
    }
  }
  function reloadSelectedProposal() {
    if (!selectedProposal || reviewBusy) return;
    void selectProposal(selectedProposal.id, {explicit:true});
  }
  function markReviewConflict(error, expectedScope) {
    const data = plain(error?.data) ? error.data : null;
    if (!data || data.scope !== expectedScope) return false;
    if (['kb_proposal_conflict','kb_proposal_base_mismatch','kb_proposal_not_pending'].includes(data.code)) {
      proposalNeedsReload = true; return true;
    }
    return false;
  }
  function updateProposalInQueue(proposal) {
    const index = proposals.findIndex(item => item.id === proposal.id);
    if (index < 0) return;
    if (proposalStatus === 'pending_review' && proposal.status !== 'pending_review') {
      proposals.splice(index, 1);
      proposalTotal = Math.max(0, proposalTotal - 1);
    } else {
      proposals[index] = proposal;
    }
  }
  function updateTargetAfterApproval(item) {
    if (!item) return;
    items = items.map(existing => existing.id === item.id ? {...existing, ...item} : existing);
    if (historyItem?.id === item.id) {
      resetRevisionPager();
      if (historyOrigin === 'detail') historyItem = item;
      else {
        historyItem = {id:item.id,title:item.title,revisions:[]};
        revisionPaged = true;
        revisionStatus = '条目已变化，请重新读取保留历史。';
      }
      renderConfidenceHistory();
    }
    if (selected?.id === item.id) {
      selectionSequence++;
      selected = item;
      resetEvidenceCandidateDraft('active 条目已被批准结果更新；证据草稿已清空，避免旧 base 串数据。');
      resetRelationCandidateDraft('active 条目已被批准结果更新；关系草稿已清空，避免旧端点基准串数据。');
      renderDetail(); renderEvidenceCandidate(); renderRelationCandidate();
    }
    searchHits = searchHits.map(hit => hit.id === item.id ? {...hit, title:item.title} : hit);
    renderItems(); renderSearch(); renderItemPagination();
  }
  async function approveProposal() {
    if (!selectedProposal || !proposalReviewSupported()) { setStatus('批准需要 kb.review 能力。', 'is-error'); return; }
    if (selectedProposal.status !== 'pending_review') { setStatus('只有待审提案可以批准。', 'is-error'); return; }
    if (proposalNeedsReload) { setStatus('上次审核发生冲突/状态变化；必须先重新读取当前提案。', 'is-error'); return; }
    if(!reviewRelationsComplete()){setStatus('请先读取完整关系差异，再批准提案。','is-error');return false;}
    if (reviewBusy) return;
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const proposalId = selectedProposal.id, expectedRevision = selectedProposal.revision;
    const targetItemId = selectedProposal.target_item_id;
    const newItem = selectedProposal.base_revision === null;
    const request = ++reviewSequence;
    reviewBusy = 'approve'; renderReview(); setStatus('正在批准提案… 仅由 Core 应用 active 变更，不会调用 kb.item.update。');
    try {
      const result = await rpc.call('kb.proposal.approve', {scope:expectedScope, proposal_id:proposalId, expected_revision:expectedRevision});
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      if (!plain(result) || result.scope !== expectedScope
          || !proposalIdentityValid(result.proposal, expectedScope)
          || result.proposal.id !== proposalId || result.proposal.target_item_id !== targetItemId
          || result.proposal.status !== 'approved') {
        setStatus('批准响应未通过 scope/id/target/status 校验，已拒绝接收。', 'is-error'); return false;
      }
      // item is optional by contract: a repeated approve can return only the proposal/result
      // with its original applied_revision when active has since changed; never invent an item.
      if (result.item) {
        if (!plain(result.item) || result.item.id !== targetItemId || !Number.isSafeInteger(result.item.revision)
            || !Number.isSafeInteger(result.proposal.applied_revision)
            || result.item.revision !== result.proposal.applied_revision) {
          setStatus('批准响应 item 与 proposal target/applied_revision 不一致；未刷新列表或 active。', 'is-error'); return false;
        }
      }
      selectedProposal = result.proposal; proposalNeedsReload = false;
      if (result.item) proposalTarget = result.item;
      updateProposalInQueue(result.proposal);
      updateTargetAfterApproval(result.item);
      setValue('settings-kb-review-reject-reason', '');
      const refreshed = !newItem || await reloadItems({quiet:true});
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      reviewBusy = null; renderReview();
      const applied = Number.isSafeInteger(result.proposal?.applied_revision) ? ' applied_revision=' + result.proposal.applied_revision : '';
      setStatus(newItem
        ? '新条目已创建' + applied + '。' + (refreshed ? '已重新读取当前筛选的条目页。' : '条目列表尚未刷新，请手动刷新。')
        : '提案已批准；active revision 已由 Core 更新' + applied + '，未调用 kb.item.update。', 'is-ok');
      if (value('settings-kb-search-query').trim()) void runSearch();
      return true;
    } catch (error) {
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      markReviewConflict(error, expectedScope);
      setStatus(proposalErrorText(error) ?? '批准响应不属于当前 scope，已忽略。', 'is-error');
      renderReview();
      return false;
    } finally {
      if (reviewCurrent(request, expectedScope, expectedSession)) { reviewBusy = null; renderReview(); }
    }
  }
  async function rejectProposal() {
    if (!selectedProposal || !proposalReviewSupported()) { setStatus('拒绝需要 kb.review 能力。', 'is-error'); return; }
    if (selectedProposal.status !== 'pending_review') { setStatus('只有待审提案可以拒绝。', 'is-error'); return; }
    if (proposalNeedsReload) { setStatus('上次审核发生冲突/状态变化；必须先重新读取当前提案。', 'is-error'); return; }
    if (reviewBusy) return;
    const reason = value('settings-kb-review-reject-reason').trim();
    if (!reason) { setStatus('拒绝提案需要填写原因。', 'is-error'); return; }
    if (bytes(reason) > 4096) { setStatus('拒绝原因不能超过 4096 字节。', 'is-error'); return; }
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const proposalId = selectedProposal.id, expectedRevision = selectedProposal.revision;
    const targetItemId = selectedProposal.target_item_id;
    const request = ++reviewSequence;
    reviewBusy = 'reject'; renderReview(); setStatus('正在拒绝提案… 不会修改 active 条目。');
    try {
      const result = await rpc.call('kb.proposal.reject', {scope:expectedScope, proposal_id:proposalId,
        reason, expected_revision:expectedRevision});
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      if (!plain(result) || result.scope !== expectedScope
          || !proposalIdentityValid(result.proposal, expectedScope)
          || result.proposal.id !== proposalId || result.proposal.target_item_id !== targetItemId
          || result.proposal.status !== 'rejected') {
        setStatus('拒绝响应未通过 scope/id/target/status 校验，已拒绝接收。', 'is-error'); return false;
      }
      selectedProposal = result.proposal; proposalNeedsReload = false;
      updateProposalInQueue(result.proposal);
      setValue('settings-kb-review-reject-reason', '');
      reviewBusy = null; renderReview();
      setStatus('提案已拒绝；active 条目未被修改。', 'is-ok');
      return true;
    } catch (error) {
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      markReviewConflict(error, expectedScope);
      setStatus(proposalErrorText(error) ?? '拒绝响应不属于当前 scope，已忽略。', 'is-error');
      renderReview();
      return false;
    } finally {
      if (reviewCurrent(request, expectedScope, expectedSession)) { reviewBusy = null; renderReview(); }
    }
  }
  function candidateFromEditor(item) {
    const candidate = {};
    for (const [key, id] of [['title','settings-kb-item-title'], ['body','settings-kb-item-body'],
      ['process','settings-kb-item-process'], ['structure','settings-kb-item-structure'],
      ['relation_summary','settings-kb-item-relation']]) {
      const next = value(id);
      if (next !== text(item?.[key], '')) candidate[key] = next;
    }
    const status = value('settings-kb-item-status');
    if (status && status !== item?.status) candidate.status = status;
    const category = value('settings-kb-item-category');
    if (category && category !== item?.category_id) candidate.category_id = category;
    const confidenceRaw = value('settings-kb-item-confidence').trim();
    if (confidenceRaw) {
      const confidence = Number(confidenceRaw);
      if (Number.isFinite(confidence) && confidence !== item?.confidence) candidate.confidence = confidence;
    }
    const tags = resolveTagIds(splitList(value('settings-kb-item-tags')));
    const currentTags = resolveTagIds(list(item?.tags));
    if (JSON.stringify(tags) !== JSON.stringify(currentTags)) candidate.tags = tags;
    const labels = splitList(value('settings-kb-item-labels'));
    if (JSON.stringify(labels) !== JSON.stringify(list(item?.related_labels))) candidate.related_labels = labels;
    return candidate;
  }
  async function createProposalFromItem() {
    if (!proposalReadSupported()) { setStatus('当前 Core 未声明 kb.proposals；不能创建候选。', 'is-error'); return false; }
    if (!selected) { setStatus('请先打开一个条目。', 'is-error'); return; }
    if (reviewBusy) return false;
    const target = selected;
    const evidence = evidenceCandidateSupported() && evidenceDraftEnabled
      ? evidenceDraftPayload() : {ok:true, include:false};
    if (!evidence.ok) {
      evidenceDraftMessage = evidence.error;
      renderEvidenceCandidate();
      setStatus(evidence.error, 'is-error');
      return false;
    }
    const relations = relationCandidateSupported() && relationDraftEnabled
      ? relationDraftPayload() : {ok:true, include:false};
    if (!relations.ok) {
      relationDraftMessage = relations.error;
      renderRelationCandidate();
      setStatus(relations.error, 'is-error');
      return false;
    }
    const candidate = candidateFromEditor(target);
    if (evidence.include) candidate.evidence = evidence.rows;
    if (relations.include) {
      candidate.relations = relations.rows;
      candidate.relation_endpoint_revisions = relations.endpoints;
    }
    if (!Object.keys(candidate).length) { setStatus('当前编辑与选中条目没有差异；候选至少需要一个变化字段。', 'is-error'); return false; }
    const reason = value('settings-kb-proposal-reason').trim();
    if (!reason) { setStatus('提交审核需要填写变更原因。', 'is-error'); return false; }
    if (bytes(reason) > 4096) { setStatus('变更原因不能超过 4096 字节。', 'is-error'); return false; }
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const request = ++reviewSequence;
    reviewBusy = 'create'; renderReview(); setStatus('正在创建待审候选… 不会直接修改 active，也不计算 digest。');
    try {
      const result = await rpc.call('kb.proposal.create', {scope:expectedScope, target_item_id:target.id,
        base_revision:target.revision, candidate, reason});
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      if (!plain(result) || result.scope !== expectedScope
          || !proposalIdentityValid(result.proposal, expectedScope)
          || result.proposal.target_item_id !== target.id
          || result.proposal.status !== 'pending_review') {
        setStatus('创建候选响应未通过 session/scope/target/status/id/revision 校验，已拒绝接收。', 'is-error'); return false;
      }
      selectedProposal = result.proposal;
      proposalTarget = target;
      proposalNeedsReload = false;
      if (['', 'pending_review'].includes(proposalStatus)) {
        proposals = [result.proposal, ...proposals.filter(item => item.id !== result.proposal.id)];
        proposalTotal += 1;
      }
      setValue('settings-kb-proposal-reason', '');
      resetEvidenceCandidateDraft('候选已创建；证据草稿已重置为默认不修改。');
      resetRelationCandidateDraft('候选已创建；关系草稿已重置为默认不修改。');
      reviewBusy = null; renderReview(); renderEvidenceCandidate(); renderRelationCandidate();
      setStatus('已创建待审候选；active 条目未改变，等待 Core 审核。', 'is-ok');
      return true;
    } catch (error) {
      if (!reviewCurrent(request, expectedScope, expectedSession)) return false;
      setStatus(proposalErrorText(error) ?? '创建候选响应不属于当前 scope，已忽略。', 'is-error');
      return false;
    } finally {
      if (reviewCurrent(request, expectedScope, expectedSession)) { reviewBusy = null; renderReview(); }
    }
  }
  async function changeArchive(kind) {
    if (kind !== 'archive' && kind !== 'restore') return false;
    if (!archiveCapability()) {
      archiveStatus = '当前 Core 未声明 kb.scope.archive；不发送归档/恢复 RPC。';
      renderArchive(); return false;
    }
    if (scope !== 'workspace') {
      setStatus('归档/恢复仅适用于当前 workspace；global 不支持本地归档。', 'is-error');
      return false;
    }
    if (!loaded) { setStatus('请先读取当前 workspace 知识库，再归档或恢复。', 'is-error'); return false; }
    if (busy) return false;
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const isArchived = archived();
    if (kind === 'archive' && isArchived) { setStatus('当前 workspace 知识库已经是归档只读状态；未发送重复状态变更。', 'is-error'); return false; }
    if (kind === 'restore' && !isArchived) { setStatus('当前 workspace 知识库未归档；未发送恢复。', 'is-error'); return false; }
    const confirmed = globalThis.confirm?.(kind === 'archive'
      ? '归档当前工作区知识库？归档后所有 KB 写入将被拒绝，读/搜索/审计/导出仍可用；恢复后保留全部 UUID、revision、proposal 状态，不自动批准提案或恢复 Grant。'
      : '恢复当前工作区知识库写权限？不会自动批准提案、重放旧写入或恢复 Grant。');
    if (!confirmed) {
      archiveStatus = '已取消，未发送归档/恢复 RPC。';
      renderArchive(); return false;
    }
    let operation = archiveOperation;
    if (!operation || operation.kind !== kind || operation.scope !== expectedScope
        || operation.session !== expectedSession) {
      try {
        operation = {kind, scope:expectedScope, session:expectedSession, id:operationId()};
      } catch (error) {
        archiveStatus = String(error?.message ?? error).slice(0, 500) + '；未发送归档/恢复 RPC。';
        renderArchive(); return false;
      }
      archiveOperation = operation;
    }
    const request = ++archiveSequence;
    const params = {scope:'workspace', confirm:true, operation_id:operation.id};
    archiveStatus = kind === 'archive' ? '正在请求归档当前 workspace 知识库… 不会自动重试。' : '正在请求恢复当前 workspace 知识库… 不会自动重试。';
    busy = 'scope-archive'; render();
    try {
      const result = await rpc.call(kind === 'archive' ? KB_SCOPE_ARCHIVE_ACTION : KB_SCOPE_RESTORE_ACTION, params);
      if (!archiveActionCurrent(request, expectedScope, expectedSession)) {
        archiveStatus = '归档/恢复响应到达时 scope 或会话已变化，响应已丢弃，未更新本地归档状态。';
        return false;
      }
      if (!plain(result) || result.scope !== expectedScope
          || typeof result.archived !== 'boolean' || typeof result.changed !== 'boolean'
          || (result.operation_id !== null && typeof result.operation_id !== 'string')) {
        throw new Error('归档/恢复响应不符合固定合同，未应用本地状态');
      }
      if (result.operation_id !== operation.id) {
        throw new Error('归档/恢复响应 operation_id 与本次操作不一致，未应用本地状态');
      }
      const expectArchived = kind === 'archive';
      if (result.archived !== expectArchived) {
        throw new Error('归档/恢复响应 archived 与请求不一致，未应用本地状态');
      }
      // The response acknowledges this operation, but only a subsequent
      // summary read is authoritative for the current state. This avoids
      // applying a replayed old response over another client's later change.
      archiveOperation = null;
      summary = null; loaded = false;
      archiveDataScope = null; archiveDataSession = null;
      busy = null;
      archiveStatus = '操作已响应，正在重读 Core summary 作为当前归档状态…';
      setStatus(archiveStatus);
      render();
      const reloaded = await load();
      if (!reloaded) {
        archiveStatus = '归档/恢复操作已响应，但重读 Core summary 失败；保持写禁用，请显式刷新，不乐观启用写入。';
        setStatus(archiveStatus, 'is-error');
        renderArchive();
        return false;
      }
      const currentArchived = archived();
      if (currentArchived !== expectArchived) {
        archiveStatus = '操作已响应，但重读的当前归档状态与操作目标不同；banner 与写权限以 Core summary 为准，需显式复核。';
        setStatus(archiveStatus, 'is-error');
      } else {
        archiveStatus = result.changed
          ? (kind === 'archive' ? '已归档；KB 写入已禁用，读、搜索、审计和导出保留可用。' : '已恢复；KB 写入重新可用；未自动批准提案或恢复 Grant。')
          : (kind === 'archive' ? '知识库已经是归档状态；未重复写状态跃迁审计。' : '知识库已经是可写状态；未重复写状态跃迁审计。');
        setStatus(archiveStatus, 'is-ok');
      }
      render();
      return true;
    } catch (error) {
      if (!archiveActionCurrent(request, expectedScope, expectedSession)) return false;
      const originalError = String(error?.message ?? error).slice(0, 700);
      // The archive RPC may have committed even though its response was lost.
      // Never restore the old writable view from the local pre-request state:
      // clear it, reread the authoritative summary, and only trust that result.
      summary = null; loaded = false;
      archiveDataScope = null; archiveDataSession = null;
      busy = null;
      archiveStatus = '归档/恢复请求结果未知，正在只读重读 Core summary…';
      setStatus(archiveStatus);
      render();
      const reloaded = await load();
      if (!archiveActionCurrent(request, expectedScope, expectedSession)) return false;
      if (!reloaded) {
        archiveStatus = '操作结果未知且重读失败，需显式刷新。原始错误：' + originalError;
        setStatus(archiveStatus, 'is-error');
        renderArchive();
        return false;
      }
      const actualArchived = archived();
      archiveStatus = '归档/恢复请求返回错误：' + originalError + '；已只读重读 Core summary。当前状态：'
        + (actualArchived ? '已归档（只读）' : '未归档（写权限以 Core summary 为准）')
        + '；未自动重试。';
      setStatus(archiveStatus, 'is-error');
      render();
      return false;
    } finally {
      if (request === archiveSequence) { busy = null; render(); }
    }
  }
  async function loadGrants() {
    const request = ++grantRequest, connection = state.connectionEpoch, epoch = state.epoch;
    const valid = () => request === grantRequest && state.authenticated
      && connection === state.connectionEpoch && epoch === state.epoch;
    try {
      const result = await rpc.call('grant.list', {});
      if (!valid()) return false;
      if (!Array.isArray(result?.grants)) throw Error('授权列表响应无效');
      const previousReadIds = grants.filter(g => g.scope === 'read' && g.target === 'global').map(g => g.grant_id);
      grants = list(result?.grants);
      foreignSource.setGrants(result.workspace_kb);
      clearGrantHistory();
      try { grantHistory = parseGrantHistory(result.history); }
      catch { grantHistoryError = '授权记录格式无效，已清空记录视图；当前授权仍以上方列表为准。'; }
      if (previousReadIds.some(id => !grants.some(g => g.grant_id === id && g.scope === 'read' && g.target === 'global'))) {
        invalidateGrantRead('全局读取授权已失效或被替换；缓存已清空，请重新授权后显式读取。');
      }
    } catch {
      if (!valid()) return false;
      grants = []; clearGrantHistory();foreignSource.setGrants(null);
      grantHistoryError = '授权状态读取失败，记录视图已清空；请显式刷新授权。';
      invalidateGrantRead('授权状态读取失败；全局缓存已清空，请显式刷新。');
      renderGrants();
      return false;
    }
    renderGrants(); renderMerge();
    return true;
  }
  async function refreshGrants() {
    if (busy || !kbSupported(state)) return false;
    const request = ++grantAction, connection = state.connectionEpoch, epoch = state.epoch;
    const valid = () => request === grantAction && state.authenticated
      && connection === state.connectionEpoch && epoch === state.epoch;
    busy = 'grant-read'; renderGrantControls();
    try {
      const read = await loadGrants();
      if (valid()) setStatus(read ? '已刷新当前登录的授权与记录。' : '授权读取未确认，请显式刷新。', read ? 'is-ok' : 'is-error');
      return valid() && read;
    } finally {
      // Updating authority metadata must not overwrite an unsaved KB editor.
      if (valid()) { busy = null; renderGrantControls(); }
    }
  }
  async function load() {
    if (!kbSupported(state)) { setStatus('服务端未声明完整知识库能力。', 'is-error'); return false; }
    if (busy) return false;
    busy = 'load'; render(); setStatus('正在读取 ' + scope + ' 知识库…');
    const request = ++sequence;
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    try {
      await loadGrants();
      if (!current(request) || scope !== expectedScope || (state.session?.id ?? null) !== expectedSession) return false;
      const metadataContext = historyContextKey();
      const [summaryResult, categoryResult, tagResult, itemResult] = await Promise.all([
        rpc.call('kb.observe.summary', scopeParams()),
        rpc.call('kb.category.list', scopeParams()),
        rpc.call('kb.tag.list', scopeParams()),
        rpc.call('kb.item.list', itemListParams()),
      ]);
      if (!current(request) || scope !== expectedScope || (state.session?.id ?? null) !== expectedSession) return false;
      const updateSupportedBefore = mergeUpdateSupported();
      summary = summaryResult;
      archiveDataScope = expectedScope; archiveDataSession = expectedSession;
      if (updateSupportedBefore && !mergeUpdateSupported() && mergeUpdateEnabled) {
        resetMergeState('summary 不再声明 conservative_v1；已清空 update preview/plan 并切回 create-only。');
      }
      if (!evidenceCandidateSupported()) resetEvidenceCandidateDraft('当前 Core summary 未声明 evidence 候选字段；证据草稿已清空，不会发送 evidence。');
      if (!relationCandidateSupported()) resetRelationCandidateDraft('当前 Core summary 未声明 relations 候选字段；关系草稿已清空，不会发送 relations。');
      categories = list(categoryResult?.categories);
      tags = list(tagResult?.tags);
      if (metadataContext !== historyContextKey()) return false;
      applyItemPage(itemResult, metadataContext);
      resetSearch();
      if (archiveStatusPendingRead) { archiveStatus = ''; archiveStatusPendingRead = false; }
      loaded = true;
      render();
      setStatus('已读取 ' + scope + ' 知识库。global 访问仅由当前进程内 grant 授权。', 'is-ok');
      if (proposalReadSupported()) ensureProposalQueueLoaded();
      return true;
    } catch (error) {
      if (current(request)) {
        setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。global 可先在上方 grant。', 'is-error');
      }
      return false;
    } finally {
      if (current(request)) { busy = null; render(); }
    }
  }
  function clearItemDrafts(reason) {
    resetGraphState(reason + '。');
    resetEvidenceCandidateDraft(reason + '；证据草稿已清空，需重新显式启用。');
    resetRelationCandidateDraft(reason + '；关系草稿已清空，需重新显式启用。');
  }
  function selectionCurrent(request, expectedScope, expectedSession, id) {
    return request === selectionSequence && scope === expectedScope
      && (state.session?.id ?? null) === expectedSession && state.authenticated && !!id;
  }
  async function selectItem(id) {
    if (!id || busy) return false;
    confidenceContext = null; historyItem = null; historyBinding = null;
    incidentContext = null;
    resetRevisionPager(); resetIncidentPager('正在读取条目…');
    const historyRequest = revisionSequence, request = ++selectionSequence, authority = historyContextKey();
    const expectedScope = scope, expectedSession = state.session?.id ?? null;
    const targetChanged = (selected?.id ?? null) !== id;
    if (targetChanged) clearItemDrafts('选中条目已变化');
    const discardedEvidence = targetChanged ? evidenceDraftMessage : '';
    const discardedRelations = targetChanged ? relationDraftMessage : '';
    renderConfidenceHistory();
    setStatus('正在读取条目…');
    try {
      const result = await rpc.call('kb.item.get', {scope:expectedScope, id, ...recordArchiveParams(true)});
      if (!selectionCurrent(request, expectedScope, expectedSession, id) || authority !== historyContextKey()) return false;
      if (!plain(result) || result.scope !== expectedScope || !plain(result.item) || result.item.id !== id) {
        selected = null;
        if (historyRequest === revisionSequence) {
          confidenceContext = null; historyItem = null; historyBinding = null; resetRevisionPager();
        }
        incidentContext = null; resetIncidentPager();
        clearItemDrafts('条目响应 scope/id 校验失败；已清除选择，禁止使用旧条目提交');
        render();
        setStatus('条目读取响应未通过 scope/id 校验；已 fail closed，清除选择与草稿，不会自动重试。', 'is-error');
        return false;
      }
      if ((selected?.id ?? null) !== id) {
        clearItemDrafts('绑定新条目');
        // Clear any edits made during the read without losing the earlier discard notice.
        evidenceDraftMessage ||= discardedEvidence;
        relationDraftMessage ||= discardedRelations;
      }
      selected = result.item;
      // An independent history choice made after this request remains selected.
      if (historyRequest === revisionSequence) {
        historyItem = selected; historyOrigin = 'detail'; historyBinding = historyContextKey();
        confidenceContext = {scope:expectedScope,sessionId:expectedSession,itemId:id};
      }
      incidentContext = {scope:expectedScope, sessionId:expectedSession, itemId:id};
      render(); setStatus('已读取条目详情。', 'is-ok'); return true;
    } catch (error) {
      if (!selectionCurrent(request, expectedScope, expectedSession, id) || authority !== historyContextKey()) return false;
      if (historyRequest === revisionSequence) resetRevisionPager();
      resetIncidentPager('条目读取失败；旧关系快照已清空，不会显示过期数据。');
      setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); return false;
    }
  }
  async function createCategory() {
    const name = value('settings-kb-category-name').trim();
    if (!name) { setStatus('分类名称不能为空。', 'is-error'); return; }
    const params = scopeParams({name}); const parent = value('settings-kb-category-parent'); if (parent) params.parent_id = parent;
    busy = 'category'; render();
    try { await rpc.call('kb.category.create', params); setValue('settings-kb-category-name', ''); busy = null; await load(); setStatus('分类已创建。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  function selectedCategory() {
    const id = value('settings-kb-category-select');
    return categories.find(category => category.id === id) ?? null;
  }
  function categoryErrorText(error) {
    const code = error?.data?.code ?? error?.code;
    if (code === 'kb_category_depth') return '分类最多 3 层；移动被拒绝。请选择更浅的父分类后再试。';
    if (code === 'kb_category_cycle') return '不能把分类移动到自己或自己的子分类下（会形成环）。';
    if (code === 'kb_category_exists') return '同一父分类下已有同名分类；请换一个名称。';
    if (code === 'kb_revision_conflict' || /revision/i.test(String(error?.message ?? ''))) {
      return '分类 revision 已变化（CAS 冲突）；请刷新后重试。';
    }
    return String(error?.message ?? error).slice(0, 700);
  }
  function syncCategoryFields() {
    const category = selectedCategory();
    setValue('settings-kb-category-rename-name', category?.name ?? '');
    setValue('settings-kb-category-move-parent', category?.parent_id ?? '');
  }
  async function renameCategory() {
    const category = selectedCategory(), name = value('settings-kb-category-rename-name').trim();
    if (!category) { setStatus('请选择要重命名的分类。', 'is-error'); return; }
    if (!name) { setStatus('新分类名称不能为空。', 'is-error'); return; }
    if (busy) return;
    busy = 'category'; render();
    try {
      await rpc.call('kb.category.rename', scopeParams({id: category.id, name, expected_revision: category.revision}));
      busy = null; await load(); setStatus('分类已重命名。', 'is-ok');
    } catch (error) { setStatus(categoryErrorText(error) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function moveCategory() {
    const category = selectedCategory();
    if (!category) { setStatus('请选择要移动的分类。', 'is-error'); return; }
    if (busy) return;
    const parentId = value('settings-kb-category-move-parent') || null;
    busy = 'category'; render();
    try {
      await rpc.call('kb.category.move', scopeParams({id: category.id, parent_id: parentId, expected_revision: category.revision}));
      busy = null; await load(); setStatus('分类已移动；最多 3 层由 Core 校验。', 'is-ok');
    } catch (error) { setStatus(categoryErrorText(error) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function createTag() {
    const name = value('settings-kb-tag-name').trim();
    if (!name) { setStatus('标签名称不能为空。', 'is-error'); return; }
    busy = 'tag'; render();
    try { await rpc.call('kb.tag.create', scopeParams({name})); setValue('settings-kb-tag-name', ''); busy = null; await load(); setStatus('标签已创建。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function renameTag() {
    const id = value('settings-kb-tag-select'), name = value('settings-kb-tag-name').trim(), tag = tags.find(t => t.id === id);
    if (!tag) { setStatus('请选择要重命名的标签。', 'is-error'); return; }
    if (!name) { setStatus('新标签名不能为空。', 'is-error'); return; }
    busy = 'tag'; render();
    try { await rpc.call('kb.tag.rename', scopeParams({id, name, expected_revision: tag.revision})); busy = null; await load(); setStatus('标签已重命名。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function deleteTag() {
    const id = value('settings-kb-tag-select'), tag = tags.find(t => t.id === id);
    if (!tag) { setStatus('请选择要删除的标签。', 'is-error'); return; }
    if (!globalThis.confirm?.('删除标签 ' + tag.name + '？条目本身不会被删除。')) return;
    busy = 'tag'; render();
    try { await rpc.call('kb.tag.delete', scopeParams({id, expected_revision: tag.revision})); busy = null; await load(); setStatus('标签已删除。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  function itemParams() {
    const params = scopeParams({
      category_id: value('settings-kb-item-category'),
      title: value('settings-kb-item-title'),
      body: value('settings-kb-item-body'),
      process: value('settings-kb-item-process'),
      structure: value('settings-kb-item-structure'),
      relation_summary: value('settings-kb-item-relation'),
      status: value('settings-kb-item-status') || 'draft',
      tags: resolveTagIds(splitList(value('settings-kb-item-tags'))),
      related_labels: splitList(value('settings-kb-item-labels')),
    });
    const confidence = optionalNumber('settings-kb-item-confidence');
    if (confidence !== null) params.confidence = confidence;
    return params;
  }
  async function createItem() {
    const params = itemParams();
    if (!params.category_id) { setStatus('创建条目需要选择分类。', 'is-error'); return; }
    if (!params.title.trim()) { setStatus('条目标题不能为空。', 'is-error'); return; }
    busy = 'item'; render();
    try { await rpc.call('kb.item.create', params); busy = null; await load(); setStatus('条目已创建；active 条目必须有三要素。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function updateItem() {
    if (!selected) { setStatus('请先打开一个条目。', 'is-error'); return; }
    const params = {scope, id: selected.id, expected_revision: selected.revision,
      title: value('settings-kb-item-title'), body: value('settings-kb-item-body'),
      process: value('settings-kb-item-process'), structure: value('settings-kb-item-structure'),
      relation_summary: value('settings-kb-item-relation'),
      status: value('settings-kb-item-status'), category_id: value('settings-kb-item-category'),
      tags: resolveTagIds(splitList(value('settings-kb-item-tags'))), related_labels: splitList(value('settings-kb-item-labels'))};
    const confidence = optionalNumber('settings-kb-item-confidence');
    if (confidence !== null) params.confidence = confidence;
    busy = 'item'; render();
    try { const itemId = selected.id; await rpc.call('kb.item.update', params); busy = null; await load(); await selectItem(itemId); setStatus('条目已更新。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function deleteItem() {
    if (!selected) { setStatus('请先打开一个条目。', 'is-error'); return; }
    if (!globalThis.confirm?.('删除条目「' + selected.title + '」？该操作需要 confirm=true。')) return;
    busy = 'item'; render();
    try { await rpc.call('kb.item.delete', {scope, id: selected.id, expected_revision: selected.revision, confirm: true}); selected = null; confidenceContext = null; historyItem = null; historyBinding = null; incidentContext = null; resetRevisionPager(); resetIncidentPager(); resetGraphState(); busy = null; await load(); setStatus('条目已删除。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function importItem() {
    const path = value('settings-kb-item-import').trim(), category = value('settings-kb-item-category');
    if (!path || !category) { setStatus('导入需要 workspace 相对路径和分类。', 'is-error'); return; }
    busy = 'item'; render();
    try { await rpc.call('kb.item.import', scopeParams({category_id: category, path, status: 'draft'})); setValue('settings-kb-item-import', ''); busy = null; await load(); setStatus('已导入为 draft。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function addEvidence() {
    if (!selected) { setStatus('请先打开一个条目。', 'is-error'); return; }
    const locator = value('settings-kb-evidence-locator').trim();
    if (!locator) { setStatus('evidence locator 不能为空。', 'is-error'); return; }
    busy = 'evidence'; render();
    try {
      await rpc.call('kb.evidence.add', scopeParams({item_id: selected.id, kind: value('settings-kb-evidence-kind'),
        locator, excerpt: value('settings-kb-evidence-excerpt')}));
      const itemId = selected.id; busy = null; await load(); await selectItem(itemId); setStatus('evidence 已添加。', 'is-ok');
    } catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function removeEvidence(evidenceId) {
    if (!selected) return;
    if (!globalThis.confirm?.('移除 evidence？条目内容不会被删除。')) return;
    busy = 'evidence'; render();
    try { const itemId = selected.id; await rpc.call('kb.evidence.remove', scopeParams({evidence_id: evidenceId})); busy = null; await selectItem(itemId); setStatus('evidence 已移除。', 'is-ok'); }
    catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function reloadItems({reset = false, quiet = false} = {}) {
    if (busy) return false;
    if (reset) itemOffset = 0;
    itemPageSize = value('settings-kb-item-page-size');
    busy = 'items'; render(); if (!quiet) setStatus('正在读取条目页… 保留当前选中条目。');
    try {
      const metadataContext = historyContextKey();
      const result = await rpc.call('kb.item.list', itemListParams());
      if (metadataContext !== historyContextKey()) return false;
      applyItemPage(result, metadataContext);
      render();
      if (!quiet) setStatus('条目页已读取：共 ' + itemTotal + ' 条，当前页 ' + itemOffset + '–' + Math.min(itemOffset + itemLimitActual, itemTotal) + '。', 'is-ok');
      return true;
    } catch (error) { if (!quiet) setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); return false; }
    finally { busy = null; render(); }
  }
  async function applyItemFilters() {
    itemCategoryFilter = value('settings-kb-item-filter-category');
    itemTagFilter = resolveTagIds(splitList(value('settings-kb-item-tag-filter')));
    await reloadItems({reset: true});
  }
  async function createRelation() {
    if (!selected) { setStatus('请先打开一个条目。', 'is-error'); return; }
    const to = value('settings-kb-relation-to'), process = value('settings-kb-relation-process').trim(), structure = value('settings-kb-relation-structure').trim();
    if (!to || !process || !structure) { setStatus('创建关系需要目标条目、process note 与 structure note。', 'is-error'); return; }
    busy = 'relation'; render();
    try {
      await rpc.call('kb.relation.create', scopeParams({from_item_id: selected.id, to_item_id: to,
        relation_type: value('settings-kb-relation-type'), direction: value('settings-kb-relation-direction'),
        process_note: process, structure_note: structure}));
      const itemId = selected.id; busy = null; await selectItem(itemId); setStatus('关系已创建。', 'is-ok');
    } catch (error) { setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { busy = null; render(); }
  }
  async function removeRelation(relationId) {
    if (!selected || busy || incidentPageBusy) return false;
    if (!globalThis.confirm?.('删除该关系？条目与 evidence 不会被删除。')) return false;
    const itemId = selected.id, expectedScope = scope;
    const wasPaged = incidentMode === 'paged';
    const pageOffset = incidentPage?.offset ?? incidentPageAttempt?.offset ?? 0;
    const pageLimit = incidentPage?.limit ?? incidentPageAttempt?.limit ?? incidentPageSize;
    const pageFilters = {...incidentFilters};
    const expectedSession = state.session?.id ?? null, generation = selectionSequence;
    const stillCurrent = () => generation === selectionSequence
      && scope === expectedScope
      && (state.session?.id ?? null) === expectedSession
      && selected?.id === itemId && state.authenticated;
    const busyToken = 'relation-delete:' + generation + ':' + relationId;
    busy = busyToken; render(); clearIncidentProjection('正在删除关系…');
    try {
      await rpc.call('kb.relation.delete', {scope:expectedScope, relation_id:relationId});
      if (!stillCurrent()) return false;
      busy = null;
      const refreshed = await selectItem(itemId);
      if (refreshed && selected?.id === itemId && scope === expectedScope
          && (state.session?.id ?? null) === expectedSession && state.authenticated) {
        if (wasPaged && incidentQuerySupported()) {
          if (incidentQueryMethod() === KB_RELATION_QUERY) incidentFilters = pageFilters;
          await loadIncidentPage({offset:incidentQueryMethod() === KB_RELATION_QUERY ? 0 : pageOffset, limit:pageLimit});
        }
        if (selected?.id === itemId && scope === expectedScope
            && (state.session?.id ?? null) === expectedSession && state.authenticated) {
          setStatus('关系已删除。', 'is-ok');
        }
      }
      return refreshed;
    } catch (error) {
      if (!stillCurrent()) return false;
      setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error');
      return false;
    } finally {
      if (busy === busyToken) { busy = null; render(); }
    }
  }
  async function runSearch({reset = false} = {}) {
    if (busy) return;
    if (reset) searchOffset = 0;
    searchCategoryFilter = value('settings-kb-search-category');
    searchTagFilter = resolveTagIds(splitList(value('settings-kb-search-tag-filter')));
    searchPageSize = value('settings-kb-search-page-size');
    busy = 'search'; render();
    const request = ++sequence, expectedScope = scope, expectedSession = state.session?.id ?? null;
    const valid = () => current(request) && scope === expectedScope && (state.session?.id ?? null) === expectedSession;
    try {
      const metadataContext = historyContextKey();
      const result = await rpc.call('kb.search', searchParams());
      if (!valid() || metadataContext !== historyContextKey()) return;
      applySearchPage(result, metadataContext);
      render();
      setStatus('搜索完成，共 ' + searchTotal + ' 条。', 'is-ok');
    } catch (error) { if (valid()) setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { if (valid()) { busy = null; render(); } }
  }
  async function grant(scopes) {
    if (busy || !kbSupported(state)) return;
    const request = ++grantAction, connection = state.connectionEpoch, epoch = state.epoch;
    const valid = () => request === grantAction && state.authenticated && connection === state.connectionEpoch && epoch === state.epoch;
    busy = 'grant'; grantHistoryStale = true; render();
    try {
      await rpc.call('grant.grant', {scopes, target: 'global'});
      if (!valid()) return;
      const read = await loadGrants();
      if (valid()) setStatus(read ? '已授予全局资料' + (scopes.includes('write') ? '读取和写入' : '读取') + '权限（仅当前进程及客户端）。' : '授权请求已返回；列表尚未确认，请显式刷新。', read ? 'is-ok' : 'is-error');
    } catch (error) { if (valid()) setStatus(String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error'); }
    finally { if (valid()) { busy = null; render(); renderMerge(); } }
  }
  async function revoke() {
    if (busy || !kbSupported(state)) return;
    const grantId = value('settings-kb-grant-select');
    if (!grantId) { setStatus('请选择要撤销的 grant。', 'is-error'); return; }
    const revoked = grants.find(item => item.grant_id === grantId);
    const request = ++grantAction, connection = state.connectionEpoch, epoch = state.epoch;
    const valid = () => request === grantAction && state.authenticated && connection === state.connectionEpoch && epoch === state.epoch;
    grantRequest++; grantHistoryStale = true; // An older list cannot restore the just-revoked authority.
    grants = grants.filter(item => item.grant_id !== grantId);
    if (!revoked || revoked.scope === 'read') invalidateGlobalRead('正在撤销读取授权；全局缓存已清空。');
    busy = 'grant'; render();
    try {
      await rpc.call('grant.revoke', {grant_id: grantId});
      if (!valid()) return;
      await loadGrants();
      if (valid()) setStatus('授权已撤销；相关缓存已清空，后续请求由 Core 重新校验授权。', 'is-ok');
    } catch (error) { if (valid()) setStatus(String(error?.message ?? error).slice(0, 700) + '；撤销结果未确认，缓存保持清空，请显式刷新授权。没有自动重试。', 'is-error'); }
    finally { if (valid()) { busy = null; render(); renderMerge(); } }
  }
  function ensureProposalQueueLoaded() {
    if (!proposalReadSupported() || proposalQueueLoaded || reviewBusy) return;
    if (scope === 'global' && (!loaded || !mergeReadGranted())) return;
    proposalQueueLoaded = true;
    void loadProposals({reset:true});
  }
  function syncSession(active = false) {
    renderConfidenceHistory();
    renderGraph();
    if (authorityConnection !== state.connectionEpoch) {
      grantReconcile = null;
      authorityConnection = state.connectionEpoch; grantRequest++; grantAction++; grants = []; clearGrantHistory(); busy = null;
      invalidateGlobalRead('连接已变化；授权和全局缓存已清空，请显式刷新。');
      render();
    }
    const id = state.session?.id ?? null;
    const archiveSignature = archiveCapability() ? '1' : '0';
    const archiveCapabilityChanged = archiveSignature !== archiveCapabilitySignature;
    if (archiveCapabilityChanged) {
      archiveCapabilitySignature = archiveSignature;
      // A capability update does not by itself change the archived fact. Keep the
      // already loaded summary and its scope/session binding so a formerly
      // archived workspace cannot silently become writable when the capability
      // bit disappears. Unknown/unloaded state remains fail-closed.
      archiveSequence++;
      archiveOperation = null;
      // Capability changes can race a state transition or an app upgrade. Drop
      // the old data/summary instead of trusting it: loaded=false makes every
      // write control fail closed, and an explicit refresh is required before
      // archived/read-only state is re-established from Core.
      loaded = false; summary = null;
      archiveDataScope = null; archiveDataSession = null;
      archiveStatus = archiveSignature === '1'
        ? 'kb.scope.archive 能力已就绪；归档状态需显式刷新后重新确认。'
        : '当前 Core 未声明 kb.scope.archive；归档/恢复控件隐藏，KB 状态需显式刷新。';
      archiveStatusPendingRead = true;
      if (busy === 'scope-archive') busy = null;
    }
    const auditSignature = (auditSupported() ? '1' : '0') + ':' + (auditDetailSupported() ? '1' : '0')
      + ':' + (auditActorFilterSupported() ? '1' : '0');
    if (auditSignature !== auditCapabilitySignature) {
      auditCapabilitySignature = auditSignature;
      const listReady = auditSupported(), getReady = auditDetailSupported();
      const actorReady = auditActorFilterSupported();
      resetAudit(!listReady
        ? '当前 Core 未声明 kb.audit.list 能力；审计元数据区已隐藏，不会发送审计 RPC。'
        : !getReady
          ? '审计列表能力已恢复；当前未声明 kb.audit.get，详情隐藏且不会发送 get。'
          : !actorReady
            ? '审计列表与五类详情能力已恢复；当前未声明 kb.audit.actor_filter，actor 过滤隐藏，请求不带 actor。'
            : '审计列表与五类详情能力已恢复；actor 过滤可用（精确匹配、不 trim）。请显式读取（不会自动查询）。',
      {resetInputs:true});
    }
    const signature = (proposalReadSupported() ? '1' : '0') + ':' + (proposalReviewSupported() ? '1' : '0');
    const capabilitiesChanged = proposalCapabilitySignature !== null && signature !== proposalCapabilitySignature;
    if (proposalCapabilitySignature === null) proposalCapabilitySignature = signature;
    const mergeSignature = (mergeReadSupported() ? '1' : '0') + ':' + (mergeApplySupported() ? '1' : '0');
    const mergeCapabilitiesChanged = mergeSignature !== mergeCapabilitySignature;
    if (mergeCapabilitiesChanged) {
      mergeCapabilitySignature = mergeSignature;
      resetMergeState('merge capability 已变化；本地 preview/plan/job 选择已清空，不会自动发不支持 RPC。');
    }
    let capsChanged = false;
    if (capabilitiesChanged) {
      proposalCapabilitySignature = signature;
      resetReviewState();
      reviewSequence++;
      reviewBusy = null;
      selectedProposal = null; proposalTarget = null; reviewTextPages.clear(); proposalNeedsReload = false;
      capsChanged = true;
    }
    const changed = id !== proposalSessionId;
    if (changed) {
      if (busy === 'grant') { grantAction++; grantRequest++; busy = null; }
      clearItemInputs();
      selectionSequence++;
      loaded = false; summary = null;
      resetArchiveState('会话已变化；归档状态未知，写入保持禁用，需重新读取。');
      if (busy === 'scope-archive') busy = null;
      resetMergeState('会话已变化；merge 本地状态已清空，在途 apply/cancel 不自动重发、不自动取消，请显式刷新任务。');
      resetEvidenceCandidateDraft('会话已变化；证据草稿已清空，需重新显式启用。');
      resetRelationCandidateDraft('会话已变化；关系草稿已清空，需重新显式启用。');
      proposalSessionId = id; reviewSequence++; reviewBusy = null;
      proposals = []; proposalOffset = 0; proposalLimitActual = 0; proposalTotal = 0; proposalPageSize = '';
      proposalQueueLoaded = false;
      selectedProposal = null; proposalTarget = null; reviewTextPages.clear(); proposalNeedsReload = false;
      setValue('settings-kb-review-reject-reason', '');
      setValue('settings-kb-proposal-reason', '');
      resetGraphState('会话已变化；关系图已清空，需显式重新打开。');
      confidenceContext = null; historyItem = null; historyBinding = null;
      incidentContext = null;
      renderConfidenceHistory();
      resetRevisionPager(); resetIncidentPager('会话已变化；旧关系快照已清空，请重新选择条目。');
      resetAudit('会话已变化；旧审计元数据与过滤已清空，请重新读取。', {resetInputs:true});
      kbExport.clear();
    }
    const activated = active && !reviewActive;
    if (active !== reviewActive) reviewActive = active;
    if (activated) {
      reviewSequence++; reviewBusy = null;
      proposals = []; proposalOffset = 0; proposalLimitActual = 0; proposalTotal = 0;
      proposalQueueLoaded = false;
      selectedProposal = null; proposalTarget = null; reviewTextPages.clear(); proposalNeedsReload = false;
    }
    renderReview();
    renderAudit();
    renderArchive();
    kbExport.render();
    if (changed || capsChanged || mergeCapabilitiesChanged || archiveCapabilityChanged) render();
    if (active) ensureProposalQueueLoaded();
    return changed || activated || capsChanged || mergeCapabilitiesChanged || archiveCapabilityChanged;
  }
  function resetReviewState() {
    selectionSequence++;
    resetEvidenceCandidateDraft('scope/session/能力已变化；证据草稿已清空。');
    resetRelationCandidateDraft('scope/session/能力已变化；关系草稿已清空。');
    reviewSequence++; reviewBusy = null; proposals = []; proposalOffset = 0; proposalLimitActual = 0;
    proposalTotal = 0; proposalPageSize = ''; selectedProposal = null; proposalTarget = null; reviewTextPages.clear(); proposalNeedsReload = false;
    proposalStatus = 'pending_review'; proposalSessionId = state.session?.id ?? null;
    proposalQueueLoaded = false;
    setValue('settings-kb-review-status-filter', 'pending_review');
    setValue('settings-kb-review-page-size', '');
    setValue('settings-kb-review-reject-reason', '');
    setValue('settings-kb-proposal-reason', '');
  }
  function clear() {
    authorityGeneration++; grantRequest++; grantAction++; clearGrantHistory();
    clearItemInputs();
    sequence++; scope = initialScope(); summary = null; categories = []; tags = []; items = []; searchHits = []; selected = null; confidenceContext = null; historyItem = null; historyBinding = null; incidentContext = null; resetRevisionPager(); resetIncidentPager(); resetAudit('已退出或连接已清空；审计元数据本地状态已清空。', {resetInputs:true}); grants = []; loaded = false; busy = null;
    kbExport.clear();
    itemOffset = 0; itemLimitActual = 0; itemTotal = 0; itemPageSize = '';
    itemCategoryFilter = ''; itemTagFilter = [];
    searchOffset = 0; searchLimitActual = 0; searchTotal = 0; searchPageSize = '';
    searchCategoryFilter = ''; searchTagFilter = [];
    resetReviewState(); reviewActive = false; resetGraphState(); resetMergeState(); resetArchiveState();
    setValue('settings-kb-scope', scope);
    for (const id of ['settings-kb-item-filter-category', 'settings-kb-item-tag-filter', 'settings-kb-item-page-size',
      'settings-kb-search-category', 'settings-kb-search-tag-filter', 'settings-kb-search-page-size',
      'settings-kb-search-query']) setValue(id, '');
    render();
  }
  function selectScope(nextScope) {
    clearItemInputs();
    scope = hostKbOnly(state) ? 'global' : nextScope;
    setValue('settings-kb-scope', scope);
    confidenceContext = null; historyItem = null; historyBinding = null;
    incidentContext = null;
    resetRevisionPager(); resetIncidentPager();
    resetAudit('scope 已变化；旧审计结果与过滤已清空，需重新读取。', {resetInputs:true});
    kbExport.clear();
    loaded = false; summary = null; categories = []; tags = []; items = []; selected = null;
    itemOffset = 0; itemTotal = 0; itemLimitActual = 0; itemCategoryFilter = ''; itemTagFilter = [];
    resetSearch(); resetReviewState(); resetGraphState();
    resetArchiveState();
    if (typeof busy === 'string' && (busy.startsWith('relation-delete:') || busy === 'scope-archive')) busy = null;
    resetMergeState('scope 已变化；merge 本地 preview/plan/job 与模式已清空，需重新读取。');
    render();
  }
  $('settings-kb-scope') && ($('settings-kb-scope').onchange = () => {
    selectScope(value('settings-kb-scope') === 'global' ? 'global' : 'workspace');
    void load();
  });
  $('settings-kb-refresh') && ($('settings-kb-refresh').onclick = () => void load());
  $('settings-kb-archive') && ($('settings-kb-archive').onclick = () => void changeArchive('archive'));
  $('settings-kb-restore') && ($('settings-kb-restore').onclick = () => void changeArchive('restore'));
  $('settings-kb-category-create') && ($('settings-kb-category-create').onclick = writeHandler(() => void createCategory()));
  $('settings-kb-category-select') && ($('settings-kb-category-select').onchange = () => syncCategoryFields());
  $('settings-kb-category-rename') && ($('settings-kb-category-rename').onclick = writeHandler(() => void renameCategory()));
  $('settings-kb-category-move') && ($('settings-kb-category-move').onclick = writeHandler(() => void moveCategory()));
  $('settings-kb-item-filter-apply') && ($('settings-kb-item-filter-apply').onclick = () => void applyItemFilters());
  $('settings-kb-item-filter-category') && ($('settings-kb-item-filter-category').onchange = () => {
    itemCategoryFilter = value('settings-kb-item-filter-category');
    void reloadItems({reset: true});
  });
  $('settings-kb-item-tag-filter') && ($('settings-kb-item-tag-filter').onchange = () => {
    itemTagFilter = resolveTagIds(splitList(value('settings-kb-item-tag-filter')));
    itemOffset = 0;
  });
  $('settings-kb-item-page-size') && ($('settings-kb-item-page-size').onchange = () => {
    itemPageSize = value('settings-kb-item-page-size');
    void reloadItems({reset: true});
  });
  $('settings-kb-item-prev') && ($('settings-kb-item-prev').onclick = () => {
    if (busy || itemOffset <= 0) return;
    itemOffset = Math.max(0, itemOffset - (itemLimitActual || 1));
    void reloadItems();
  });
  $('settings-kb-item-next') && ($('settings-kb-item-next').onclick = () => {
    if (busy || itemLimitActual <= 0 || itemOffset + itemLimitActual >= itemTotal) return;
    itemOffset += itemLimitActual;
    void reloadItems();
  });
  $('settings-kb-tag-create') && ($('settings-kb-tag-create').onclick = writeHandler(() => void createTag()));
  $('settings-kb-tag-rename') && ($('settings-kb-tag-rename').onclick = writeHandler(() => void renameTag()));
  $('settings-kb-tag-delete') && ($('settings-kb-tag-delete').onclick = writeHandler(() => void deleteTag()));
  $('settings-kb-item-create') && ($('settings-kb-item-create').onclick = writeHandler(() => void createItem()));
  $('settings-kb-item-update') && ($('settings-kb-item-update').onclick = writeHandler(() => void updateItem()));
  async function archiveRecord(proposal) {
    const selectedRecord = proposal ? selectedProposal : selected;
    if (!recordArchiveSupported() || !selectedRecord || selectedRecord.archived || busy || reviewBusy || archived()) return;
    if (!globalThis.confirm?.('归档后默认查询不再显示；内容与审核历史保留。确认归档？')) return;
    const expectedScope = scope, context = historyContextKey();
    const request = ++sequence;
    const applicable = () => current(request) && scope === expectedScope && context === historyContextKey();
    busy = 'record-archive'; render();
    try {
      const method = proposal ? 'kb.proposal.archive' : 'kb.item.archive';
      const result = await rpc.call(method, {scope:expectedScope, id:selectedRecord.id, expected_revision:selectedRecord.revision});
      if (!applicable()) return;
      if (result?.scope !== expectedScope || result.id !== selectedRecord.id || result.archived !== true
          || result.revision !== selectedRecord.revision + 1) throw new Error('归档响应未确认');
      busy = null;
      if (proposal) { resetProposalDetail(); await loadProposals({reset:true}); }
      else { selected = null; confidenceContext = null; historyItem = null; historyBinding = null; incidentContext = null;
        resetRevisionPager(); resetIncidentPager(); clearItemDrafts('条目已归档');
        itemOffset = 0; searchHits = []; searchTotal = 0; searchOffset = 0; await reloadItems({reset:true}); }
      if (applicable()) setStatus('已归档。可在归档筛选中查询。', 'is-ok');
    } catch (error) {
      if (applicable()) setStatus(String(error?.message ?? error) + '；请重新读取后再操作。', 'is-error');
    } finally {
      if (applicable()) { busy = null; render(); }
    }
  }
  $('settings-kb-item-archive') && ($('settings-kb-item-archive').onclick = writeHandler(() => archiveRecord(false)));
  $('settings-kb-review-archive') && ($('settings-kb-review-archive').onclick = writeHandler(() => archiveRecord(true)));
  $('settings-kb-review-tag-filter') && ($('settings-kb-review-tag-filter').onchange = () => void loadProposals({reset:true}));
  $('settings-kb-record-archive-mode') && ($('settings-kb-record-archive-mode').onchange = async () => {
    if (busy || reviewBusy) return;
    ++selectionSequence; ++reviewSequence;
    selected = null; resetProposalDetail();
    confidenceContext = null; historyItem = null; historyBinding = null; incidentContext = null;
    resetRevisionPager(); resetIncidentPager(); clearItemDrafts('归档筛选已变化');
    itemOffset = 0; searchOffset = 0; searchHits = []; searchTotal = 0;
    await reloadItems({reset:true});
    if (proposalReadSupported()) await loadProposals({reset:true});
  });
  $('settings-kb-item-delete') && ($('settings-kb-item-delete').onclick = writeHandler(() => void deleteItem()));
  $('settings-kb-item-import-btn') && ($('settings-kb-item-import-btn').onclick = writeHandler(() => void importItem()));
  $('settings-kb-evidence-add') && ($('settings-kb-evidence-add').onclick = writeHandler(() => void addEvidence()));
  $('settings-kb-relation-create') && ($('settings-kb-relation-create').onclick = writeHandler(() => void createRelation()));
  $('settings-kb-graph-open') && ($('settings-kb-graph-open').onclick = () => void loadGraph());
  $('settings-kb-graph-refresh') && ($('settings-kb-graph-refresh').onclick = () => void loadGraph());
  $('settings-kb-graph-depth') && ($('settings-kb-graph-depth').onchange = () => {
    graphDepth = value('settings-kb-graph-depth') === '2' ? 2 : 1;
    resetGraphState('遍历深度已改为 ' + graphDepth + '；请显式刷新关系图。');
  });
  for (const type of GRAPH_TYPES) {
    const id = 'settings-kb-graph-type-' + type;
    if ($(id)) $(id).onchange = () => {
      graphTypes = graphFilterTypes();
      if (graphMethod() === KB_GRAPH) resetGraphState('关系类型已变化；请显式刷新关系图。');
      else renderGraph();
    };
  }
  $('settings-kb-merge-source-enable') && ($('settings-kb-merge-source-enable').onchange = () => {
    const toggle = $('settings-kb-merge-source-enable');
    if (!setMergeSourceEnabled(!!toggle?.checked) && toggle) toggle.checked = mergeSourceOpted();
  });
  $('settings-kb-merge-update-enable') && ($('settings-kb-merge-update-enable').onchange = () => {
    const box = $('settings-kb-merge-update-enable');
    if (!loaded) {
      if (box) box.checked = mergeUpdateEnabled;
      setMergeStatus('KB 尚未加载或归档状态未对账；merge update 模式未切换，请先显式刷新。', 'is-error');
      return;
    }
    if (archived() && !mergeSourceOpted()) { archiveBlocked(); if (box) box.checked = mergeUpdateEnabled; return; }
    const next = !!box?.checked;
    if (!mergeUpdateSupported()) { if (box) box.checked = false; return; }
    if (!setMergeUpdateEnabled(next)) { if (box) box.checked = mergeUpdateEnabled; return; }
    if (next && !mergeReadGranted()) setMergeStatus('更新 preview/plan 需要 global 读取 Grant；请先在上方显式授权，UI 不会自动授予。', 'is-error');
    renderMerge();
  });
  $('settings-kb-merge-groups-enable') && ($('settings-kb-merge-groups-enable').onchange=()=>{
    const toggle=$('settings-kb-merge-groups-enable');
    if(!setMergeGroupedEnabled(!!toggle?.checked) && toggle) toggle.checked=mergeGroupedEnabled;
  });
  $('settings-kb-merge-explicit-enable') && ($('settings-kb-merge-explicit-enable').onchange = () => {
    const toggle = $('settings-kb-merge-explicit-enable');
    if (!setMergeExplicitEnabled(!!toggle?.checked)) { if (toggle) toggle.checked = mergeExplicitEnabled; }
  });
  $('settings-kb-merge-target-read') && ($('settings-kb-merge-target-read').onclick = () => void mappingDraft.read());
  $('settings-kb-merge-map-add') && ($('settings-kb-merge-map-add').onclick = () => mappingDraft.add(value('settings-kb-merge-source-choice'),value('settings-kb-merge-target-choice')));
  $('settings-kb-merge-target-prev') && ($('settings-kb-merge-target-prev').onclick = () => {
    const page = mappingDraft.snapshot().page; if (page && page.offset > 0) void mappingDraft.read(Math.max(0,page.offset-page.limit));
  });
  $('settings-kb-merge-target-next') && ($('settings-kb-merge-target-next').onclick = () => {
    const page = mappingDraft.snapshot().page; if (page && page.offset+page.limit < page.total) void mappingDraft.read(page.offset+page.limit);
  });
  for (const [nodeId,handler] of [
    ['settings-kb-merge-workspace-read',()=>foreignSource.catalog()],
    ['settings-kb-merge-workspace-next',()=>foreignSource.catalog(foreignSource.snapshot().next)],
    ['settings-kb-merge-workspace-select',()=>{if(!mappingDraft.snapshot().busy)foreignSource.choose(value('settings-kb-merge-workspace-choice'));}],
    ['settings-kb-merge-workspace-grant',()=>foreignSource.grant()],
    ['settings-kb-merge-workspace-revoke',()=>foreignSource.revoke()],
    ['settings-kb-merge-workspace-items',()=>foreignSource.readItems()],
    ['settings-kb-merge-workspace-items-prev',()=>{const p=foreignSource.snapshot().page;if(p?.offset>0)return foreignSource.readItems(Math.max(0,p.offset-p.limit));}],
    ['settings-kb-merge-workspace-items-next',()=>{const p=foreignSource.snapshot().page;if(Number.isSafeInteger(p?.next_offset))return foreignSource.readItems(p.next_offset);}],
  ]) {const node=$(nodeId);if(node)node.onclick=()=>void handler();}
  $('settings-kb-merge-preview') && ($('settings-kb-merge-preview').onclick = () => void previewMerge());
  $('settings-kb-merge-plan') && ($('settings-kb-merge-plan').onclick = () => void planMerge());
  $('settings-kb-merge-refresh') && ($('settings-kb-merge-refresh').onclick = () => void refreshMergeJobs());
  $('settings-kb-merge-refresh-job') && ($('settings-kb-merge-refresh-job').onclick = () => {
    if (mergeJob) void selectMergeJob(mergeJob.id);
    else setMergeStatus('尚未选择 merge job。', 'is-error');
  });
  $('settings-kb-merge-apply') && ($('settings-kb-merge-apply').onclick = () => void applyMerge());
  $('settings-kb-merge-candidate-apply') && ($('settings-kb-merge-candidate-apply').onclick = () => void applyCandidates());
  for(const [name,handler]of [['start',()=>kbOrganization.start()],['list',()=>kbOrganization.read()],['next',()=>kbOrganization.read(kbOrganization.snapshot().page?.next_after)],
    ['refresh',()=>kbOrganization.get()],['cancel',()=>kbOrganization.cancel()],['open',()=>kbOrganization.open()]]){
    const button=$('settings-kb-organization-'+name);if(button)button.onclick=()=>void handler();
  }
  const organizationModel=$('settings-kb-organization-model');if(organizationModel)organizationModel.onchange=()=>{
    try{kbOrganization.setSelection(organizationModel.value?JSON.parse(organizationModel.value):null);}catch{}renderMerge();
  };
  const organizationInstructions=$('settings-kb-organization-instructions');if(organizationInstructions)organizationInstructions.oninput=()=>kbOrganization.setInstructions(organizationInstructions.value);
  $('settings-kb-merge-candidate-kind') && ($('settings-kb-merge-candidate-kind').onchange=()=>mergeCandidates.setKind(value('settings-kb-merge-candidate-kind')));
  $('settings-kb-merge-candidate-read') && ($('settings-kb-merge-candidate-read').onclick=()=>void mergeCandidates.read());
  $('settings-kb-merge-candidate-prev') && ($('settings-kb-merge-candidate-prev').onclick=()=>void mergeCandidates.read(Math.max(0,(mergeCandidates.snapshot().page?.offset??0)-20)));
  $('settings-kb-merge-candidate-next') && ($('settings-kb-merge-candidate-next').onclick=()=>void mergeCandidates.read(mergeCandidates.snapshot().page?.next_offset));
  $('settings-kb-merge-candidate-preview') && ($('settings-kb-merge-candidate-preview').onclick=()=>void mergeCandidates.inspect());
  $('settings-kb-merge-candidate-plan') && ($('settings-kb-merge-candidate-plan').onclick=()=>void planCandidates());
  for(const [name,direction]of [['read','first'],['prev','prev'],['next','next']]){
    const button=$('settings-kb-merge-candidate-content-'+name);if(button)button.onclick=()=>void mergeCandidateContent.read(direction);
  }
  $('settings-kb-merge-cancel') && ($('settings-kb-merge-cancel').onclick = () => void cancelMerge());
  $('settings-kb-search') && ($('settings-kb-search').onclick = () => void runSearch({reset: true}));
  $('settings-kb-search-category') && ($('settings-kb-search-category').onchange = () => {
    searchCategoryFilter = value('settings-kb-search-category');
    searchOffset = 0;
    setStatus('搜索分类已变更；下次搜索从第一页开始，当前选中条目保留。');
  });
  $('settings-kb-search-tag-filter') && ($('settings-kb-search-tag-filter').onchange = () => {
    searchTagFilter = resolveTagIds(splitList(value('settings-kb-search-tag-filter')));
    searchOffset = 0;
    setStatus('搜索标签已变更；下次搜索从第一页开始，当前选中条目保留。');
  });
  $('settings-kb-search-page-size') && ($('settings-kb-search-page-size').onchange = () => {
    searchPageSize = value('settings-kb-search-page-size');
    searchOffset = 0;
  });
  $('settings-kb-search-prev') && ($('settings-kb-search-prev').onclick = () => {
    if (busy || searchOffset <= 0) return;
    searchOffset = Math.max(0, searchOffset - (searchLimitActual || 1));
    void runSearch();
  });
  $('settings-kb-search-next') && ($('settings-kb-search-next').onclick = () => {
    if (busy || searchLimitActual <= 0 || searchOffset + searchLimitActual >= searchTotal) return;
    searchOffset += searchLimitActual;
    void runSearch();
  });
  $('settings-kb-candidate-relations-enable') && ($('settings-kb-candidate-relations-enable').onchange = () => {
    if (archiveBlocked()) { const box = $('settings-kb-candidate-relations-enable'); if (box) box.checked = relationDraftEnabled; return; }
    setRelationDraftEnabled(!!$('settings-kb-candidate-relations-enable')?.checked);
  });
  $('settings-kb-candidate-relations-add') && ($('settings-kb-candidate-relations-add').onclick = () => {
    if (archiveBlocked()) return;
    if (!relationDraftEnabled || !relationCollectionReady || relationCollectionLoading || relationCollectionError) return;
    const choices = items.filter(item => item.id !== selected?.id);
    const target = choices[0]?.id ?? '';
    relationDraftRows.push({uid:nextRelationUid(), id:null, to_item_id:target,
      to_base_revision:relationEndpointDisplay(target)?.revision ?? null,
      relation_type:'association', direction:'forward', process_note:'', structure_note:'',
      confidence:DEFAULT_RELATION_CONFIDENCE, evidence_ids_input:''});
    if (target) ensureRelationEndpoint(target);
    relationDraftDirty = true; relationDraftMessage = '';
    renderRelationCandidate();
  });
  $('settings-kb-candidate-relations-reset') && ($('settings-kb-candidate-relations-reset').onclick = () => {
    if (archiveBlocked()) return;
    if (!relationDraftEnabled) return;
    startRelationCollection();
  });
  $('settings-kb-candidate-evidence-enable') && ($('settings-kb-candidate-evidence-enable').onchange = () => {
    if (archiveBlocked()) { const box = $('settings-kb-candidate-evidence-enable'); if (box) box.checked = evidenceDraftEnabled; return; }
    setEvidenceDraftEnabled(!!$('settings-kb-candidate-evidence-enable')?.checked);
  });
  $('settings-kb-candidate-evidence-add') && ($('settings-kb-candidate-evidence-add').onclick = () => {
    if (archiveBlocked()) return;
    if (!evidenceDraftEnabled) return;
    evidenceDraftRows.push({uid:nextEvidenceUid(), id:null, kind:'manual', locator:'', excerpt:'', captured_at:''});
    evidenceDraftDirty = true; evidenceDraftMessage = '';
    renderEvidenceCandidate();
  });
  $('settings-kb-candidate-evidence-reset') && ($('settings-kb-candidate-evidence-reset').onclick = () => {
    if (archiveBlocked()) return;
    if (!evidenceDraftEnabled) return;
    syncEvidenceDraftFromActive('已重置为当前 active 证据；仍处于启用状态。');
    renderEvidenceCandidate();
  });
  $('settings-kb-proposal-create') && ($('settings-kb-proposal-create').onclick = writeHandler(() => void createProposalFromItem()));
  $('settings-kb-review-refresh') && ($('settings-kb-review-refresh').onclick = () => void loadProposals({reset:true}));
  $('settings-kb-review-status-filter') && ($('settings-kb-review-status-filter').onchange = () => {
    proposalStatus = value('settings-kb-review-status-filter');
    proposalOffset = 0;
    void loadProposals({reset:true});
  });
  $('settings-kb-review-page-size') && ($('settings-kb-review-page-size').onchange = () => {
    proposalPageSize = value('settings-kb-review-page-size');
    proposalOffset = 0;
    void loadProposals({reset:true});
  });
  $('settings-kb-review-prev') && ($('settings-kb-review-prev').onclick = () => {
    if (reviewBusy || proposalOffset <= 0) return;
    proposalOffset = Math.max(0, proposalOffset - (proposalLimitActual || 1));
    void loadProposals();
  });
  $('settings-kb-review-next') && ($('settings-kb-review-next').onclick = () => {
    if (reviewBusy || proposalLimitActual <= 0 || proposalOffset + proposalLimitActual >= proposalTotal) return;
    proposalOffset += proposalLimitActual;
    void loadProposals();
  });
  $('settings-kb-review-approve') && ($('settings-kb-review-approve').onclick = writeHandler(() => void approveProposal()));
  $('settings-kb-review-reject') && ($('settings-kb-review-reject').onclick = writeHandler(() => void rejectProposal()));
  $('settings-kb-review-reload-proposal') && ($('settings-kb-review-reload-proposal').onclick = () => reloadSelectedProposal());
  $('settings-kb-revision-read') && ($('settings-kb-revision-read').onclick = () => void loadRevisionPage());
  $('settings-kb-revision-prev') && ($('settings-kb-revision-prev').onclick = () => void moveRevisionPage(-1));
  $('settings-kb-revision-next') && ($('settings-kb-revision-next').onclick = () => void moveRevisionPage(1));
  $('settings-kb-revision-return') && ($('settings-kb-revision-return').onclick = () => {
    if (revisionBusy || busy || historyOrigin !== 'detail') return;
    resetRevisionPager(); renderConfidenceHistory();
  });
  $('settings-kb-incident-read') && ($('settings-kb-incident-read').onclick = () => void readIncidentPage());
  $('settings-kb-incident-refresh') && ($('settings-kb-incident-refresh').onclick = () => void refreshIncidentPage());
  $('settings-kb-incident-prev') && ($('settings-kb-incident-prev').onclick = () => void incidentPagePrev());
  $('settings-kb-incident-next') && ($('settings-kb-incident-next').onclick = () => void incidentPageNext());
  $('settings-kb-incident-return') && ($('settings-kb-incident-return').onclick = () => void returnIncidentSnapshot());
  $('settings-kb-incident-page-size') && ($('settings-kb-incident-page-size').onchange = () => void incidentPageSizeChanged());
  $('settings-kb-incident-type') && ($('settings-kb-incident-type').onchange = () => incidentFiltersChanged());
  $('settings-kb-incident-direction') && ($('settings-kb-incident-direction').onchange = () => incidentFiltersChanged());
  $('settings-kb-audit-read') && ($('settings-kb-audit-read').onclick = () => void readAuditPage());
  $('settings-kb-audit-refresh') && ($('settings-kb-audit-refresh').onclick = () => void refreshAuditPage());
  $('settings-kb-audit-prev') && ($('settings-kb-audit-prev').onclick = () => void auditPagePrev());
  $('settings-kb-audit-next') && ($('settings-kb-audit-next').onclick = () => void auditPageNext());
  $('settings-kb-audit-item-id') && ($('settings-kb-audit-item-id').onchange = () => auditFiltersChanged());
  $('settings-kb-audit-action') && ($('settings-kb-audit-action').onchange = () => auditFiltersChanged());
  $('settings-kb-audit-actor') && ($('settings-kb-audit-actor').oninput = () => auditFiltersChanged());
  $('settings-kb-audit-actor') && ($('settings-kb-audit-actor').onchange = () => auditFiltersChanged());
  $('settings-kb-audit-page-size') && ($('settings-kb-audit-page-size').onchange = () => auditPageSizeChanged());
  $('settings-kb-grants-refresh') && ($('settings-kb-grants-refresh').onclick = () => void refreshGrants());
  $('settings-kb-grant-read') && ($('settings-kb-grant-read').onclick = () => void grant(['read']));
  $('settings-kb-grant-write') && ($('settings-kb-grant-write').onclick = () => void grant(['read', 'write']));
  $('settings-kb-grant-revoke') && ($('settings-kb-grant-revoke').onclick = () => void revoke());
  $('settings-kb-item-filter') && ($('settings-kb-item-filter').onchange = () => void selectItem(value('settings-kb-item-filter')));
  return {render, load, clear, selectScope, selectItem, selectHistory, syncSession, revisionDetail, loadGraph, noteGrantRevoked, reconcileGrants, refreshGrants, loadIncidentPage, incidentPageNext, loadRevisionPage, moveRevisionPage,
    loadAuditPage, readAuditPage, refreshAuditPage, auditPagePrev, auditPageNext, auditPageSizeChanged,
    openAuditDetail, reloadAuditDetail, auditDetail:() => auditDetail,
    auditState: () => ({page:auditPage, attempt:auditAttempt, busy:auditBusy, status:auditStatus,
      pageSize:auditPageSize, supported:auditSupported()}),
    isLoaded: () => loaded, isBusy: () => busy !== null,
    changeArchive,
    archiveState: () => ({archived:archived(), status:archiveStatus, capability:archiveCapability(),
      operation:archiveOperation ? {...archiveOperation} : null}),
    isReviewBusy: () => reviewBusy !== null,
    relationEditorState: () => ({enabled:relationDraftEnabled, ready:relationCollectionReady,
      loading:relationCollectionLoading, error:relationCollectionError, pending:relationEndpointPending.size,
      rows:relationDraftRows.length}),
    scope: () => scope, exportView: () => kbExport, data: () => ({summary, categories, tags, items, selected, grants, grantHistory, grantHistoryError, grantHistoryStale, proposals, selectedProposal,
      merge:{preview:mergePreview, plan:mergePlan, job:mergeJob, jobs:mergeJobs, busy:mergeBusy,
        candidates:mergeCandidates.snapshot(),candidateContent:mergeCandidateContent.snapshot(),candidateTargets:candidateTargets.snapshot(),
        candidateConfirmations:candidateConfirmations.snapshot(),candidateReview:mergeCandidateReview.snapshot(),
        barrier:mergeBarrier, applyInFlight:mergeApplyInFlight,
        updateEnabled:mergeUpdateEnabled, updateSupported:mergeUpdateSupported(), readGranted:mergeReadGranted(),
        sourceEnabled:mergeSourceOpted(), sourceSupported:mergeSourceSupported(), foreign:foreignSource.snapshot(),
        explicitEnabled:mergeExplicitEnabled, groupedEnabled:mergeGroupedEnabled, groupsSupported:mergeGroupsSupported(), explicitSupported:mergeExplicitSupported(), explicitDraft:mappingDraft.snapshot(),
        applyUncertain:mergeApplyUncertain, reloadRequired:mergeJobReloadRequired}})};
}

// KB export v1 projection. The browser only calls explicit kb.export.* RPCs;
// it never uploads, imports, archives elsewhere or reads a local path.
// KB export v1 projection. The browser only calls explicit kb.export.* RPCs;
// it never uploads, imports, archives elsewhere or reads a local path.

export const KB_EXPORT_CAPABILITY = 'kb.export';
export const KB_EXPORT_LIMIT = 65536;
export const KB_INCIDENT_QUERY = 'kb.relation.incidents';
export const INCIDENT_MAX_OFFSET = 1000000;
const INCIDENT_PAGE_SIZES = Object.freeze([20, 50, 100]);
const INCIDENT_DEFAULT_PAGE_SIZE = 50;
export function incidentNextBoundary(page) {
  if (!plain(page) || !Number.isSafeInteger(page.offset) || !Number.isSafeInteger(page.limit)
      || !Number.isSafeInteger(page.total) || page.offset < 0 || page.limit <= 0 || page.total < 0) return '';
  const next = page.offset + page.limit;
  return next > INCIDENT_MAX_OFFSET && next < page.total
    ? '下一页 offset ' + next + ' 超过 ' + INCIDENT_MAX_OFFSET
      + ' 分页上限；没有自动跳页，不能继续下一页。'
    : '';
}

export const KB_AUDIT_QUERY = 'kb.audit.list';
export const KB_AUDIT_GET = 'kb.audit.get';
export const AUDIT_MAX_OFFSET = 1000000;
export const AUDIT_PAGE_SIZES = Object.freeze([20, 50, 100]);
const AUDIT_DEFAULT_PAGE_SIZE = 20;
export function auditNextBoundary(page) {
  if (!plain(page) || !Number.isSafeInteger(page.offset) || !Number.isSafeInteger(page.limit)
      || !Number.isSafeInteger(page.total) || page.offset < 0 || page.limit <= 0 || page.total < 0) return '';
  const next = page.offset + page.limit;
  return next > AUDIT_MAX_OFFSET && next < page.total
    ? '下一页 offset ' + next + ' 超过 ' + AUDIT_MAX_OFFSET
      + ' 分页上限；没有自动跳页，不能继续下一页。'
    : '';
}

const STATES = Object.freeze(['building', 'cancellation_requested', 'finishing', 'ready',
  'cancelled', 'timed_out', 'failed', 'expired']);
const LIVE_STATES = new Set(['building', 'cancellation_requested', 'finishing']);
const TERMINAL_STATES = new Set(['ready', 'cancelled', 'timed_out', 'failed', 'expired']);
const CANCELLABLE_STATES = new Set(['building']);
const STATUS_FIELDS = Object.freeze(['temporary', 'not_full_backup', 'sensitive']);
const SHA256 = /^[0-9a-f]{64}$/i;
const BASE64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;

function positive(value) { return Number.isSafeInteger(value) && value > 0; }
function nonNegative(value) { return Number.isSafeInteger(value) && value >= 0; }
function errorText(error) { return String(error?.message ?? error).slice(0, 700); }
function identifier(value) {
  return typeof value === 'string' && value.length > 0 && value.length <= 256
    && !/[\u0000-\u001f\u007f]/.test(value);
}
function filename(value) {
  return typeof value === 'string' && value.length > 0 && value.length <= 255
    && !/[\u0000-\u001f\u007f]/.test(value) && !/[\\/]/.test(value);
}
function expiresAt(value) {
  return typeof value === 'string' && value.length > 0 && value.length <= 128
    && !/[\u0000-\u001f\u007f]/.test(value) && Number.isFinite(Date.parse(value));
}
function validCounts(value) {
  return plain(value) && Object.values(value).every(nonNegative);
}

export function kbExportSupported(state) {
  return !!state?.authenticated && !!state?.capabilities?.has?.(KB_EXPORT_CAPABILITY);
}

function validateReady(result) {
  if (!plain(result.archive) || !SHA256.test(text(result.archive.sha256))
      || !positive(result.archive.bytes) || !filename(result.filename)
      || !expiresAt(result.expires_at) || result.format !== 'kb-export-v1'
      || !validCounts(result.counts)) {
    throw new Error('kb.export status 的 ready 归档字段不合法');
  }
  if (result.archive.bytes > Number.MAX_SAFE_INTEGER) throw new Error('kb.export 归档大小非法');
  return {
    archive: {sha256: text(result.archive.sha256).toLowerCase(), bytes: result.archive.bytes},
    filename: result.filename, expires_at: result.expires_at, format: result.format,
    counts: result.counts,
  };
}

function validateStatus(result, expectedScope, expectedExportId, expectedOperationId) {
  if (!plain(result) || result.scope !== expectedScope || !identifier(result.export_id)
      || !identifier(result.operation_id) || !STATES.includes(result.state)) {
    throw new Error('kb.export 响应缺少合法 scope/export_id/operation_id/state');
  }
  if (result.export_id !== expectedExportId || result.operation_id !== expectedOperationId) {
    throw new Error('kb.export 响应与当前导出世代不一致');
  }
  for (const field of STATUS_FIELDS) {
    if (result[field] !== true) throw new Error('kb.export 响应缺少 ' + field + '=true');
  }
  const normalized = {scope:result.scope, export_id:result.export_id, operation_id:result.operation_id,
    state:result.state, temporary:true, not_full_backup:true, sensitive:true};
  if (result.state === 'ready') Object.assign(normalized, validateReady(result));
  return normalized;
}

function validateStart(result, expectedScope, expectedOperationId) {
  if (!plain(result) || result.scope !== expectedScope || !identifier(result.export_id)
      || !identifier(result.operation_id) || result.operation_id !== expectedOperationId
      || result.export_id !== result.operation_id || !STATES.includes(result.state)) {
    throw new Error('kb.export 响应缺少合法 scope/export_id/operation_id/state');
  }
  for (const field of STATUS_FIELDS) {
    if (result[field] !== true) throw new Error('kb.export 响应缺少 ' + field + '=true');
  }
  const normalized = {scope:result.scope, export_id:result.export_id, operation_id:result.operation_id,
    state:result.state, temporary:true, not_full_backup:true, sensitive:true};
  if (result.state === 'ready') Object.assign(normalized, validateReady(result));
  return normalized;
}

function validateOptions(result, expectedScope) {
  if (!plain(result) || result.scope !== expectedScope || result.temporary !== true
      || result.not_full_backup !== true || result.sensitive !== true
      || !positive(result.max_archive_bytes) || !positive(result.max_expanded_bytes)
      || !plain(result.settings) || !positive(result.settings.ttl_seconds)
      || !positive(result.settings.max_concurrent) || !positive(result.settings.max_cached_exports)
      || !positive(result.settings.max_cache_bytes) || !positive(result.settings.max_build_seconds)
      || typeof result.notice !== 'string') {
    throw new Error('kb.export.options 响应不合法');
  }
  return {scope:result.scope, temporary:true, not_full_backup:true, sensitive:true,
    max_archive_bytes:result.max_archive_bytes, max_expanded_bytes:result.max_expanded_bytes,
    settings:{ttl_seconds:result.settings.ttl_seconds, max_concurrent:result.settings.max_concurrent,
      max_cached_exports:result.settings.max_cached_exports, max_cache_bytes:result.settings.max_cache_bytes,
      max_build_seconds:result.settings.max_build_seconds}, notice:result.notice};
}

function validateCancel(result, expectedScope, expectedExportId, expectedOperationId) {
  if (!plain(result) || result.scope !== expectedScope || result.export_id !== expectedExportId
      || result.operation_id !== expectedOperationId || result.temporary !== true
      || typeof result.effective !== 'boolean' || typeof result.cancellation_requested !== 'boolean'
      || !STATES.includes(result.state)) {
    throw new Error('kb.export.cancel 响应不合法');
  }
  return result;
}

function decodeBase64(value) {
  if (typeof value !== 'string' || !value || !BASE64.test(value)) throw new Error('kb.export.asset data_base64 不合法');
  let decoded;
  try { decoded = globalThis.atob(value); } catch { throw new Error('kb.export.asset data_base64 无法解码'); }
  return Uint8Array.from(decoded, character => character.charCodeAt(0));
}

function validateAsset(result, offset, limit, archiveBytes) {
  // session.asset uses bytes as the total resource size; kb.export.asset follows
  // the same bounded-stream shape. The page length comes from data_base64.
  if (!plain(result) || !positive(result.bytes) || result.bytes !== archiveBytes
      || !Number.isSafeInteger(result.next_offset) || typeof result.eof !== 'boolean'
      || result.next_offset <= offset || result.next_offset > archiveBytes) {
    throw new Error('kb.export.asset 分页字段不合法');
  }
  const bytes = decodeBase64(result.data_base64);
  if (bytes.length > limit || result.next_offset !== offset + bytes.length) {
    throw new Error('kb.export.asset 分页字节数或游标不连续');
  }
  if (result.eof ? result.next_offset !== archiveBytes : result.next_offset >= archiveBytes) {
    throw new Error('kb.export.asset eof/next_offset 与归档大小不一致');
  }
  return bytes;
}

export function createKbExportView(state, {rpc, getScope = () => 'workspace',
  onStatus = (value, kind) => status('settings-kb-export-status', value, kind)} = {}) {
  let options = null, context = null, busy = null, sequence = 0;
  const setStatus = (value, kind) => onStatus(value, kind);
  const scopeNow = () => getScope() === 'global' ? 'global' : 'workspace';
  const sessionNow = () => state.session?.id ?? null;
  function supported() { return kbExportSupported(state); }
  function current(request, expectedScope, expectedSession) {
    return request === sequence && state.authenticated && supported()
      && scopeNow() === expectedScope && sessionNow() === expectedSession;
  }
  function invalidate() { sequence++; options = null; context = null; busy = null; }
  function clear() {
    invalidate();
    render();
    setStatus('已清除当前导出状态；未向 Core 发送请求，也不会自动重试。', '');
  }
  function setText(id, value) { const node = $(id); if (node) node.textContent = text(value); }
  function setHidden(id, hidden) { const node = $(id); if (node) node.hidden = !!hidden; }
  function canStart() {
    return supported() && busy === null && !(context && LIVE_STATES.has(context.state));
  }
  function renderOptions() {
    if (!options) {
      setText('settings-kb-export-options-meta', '尚未读取导出选项。');
      setText('settings-kb-export-options-notice', '');
      return;
    }
    setText('settings-kb-export-options-meta',
      '临时：是 · 非完整备份：是 · 敏感原文：是 · 归档上限 ' + options.max_archive_bytes
      + ' bytes · 解压上限 ' + options.max_expanded_bytes + ' bytes · TTL ' + options.settings.ttl_seconds
      + 's · 并发 ' + options.settings.max_concurrent + ' · 最大缓存导出 '
      + options.settings.max_cached_exports + ' · 缓存字节 ' + options.settings.max_cache_bytes
      + ' · 构建上限 ' + options.settings.max_build_seconds + 's');
    setText('settings-kb-export-options-notice', options.notice);
  }
  function renderContext() {
    const scope = scopeNow();
    setText('settings-kb-export-scope', '当前范围：' + scope + '（仅此 scope，不跨 workspace）');
    if (!context) {
      setText('settings-kb-export-meta', '尚未开始导出。');
      setText('settings-kb-export-archive', '');
      setHidden('settings-kb-export-warning', true);
      return;
    }
    setText('settings-kb-export-meta', 'export_id：' + context.export_id + ' · operation_id：'
      + context.operation_id + ' · scope：' + context.scope + ' · state：' + context.state
      + ' · 临时：是 · 非完整备份：是 · 敏感原文：是');
    if (context.state === 'ready' && context.archive) {
      setText('settings-kb-export-archive', 'filename：' + context.filename + ' · sha256：'
        + context.archive.sha256 + ' · bytes：' + context.archive.bytes + ' · expires_at：'
        + (formatLocalTime(context.expires_at) ?? '不可得') + ' · format：' + context.format
        + ' · counts：' + JSON.stringify(context.counts));
      setHidden('settings-kb-export-warning', false);
      setText('settings-kb-export-warning', '归档是临时敏感数据：不是完整备份，过期或 Core 重启后失效；本页不会自动上传、自动重试或自动下载。');
    } else {
      setText('settings-kb-export-archive', '');
      setHidden('settings-kb-export-warning', true);
    }
  }
  function render() {
    const allowed = supported();
    const details = $('settings-kb-export-details');
    if (!allowed) {
      if (options || context || busy) invalidate();
      if (details) details.hidden = true;
      return;
    }
    if (details) details.hidden = false;
    if (options && options.scope !== scopeNow()) options = null;
    if (context && (context.scope !== scopeNow() || context.sessionId !== sessionNow())) invalidate();
    renderOptions();
    renderContext();
    const optionsButton = $('settings-kb-export-options');
    if (optionsButton) optionsButton.disabled = busy !== null;
    const start = $('settings-kb-export-start');
    if (start) {
      const fresh = !!context && TERMINAL_STATES.has(context.state);
      start.disabled = !canStart();
      start.textContent = fresh ? '开始新导出' : '确认导出当前范围';
      start.title = fresh
        ? '仅清除本地旧导出上下文并开始新导出；不会取消或覆盖服务端旧任务'
        : '显式确认后导出当前 scope；临时且不是完整备份';
    }
    const refresh = $('settings-kb-export-refresh');
    if (refresh) refresh.disabled = !context || busy !== null;
    const cancel = $('settings-kb-export-cancel');
    if (cancel) cancel.disabled = !context || !CANCELLABLE_STATES.has(context.state) || busy !== null;
    const download = $('settings-kb-export-download');
    if (download) download.disabled = !context || context.state !== 'ready' || !context.archive || busy !== null;
  }
  async function loadOptions() {
    if (!supported()) {
      setStatus('Core 未声明 kb.export；未发送导出选项请求。', 'is-error');
      render();
      return false;
    }
    if (busy) return false;
    const expectedScope = scopeNow(), expectedSession = sessionNow(), request = ++sequence;
    busy = 'options'; render(); setStatus('正在读取导出选项…');
    try {
      const result = await rpc.call('kb.export.options', {scope:expectedScope});
      if (!current(request, expectedScope, expectedSession)) return false;
      options = validateOptions(result, expectedScope);
      render();
      setStatus('已读取导出选项；归档包含敏感原文且不是完整备份。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request, expectedScope, expectedSession)) {
        setStatus('导出选项读取失败：' + errorText(error) + '；没有自动重试。', 'is-error');
      }
      return false;
    } finally {
      if (current(request, expectedScope, expectedSession)) { busy = null; render(); }
    }
  }
  async function start() {
    if (!supported()) { setStatus('Core 未声明 kb.export；未发送导出请求。', 'is-error'); return false; }
    if (busy) return false;
    if (context && LIVE_STATES.has(context.state)) {
      setStatus('当前范围仍有进行中的导出；请刷新状态或等待其结束，未开始新导出。', '');
      return false;
    }
    const expectedScope = scopeNow(), expectedSession = sessionNow();
    let confirmed = false;
    try {
      confirmed = typeof globalThis.confirm === 'function' && globalThis.confirm(
        '导出当前 ' + expectedScope + ' 知识库的敏感原文归档？归档是临时的，不是完整备份，过期或 Core 重启后失效；本页不会自动上传、自动重试或自动下载。继续？');
    } catch { confirmed = false; }
    if (!confirmed) { setStatus('已取消导出；未发送任何请求。', ''); return false; }
    let operation;
    try { operation = operationId(); } catch (error) {
      setStatus('无法生成安全 operation_id：' + errorText(error) + '；未发送导出请求。', 'is-error');
      return false;
    }
    // A terminal local context is only a display generation. Drop it locally;
    // never cancel or overwrite the server-side old task. Keep options.
    if (context) { context = null; render(); }
    const request = ++sequence;
    busy = 'start'; render(); setStatus('正在开始新导出… 不会自动轮询或自动重试，也不会取消服务端旧任务。');
    try {
      const result = await rpc.call('kb.export', {scope:expectedScope, confirm:true, operation_id:operation});
      if (!current(request, expectedScope, expectedSession)) return false;
      const started = validateStart(result, expectedScope, operation);
      context = {...started, sessionId:expectedSession};
      render();
      setStatus(started.state === 'ready' ? '导出已就绪；请显式下载归档。'
        : '导出已开始；请显式刷新状态，不会自动轮询。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request, expectedScope, expectedSession)) {
        setStatus('开始导出失败：' + errorText(error) + '；没有伪造 ready，也没有自动重试。', 'is-error');
      }
      return false;
    } finally {
      if (current(request, expectedScope, expectedSession)) { busy = null; render(); }
    }
  }
  async function refresh() {
    if (!supported()) { setStatus('Core 未声明 kb.export；未发送状态请求。', 'is-error'); return false; }
    if (!context) { setStatus('尚未开始导出。', 'is-error'); return false; }
    if (busy) return false;
    const expectedScope = scopeNow(), expectedSession = sessionNow(), exportId = context.export_id,
      operation = context.operation_id, request = ++sequence;
    busy = 'status'; render(); setStatus('正在刷新导出状态… 无自动轮询或自动重试。');
    try {
      const result = await rpc.call('kb.export.status', {scope:expectedScope, export_id:exportId});
      if (!current(request, expectedScope, expectedSession)) return false;
      const next = validateStatus(result, expectedScope, exportId, operation);
      context = {...next, sessionId:expectedSession};
      render();
      setStatus(next.state === 'ready' ? '导出已就绪；请显式下载归档。'
        : '导出状态：' + next.state + '；请再次显式刷新，不会自动轮询。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request, expectedScope, expectedSession)) {
        setStatus('导出状态读取失败：' + errorText(error) + '；没有伪造 ready，也没有自动重试。', 'is-error');
      }
      return false;
    } finally {
      if (current(request, expectedScope, expectedSession)) { busy = null; render(); }
    }
  }
  async function cancel() {
    if (!supported()) { setStatus('Core 未声明 kb.export；未发送取消请求。', 'is-error'); return false; }
    if (!context) { setStatus('尚未开始导出。', 'is-error'); return false; }
    if (busy) return false;
    if (!CANCELLABLE_STATES.has(context.state)) { setStatus('当前导出状态不允许取消。', 'is-error'); return false; }
    let confirmed = false;
    try { confirmed = typeof globalThis.confirm === 'function'
      && globalThis.confirm('取消当前导出？已接纳的构建工作可能仍会收尾；本页不会自动重试或自动删除归档。'); } catch { confirmed = false; }
    if (!confirmed) { setStatus('已取消取消操作；未发送任何请求。', ''); return false; }
    const expectedScope = scopeNow(), expectedSession = sessionNow(), exportId = context.export_id,
      operation = context.operation_id, request = ++sequence;
    busy = 'cancel'; render(); setStatus('正在请求取消导出… 不会自动重试。');
    try {
      const result = await rpc.call('kb.export.cancel', {scope:expectedScope, export_id:exportId});
      if (!current(request, expectedScope, expectedSession)) return false;
      const next = validateCancel(result, expectedScope, exportId, operation);
      context = {...context, state:next.state, cancellation_requested:next.cancellation_requested,
        effective:next.effective, sessionId:expectedSession};
      render();
      setStatus('取消请求状态：' + next.state + (next.effective ? '（已生效）' : '（尚在收尾，请显式刷新）'), 'is-ok');
      return true;
    } catch (error) {
      if (current(request, expectedScope, expectedSession)) {
        setStatus('取消导出失败：' + errorText(error) + '；没有自动重试。', 'is-error');
      }
      return false;
    } finally {
      if (current(request, expectedScope, expectedSession)) { busy = null; render(); }
    }
  }
  async function download() {
    if (!supported()) { setStatus('Core 未声明 kb.export；未发送下载请求。', 'is-error'); return false; }
    if (!context || context.state !== 'ready' || !context.archive) {
      setStatus('导出尚未 ready；未下载。', 'is-error'); return false;
    }
    if (busy) return false;
    const expectedScope = scopeNow(), expectedSession = sessionNow(), exportId = context.export_id,
      archive = context.archive, request = ++sequence;
    const filenameValue = context.filename;
    if (options && archive.bytes > options.max_archive_bytes) {
      setStatus('归档大小超过已读取的上限；未下载。', 'is-error'); return false;
    }
    busy = 'download'; render(); setStatus('正在分页读取归档… 不会自动重试或上传。');
    const parts = [];
    let offset = 0;
    const maxPages = Math.ceil(archive.bytes / KB_EXPORT_LIMIT) + 2;
    try {
      for (let page = 0; page < maxPages; page++) {
        const result = await rpc.call('kb.export.asset', {scope:expectedScope, export_id:exportId,
          reference:{sha256:archive.sha256, bytes:archive.bytes}, offset, limit:KB_EXPORT_LIMIT});
        if (!current(request, expectedScope, expectedSession)) return false;
        const bytes = validateAsset(result, offset, KB_EXPORT_LIMIT, archive.bytes);
        parts.push(bytes); offset = result.next_offset;
        if (result.eof) break;
      }
      if (offset !== archive.bytes) throw new Error('kb.export.asset 未读完归档');
      const assembled = new Uint8Array(offset);
      let position = 0;
      for (const part of parts) { assembled.set(part, position); position += part.length; }
      const digest = await sha256(assembled, {subtle:globalThis.crypto?.subtle,
        isCurrent: () => current(request, expectedScope, expectedSession)});
      if (digest === null) return false;
      if (digest !== archive.sha256.toLowerCase()) {
        throw new Error('kb.export 归档 SHA-256 校验失败，下载已阻止');
      }
      const blob = new Blob([assembled], {type:'application/zip'});
      if (!globalThis.URL?.createObjectURL) throw new Error('浏览器不支持临时 object URL');
      const url = globalThis.URL.createObjectURL(blob);
      try {
        const anchor = document.createElement('a');
        anchor.href = url;
        anchor.download = filenameValue;
        anchor.rel = 'noopener';
        if (typeof anchor.click !== 'function') throw new Error('浏览器无法触发下载');
        document.body?.append?.(anchor);
        anchor.click();
        anchor.remove?.();
      } finally {
        globalThis.setTimeout?.(() => globalThis.URL?.revokeObjectURL?.(url), 1000);
      }
      render();
      setStatus('已生成下载：' + filenameValue + '；临时归档不会自动上传。', 'is-ok');
      return true;
    } catch (error) {
      if (current(request, expectedScope, expectedSession)) {
        setStatus('下载失败：' + errorText(error) + '；没有自动重试，未生成文件。', 'is-error');
      }
      return false;
    } finally {
      if (current(request, expectedScope, expectedSession)) { busy = null; render(); }
    }
  }
  $('settings-kb-export-options') && ($('settings-kb-export-options').onclick = () => void loadOptions());
  $('settings-kb-export-start') && ($('settings-kb-export-start').onclick = () => void start());
  $('settings-kb-export-refresh') && ($('settings-kb-export-refresh').onclick = () => void refresh());
  $('settings-kb-export-cancel') && ($('settings-kb-export-cancel').onclick = () => void cancel());
  $('settings-kb-export-download') && ($('settings-kb-export-download').onclick = () => void download());
  render();
  return {render, clear, loadOptions, start, refresh, cancel, download,
    isBusy: () => busy !== null, isSupported: supported, options: () => options,
    context: () => context};
}
