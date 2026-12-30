export const TRANSCRIPT_WINDOW='session.transcript.window';
export const LIVE_MESSAGES=Object.freeze({count:1200,bytes:12*1024*1024});
export const HISTORY_MESSAGES=Object.freeze({count:1600,bytes:16*1024*1024});
export const LIVE_EVENTS=Object.freeze({count:1000,bytes:4*1024*1024});
const RECENT_TRANSCRIPTS=3; // Includes the selected session.
const timeline=(workspaceId=null)=>({workspaceId,resumed:false,eventReady:false,messageReady:false,legacyLimited:false,legacyNextRead:{},lateLimited:false,liveBefore:null,recentTurns:[],turnNeighbors:new Map(),
  initialRequest:null,initialError:false,archive:null,request:null,requestDirection:null,error:'',errorDirection:null});

// The sole owner of the selected session and its generation.
export function createState() {
  return {session:null, epoch:0, connectionEpoch:0, sessionStateStale:false, sessionLifecycleRevocation:null, authenticated:false, workbench:false, workspaceId:null, workbenchArchived:false, coreVersion:null, protocolVersion:null, capabilities:new Set(), hostCapabilities:new Set(), info:null, workspaceLifecycle:null, workspaceLifecycleLoading:false,
    catalog:null, sessions:[], sessionQuery:'', filter:'active', listRequest:0, data:null,
    events:new Map(), eventCursor:'0', messages:new Map(), transcriptCursor:'0', timeline:timeline(), recentTranscripts:new Map(),
    preview:null, retiredPreviewKeys:new Set(), interruptedPreviews:[], drafts:new Map(), imageDrafts:new Map(), pasteDrafts:new Map(), pendingSubmissions:new Map(), permissionUpdates:new Map(), promptDirty:false,
    modelDirty:false, modelOptimistic:null, approvals:[], approvalMutation:0, approvalChecks:new Map(), questions:[], questionMutation:0, exportContext:null, busy:new Set()};
}
// Display the chosen binding immediately while its write is in flight or its
// receipt is being published, without rewriting the durable projection early.
export function currentModelSelection(s) {
  return s.modelOptimistic?.selection ?? s.data?.metadata?.selection ?? s.data?.configuration?.selection;
}
export function settleModelOptimistic(s) {
  const optimistic=s.modelOptimistic;
  if(!optimistic)return false;
  const saved=s.data?.metadata?.selection??s.data?.configuration?.selection;
  if(saved&&saved.provider_id===optimistic.selection.provider_id&&saved.model_id===optimistic.selection.model_id){
    s.modelOptimistic=null;return true;
  }
  return false;
}
export function context(s) { return Object.freeze({session_id:s.session?.id ?? null, epoch:s.epoch}); }
export function current(s,c) { return s.authenticated && s.epoch===c.epoch && (s.session?.id ?? null)===c.session_id; }

export const TEAM_CAPABILITIES = Object.freeze(['team.get', 'team.message.list']);
export function teamSupported(state) {
  return !!state?.authenticated && TEAM_CAPABILITIES.every(cap => state.capabilities?.has(cap));
}

export function hasHostCapability(state, method) {
  return !!state?.authenticated && state?.workbench === true
    && state?.hostCapabilities?.has?.('workbench.' + method) === true;
}
export function hasScopedCapability(state, method) {
  return !!state?.authenticated && !(state?.workbench && !state?.workspaceId)
    && state?.capabilities?.has?.(method) === true;
}
export function hasHostCapabilities(state, methods) {
  return methods.every(method => hasHostCapability(state, method));
}
export function hasGlobalOrScopedCapabilities(state, methods) {
  return hasHostCapabilities(state, methods)
    || methods.every(method => hasScopedCapability(state, method));
}
export function hasGlobalOrScopedCapability(state, method) {
  return hasHostCapability(state, method) || hasScopedCapability(state, method);
}

export const MCP_CAPABILITIES = Object.freeze([
  'mcp.settings.get', 'mcp.settings.save', 'mcp.settings.reset',
]);
export const MCP_REFRESH_CAPABILITY = 'mcp.server.refresh';
export function mcpSupported(state) {
  return hasGlobalOrScopedCapabilities(state, MCP_CAPABILITIES);
}
export function mcpRefreshSupported(state) {
  return hasGlobalOrScopedCapability(state, MCP_REFRESH_CAPABILITY);
}

