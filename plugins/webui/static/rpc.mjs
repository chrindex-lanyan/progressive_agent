import {UNKNOWN_WORKSPACE, remoteConnectionErrors} from './workspace-copy.mjs';
import {hasHostCapabilities} from './state.mjs';

export function callGlobalOrScopedRpc(state, rpc, method, params = {}, timeout, domainMethods = [method]) {
  if (hasHostCapabilities(state, domainMethods) && typeof rpc?.host === 'function') {
    return rpc.host('workbench.' + method, params, timeout);
  }
  return rpc.call(method, params, timeout);
}

export function isRevisionConflict(error) {
  // CONFLICT also covers domain validation failures (for example an invalid
  // default 服务商/model). Only a domain-specific revision code proves CAS.
  const code = error?.data?.code;
  return typeof code === 'string' && code.endsWith('_revision_mismatch');
}

export class RpcError extends Error {
  constructor(message,status=0,code=null,data=null) { super(message); this.status=status; this.code=code; this.data=data; }
}
const NETWORK_UNREACHABLE='无法连接本地 Core（服务可能未运行或连接已断开）。请点右上角菜单「重新连接」，或重启 Core 后刷新页面重试。';
// A stale "network unreachable" banner is only cleared when the text still
// carries this exact failure copy; operator-facing messages stay untouched.
export function isNetworkUnreachableText(text){return typeof text==='string'&&text.startsWith(NETWORK_UNREACHABLE);}
const TIMEOUT_TEXT='请求超时，请刷新核对结果';
const TRANSIENT_READ_503='HTTP 503：工作台后端暂不可用，读取重试未成功';
const TRANSIENT_OBSERVATION_503='工作台暂繁忙（HTTP 503）';
const TRANSIENT_CODES=new Set(['timeout','network_unreachable','network_error','core_bridge_unavailable','workspace_unavailable']);
// Matches transient connectivity / observation-read failures so recovery can clear
// them without ever clearing write-uncertain 503 errors or operator notices.
export function isTransientError(error){
  if(!error||typeof error!=='object')return false;
  if(error.status===502||error.status===503||error.status===504)return true;
  const code=error.data?.code??error.code;
  return typeof code==='string'&&TRANSIENT_CODES.has(code);
}
export function isTransientBannerText(text){
  if(typeof text!=='string'||!text)return false;
  return isNetworkUnreachableText(text)
    ||text.startsWith(TRANSIENT_READ_503)
    ||text.startsWith(TRANSIENT_OBSERVATION_503)
    ||text.startsWith('工作台或 Core 暂不可用')
    ||text.startsWith('本地 Core 暂不可用')
    ||text.startsWith('当前工作区暂不可用')
    ||text.startsWith(TIMEOUT_TEXT);
}
// Stable Core/user-facing codes. The raw body is kept on RpcError.data for
// diagnostics, but users only see a Chinese action (WDA-004/WEBUI-B-05).
const CODE_MESSAGES=new Map([
  ['no_completed_answer','该会话还没有完整的助手回复。'],
  ['workspace_cleanup_pending','PA 数据未清理完，请关闭占用文件的程序后重试清理。'],
  ...remoteConnectionErrors,
  ['network_unreachable',NETWORK_UNREACHABLE],
  ['network_error',NETWORK_UNREACHABLE],
  ['timeout',TIMEOUT_TEXT],
  ['invalid_cookie','浏览器登录 cookie 已失效或格式异常；请清除本站数据后重新登录。'],
  ['invalid_login_request','登录请求格式不正确；请刷新页面后重新输入登录令牌。'],
  ['authentication_required','登录已失效，请重新登录。'],
  ['origin_rejected','请求被拒绝：来源不被允许。请通过本机 WebUI 地址访问。'],
  ['client_capacity_full','工作台客户端数量已达上限；请关闭其他页面后重试。'],
  ['core_bridge_unavailable','本地 Core 暂不可用；请重启 Core 后点右上角菜单「重新连接」。'],
  ['workspace_not_found',UNKNOWN_WORKSPACE],
  ['workspace_unavailable','当前工作区暂不可用；请刷新工作区状态或重启 Core。'],
  ['outside_allowed_root','该目录不在允许范围内（允许根之外，或与受保护的工作区重叠）；请选择允许根下的目录。'],
  ['team_not_created','当前会话尚未创建团队；请先让模型创建团队，或检查团队设置。'],
  ['image_upload_unavailable','临时图片已不可用，请移除后重新选择原图。'],
  ['live_model_protected','当前运行仍在保护旧模型；请等待本次运行结束后再切换。'],
  ['git_unavailable','工作区所在机器未找到可用的 Git。'],
  ['git_not_repository','请打开以 Git 仓库根目录为工作区的项目。'],
  ['git_failed','Git 操作失败，请检查仓库状态和访问权限。'],
  ['git_read_only','当前工作区不可写。'],
  ['git_index_changed','分支或暂存内容已变化，请重新核对。'],
  ['git_incomplete','无法核对完整暂存范围，请在终端检查 Git 状态。'],
  ['git_nothing_staged','暂无已暂存的文件。'],
  ['git_invalid_message','提交说明不能为空，且不能超过 4096 个 UTF-8 字节。'],
  ['git_manual_required','当前仓库状态需在终端中处理。'],
  ['git_path_overlap','该路径涉及文件和目录互换，请在终端核对相关文件后操作。'],
  ['git_filter_required','文件使用 Git 过滤器，请在终端暂存。'],
  ['git_hooks_required','仓库启用了提交钩子，请在终端提交。'],
  ['git_signing_required','仓库要求提交签名，请在终端提交。'],
  ['git_identity_missing','请先在 Git 中配置 user.name 和 user.email。'],
  ['git_unsupported_encoding','差异包含非 UTF-8 文本，暂不支持此编码。'],
  ['git_invalid_path','此文件已变更或路径不可用，请刷新。'],
  ['git_invalid_group','变更分组无效，请刷新。'],
  ['git_invalid_revision','无效的提交或分支。'],
  ['git_revision_changed','提交或分支已变化，请刷新后重选。'],
  ['git_no_commits','当前分支暂无提交。'],
  ['git_no_merge_base','未找到共同祖先，请检查分支或本地历史是否完整。'],
  ['git_shallow_boundary','浅克隆缺少父提交，无法显示这次差异。'],
  ['git_timeout','Git 操作超时，请刷新核对结果。'],
  ['git_file_too_large','文件过大，无法预览差异。'],
  ['remote_git_unsupported','远程助手暂不支持 Git 变更，请升级助手。'],
  ['workspace_file_conflict','文件已在磁盘被修改；请重读最新版本后再保存。'],
  ['workspace_file_exists','目标文件已存在，未覆盖。'],
  ['workspace_file_protected','该路径受保护（如 .git 目录），禁止写入。'],
  ['workspace_file_too_large','文件超出页内编辑或预览大小上限。'],
  ['workspace_file_symlink_rejected','不允许直接写入或覆盖符号链接。'],
  ['workspace_file_not_utf8','文件为二进制或非有效 UTF-8 文本。'],
  ['desktop_session_unavailable','Core 所在主机没有可用的图形桌面会话，无法用系统默认程序打开文件。'],
  ['system_open_unavailable','无法启动系统默认程序；请确认 Core 所在主机已安装 xdg-open。'],
  ['system_open_failed','系统默认程序未能打开该文件；请检查主机的文件关联设置。'],
  ['invalid_workspace_path','工作区相对路径格式无效。'],
  ['outside_workspace','路径超出当前工作区根目录。'],
  ['not_a_directory','远端路径不存在或不是目录。'],
  ['permission_denied','无权限访问该远端目录。'],
  ['harness_path_protected','该路径属于受保护的 Harness 或凭据目录，已拒绝访问。'],
  ['host_key_untrusted','首次连接该远端主机，请先核对并信任其主机密钥指纹。'],
  ['host_key_mismatch','远端主机密钥指纹与已信任记录不匹配，已阻断连接。'],
  ['ssh_connect_failed','无法连接到远端 SSH 主机，请检查地址、端口与网络连通性。'],
  ['ssh_auth_failed','SSH 认证失败，请检查私钥路径、口令环境变量或密码环境变量。'],
  ['auth_failed','SSH 认证失败，请检查凭据或环境变量配置。'],
  ['helper_missing','远端主机尚未安装 pa-helper，请先确认安装。'],
  ['helper_version_mismatch','远端 pa-helper 版本与当前 Core 不匹配，请确认升级。'],
  ['helper_install_confirmation_required','安装或升级远端 pa-helper 需要明确的操作员确认。'],
  ['helper_install_failed','安装远端 pa-helper 失败，请检查远端权限与磁盘空间。'],
  ['unsupported_target','目标远端主机的操作系统或 CPU 架构暂不受支持。'],
  ['remote_workspace_not_ready','远端工作区尚未就绪，请检查 SSH 连接与 pa-helper 状态。'],
  ['remote_open_external_unsupported','远端工作区不支持使用本地默认程序直接打开文件。'],
  ['unsupported_document_format','该文件格式暂不支持页内结构化预览，请下载或用系统默认程序打开。'],
  ['empty_document','文档为空，无法解析预览内容。'],
  ['document_too_large','文档体积超出 16 MiB 页内预览上限，请下载或用系统默认程序打开。'],
  ['invalid_document','文档格式损坏、受密码保护或无法解析，请下载后用本机应用打开。'],
  ['document_limit_exceeded','文档解压体积或内部条目数超出安全预览上限，请下载后查看。'],
  ['invalid_sheet','所选工作表不存在或已变更，请刷新后重试。'],
  ['remote_exec_unavailable','当前远端工作区未开放命令执行能力（可能缺少 Bubblewrap）。'],
  ['bwrap_required','远端主机缺少可用的 Bubblewrap (bwrap)，命令执行已按安全策略拒绝。'],
  ['terminal_unavailable','当前工作区暂不支持终端，或远端未开放终端能力。'],
  ['shell_closed','终端会话已关闭，请点击“重启”开启新会话。'],
  ['shell_limit_reached','终端并发会话数已达上限，请先关闭已有会话。'],
  ['shell_confirmation_required','无法启动远端终端会话，请刷新后重试。'],
  ['shell_write_failed','终端写入失败，会话可能已断开。'],
  ['remote_effect_unknown','远端操作期间连接中断，无法确认副作用是否已生效，请手动核实。'],
  ['live_model_history','请等当前步骤结束后再切换模型，以保留图片或思考记录。'],
  ['image_input_not_enabled','会话中有图片，所选模型未启用视觉输入。请启用视觉输入或选择支持图片的模型。'],
  ['image_input_total_limit','会话中的图片超过单次请求上限。请新建会话并减少图片。'],
  ['duplicate_tool_call_id','会话中的工具调用 ID 重复，所选模型无法匹配工具结果。请换用兼容模型或新建会话。'],
  ['unresolved_tool_results','会话中有未配对的工具调用和结果，所选模型无法续接。请换用兼容模型或新建会话。'],
  ['provider_plugin_unavailable','所选服务商的插件不可用，请在插件管理中检查其状态。'],
  ['selection_disabled','所选服务商或模型已停用，请启用后再切换。'],
  ['unknown_provider','所选服务商已不在目录中，请重新选择。'],
  ['unknown_model','所选模型已不在该服务商的目录中，请重新选择。'],
  ['provider_plugin_thinking_level','服务商插件不支持所选思考档位，请检查模型设置。'],
]);
const MESSAGE_PATTERNS=[
  [/^existing history is unsupported by this model or thinking configuration/i,'所选模型或思考档位无法续接当前历史。请换用兼容模型或新建会话。'],
  [/^model selection is not supported$/i,'当前服务商或模型配置不可用，请检查模型设置。'],
  [/^selected model has not activated image input$/i,'当前模型未启用图片输入，请切换到已激活视觉能力的模型。'],
  [/^selected model changed before attachment input$/i,'发送图片时模型已切换，请确认当前模型后重新发送。'],
  [/^input must be nonblank, at most 128 KiB, with a nonnil operation_id$/i,'请填写消息正文，最多 128 KiB。'],
  [/^invalid cookie$/i,'浏览器登录 cookie 已失效或格式异常；请清除本站数据后重新登录。'],
  [/^invalid login request$/i,'登录请求格式不正确；请刷新页面后重新输入登录令牌。'],
  [/^authentication required$/i,'登录已失效，请重新登录。'],
  [/^origin rejected$/i,'请求被拒绝：来源不被允许。请通过本机 WebUI 地址访问。'],
  [/^client capacity full$/i,'工作台客户端数量已达上限；请关闭其他页面后重试。'],
  [/^core bridge unavailable$/i,'本地 Core 暂不可用；请重启 Core 后点右上角菜单「重新连接」。'],
  [/^workspace not found$/i,UNKNOWN_WORKSPACE],
  [/^(?:path|file) not found in workspace$/i,'工作区中未找到该文件或目录。'],
  [/^unable to access workspace path$/i,'无法访问该工作区路径。'],
  [/^target path is not a regular file$/i,'该路径不是普通文件。'],
  [/outside allowed roots|outside allowed root|directory is unavailable/i,'该目录不在允许范围内（允许根之外，或与受保护的工作区重叠）；请选择允许根下的目录。'],
  [/^team is not created for this session$/i,'当前会话尚未创建团队；请先让模型创建团队，或检查团队设置。'],
  [/^session is not active$/i,'会话当前不可操作（可能已停止或未激活）；请查看活动面板后重试。'],
  [/^workspace is archived$/i,'当前工作区已归档；请在设置「已归档工作区」中恢复。'],
  [/^workspace archive changed or protected$/i,'归档状态已变化或工作区受保护，请重新加载。'],
  [/^workspace archive verification failed$/i,'无法核对归档数据，请确认工作区未被占用，再重新加载。'],
];
const hasCjk=value=>/[\u3400-\u9fff]/.test(value);
function codesOf(error){
  const values=[error?.data?.code,error?.code,error?.data?.reason];
  return values.filter(value=>typeof value==='string'&&value
    ||Number.isSafeInteger(value)).map(value=>String(value));
}
function messageOf(error){
  return typeof error?.message==='string'?error.message.trim():'';
}
// Diagnostics stay available (status/code/raw body) without becoming the
// Chinese user-facing sentence.
export function errorDiagnostic(error){
  if(!error||typeof error!=='object')return '';
  const parts=[];
  const status=Number.isSafeInteger(error.status)&&error.status>0?error.status:null;
  if(status)parts.push('HTTP '+status);
  const code=error.data?.code??error.code;
  if(typeof code==='string'&&code)parts.push('code='+code);
  else if(Number.isSafeInteger(code))parts.push('code='+code);
  const raw=messageOf(error);
  if(raw&&!hasCjk(raw))parts.push(raw.slice(0,200));
  return parts.join(' · ');
}
// A first page load without a session cookie is simply "not signed in"; it is
// not an expired login. Return '' when the caller should stay silent.
export function loginFailureText(error,{login=false,authenticated=false}={}){
  if(error?.status!==401)return null;
  if(login)return '登录令牌不正确，请检查后重新输入。';
  return authenticated?'登录已失效，请重新登录。':'';
}
export function humanizeError(error,{login=false}={}){
  if(!error)return '操作未完成，请重试。';
  const status=Number.isSafeInteger(error.status)&&error.status>0?error.status:null;
  const message=messageOf(error);
  // Only a fetch failure described by the browser copy is a network failure.
  // An unrelated in-page TypeError is an application bug and must not be
  // reported as "无法连接本地 Core" (PA-RA-3). createRpc already converts real
  // fetch rejections into a network_unreachable RpcError.
  if(/NetworkError|Failed to fetch|Load failed|fetch resource|Network request failed/i.test(message))
    return NETWORK_UNREACHABLE;
  if(error?.name==='AbortError'||(/请求超时/.test(message)&&codesOf(error).includes('timeout')))return TIMEOUT_TEXT;
  if(status===401)
    return login?'登录令牌不正确，请检查后重新输入。':'登录已失效，请重新登录。';
  if(status===403)return '请求被拒绝：来源或权限不被允许。请通过本机 WebUI 地址访问后重试。';
  for(const code of codesOf(error)){
    const mapped=CODE_MESSAGES.get(code);
    if(mapped)return mapped;
  }
  for(const [pattern,text] of MESSAGE_PATTERNS)if(pattern.test(message))return text;
  if(codesOf(error).includes('image_upload_submit_rejected'))return '图片未被接收，请核对当前模型的视觉设置和所选图片。';
  // Already-localized messages (validation, timeouts) pass through untouched.
  if(message&&hasCjk(message))return message;
  if(status===404)return '所请求的对象不存在或已被移除；请刷新后重试。';
  if(status===429)return '请求过于频繁；请稍候再试。';
  if(status===502||status===503||status===504)return '工作台或 Core 暂不可用；请重启 Core 或点右上角菜单「重新连接」后重试。';
  if(status)return '请求未完成：服务端拒绝了本次操作。请刷新后重试；若仍失败，请查看 Core 日志。';
  return '操作未完成，请重试；若反复失败，请查看 Core 日志。';
}
// Only reads with no write, consumable grant, or execution side effects.
const retryableReads = new Set([
  'workbench.list', 'workbench.info', 'workbench.sessions.page', 'workbench.settings.get',
  'workbench.browse',
  'workbench.provider.settings.get', 'workbench.harness.settings.get',
  'workbench.plugin.list', 'workbench.plugin.get', 'workbench.plugin.config.get',
  'workbench.plugin.logs', 'workbench.capabilities.manifest',
  'plugin.list', 'plugin.get', 'plugin.config.get', 'plugin.status', 'plugin.logs', 'capabilities.manifest',
  'workspace.get', 'workspace.list', 'workspace.note.get', 'workspace.settings.get', 'workspace.files.list', 'workspace.files.read', 'workspace.files.inspect_document',
  'workspace.git.status', 'workspace.git.diff', 'workspace.git.review',
  'system.info', 'provider.catalog', 'provider.settings.get',
  'harness.settings.get', 'ingress.settings.get',
  'session.list', 'session.list.page', 'session.get', 'session.metadata',
  'session.state', 'session.events', 'session.transcript', 'session.event.get',
  'session.disk_usage', 'session.search', 'session.search.page',
  'session.plan.get', 'session.blackboard.list',
  'question.list', 'approval.list', 'approval.window', 'approval.inspect',
  'job.list', 'job.output',
  'tool.verification.list',
]);
async function responseBody(response){
  if(!response||typeof response.text!=='function')return null;
  try{
    const text=await response.text();
    if(!text)return null;
    try{return JSON.parse(text);}catch{return {error:String(text).slice(0,200)};}
  }catch{return null;}
}
export function createRpc(fetcher=globalThis.fetch,{workspace=()=>undefined}={}) {
  let id=0;
  async function request(url,body,timeout=35000,allowEmpty=false,scope,retryUnavailable=false,cancellation,requestOpts) {
    const controller=new AbortController();
    const signal=cancellation?AbortSignal.any([controller.signal,cancellation]):controller.signal;
    const timer=setTimeout(()=>controller.abort(),timeout);
    try {
      const options={method:'POST',credentials:'same-origin',
        headers:{'Content-Type':'application/json','Accept':'application/json',...(scope?{'X-PA-Workspace':scope}:{})},
        body:JSON.stringify(body),signal};
      if(requestOpts?.keepalive)options.keepalive=true;
      let response=await fetcher(url,options);
      if(response.status===503&&retryUnavailable) {
        await new Promise(resolve=>setTimeout(resolve,250));
        signal.throwIfAborted();
        response=await fetcher(url,options);
      }
      if(response.status===503) throw new RpcError(retryUnavailable
        ? 'HTTP 503：工作台后端暂不可用，读取重试未成功，请稍后刷新。'
        : 'HTTP 503：工作台后端暂不可用，请先刷新核对操作是否已生效。',503);
      if(!response.ok) {
        const payload=await responseBody(response);
        const structured=payload&&typeof payload==='object'
          ?(payload.error&&typeof payload.error==='object'?payload.error:payload):null;
        const rawMessage=typeof structured?.message==='string'?structured.message
          :typeof structured?.error==='string'?structured.error:null;
        const code=Number.isSafeInteger(structured?.code)?structured.code
          :(typeof structured?.code==='string'&&structured.code?structured.code:null);
        throw new RpcError(rawMessage?rawMessage.slice(0,500):'HTTP '+response.status+'：请求未完成',
          response.status,code,structured&&typeof structured==='object'?structured:null);
      }
      if(allowEmpty && response.status===204) return null;
      return await response.json();
    } catch(error) {
      if(error instanceof RpcError)throw error;
      if(cancellation?.aborted&&!controller.signal.aborted) throw new RpcError('请求已取消',0,'aborted');
      if(error?.name==='AbortError') throw new RpcError(TIMEOUT_TEXT,0,'timeout');
      if(error?.name==='TypeError'||/NetworkError|Failed to fetch|Load failed|fetch resource/i.test(messageOf(error)))
        throw new RpcError(NETWORK_UNREACHABLE,0,'network_unreachable');
      throw error;
    } finally {clearTimeout(timer);}
  }
  async function call(scope,method,params={},timeout,signal,requestOpts){
      // Capture the route per call, before a fetch starts. Managed requests
      // cannot fall back to an unscoped default worker.
      if(scope===null)throw new RpcError('请先打开工作区');
      const requestId=++id;
      // Longer than the bridge's 40s allowance for Core's 30s job wait/reap.
      if(timeout===undefined&&['job.wait','job.cancel','session.stop'].includes(method))timeout=45000;
      const result=await request('/rpc',{jsonrpc:'2.0',id:requestId,method,params},timeout,false,scope,retryableReads.has(method),signal,requestOpts);
      if(result.id!==requestId || result.jsonrpc!=='2.0') throw new RpcError('RPC 响应标识不匹配');
      if(result.error) throw new RpcError(String(result.error.message ?? 'RPC 错误').slice(0,500),0,
        Number.isSafeInteger(result.error.code) ? result.error.code : null,
        result.error.data && typeof result.error.data === 'object' ? result.error.data : null);
      if(!Object.hasOwn(result,'result')) throw new RpcError('RPC 响应缺少 result');
      return result.result;
  }
  return {
    login:token=>request('/api/login',{token}),logout:()=>request('/api/logout',{},undefined,true),
    async version(){
      const controller=new AbortController();
      const timer=setTimeout(()=>controller.abort(),10000);
      try {
        const opts={credentials:'same-origin',cache:'no-store',headers:{Accept:'application/json'},signal:controller.signal};
        let response=await fetcher('/version',opts);
        if(response.status===503){
          await new Promise(resolve=>setTimeout(resolve,250));
          controller.signal.throwIfAborted();
          response=await fetcher('/version',opts);
        }
        if(!response.ok)throw new RpcError('无法读取工作台版本（HTTP '+response.status+'）',response.status);
        return await response.json();
      } catch(error) {
        if(error instanceof RpcError)throw error;
        if(error?.name==='AbortError')throw new RpcError(TIMEOUT_TEXT,0,'timeout');
        if(error?.name==='TypeError'||/NetworkError|Failed to fetch|Load failed|fetch resource/i.test(messageOf(error)))
          throw new RpcError(NETWORK_UNREACHABLE,0,'network_unreachable');
        throw error;
      } finally { clearTimeout(timer); }
    },
    call:(method,params,timeout,signal,requestOpts)=>call(workspace(),method,params,timeout,signal,requestOpts),
    callAt:(scope,method,params,timeout)=>call(scope||null,method,params,timeout),
    host:(method,params,timeout)=>{if(!method.startsWith('workbench.'))throw new RpcError('宿主接口方法无效');return call(undefined,method,params,timeout);},
  };
}
