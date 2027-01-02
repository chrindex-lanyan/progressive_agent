import {el,clipped} from '../renderers/safe.mjs';
import {toolTitle} from '../renderers/messages.mjs';
import {eligibility,approvalChecks,pendingApprovalId} from '../state.mjs';
import {$,status} from './dom.mjs';
import {formatTimeRange} from '../time.mjs';

// querySelectorAll returns a NodeList, not an Array: it has no filter/map.
// Treat any array-like result uniformly so a real browser and the fake test DOM
// follow the same path (PA-RA-1).
function buttonsOf(node) {
  if (!node || typeof node.querySelectorAll !== 'function') return [];
  const found = node.querySelectorAll('button');
  return found && typeof found.length === 'number' ? Array.from(found) : [];
}
function currentFocus() {
  try { return typeof document !== 'undefined' ? document.activeElement ?? null : null; } catch { return null; }
}
// Never steal the caret from a control the operator is typing in (composer,
// approval reason, settings). The polite live region still announces.
function isEditableFocus(node) {
  if (!node) return false;
  const tag = String(node.tagName ?? '').toUpperCase();
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return true;
  if (node.isContentEditable === true) return true;
  const composer = typeof document !== 'undefined' && typeof document.getElementById === 'function' ? document.getElementById('composer-form') : null;
  return !!composer && typeof composer.contains === 'function' && composer.contains(node);
}