export const HARNESS_CAPABILITIES = Object.freeze([
  'harness.settings.get', 'harness.settings.save', 'harness.settings.reset',
]);
// Methods shown in the system panel, not an authorization check.
export function displayedHarnessCapabilities(state) {
  return hasHostCapabilities(state, HARNESS_CAPABILITIES) ? HARNESS_CAPABILITIES
    : HARNESS_CAPABILITIES.filter(cap => hasScopedCapability(state, cap));
}
export function harnessSupported(state) {
  return hasGlobalOrScopedCapabilities(state, HARNESS_CAPABILITIES);
}

export const INGRESS_CAPABILITIES = Object.freeze([
  'ingress.settings.get', 'ingress.settings.save', 'ingress.settings.reset',
]);
export function ingressDomain(state) {
  if (hasHostCapabilities(state, INGRESS_CAPABILITIES)) return 'host';
  if (INGRESS_CAPABILITIES.every(cap => hasScopedCapability(state, cap))) return 'scoped';
  if (hasHostCapability(state, 'ingress.settings.get')) return 'host';
  if (hasScopedCapability(state, 'ingress.settings.get')) return 'scoped';
  return null;
}
export function ingressSupported(state) {
  return ingressDomain(state) !== null;
}
export function ingressOperationSupported(state, operation) {
  const domain = ingressDomain(state);
  if (!domain) return false;
  const method = 'ingress.settings.' + operation;
  return domain === 'host' ? hasHostCapability(state, method) : hasScopedCapability(state, method);
}

export const PLUGIN_STATUS_CAPABILITY = 'plugin.status';
export function pluginStatusSupported(state) {
  return !!state?.authenticated && !!state?.capabilities?.has?.(PLUGIN_STATUS_CAPABILITY);
}
export const PLUGIN_REGISTRY_CAPABILITIES = Object.freeze([
  'plugin.list', 'plugin.get', 'plugin.inspect', 'plugin.install', 'plugin.uninstall',
  'plugin.enable', 'plugin.disable', 'plugin.update', 'plugin.config.get', 'plugin.config.set',
  'plugin.start', 'plugin.stop', 'plugin.reload', 'plugin.logs', 'plugin.check',
]);
export function pluginRegistryDomain(state) {
  if (hasHostCapability(state, 'plugin.list')) return 'host';
  if (hasScopedCapability(state, 'plugin.list')) return 'scoped';
  return null;
}
export function pluginRegistrySupported(state) {
  return pluginRegistryDomain(state) !== null;
}
export function pluginRegistryOperationSupported(state, operation) {
  const domain = pluginRegistryDomain(state);
  if (!domain) return false;
  const method = 'plugin.' + operation;
  return domain === 'host' ? hasHostCapability(state, method) : hasScopedCapability(state, method);
}