function requestOf(a) {
  const value = a?.request;
  if (value && typeof value === 'object' && !Array.isArray(value)) return value;
  if (typeof value === 'string') { try { const parsed = JSON.parse(value); return parsed && typeof parsed === 'object' ? parsed : {}; } catch { return {}; } }
  return {};
}
function planOf(a) { const plan = requestOf(a).plan; return plan && typeof plan === 'object' ? plan : {}; }
export function approvalTool(a) {
  const request = requestOf(a), plan = planOf(a);
  const value = request.tool ?? request.name ?? a?.tool ?? plan.name ?? a?.name;
  return typeof value === 'string' && value.trim() ? clipped(value.trim(), 120) : '未知操作';
}
export function approvalRisk(a) {
  const request = requestOf(a), plan = planOf(a);
  const value = request.risk ?? plan.risk ?? '不可得';
  return clipped(String(value), 60);
}
function approvalTitle(a) {
  const title=toolTitle({function:{name:approvalTool(a)}});
  const {member_id:id,member_name:name}=requestOf(a);
  if(!id)return title;
  return '子智能体 '+(name||String(id).slice(0,8))+' · '+title;
}
function formatToolSource(source) {
  if (!source || typeof source !== 'object' || Array.isArray(source)) return '';
  const kind = typeof source.kind === 'string' ? source.kind : '';
  const id = typeof source.id === 'string' ? clipped(source.id, 80) : '';
  const location = typeof source.location === 'string' ? source.location : '';
  if (kind === 'workspace') {
    if (location === 'remote') return id ? '远程工作区（' + id + '）' : '远程工作区';
    return '本地工作区';
  }
  if (kind === 'internal') {
    if (id === 'blackboard') return '大黑板';
    if (id === 'workspace_note') return '工作区备忘';
    if (id === 'web_read') return '联网读取';
    if (id.startsWith('web_extract:')) return '网页提取（' + clipped(id.slice('web_extract:'.length), 60) + '）';
    if (id.startsWith('web_search:')) return '联网搜索（' + clipped(id.slice('web_search:'.length), 60) + '）';
    return id ? '内置（' + id + '）' : '内置';
  }
  if (kind === 'plugin') return id ? '插件 · ' + id : '外部插件';
  if (kind === 'mcp') return id ? 'MCP · ' + id : '外部 MCP';
  return '';
}
const executionBoundaryLabels = new Map([
  ['bubblewrap_runtime_only','Bubblewrap 隔离\n仅系统运行时，不挂载工作区'],
  ['bubblewrap_read_only_workspace','Bubblewrap 隔离\n将工作区根目录只读挂载到 /workspace'],
  ['bubblewrap_read_only_workspace_view','Bubblewrap 隔离\n/workspace 是过滤后的只读工作区视图，不包含 Git 元数据或受保护路径'],
  ['bubblewrap_workspace_repositories','隔离命令可读写工作区及其中的 Git 仓库（含子仓库），不开放网络'],
  ['bubblewrap_bash_workspace_repositories','隔离 Bash 可读写工作区及其中的 Git 仓库（含子仓库），不开放网络'],
  ['bubblewrap_project_files','隔离命令可读写整个项目中的敏感文件和目录（含 .env、.npmrc、证书和密钥）。命令不能联网，输出可能发送给模型。'],
  ['bubblewrap_project_files_and_git','隔离命令可读写 Git 子仓库和整个项目中的敏感文件和目录（含 .env、.npmrc、证书和密钥）。命令不能联网，输出可能发送给模型。'],
  ['bubblewrap_writable_workspace','Bubblewrap 隔离\n将工作区根目录可写挂载到 /workspace'],
  ['bubblewrap_writable_cwd_only','Bubblewrap 隔离\n仅将所选工作目录可写挂载到 /workspace，不挂载父目录或同级目录'],
  ['bubblewrap_writable_bash_workspace','Bubblewrap 隔离\nBash 可写入挂载到 /workspace 的主工作区（含根 Git 元数据）'],
  ['bubblewrap_writable_bash_cwd_only','Bubblewrap 隔离\nBash 仅可写入挂载到 /workspace 的所选工作目录，不挂载父目录或同级目录'],
  ['bubblewrap_masked_host','Bubblewrap 宿主机提权隔离\n可访问宿主机路径与网络，仍屏蔽敏感目录与受保护路径'],
]);
// Only the inspected, Core-assigned origin can describe a grant. Tool
// arguments and the developer preview address are not permission scopes.
function approvalOrigin(display) {
  const origin = display?.origin_grant;
  if (typeof origin !== 'string') return '';
  try {
    const url = new URL(origin);
    return ['https:', 'http:'].includes(url.protocol) && url.origin === origin ? origin : '';
  } catch { return ''; }
}
function approvalCommand(document,value,history) {
  const args=Array.isArray(value)?value:[value];
  if(!history||!args.some(arg=>typeof arg==='string'&&arg.includes('\n'))){
    return el(document,'pre','approval-command',JSON.stringify(value));
  }
  const block=el(document,'pre','approval-command');
  for(const arg of args){
    block.append(el(document,'span','approval-argument',arg===''?'""':arg));
  }
  return block;
}
function appendApprovalOperation(document, body, a, state, history) {
  const display=a?.display;
  if (!display) return;
  const fact=(label,value)=>body.append(el(document,'p','approval-facts',label+'：'+value));
  const hostOnce=display.escalation?.scope==='host_once';
  const toolSourceText=hostOnce && display.tool_source?.location==='remote'
    ?'远程工作区（'+display.tool_source.id+'）'
    :formatToolSource(display.tool_source);
  if(toolSourceText)fact('工具来源',toolSourceText);
  if (display.tool_source?.kind === 'internal' && typeof display.tool_source.id === 'string' && display.tool_source.id.startsWith('web_extract:')) {
    body.append(el(document,'strong','approval-facts is-warn','完整网址将发送给网页搜索服务商。请核对网址及查询参数，本次提取单独审批。'));
  }
  const origin = approvalOrigin(display);
  if (origin) fact('授权站点',origin);
  if(display.arguments?.source_workspace_id && display.arguments?.source_session_id) {
    fact('来源工作区',display.arguments.source_workspace_id);
    fact('来源会话',display.arguments.source_session_id);
    fact('接收工作区',state.workspaceId);
    fact('接收会话',state.session?.title ? state.session.title+' · '+state.session.id : state.session?.id);
  }
  if(typeof display.description==='string') fact('用途',display.description);
  if(display.escalation && typeof display.escalation==='object') {
    if(hostOnce){
      const target=display.tool_source?.location==='remote'?'SSH 宿主机':'本机';
      const {host_uid,timeout_ms}=display.escalation;
      body.append(el(document,'strong','approval-facts is-error','仅本次在'+target+'的沙箱外执行'));
      fact('执行账号','UID '+host_uid+' · 限时 '+(timeout_ms/1000)+' 秒');
      body.append(el(document,'p','approval-facts','命令及其子进程可使用该账号的文件和网络权限，产生的更改会保留。'));
    }else{
      const scopeLabel=display.escalation.scope==='host'
        ?'单次宿主机提权（保留敏感目录与受保护路径屏蔽，无工作区路径隔离）'
        :(display.escalation.scope==='network'
          ?'使用工作区主机网络，保留文件沙箱和敏感目录屏蔽'
          :String(display.escalation.scope??''));
      if(scopeLabel) body.append(el(document,'strong','approval-facts is-warn','提权范围：'+scopeLabel));
    }
    if(display.escalation.scope==='network'&&a.can_remember_session===true&&state.capabilities.has('approval.session_grant')){
      fact('会话授权','本会话中，领队和成员明确申请联网的沙箱命令及后台作业可访问任意网络地址。');
    }
    if(typeof display.escalation.justification==='string' && display.escalation.justification) {
      fact('模型申请理由（仅供参考）',display.escalation.justification);
    }
  }
  if(typeof display.decision_note==='string') fact('审批备注',display.decision_note);
  if(display.ssh) {
    fact('SSH 主机',JSON.stringify(display.ssh.host));
    fact('SSH 端口',display.ssh.port);
    fact('SSH 账户',JSON.stringify(display.ssh.user));
    fact('SSH 连接',JSON.stringify(display.ssh.id));
  }
  if(display.root) {
    fact('附加根目录',JSON.stringify(display.root.path));
    fact('根目录编号',display.root.id);
  }
  // The server caps the cumulative encoded DTO. Do not truncate command bytes
  // here: the operator must see precisely what Allow would authorize.
  for (const command of Array.isArray(display.commands)?display.commands:[]) {
    if(typeof command.id==='string'&&command.id)fact('脚本',command.id);
    if(command.continue_on_error===true)fact('非零退出','继续执行后续脚本');
    const boundary=command.execution_boundary, boundaryLabel=executionBoundaryLabels.get(boundary);
    const host=boundary==='host_no_os_sandbox';
    const maskedHost=boundary==='bubblewrap_masked_host';
    const argvCommand=typeof command.executor==='string'&&Array.isArray(command.argv);
    if(host) {
      if(!hostOnce)body.append(el(document,'strong','approval-facts is-error','执行边界：未隔离的宿主机执行'));
    } else if(maskedHost||boundary==='bubblewrap_project_files'||boundary==='bubblewrap_project_files_and_git') {
      body.append(el(document,'strong','approval-facts is-warn','执行边界：'+boundaryLabel));
    } else if(argvCommand||boundary!=null) {
      fact('执行边界',boundaryLabel??'未知（无法确认隔离或挂载范围）');
    }
    if(command.network_access===true && !host && !maskedHost && !display.escalation) {
      body.append(el(document,'strong','approval-facts is-warn','网络访问：已申请联网，仍受工作区文件沙箱约束'));
    }
    if (typeof command.command==='string') {
      body.append(approvalCommand(document,command.command,history));
    } else if (argvCommand) {
      body.append(approvalCommand(document,command.argv,history));
      fact('执行器',JSON.stringify(command.executor));
      // Only runtime-only reports a sandbox cwd; the other known values use a host path.
      const cwdScope=boundary==='bubblewrap_runtime_only'?'，沙箱内':(host||boundaryLabel?'，宿主路径':'');
      fact('工作目录（cwd'+cwdScope+'）',JSON.stringify(command.cwd));
      if(command.env_overrides)fact('环境','包含显式覆盖（值不显示）');
    }
  }
  if(display.execution_boundary==='host_plugin_no_os_sandbox') {
    body.append(el(document,'strong','approval-facts is-error','执行边界：宿主机插件执行（无操作系统隔离）'));
  }
  if(display.external_tool && typeof display.external_tool==='object') {
    const ext=display.external_tool;
    const kindLabel=ext.kind==='mcp'?'MCP 工具':'插件工具';
    const target=[ext.source_id,ext.tool_name].filter(v=>typeof v==='string'&&v).join(' · ');
    if(target)fact(kindLabel,clipped(target,160));
    fact('声明性质',ext.read_only===true?'只读':'写入 / 外部副作用');
    if(display.arguments && typeof display.arguments==='object') {
      body.append(el(document,'pre','approval-command',JSON.stringify(display.arguments,null,2)));
    }
    return;
  }
  for(const [key,label] of [['path','路径'],['source','源路径'],['document_id','文档编号'],['pattern','模式'],['url','网址'],['glob','匹配模式'],['query','查询'],['queries','查询'],['provider','提供者']]) {
    const value=display.arguments?.[key];
    if(value==null)continue;
    if(key==='url'&&typeof value==='string'&&value.split('#',1)[0].includes('?')) {
      fact('隐私提示','网址的查询参数可能包含敏感信息，请勿转发。');
    }
    fact(label,JSON.stringify(value));
  }
}
export function approvalDeadline(a) {
  const request = requestOf(a);
  const value = request.deadline_utc ?? a?.deadline_utc ?? request.deadline;
  return typeof value === 'string' && value ? value : null;
}
function approvalCreatedAt(a) { return a?.created_at ?? requestOf(a).created_at; }
// Preserve the Core timestamp's sub-millisecond precision when merging the two feeds.
function historyTime(value) {
  const ms=typeof value==='string'?Date.parse(value):NaN;
  if(!Number.isFinite(ms))return {ms:-Infinity, sub:''};
  const sub=/\.\d{3}(\d+)/.exec(value)?.[1]?.replace(/0+$/, '')??'';
  return {ms,sub};
}
export function approvalTimeoutText(a) {
  const request = requestOf(a);
  const value = request.timeout_seconds ?? request.timeout;
  if (typeof value === 'number' && Number.isFinite(value) && value >= 0) return Math.round(value) + ' 秒';
  return null;
}
export function remainingText(deadline, now = Date.now()) {
  if (!deadline) return '剩余时间不可得';
  const deadlineMs = Date.parse(deadline);
  if (!Number.isFinite(deadlineMs)) return '剩余时间不可得';
  if (deadlineMs <= now) return '已超时/等待调度';
  let seconds = Math.ceil((deadlineMs - now) / 1000);
  const days = Math.floor(seconds / 86400); seconds -= days * 86400;
  const hours = Math.floor(seconds / 3600); seconds -= hours * 3600;
  const minutes = Math.floor(seconds / 60); seconds -= minutes * 60;
  const parts = [];
  if (days) parts.push(days + ' 天');
  if (hours) parts.push(hours + ' 小时');
  if (minutes) parts.push(minutes + ' 分');
  if(!days&&!hours)parts.push(seconds + ' 秒');
  return '剩余 ' + parts.slice(0,2).join(' ');
}
function approvalStatus(a) {
  const value = a?.status;
  return typeof value === 'string' && value ? value : 'unknown';
}
const riskLabels = new Map(Object.entries({allow:'直接允许',ask:'需审批',manual:'仅人工'}));
const sourceLabels = new Map(Object.entries({policy:'规则判定',ai:'自动判定',human:'人工审批'}));
const approvalSource = row => sourceLabels.get(row?.source) ?? '来源未知';
const statusLabels = new Map(Object.entries({pending:'待处理',approved:'已允许',allowed:'已允许',denied:'已拒绝',expired:'已过期',cancelled:'已取消'}));
const reasonLabels = new Map(Object.entries({
  command_without_os_sandbox:'命令没有操作系统隔离',
  command_escalated_network:'命令申请联网（保留工作区文件沙箱与敏感目录屏蔽）',
  command_escalated_host_once:'申请单次沙箱外执行',
  command_escalated_host:'命令申请单次宿主机提权（保留敏感目录与受保护路径屏蔽）',
  os_sandboxed_working_directory_command:'仅挂载所选工作目录，不能访问父仓库',
  workspace_sandbox_git_metadata_requires_approval:'项目包含 Git 元数据',
  workspace_project_files:'读写项目敏感文件',
  workspace_project_files_and_git:'读写项目敏感文件和 Git 子仓库',
  workspace_sandbox_sensitive_workspace_path:'项目包含敏感路径',
  workspace_sandbox_protected_workspace_overlap:'私有数据目录或其他受保护路径位于项目内',
  workspace_sandbox_scope_unsupported:'项目范围未通过隔离检查',
  workspace_sandbox_unavailable:'系统隔离不可用',
  workspace_sandbox_scan_timeout:'隔离范围检查超时',
  os_sandboxed_workspace_command:'已隔离的工作区命令',
  external_web_request:'访问外部网页',
  external_search_query:'发起外部联网搜索',
  plugin_read_only:'只读插件工具',
  plugin_write_requires_approval:'插件写入操作需审批',
  plugin_without_os_sandbox:'插件运行在宿主机，无操作系统隔离',
  read_only_plugin_write_requires_approval:'只读模式下插件写入需审批',
  external_mcp_tool:'外部 MCP 工具',
  mcp_read_only:'只读 MCP 工具',
  mcp_write_requires_approval:'MCP 写入或未标注只读，需人工审批',
  mcp_without_os_sandbox:'外部 MCP 服务不在沙箱内执行',
}));
function namedRiskReasons(values){
  return Array.isArray(values)?values.map(value=>reasonLabels.get(value)).filter(Boolean).join('、'):'';
}
const fallbackLabels = new Map(Object.entries({
  core_manual_policy: '核心策略要求人工审批',
  core_policy_not_ask: '核心策略要求人工审批',
  format_failure_escalation: '连续格式异常，已切换为人工审批',
  cross_workspace_policy: '跨工作区操作要求人工审批',
  human_approval_required: '需要人工审批',
  ai_approval_disabled: '需要人工审批',
  session_permission_policy: '当前会话权限模式要求人工审批',
  plugin_write_policy: '外部插件写入要求人工审批',
  mcp_approval_policy: '外部 MCP 工具要求人工审批',
  mcp_readonly_policy: '只读 MCP 工具按策略自动放行',
  session_remembered_approval: '本会话已记住允许',
  approval_snapshot_unavailable: '无法准备审批信息',
  approval_request_failed_or_admission_refused: '审批请求失败或未获准发起',
  auto_approval_tool_calls_forbidden: '审批结果包含不允许的工具调用',
  invalid_approval_output: '审批结果格式无效',
  approval_high_risk: '操作风险较高',
  approval_uncertain: '无法确定操作风险',
  owner_generation_ended: '本轮运行已结束',
}));
const outcomeLabels = new Map(Object.entries({
  allowed: '已允许', denied: '已拒绝', format_rejected: '格式异常，已拒绝',
  human_fallback: '转人工审批',
}));
function outcomeLabel(outcome) {
  if (outcome === 'not_attempted') return '';
  return outcomeLabels.get(outcome) ?? '状态未知';
}
function approvalReason(a) {
  const fallback = typeof a?.fallback_reason === 'string' ? a.fallback_reason : '';
  const reason = typeof a?.reason === 'string' ? a.reason.trim() : '';
  const label = fallbackLabels.get(fallback) ?? fallback;
  return clipped([label, reason !== fallback ? reason : ''].filter(Boolean).join(' · '), 220);
}
function deadlineNode(document, a) {
  const deadline = approvalDeadline(a);
  if (!deadline) return null;
  const node = el(document, 'span', 'approval-remaining');
  node.dataset.deadlineUtc = deadline;
  node.textContent = remainingText(deadline);
  return node;
}
function updateCountdowns() {
  if (typeof document?.querySelectorAll !== 'function') return;
  for (const node of document.querySelectorAll('.approval-remaining')) {
    node.textContent = remainingText(node.dataset?.deadlineUtc);
  }
}

export function createReviewsView(state,{decide,inspectApproval,loadApprovalHistory,onApprovalReadError}) {
  let timer=null,approvalEpoch=null,statusScope=null,shownCheck=null;
  const seenTerminalChecks=new WeakSet();
  let approvalRows=new Map(), evaluationRows=new Map(), emptyHistory=null;
  let historyRows=[],nextBefore=null,historyReady=false,historyBusy=false,historyError=false,historyRequest=0;
  let previousPending=null,pager=null,historyAbort=null,announcedPending=null,autoInspected=null;
  const historyPanel=$('approvals-panel'), inspector=$('inspector');
  const historyVisible=()=>!!historyPanel?.open&&!inspector?.hidden&&historyPanel.dataset.tabActive!=='false';
  if(historyPanel)historyPanel.ontoggle=()=>render();
  const observer=typeof globalThis.MutationObserver==='function'?new globalThis.MutationObserver(render):null;
  if(historyPanel)observer?.observe(historyPanel,{attributes:true,attributeFilter:['data-tab-active']});
  if(inspector)observer?.observe(inspector,{attributes:true,attributeFilter:['hidden']});
  const scope=()=>JSON.stringify([state.epoch,state.session?.id,state.workspaceId,state.connectionEpoch,state.authenticated]);
  function unauthorized(error,key){
    if(error?.status!==401||!onApprovalReadError)return false;
    if(key===scope()&&state.authenticated)onApprovalReadError(error);
    return true;
  }
  // Focus the first decision the operator can actually activate. A disabled
  // Allow must not be chosen as the focus target: focus() on a disabled button
  // is a no-op and leaves keyboard users in BODY. Fall back to the dock itself
  // so there is always a visible keyboard landmark (PA-RA-1).
  function focusApprovalControl(id,control='decision'){
    const row=approvalRows.get('pending:'+id),buttons=buttonsOf(row?.node);
    const candidate=control==='reason'?row?.node.querySelector('textarea'):
      control==='inspection'?buttons.find(button=>!button.dataset.decision):
      control==='summary'?row?.node.querySelector('summary'):
      buttons.find(button=>button.dataset.decision&&!button.disabled&&(control==='decision'||button.dataset.decision===control));
    const target=candidate&&!candidate.disabled?candidate:$('pending-approval-dock');
    if(target&&typeof target.focus==='function')target.focus();
    return target??null;
  }
  function announcePending(id,approval,count){
    if(announcedPending===id)return;
    announcedPending=id;
    status('approvals-status','收到待审批操作，有 '+count+' 条待审批：'+approvalTitle(approval)+'。请选择允许或拒绝。');
  }
  function addInspection(body,li,id,{active=false,evaluation=false,collapse=null,header=null}={}){
    const note=el(document,'p',active?'approval-note':'approval-facts');
    const setNote=text=>{note.textContent=text;note.hidden=!text;};
    setNote(active?'查看完整操作后才能允许；仍可直接拒绝。':'');
    if(active)body.append(note);
    if(typeof inspectApproval!=='function'||!state.capabilities.has('approval.inspect'))return null;
    const details=el(document,'div','approval-operation');
    const inspect=active?el(document,'button','approval-toggle','查看本条审批详情'):null;
    if(active)header.append(inspect);
    else body.append(note);
    body.append(details);
    let controller=null;
    function failed(message){
      setNote(message);
      if(active){inspect.disabled=false;return;}
      const retry=el(document,'button','','重试');
      retry.onclick=loadDetails;
      details.replaceChildren(retry);
    }
    function toggle(){
      details.hidden=!details.hidden;
      inspect.textContent=details.hidden?'展开操作详情':'收起操作详情';
    }
    function present(result){
      appendApprovalOperation(document,details,result,state,!active);
      // A manual inspection can finish before the queue summary arrives.
      if(active && result.display.member_id){
        header.querySelector('.approval-title').textContent=approvalTitle({request:result.display});
      }
      setNote(active&&result.can_allow!==true?'审批状态可能已变化；详情仅供查看，允许保持禁用。':'');
      if(active&&result.can_allow===true){
        li.dataset.inspected='true';
        const scope=result.display.escalation?.scope;
        if(scope==='network')li.dataset.networkGrant='true';
        if(scope==='network'||scope==='host_once'){
          const once=buttonsOf(li).find(button=>button.dataset?.decision==='allow');
          if(once){
            once.textContent=scope==='network'?'仅允许本次':'仅本次在宿主执行';
            once.setAttribute('aria-label',once.textContent);
          }
        }
        const origin = approvalOrigin(result.display);
        if(origin)li.dataset.approvalOrigin=origin;
        const boundaries=new Set(result.display.commands?.map(command=>command.execution_boundary));
        const both=boundaries.has('bubblewrap_project_files_and_git');
        const git=both||boundaries.has('bubblewrap_workspace_repositories')||boundaries.has('bubblewrap_bash_workspace_repositories');
        const files=both||boundaries.has('bubblewrap_project_files');
        if(git||files)li.dataset.workspaceGrant=files?(git?'项目敏感文件和子仓库':'项目敏感文件'):'子仓库';
        if(scope!=='host_once' && result.can_remember_session===true && (origin || result.display.origin_grant==null))li.dataset.canRememberSession='true';
        else delete li.dataset.canRememberSession;
      }
      if(active&&!isEditableFocus(currentFocus()))$('pending-approval-dock').scrollTop=0;
      if(active){inspect.textContent=details.hidden?'展开操作详情':'收起操作详情';inspect.disabled=false;inspect.onclick=toggle;}
    }
    function clear(){
      controller?.abort();controller=null;
      details.replaceChildren();details.hidden=false;
      if(!active){
        setNote('');
        if(collapse.open)collapse.open=false;
        return;
      }
      inspect.textContent='查看本条审批详情';inspect.disabled=false;inspect.onclick=loadDetails;
      delete li.dataset.inspected;
      delete li.dataset.workspaceGrant;
      delete li.dataset.networkGrant;
      const once=buttonsOf(li).find(button=>button.dataset?.decision==='allow');
      if(once){
        once.textContent='允许';
        once.setAttribute('aria-label','允许当前待审批操作');
      }
      delete li.dataset.canRememberSession;
      delete li.dataset.approvalOrigin;
      setNote('查看完整操作后才能允许；仍可直接拒绝。');
    }
    if(collapse)collapse.ontoggle=()=>collapse.open?loadDetails():clear();
    async function loadDetails({auto=false}={}){
      if(active)autoInspected=id;
      else if(!collapse.open||!historyVisible()||!li.parentNode)return;
      controller?.abort();
      const own=new AbortController(), key=scope(), session=state.session?.id;
      controller=own;
      if(active)inspect.disabled=true;
      else{details.replaceChildren();setNote('正在加载详情…');}
      const live=()=>controller===own&&scope()===key&&li.parentNode&&(active||(collapse.open&&historyVisible()));
      try{
        const result=await inspectApproval(id,{signal:own.signal,evaluation});
        if(!live())return;
        if(!result||result.session_id!==session||result[evaluation?'evaluation_id':'approval_id']!==id){
          return failed('未收到匹配的审批详情，可以重试。');
        }
        // An automatic load must not publish a snapshot the Core would not
        // allow: another client may have just decided this operation, and the
        // response then carries its history. Keep it for an explicit request
        // only and leave Allow disabled.
        if(!result.display)return failed(active?'关键操作或目标不可验证，无法允许。':'这条记录没有可用的操作详情。');
        if(auto&&result.can_allow!==true)return failed('审批状态可能已变化；允许保持禁用。可手动查看本条详情。');
        details.hidden=false;
        present(result);
        if(active)render();
      }catch(error){
        if(!unauthorized(error,key)&&live())failed(active?'无法加载详情，可以重试或拒绝。':'无法加载审批详情。');
      }
    }
    if(active){
      inspect.onclick=loadDetails;
      clear.load=()=>loadDetails({auto:true});
    }
    return clear;
  }
  function invalidateHistory(){
    historyAbort?.abort();historyAbort=null;historyRequest++;historyRows=[];nextBefore=null;historyReady=false;historyBusy=false;historyError=false;
  }
  async function loadHistory(before){
    if(!loadApprovalHistory||historyBusy)return;
    const request=++historyRequest, key=scope(), session=state.session?.id;
    const controller=new AbortController();historyAbort=controller;
    historyBusy=true;historyError=false;render();
    try{
      const response=await loadApprovalHistory(before,{signal:controller.signal});
      if(request!==historyRequest||key!==scope()||!historyVisible())return;
      if(response?.session_id!==session)throw new Error('approval history scope mismatch');
      historyRows=Array.isArray(response?.approvals)?response.approvals:[];
      nextBefore=response?.next_before??null;
      historyReady=true;
    }catch(error){if(request===historyRequest)historyError=true;unauthorized(error,key);}
    finally{if(request===historyRequest){historyAbort=null;historyBusy=false;if(key===scope())render();}}
  }
  function syncTimer(active){
    if(typeof window==='undefined')return;
    if(active){
      if(timer===null&&typeof window.setInterval==='function')timer=window.setInterval(updateCountdowns,1000);
    }else if(timer!==null){
      window.clearInterval?.(timer);timer=null;
    }
  }
  function render(){
    updateCountdowns();
    const d=state.data,pending=pendingApprovalId(state);
    const e=eligibility(state);
    const checks=approvalChecks(state);
    const pendingCheck=checks?.get(pending);
    const check=pendingCheck??(checks&&[...checks.values()].at(-1));
    const canDecide=state.capabilities.has('approval.decide')&&e.active&&e.settled&&!state.busy.has('action')&&!(pendingCheck&&pendingCheck.result!=='pending');
    const evaluations=d?.approval_state?.evaluations??[];
    const count=pending?String(d.pending_approval_count||1):'0';
    $('approvals-count').hidden=!pending;
    $('approvals-count').textContent=pending?'待审批 '+count:'';
    const attention=$('attention-count');
    attention.textContent=count;attention.hidden=!pending;
    const realPending=pending?state.approvals.find(a=>a.id===pending&&a.status==='pending')??null:null;
    const activeApproval=realPending??(pending?{id:pending,status:'pending'}:null);
    syncTimer(!!(activeApproval&&approvalDeadline(activeApproval)));
    const newPendingApproval=!!activeApproval&&previousPending!==pending;
    $('pending-approval-dock').hidden=!activeApproval;
    $('handle-approval').hidden=!activeApproval;
    $('inspector-toggle').setAttribute('aria-label',pending?'会话工具，待审批 '+count:'会话工具');
    $('inspector-toggle').title=pending?'会话工具，待审批 '+count:'会话工具';
    const approvalsList=$('approvals-list'),pendingList=$('pending-approval-list');
    const key=scope(), sameApprovalEpoch=approvalEpoch===key;
    approvalEpoch=key;
    // Connection epochs invalidate approval authority and cached details, but
    // they are not a new approval decision. Keep the user-facing status bound
    // to the session/workspace lifetime so a reconnect cannot replay an old
    // "已核对" result into the live region.
    const statusKey=JSON.stringify([state.epoch,state.workbench,state.session?.id,state.workspaceId,state.authenticated]);
    const sameStatusScope=statusScope===statusKey;
    statusScope=statusKey;
    const clearedPending=!!previousPending&&!pending;
    if(!sameApprovalEpoch||(previousPending&&previousPending!==pending))invalidateHistory();
    previousPending=pending;
    const paged=state.capabilities.has('approval.window')&&typeof loadApprovalHistory==='function';
    const showHistory=historyVisible();
    if(!showHistory&&historyBusy)invalidateHistory();
    if(paged&&showHistory&&!historyReady&&!historyBusy&&!historyError&&state.session?.id&&state.authenticated) {
      queueMicrotask(()=>{if(scope()===key&&!historyReady&&!historyBusy&&!historyError&&historyVisible())void loadHistory();});
    }
    if(!showHistory){
      for(const row of approvalRows.values())if(!row.active)row.clear?.();
      for(const row of evaluationRows.values())row.clear?.();
    }
    pager?.remove();pager=null;
    // Do not erase an open approval's announcement on a reconnect, and only
    // clear when the selected session/workspace lifetime actually changes.
    if(!sameStatusScope){
      shownCheck=null;
      if(!activeApproval){status('approvals-status','');announcedPending=null;}
    }else if(clearedPending&&check?.result==='pending'){
      status('approvals-status','');
    }
    if(check!==shownCheck){
      shownCheck=check;
      if(check?.result==='pending'){
        if(check.id===pending)status('approvals-status','已核对：审批仍待处理。请确认后再提交。','is-error');
      }else if(check?.result){
        if(!check.direct&&!seenTerminalChecks.has(check)){
          seenTerminalChecks.add(check);
          status('approvals-status','已核对：审批不再待处理。请查看审批历史确认结果。','is-ok');
        }
      }else if(check?.inFlight)status('approvals-status','审批提交仍在进行；收到响应后将核对审批记录。');
      else if(check)status('approvals-status','审批提交未确认。正在核对审批记录。','is-error');
    }
    const nextApprovals=new Map();
    // Track whether this render detaches the node that currently owns focus, so
    // a routine re-render can restore focus instead of dropping it to BODY.
    const focusBefore=currentFocus();
    let lostFocus=null;
    const terminal=paged?historyRows:state.approvals.filter(a=>a.status!=='pending');
    for(const a of [...(activeApproval?[activeApproval]:[]),...terminal]){
      const active=a===activeApproval;
      // The dock belongs to the pending ID, independent of history display order.
      const key=(active?'pending:':'history:')+a.id, signature=JSON.stringify(a);
      const old=sameApprovalEpoch?approvalRows.get(key):null;
      if(old&&(active||old.signature===signature)&&old.node.parentNode===(active?pendingList:approvalsList)){
        // Keep the controls, not the authority of a superseded inspection.
        // A fallback becoming real may hydrate; the reverse transition revokes details.
        if(active){
          if((old.confirmed&&!realPending)||old.mutation!==state.approvalMutation)old.clear?.();
          old.confirmed=!!realPending;old.mutation=state.approvalMutation;
        }
        if(old.signature!==signature){old.updateSummary(a);old.signature=signature;}
        nextApprovals.set(key,old);continue;
      }
      const li=el(document,'li','approval-item');
      const raw=el(document,'details','approval-raw');
      raw.dataset.approvalKey=key;
      if(old?.node.querySelector('details')?.open)raw.open=true;
      const summary=el(document,'summary');raw.append(summary);
      const body=active?li:raw;
      let heading=null,badges=null,head=null;
      if(active){
        head=el(document,'div','approval-head');
        const headMain=el(document,'div','approval-head-main');
        heading=el(document,'strong','approval-title');
        badges=el(document,'span','approval-badges');
        headMain.append(heading,badges);
        head.append(headMain);
        li.append(head);
      }
      const clear=addInspection(body,li,a.id,{active,collapse:active?null:raw,header:head});
      const facts=el(document,'p','approval-facts'),reasonFacts=el(document,'p','approval-facts');
      if(active)raw.append(facts,reasonFacts);
      else body.append(facts,reasonFacts);
      if(active){
        const actions=el(document,'div','approval-actions');const reason=el(document,'textarea');reason.dataset.id=a.id;reason.rows=1;reason.placeholder='可选备注…';reason.value=old?.node.querySelector('textarea')?.value??'';reason.setAttribute('aria-label','审批原因');reason.maxLength=4000;
        actions.append(reason);
        function decision(label,allowed) {
          const button=el(document,'button',allowed?'primary':'danger',label);
          button.dataset.decision=allowed?'allow':'deny';
          button.setAttribute('aria-label',allowed?'允许当前待审批操作':'拒绝当前待审批操作');
          button.onclick=()=>{
            if(button.disabled)return;
            decide(a.id,allowed,reason.value);
          };
          actions.append(button);
        }
        decision('允许',true);
        decision('拒绝',false);
        li.append(actions);
      }
      const times=el(document,'p','approval-times');
      function updateSummary(value){
        const title=approvalTitle(value),risk=riskLabels.get(approvalRisk(value))??'不可得',source=approvalSource(value),stateLabel=statusLabels.get(approvalStatus(value))??'状态不明';
        if(heading)heading.textContent=title;
        summary.textContent=active?'审批信息':title+' · '+source+' · '+stateLabel;
        const request=requestOf(value),plan=planOf(value),toolSourceText=formatToolSource(request.tool_source??plan.tool_source);
        const riskReasons=Array.isArray(request.risk_reasons)?request.risk_reasons:Array.isArray(plan.risk_reasons)?plan.risk_reasons:[];
        if(badges){
          badges.replaceChildren();
          if(toolSourceText)badges.append(el(document,'span','approval-chip',toolSourceText));
          if(riskReasons.includes('command_escalated_host_once')){
            badges.append(el(document,'span','approval-chip is-warn','单次沙箱外执行'));
          } else if(riskReasons.includes('command_without_os_sandbox')||riskReasons.includes('plugin_without_os_sandbox')||riskReasons.includes('mcp_without_os_sandbox')){
            badges.append(el(document,'span','approval-chip is-warn','无沙箱'));
          }
          if(riskReasons.includes('command_escalated_host')){
            badges.append(el(document,'span','approval-chip is-warn','单次宿主机提权'));
          } else if(riskReasons.includes('command_escalated_network')){
            badges.append(el(document,'span','approval-chip is-warn','沙箱联网'));
          }
          const remaining=deadlineNode(document,value);
          if(remaining)badges.append(remaining);
        }
        facts.textContent='风险：'+risk+' · 来源：'+source+' · 状态：'+stateLabel+' · 工具：'+approvalTool(value)+(toolSourceText?' · 工具来源：'+toolSourceText:'');
        const reason=namedRiskReasons(riskReasons);
        const hasBaseReason=!!(request.fallback_reason||request.reason);
        reasonFacts.hidden=!(hasBaseReason||reason);
        reasonFacts.textContent=reasonFacts.hidden?'':(hasBaseReason?'原因：'+approvalReason(request)+(reason?'（'+reason+'）':''):'原因：'+reason);
        const deadline=approvalDeadline(value),timeout=approvalTimeoutText(value);
        times.replaceChildren((formatTimeRange(approvalCreatedAt(value),deadline)??'—')+(timeout?' · 超时 '+timeout:''));
      }
      updateSummary(a);
      raw.append(el(document,'p','approval-meta','approval_id '+String(a.id??'—')),times);
      li.append(raw);
      nextApprovals.set(key,{node:li,signature,active,confirmed:active&&!!realPending,mutation:state.approvalMutation,clear,updateSummary,time:historyTime(approvalCreatedAt(a))});
      if(active)pendingList.append(li);
    }
    for(const [key,row] of approvalRows)if(nextApprovals.get(key)!==row){
      // Scope changes replace controls. Restore their identity, never turn a
      // focused Deny or details toggle into Allow as a side effect of refresh.
      if(row.active&&focusBefore&&row.node.contains(focusBefore)){
        const tag=String(focusBefore.tagName??'').toUpperCase();
        lostFocus=tag==='TEXTAREA'?'reason':focusBefore.dataset?.decision??(tag==='BUTTON'?'inspection':tag==='SUMMARY'?'summary':'dock');
      }
      row.clear?.();row.node.remove();
    }
    approvalRows=nextApprovals;
    // Inspect each real pending record once. An earlier manual fallback load
    // also counts; scope changes clear its row without silently reloading it.
    const activeRow=activeApproval?approvalRows.get('pending:'+pending):null;
    if(realPending&&autoInspected!==pending&&typeof activeRow?.clear?.load==='function'){
      autoInspected=pending;activeRow.clear.load();
    }
    for(const row of approvalRows.values())if(row.active){
      const actions=row.node.querySelector('.approval-actions');
      const submittingRemember=pendingCheck?.inFlight===true&&pendingCheck.approved===true&&pendingCheck.rememberSession===true;
      const allowRemember=submittingRemember||(row.node.dataset.inspected==='true'&&row.node.dataset.canRememberSession==='true'&&state.capabilities.has('approval.session_grant'));
      const actionButtons=buttonsOf(actions);
      let rememberBtn=actionButtons.find(b=>b.dataset?.decision==='allow_session')??null;
      if(actions&&allowRemember&&!rememberBtn){
        const denyBtn=actionButtons.find(b=>b.dataset?.decision==='deny')??null;
        const reasonInput=actions.querySelector('textarea');
        const origin=row.node.dataset.approvalOrigin;
        const grant=row.node.dataset.workspaceGrant,network=row.node.dataset.networkGrant==='true';
        rememberBtn=el(document,'button','secondary',network?'本会话允许联网':grant?'本会话允许读写'+grant:origin?'本次会话允许该站点':'本会话允许');
        rememberBtn.dataset.decision='allow_session';
        rememberBtn.setAttribute('aria-label',network?'本会话允许明确申请联网的沙箱命令和后台作业访问网络':grant?'本会话允许隔离命令和后台作业读写工作区内的'+grant:origin?'本次会话允许该站点 '+origin:'允许并在本会话记住该工具');
        rememberBtn.onclick=()=>{
          if(rememberBtn.disabled)return;
          decide(pending,true,reasonInput?.value??'',{rememberSession:true});
        };
        actions.insertBefore(rememberBtn,denyBtn??null);
      }else if(!allowRemember&&rememberBtn){
        if(rememberBtn===focusBefore)lostFocus='allow_session';
        rememberBtn.remove();
      }
      for(const button of row.node.querySelectorAll('button')){
        if(button.dataset.decision){
          const isAllow=button.dataset.decision==='allow'||button.dataset.decision==='allow_session';
          button.disabled=!canDecide||(isAllow&&row.node.dataset.inspected!=='true');
          // Disabling a focused decision drops browser focus; never redirect it to its opposite.
          if(button===focusBefore&&button.disabled)focusApprovalControl(pending,button.dataset.decision);
          const submitting=pendingCheck?.inFlight===true&&(button.dataset.decision==='deny'
            ?pendingCheck.approved===false
            :pendingCheck.approved===true&&(button.dataset.decision==='allow_session'?pendingCheck.rememberSession===true:!pendingCheck.rememberSession));
          button.dataset.submitting=String(submitting);
        }
      }
    }
    if(activeApproval){
      // Announce once per pending ID; a later connection epoch or card refresh
      // must not clear the polite announcement while the approval stays open.
      if(newPendingApproval)announcePending(pending,activeApproval,count);
      const focus=currentFocus();
      if(newPendingApproval){
        // Move focus to the first usable decision control, unless the operator
        // is typing somewhere else. A disabled Allow is skipped for Deny and
        // the dock is the fallback focus target.
        if(!isEditableFocus(focus))focusApprovalControl(pending);
      } else if(lostFocus&&!isEditableFocus(focus)){
        focusApprovalControl(pending,lostFocus);
      }
    }
    // Evaluation events share the visible history list, but own only their own rows.
    const nextEvaluations=new Map();
    for(const evaluation of evaluations){
      const key=evaluation.event_id, signature=JSON.stringify(evaluation);
      const old=sameApprovalEpoch?evaluationRows.get(key):null;
      if(old?.signature===signature&&old.node.parentNode===approvalsList){nextEvaluations.set(key,old);continue;}
      const li=el(document,'li','approval-item');
      const raw=el(document,'details','approval-raw');
      raw.dataset.approvalKey='evaluation:'+evaluation.event_id;
      if(old?.node.querySelector('details')?.open) raw.open=true;
      const label=outcomeLabel(evaluation.outcome);
      const evalSource=formatToolSource(evaluation.tool_source);
      const grantLabel=evaluation.grant_scope==='session'?'本会话记住允许':'';
      raw.append(el(document,'summary','',[approvalTitle(evaluation),evalSource,approvalSource(evaluation),label,grantLabel,approvalReason(evaluation)].filter(Boolean).join(' · ')));
      const reasons=namedRiskReasons(evaluation.risk_reasons);
      if(reasons) raw.append(el(document,'p','approval-facts','风险原因：'+clipped(reasons,220)));

      const clear=addInspection(raw,li,evaluation.event_id,{evaluation:true,collapse:raw});
      li.append(raw);nextEvaluations.set(key,{node:li,signature,clear,time:historyTime(evaluation.created_at)});
    }
    for(const [key,row] of evaluationRows)if(nextEvaluations.get(key)!==row){row.clear?.();row.node.remove();}
    evaluationRows=nextEvaluations;
    // At equal times retain each feed's authoritative order, approvals before evaluations.
    const history=[...[...approvalRows.values()].filter(row=>!row.active),...evaluationRows.values()];
    history.sort((a,b)=>b.time.ms-a.time.ms||(a.time.sub<b.time.sub?1:a.time.sub>b.time.sub?-1:0));
    if(history.length&&emptyHistory){emptyHistory.remove();emptyHistory=null;}
    let next=null;
    for(const {node} of history.reverse()){
      if(node.parentNode!==approvalsList||node.nextElementSibling!==next)approvalsList.insertBefore(node,next);
      next=node;
    }
    if(!approvalsList.children.length){
      emptyHistory=el(document,'li','empty','暂无审批记录');
      approvalsList.append(emptyHistory);
    }
    if(paged&&(historyBusy||historyError||nextBefore)){
      pager=el(document,'li','');
      const more=el(document,'button','',historyBusy?'正在加载审批历史…':historyError?'重试加载审批历史':'查看更早的审批');
      more.disabled=historyBusy;
      more.onclick=()=>void loadHistory(nextBefore??undefined);
      pager.append(more);
      approvalsList.append(pager);
    }
  }
  return render;
}