// Scope recovery by workspace and session within the current login lifetime.
export function isTerminalApprovalStatus(status) { return status==='approved'||status==='denied'; }
export function approvalScope(s) { return JSON.stringify([s.workbench,s.workspaceId,s.session?.id??null]); }
export function approvalChecks(s,scope=approvalScope(s)) { return s.approvalChecks.get(scope); }
export function pendingApprovalId(s) {
  const id=s.data?.pending_approval_id??s.data?.session?.pending_approval_id;
  return id&&!isTerminalApprovalStatus(approvalChecks(s)?.get(id)?.result)?id:null;
}
const SESSION_HASH_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
export function memberPageHash(parent, member, before = null) {
  if (!parent || !SESSION_HASH_ID.test(member) || (before !== null && !SESSION_HASH_ID.test(before))) return parent;
  return parent + '&member=' + member.toLowerCase() + (before ? '&before=' + before.toLowerCase() : '');
}
export function memberPageFromHash(hash) {
  const match = /^(#(?:workspace=[^&]+&)?session=[^&]+)&member=([^&]+)(?:&before=([^&]+))?$/i.exec(hash ?? '');
  if (!match || !SESSION_HASH_ID.test(match[2]) || (match[3] && !SESSION_HASH_ID.test(match[3]))) return null;
  return {parent:match[1].toLowerCase(), member:match[2].toLowerCase(), before:match[3]?.toLowerCase() ?? null};
}
export function sessionHash(id) {
  return typeof id === 'string' && SESSION_HASH_ID.test(id) ? '#session=' + id.toLowerCase() : '';
}
export function sessionFromHash(hash, sessions) {
  const wanted=sessionIdFromHash(hash);
  if (!wanted || !Array.isArray(sessions)) return null;
  return sessions.find(session => typeof session?.id === 'string' && session.id.toLowerCase() === wanted) ?? null;
}
export function sessionIdFromHash(hash) {
  const match=/^#session=([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i.exec(memberPageFromHash(hash)?.parent ?? String(hash??''));
  return match?match[1].toLowerCase():null;
}
const mapRevs = new WeakMap();
function bumpMapRev(map) {
  mapRevs.set(map, (mapRevs.get(map) ?? 0) + 1);
}
function mapRev(map) {
  return mapRevs.get(map) ?? 0;
}
// Only the bounded, durable transcript windows survive a switch. Requests,
// previews, raw events and anything that authorizes an action start fresh.
function switchTranscript(s,session){
  const recent=s.recentTranscripts,previous=s.timeline;
  if(!s.authenticated||!session||!s.capabilities.has(TRANSCRIPT_WINDOW)||previous.workspaceId!==s.workspaceId){
    recent.clear();
    return;
  }
  const cached=recent.get(session.id);
  recent.delete(session.id);
  if(s.session&&s.session.id!==session.id&&previous.messageReady){
    const {archive,liveBefore,lateLimited,recentTurns,turnNeighbors}=previous;
    recent.set(s.session.id,{messages:s.messages,cursor:s.transcriptCursor,archive,liveBefore,lateLimited,recentTurns,turnNeighbors});
    if(recent.size>=RECENT_TRANSCRIPTS)recent.delete(recent.keys().next().value);
  }
  return cached;
}
export function selectSession(s,session) {
  previewGuard.delete(s);
  const cached=switchTranscript(s,session);
  s.epoch++; s.session=session; s.data=null; s.sessionStateStale=false; s.events=new Map(); s.messages=cached?.messages??new Map();
  s.eventCursor='0'; s.transcriptCursor=cached?.cursor??'0'; s.timeline=timeline(s.workspaceId); s.preview=null; s.retiredPreviewKeys=new Set();
  if(cached){
    const {archive,liveBefore,lateLimited,recentTurns,turnNeighbors}=cached;
    Object.assign(s.timeline,{archive,liveBefore,lateLimited,recentTurns,turnNeighbors,messageReady:true,resumed:true});
  }
  s.promptDirty=false; s.modelDirty=false; s.modelOptimistic=null; s.approvals=[]; s.approvalMutation=0; s.questions=[];
  s.exportContext=null; s.busy=new Set();
  return context(s);
}
export function decimal(value) {
  if (typeof value !== 'string' || !/^(0|[1-9][0-9]*)$/.test(value)) throw new Error('Invalid decimal sequence');
  return BigInt(value);
}
export function mergeRecords(map,records,idField='event_id') {
  for (const record of records) {
    decimal(record.seq);
    const key=record[idField];
    if (typeof key !== 'string' || !key) throw new Error('Missing durable record identity');
    map.set(key,record);
  }
  if (records.length) bumpMapRev(map);
  return [...map.values()].sort((a,b)=>decimal(a.seq)<decimal(b.seq)?-1:decimal(a.seq)>decimal(b.seq)?1:0);
}
// Retained JSON is charged at three bytes per UTF-16 unit (covers UTF-8 and
// two-byte JS strings), plus per-record overhead. Cache only scalar weights.
const weights=new WeakMap();
function weight(record){
  let size=weights.get(record);
  if(size===undefined){size=JSON.stringify(record).length*3+128;weights.set(record,size);}
  return size;
}
export function retainRecords(map,records,limits,idField='event_id') {
  const sorted=mergeRecords(map,records,idField);
  let bytes=0,first=sorted.length;
  for(let i=sorted.length-1;i>=0&&sorted.length-i<=limits.count;i--){
    const size=weight(sorted[i]);
    if(bytes+size>limits.bytes)break;
    bytes+=size;first=i;
  }
  for(let i=0;i<first;i++)map.delete(sorted[i][idField]);
  if (first > 0) bumpMapRev(map);
  return {bytes,dropped:first,firstSeq:sorted[first]?.seq};
}
export const RETIRED_PREVIEW_LIMIT=1024;
export const INTERRUPTED_PREVIEW_LIMITS=Object.freeze({content:100*1024,reasoning:50*1024,count:30});
function retirePreview(s,key){
  s.retiredPreviewKeys.add(key);
  if(s.retiredPreviewKeys.size>RETIRED_PREVIEW_LIMIT)s.retiredPreviewKeys.delete(s.retiredPreviewKeys.values().next().value);
}

export const INPUT_LIMIT=128*1024;
export const pasteName=file=>'粘贴文本 '+file.number+'.txt';
// Text files use the same wire format as the text picker. Keep the draft
// separate until submission so the visible textarea stays editable.
export function composerText(text,pastes=[]){
  const content=[text,...pastes.map(file=>'【'+pasteName(file)+'】\n'+file.text)].filter(Boolean).join('\n\n');
  if(new TextEncoder().encode(content).length>INPUT_LIMIT)throw Error('正文和文本附件合计不能超过 128 KiB。');
  return content;
}
export function submission(text,pastes=[]) {
  if (!text.trim()&&!pastes.length) throw new Error('请输入消息内容');
  if (/^\/[A-Za-z][A-Za-z0-9_-]*(?:\s|$)/.test(text.trim())) {
    if(pastes.length)throw Error('控制命令不能携带文本附件。');
    return {method:'session.command',params:{command:text}};
  }
  return {method:'session.submit',params:{text:composerText(text,pastes)}};
}
export function hasUnconfirmedUploadSubmit(s) {
  return [...s.pendingSubmissions.values()].some(pending=>pending.hasUploads);
}
export function workspaceWritable(s) {
  if(s.workbench&&!s.workspaceId)return false;
  return s.capabilities.has('workspace.get') ? s.workspaceLifecycle?.execution_available === true : !s.workbenchArchived;
}
function sessionRevoked(s) {
  const revocation=s.sessionLifecycleRevocation;
  return !!revocation&&current(s,revocation);
}
export function activeSession(s) {
  return !!s.session?.id&&s.data?.metadata?.lifecycle==='active'&&workspaceWritable(s)&&!sessionRevoked(s);
}
// A selection or socket generation is not the lifetime of a permission CAS.
export function permissionScope(s) {
  if(!s.session?.id||(s.workbench&&!s.workspaceId))return null;
  return JSON.stringify([s.workbench,s.workspaceId??s.session.workspace_id??null,s.session.id]);
}
export function eligibility(s) {
  const d=s.data, c=d?.configuration ?? s.info?.model_runtime;
  const life=d?.metadata?.lifecycle;
  const healthy=!!c && c.storage_poisoned!==true;
  const settled=!!d && !d.control_persistence_pending && !d.management_pending && healthy;
  const writable=workspaceWritable(s),revoked=sessionRevoked(s);
  const active=writable&&life==='active'&&!revoked;
  const permitted=active&&!d?.controls?.needs_review;
  const modelReady=!!c&&c.configured===true&&c.ready===true;
  // Drafting must not depend on a configured model: the operator can write the
  // message and keep the draft before choosing one. Sending still requires a
  // ready model, so the submit guard is unchanged (WDA-007).
  const compose=permitted&&settled;
  const permission=s.permissionUpdates.get(permissionScope(s));
  // The composer shows the proposed destination before Core has accepted it.
  const modelPending=s.busy.has('model')||!!s.modelOptimistic;
  const executionClear=!permission?.pending&&permission?.requiredRevision==null&&!modelPending;
  return {active,life,settled,manage:writable&&settled&&!(revoked&&life==='active')&&!d.active_run_id,
    compose,modelPending,send:compose&&modelReady&&executionClear,
    retrySubmission:!!s.session?.id&&permitted&&executionClear,
    resume:permitted&&settled&&!d?.active_run_id&&executionClear};
}
export const LIVE_SESSION_SETTINGS='session.settings.live';
export const SESSION_PERMISSION_SET='session.permission.set';
const sessionSettingMethods=new Set(['session.model.select','session.thinking.set','team.mode.set',SESSION_PERMISSION_SET]);
// Model, thinking and team settings may apply on a later step. Permissions
// never change during an active run, even with live settings support.
export function sessionSettingBlock(s,method,e=eligibility(s)) {
  if(!s.authenticated||!s.session?.id)return 'no_session';
  if(!sessionSettingMethods.has(method)||!s.capabilities.has(method))return 'unsupported';
  if(!s.data)return 'loading';
  if(!workspaceWritable(s))return 'workspace';
  if(!e.active)return 'inactive';
  if(method===SESSION_PERMISSION_SET&&(s.data.active_run_id||pendingApprovalId(s)))return 'running';
  if(method!=='team.mode.set'&&s.data.controls?.needs_review)return 'needs_review';
  if(s.data.active_run_id&&!s.capabilities.has(LIVE_SESSION_SETTINGS))return 'legacy_active';
  if(!e.settled||s.busy.has('action')||s.busy.has('stop'))return 'busy';
  return null;
}
export function outcomeAcknowledgementSupported(s) {
  return s.capabilities.has('tool.verification.list')&&s.capabilities.has('tool.verification.acknowledge');
}
export function outcomeAcknowledgementEligible(s,e=eligibility(s)) {
  return outcomeAcknowledgementSupported(s)&&e.active&&e.manage&&s.data?.controls?.needs_review===true&&!s.busy.has('stop');
}
export function previewKey(p) { return [p.run_id,p.step_id,p.attempt_id].join(':'); }
// A raw committed event may arrive before the matching display row. Only the
// pair (or a display row carrying its verified scope) completes the handoff.
export function committedModelResponse(event,p) {
  const q=event?.payload;
  return event?.type==='model.response'&&(!event.session_id||event.session_id===p.session_id)&&
    (q?.purpose==='main'||q?.purpose==null)&&q?.run_id===p.run_id&&q?.step_id===p.step_id;
}
export function publishedResponse(s,p) {
  for(const row of s.messages.values())if(row.type==='model.response'){
    if(row.run_id===p.run_id&&row.step_id===p.step_id)return true;
    if(committedModelResponse(s.events.get(row.event_id),p))return true;
  }
  return false;
}
const previewGuard = new WeakMap();
export function acceptPreview(s,p) {
  if (p.session_id!==s.session?.id || !p.run_id || !p.step_id || !p.attempt_id || !p.preview?.message) return false;
  if (s.data?.active_run_id!==p.run_id || s.data?.controls?.user_stopped || s.data?.control_persistence_pending) return false;
  const key=previewKey(p);
  if (s.retiredPreviewKeys.has(key)) return false;
  const guard=previewGuard.get(s);
  const sameAttempt=!!(guard
    && guard.sessionId===p.session_id
    && guard.key===key
    && guard.eventsMap===s.events
    && guard.messagesMap===s.messages
    && guard.eventsRev===mapRev(s.events)
    && guard.messagesRev===mapRev(s.messages)
    && guard.eventsSize===s.events.size
    && guard.messagesSize===s.messages.size
    && guard.eventCursor===s.eventCursor
    && guard.transcriptCursor===s.transcriptCursor
    && s.preview&&previewKey(s.preview)===key);
  if (!sameAttempt) {
    if (publishedResponse(s,p)) return false;
    for (const e of s.events.values()) {
      if (committedModelResponse(e,p)||(e.type==='model.failed'&&(!e.session_id||e.session_id===p.session_id)&&e.payload?.run_id===p.run_id&&
        e.payload?.step_id===p.step_id&&e.payload?.attempt_id===p.attempt_id)) return false;
    }
  }
  if (s.preview && previewKey(s.preview)!==key) retirePreview(s,previewKey(s.preview));
  s.preview=p;
  previewGuard.set(s,{
    sessionId:p.session_id,
    key,
    eventsMap:s.events,
    messagesMap:s.messages,
    eventsRev:mapRev(s.events),
    messagesRev:mapRev(s.messages),
    eventsSize:s.events.size,
    messagesSize:s.messages.size,
    eventCursor:s.eventCursor,
    transcriptCursor:s.transcriptCursor,
  });
  return true;
}
export function clearPreview(s) { previewGuard.delete(s); if(s.preview) retirePreview(s,previewKey(s.preview)); s.preview=null; }
// A stop discards the live preview; keep the already-streamed text locally so
// the operator can still read/copy it. This is presentation-only residue, not
// a durable event, and is explicitly labelled as interrupted (WDC-001).
export function retainInterruptedPreview(s,at=Date.now()){
  const p=s.preview,message=p?.preview?.message;
  if(!p||!message)return false;
  const content=typeof message.content==='string'?message.content:'';
  const reasoning=typeof message.reasoning_content==='string'?message.reasoning_content:'';
  if(!content.trim()&&!reasoning.trim())return false;
  const row={session_id:p.session_id??s.session?.id??null,run_id:p.run_id??null,step_id:p.step_id??null,
    content:content.slice(-INTERRUPTED_PREVIEW_LIMITS.content),reasoning:reasoning.slice(-INTERRUPTED_PREVIEW_LIMITS.reasoning),at};
  s.interruptedPreviews=[...(s.interruptedPreviews??[]),row].slice(-INTERRUPTED_PREVIEW_LIMITS.count);
  return true;
}

export function operationId(crypto=globalThis.crypto) {
  if(typeof crypto?.randomUUID==='function')return crypto.randomUUID();
  if(typeof crypto?.getRandomValues!=='function')throw new Error('浏览器缺少安全随机数能力，操作未发送');
  const bytes=crypto.getRandomValues(new Uint8Array(16));bytes[6]=(bytes[6]&15)|64;bytes[8]=(bytes[8]&63)|128;
  const h=Array.from(bytes,b=>b.toString(16).padStart(2,'0')).join('');
  return h.slice(0,8)+'-'+h.slice(8,12)+'-'+h.slice(12,16)+'-'+h.slice(16,20)+'-'+h.slice(20);
}
