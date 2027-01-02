// Provider/model settings editor. It accepts a write-only direct API key in a
// password field (never re-rendered), plus environment variable NAMES and
// optional credential-file PATHS; secrets never enter the catalog summary.
import {el} from '../renderers/safe.mjs';
import {$,status,option,markBusy,setText} from './dom.mjs';
import {displayedHarnessCapabilities,harnessSupported,mcpSupported,mcpRefreshSupported,ingressSupported,ingressOperationSupported,pluginStatusSupported,pluginRegistrySupported,hasHostCapability,hasScopedCapability,hasHostCapabilities,hasGlobalOrScopedCapability,hasGlobalOrScopedCapabilities} from '../state.mjs';
import {callGlobalOrScopedRpc,humanizeError,isRevisionConflict} from '../rpc.mjs';
import {createWorkspaceLifecycle,workspaceLifecycleSupported,createWorkspaceArchive} from './workspace-lifecycle.mjs';
import {COMPACTION_FIXED_WIRE_MARGIN} from './harness-settings.mjs';
import {searchRoutes,adapterPlugins,adapterRoute,renderAdapterCapabilities} from './provider-capabilities.mjs';
import {adapterThinkingPolicy,createModelThinkingEditor,usableThinkingLevel} from './model-thinking.mjs';
import {OPENAI_OAUTH,createOpenAiOAuth,isOpenAiOAuth,oauthError,validAccount} from './openai-oauth.mjs';
import {bindDialogFocusTrap} from '../dialog-focus.mjs';

const graphicsModes={auto:'自动',shm:'兼容加速（SHM）',software:'软件渲染'};

// The native window and tray share a local preference. Only acknowledge
// persisted values. Saving never changes the active WebKit process.
function bindGraphicsMode(doc,win,handler,field) {
  const note=el(doc,'span','hint');
  note.setAttribute('role','status');
  const buttons=Object.entries(graphicsModes).map(([mode,label])=>{
    const button=el(doc,'button','',label);
    button.type='button';
    button.addEventListener('click',()=>{
      const current=win.__PA_WEBKIT_GRAPHICS__;
      if (mode===current.mode && !current.error) return;
      try { handler.postMessage('graphics-mode-'+mode); }
      catch { update('无法保存图形模式，请重试。'); }
    });
    field.append(button);
    return {button,mode};
  });
  field.append(note);
  function update(error) {
    const current=win.__PA_WEBKIT_GRAPHICS__;
    for (const {button,mode} of buttons) button.setAttribute('aria-pressed',mode===current.mode);
    const failure=error||current.error;
    note.className=failure?'is-error':'hint';
    note.textContent=failure||(current.profile==='external'
      ?'环境变量优先。选择后自动保存，移除 WebKit 图形环境变量并重启 PA 后生效。'
      :current.mode!==current.startupMode
      ?'已保存，完全退出 PA 并重新启动后生效。'
      :'更改自动保存，完全退出 PA 并重新启动后生效。');
  }
  return update;
}

function helpTrigger(doc, id, label, helpId) {
  const trigger=el(doc,'button','field-help-trigger','说明');
  trigger.type='button';
  trigger.id=id+'-help-trigger';
  trigger.setAttribute('data-field-help','');
  trigger.setAttribute('aria-label','说明：'+label);
  trigger.setAttribute('aria-controls',helpId);
  trigger.setAttribute('aria-expanded','false');
  return trigger;
}

function helpPanel(doc, helpId, text) {
  const note=el(doc,'span','field-help-panel',text);
  note.id=helpId;
  note.setAttribute('role','note');
  note.hidden=true;
  return note;
}

// Classify only what this context reports. The startup policy and the
// system's display driver cannot tell us which device renders a page.
function showRenderer(doc, field, source, value, fallback='无法确认') {
  const renderer=typeof value==='string'?value.trim():'';
  const software=/llvmpipe|softpipe|swiftshader|software rasterizer|microsoft basic render|lavapipe|\bwarp\b/i.test(renderer);
  const hardware=!software&&/nvidia|geforce|radeon|intel|adreno|mali|apple m\d|videocore|powervr/i.test(renderer);
  field.textContent=software?'软件渲染':hardware?'检测到 GPU 渲染':fallback;
  if (renderer) {
    const id='settings-renderer-'+source;
    const helpId=id+'-help';
    const label=source==='webgl'?'WebGL 渲染器':'WebKit 原生 GL 渲染器';
    const panel=helpPanel(doc,helpId,'渲染器：'+renderer);
    field.append(helpTrigger(doc,id,label,helpId),panel);
  }
  if (software||hardware) field.dataset.rendering=software?'software':'hardware';
  else delete field.dataset.rendering;
}

// Probe only on entry to System. The renderer belongs to this client, even
// when Core is remote. Neither the renderer nor the driver is sent to Core.
export function renderGraphicsDiagnostics(doc, win) {
  const grid=doc.getElementById('settings-system-graphics');
  if (!grid) return;
  grid.replaceChildren();
  const metric=(name,value,cls='usage-metric')=>{
    const item=el(doc,'div',cls);
    const detail=el(doc,'dd','',value);
    item.append(el(doc,'dt','',name),detail);
    grid.append(item);
    return detail;
  };
  const webkit=win?.__PA_WEBKIT_GRAPHICS__;
  const handler=win?.webkit?.messageHandlers?.paDesktopWindow;
  let updateMode;
  if (webkit) {
    if (handler?.postMessage && Object.hasOwn(graphicsModes,webkit.mode)) {
      updateMode=bindGraphicsMode(doc,win,handler,metric('图形模式','','usage-metric settings-graphics-mode'));
    }
    const backend=webkit.backend==='GdkWaylandDisplay'?'Wayland':webkit.backend==='GdkX11Display'?'X11':'';
    const engine=['WebKitGTK',webkit.webkitVersion].filter(Boolean).join(' ');
    metric('显示环境',[engine,backend,webkit.nvidia?'检测到 NVIDIA':''].filter(Boolean).join(' · '));
    if (webkit.profile) {
      const profile=({default:'WebKit 默认',external:'环境变量优先',shm:graphicsModes.shm,software:graphicsModes.software})[webkit.profile];
      const automatic=webkit.startupMode==='auto' && webkit.profile!=='external';
      metric('本次启动',automatic?'自动 · '+profile:profile);
    }
    metric('硬件加速策略',({always:'请求始终启用','on-demand':'按需启用',never:'已禁用'})[webkit.policy]??'未知');
    metric('传输设置',webkit.dmabufDisabled?'DMA-BUF 已禁用':webkit.forceShm?'指定共享内存（SHM）':'沿用系统设置');
  }
  let gl, release, renderer='';
  try {
    const canvas=doc.createElement('canvas');
    canvas.width=canvas.height=1;
    gl=canvas.getContext('webgl2')||canvas.getContext('webgl');
    release=gl?.getExtension('WEBGL_lose_context');
    const info=gl?.getExtension('WEBGL_debug_renderer_info');
    if (info) renderer=gl.getParameter(info.UNMASKED_RENDERER_WEBGL)||'';
  } catch {
    // Some browsers restrict WebGL or mask the renderer for privacy.
  } finally {
    release?.loseContext();
  }
  // WebKitGTK reports "Apple GPU" even with llvmpipe on Linux.
  if (/^(Apple GPU|WebKit WebGL)$/i.test(renderer)) renderer='';
  showRenderer(doc,metric('WebGL 探测',''),'webgl',renderer,gl?'无法确认':'WebGL 不可用');
  if (webkit && handler?.postMessage) {
    const native=el(doc,'div','settings-graphics-probe');
    native.setAttribute('role','status');
    const button=el(doc,'button','', '查看 WebKit 图形详情');
    button.type='button';
    button.addEventListener('click',()=>handler.postMessage('graphics-info'));
    metric('WebKit 原生 GL','').append(native,button);
    const refresh=()=>{
      updateMode?.();
      const {nativeRenderer}=win.__PA_WEBKIT_GRAPHICS__;
      if (nativeRenderer!==undefined) showRenderer(doc,native,'native',nativeRenderer);
    };
    refresh();
    win.addEventListener('pa-graphics-changed',refresh);
    return ()=>win.removeEventListener('pa-graphics-changed',refresh);
  }
}

export const SETTINGS_CAPABILITIES = Object.freeze([
  'provider.settings.get', 'provider.settings.save', 'provider.settings.reset',
]);
// Discovery is deliberately independent from SETTINGS_CAPABILITIES: an old Core
// only disables the discovery control, leaving provider settings fully usable.
export const MODEL_DISCOVERY_CAPABILITY = 'provider.models.discover';
export const PROVIDER_PRESETS = Object.freeze([
  {key: 'deepseek', id: 'deepseek', name: 'DeepSeek', profile: 'deep_seek', base_url: 'https://api.deepseek.com'},
  {key: 'openai', id: 'openai', name: 'OpenAI', profile: 'open_ai', base_url: 'https://api.openai.com/v1'},
  {key: 'openai_responses', id: 'openai-responses', name: 'OpenAI Responses', profile: 'open_ai_responses', base_url: 'https://api.openai.com/v1'},
  {key: 'anthropic', id: 'anthropic', name: 'Anthropic', profile: 'anthropic_messages', base_url: 'https://api.anthropic.com'},
  {key: 'openrouter', id: 'openrouter', name: 'OpenRouter', profile: 'open_ai', base_url: 'https://openrouter.ai/api/v1'},
  {key: 'ollama', id: 'ollama', name: 'Ollama (本地)', profile: 'open_ai', base_url: 'http://127.0.0.1:11434/v1', local: true},
]);
const PROFILE_SHORT_LABELS = Object.freeze({
  deep_seek: 'DeepSeek',
  open_ai: 'OpenAI 兼容',
  open_ai_responses: 'Responses',
  anthropic_messages: 'Anthropic',
});
// Match Core's bounded Bearer/x-api-key header value (8192 - 7 bytes).
export const DISCOVERY_KEY_MAX_BYTES = 8185;
export const DISCOVERY_MAX_MODELS = 1024;
// Core owns connect/idle/total bounds; give the UI wait room for bounded
// pagination so a client timeout does not undercut a valid discovery.
export const DISCOVERY_RPC_TIMEOUT_MS = 150000;
export function modelDiscoverySupported(state) {
  return hasGlobalOrScopedCapability(state, MODEL_DISCOVERY_CAPABILITY);
}
const HARNESS_TABS = ['runtime', 'prompts', 'tools', 'system'];
const MAX_ENV_NAME = 256;
const ANTHROPIC_EMPTY_SIGNATURE = 'anthropic_allow_empty_signature';

const PROVIDER_TEXT_FIELDS = new Set(['id', 'name', 'base_url', 'api_key_env', 'api_key_file', 'enabled',
  'profile', 'plugin', 'web_search', 'connect_timeout_ms', 'idle_timeout_ms', 'total_timeout_ms', 'headersText', 'proxyText']);
const MODEL_FIELDS = new Set(['id', 'wire_model', 'label', 'enabled', 'context_window',
  'max_output_tokens', 'vision', 'thinking', 'thinking_levels', 'default_thinking_level',
  'thinking_level_mapText', 'tools', 'vision_enabled', 'responses_dynamic_tools', 'responses_configuration_updates',
  'responses_unencrypted_reasoning_replay', ANTHROPIC_EMPTY_SIGNATURE, 'output_tokens']);

const ID_PATTERN = /^[A-Za-z0-9_.-]+$/;
const ENV_PATTERN = /^[A-Za-z_][A-Za-z0-9_]{0,255}$/;
// A committed provider write only proves persistence: until the authoritative
// catalog GET has been reviewed and applied, no control may unlock and the
// footer must not keep promising that a write is still in flight.
const PROVIDER_READBACK_PENDING = '已提交，正在刷新目录…';

export function settingsSupported(state) {
  return hasGlobalOrScopedCapabilities(state, SETTINGS_CAPABILITIES);
}

// Top-right workbench menu; tested without importing app.mjs.
export function createAppMenu({onSettings=()=>{},onReconnect=()=>{},onLogout}={}) {
  const button=$('app-menu-btn'), menu=$('app-menu'), root=$('app-menu-root');
  if (menu) menu.hidden = true;
  button?.setAttribute?.('aria-expanded','false');
  function isOpen(){ return !!menu && menu.hidden === false; }
  function close(){ if(!menu) return; menu.hidden=true; button?.setAttribute?.('aria-expanded','false'); }
  function open(){ if(!button || !menu) return; menu.hidden=false; button.setAttribute?.('aria-expanded','true');
    const first=[...menu.querySelectorAll?.('button:not([hidden]):not([disabled])')??[]][0]; first?.focus?.(); }
  function toggle(){ isOpen()?close():open(); }
  function inside(target){ return !!root?.contains?.(target) || target===button || target===menu; }
  function handleDocumentClick(event){ if(isOpen() && !inside(event?.target)) close(); }
  function handleKeydown(event){ if(event?.key!=='Escape' || !isOpen()) return; event.preventDefault?.(); event.stopImmediatePropagation?.(); close(); button?.focus?.(); }
  function item(id, callback){ const node=$(id); if(!node) return; node.onclick=()=>{ close(); callback(); }; }
  function bind(){
    if(button){ button.onclick=event=>{ event?.stopPropagation?.(); toggle(); }; }
    item('settings-btn', onSettings); item('reconnect-btn', onReconnect);
    // Desktop signs in at launch and has no interactive sign-in flow.
    if (onLogout) item('logout-btn', onLogout);
    else $('logout-btn').hidden = true;
    document.addEventListener?.('click', handleDocumentClick);
    document.addEventListener?.('keydown', handleKeydown);
    return controller;
  }
  const controller={open,close,toggle,isOpen,bind,handleDocumentClick,handleKeydown};
  return controller;
}
const GLOBAL_SETTINGS_GET = 'workbench.settings.get';
const GLOBAL_SETTINGS_SAVE = 'workbench.settings.save';
const GLOBAL_REMINDER_FIELDS = Object.freeze([
  ['clock_notice_enabled', 'global-settings-clock-notice-enabled'],
  ['clock_notice_interval_minutes', 'global-settings-clock-notice-minutes', '时间提醒间隔（分钟）'],
  ['progress_reminder_enabled', 'global-settings-progress-reminder-enabled'],
  ['progress_reminder_minutes', 'global-settings-progress-reminder-minutes', '经过时间（分钟）'],
  ['progress_reminder_rounds', 'global-settings-progress-reminder-rounds', '主会话轮次（轮）'],
  ['progress_reminder_steps', 'global-settings-progress-reminder-steps', '主模型步骤（步）'],
]);

function parseNetworkProxy(raw) {
  const trimmed = String(raw ?? '').trim();
  if (!trimmed) return {ok: true, value: null};
  if (bytes(trimmed) > 2048 || /[\u0000-\u001f\u007f\s]/.test(trimmed)) {
    return {ok: false, error: '代理地址不能包含空白或控制字符，且不超过 2048 字节。'};
  }
  const schemeSep = trimmed.indexOf('://');
  if (schemeSep <= 0) {
    return {ok: false, error: '代理地址需以 http:// 或 https:// 开头。'};
  }
  const authority = trimmed.slice(schemeSep + 3).split('/')[0] ?? '';
  if (authority.includes('@')) {
    return {ok: false, error: '代理地址不允许内嵌用户名或密码。'};
  }
  let parsed;
  try {
    parsed = new URL(trimmed);
  } catch {
    return {ok: false, error: '代理地址格式无效，例如 http://127.0.0.1:7890。'};
  }
  if (!['http:', 'https:'].includes(parsed.protocol) || !parsed.hostname) {
    return {ok: false, error: '代理地址仅支持 http:// 或 https:// 协议。'};
  }
  if (parsed.username || parsed.password) {
    return {ok: false, error: '代理地址不允许内嵌用户名或密码。'};
  }
  if ((parsed.pathname && parsed.pathname !== '/') || parsed.search || parsed.hash) {
    return {ok: false, error: '代理地址不能包含路径、查询参数或锚点。'};
  }
  return {ok: true, value: parsed.href.replace(/\/$/, '')};
}

// This revision and draft belong to the authenticated host, not a worker, even
// when a workspace or session is selected in the same document.
function createGlobalSettingsView(state, {rpc, onAuthError = () => {}, onChange = () => {}}) {
  const switches = [
    ['team_enabled_by_default', $('global-settings-team-default')],
    ['blackboard_enabled_by_default', $('global-settings-blackboard-default')],
    ['ai_approval', $('global-settings-ai-approval')],
  ];
  const budgets = [
    {name: 'cache', key: 'journal_cache_mib', label: '历史缓存', min: 16, max: 1024},
    {name: 'map', key: 'journal_map_mib', label: '文件映射', min: 256, max: 32768},
  ].map(spec => ({...spec, input: $('global-settings-journal-' + spec.name)}));
  const proxyInput = $('global-settings-web-read-proxy');
  const proxyMode = $('global-settings-proxy-mode');
  const bypass = $('global-settings-proxy-bypass');
  const proxyLabels = {direct:'直连',manual:'手动',auto:'自动',system:'系统'};
  const reminders = GLOBAL_REMINDER_FIELDS.map(([key, id, label]) => [key, $(id), label]);
  const apply = $('global-settings-apply-reminders');
  const reloadButton = $('global-settings-reload'), discardButton = $('global-settings-discard');
  const saveButton = $('global-settings-save'), dirtyNote = $('global-settings-dirty');
  let unavailable = false, busy = null, needsRead = false;
  let baseline = null, draft = {}, applyReminders = false;

  const available = () => !!(state.authenticated && state.workbench && typeof rpc?.host === 'function');
  const edits = () => Object.entries(draft).filter(([key, value]) => baseline !== null && value !== baseline.values[key]
    && (key !== 'web_read_proxy' || manual()) && (key !== 'proxy_bypass' || draft.proxy_mode !== 'direct'));
  const hasDirty = () => applyReminders || edits().length > 0;
  const budgetDirty = ({key}) => baseline?.budgets[key]?.env === false && draft[key] !== baseline.values[key];
  const budgetError = budget => {
    const {key, min, max} = budget, value = draft[key];
    return budgetDirty(budget) && value !== '' && (!/^[1-9][0-9]*$/.test(value) || Number(value) < min || Number(value) > max)
      ? `请输入 ${min}–${max} 之间的整数，或留空恢复启动配置。` : '';
  };
  const mb = 1024 * 1024;
  const amount = bytes => bytes === 0 ? '已关闭' : bytes % mb ? bytes + ' B' : (bytes / mb) + ' MB';
  const proxySupported = () => Object.hasOwn(baseline?.values ?? {}, 'web_read_proxy');
  const hasModes = () => Object.hasOwn(baseline?.values ?? {}, 'proxy_mode');
  const manual = () => !hasModes() || draft.proxy_mode === 'manual';
  const canBypass = () => Object.hasOwn(baseline?.values ?? {}, 'proxy_bypass') && draft.proxy_mode !== 'direct';
  const bypassDirty = () => canBypass() && draft.proxy_bypass !== baseline.values.proxy_bypass;
  const proxyDirty = () => proxySupported() && ((hasModes() && draft.proxy_mode !== baseline.values.proxy_mode)
    || bypassDirty() || (manual() && draft.web_read_proxy !== baseline.values.web_read_proxy));
  const proxyError = () => {
    if (bypassDirty() && (draft.proxy_bypass.length > 4096 ||
        draft.proxy_bypass.split(/[,;]/).some(part => !/^[a-zA-Z0-9.*_:\[\]-]*$/.test(part.trim())
          && !/^[0-9a-fA-F:.]+\/\d{1,3}$/.test(part.trim())))) {
      return '请填写域名或 IP，多个地址用逗号分隔，无需协议和路径。';
    }
    if (!proxyDirty() || !manual()) return '';
    const parsed = parseNetworkProxy(draft.web_read_proxy);
    if (hasModes() && parsed.ok && !parsed.value) return '请填写代理地址，或选择直连。';
    return parsed.ok ? '' : parsed.error;
  };
  const reminderPatch = () => baseline?.source != null &&
    (applyReminders || reminders.some(([key]) => draft[key] !== baseline.values[key]));
  function reminderError() {
    if (!reminderPatch()) return '';
    for (const [key, , label] of reminders) {
      if (!label) continue;
      const {min, max} = baseline.bounds[key], text = draft[key];
      const value = /^(0|[1-9][0-9]*)$/.test(text) ? Number(text) : NaN;
      if (!Number.isSafeInteger(value) || value < min || value > max) {
        return label + '必须是 ' + min + '–' + max + ' 之间的整数。';
      }
    }
    return '';
  }
  function note(text = '', kind = '', opts = null) {
    if ($('global-settings-status')) status('global-settings-status', text, kind, opts);
  }
  function sync() {
    const ready = available() && !unavailable && busy === null;
    const supported = baseline?.source != null, canApply = baseline?.source === 'runtime';
    for (const [key, node, label] of [...switches, ...reminders]) {
      if (!node) continue;
      node.disabled = !ready || !Object.hasOwn(baseline?.values ?? {}, key);
      if (!label) node.checked = draft[key] === true;
      else {
        const spec = baseline?.bounds[key], text = supported ? draft[key] : '';
        node.min = spec ? String(spec.min) : '';
        node.max = spec ? String(spec.max) : '';
        // Do not move the caret or rewrite an in-progress numeric edit.
        if (node.value !== text) node.value = text;
      }
    }
    const unavailableNote = $('global-settings-reminders-unavailable');
    if (unavailableNote) unavailableNote.hidden = baseline === null || supported || unavailable;
    const bbField = $('global-settings-blackboard-default-field');
    if (bbField) bbField.hidden = baseline !== null && !Object.hasOwn(baseline.values, 'blackboard_enabled_by_default');
    const aiField = $('global-settings-ai-approval-field');
    if (aiField) aiField.hidden = baseline !== null && !Object.hasOwn(baseline.values, 'ai_approval');
    const performance = $('global-settings-performance');
    if (performance) performance.hidden = !budgets.some(({key}) => baseline?.budgets[key]);
    for (const budget of budgets) {
      const {name, key, min, max, input} = budget, config = baseline?.budgets[key];
      const field = $('global-settings-' + name + '-field');
      if (field) field.hidden = !config;
      if (!input) continue;
      input.disabled = !ready || !config || config.env;
      const text = !config || config.env ? '' : draft[key];
      if (input.value !== text) input.value = text;
      if (!config) continue;
      input.placeholder = (config.env ? '环境变量' : '跟随启动配置') + ' · ' + amount(config.base);
      const hint = $('global-settings-' + name + '-hint');
      if (hint) {
        const source = config.env ? `由环境变量 PA_STORAGE_JOURNAL_${name.toUpperCase()}_MAX_BYTES 指定。`
          : `当前 ${amount(config.active)} · 范围 ${min}–${max}。`;
        const mapHint = baseline.budgets.journal_cache_mib?.active === 0
          ? '历史缓存已关闭，文件映射暂不使用。' : '按需使用，不预占等量内存。';
        hint.textContent = source + (name === 'map' ? mapHint : '');
      }
      const validation = $('global-settings-' + name + '-validation'), issue = budgetError(budget);
      input.setAttribute('aria-invalid', String(!!issue));
      if (validation) { validation.textContent = issue; validation.hidden = !issue; }
    }
    const proxyField = $('global-settings-web-read-proxy-field');
    if (proxyField) proxyField.hidden = baseline === null || !proxySupported();
    const modeField = $('global-settings-proxy-mode-field');
    if (modeField) modeField.hidden = !hasModes();
    if (proxyMode) {
      proxyMode.disabled = !ready || !hasModes();
      proxyMode.value = draft.proxy_mode ?? 'direct';
    }
    const hint = $('global-settings-proxy-hint');
    if (hint) {
      const mode = draft.proxy_mode;
      const detail = {auto:'优先使用环境变量，缺少的协议跟随系统。',system:'使用宿主机的系统 HTTP / HTTPS 代理。',manual:'地址不支持用户名和密码。'};
      const detected = {both:'HTTP 和 HTTPS 已配置代理',http:'仅 HTTP 配置了代理',https:'仅 HTTPS 配置了代理',direct:'未检测到代理，当前直连',unsupported:'检测到不支持的代理配置，请改用手动地址'};
      const status = !proxyDirty() && detected[baseline?.proxyStatus];
      hint.textContent = (detail[mode] ?? '') + (status ? status + '。重新读取可刷新。' : '');
      hint.hidden = !hint.textContent;
    }
    const address = $('global-settings-proxy-address-field');
    if (address) address.hidden = !manual();
    if (proxyInput) {
      proxyInput.disabled = !ready || !proxySupported() || !manual();
      proxyInput.placeholder = hasModes() ? 'http://127.0.0.1:7890' : '留空直连，例如 http://127.0.0.1:7890';
      const text = proxySupported() ? (draft.web_read_proxy ?? '') : '';
      if (proxyInput.value !== text) proxyInput.value = text;
    }
    const bypassField = $('global-settings-proxy-bypass-field');
    if (bypassField) bypassField.hidden = !canBypass();
    if (bypass) {
      bypass.disabled = !ready || !canBypass();
      if (bypass.value !== (draft.proxy_bypass ?? '')) bypass.value = draft.proxy_bypass ?? '';
    }
    const pError = proxyError();
    const pValidation = $('global-settings-web-read-proxy-validation');
    if (pValidation) { pValidation.textContent = pError; pValidation.hidden = !pError; }
    const section = $('global-settings-reminders');
    if (section) section.hidden = !supported;
    const source = $('global-settings-reminder-source');
    if (source) source.textContent = !supported ? '' : canApply
      ? '当前各工作区继续使用原有运行参数。修改并保存下方设置后会统一应用到此宿主的所有工作区；如需原样应用，请勾选后保存。'
      : '已统一应用到此宿主的所有工作区。修改只影响下一次尚未准备的主模型请求。';
    const applyField = $('global-settings-apply-reminders-field');
    if (applyField) applyField.hidden = !canApply;
    if (apply) { apply.checked = canApply && applyReminders; apply.disabled = !ready || !canApply; }
    const error = reminderError();
    const validation = $('global-settings-reminder-validation');
    if (validation) { validation.textContent = error; validation.hidden = !error; }
    if (reloadButton) {
      reloadButton.disabled = !ready;
      markBusy(reloadButton,busy?.saving === false);
    }
    const writable = budgets.some(budgetDirty) || reminderPatch() || proxyDirty() || switches.some(([key]) =>
      Object.hasOwn(baseline?.values ?? {}, key) && draft[key] !== baseline.values[key]);
    if (saveButton) {
      saveButton.disabled = !ready || needsRead || !writable || !!error || !!pError || budgets.some(budgetError);
      markBusy(saveButton,busy?.saving === true);
    }
    if (discardButton) { discardButton.hidden = !hasDirty(); discardButton.disabled = busy !== null; }
    if (dirtyNote) {
      dirtyNote.hidden = !hasDirty();
      dirtyNote.textContent = !hasDirty() ? '' : '有未保存的通用设置修改。'
        + (edits().some(([key]) => !Object.hasOwn(baseline.values, key)) || (applyReminders && !supported)
          ? '当前宿主不支持写入其中部分设置。' : '');
    }
  }
  function update() { sync(); onChange(); }
  function clear() {
    busy = null; baseline = null; draft = {}; needsRead = false; unavailable = false; applyReminders = false;
    note(); update();
  }
  function snapshot(result) {
    if (!plain(result) || !Number.isSafeInteger(result.revision) || result.revision < 0
        || typeof result.team_enabled_by_default !== 'boolean'
        || (Object.hasOwn(result, 'blackboard_enabled_by_default') && typeof result.blackboard_enabled_by_default !== 'boolean')
        || (Object.hasOwn(result, 'ai_approval') && typeof result.ai_approval !== 'boolean')
        || (Object.hasOwn(result, 'web_read_proxy') && result.web_read_proxy !== null && typeof result.web_read_proxy !== 'string')) {
      throw new Error('通用设置响应无效');
    }
    const values = Object.fromEntries(switches.filter(([key]) => Object.hasOwn(result, key)).map(([key]) => [key, result[key]]));
    const limits = {};
    for (const {name, key} of budgets) if (Object.hasOwn(result, key)) {
      values[key] = String(result[key] ?? '');
      const prefix = 'journal_' + name;
      limits[key] = {base: result[prefix + '_base_bytes'], active: result[prefix + '_active_bytes'], env: result[prefix + '_env'] === true};
    }
    if (Object.hasOwn(result, 'web_read_proxy')) values.web_read_proxy = result.web_read_proxy ?? '';
    if (Object.hasOwn(result, 'proxy_mode')) {
      if (!Object.hasOwn(proxyLabels,result.proxy_mode)) throw new Error('代理模式无效');
      values.proxy_mode = result.proxy_mode;
      if (typeof result.proxy_bypass === 'string') values.proxy_bypass = result.proxy_bypass;
    }
    const configured = ['reminders','reminders_source','reminder_bounds'].some(key => Object.hasOwn(result, key));
    const bounds = {}, source = configured ? result.reminders_source : null;
    if (configured) {
      const invalid = () => new Error('全局提醒设置响应无效');
      if (!['runtime','global'].includes(source) || !plain(result.reminders) || !plain(result.reminder_bounds)) throw invalid();
      for (const [key, , label] of reminders) {
        const value = result.reminders[key];
        if (label) {
          const spec = result.reminder_bounds[key];
          if (!plain(spec) || !Number.isSafeInteger(spec.min) || !Number.isSafeInteger(spec.max)
              || spec.min < 0 || spec.max < spec.min
              || !Number.isSafeInteger(value) || value < spec.min || value > spec.max) throw invalid();
          bounds[key] = {min: spec.min, max: spec.max};
          values[key] = String(value);
        } else {
          if (typeof value !== 'boolean') throw invalid();
          values[key] = value;
        }
      }
    }
    return {revision: result.revision, values, source, bounds, proxyStatus: result.proxy_status, budgets: limits};
  }
  function handleFailure(error, saving) {
    if (error?.status === 401) { onAuthError(error); return; }
    if (error?.code === -32601) {
      unavailable = true;
      note('当前工作台尚未提供通用设置；未回退到工作区设置。', 'is-error');
    } else if (saving && isRevisionConflict(error)) {
      note('通用设置已在其他窗口更新。草稿已保留，请重新读取后核对再保存。', 'is-error');
    } else if (saving) {
      note('未能确认通用设置保存结果。草稿已保留，请重新读取核对；没有自动重试。', 'is-error');
    } else {
      note('无法读取通用设置，请重试读取；未更改本地草稿。', 'is-error');
    }
  }
  async function request(saving) {
    if (!available() || unavailable || busy !== null || (saving && (needsRead || !baseline))) return false;
    const changes = edits(), previous = baseline;
    const patch = saving ? Object.fromEntries(switches.filter(([key]) => Object.hasOwn(previous.values, key)
      && draft[key] !== previous.values[key]).map(([key]) => [key, draft[key]])) : {};
    if (saving) for (const budget of budgets.filter(budgetDirty)) {
      if (budgetError(budget)) return false;
      const {key} = budget;
      patch[key] = draft[key] === '' ? null : Number(draft[key]);
    }
    if (saving && proxyDirty()) {
      const error = proxyError();
      if (error) { note(error, 'is-error'); return false; }
      if (hasModes()) patch.proxy_mode = draft.proxy_mode;
      if (bypassDirty()) patch.proxy_bypass = draft.proxy_bypass;
      patch.web_read_proxy = manual() ? parseNetworkProxy(draft.web_read_proxy).value : null;
    }
    if (saving && reminderPatch()) {
      const invalid = reminderError();
      if (invalid) { note(invalid, 'is-error'); return false; }
      patch.reminders = Object.fromEntries(reminders.map(([key, , label]) => [key, label ? Number(draft[key]) : draft[key]]));
    }
    if (saving && !Object.keys(patch).length) return false;
    const params = saving ? {expected_revision: previous.revision, ...patch} : {};
    const pending = {saving};
    busy = pending;
    if (saving || baseline !== null) needsRead = true;
    update(); note(saving ? '正在保存通用设置…' : '正在读取通用设置…');
    const current = () => busy === pending && available();
    try {
      const result = await rpc.host(saving ? GLOBAL_SETTINGS_SAVE : GLOBAL_SETTINGS_GET, params);
      if (!current()) return false;
      const latest = snapshot(result);
      if (saving && (latest.revision <= previous.revision
          || switches.some(([key]) => Object.hasOwn(patch, key) && latest.values[key] !== patch[key])
          || budgets.some(({key}) => Object.hasOwn(patch, key) && latest.values[key] !== draft[key])
          || (Object.hasOwn(patch, 'web_read_proxy') && latest.values.web_read_proxy !== (patch.web_read_proxy ?? ''))
          || (patch.proxy_mode && latest.values.proxy_mode !== patch.proxy_mode)
          || (Object.hasOwn(patch, 'proxy_bypass') && latest.values.proxy_bypass !== patch.proxy_bypass)
          || (patch.reminders && (latest.source !== 'global' || reminders.some(([key]) => latest.values[key] !== draft[key]))))) {
        throw new Error('保存结果与请求不符');
      }
      baseline = latest;
      // Read-back only rebases touched fields; other windows may have changed
      // other thresholds. A host without a field never receives its draft.
      const retained = saving ? changes.filter(([key]) => !Object.hasOwn(previous.values, key)) : changes;
      draft = {...latest.values, ...Object.fromEntries(retained)};
      if (latest.source === 'global') applyReminders = false;
      needsRead = false;
      if (saving) {
        const saved = patch.reminders ? '提醒设置从下一次尚未准备的主模型请求起生效。' : '';
        note('通用设置已保存。' + saved
          + (budgets.some(({key}) => Object.hasOwn(patch, key)) ? '缓存设置将在重启 PA 后生效。' : '')
          + (Object.hasOwn(patch, 'team_enabled_by_default') ? '团队默认值仅对新会话生效。' : '')
          + (Object.hasOwn(patch, 'blackboard_enabled_by_default') ? '大黑板默认值仅对新会话生效。' : '')
          + (Object.hasOwn(patch, 'ai_approval') ? 'AI 自动审批从下一模型步骤生效。' : '')
          + (Object.hasOwn(patch, 'web_read_proxy')
            ? (patch.proxy_mode ? '全局代理已切换为' + proxyLabels[patch.proxy_mode] + '，对新请求生效。'
              : patch.web_read_proxy ? '全局代理已更新，对新请求生效。' : '全局代理已清除，默认直连。')
            : ''), 'is-ok');
      } else if (hasDirty()) {
        const setting = value => value ? '开启' : '关闭';
        const actual = '新会话默认启用团队：' + setting(latest.values.team_enabled_by_default)
          + (Object.hasOwn(latest.values, 'blackboard_enabled_by_default') ? '；新会话默认启用大黑板：' + setting(latest.values.blackboard_enabled_by_default) : '')
          + (Object.hasOwn(latest.values, 'ai_approval') ? '；AI 自动审批：' + setting(latest.values.ai_approval) : '')
          + (Object.hasOwn(latest.values, 'web_read_proxy') ? '；全局代理：' + (latest.values.web_read_proxy || proxyLabels[latest.values.proxy_mode] || '直连') : '') + '。';
        const limits = budgets.filter(budgetDirty).map(({key, label}) =>
          label + '上限为' + (latest.values[key] ? latest.values[key] + ' MB' : '启动配置') + '。').join('');
        note('服务端当前：' + actual + limits + '草稿已保留，请核对后保存或放弃。', 'is-ok', {autoClearMs: 0});
      } else {
        note();
      }
      return true;
    } catch (error) {
      if (current()) handleFailure(error, saving);
      return false;
    } finally {
      if (busy === pending) { busy = null; update(); }
    }
  }
  const load = () => request(false), save = () => request(true);
  const activate = () => { if (!hasDirty() && !unavailable) return load(); };
  for (const [key, node, label] of [...switches, ...reminders]) if (node) node[label ? 'oninput' : 'onchange'] = () => {
    if (node.disabled) return;
    draft = {...draft, [key]: label ? node.value : node.checked};
    if (!needsRead) note();
    update();
  };
  if (proxyMode) proxyMode.onchange = () => {
    if (proxyMode.disabled) return;
    draft = {...draft, proxy_mode: proxyMode.value};
    if (!needsRead) note();
    update();
  };
  const budgetInputs = budgets.map(({key, input}) => [key, input]);
  for (const [field, input] of [['web_read_proxy', proxyInput], ['proxy_bypass', bypass], ...budgetInputs]) if (input) input.oninput = () => {
    if (input.disabled) return;
    draft = {...draft, [field]: input.value};
    if (!needsRead) note();
    update();
  };
  if (apply) apply.onchange = () => {
    if (apply.disabled) return;
    applyReminders = apply.checked;
    if (!needsRead) note();
    update();
  };
  if (reloadButton) reloadButton.onclick = load;
  if (saveButton) saveButton.onclick = save;
  if (discardButton) discardButton.onclick = () => {
    if (busy !== null || !hasDirty()) return;
    draft = {...baseline.values}; applyReminders = false;
    if (!needsRead) note('已放弃通用设置草稿。');
    update();
  };
  sync();
  return {sync, clear, available, hasDirty, isBusy:()=>busy!==null, activate, load, save};
}

function plain(value) { return !!value && typeof value === 'object' && !Array.isArray(value); }
function shown(value) { const text = String(value ?? ''); return text.length > 80 ? text.slice(0, 80) + '…' : text; }
function textOf(value, fallback = '') { return typeof value === 'string' ? value : value === undefined || value === null ? fallback : String(value); }
function intOf(value, fallback) {
  if (Number.isSafeInteger(value)) return value;
  if (typeof value === 'string' && /^(0|[1-9][0-9]*)$/.test(value) && Number.isSafeInteger(Number(value))) return Number(value);
  return fallback;
}
function boolOf(value, fallback) { return typeof value === 'boolean' ? value : fallback; }
function bytes(value) {
  if (typeof TextEncoder === 'function') return new TextEncoder().encode(value).length;
  return value.length;
}
function discoveryTargetKey(profile, baseUrl) {
  const protocol = textOf(profile).trim();
  const suffix = {open_ai: '/chat/completions', deep_seek: '/chat/completions',
    open_ai_responses: '/responses', anthropic_messages: '/messages'}[protocol];
  let target = textOf(baseUrl).trim().replace(/\/+$/, '');
  // Mirror the Core's inference-suffix comparison conservatively. The Core
  // remains authoritative; an unknown/malformed target can only require a key.
  if (suffix && !target.endsWith(suffix)) target += suffix;
  return protocol + '\n' + target;
}
function cleanDiscoveryText(value, maximum) {
  if (typeof value !== 'string' || value === '' || bytes(value) > maximum) return null;
  if (/[\u0000-\u001f\u007f]/.test(value)) return null;
  return value;
}
function uniqueDiscoveryId(base, used, maximum) {
  const limit = Number.isSafeInteger(maximum) && maximum > 0 ? maximum : 128;
  for (let index = 1; index <= 10000; index += 1) {
    const suffix = index === 1 ? '' : '-' + index;
    const candidate = base.slice(0, Math.max(0, limit - suffix.length)) + suffix;
    if (bytes(candidate) <= limit && candidate && ID_PATTERN.test(candidate) && !used.has(candidate)) return candidate;
  }
  throw new Error('无法在有界模型 ID 空间内加入候选');
}
// Returns only bounded, non-secret discovery metadata. Anything provider-supplied
// is treated as untrusted text; malformed rows are ignored and never echoed.
export function normalizeDiscoveryResult(result, {maxIdBytes = 128} = {}) {
  if (!plain(result)) throw new Error('provider.models.discover 响应必须是 JSON 对象');
  if (!Array.isArray(result.models)) throw new Error('provider.models.discover 响应缺少 models 列表');
  const providerId = cleanDiscoveryText(result.provider_id, 256);
  if (!providerId) throw new Error('provider.models.discover 响应 provider_id 不合法');
  const idLimit = Number.isSafeInteger(maxIdBytes) && maxIdBytes > 0 ? maxIdBytes : 128;
  const profile = cleanDiscoveryText(result.profile, 64) ?? '';
  const models = [];
  const seen = new Set();
  let invalid = 0;
  for (const raw of result.models.slice(0, DISCOVERY_MAX_MODELS)) {
    if (!plain(raw)) { invalid += 1; continue; }
    const wire = cleanDiscoveryText(raw.wire_model, 256);
    if (!wire) { invalid += 1; continue; }
    if (seen.has(wire)) continue;
    const display = cleanDiscoveryText(raw.display_name, 512) ?? wire;
    const suggested = cleanDiscoveryText(raw.suggested_id, idLimit) ?? '';
    if (!ID_PATTERN.test(suggested) || bytes(suggested) > idLimit) { invalid += 1; continue; }
    seen.add(wire);
    models.push({wire_model: wire, display_name: display, suggested_id: suggested});
  }
  if (!models.length && invalid) throw new Error('provider.models.discover 返回的模型条目不合法');
  const pages = Number.isSafeInteger(result.pages) && result.pages >= 0 && result.pages <= 64 ? result.pages : null;
  return {provider_id: providerId, profile, models,
    truncated: result.truncated === true || result.models.length > DISCOVERY_MAX_MODELS,
    pages, invalid_rows: invalid};
}
function formatJson(value) {
  try { return JSON.stringify(value ?? null, null, 2); } catch { return 'null'; }
}
function parseJsonText(value, fallback) {
  if (typeof value !== 'string' || !value.trim()) return fallback;
  try { return JSON.parse(value); } catch { throw new Error('JSON 格式不合法'); }
}
function parseHeadersText(value) {
  const parsed = parseJsonText(value, {});
  if (!plain(parsed)) throw new Error('请求头必须是 JSON 对象');
  for (const source of Object.values(parsed)) {
    if (!plain(source)) throw new Error('请求头条目必须是对象');
    const keys = Object.keys(source);
    if (keys.length !== 1 || keys[0] !== 'value_env' || typeof source.value_env !== 'string'
        || !/^[A-Za-z_][A-Za-z0-9_]{0,255}$/.test(source.value_env)) {
      throw new Error('请求头条目只能包含 value_env 环境变量名，不能保存静态值');
    }
  }
  return parsed;
}
function parseProxyText(value) {
  if (typeof value !== 'string' || !value.trim()) return null;
  let parsed;
  try { parsed = JSON.parse(value); } catch { throw new Error('代理 JSON 格式不合法'); }
  if (parsed === null) return null;
  if (!plain(parsed)) throw new Error('代理必须是 JSON 对象或 null');
  const keys = Object.keys(parsed);
  if (keys.length !== 1 || !['url', 'url_env'].includes(keys[0]) || typeof parsed[keys[0]] !== 'string') {
    throw new Error('代理条目必须且只能包含 url 或 url_env 字符串');
  }
  return parsed;
}
// The review covers references, never their environment values. Keep the
// canonical form aligned with Core's search-trust-v2 transport scope.
function searchTransportIdentity(headersText, proxyText) {
  try {
    const headers = parseHeadersText(headersText), seen = new Set(), entries = [];
    const environment = value => typeof value === 'string' && /^[A-Za-z_][A-Za-z0-9_]{0,255}$/.test(value);
    if (Object.keys(headers).length > 32) return null;
    for (const [name, source] of Object.entries(headers)) {
      const lower = name.toLowerCase();
      if (name.length > 256 || !/^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(name) || seen.has(lower)
          || ['authorization','proxy-authorization','cookie','host','content-length','transfer-encoding','connection','content-type'].includes(lower)
          || !environment(source.value_env)) return null;
      seen.add(lower); entries.push([lower, source.value_env]);
    }
    entries.sort(([left], [right]) => left < right ? -1 : left > right ? 1 : 0);
    let proxy = parseProxyText(proxyText);
    if (proxy?.url_env !== undefined) {
      if (!environment(proxy.url_env)) return null;
      proxy = {url_env:proxy.url_env};
    } else if (proxy?.url !== undefined) {
      const value = proxy.url;
      // Validate the raw URL before WHATWG normalization drops path segments.
      if (bytes(value) > 4096 || /^\p{White_Space}|\p{White_Space}$/u.test(value) || /[\p{Cc}\p{Cs}]/u.test(value)
          || value.includes('?') || value.includes('#')) return null;
      const url = new URL(value), authority = value.split('://')[1]?.split('/')[0];
      if (!['http:', 'https:'].includes(url.protocol) || !url.hostname || url.username || url.password
          || authority?.includes('@') || !['', '/'].includes(url.pathname)) return null;
      proxy = {url:url.href};
    }
    return JSON.stringify({headers:Object.fromEntries(entries), proxy});
  } catch { return null; }
}
function reviewedTransportIdentity(transport) {
  if (!plain(transport) || Object.keys(transport).length !== 2 || !plain(transport.headers)
      || !Object.hasOwn(transport, 'proxy')) return null;
  const sources = Object.fromEntries(Object.entries(transport.headers).map(([name, value]) => [name, {value_env:value}]));
  return searchTransportIdentity(JSON.stringify(sources), JSON.stringify(transport.proxy));
}
function searchReviewHelp(review) {
  if (!review) return '尚未核对可信任的搜索配置。\n请先以 Ask 保存搜索目标并重新读取，核对端点、请求头 ENV 引用和代理后再开启。';
  const headers = Object.entries(review.transport.headers).map(([name, ref]) => name + ' → ' + ref).join('；') || '无';
  const proxy = review.transport.proxy?.url_env ? 'ENV ' + review.transport.proxy.url_env : review.transport.proxy?.url || '跟随全局网络设置';
  return [
    '已保存的搜索端点：' + review.endpoint,
    '请求头 ENV 引用：' + headers,
    '代理：' + proxy,
    '',
    '开启后，该服务商的网页搜索可跳过常规审批。',
    '修改端点、请求头或服务商代理后，需要重新保存并核对。',
    'ENV 引用的实际值由服务启动环境管理，仅更换值不会取消信任。',
  ].join('\n');
}
function parseThinkingMap(value) {
  const parsed = parseJsonText(value, {});
  if (!plain(parsed)) throw new Error('thinking_level_map 必须是 JSON 对象');
  for (const mapping of Object.values(parsed)) {
    if (!plain(mapping)) throw new Error('thinking_level_map 条目必须是对象');
    for (const [key, entry] of Object.entries(mapping)) {
      if (!['thinking', 'reasoning_effort', 'anthropic_thinking'].includes(key)) throw new Error('thinking_level_map 条目包含未知字段');
      if (key === 'thinking' && entry !== null && typeof entry !== 'boolean') throw new Error('thinking_level_map.thinking 必须是布尔值或 null');
      if (key === 'reasoning_effort' && entry !== null && typeof entry !== 'string') throw new Error('thinking_level_map.reasoning_effort 必须是字符串或 null');
      if (key === 'anthropic_thinking' && entry !== null) {
        if (!plain(entry) || !['adaptive', 'enabled'].includes(entry.type)
            || Object.keys(entry).some(field => !(entry.type === 'enabled' ? ['type', 'budget_tokens'] : ['type']).includes(field))
            || (entry.type === 'enabled' && (!Number.isInteger(entry.budget_tokens) || entry.budget_tokens < 1024 || entry.budget_tokens > 4294967295))) {
          throw new Error('anthropic_thinking 必须明确选择 adaptive，或 enabled 与至少 1024 的 budget_tokens');
        }
      }
    }
  }
  return parsed;
}
// Match the structural allowlist in the Responses adapter, not a claim that
// the selected endpoint/model supports every value in it.
const RESPONSES_EFFORTS = new Set(['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max']);
function responsesContinuationEffort(mapping, level, policy) {
  if (policy?.mode === 'responses_effort') {
    // Implicit none is text mode. An explicitly mapped effort, including a
    // legacy explicit none, keeps the protected Responses request contract.
    return usableThinkingLevel(policy, level, mapping) && (mapping != null || level !== 'none');
  }
  // Older Core builds required an explicit Responses mapping.
  return mapping?.thinking == null && mapping?.anthropic_thinking == null
    && RESPONSES_EFFORTS.has(mapping?.reasoning_effort);
}

function levelList(value) {
  if (typeof value !== 'string' || !value.trim()) return [];
  return value.split(',').map(part => part.trim());
}
function emptyExtra(defaults = {}) {
  const extra = {};
  if (Object.hasOwn(defaults, 'output_tokens')) extra.output_tokens = defaults.output_tokens;
  if (Object.hasOwn(defaults, 'vision_enabled')) extra.vision_enabled = boolOf(defaults.vision_enabled, false);
  for (const field of ['responses_dynamic_tools', 'responses_configuration_updates', 'responses_unencrypted_reasoning_replay', ANTHROPIC_EMPTY_SIGNATURE]) {
    if (Object.hasOwn(defaults, field)) extra[field] = false;
  }
  return extra;
}
let generatedKey = 0;
function nextKey(prefix) { generatedKey += 1; return prefix + generatedKey; }

export function suggestedOutputTokens(contextWindow, fallbackCap = 128000) {
  const cap = Number.isSafeInteger(fallbackCap) && fallbackCap > 0 ? fallbackCap : 128000;
  const raw = String(contextWindow ?? '').trim();
  if (!/^(0|[1-9][0-9]*)$/.test(raw)) return String(cap);
  const win = Number(raw);
  if (!Number.isSafeInteger(win) || win < 1) return String(cap);
  return String(Math.min(cap, Math.max(1, Math.floor(win / 4))));
}
function modelOutputCap(model, defaults) {
  return model.max_output_tokens === '' ? intOf(defaults?.model?.max_output_tokens, 128000) : Number(model.max_output_tokens);
}
function automaticOutput(model, limits, defaults) {
  const cap = Math.min(modelOutputCap(model, defaults), limitValue(limits, 'default_output_tokens') ?? 4096);
  return model.max_output_tokens === '' ? Number(suggestedOutputTokens(model.context_window, cap)) : cap;
}

const CODING_PLANS = 'coding-plans';
const isCodingPlan = provider => provider?.plugin === CODING_PLANS;

export function emptyModelDraft(defaults = {}, id = 'model-1', key = 'm-new') {
  const d = plain(defaults) ? defaults : {};
  return {key, id, wire_model: textOf(d.wire_model), label: textOf(d.label), enabled: boolOf(d.enabled, true),
    context_window: String(intOf(d.context_window, 0)),
    max_output_tokens: '',
    vision: boolOf(d.vision, false), thinking: boolOf(d.thinking, false),
    thinking_levels: Array.isArray(d.thinking_levels) ? d.thinking_levels.filter(level => typeof level === 'string').join(', ') : '',
    default_thinking_level: textOf(d.default_thinking_level),
    thinking_level_mapText: formatJson(d.thinking_level_map ?? {}),
    tools: boolOf(d.tools, true), extra: emptyExtra(d)};
}
export function emptyProviderDraft(providerDefaults = {}, id = 'provider-1', key = 'p-new') {
  const p = plain(providerDefaults) ? providerDefaults : {};
  return {key, id, name: textOf(p.name), enabled: boolOf(p.enabled, true), profile: textOf(p.profile), plugin: textOf(p.plugin), web_search: p.web_search === true,
    base_url: textOf(p.base_url), api_key_env: textOf(p.api_key_env), api_key_file: textOf(p.api_key_file),
    connect_timeout_ms: String(intOf(p.connect_timeout_ms, 0)),
    idle_timeout_ms: String(intOf(p.idle_timeout_ms, 0)),
    total_timeout_ms: String(intOf(p.total_timeout_ms, 0)),
    headersText: formatJson(p.headers ?? {}), proxyText: formatJson(p.proxy ?? null),
    models: []};
}
function imageInputAllowed(provider, adapters) {
  const row = adapterRoute(adapters, provider.profile, provider.plugin);
  if (!row && provider.plugin && adapterPlugins(adapters, provider.profile)) return false;
  return row?.image_input ?? (provider.profile !== 'deep_seek');
}
function modelThinkingPolicy(adapters, provider, model) {
  const policy = adapterThinkingPolicy(adapters, provider.profile, provider.plugin);
  if (!isCodingPlan(provider) || policy?.mode !== 'chat_effort') return policy;
  const plan = adapterRoute(adapters, provider.profile, provider.plugin)?.plans?.find(
    item => item.base_url === provider.base_url
      && (item.model === model.wire_model || item.shared_thinking_models?.includes(model.wire_model)));
  // An unlisted model has no known defaults. Keep explicit mappings editable.
  if (!plan?.thinking_levels?.length) return {...policy, autoSeed:false};
  const allows = effort => plan.thinking_levels.includes(effort);
  return {...policy, efforts:policy.efforts.filter(allows), implicit:policy.implicit.filter(allows)};
}
function defaultModelError(provider, model, adapters) {
  if (provider.plugin && adapterPlugins(adapters, provider.profile) && !adapterRoute(adapters, provider.profile, provider.plugin)) {
    return '默认模型的预置插件未启用，请先启用插件或选择其他模型。';
  }
  if (model.extra?.vision_enabled && !imageInputAllowed(provider, adapters)) {
    return '默认模型当前调用方式不支持图片输入，请关闭视觉激活或选择其他模型。';
  }
  const level = textOf(model.default_thinking_level).trim();
  if (!level || !model.thinking || !levelList(model.thinking_levels).includes(level)) return null;
  let map;
  try { map = parseThinkingMap(model.thinking_level_mapText); } catch { return null; }
  const mapping = Object.hasOwn(map, level) ? map[level] : null;
  const policy = modelThinkingPolicy(adapters, provider, model);
  if (isCodingPlan(provider) && policy && !usableThinkingLevel(policy, level, mapping)) {
    return '当前订阅模型不支持默认思考挡位「' + shown(level) + '」。';
  }
  if (provider.profile === 'open_ai' && policy?.mode !== 'chat_effort') {
    return '当前 Core 的 OpenAI Chat Completions 不支持配置思考挡位；请清空默认思考挡位或升级 Core。';
  }
  if (provider.profile === 'open_ai_responses' && policy?.mode !== 'responses_effort'
      && !responsesContinuationEffort(mapping, level, policy)) {
    return 'Responses 默认模型的挡位「' + shown(level)
      + '」缺少有效的 reasoning_effort。请在该模型的「Responses 推理强度」表单中修正，不能用 thinking 布尔值或 anthropic_thinking。';
  }
  if (provider.profile === 'deep_seek') {
    if (policy) return usableThinkingLevel(policy, level, mapping) ? null : '当前调用方式不支持默认思考挡位「' + shown(level) + '」。';
    const builtins = ['none', 'low', 'high', 'max'];
    if (!mapping && !builtins.includes(level)) return 'DeepSeek 默认模型的自定义思考挡位须在高级模型配置中添加映射。';
    if (mapping?.reasoning_effort != null && !builtins.includes(mapping.reasoning_effort)) {
      return 'DeepSeek 默认模型的 reasoning_effort 仅支持 none、low、high、max。';
    }
  }
  return null;
}
function firstEnabledDefault(currentDraft, adapters, pendingKeys, clearCredentialKeys) {
  for (const provider of currentDraft?.providers ?? []) {
    if (provider.enabled === false || !textOf(provider.id).trim()) continue;
    if (isCodingPlan(provider)) {
      const plans = adapterRoute(adapters, provider.profile, provider.plugin)?.plans;
      if (!plans?.some(plan => plan.base_url === provider.base_url)) continue;
      if (!pendingKeys.has(provider.key) && !provider.api_key_env
          && (!provider.api_key_file || clearCredentialKeys.has(provider.key))) continue;
    }
    const model = (provider.models ?? []).find(item => item.enabled !== false
      && textOf(item.id).trim()
      && !defaultModelError(provider, item, adapters));
    if (model) return {provider_id: provider.id, model_id: model.id};
  }
  return null;
}
function searchPolicy(value) {
  return plain(value) && Object.keys(value).length === 2 && value.mode === 'allow'
    && typeof value.binding_sha256 === 'string' && /^[0-9a-f]{64}$/.test(value.binding_sha256)
    ? {mode: 'allow', binding_sha256: value.binding_sha256} : null;
}
export function fromEditableCatalog(catalog, defaults = {}) {
  if (!plain(catalog)) throw new Error('目录必须是 JSON 对象');
  if (!plain(catalog.providers)) throw new Error('目录缺少 providers 对象');
  const providerDefaults = plain(defaults?.provider) ? defaults.provider : {};
  const modelDefaults = plain(defaults?.model) ? defaults.model : {};
  const result = {default: null, providers: []};
  if (catalog.default !== null && catalog.default !== undefined) {
    if (!plain(catalog.default)) throw new Error('默认模型必须是对象或 null');
    result.default = {provider_id: textOf(catalog.default.provider_id), model_id: textOf(catalog.default.model_id)};
  }
  for (const [id, rawProvider] of Object.entries(catalog.providers)) {
    if (!plain(rawProvider)) throw new Error('服务商 条目必须是 JSON 对象');
    const provider = {key: nextKey('p'), id,
      name: textOf(rawProvider.name, textOf(providerDefaults.name)),
      enabled: boolOf(rawProvider.enabled, boolOf(providerDefaults.enabled, true)),
      profile: textOf(rawProvider.profile, textOf(providerDefaults.profile)),
      plugin: textOf(rawProvider.plugin), web_search: rawProvider.web_search === true,
      provider_version: rawProvider.provider_version, account_ref: rawProvider.account_ref,
      web_search_policy: searchPolicy(rawProvider.web_search_policy),
      base_url: textOf(rawProvider.base_url, textOf(providerDefaults.base_url)),
      api_key_env: textOf(rawProvider.api_key_env, textOf(providerDefaults.api_key_env)),
      api_key_file: textOf(rawProvider.api_key_file, textOf(providerDefaults.api_key_file)),
      connect_timeout_ms: String(intOf(rawProvider.connect_timeout_ms, intOf(providerDefaults.connect_timeout_ms, 0))),
      idle_timeout_ms: String(intOf(rawProvider.idle_timeout_ms, intOf(providerDefaults.idle_timeout_ms, 0))),
      total_timeout_ms: String(intOf(rawProvider.total_timeout_ms, intOf(providerDefaults.total_timeout_ms, 0))),
      headersText: formatJson(rawProvider.headers ?? providerDefaults.headers ?? {}),
      proxyText: formatJson(rawProvider.proxy ?? providerDefaults.proxy ?? null),
      models: []};
    const rawModels = rawProvider.models === undefined || rawProvider.models === null ? {} : rawProvider.models;
    if (!plain(rawModels)) throw new Error('服务商 的 models 必须是 JSON 对象');
    const automaticOutputs = defaults?.automatic_output_models?.[id];
    for (const [modelId, rawModel] of Object.entries(rawModels)) {
      if (!plain(rawModel)) throw new Error('模型条目必须是 JSON 对象');
      const model = {key: nextKey('m'), id: modelId,
        wire_model: textOf(rawModel.wire_model, textOf(modelDefaults.wire_model)),
        label: textOf(rawModel.label, textOf(modelDefaults.label)),
        enabled: boolOf(rawModel.enabled, boolOf(modelDefaults.enabled, true)),
        context_window: String(intOf(rawModel.context_window, intOf(modelDefaults.context_window, 0))),
        max_output_tokens: Array.isArray(automaticOutputs) && automaticOutputs.includes(modelId)
          ? '' : textOf(rawModel.max_output_tokens),
        vision: boolOf(rawModel.vision, boolOf(modelDefaults.vision, false)),
        thinking: boolOf(rawModel.thinking, boolOf(modelDefaults.thinking, false)),
        thinking_levels: Array.isArray(rawModel.thinking_levels)
          ? rawModel.thinking_levels.filter(level => typeof level === 'string').join(', ')
          : (Array.isArray(modelDefaults.thinking_levels) ? modelDefaults.thinking_levels.filter(level => typeof level === 'string').join(', ') : ''),
        default_thinking_level: textOf(Object.hasOwn(rawModel, 'default_thinking_level')
          ? rawModel.default_thinking_level : modelDefaults.default_thinking_level),
        thinking_level_mapText: formatJson(rawModel.thinking_level_map ?? modelDefaults.thinking_level_map ?? {}),
        tools: boolOf(rawModel.tools, boolOf(modelDefaults.tools, true)), extra: emptyExtra()};
      if (Object.hasOwn(rawModel, 'output_tokens')) model.extra.output_tokens = rawModel.output_tokens;
      else if (Object.hasOwn(modelDefaults, 'output_tokens')) model.extra.output_tokens = modelDefaults.output_tokens;
      if (Object.hasOwn(rawModel, 'vision_enabled')) model.extra.vision_enabled = boolOf(rawModel.vision_enabled, false);
      else if (Object.hasOwn(modelDefaults, 'vision_enabled')) model.extra.vision_enabled = boolOf(modelDefaults.vision_enabled, false);
      if (Object.hasOwn(rawModel, 'responses_dynamic_tools')) model.extra.responses_dynamic_tools = boolOf(rawModel.responses_dynamic_tools, false);
      else if (Object.hasOwn(modelDefaults, 'responses_dynamic_tools')) model.extra.responses_dynamic_tools = false;
      if (Object.hasOwn(rawModel, 'responses_configuration_updates')) model.extra.responses_configuration_updates = boolOf(rawModel.responses_configuration_updates, false);
      else if (Object.hasOwn(modelDefaults, 'responses_configuration_updates')) model.extra.responses_configuration_updates = false;
      if (Object.hasOwn(rawModel, 'responses_unencrypted_reasoning_replay')) {
        model.extra.responses_unencrypted_reasoning_replay = boolOf(rawModel.responses_unencrypted_reasoning_replay, false);
      } else if (Object.hasOwn(modelDefaults, 'responses_unencrypted_reasoning_replay')) {
        model.extra.responses_unencrypted_reasoning_replay = false;
      }
      // The model template is the support signal; do not echo the field to older Core.
      if (Object.hasOwn(modelDefaults, ANTHROPIC_EMPTY_SIGNATURE)) {
        model.extra[ANTHROPIC_EMPTY_SIGNATURE] = boolOf(rawModel[ANTHROPIC_EMPTY_SIGNATURE], false);
      }
      provider.models.push(model);
    }
    result.providers.push(provider);
  }
  return result;
}
export function toEditableCatalog(draft) {
  const catalog = {default: draft?.default
    ? {provider_id: textOf(draft.default.provider_id), model_id: textOf(draft.default.model_id)} : null,
    providers: {}};
  for (const provider of draft?.providers ?? []) {
    const models = {};
    for (const model of provider.models ?? []) {
      const mapped = {wire_model: textOf(model.wire_model), label: textOf(model.label),
        enabled: !!model.enabled, context_window: Number(model.context_window),
        vision: !!model.vision,
        thinking: !!model.thinking, thinking_levels: levelList(model.thinking_levels),
        default_thinking_level: textOf(model.default_thinking_level).trim() || null,
        thinking_level_map: parseThinkingMap(model.thinking_level_mapText), tools: !!model.tools};
      // An omitted ceiling enables Core's window-aware default. Never serialize the template as a declaration.
      if (model.max_output_tokens !== '') mapped.max_output_tokens = Number(model.max_output_tokens);
      if (Object.hasOwn(model.extra ?? {}, 'output_tokens')) mapped.output_tokens = model.extra.output_tokens;
      if (Object.hasOwn(model.extra ?? {}, 'vision_enabled')) mapped.vision_enabled = !!model.extra.vision_enabled;
      if (Object.hasOwn(model.extra ?? {}, 'responses_dynamic_tools')) mapped.responses_dynamic_tools = !!model.extra.responses_dynamic_tools;
      if (Object.hasOwn(model.extra ?? {}, 'responses_configuration_updates')) mapped.responses_configuration_updates = !!model.extra.responses_configuration_updates;
      if (Object.hasOwn(model.extra ?? {}, 'responses_unencrypted_reasoning_replay')) {
        mapped.responses_unencrypted_reasoning_replay = !!model.extra.responses_unencrypted_reasoning_replay;
      }
      if (Object.hasOwn(model.extra ?? {}, ANTHROPIC_EMPTY_SIGNATURE)) {
        mapped[ANTHROPIC_EMPTY_SIGNATURE] = !!model.extra[ANTHROPIC_EMPTY_SIGNATURE];
      }
      models[textOf(model.id)] = mapped;
    }
    catalog.providers[textOf(provider.id)] = {name: textOf(provider.name), enabled: !!provider.enabled,
      profile: provider.profile, base_url: textOf(provider.base_url),
      api_key_env: textOf(provider.api_key_env), api_key_file: textOf(provider.api_key_file),
      connect_timeout_ms: Number(provider.connect_timeout_ms),
      idle_timeout_ms: Number(provider.idle_timeout_ms),
      total_timeout_ms: Number(provider.total_timeout_ms),
      headers: parseHeadersText(provider.headersText), proxy: parseProxyText(provider.proxyText),
      models};
    const entry = catalog.providers[textOf(provider.id)];
    if (provider.plugin) entry.plugin = provider.plugin;
    if (provider.provider_version != null) entry.provider_version = provider.provider_version;
    if (provider.account_ref != null) entry.account_ref = provider.account_ref;
    if (provider.web_search) catalog.providers[textOf(provider.id)].web_search = true;
    const policy = searchPolicy(provider.web_search_policy);
    if (provider.enabled && provider.web_search && policy) catalog.providers[textOf(provider.id)].web_search_policy = policy;
  }
  return catalog;
}

function absoluteCredentialPath(value) {
  return value.startsWith('/') || /^[A-Za-z]:[\\/]/.test(value) || value.startsWith('\\\\');
}
function limitValue(limits, key) {
  const value = limits?.[key];
  return Number.isSafeInteger(value) && value > 0 ? value : null;
}
function checkInteger(value, minimum, maximum, label, errors) {
  const number = typeof value === 'string' && /^(0|[1-9][0-9]*)$/.test(value) ? Number(value) : value;
  if (!Number.isSafeInteger(number) || number < minimum || (maximum !== null && number > maximum)) {
    errors.push(label + ' 必须是 ' + minimum + (maximum !== null ? '–' + maximum : ' 以上') + ' 的整数');
  }
}
function validBaseUrl(value, maximum = null) {
  if (typeof value !== 'string' || !value || (maximum !== null && bytes(value) > maximum) || value.trim() !== value
      || /[\u0000-\u001f\u007f]/.test(value)) return false;
  let url;
  try { url = new URL(value); } catch { return false; }
  const authority = value.split('://')[1]?.split('/')[0] ?? '';
  return ['http:', 'https:'].includes(url.protocol) && !!url.hostname
    && !url.username && !url.password && !url.search && !url.hash && !authority.includes('@');
}
function validLabel(value, maximum = null) {
  return typeof value === 'string' && (maximum === null || bytes(value) <= maximum) && !/[\u0000-\u001f\u007f]/.test(value);
}

function samePluginMapping(mapping, prior) {
  // No mapping uses the level ID as the implicit effort. An explicit empty mapping does not.
  if (!mapping || !prior) return mapping === prior;
  return (mapping.thinking ?? null) === (prior.thinking ?? null)
    && (mapping.reasoning_effort ?? null) === (prior.reasoning_effort ?? null);
}

export function validateDraft(draft, limits = null, adapters = null, saved = null, defaults = null) {
  const errors = [];
  const maxProviders = limitValue(limits, 'max_providers');
  const maxModels = limitValue(limits, 'max_models');
  const maxIdBytes = limitValue(limits, 'max_id_bytes');
  const maxLabelBytes = limitValue(limits, 'max_label_bytes');
  const maxBaseUrlBytes = limitValue(limits, 'max_base_url_bytes');
  const maxKeyFileBytes = limitValue(limits, 'max_api_key_file_bytes');
  const maxTimeoutMs = limitValue(limits, 'max_timeout_ms');
  const maxTokens = limitValue(limits, 'max_tokens');
  const maxLevels = limitValue(limits, 'max_levels');
  if (!plain(draft) || !Array.isArray(draft.providers)) return ['设置数据尚未加载'];
  if (maxProviders !== null && draft.providers.length > maxProviders) errors.push('服务商 数量不能超过 Core 上限 ' + maxProviders);
  if (draft.providers.filter(p => p.enabled && p.web_search).length > 1) errors.push('网页搜索只能启用一个服务商');
  const providerIds = new Set();
  let totalModels = 0;
  for (const provider of draft.providers) {
    const label = '服务商「' + shown(provider.id || provider.name || '未命名') + '」';
    const plugins = adapterPlugins(adapters, provider.profile);
    const savedProvider = saved?.providers.find(item => item.id === provider.id);
    const previous = savedProvider?.enabled && savedProvider.profile === provider.profile ? savedProvider : null;
    const missingPlugin = plugins && provider.plugin && !plugins.some(row => row.id === provider.plugin);
    if (isOpenAiOAuth(provider) && (provider.provider_version !== 2 || !validAccount(provider.account_ref))) {
      errors.push(label + ' 请先登录 ChatGPT 并选择账号');
    }
    if (typeof provider.id !== 'string' || !provider.id) errors.push('服务商 ID 不能为空');
    else if (!ID_PATTERN.test(provider.id)) errors.push(label + '的服务商 ID 只能包含字母、数字、点、下划线或连字符');
    else if (maxIdBytes !== null && bytes(provider.id) > maxIdBytes) errors.push(label + '的服务商 ID 超过 Core 上限 ' + maxIdBytes + ' 字节');
    else if (providerIds.has(provider.id)) errors.push(label + '的服务商 ID 重复');
    else providerIds.add(provider.id);
    if (!plugins) {
      if (provider.plugin && provider.plugin !== 'deepseek') errors.push(label + ' 的预置插件不受支持');
      if ((provider.plugin || provider.web_search) && provider.profile !== 'deep_seek') errors.push(label + ' 的 DeepSeek 预置插件和搜索需要 deep_seek 协议');
    } else if (provider.enabled) {
      if (missingPlugin && provider.plugin !== previous?.plugin) {
        errors.push(label + ' 的预置插件未启用或不支持当前协议');
      }
      if (provider.web_search && (!previous?.web_search || previous.plugin !== provider.plugin)
          && !searchRoutes(plugins, provider.profile, provider.plugin).some(row => row.web_search === true)) {
        errors.push(label + ' 当前没有可用的网页搜索插件');
      }
    }
    if (!validLabel(provider.name, maxLabelBytes)) errors.push(label + ' 名称超过 Core 上限或包含控制字符');
    if (!validBaseUrl(provider.base_url, maxBaseUrlBytes)) errors.push(label + '的接口地址必须是以 http:// 或 https:// 开头的绝对地址，且不能包含用户名、密码、查询串或片段');
    if (typeof provider.api_key_env !== 'string') errors.push(label + ' 的 API 密钥 环境变量名必须是字符串');
    else if (provider.api_key_env !== '' && (!ENV_PATTERN.test(provider.api_key_env)
        || bytes(provider.api_key_env) > MAX_ENV_NAME)) errors.push(label + ' 的 API 密钥 环境变量名只能包含字母、数字和下划线，不能以数字开头；可留空改用文件（本页只保存变量名）');
    const apiKeyFile = provider.api_key_file === undefined || provider.api_key_file === null ? '' : provider.api_key_file;
    if (typeof apiKeyFile !== 'string') errors.push(label + ' 的 API 密钥 文件路径必须是字符串');
    else if (apiKeyFile !== '') {
      if (!apiKeyFile.trim()) errors.push(label + ' 的 API 密钥 文件路径不能只包含空白');
      if (/[\u0000-\u001f\u007f]/.test(apiKeyFile)) errors.push(label + ' 的 API 密钥 文件路径不能包含控制字符');
      if (!absoluteCredentialPath(apiKeyFile)) errors.push(label + ' 的 API 密钥 文件路径必须是绝对路径（可留空；不检查文件是否存在或权限）');
      if (maxKeyFileBytes !== null && bytes(apiKeyFile) > maxKeyFileBytes) errors.push(label + ' 的 API 密钥 文件路径不能超过 Core 上限 ' + maxKeyFileBytes + ' 字节');
    }
    for (const field of ['connect_timeout_ms', 'idle_timeout_ms', 'total_timeout_ms']) {
      checkInteger(provider[field], 1, maxTimeoutMs, label + ' 的 ' + field, errors);
    }
    try { parseHeadersText(provider.headersText); } catch { errors.push(label + ' 的请求头 JSON 不合法（每个条目只能包含有效的 value_env 环境变量名）'); }
    try { parseProxyText(provider.proxyText); } catch { errors.push(label + ' 的代理 JSON 不合法（只能包含 url 或 url_env，或为 null）'); }
    if (!Array.isArray(provider.models)) { errors.push(label + ' 的模型列表不合法'); continue; }
    totalModels += provider.models.length;
    const modelIds = new Set();
    for (const model of provider.models) {
      const modelLabel = label + ' 的模型「' + shown(model.id || model.wire_model || '未命名') + '」';
      if (typeof model.id !== 'string' || !model.id) errors.push(modelLabel + ' 的模型 ID 不能为空');
      else if (!ID_PATTERN.test(model.id)) errors.push(modelLabel + ' 的模型 ID 只能包含字母、数字、点、下划线或连字符');
      else if (maxIdBytes !== null && bytes(model.id) > maxIdBytes) errors.push(modelLabel + ' 的模型 ID 超过 Core 上限 ' + maxIdBytes + ' 字节');
      else if (modelIds.has(model.id)) errors.push(modelLabel + ' 的模型 ID 重复');
      else modelIds.add(model.id);
      if (typeof model.wire_model !== 'string' || model.wire_model === '') errors.push(modelLabel + ' 的 wire_model 不能为空');
      if (!validLabel(model.label, maxLabelBytes)) errors.push(modelLabel + ' 的 label 超过 Core 上限或包含控制字符');
      checkInteger(model.context_window, 1, maxTokens, modelLabel + ' 的 context_window', errors);
      if (model.max_output_tokens !== '') checkInteger(model.max_output_tokens, 1, maxTokens, modelLabel + ' 的 max_output_tokens', errors);
      const extra = model.extra ?? {};
      const thinkingPolicy = modelThinkingPolicy(adapters, provider, model);
      const pluginModel = plugins && provider.plugin && provider.enabled && model.enabled;
      const original = pluginModel && previous?.plugin === provider.plugin
        ? previous.models.find(item => item.enabled && item.id === model.id) : null;
      if (pluginModel && missingPlugin && previous?.plugin === provider.plugin && !original) {
        errors.push(modelLabel + ' 的预置插件未启用，无法启用该模型。');
      }
      if (Object.hasOwn(extra, 'output_tokens') && extra.output_tokens !== null) {
        const maximum = modelOutputCap(model, defaults);
        checkInteger(extra.output_tokens, 1, Number.isSafeInteger(maximum) && maximum > 0 ? maximum : maxTokens,
          modelLabel + ' 的 output_tokens', errors);
      }
      const maxOutput = extra.output_tokens ?? automaticOutput(model, limits, defaults);
      if (Number(model.context_window) <= maxOutput + COMPACTION_FIXED_WIRE_MARGIN) {
        const prior = savedProvider?.models.find(item => item.id === model.id);
        if (!prior || prior.context_window !== model.context_window
            || (prior.extra?.output_tokens ?? automaticOutput(prior, limits, defaults)) !== maxOutput) {
          errors.push(modelLabel + ' 的输出预算未留出输入空间，请降低输出词元预算或增大上下文窗口');
        }
      }
      if (extra.vision_enabled === true && !model.vision) errors.push(modelLabel + ' 设置了 vision_enabled，但未声明 vision');
      if (pluginModel && extra.vision_enabled && !original?.extra?.vision_enabled && !imageInputAllowed(provider, adapters)) {
        errors.push(modelLabel + ' 当前调用方式不支持图片输入，请关闭视觉激活。');
      }
      if (Object.hasOwn(extra, 'responses_dynamic_tools') && typeof extra.responses_dynamic_tools !== 'boolean') {
        errors.push(modelLabel + ' 的 Responses 动态工具开关必须是布尔值');
      }
      if (extra.responses_dynamic_tools === true && provider.profile !== 'open_ai_responses') {
        errors.push(modelLabel + ' 的动态工具续接需要 open_ai_responses 协议');
      }
      if (Object.hasOwn(extra, 'responses_configuration_updates') && typeof extra.responses_configuration_updates !== 'boolean') {
        errors.push(modelLabel + ' 的 Responses 思考挡位续接开关必须是布尔值');
      }
      if (extra.responses_configuration_updates === true && provider.profile !== 'open_ai_responses') {
        errors.push(modelLabel + ' 的思考挡位续接需要 open_ai_responses 协议');
      }
      if (Object.hasOwn(extra, 'responses_unencrypted_reasoning_replay') && typeof extra.responses_unencrypted_reasoning_replay !== 'boolean') {
        errors.push(modelLabel + ' 的 Responses 未加密推理回放开关必须是布尔值');
      }
      if (extra.responses_unencrypted_reasoning_replay === true && provider.profile !== 'open_ai_responses') {
        errors.push(modelLabel + ' 的未加密推理回放需要 open_ai_responses 协议；请关闭该开关或切回 Responses');
      }
      if (Object.hasOwn(extra, ANTHROPIC_EMPTY_SIGNATURE) && typeof extra[ANTHROPIC_EMPTY_SIGNATURE] !== 'boolean') {
        errors.push(modelLabel + ' 的 Anthropic 空签名回放开关必须是布尔值');
      }
      if (extra[ANTHROPIC_EMPTY_SIGNATURE] === true && provider.profile !== 'anthropic_messages') {
        errors.push(modelLabel + ' 的空签名回放需要 anthropic_messages 协议；请关闭该开关或切回 Anthropic Messages');
      }
      const levels = levelList(model.thinking_levels);
      if (typeof model.thinking_levels !== 'string') errors.push(modelLabel + ' 的 thinking_levels 必须是逗号分隔文本');
      else if (model.thinking_levels.trim()) {
        if (levels.some(level => !level)) errors.push(modelLabel + ' 的 thinking_levels 不能包含空项');
        else if (maxLevels !== null && levels.length > maxLevels) errors.push(modelLabel + ' 的 thinking_levels 不能超过 Core 上限 ' + maxLevels + ' 项');
        else {
          const seen = new Set();
          for (const level of levels) {
            if (!ID_PATTERN.test(level)) errors.push(modelLabel + ' 的 thinking_levels 包含不合法的挡位「' + shown(level) + '」');
            else if (seen.has(level)) errors.push(modelLabel + ' 的 thinking_levels 包含重复挡位「' + shown(level) + '」');
            else seen.add(level);
          }
        }
      }
      let map = null;
      try { map = parseThinkingMap(model.thinking_level_mapText); }
      catch { errors.push(modelLabel + (thinkingPolicy ? ' 的思考挡位配置无效，请检查模式及思考预算。' : ' 的 thinking_level_map JSON 不合法')); }
      if (map) {
        for (const [level, mapping] of Object.entries(map)) {
          if (!levels.includes(level)) errors.push(modelLabel + ' 的 thinking_level_map 包含未知挡位「' + shown(level) + '」');
          if (mapping.reasoning_effort != null && !ID_PATTERN.test(mapping.reasoning_effort)) {
            errors.push(modelLabel + ' 的 thinking_level_map 中「' + shown(level) + '」的 reasoning_effort 不合法');
          }
          if (mapping.anthropic_thinking != null && provider.profile !== 'anthropic_messages') {
            errors.push(modelLabel + ' 的 anthropic_thinking 需要 anthropic_messages 协议');
          }
          if (provider.profile === 'anthropic_messages') {
            if (mapping.thinking != null || (mapping.reasoning_effort != null
                && !['low', 'medium', 'high', 'xhigh', 'max'].includes(mapping.reasoning_effort))) {
              errors.push(modelLabel + ' 的 Anthropic 思考映射不接受 thinking 布尔值或该 effort');
            }
            if (mapping.anthropic_thinking?.type === 'enabled' && mapping.anthropic_thinking.budget_tokens >= maxOutput) {
              errors.push(modelLabel + ' 的 Anthropic 思考预算必须小于实际输出预算');
            }
          }
        }
      }
      const defaultLevel = textOf(model.default_thinking_level).trim();
      const checkThinking = plugins && provider.plugin ? pluginModel : thinkingPolicy && thinkingPolicy.mode !== 'unsupported';
      if (map && model.thinking && checkThinking) {
        // A plugin can lose capabilities. Keep untouched levels, and allow individual removals.
        const sameTarget = !isCodingPlan(provider) || (previous?.base_url === provider.base_url && original?.wire_model === model.wire_model);
        const existing = sameTarget && original?.thinking ? levelList(original.thinking_levels) : [];
        const oldMap = original?.thinking ? parseJsonText(original.thinking_level_mapText, {}) : {};
        const incomplete = levels.filter(level => {
          const mapping = Object.hasOwn(map, level) ? map[level] : null;
          const prior = Object.hasOwn(oldMap, level) ? oldMap[level] : null;
          if (existing.includes(level) && (level !== defaultLevel || level === original.default_thinking_level)
              && samePluginMapping(mapping, prior)) return false;
          return !thinkingPolicy || !usableThinkingLevel(thinkingPolicy, level, mapping, maxOutput);
        });
        if (incomplete.length) errors.push(modelLabel + ' 的挡位「' + incomplete.map(shown).join('、') + '」'
          + (missingPlugin ? '需要先启用预置插件才能添加或修改。' : '尚未配置有效的协议选项，请在模型卡修正或移除这些挡位。'));
      }
      if (defaultLevel && !levels.includes(defaultLevel)) errors.push(modelLabel + ' 的 default_thinking_level 必须包含在 thinking_levels 中');
      if (defaultLevel && provider.profile === 'anthropic_messages' && !map?.[defaultLevel]?.anthropic_thinking) {
        errors.push(modelLabel + ' 的选中挡位必须明确配置 anthropic_thinking 模式');
      }
      const defaultMapping = map && Object.hasOwn(map, defaultLevel) ? map[defaultLevel] : null;
      if (extra.responses_dynamic_tools === true && (!model.thinking || !defaultLevel
          || !responsesContinuationEffort(defaultMapping, defaultLevel, thinkingPolicy))) {
        errors.push(modelLabel + ' 的动态工具续接需要选择映射了 reasoning_effort 的思考挡位');
      }
      if (extra.responses_configuration_updates === true && (!model.thinking || !defaultLevel
          || !responsesContinuationEffort(defaultMapping, defaultLevel, thinkingPolicy))) {
        errors.push(modelLabel + ' 的思考挡位续接需要选择映射了 reasoning_effort 的思考挡位');
      }
      if (!model.thinking && (levels.length || defaultLevel || (map && Object.keys(map).length))) {
        errors.push(modelLabel + ' 未声明 thinking，不能设置思考挡位或映射');
      }
    }
  }
  if (maxModels !== null && totalModels > maxModels) errors.push('模型总数不能超过 Core 上限 ' + maxModels);
  if (draft.default) {
    const providerId = textOf(draft.default.provider_id);
    const modelId = textOf(draft.default.model_id);
    if (providerId || modelId) {
      if (!providerId || !modelId) errors.push('默认模型必须同时选择服务商和模型（或留空表示不指定）');
      else {
        const provider = draft.providers.find(item => item.id === providerId);
        const model = provider?.models?.find(item => item.id === modelId);
        if (!provider || !model) errors.push('默认模型引用了不存在的服务商 / 模型');
        else if (!provider.enabled || !model.enabled) errors.push('默认模型必须指向启用的服务商和模型');
        else if (!(provider.plugin && adapterPlugins(adapters, provider.profile)
            && saved?.default?.provider_id === providerId && saved?.default?.model_id === modelId)) {
          const defaultError = defaultModelError(provider, model, adapters);
          if (defaultError) errors.push(defaultError);
        }
      }
    }
  }
  return errors;
}

// Only allowlisted Core reason codes reach the page. Never render a raw
// error or data value from a request that may have included write-only keys.
function providerSaveError(error) {
  const reason = typeof error?.data?.code === 'string' ? error.data.code : '';
  const rejected = '；本次未保存，本地草稿保留。修正后可再次保存，不会自动重试。';
  const checkFirst = '；无法确认是否已保存。本地草稿保留，请先备份非密钥修改，再点“重新读取”核对，切勿直接重试。';
  if (isRevisionConflict(error)) return '设置已在其他窗口更新，请重新读取后再保存；本地服务商草稿保留，不会自动覆盖。';
  if (error?.code === -32020) {
    const hints = {
      selection_disabled: '默认模型必须指向启用的服务商和模型',
      unknown_provider: '默认模型引用的服务商不存在，请重新选择',
      unknown_model: '默认模型引用的模型不存在，请重新选择',
      chat_vision_configuration: '模型启用了当前调用方式不支持的视觉输入，请关闭视觉激活或更换默认模型',
      provider_plugin_unavailable: '预置插件当前不可用，请启用插件或切回内置适配',
      invalid_plan_endpoint: '订阅地址与套餐不匹配，请重新选择编程订阅',
      missing_plan_key: '请为默认模型填写订阅密钥，或更换默认模型',
      provider_plugin_web_search: '当前协议没有可用的网页搜索插件，请检查插件或关闭网页搜索',
      provider_plugin_thinking_level: '插件不支持所选思考挡位，请检查挡位映射和默认挡位',
      openai_reasoning_configuration: 'Chat Completions 只接受受支持的推理强度，请修正默认挡位的映射。',
      openai_responses_reasoning_configuration: 'Responses 思考挡位须映射 reasoning_effort，不能填 thinking 布尔值或 anthropic_thinking',
      responses_unencrypted_reasoning_replay_configuration: '未加密推理回放仅支持 OpenAI Responses 协议；请关闭该开关或切回 Responses',
      anthropic_messages_reasoning_configuration: 'Anthropic 思考挡位须映射 anthropic_thinking 模式，并与输出预算匹配',
      anthropic_allow_empty_signature_configuration: '空签名回放仅支持 Anthropic Messages 协议；请关闭该开关或切回 Anthropic Messages',
      unmapped_thinking_level: '默认思考挡位缺少协议映射，请检查模型的高级配置',
      deepseek_thinking_mapping: 'DeepSeek 思考挡位映射无效，请检查 thinking 和 reasoning_effort',
      invalid_base_url: '请检查服务商的接口地址格式（不可包含认证信息）',
      invalid_timeout: '请检查 服务商 超时是否在允许范围内',
      multiple_search_providers: '请只启用一个网页搜索 服务商',
      search_policy_binding_mismatch: '网页搜索授权与当前配置不匹配，请重新核对授权目标',
    };
    return '服务端拒绝保存服务商配置：' + (Object.hasOwn(hints, reason) ? hints[reason] : '请核对默认模型及其协议配置') + rejected;
  }
  if (error?.code === -32602) return (reason === 'provider_credentials_invalid'
    ? '服务端拒绝凭据：请检查 API 密钥格式，并确认未同时选择替换和清除密钥'
    : '服务端拒绝请求参数：请检查字段类型；若刚修改搜索授权，请重新读取后确认授权') + rejected;
  if (error?.code === -32030 && error?.message === 'provider settings could not be persisted') {
    return '服务端无法写入服务商设置；请让管理员检查设置目录的权限和磁盘空间。本地草稿保留，不会自动重试。';
  }
  if (error?.code === -32030 && error?.message === 'provider settings revision is unavailable') {
    return '服务端无法读取设置修订；本次未保存。请让管理员检查设置文件，修复后重新读取。';
  }
  if (error?.code === -32030) return '服务端存储未能确认保存结果，请联系管理员检查 Core 状态' + checkFirst;
  if (error?.code === -32012) return 'Core 尚不能处理服务商设置；请让管理员确认工作区和 Core 状态。本地草稿保留，不会自动重试。';
  if (error?.status === 401 || error?.status === 403) return '工作台拒绝访问，请确认登录状态和工作台地址' + checkFirst;
  if (error?.status === 503 || error?.status === 429) return '工作台或 Core Bridge 暂不可用（HTTP ' + error.status + '）' + checkFirst;
  if (error?.name === 'TypeError' || error?.name === 'AbortError') return '网络请求失败或已超时' + checkFirst;
  if (error?.code === 'timeout' || error?.message === '请求超时，请刷新核对结果') return '保存请求已超时' + checkFirst;
  return '未收到可确认的服务商保存结果' + checkFirst;
}

function fallbackOnError(error, target) {
  status(target, String(error?.message ?? error).slice(0, 700) + '；没有自动重试。', 'is-error');
}

export function scrollTabIntoStrip(strip, button) {
  if (!strip || !button || strip.hidden || button.hidden) return false;
  if (typeof strip.getBoundingClientRect !== 'function' || typeof button.getBoundingClientRect !== 'function') return false;
  const bounds = strip.getBoundingClientRect(), target = button.getBoundingClientRect();
  if (!target.width) return false;
  if (target.left < bounds.left) strip.scrollLeft -= bounds.left - target.left;
  else if (target.right > bounds.right) strip.scrollLeft += target.right - bounds.right;
  else return false;
  return true;
}
export function createSettingsView(state, {rpc, refreshCatalog = () => {}, onProviderPluginsChanged = () => {}, onOAuthChanged, onChange = () => {}, onError = fallbackOnError, listWorkbenchArchives, openArchiveManagement, changeArchive, probeProvider = null, canProbeProvider = () => false} = {}) {
  let draft = null, loaded = false, dirty = false, busy = null, source = null, sourceFile = null;
  let requestSequence = 0, pluginRefreshSequence = 0, activeTab = 'provider', providerRevision = null, hasOpened = false;
  let credentialStates = {}, providerWarnings = [];
  let credentialsSupported = false, baseline = null, providerRefreshRequired = false;
  let providerDefaults = null, providerLimits = null, adapterCapabilities = null;
  let savedProviderTargets = new Map();
  let savedSearchReview = null;
  let searchPolicySupported = false;
  let discovery = null, discoveryGeneration = 0, autoDiscoveryGeneration = 0;
  let lastDiscoveryCapability = modelDiscoverySupported(state);
  let lastAuthCapability = hasGlobalOrScopedCapability(state, 'provider.auth');
  let lastMcpRefreshCapability = mcpRefreshSupported(state);
  let lastConnectionEpoch = Number.isSafeInteger(state.connectionEpoch) ? state.connectionEpoch : 0;
  let lastSystemSignature = null;
  const pendingKeys = new Map(), clearCredentialKeys = new Set(), newProviderKeys = new Map();
  const CREDENTIAL_STATE_LABELS = Object.freeze({configured:'读取时凭据可用',missing:'读取时缺少凭据',unreadable:'读取时凭据文件不可读/权限不符',not_referenced:'读取时未引用凭据'});
  const collapsedProviders = new Set(), collapsedModels = new Set(), deletedProviders = [], probeStates = new Map();
  const providerViews = new Map(), modelViews = new Map(), modelPanes = new Map();
  const automaticModelIds = new WeakSet(), pausedThinking = new WeakMap();
  let railProviderKey = null;
  const doc = globalThis.document;
  const settingsScrollBody = () => doc?.querySelector?.('#settings-dialog > .settings-body');
  const callGlobalOrScoped = (method, params, timeout) => callGlobalOrScopedRpc(state, rpc, method, params, timeout, SETTINGS_CAPABILITIES);
  const oauth = createOpenAiOAuth({doc, state, rpc, discover: openDiscovery, busy: () => !!busy, onOAuthChanged,
    changed(provider) { syncCredentialDot(provider); recomputeDirty(); }});
  function oauthAvailable() {
    return hasGlobalOrScopedCapability(state, 'provider.auth')
      && adapterPlugins(adapterCapabilities, 'open_ai')?.some(row => row.id === OPENAI_OAUTH);
  }
  function discoveryPlan(provider) {
    if (!isCodingPlan(provider)) return null;
    return adapterRoute(adapterCapabilities, provider.profile, provider.plugin)?.plans
      ?.find(plan => plan.base_url === provider.base_url && ['anthropic_messages', 'open_ai', 'opencode_go'].includes(plan.model_discovery?.protocol));
  }
  function canDiscover(provider) {
    return isOpenAiOAuth(provider) ? oauthAvailable() && oauth.connected(provider)
      : modelDiscoverySupported(state) && (provider?.provider_version !== 2 || !!discoveryPlan(provider));
  }
  function systemRenderSignature() {
    const workspaceDir = typeof state.workspaceLifecycle?.workspace_dir === 'string'
      ? state.workspaceLifecycle.workspace_dir : '';
    return JSON.stringify([
      workspaceDir,
      displayedHarnessCapabilities(state),
      Boolean(state.workspaceLifecycleLoading),
      Boolean(state.workbench),
      state.workspaceId ?? null,
    ]);
  }
  let harness, mcp, ingress, pluginStatus, pluginManager;
  let detachGraphics;
  const workspaceLifecycle = createWorkspaceLifecycle(state, {rpc, onChange});
  const archive = createWorkspaceArchive({available:archiveAvailable,
    active:() => isOpen() && activeTab === 'archive',
    scope:() => JSON.stringify([state.connectionEpoch,state.workbench,state.workspaceId,state.workspaceLifecycle?.lifecycle]),
    list:() => state.workbench ? listWorkbenchArchives() : workspaceLifecycle.listArchived(),
    openManagement:openArchiveManagement, changeArchive});
  const globalSettings = createGlobalSettingsView(state, {rpc, onAuthError: onError,
    onChange: () => {renderDirty(); syncButtons();}});

  function isOpen() { const dialog = $('settings-dialog'); return !!dialog && dialog.open === true; }
  function providerEpoch() { return Number.isSafeInteger(state.connectionEpoch) ? state.connectionEpoch : 0; }
  function providerRequest() {
    const epoch = providerEpoch();
    if (lastConnectionEpoch === null) lastConnectionEpoch = epoch;
    return {sequence: ++requestSequence, epoch};
  }
  function current(request) {
    return request.sequence === requestSequence && request.epoch === providerEpoch() && state.authenticated;
  }
  function needsWorkspace() { return state.workbench && !state.workspaceId; }
  function supported() { return settingsSupported(state); }
  function harnessAvailable() { return harnessSupported(state); }
  function canWriteHarnessTab() {
    return activeTab !== 'system' && (activeTab !== 'runtime' || (isOpen() && harness?.isRuntimeUnlocked()));
  }
  function canResetHarnessTab() {
    return activeTab === 'runtime' && isOpen() && harness?.isRuntimeUnlocked();
  }
  function mcpAvailable() { return mcpSupported(state); }
  function ingressAvailable() { return ingressSupported(state); }
  function archiveAvailable() {
    return state.authenticated && (state.workbench ? typeof listWorkbenchArchives === 'function' : workspaceLifecycleSupported(state));
  }
  function tabVisible(tab) { return isOpen() && activeTab === tab && availableTabs().includes(tab); }
  function panelReady(tab) {
    if (tab === 'mcp') return !!mcp;
    if (tab === 'ingress') return !!(ingress && pluginStatus && pluginManager);
    return !HARNESS_TABS.includes(tab) || !!harness;
  }
  async function withVisiblePanel(tab, action) {
    if (!tabVisible(tab)) return false;
    if (!panelReady(tab)) {
      const title = TAB_TITLES[tab];
      status('settings-status', '正在加载' + title + '…');
      const modules = await Promise.all([
        tab === 'mcp' ? import('./mcp-settings.mjs') : import('./harness-settings.mjs'),
        tab === 'ingress' ? import('./plugin-status.mjs') : null,
        tab === 'ingress' ? import('./plugin-manager.mjs') : null,
      ]).catch(() => null);
      if (!tabVisible(tab)) return false;
      if (!modules) {
        status('settings-status', title + '界面加载失败，请刷新页面后重试。', 'is-error');
        return false;
      }
      if (!panelReady(tab)) {
        const [view, plugin, manager] = modules;
        const options = {rpc, onError, onDirty: renderDirty, onBusyChange: syncButtons};
        if (tab === 'mcp') {
          mcp = view.createMcpSettingsView(state, {...options, onStatus: (text, kind, opts) => {
            if (activeTab === 'mcp') status('settings-status', text, kind, opts);
          }});
        } else if (tab === 'ingress') {
          ingress = view.createIngressView(state, {...options, onStatus: (text, kind, opts) => {
            if (activeTab === 'ingress') status('settings-status', text, kind, opts);
          }});
          pluginStatus = plugin.createPluginStatusView(state, {rpc});
          pluginManager = manager.createPluginManagerView(state, {
            rpc,
            onDraftChange: renderDirty,
            onOpenProviderSettings: () => selectTab('provider'),
            onPluginsChanged: enabledProviderIds => {
              onProviderPluginsChanged();
              void refreshPluginCapabilities(enabledProviderIds);
            },
          });
        } else harness = view.createHarnessView(state, {...options,
          onRender: () => { lastSystemSignature = systemRenderSignature(); }});
        status('settings-status', '');
        renderTabs();
      }
    }
    return action();
  }
  function pluginStatusAvailable() { return !needsWorkspace() && pluginStatusSupported(state); }
  function pluginManagerAvailable() { return pluginRegistrySupported(state); }
  function ensureSupported() {
    if (!state.authenticated) { status('settings-status', '请先登录后再打开设置。', 'is-error'); return false; }
    if (!supported()) { status('settings-status', '服务端未声明 provider.settings.get/save/reset 能力，设置页不可用。', 'is-error'); return false; }
    return true;
  }
  function effectiveSource() {
    if (source === 'settings') return '本地设置文件';
    if (source === 'config') return '服务端启动配置';
    if (typeof source === 'string' && source) return shown(source).slice(0, 40);
    return '内存草稿';
  }
  function renderSource() {
    const node = $('settings-source'); if (!node) return;
    if (!loaded && !draft) { node.textContent = '—'; return; }
    const parts = ['当前编辑来源：' + effectiveSource()];
    if (typeof sourceFile === 'string' && /^[A-Za-z0-9._-]{1,120}$/.test(sourceFile)) parts.push('文件：' + sourceFile);
    node.textContent = parts.join(' · ');
  }
  function renderDirty() { updateDirtyLine(); }
  function updateDirtyLine() {
    const unsaved = {global: globalSettings.hasDirty(), provider: !!(loaded && dirty), ingress: !!(ingress?.isDirty() || pluginManager?.isDirty()), mcp: mcp?.isDirty() ?? false};
    const changed = harness?.dirtyTabs() ?? [];
    for (const tab of ['runtime','prompts','tools']) unsaved[tab] = changed.includes(tab);
    for (const [tab, value] of Object.entries(unsaved)) $('settings-tab-' + tab)?.setAttribute('data-dirty', String(value));
    for (const option of $('settings-narrow-tab')?.options ?? []) {
      setText(option,TAB_TITLES[option.value] + (unsaved[option.value] ? ' · 未保存' : ''));
    }
    const discard = $('settings-discard');
    if (discard) { discard.hidden = activeTab === 'global' || !hasWorkspaceDirty(); discard.disabled = settingsBusy(); }
    const node = $('settings-dirty'); if (!node) return;
    if (activeTab === 'provider') {
      node.textContent = providerRefreshRequired ? '服务商保存结果或目录尚未确认；请重新读取后再写入。' : !loaded ? '' : dirty ? '有未保存修改' : '已同步';
    } else if (activeTab === 'mcp') {
      node.textContent = mcp?.hasRevisionConflict()
        ? '配置已在外部变更，请重新读取后再写入。'
        : mcp?.isLoaded() ? (mcp.isDirty() ? '有未保存修改' : '已同步') : '';
    } else if (activeTab === 'ingress') {
      node.textContent = pluginManager?.isDirty() ? '插件配置有未保存修改' : ingress?.isLoaded() ? (ingress.isDirty() ? '有未保存修改（重启生效）' : '已同步') : '';
    } else if (activeTab === 'archive' || activeTab === 'global' || activeTab === 'about') {
      node.textContent = '';
    } else if (harnessAvailable()) {
      const saving = harness?.dirtyTabs({saving:true}) ?? [];
      const messages = saving.length ? ['待保存 · ' + saving.map(key => TAB_TITLES[key]).join('、')] : [];
      if (changed.length > saving.length) messages.push('运行参数已锁定，草稿保留');
      node.textContent = harness?.isLoaded() ? messages.join(' · ') || '已同步' : '';
    } else node.textContent = '';
    if (node.dataset) node.dataset.state = node.textContent === '已同步' ? 'clean' : '';
  }
  function syncButtons() {
    const discard = $('settings-discard');
    if (discard) discard.disabled = settingsBusy();
    const useProvider = activeTab === 'provider' && supported();
    const useMcp = activeTab === 'mcp' && mcpAvailable();
    const useIngress = activeTab === 'ingress' && ingressAvailable();
    const useHarness = HARNESS_TABS.includes(activeTab) && harnessAvailable();
    const panelOwnedActions = activeTab === 'global' || activeTab === 'archive' || activeTab === 'about'
      || (activeTab === 'ingress' && !ingressAvailable());
    const footerStatus = $('settings-status');
    if (footerStatus) footerStatus.hidden = panelOwnedActions && panelReady(activeTab);
    const labels = {provider: '保存服务商', ingress: '保存插件', mcp: '保存 MCP 服务', system: '系统只读'};
    const resetLabels = {ingress: '恢复启动配置', mcp: '恢复启动配置'};
    const saveLabel = $('settings-save');
    setText(saveLabel,labels[activeTab] ?? (useHarness ? '保存更改' : '保存'));
    const resetLabel = $('settings-reset');
    setText(resetLabel,resetLabels[activeTab] ?? '恢复服务端配置');
    setText($('settings-reload'),useIngress ? '重读插件配置' : '重新读取');
    const panel = useMcp ? mcp : useIngress ? ingress : useHarness ? harness : null;
    const pending = useProvider ? busy : panel?.pendingOperation();
    for (const [id, operation] of [['settings-reload', 'get'], ['settings-reset', 'reset'], ['settings-save', 'save']]) {
      const node = $(id); if (!node) continue;
      node.hidden = panelOwnedActions;
      markBusy(node,operation === (pending === 'load' ? 'get' : pending));
      let enabled = false;
      if (useProvider) {
        enabled = busy === null;
        if (operation !== 'get') enabled = enabled && loaded && !!draft && !providerRefreshRequired;
        // The warned recovery writes can change persisted state even with an unchanged catalog.
        if (operation === 'save') enabled = enabled && !oauth.updating() && (dirty || providerWarnings.includes('provider_settings_file_invalid')
          || providerWarnings.includes('provider_key_cleanup_pending'));
      } else if (useMcp && mcp) {
        enabled = !mcp.isBusy();
        if (operation === 'save') enabled = enabled && mcp.isLoaded() && mcp.isDirty() && !mcp.hasRevisionConflict();
        if (operation === 'reset') enabled = enabled && mcp.isLoaded() && !mcp.hasRevisionConflict();
      } else if (useIngress && ingress) {
        enabled = ingressOperationSupported(state, operation) && !ingress.isBusy();
        if (operation === 'save') enabled = enabled && ingress.isLoaded() && !!ingress.draft()
          && (ingress.isDirty() || !!ingress.response()?.expected_revision?.rejected);
        if (operation === 'reset') enabled = enabled && ingress.isLoaded();
      } else if (useHarness && harness) {
        enabled = !harness.isBusy();
        if (operation === 'save') enabled = enabled && canWriteHarnessTab() && harness.isLoaded() && harness.hasChangesToSave();
        if (operation === 'reset') enabled = enabled && canResetHarnessTab() && harness.isLoaded();
      }
      node.disabled = !enabled;
      if (id === 'settings-reset') {
        node.title = useHarness && activeTab !== 'system' && !canResetHarnessTab()
          ? (activeTab === 'runtime'
            ? '恢复启动配置会同时重置运行参数，请先解锁编辑后再执行恢复'
            : '恢复启动配置会同时重置运行参数，请前往「运行参数」页解锁编辑后执行恢复')
          : '';
      }
    }
    const templateNote = $('settings-provider-template-note');
    if (templateNote) {
      const ok = plain(providerDefaults?.provider) && plain(providerDefaults?.model);
      templateNote.textContent = ok ? '' : 'Core 未提供默认模板，暂无法新建服务商或模型。';
      templateNote.hidden = ok;
    }
    const canAdd = !!(useProvider && state.authenticated && busy === null && loaded && draft && plain(providerDefaults?.provider) && plain(providerDefaults?.model));
    const add = $('settings-add-provider');
    if (add) { add.disabled = !canAdd; add.title = !canAdd && !providerDefaults ? 'Core 未提供默认模板' : ''; }
    const presetsHost = $('settings-provider-presets');
    for (const chip of presetsHost?.querySelectorAll?.('[data-provider-preset]') ?? []) {
      chip.disabled = !canAdd;
      chip.title = !canAdd && !providerDefaults ? 'Core 未提供默认模板' : '一键按 ' + chip.textContent + ' 模板新建服务商';
    }
    renderUndoBanner();
  }
  function renderDefaults() {
    const providerSelect = $('settings-default-provider');
    const modelSelect = $('settings-default-model');
    if (!providerSelect || !modelSelect) return;
    const providers = draft?.providers ?? [];
    providerSelect.replaceChildren(option('', '未指定（保存时自动选择首个可用模型）'),
      ...providers.map(provider => option(provider.id,
        (provider.name || provider.id || '未命名') + ' (' + (provider.id || '未命名') + ')')));
    const selectedProvider = draft?.default?.provider_id ?? '';
    providerSelect.value = providers.some(provider => provider.id === selectedProvider) ? selectedProvider : '';
    const provider = providers.find(item => item.id === providerSelect.value);
    modelSelect.replaceChildren(option('', '选择模型'),
      ...(provider?.models ?? []).map(model => option(model.id, model.label || model.id || '未命名模型')));
    const selectedModel = draft?.default?.model_id ?? '';
    modelSelect.value = provider?.models?.some(model => model.id === selectedModel) ? selectedModel : '';
    modelSelect.disabled = !provider;
  }
  function fieldId(entry, field) { return 'settings-' + (entry.key.startsWith('p') ? 'provider' : 'model') + '-' + entry.key + '-' + field; }
  function credentialsAvailable() {
    const advertised = hasHostCapabilities(state, SETTINGS_CAPABILITIES)
      ? hasHostCapability(state, 'provider.settings.credentials')
      : hasScopedCapability(state, 'provider.settings.credentials');
    return !!(advertised || credentialsSupported);
  }
  function discoveryKeyInput() { return $('settings-discovery-key'); }
  function clearDiscoveryKey() { const input = discoveryKeyInput(); if (input) input.value = ''; }
  function setDiscoveryStatus(message, kind = '') { status('settings-discovery-status', message, kind); }
  function savedTargetFor(provider) {
    const saved = savedProviderTargets.get(provider.id);
    return saved && typeof saved.profile === 'string' ? saved : null;
  }
  // Conservative UI-side comparison: an unchanged target reuses the saved
  // credential; anything that might differ requires an explicit one-time key.
  // Core still performs the authoritative normalization and credential check.
  function discoveryKeySource(provider) {
    if (isOpenAiOAuth(provider)) return 'account';
    if (discoveryPlan(provider)?.model_discovery.protocol === 'opencode_go') return 'public';
    if (isCodingPlan(provider) && pendingKeys.has(provider.key)) return 'pending';
    if (providerRefreshRequired || newProviderKeys.has(provider.key)) return 'prompt';
    const saved = savedTargetFor(provider);
    if (!saved || (isCodingPlan(provider) && (clearCredentialKeys.has(provider.key)
      || (!saved.api_key_file && !saved.api_key_env)))) return 'prompt';
    return discoveryTargetKey(provider.profile, provider.base_url) === discoveryTargetKey(saved.profile, saved.base_url)
      ? 'saved' : 'prompt';
  }
  function discoveryTargetIsCurrent(provider) {
    return !!discovery && !!provider && provider.id === discovery.providerId
      && discovery.accountRef === provider.account_ref && canDiscover(provider)
      && discoveryTargetKey(provider.profile, provider.base_url) === discovery.targetKey;
  }
  function discoveryIsCurrent(token) {
    if (!discovery || discovery.generation !== token.generation || !state.authenticated) return false;
    const dialog = $('settings-discovery-dialog');
    if (!dialog || dialog.open !== true) return false;
    const provider = draft?.providers?.find(item => item.key === token.providerKey);
    return discoveryTargetIsCurrent(provider);
  }
  // The provider's HTTP status is nested in RPC data. A top-level 401 belongs to PA.
  function discoveryFailure(error) {
    const {http_status: http, kind, code} = error?.data ?? {};
    if (Number.isInteger(http) && http >= 300 && http <= 599) {
      const hints = {
        401: 'API Key 无效或已失效，请核对密钥',
        403: '服务商拒绝访问，请检查账号或套餐的模型列表访问权限',
        404: '未找到模型列表，请检查接口地址',
        408: '请求超时，请稍后重试',
        429: '请求过于频繁，请稍后重试',
      };
      const reason = hints[http] ?? (http < 400 ? '请求被重定向，请检查接口地址'
        : http >= 500 ? '服务商暂时不可用，请稍后重试' : '服务商未接受请求');
      return reason + '（HTTP ' + http + '）';
    }
    if (error?.status === 401) return 'PA 登录已失效，请重新登录';
    if (error?.code === 'network_unreachable') return '无法连接 PA，请重新连接';
    if (kind === 'timeout' || error?.code === 'timeout') return '请求超时，请稍后重试';
    if (kind === 'transport') return '无法连接服务商，请检查网络、代理和接口地址';
    if (code === 'discovery_response_too_large' || code === 'discovery_result_too_large') return '模型列表过大，请手动添加模型';
    if (kind === 'protocol') return '服务商返回的模型列表格式不符合预期，请核对接口协议';
    if (code === 'invalid_discovery_key') return 'API Key 格式不正确，请检查是否含空格或换行';
    if (error?.message === 'provider credential unavailable') return '无法读取已保存的 API Key，请检查密钥配置';
    return '未能获取模型列表，请检查服务商配置';
  }
  function redactedDiscoveryError(error, oneTimeKey) {
    const message = String(error?.message ?? error).slice(0, 700);
    return oneTimeKey ? message.split(oneTimeKey).join('[one-time key omitted]') : message;
  }
  function discoveryKeyError(value) {
    if (typeof value !== 'string' || !value.trim()) return '新或变更目标需要显式输入一次性 API 密钥。';
    if (bytes(value) > DISCOVERY_KEY_MAX_BYTES) return '一次性 API 密钥不能超过 ' + DISCOVERY_KEY_MAX_BYTES + ' 字节。';
    if (/[\u0000-\u001f\u007f]/.test(value)) return '一次性 API 密钥不能包含控制字符。';
    return '';
  }
  function openDiscoveryDialog(dialog) {
    if (dialog.open === true) return;
    if (typeof dialog.showModal === 'function') {
      try { dialog.showModal(); } catch { /* fallback below */ }
    }
    if (dialog.open !== true) {
      dialog.hidden = false;
      dialog.setAttribute('open', '');
      dialog.open = true;
    }
  }
  function closeDiscoveryDialog(dialog) {
    if (!dialog) return;
    if (typeof dialog.close === 'function') {
      try { dialog.close(); } catch { /* fallback below */ }
    }
    if (dialog.open === true) dialog.open = false;
    dialog.removeAttribute?.('open');
  }
  function renderDiscoveryState() {
    const busyNow = discovery?.busy === true;
    const start = $('settings-discovery-start');
    if (start) {
      start.disabled = !discovery || busyNow || !!discovery.expired;
      markBusy(start,busyNow);
      setText(start,busyNow ? '正在发现…' : '开始发现');
    }
    const cancel = $('settings-discovery-cancel');
    if (cancel) cancel.textContent = busyNow ? '取消等待' : '取消';
    const keyInput = discoveryKeyInput();
    if (keyInput) keyInput.disabled = busyNow;
    const keyWrap = $('settings-discovery-key-wrap');
    if (keyWrap && discovery) keyWrap.hidden = !discovery.needsKey;
    const templateReady = plain(providerDefaults?.model);
    const selected = discovery?.selected?.size ?? 0;
    const add = $('settings-discovery-add');
    if (add) {
      add.disabled = !discovery || busyNow || selected === 0 || !templateReady;
      add.textContent = selected > 0 ? '加入草稿（' + selected + '）' : '加入草稿';
    }
    const note = $('settings-discovery-add-note');
    if (note) {
      note.hidden = templateReady && !discovery?.models.length;
      note.textContent = templateReady ? '加入草稿后，请保存服务商。' : '未提供默认模型模板，只能查看候选模型。';
    }
  }
  function renderDiscoveryResults() {
    const host = $('settings-discovery-list');
    const empty = $('settings-discovery-empty');
    const truncatedNode = $('settings-discovery-truncated');
    const meta = $('settings-discovery-meta');
    if (host) host.replaceChildren();
    if (!discovery) return;
    const provider = draft?.providers?.find(item => item.key === discovery.providerKey);
    const existingWire = new Set((provider?.models ?? []).map(model => textOf(model.wire_model)));
    if (host && discovery.started) {
      for (const [index, row] of discovery.models.entries()) {
        const duplicate = existingWire.has(row.wire_model);
        const item = el(doc, 'li', 'settings-discovery-item');
        const label = el(doc, 'label', 'check');
        const box = el(doc, 'input');
        box.type = 'checkbox';
        box.id = 'settings-discovery-row-' + index;
        box.checked = !duplicate && discovery.selected.has(row.wire_model);
        box.disabled = duplicate || discovery.busy;
        box.onchange = event => {
          if (!discovery || duplicate) return;
          if (event?.target?.checked) discovery.selected.add(row.wire_model);
          else discovery.selected.delete(row.wire_model);
          renderDiscoveryState();
        };
        label.append(box, doc.createTextNode(' '), el(doc, 'span', 'settings-discovery-name', row.display_name));
        item.append(label);
        const fact = el(doc, 'p', 'settings-discovery-fact');
        if (row.subscription) {
          const {context_window, thinking_levels, supports_image_input} = row.subscription;
          const facts = row.display_name !== row.wire_model ? [row.wire_model] : [];
          if (context_window) facts.push(context_window.toLocaleString() + ' tok');
          if (supports_image_input) facts.push('图片输入');
          if (thinking_levels.length) facts.push(thinking_levels.join(' / '));
          fact.textContent = facts.join(' · ');
          fact.hidden = !facts.length;
        } else {
          if (row.display_name !== row.wire_model) fact.append(el(doc, 'code', '', row.wire_model));
          else fact.hidden = true;
          label.title = '建议 ID · ' + row.suggested_id;
        }
        item.append(fact);
        if (duplicate) item.append(el(doc, 'span', 'badge', '已在草稿中'));
        host.append(item);
      }
    }
    if (empty) {
      empty.hidden = !(discovery.started && !discovery.failed && discovery.models.length === 0 && !discovery.busy);
      empty.textContent = empty.hidden ? '' : '未发现可用模型';
    }
    if (truncatedNode) {
      truncatedNode.hidden = !discovery.truncated;
      truncatedNode.textContent = discovery.truncated
        ? '模型列表已截断，仅显示部分结果。' : '';
    }
    if (meta) {
      meta.textContent = discovery.started && !discovery.failed && discovery.invalidRows
        ? '已忽略 ' + discovery.invalidRows + ' 条无效结果' : '';
    }
    renderDiscoveryState();
  }
  function openDiscovery(providerKey) {
    if (!loaded || !draft || busy) return false;
    const provider = draft.providers.find(item => item.key === providerKey);
    if (!canDiscover(provider)) {
      status('settings-status', '服务端不支持发现模型；服务商设置仍可保存。', 'is-error');
      return false;
    }
    const dialog = $('settings-discovery-dialog');
    if (!provider || !dialog) return false;
    cancelAutoDiscovery();
    discoveryGeneration += 1;
    clearDiscoveryKey();
    const keySource = discoveryKeySource(provider);
    const needsKey = keySource === 'prompt';
    discovery = {providerKey, providerId: provider.id, profile: provider.profile, accountRef: provider.account_ref,
      base_url: provider.base_url, targetKey: discoveryTargetKey(provider.profile, provider.base_url),
      keySource, needsKey, plan: discoveryPlan(provider), generation: discoveryGeneration, busy: false, started: false, failed: false,
      models: [], selected: new Set(), truncated: false, invalidRows: 0};
    const title = $('settings-discovery-title');
    if (title) title.textContent = '发现模型 · ' + (provider.name || provider.id || '未命名');
    const target = $('settings-discovery-target');
    if (target) target.textContent = isOpenAiOAuth(provider) ? 'ChatGPT · ' + provider.account_ref.slice(-6)
      : isCodingPlan(provider) ? discoveryPlan(provider).name + ' · 模型使用权限以套餐为准'
      : '目标：服务商 ' + (provider.id || '（未填写）')
      + ' · 协议 ' + (provider.profile || '（未选择）') + ' · 接口地址 ' + (provider.base_url || '（未填写）');
    const keyWrap = $('settings-discovery-key-wrap');
    if (keyWrap) keyWrap.hidden = !needsKey;
    const keyInput = discoveryKeyInput();
    if (keyInput) { keyInput.value = ''; keyInput.disabled = false; }
    const targetNote = $('settings-discovery-target-note');
    if (targetNote) targetNote.textContent = isOpenAiOAuth(provider) ? ''
      : keySource === 'public' ? '查询公开目录，仅显示支持 Messages 的模型。'
      : keySource === 'pending' ? '使用刚填写的订阅密钥。' : needsKey
      ? '新或变更目标：开始前需输入一次性 API 密钥，不会保存。'
      : '目标与已保存的服务商完全一致：复用已保存凭据。';
    const list = $('settings-discovery-list');
    if (list) list.replaceChildren();
    const empty = $('settings-discovery-empty');
    if (empty) { empty.hidden = true; empty.textContent = ''; }
    const truncated = $('settings-discovery-truncated');
    if (truncated) { truncated.hidden = true; truncated.textContent = ''; }
    const meta = $('settings-discovery-meta');
    if (meta) meta.textContent = '';
    setDiscoveryStatus('');
    renderDiscoveryState();
    openDiscoveryDialog(dialog);
    (needsKey ? keyInput : $('settings-discovery-start'))?.focus?.();
    return true;
  }
  async function startDiscovery() {
    if (!discovery || discovery.busy) return false;
    const provider = draft?.providers?.find(item => item.key === discovery.providerKey);
    if (!canDiscover(provider)) {
      setDiscoveryStatus('当前服务商无法发现模型，请检查插件与账号状态。', 'is-error');
      return false;
    }
    if (!provider) {
      closeDiscovery({silent: true});
      status('settings-status', '服务商草稿已不存在；模型发现请求未发送。', 'is-error');
      return false;
    }
    if (!provider.id || !ID_PATTERN.test(provider.id)) {
      setDiscoveryStatus('请先填写合法的服务商 ID（字母、数字、点、下划线或连字符）。', 'is-error');
      return false;
    }
    if (!textOf(provider.profile).trim()) {
      setDiscoveryStatus('请先选择协议类型。', 'is-error');
      return false;
    }
    if (!validBaseUrl(provider.base_url, limitValue(providerLimits, 'max_base_url_bytes'))) {
      setDiscoveryStatus('接口地址必须是合法的 http:// 或 https:// 绝对地址，且不能包含查询串、片段或账号密码。', 'is-error');
      return false;
    }
    if (!discoveryTargetIsCurrent(provider)) {
      closeDiscovery({silent: true});
      status('settings-status', '服务商目标已变化；请重新打开“发现模型”。', 'is-error');
      return false;
    }
    if (discoveryKeySource(provider) !== discovery.keySource) {
      setDiscoveryStatus('目标状态已变化；请关闭后重新打开“发现模型”。', 'is-error');
      return false;
    }
    let oneTimeKey = '';
    if (discovery.needsKey || discovery.keySource === 'pending') {
      oneTimeKey = discovery.needsKey ? discoveryKeyInput()?.value ?? '' : pendingKeys.get(provider.key);
      const keyProblem = discoveryKeyError(oneTimeKey);
      if (keyProblem) { setDiscoveryStatus(keyProblem, 'is-error'); return false; }
    }
    const token = {generation: ++discoveryGeneration, providerKey: discovery.providerKey,
      providerId: provider.id, profile: provider.profile};
    discovery.generation = token.generation;
    discovery.busy = true;
    discovery.started = true;
    discovery.failed = false;
    discovery.models = [];
    discovery.selected = new Set();
    discovery.truncated = false;
    discovery.invalidRows = 0;
    $('settings-discovery-list')?.replaceChildren();
    if ($('settings-discovery-empty')) { $('settings-discovery-empty').hidden = true; $('settings-discovery-empty').textContent = ''; }
    if ($('settings-discovery-truncated')) { $('settings-discovery-truncated').hidden = true; $('settings-discovery-truncated').textContent = ''; }
    if ($('settings-discovery-meta')) $('settings-discovery-meta').textContent = '';
    setDiscoveryStatus('正在拉取模型列表…');
    renderDiscoveryState();
    const params = oneTimeKey || discovery.keySource === 'public'
      ? {provider_id: provider.id, profile: provider.profile, base_url: provider.base_url,
        ...(oneTimeKey ? {api_key: oneTimeKey} : {}),
        ...(discovery.plan ? {plugin:provider.plugin} : {})}
      : {provider_id: provider.id};
    try {
      const result = isOpenAiOAuth(provider) ? await oauth.models(provider)
        : await callGlobalOrScopedRpc(state, rpc, 'provider.models.discover', params, DISCOVERY_RPC_TIMEOUT_MS);
      if (!discoveryIsCurrent(token)) return true;
      let normalized;
      try {
        const subscription = isOpenAiOAuth(provider) && Array.isArray(result?.models);
        if (isOpenAiOAuth(provider) && !subscription) throw new Error('oauth_invalid_response');
        normalized = normalizeDiscoveryResult(subscription ? {provider_id: token.providerId, profile: token.profile,
          models: result.models.map(row => ({wire_model:row?.id, suggested_id:row?.id}))} : result,
          {maxIdBytes: limitValue(providerLimits, 'max_id_bytes') ?? 128});
        if (subscription || discovery.plan) {
          const plan = discovery.plan;
          const policy = adapterThinkingPolicy(adapterCapabilities, provider.profile, provider.plugin);
          const metadata = new Map(result.models.map(row => [subscription ? row?.id : row?.wire_model, row]));
          for (const row of normalized.models) {
            const info = metadata.get(row.wire_model);
            const preset = plan?.model === row.wire_model;
            const context_window = info?.context_window ?? (preset ? plan.context_window : null);
            const supports_image_input = info?.supports_image_input ?? (preset && plan.vision);
            const thinking_levels = subscription ? info?.thinking_levels
              : preset || plan.shared_thinking_models?.includes(row.wire_model) ? plan.thinking_levels : [];
            row.subscription = {
              context_window: Number.isSafeInteger(context_window) && context_window > 0 ? context_window : null,
              supports_image_input: supports_image_input === true && imageInputAllowed(provider, adapterCapabilities),
              thinking_levels: Array.isArray(thinking_levels)
                ? [...new Set(thinking_levels.filter(level => policy?.efforts?.includes(level)))] : [],
            };
          }
        }
      } catch (error) {
        discovery.busy = false;
        discovery.failed = true;
        setDiscoveryStatus(isOpenAiOAuth(provider) ? 'OpenAI 模型列表无效。'
          : '模型发现失败：' + redactedDiscoveryError(error, oneTimeKey).slice(0, 500) + '；没有自动重试。', 'is-error');
        renderDiscoveryResults();
        return false;
      }
      if (normalized.provider_id !== token.providerId || normalized.profile !== token.profile) {
        discovery.busy = false;
        discovery.failed = true;
        setDiscoveryStatus('模型发现失败：响应 provider_id/profile 与请求不一致，已忽略；没有自动重试。', 'is-error');
        renderDiscoveryResults();
        return false;
      }
      discovery.busy = false;
      discovery.failed = false;
      discovery.models = normalized.models;
      discovery.truncated = normalized.truncated;
      discovery.invalidRows = normalized.invalid_rows;
      discovery.selected = new Set();
      setDiscoveryStatus(normalized.models.length
        ? '发现 ' + normalized.models.length + ' 个候选模型'
        : '', normalized.models.length ? 'is-ok' : '');
      renderDiscoveryResults();
      return true;
    } catch (error) {
      if (discoveryIsCurrent(token)) {
        discovery.busy = false;
        discovery.failed = true;
        if (isOpenAiOAuth(provider) && error?.data?.code === 'oauth_session_expired') {
          discovery.expired = true;
          oauth.disconnect(provider.account_ref);
        }
        setDiscoveryStatus(isOpenAiOAuth(provider) ? oauthError(error)
          : '模型发现失败：' + discoveryFailure(error) + '；没有自动重试。', 'is-error');
        renderDiscoveryResults();
      }
      return false;
    } finally {
      // Clear the request-only field at request end. If a newer dialog
      // generation is active, leave its input alone; the old key existed only
      // in this request's closure and was already sent.
      if (!discovery || discovery.generation === token.generation) clearDiscoveryKey();
      if (discovery && discovery.generation === token.generation && discovery.busy) {
        discovery.busy = false;
        renderDiscoveryState();
      }
    }
  }
  const AUTO_DISCOVERING_STATUS = '已粘贴 API 密钥，正在自动检测可用模型…';
  const pasteTimers = new Set();
  function clearPasteTimers() {
    for (const timer of pasteTimers) clearTimeout(timer);
    pasteTimers.clear();
  }
  function cancelAutoDiscovery({clearStatus = false} = {}) {
    autoDiscoveryGeneration += 1;
    clearPasteTimers();
    if (clearStatus && $('settings-status')?.textContent === AUTO_DISCOVERING_STATUS) {
      status('settings-status', '');
    }
  }
  async function autoDiscoverFirstModel(providerKey, pastedKey) {
    if (busy !== null || providerRefreshRequired || !draft || !state.authenticated) return false;
    if (activeTab !== 'provider' || discovery) return false;
    if (!modelDiscoverySupported(state) || !plain(providerDefaults?.model)) return false;
    const provider = draft.providers.find(item => item.key === providerKey);
    if (!provider || provider.provider_version === 2 || provider.models.length > 0) return false;
    if (newProviderKeys.get(providerKey)?.unconfirmedBaseUrl) {
      status('settings-status', '请先确认接口地址，再点击「发现模型」或手动「添加模型」。');
      return false;
    }
    if (!provider.id || !ID_PATTERN.test(provider.id) || !textOf(provider.profile).trim()) return false;
    if (!validBaseUrl(provider.base_url, limitValue(providerLimits, 'max_base_url_bytes'))) return false;
    const key = String(pastedKey ?? '').trim();
    if (discoveryKeyError(key)) return false;
    const generation = ++autoDiscoveryGeneration;
    const epoch = providerEpoch();
    const providerId = provider.id;
    const profile = provider.profile;
    const targetKey = discoveryTargetKey(provider.profile, provider.base_url);
    const stillCurrent = () => generation === autoDiscoveryGeneration && state.authenticated
      && epoch === providerEpoch() && busy === null && !providerRefreshRequired
      && activeTab === 'provider' && !discovery && modelDiscoverySupported(state)
      && !!draft?.providers?.some(item => item.key === providerKey && item.id === providerId
        && discoveryTargetKey(item.profile, item.base_url) === targetKey && item.models.length === 0);
    status('settings-status', AUTO_DISCOVERING_STATUS);
    try {
      const result = await callGlobalOrScopedRpc(state, rpc, 'provider.models.discover',
        {provider_id: providerId, profile, base_url: provider.base_url, api_key: key}, DISCOVERY_RPC_TIMEOUT_MS);
      if (!stillCurrent()) return false;
      const maxIdBytes = limitValue(providerLimits, 'max_id_bytes');
      const normalized = normalizeDiscoveryResult(result, {maxIdBytes: maxIdBytes ?? 128});
      if (normalized.provider_id !== providerId || normalized.profile !== profile) {
        status('settings-status', '自动检测结果与当前服务商不匹配，可点击「发现模型」或手动「添加模型」。');
        return false;
      }
      const targetProvider = draft.providers.find(item => item.key === providerKey);
      if (!targetProvider || targetProvider.models.length > 0 || !plain(providerDefaults?.model)) return false;
      const usedIds = new Set(targetProvider.models.map(model => textOf(model.id)));
      let addedModel = null;
      for (const row of normalized.models) {
        const suggested = textOf(row.suggested_id);
        if (!ID_PATTERN.test(suggested) || (maxIdBytes !== null && bytes(suggested) > maxIdBytes)) continue;
        const id = uniqueDiscoveryId(suggested, usedIds, maxIdBytes);
        const model = emptyModelDraft(providerDefaults.model, id, nextKey('m'));
        model.wire_model = row.wire_model;
        model.label = row.display_name;
        targetProvider.models.push(model);
        collapsedModels.add(model.key);
        addedModel = model;
        break;
      }
      if (!addedModel) {
        status('settings-status', '未检测到可用模型，可点击「发现模型」或手动「添加模型」。');
        return false;
      }
      const view = providerViews.get(targetProvider.key);
      if (view) {
        if (railProviderKey === targetProvider.key) view.setCollapsed(false);
        view.refreshModels();
        syncProviderRail();
      } else {
        renderProviders();
      }
      recomputeDirty(); renderDefaults();
      status('settings-status', (targetProvider.name || providerId) + ' 已自动检测到 ' + normalized.models.length + ' 个模型，并添加了第一个「'
        + (addedModel.label || addedModel.id) + '」（点「发现模型」可添加更多）。', 'is-ok');
      return true;
    } catch (error) {
      if (error?.status === 401) {
        if (epoch === providerEpoch() && state.authenticated) {
          onError({status: 401, message: '登录已失效，请重新登录'}, 'settings-status');
        }
        return false;
      }
      if (!stillCurrent()) return false;
      status('settings-status', '自动检测模型未成功：' + discoveryFailure(error) + '。');
      return false;
    }
  }
  function closeDiscovery(options = {}) {
    discoveryGeneration += 1;
    if (discovery) discovery.busy = false;
    discovery = null;
    const dialog = $('settings-discovery-dialog');
    if (dialog) closeDiscoveryDialog(dialog);
    clearDiscoveryKey();
    const list = $('settings-discovery-list'); if (list) list.replaceChildren();
    const empty = $('settings-discovery-empty'); if (empty) { empty.hidden = true; empty.textContent = ''; }
    const truncated = $('settings-discovery-truncated'); if (truncated) { truncated.hidden = true; truncated.textContent = ''; }
    const meta = $('settings-discovery-meta'); if (meta) meta.textContent = '';
    const keyWrap = $('settings-discovery-key-wrap'); if (keyWrap) keyWrap.hidden = true;
    setDiscoveryStatus('');
    if (options.silent !== true && typeof options.message === 'string' && options.message) {
      status('settings-status', options.message, 'is-ok');
    }
  }
  function cancelDiscovery() {
    const wasBusy = discovery?.busy === true;
    closeDiscovery({silent: true});
    status('settings-status', wasBusy
      ? '已取消模型发现的本地等待；若请求已发出，迟到结果会被忽略，Core 可能仍完成该请求；不会自动重试。'
      : '已关闭模型发现；未发送 provider.settings.save，服务商 草稿未改变。', wasBusy ? 'is-ok' : '');
  }
  function invalidatePendingDiscovery(message) {
    if (!discovery || !discovery.busy) return false;
    discoveryGeneration += 1;
    discovery.busy = false;
    discovery.started = false;
    discovery.failed = false;
    discovery.models = [];
    discovery.selected = new Set();
    discovery.truncated = false;
    discovery.invalidRows = 0;
    clearDiscoveryKey();
    const list = $('settings-discovery-list'); if (list) list.replaceChildren();
    const empty = $('settings-discovery-empty'); if (empty) { empty.hidden = true; empty.textContent = ''; }
    const truncated = $('settings-discovery-truncated'); if (truncated) { truncated.hidden = true; truncated.textContent = ''; }
    const meta = $('settings-discovery-meta'); if (meta) meta.textContent = '';
    setDiscoveryStatus(message);
    renderDiscoveryState();
    return true;
  }
  function addDiscoverySelection() {
    if (!discovery || discovery.busy || discovery.selected.size === 0) return false;
    const provider = draft?.providers?.find(item => item.key === discovery.providerKey);
    if (!provider) {
      closeDiscovery({silent: true});
      status('settings-status', '服务商草稿已不存在；未加入任何模型。', 'is-error');
      return false;
    }
    if (!discoveryTargetIsCurrent(provider) || discoveryKeySource(provider) !== discovery.keySource) {
      setDiscoveryStatus('服务商目标已变化；请关闭后重新发现，未加入任何模型。', 'is-error');
      return false;
    }
    if (!plain(providerDefaults?.model)) {
      setDiscoveryStatus('Core 未提供默认模型模板；不能加入草稿。', 'is-error');
      renderDiscoveryState();
      return false;
    }
    const existing = new Set(provider.models.map(model => textOf(model.wire_model)));
    const usedIds = new Set(provider.models.map(model => textOf(model.id)));
    const maxIdBytes = limitValue(providerLimits, 'max_id_bytes');
    let added = 0, skipped = 0;
    for (const row of discovery.models) {
      if (!discovery.selected.has(row.wire_model)) continue;
      if (existing.has(row.wire_model)) { skipped += 1; continue; }
      const suggested = textOf(row.suggested_id);
      if (!ID_PATTERN.test(suggested) || (maxIdBytes !== null && bytes(suggested) > maxIdBytes)) {
        skipped += 1;
        continue;
      }
      const id = uniqueDiscoveryId(suggested, usedIds, maxIdBytes);
      usedIds.add(id);
      const model = emptyModelDraft(providerDefaults.model, id, nextKey('m'));
      model.wire_model = row.wire_model;
      model.label = row.display_name;
      if (row.subscription) {
        const {context_window, supports_image_input, thinking_levels:levels} = row.subscription;
        if (context_window) model.context_window = String(context_window);
        model.vision = supports_image_input;
        const policy = adapterThinkingPolicy(adapterCapabilities, provider.profile, provider.plugin);
        model.thinking = levels.length > 0;
        model.thinking_levels = levels.join(', ');
        model.default_thinking_level = discovery.plan && levels.includes('high') ? 'high' : '';
        model.thinking_level_mapText = formatJson(Object.fromEntries(levels
          .filter(level => !policy?.implicit?.includes(level)).map(level => [level, {reasoning_effort:level}])));
      }
      provider.models.push(model);
      existing.add(row.wire_model);
      added += 1;
    }
    if (!added) {
      setDiscoveryStatus('所选模型都已存在于本地草稿；未新增，也不会自动保存。', 'is-error');
      return false;
    }
    collapsedProviders.delete(provider.key);
    railProviderKey = provider.key;
    recomputeDirty();
    closeDiscovery({silent: true});
    renderProviders(); renderDefaults();
    status('settings-status', '已将 ' + added + ' 个模型加入草稿，'
      + (skipped ? '跳过 ' + skipped + ' 个重复项，' : '') + '请点击「保存服务商」。', 'is-ok');
    return true;
  }
  // Compare form values without parsing or collapsing invalid edits into a save payload.
  function signature() { return JSON.stringify(draft); }
  function setBaseline() { baseline = signature(); }
  function recomputeDirty() {
    if (!draft) { dirty = false; }
    else if (baseline === null) dirty = true;
    else dirty = signature() !== baseline || pendingKeys.size > 0 || clearCredentialKeys.size > 0;
    renderDirty(); syncButtons();
  }
  function forgetSecrets() {
    pendingKeys.clear(); clearCredentialKeys.clear(); deletedProviders.length = 0; probeStates.clear(); renderUndoBanner();
    for (const provider of draft?.providers ?? []) {
      const input = $(fieldId(provider, 'api-key'));
      if (input) input.value = '';
    }
  }
  // Between an accepted receipt and the authoritative catalog GET the credential
  // source is not known yet: neither "pending write" nor "pending clear" may
  // survive that window, and the pre-save draft is not an authoritative source.
  // Only the affected credential dots change; the dialog is not rebuilt.
  function showCredentialReadBackWait(ids = null) {
    for (const provider of draft?.providers ?? []) {
      if (ids && !ids.has(provider.id)) continue;
      const dot = $('settings-provider-' + provider.key + '-credential-summary');
      applyCredentialDot(dot, 'is-warn', '凭据：本次写入已提交，正在等待服务端目录确认凭据来源。');
    }
  }
  function requireProviderRefresh() {
    providerRefreshRequired = true;
    savedSearchReview = null;
    for (const provider of draft?.providers ?? []) syncSearchPolicyControl(provider);
    renderDirty();
  }
  function providerWriteMayBeUncertain(error) {
    // Only known pre-write rejections are safe to correct and resubmit.
    return error?.status >= 400 || isRevisionConflict(error) || ![-32602, -32020, -32012].includes(error?.code);
  }
  function collapseAllProviders() {
    for (const provider of draft?.providers ?? []) {
      collapsedProviders.add(provider.key);
      for (const model of provider.models ?? []) collapsedModels.add(model.key);
    }
  }
  function credentialSummary(provider) {
    if (clearCredentialKeys.has(provider.key)) return '凭据：保存时将清除已保存密钥。';
    if (pendingKeys.has(provider.key)) return '凭据：已输入新密钥（不回显）。';
    const env = typeof provider.api_key_env === 'string' ? provider.api_key_env : '';
    const file = typeof provider.api_key_file === 'string' ? provider.api_key_file : '';
    if (!env && !file) return '凭据未配置：可直填密钥或配置高级来源。';
    const parts = [];
    if (env) parts.push('环境变量：' + env);
    if (file) parts.push('凭据文件：已配置');
    return '凭据：' + parts.join(' · ');
  }
  function isLoopbackBaseUrl(url) {
    try {
      const host = new URL(String(url ?? '').trim()).hostname.toLowerCase();
      return host === 'localhost' || host === '127.0.0.1' || host === '::1' || host === '[::1]';
    } catch { return false; }
  }
  function credentialIndicator(provider) {
    if (isOpenAiOAuth(provider)) return oauth.connected(provider)
      ? {tone:'is-ok', label:'ChatGPT 已登录'} : {tone:'is-warn', label:'ChatGPT 未连接'};
    if (provider.account_ref) return {tone:'is-ok',label:'插件账号 · ' + provider.account_ref};
    const env = typeof provider.api_key_env === 'string' ? provider.api_key_env.trim() : '';
    const file = typeof provider.api_key_file === 'string' ? provider.api_key_file.trim() : '';
    const saved = savedProviderTargets.get(provider.id);
    const credsEdited = !!saved && (saved.api_key_env !== env || saved.api_key_file !== file);
    const stateValue = credsEdited ? undefined : credentialStates[provider.id];
    const readTime = stateValue ? (CREDENTIAL_STATE_LABELS[stateValue] ?? String(stateValue)) : '';
    const summary = credentialSummary(provider);
    const detail = summary.startsWith('凭据未配置') && stateValue === 'configured' ? '' : summary;
    const label = [detail, readTime].filter(Boolean).join(' · ') || summary;
    let tone = 'is-warn';
    if (clearCredentialKeys.has(provider.key)) tone = 'is-warn';
    else if (pendingKeys.has(provider.key)) tone = 'is-ok';
    else if (stateValue) {
      tone = stateValue === 'configured' ? 'is-ok'
        : stateValue === 'not_referenced' ? 'is-warn'
        : 'is-error';
    } else {
      tone = env || file ? 'is-ok' : (isLoopbackBaseUrl(provider.base_url) ? 'is-warn' : 'is-error');
    }
    return {tone, label};
  }
  function applyCredentialDot(dot, tone, label) {
    if (!dot) return;
    dot.className = 'settings-credential-dot ' + tone;
    dot.title = label;
    dot.setAttribute?.('aria-label', label);
    dot.dataset.tone = tone === 'is-ok' ? 'ok' : tone === 'is-error' ? 'error' : 'warn';
  }
  function syncCredentialDot(provider, dot = $('settings-provider-' + provider.key + '-credential-summary')) {
    if (!dot) return;
    const {tone, label} = credentialIndicator(provider);
    applyCredentialDot(dot, tone, label);
  }
  function textField(parent, id, labelText, value, onInput, {type = 'text', placeholder = '', hint = '', min = null, max = null, maxLength = null, className = '', action = null} = {}) {
    const wrap = el(doc, 'div', 'settings-field' + (className ? ' ' + className : ''));
    const label = el(doc, 'label', '', labelText); label.setAttribute('for', id);
    const input = el(doc, 'input'); input.id = id; input.type = type; input.value = value;
    input.placeholder = placeholder; input.autocomplete = 'off';
    if (min !== null) input.min = String(min);
    if (max !== null) input.max = String(max);
    if (maxLength !== null) input.maxLength = maxLength;
    input.oninput = event => onInput(event.target.value, event);
    if (action) {
      const heading = el(doc, 'div', 'settings-field-heading');
      heading.append(label, action);
      wrap.append(heading, input);
    } else wrap.append(label, input);
    if (hint) { wrap.append(el(doc, 'p', 'hint', hint)); input.title = hint; }
    parent.append(wrap); return input;
  }
  function textareaField(parent, id, labelText, value, onInput, hint = '') {
    const wrap = el(doc, 'div', 'settings-field');
    const label = el(doc, 'label', '', labelText); label.setAttribute('for', id);
    const input = el(doc, 'textarea'); input.id = id; input.value = value; input.rows = 4;
    input.autocomplete = 'off'; input.oninput = event => onInput(event.target.value);
    wrap.append(label, input);
    if (hint) { wrap.append(el(doc, 'p', 'hint', hint)); input.title = hint; }
    parent.append(wrap); return input;
  }
  function checkField(parent, id, labelText, checked, onChange) {
    const wrap = el(doc, 'div', 'settings-field settings-check-field');
    const label = el(doc, 'label', 'check'); label.setAttribute('for', id);
    const input = el(doc, 'input', 'settings-toggle-input'); input.id = id; input.type = 'checkbox'; input.checked = !!checked;
    input.setAttribute('role','switch');
    input.onchange = event => onChange(!!event.target.checked);
    label.append(input, doc.createTextNode(' ' + labelText));
    wrap.append(label); parent.append(wrap); return input;
  }
  function toggleField(parent, id, labelText, checked, onChange, {hint = '', hintId = id+'-hint', help = '', helpId = id+'-help'} = {}) {
    const row = el(doc, help ? 'div' : 'label', 'settings-toggle-row');
    if (!help) row.setAttribute('for', id);
    const copy = el(doc, 'span', 'settings-toggle-copy');
    const name = el(doc, help ? 'label' : 'span', 'settings-toggle-label', labelText); name.id = id+'-label';
    if (help) {
      name.setAttribute('for', id);
      const line = el(doc, 'span', 'settings-toggle-label-line');
      line.append(name, helpTrigger(doc,id,labelText,helpId));
      copy.append(line);
    } else {
      copy.append(name);
      if (hint) {
        const note = el(doc, 'span', 'settings-toggle-hint', hint);
        if (hintId) note.id = hintId;
        copy.append(note);
      }
    }
    const input = el(doc, 'input', 'settings-toggle-input');
    input.id = id; input.type = 'checkbox'; input.checked = !!checked;
    input.setAttribute('role','switch');
    input.setAttribute('aria-labelledby',name.id);
    if (help) input.setAttribute('aria-describedby',helpId);
    else if (hint) input.setAttribute('aria-describedby',hintId);
    input.onchange = event => onChange(!!event.target.checked);
    row.append(copy, input);
    if (help) row.append(helpPanel(doc,helpId,help));
    parent.append(row);
    return input;
  }
  function selectField(parent, id, labelText, value, choices, onChange, hint = '') {
    const wrap = el(doc, 'div', 'settings-field');
    const label = el(doc, 'label', '', labelText); label.setAttribute('for', id);
    const select = el(doc, 'select'); select.id = id;
    select.replaceChildren(...choices.map(([choiceValue, choiceLabel]) => option(choiceValue, choiceLabel)));
    select.value = value;
    select.onchange = event => onChange(event.target.value);
    wrap.append(label, select);
    if (hint) { wrap.append(el(doc, 'p', 'hint', hint)); select.title = hint; }
    parent.append(wrap); return select;
  }
  function searchReviewFor(provider) {
    const plugins = adapterPlugins(adapterCapabilities, provider.profile);
    if (plugins && !plugins.some(row => row.web_search === true)) return null;
    const review = savedSearchReview;
    return !providerRefreshRequired && review?.key === provider.key && providerRevision !== null && provider.enabled && provider.web_search
      && provider.id === review.provider_id && provider.profile === review.profile && provider.base_url === review.baseUrl
      && searchTransportIdentity(provider.headersText, provider.proxyText) === review.transportIdentity
      ? review : null;
  }
  function syncSearchPolicyControl(provider) {
    const choice = $(fieldId(provider, 'web_search_policy'));
    const help = $(fieldId(provider, 'web_search_policy_hint'));
    const review = searchReviewFor(provider);
    const policy = searchPolicy(provider.web_search_policy);
    if (choice) {
      choice.checked = policy !== null;
      choice.disabled = providerRefreshRequired || (!review && !policy);
    }
    if (help) help.textContent = searchReviewHelp(review);
  }
  function updateSearchPolicy(provider, checked) {
    if (busy || !draft?.providers.includes(provider)) return;
    const review = searchReviewFor(provider);
    if (providerRefreshRequired || (checked && !review)) {
      syncSearchPolicyControl(provider);
      return;
    }
    provider.web_search_policy = checked ? {mode: 'allow', binding_sha256: review.binding_sha256} : null;
    syncSearchPolicyControl(provider);
    recomputeDirty();
  }
  function updateProviderField(providerKey, field, value) {
    if (busy) return;
    const provider = draft?.providers?.find(item => item.key === providerKey);
    if (!provider || !PROVIDER_TEXT_FIELDS.has(field)) return;
    if (field === 'plugin' && [OPENAI_OAUTH, CODING_PLANS].includes(value)) return;
    if (isOpenAiOAuth(provider) && !['id','name','enabled','connect_timeout_ms','idle_timeout_ms','total_timeout_ms'].includes(field)) return;
    const previous = provider[field];
    if (field === 'profile' && previous !== value
        && (provider.plugin || provider.web_search)
        && !globalThis.confirm('切换协议将关闭当前的插件或网页搜索，并取消对应的搜索授权。继续切换？')) {
      $(fieldId(provider, 'profile')).value = previous;
      return;
    }
    const transportField = field === 'headersText' || field === 'proxyText';
    const previousTransport = transportField ? searchTransportIdentity(provider.headersText, provider.proxyText) : null;
    const previousCredentials = field === 'api_key_env' || field === 'api_key_file';
    if (field === 'enabled' || field === 'web_search') { provider[field] = value === true; }
    else if (field === 'id') {
      const previous = provider.id; provider.id = String(value ?? '');
      if (draft.default?.provider_id === previous) draft.default.provider_id = provider.id;
      renderDefaults();
    } else provider[field] = String(value ?? '');
    if (field === 'profile' && previous !== value) { provider.plugin = ''; provider.web_search = false; }
    if (field === 'plugin' && previous !== value && provider.profile !== 'deep_seek') {
      provider.web_search = false;
      provider.web_search_policy = null;
    }
    const nextTransport = transportField ? searchTransportIdentity(provider.headersText, provider.proxyText) : null;
    if ((['id', 'profile', 'base_url', 'enabled', 'web_search'].includes(field) && previous !== provider[field])
        || (transportField && (nextTransport === null || previousTransport !== nextTransport))) {
      provider.web_search_policy = null;
      if (savedSearchReview?.key === provider.key) savedSearchReview = null;
      syncSearchPolicyControl(provider);
    }
    if (field === 'base_url') {
      const meta = newProviderKeys.get(providerKey);
      if (meta?.unconfirmedBaseUrl) meta.unconfirmedBaseUrl = false;
    }
    if (field === 'id' || field === 'profile' || field === 'base_url') {
      cancelAutoDiscovery({clearStatus: true});
      if (discovery && discovery.providerKey === providerKey) {
        closeDiscovery({silent: true});
        status('settings-status', '服务商目标已编辑；请重新打开“发现模型”。', 'is-ok');
      }
    }
    if (previousCredentials || field === 'id' || field === 'base_url') syncCredentialDot(provider);
    recomputeDirty();
    if (field === 'name') renderDefaults();
    if (['name','id','enabled'].includes(field)) {
      providerViews.get(provider.key)?.updateTitle();
      syncProviderRail();
    }
    if (field === 'profile' || field === 'plugin' || field === 'web_search') renderProviders();
    if (field === 'profile' || field === 'plugin') $(fieldId(provider, field))?.focus?.({preventScroll:true});
  }
  function syncModelOutputPlaceholders(model) {
    const budget = $(fieldId(model, 'output_tokens'));
    if (budget) budget.placeholder = String(automaticOutput(model, providerLimits, providerDefaults));
  }
  function updateModelField(providerKey, modelKey, field, value) {
    if (busy) return;
    const provider = draft?.providers?.find(item => item.key === providerKey);
    const model = provider?.models?.find(item => item.key === modelKey);
    if (!model || !MODEL_FIELDS.has(field)) return;
    if (field === 'enabled') model.enabled = value === true;
    else if (field === 'vision') model.vision = value === true;
    else if (field === 'thinking') model.thinking = value === true;
    else if (field === 'tools') model.tools = value === true;
    else if (field === 'responses_dynamic_tools' || field === 'responses_configuration_updates'
        || field === 'responses_unencrypted_reasoning_replay') {
      if (value === true && provider.profile !== 'open_ai_responses') return;
      if (Object.hasOwn(model.extra, field)) model.extra[field] = value === true;
      if (provider.profile !== 'open_ai_responses') providerViews.get(provider.key).refreshModels();
    }
    else if (field === ANTHROPIC_EMPTY_SIGNATURE) {
      const anthropic = provider.profile === 'anthropic_messages';
      if (!Object.hasOwn(model.extra, field) || (value === true && !anthropic)) return;
      model.extra[field] = value === true;
      if (!anthropic) providerViews.get(provider.key).refreshModels();
    }
    else if (field === 'vision_enabled') {
      if (Object.hasOwn(model.extra, 'vision_enabled')) model.extra.vision_enabled = value === true;
    } else if (field === 'output_tokens') {
      if (Object.hasOwn(model.extra, 'output_tokens')) {
        const raw = String(value ?? '').trim();
        model.extra.output_tokens = raw === '' ? null : Number(raw);
      }
    } else if (field === 'id' || (field === 'wire_model' && automaticModelIds.has(model))) {
      const previous = model.id;
      if (field === 'id') {
        automaticModelIds.delete(model);
        model.id = String(value ?? '');
      } else {
        model.wire_model = value;
        const base = value.trim().replace(/[^A-Za-z0-9_.-]+/g,'-').replace(/^-+|-+$/g,'') || 'model-1';
        const used = new Set(provider.models.filter(other=>other!==model).map(other=>other.id));
        model.id = uniqueDiscoveryId(base, used, limitValue(providerLimits,'max_id_bytes'));
        $(fieldId(model,'id')).value = model.id;
      }
      if (draft.default?.provider_id === provider.id && draft.default?.model_id === previous) draft.default.model_id = model.id;
      renderDefaults();
    } else {
      model[field] = String(value ?? '');
      if (field === 'label') renderDefaults();
      if (field === 'context_window' || field === 'max_output_tokens') syncModelOutputPlaceholders(model);
    }
    modelViews.get(provider.key + '\u0000' + model.key)?.refresh(field);
    if (['id','wire_model','label'].includes(field)) providerViews.get(provider.key)?.updateCount();
    recomputeDirty();
  }
  function renderApiKey(grid, provider, canEditCredentials, canDiscoverModels) {
    let pastePending = false, pasteTimer = null;
    const clearOwnPasteTimer = () => {
      if (pasteTimer !== null) {
        clearTimeout(pasteTimer);
        pasteTimers.delete(pasteTimer);
        pasteTimer = null;
      }
    };
    let clear = null;
    const saved = savedProviderTargets.get(provider.id);
    if (canEditCredentials && !newProviderKeys.has(provider.key) && (saved?.api_key_file || saved?.api_key_env || credentialStates[provider.id] === 'configured')) {
      clear = el(doc, 'button', 'settings-clear-credentials', clearCredentialKeys.has(provider.key) ? '保存时清除密钥' : '清除已保存密钥');
      clear.type = 'button'; clear.id = fieldId(provider, 'clear-credentials');
      clear.onclick = () => clearProviderCredentials(provider.key);
    }
    const apiKey = textField(grid, fieldId(provider, 'api-key'), isCodingPlan(provider) ? '订阅密钥' : 'API 密钥（直填）', '',
      (value, event) => {
        if (!credentialsAvailable()) return;
        const fromPaste = pastePending || event?.inputType === 'insertFromPaste';
        pastePending = false;
        clearOwnPasteTimer();
        if (value) {
          pendingKeys.set(provider.key, value);
          clearCredentialKeys.delete(provider.key);
          if (clear) clear.textContent = '清除已保存密钥';
        } else { pendingKeys.delete(provider.key); cancelAutoDiscovery({clearStatus: true}); }
        syncCredentialDot(provider);
        recomputeDirty();
        if (fromPaste && value && provider.models.length === 0) {
          void autoDiscoverFirstModel(provider.key, value);
        }
      },
      {type: 'password', placeholder: isCodingPlan(provider) ? '粘贴套餐专用密钥' : '直接粘贴 API 密钥',
       hint: canEditCredentials
         ? (canDiscoverModels
           ? '密钥不回显，留空保留原值。粘贴密钥后若尚无模型将自动检测并添加首个模型。'
           : '密钥不回显，留空保留原值。')
         : '当前 Core 不支持托管密钥，请在下方高级选项配置环境变量或文件。',
       className: 'settings-field-wide', action: clear});
    apiKey.autocomplete = 'new-password';
    apiKey.disabled = !canEditCredentials;
    apiKey.value = '';
    if (canEditCredentials && canDiscoverModels && typeof apiKey.addEventListener === 'function') {
      apiKey.addEventListener('paste', () => {
        pastePending = true;
        clearOwnPasteTimer();
        pasteTimer = setTimeout(() => {
          pasteTimers.delete(pasteTimer);
          pasteTimer = null;
          if (!pastePending) return;
          pastePending = false;
          if (!credentialsAvailable() || busy !== null || !isOpen()
              || !draft?.providers?.includes(provider)) return;
          const candidate = apiKey.value;
          if (!candidate || !candidate.trim() || provider.models.length > 0) return;
          pendingKeys.set(provider.key, candidate);
          clearCredentialKeys.delete(provider.key);
          syncCredentialDot(provider);
          recomputeDirty();
          void autoDiscoverFirstModel(provider.key, candidate);
        }, 0);
        pasteTimers.add(pasteTimer);
      });
    }
  }
  function providerNode(provider, {canEditCredentials, canDiscoverModels}) {
    const subscription = isOpenAiOAuth(provider);
    const plan = isCodingPlan(provider);
    const protocolV2 = subscription || provider.provider_version === 2;
    const showDiscovery = !protocolV2 || !!discoveryPlan(provider);
    canDiscoverModels = canDiscoverModels && showDiscovery;
    const card = el(doc, 'section', 'settings-provider' + (provider.key === railProviderKey ? ' is-active' : ''));
    card.dataset.providerKey = provider.key;
    const collapsed = collapsedProviders.has(provider.key);
    const head = el(doc, 'header', 'settings-provider-head');
    const identity = el(doc, 'div', 'settings-provider-identity');
    const title = el(doc, 'h3');
    const toggle = el(doc, 'button', 'settings-provider-toggle');
    const nameLabel = el(doc, 'span');
    toggle.append(nameLabel);
    title.append(toggle);
    const dot = el(doc, 'span', 'settings-credential-dot');
    dot.id = 'settings-provider-' + provider.key + '-credential-summary';
    dot.setAttribute?.('role', 'img');
    syncCredentialDot(provider, dot);
    const titleRow = el(doc, 'div', 'settings-provider-title');
    titleRow.append(title, dot);
    identity.append(titleRow);
    const badges = el(doc, 'div', 'settings-provider-badges');
    const disabledBadge = el(doc, 'span', 'badge is-warn', '已停用');
    badges.append(disabledBadge);
    const profileTag = subscription ? 'OpenAI OAuth' : plan ? '编程订阅' : protocolV2 ? 'PA v2' : PROFILE_SHORT_LABELS[provider.profile];
    const profileBadge = el(doc, 'span', 'badge', profileTag);
    const modelJump = el(doc, 'select', 'settings-model-jump');
    modelJump.setAttribute('aria-label','定位模型');
    modelJump.title = '定位模型';
    modelJump.onchange = () => {
      const target = modelViews.get(provider.key + '\u0000' + modelJump.value);
      modelJump.value = '';
      if (!target) return;
      setCollapsed(false);
      target.setCollapsed(false);
      target.toggle.focus({preventScroll:true});
      target.card.scrollIntoView?.({block:'start'});
    };
    badges.append(profileBadge, modelJump);
    const probeInfo = probeStates.get(provider.key);
    if (probeInfo?.text) badges.append(el(doc, 'span', 'badge ' + (probeInfo.kind || ''), probeInfo.text));
    identity.append(badges);
    const actions = el(doc, 'div', 'settings-provider-actions');
    toggle.type = 'button';
    toggle.id = fieldId(provider, 'toggle');
    toggle.setAttribute('aria-expanded', String(!collapsed));
    toggle.setAttribute('aria-controls', 'settings-provider-body-' + provider.key);
    function updateTitle() {
      const name = provider.name || provider.id || '未命名服务商';
      nameLabel.textContent = name;
      toggle.title = name;
      toggle.setAttribute('aria-label', (collapsedProviders.has(provider.key) ? '展开服务商 ' : '收起服务商 ') + name);
      profileBadge.hidden = !profileTag || profileTag === name;
      disabledBadge.hidden = provider.enabled !== false;
    }
    updateTitle();
    function setCollapsed(next) {
      if (next) collapsedProviders.add(provider.key);
      else collapsedProviders.delete(provider.key);
      updateTitle();
      toggle.setAttribute('aria-expanded', String(!next));
      body.hidden = next;
    }
    toggle.onclick = () => {
      const next = !body.hidden;
      setCollapsed(next);
      if (!next) selectRailProvider(provider.key);
    };
    const discover = el(doc, 'button', 'settings-discovery-open', '发现模型');
    discover.type = 'button';
    discover.id = fieldId(provider, 'discover');
    discover.setAttribute('aria-haspopup', 'dialog');
    discover.setAttribute('aria-controls', 'settings-discovery-dialog');
    discover.disabled = !canDiscoverModels;
    discover.title = discover.disabled
      ? '服务端不支持发现模型；服务商设置仍可保存'
      : '显式向该服务商请求模型列表（仅管理 GET；不推理、不自动重试、不自动保存）';
    discover.onclick = () => { openDiscovery(provider.key); };
    if (showDiscovery) actions.append(discover);
    if (!protocolV2 && probeProvider && canProbeProvider() && !newProviderKeys.has(provider.key)) {
      const targetModel = provider.models.find(m => m.enabled !== false && m.id) ?? provider.models.find(m => m.id);
      const probe = el(doc, 'button', 'settings-provider-test', probeStates.get(provider.key)?.busy ? '测试中…' : '测试连接');
      probe.type = 'button';
      probe.id = fieldId(provider, 'test');
      probe.disabled = !targetModel || !!probeStates.get(provider.key)?.busy || busy !== null;
      probe.title = targetModel ? '使用已保存配置测试该服务商连通性（不调用推理）' : '请先添加并保存至少一个模型';
      probe.onclick = () => { void testSavedProvider(provider.key); };
      actions.append(probe);
    }
    if (newProviderKeys.has(provider.key)) {
      const cancel = el(doc, 'button', 'settings-cancel-new', '取消新增');
      cancel.type = 'button'; cancel.id = fieldId(provider, 'cancel');
      cancel.setAttribute('aria-label', '取消新增服务商 ' + (provider.name || provider.id || '未命名'));
      cancel.onclick = () => cancelNewProvider(provider.key);
      actions.append(cancel);
    } else {
      const remove = el(doc, 'button', 'danger settings-delete', '删除服务商');
      remove.type = 'button'; remove.id = fieldId(provider, 'delete');
      remove.setAttribute('aria-label', '删除服务商 ' + (provider.name || provider.id || '未命名'));
      remove.onclick = () => deleteProvider(provider.key);
      actions.append(remove);
    }
    head.append(identity, actions); card.append(head);
    const body = el(doc, 'div', 'settings-provider-body');
    body.id = 'settings-provider-body-' + provider.key;
    body.hidden = collapsed;
    const setup = el(doc, 'div', 'settings-provider-setup');
    const modelsColumn = el(doc, 'div', 'settings-provider-models');
    const grid = el(doc, 'div', 'settings-grid');
    const advanced = el(doc, 'details', 'settings-advanced');
    advanced.id = fieldId(provider,'advanced');
    advanced.append(el(doc, 'summary', '', '高级设置'));
    textField(subscription || plan ? advanced : grid, fieldId(provider, 'id'), '服务商 ID', provider.id,
      value => updateProviderField(provider.key, 'id', value), {hint: '字母、数字、点、下划线或连字符。', maxLength: limitValue(providerLimits, 'max_id_bytes')});
    textField(grid, fieldId(provider, 'name'), '显示名称', provider.name,
      value => updateProviderField(provider.key, 'name', value), {maxLength: limitValue(providerLimits, 'max_label_bytes')});
    const profileChoices = [['deep_seek', 'DeepSeek 原生'], ['open_ai', 'OpenAI 兼容'],
      ['open_ai_responses', 'OpenAI Responses'], ['anthropic_messages', 'Anthropic Messages']];
    if (provider.profile && !profileChoices.some(([value]) => value === provider.profile)) {
      profileChoices.push([provider.profile, '未知协议（原值：' + provider.profile + '）']);
    }
    if (subscription) {
      const panel = el(doc, 'div', 'settings-oauth');
      panel.setAttribute('aria-live', 'polite');
      if (!oauthAvailable()) panel.append(el(doc, 'span', 'hint', 'OpenAI OAuth 不可用，请检查插件与服务端版本。'));
      else if (activeTab === 'provider' && isOpen()) oauth.mount(provider, panel);
      setup.append(panel);
    } else if (protocolV2) {
      advanced.append(el(doc, 'p', 'hint', plan ? '接口地址 · ' + provider.base_url : 'PA v2 · ' + provider.plugin));
    } else selectField(grid, fieldId(provider, 'profile'), '协议类型', provider.profile,
      profileChoices, value => updateProviderField(provider.key, 'profile', value));
    const plugins = adapterPlugins(adapterCapabilities, provider.profile);
    const routes = plugins?.filter(row => row.id !== OPENAI_OAUTH && row.id !== CODING_PLANS) ?? (provider.profile === 'deep_seek' && providerDefaults?.preset_plugins?.includes('deepseek')
      ? [{id:'deepseek', web_search:true}] : []);
    const showRoute = !protocolV2 && (routes.length > 0 || !!provider.plugin);
    if (showRoute) {
      const pluginLabel = id => id === 'deepseek' ? 'DeepSeek 预置插件' : id + ' 插件';
      const choices = [['', '内置 Chat 适配'], ...routes.map(row => [row.id, pluginLabel(row.id)])];
      if (provider.plugin && !routes.some(row => row.id === provider.plugin)) {
        choices.push([provider.plugin, pluginLabel(provider.plugin) + '（未安装或未启用）']);
      }
      selectField(grid, fieldId(provider, 'plugin'), provider.profile === 'deep_seek' ? 'DeepSeek 调用方式' : '调用方式', provider.plugin || '', choices,
        value => updateProviderField(provider.key, 'plugin', value));
    }
    if (!subscription && !plan) textField(grid, fieldId(provider, 'base_url'), '接口地址', provider.base_url,
      value => updateProviderField(provider.key, 'base_url', value),
      {className: showRoute ? 'settings-field-wide' : '', placeholder: 'https://api.example.com/v1', maxLength: limitValue(providerLimits, 'max_base_url_bytes'),
       hint: 'Anthropic 可只填域名；自定义网关填完整路径。'});
    if (provider.account_ref && !subscription) {
      grid.append(el(doc, 'span', 'badge', '插件账号 · ' + provider.account_ref));
    } else if (!subscription) renderApiKey(grid, provider, canEditCredentials, canDiscoverModels && !protocolV2);
    // Provider switches are one coherent block instead of loose grid cells.
    const behaviors = el(doc, 'div', 'settings-toggle-group');
    const behaviorsTitle = el(doc, 'p', 'settings-toggle-group-title', '行为与开关');
    behaviors.append(behaviorsTitle);
    toggleField(behaviors, fieldId(provider, 'enabled'), '启用该服务商', provider.enabled,
      checked => updateProviderField(provider.key, 'enabled', checked),
      {help: '停用后不可用于新会话。'});
    const searchPlugins = searchRoutes(routes, provider.profile, provider.plugin);
    const searchable = searchPlugins.some(row => row.web_search === true);
    if (!subscription && !provider.account_ref && (searchable || provider.web_search)) {
      const extract = searchPlugins.some(row => row.web_search === true && row.web_extract === true);
      const help = extract ? '搜索和网页提取共用该服务商。提取时将完整网址交给该服务商，每次单独审批。搜索授权仅适用于搜索。'
        : '允许通过该服务商搜索网页。';
      toggleField(behaviors, fieldId(provider, 'web_search'), extract ? '用作网页搜索与提取服务' : '用作网页搜索服务', provider.web_search,
        checked => updateProviderField(provider.key, 'web_search', checked),
        plugins && !searchable ? {hint:'当前没有可用的搜索插件，已保留原设置。'} : {help});
      if (provider.profile === 'deep_seek' && searchPolicySupported && (searchPolicy(provider.web_search_policy) || provider.web_search)) {
        const review = searchReviewFor(provider);
        const policy = searchPolicy(provider.web_search_policy);
        const choice = toggleField(behaviors, fieldId(provider, 'web_search_policy'), '信任已核对的搜索端点与传输配置',
          policy !== null, checked => updateSearchPolicy(provider, checked),
          {help: searchReviewHelp(review),
           helpId: fieldId(provider, 'web_search_policy_hint')});
        choice.disabled = providerRefreshRequired || (!review && !policy);
      }
    }
    setup.append(grid, behaviors);
    if (canEditCredentials && !subscription && !provider.account_ref)
      advanced.append(el(doc, 'p', 'hint', '直填密钥保存在服务端私有文件中（0600）。'));
    const timeoutGrid = el(doc, 'div', 'settings-grid');
    for (const [field, label] of [['connect_timeout_ms', '连接超时（毫秒）'],
      ['idle_timeout_ms', '空闲超时（毫秒）'], ['total_timeout_ms', '总超时（毫秒）']]) {
      textField(timeoutGrid, fieldId(provider, field), label, provider[field],
        value => updateProviderField(provider.key, field, value), {type: 'number', min: 1, max: limitValue(providerLimits, 'max_timeout_ms')});
    }
    advanced.append(timeoutGrid);
    const credentialAdvanced = el(doc, 'details', 'settings-advanced settings-subadvanced');
    credentialAdvanced.append(el(doc, 'summary', '', plan ? '环境变量/文件来源' : '环境变量/文件来源与代理'));
    if (!provider.account_ref) {
      textField(credentialAdvanced, fieldId(provider, 'api_key_env'), 'API 密钥 环境变量名', provider.api_key_env,
        value => updateProviderField(provider.key, 'api_key_env', value),
        {hint: '只存变量名；直填密钥优先。'});
      textField(credentialAdvanced, fieldId(provider, 'api_key_file'), 'API 密钥 文件', provider.api_key_file,
        value => updateProviderField(provider.key, 'api_key_file', value),
        {placeholder: '/run/secrets/provider.key', maxLength: limitValue(providerLimits, 'max_api_key_file_bytes'),
         hint: '只存绝对路径，权限须为 0600；直填密钥优先。'});
    }
    if (!plan) {
      textareaField(credentialAdvanced, fieldId(provider, 'headersText'), '请求头 JSON', provider.headersText,
        value => updateProviderField(provider.key, 'headersText', value),
        '仅支持 { "value_env": "变量名" }。');
      textareaField(credentialAdvanced, fieldId(provider, 'proxyText'), '代理 JSON', provider.proxyText,
        value => updateProviderField(provider.key, 'proxyText', value),
        '支持 url 或 url_env，null 跟随全局网络设置。');
    }
    if (!subscription) advanced.append(credentialAdvanced);
    setup.append(advanced);
    const support = renderAdapterCapabilities(doc, adapterCapabilities, provider.profile, provider.plugin);
    if (support && !plan) setup.append(support);
    const modelsHead = el(doc, 'div', 'settings-models-head');
    modelsHead.append(el(doc, 'h4', '', '模型'));
    const addModelBtn = el(doc, 'button', '', '添加模型');
    addModelBtn.type = 'button'; addModelBtn.onclick = () => addModel(provider.key);
    addModelBtn.disabled = !plain(providerDefaults?.model);
    addModelBtn.title = addModelBtn.disabled ? 'Core 未提供默认模型模板' : '';
    modelsHead.append(addModelBtn); modelsColumn.append(modelsHead);
    const modelsHost = el(doc, 'div', 'settings-models');
    function updateCount() {
      const enabledCount = provider.models.filter(m => m.enabled !== false).length;
      modelJump.disabled = !provider.models.length;
      modelJump.replaceChildren(option('', `${enabledCount}/${provider.models.length} 模型`),
        ...provider.models.map(model => option(model.key, model.label || model.id || '未命名模型')));
      modelJump.value = '';
    }
    function refreshModels() {
      updateCount();
      const nodes = provider.models.length
        ? provider.models.map(model => modelNode(provider, model))
        : [el(doc, 'p', 'settings-model-empty', addModelBtn.disabled ? '当前 Core 未提供模型模板，请重新读取或升级 Core。' : canDiscoverModels
          ? '可通过「发现模型」导入，或点「添加模型」填写服务商提供的模型名。'
          : '点「添加模型」填写服务商提供的模型名。')];
      modelsHost.replaceChildren(...nodes);
    }
    refreshModels();
    const footer = el(doc, 'footer', 'settings-provider-footer');
    const collapse = el(doc, 'button', 'settings-provider-toggle', '收起此服务商');
    collapse.type = 'button';
    collapse.id = fieldId(provider, 'collapse-bottom');
    collapse.setAttribute('aria-controls', body.id);
    collapse.onclick = () => { setCollapsed(true); toggle.focus(); };
    footer.append(collapse);
    modelsColumn.append(modelsHost);
    body.append(setup, modelsColumn, footer);
    function appendModel(model) {
      if (provider.models.length === 1) modelsHost.replaceChildren();
      modelsHost.append(modelNode(provider,model));
      updateCount();
    }
    providerViews.set(provider.key, {card, body, toggle, setCollapsed, refreshModels, appendModel, updateCount, updateTitle});
    card.append(body);
    return card;
  }
  function modelNode(provider, model) {
    const card = el(doc, 'article', 'settings-model');
    card.dataset.modelKey = model.key;
    const collapsed = collapsedModels.has(model.key);
    const head = el(doc, 'header', 'settings-model-head');
    const identity = el(doc, 'div', 'settings-model-identity');
    const title = el(doc, 'h4');
    identity.append(title);
    const summary = el(doc, 'p', 'hint settings-model-summary');
    summary.id = 'settings-model-' + model.key + '-summary';
    identity.append(summary);
    const actions = el(doc, 'div', 'settings-model-actions');
    const body = el(doc, 'div', 'settings-model-body');
    body.id = 'settings-model-body-' + model.key;
    body.hidden = collapsed;
    const toggle = el(doc, 'button', 'settings-model-toggle', collapsed ? '展开' : '收起');
    toggle.type = 'button';
    toggle.id = fieldId(model, 'toggle');
    toggle.setAttribute('aria-expanded', String(!collapsed));
    toggle.setAttribute('aria-controls', body.id);
    function setCollapsed(next) {
      if (next) collapsedModels.add(model.key); else collapsedModels.delete(model.key);
      toggle.textContent = next ? '展开' : '收起';
      toggle.setAttribute('aria-expanded', String(!next));
      toggle.setAttribute('aria-label', (next ? '展开模型 ' : '收起模型 ') + (model.label || model.id || '未命名'));
      body.hidden = next;
    }
    toggle.onclick = () => {
      const next = !body.hidden;
      setCollapsed(next);
      if (!next) selectRailProvider(provider.key);
    };
    const remove = el(doc, 'button', 'danger settings-delete', '删除模型');
    remove.type = 'button';
    remove.onclick = () => deleteModel(provider.key, model.key);
    actions.append(toggle, remove);
    head.append(identity, actions);
    card.append(head, body);
    const paneTabs = el(doc, 'div', 'settings-model-tabs');
    paneTabs.setAttribute('role', 'tablist');
    paneTabs.setAttribute('aria-label', '模型配置分区');
    const paneHost = el(doc, 'div', 'settings-model-panes');
    const panes = {}, tabButtons = {};
    let activePane = modelPanes.get(model.key) ?? 'base';
    function addPane(name, label) {
      const tab = el(doc, 'button', 'settings-model-tab', label);
      tab.type = 'button';
      tab.hidden = false;
      tab.id = fieldId(model, 'pane-' + name);
      tab.setAttribute('role', 'tab');
      tab.setAttribute('aria-controls', fieldId(model, 'pane-panel-' + name));
      const panel = el(doc, 'div', 'settings-model-pane');
      panel.id = fieldId(model, 'pane-panel-' + name);
      panel.setAttribute('role', 'tabpanel');
      panel.setAttribute('aria-labelledby', tab.id);
      tab.onclick = () => selectPane(name);
      tabButtons[name] = tab; panes[name] = panel;
      paneTabs.append(tab); paneHost.append(panel);
    }
    function selectPane(name) {
      if (!panes[name] || tabButtons[name]?.hidden) name = 'base';
      activePane = name; modelPanes.set(model.key, name);
      for (const [key, tab] of Object.entries(tabButtons)) {
        const selected = key === activePane;
        tab.setAttribute('aria-selected', String(selected));
        tab.tabIndex = selected ? 0 : -1;
        tab.className = 'settings-model-tab' + (selected ? ' is-active' : '');
        panes[key].hidden = !selected;
      }
    }
    paneTabs.onkeydown = event => {
      const names = Object.keys(tabButtons).filter(name => !tabButtons[name].hidden);
      const current = names.findIndex(name => tabButtons[name] === event.target);
      if (current < 0) return;
      let next = null;
      if (event.key === 'ArrowRight') next = names[(current + 1) % names.length];
      else if (event.key === 'ArrowLeft') next = names[(current - 1 + names.length) % names.length];
      else if (event.key === 'Home') next = names[0];
      else if (event.key === 'End') next = names[names.length - 1];
      else return;
      event.preventDefault?.();
      selectPane(next);
      tabButtons[next]?.focus?.();
    };
    addPane('base', '基础配置'); addPane('thinking', '思考挡位'); addPane('advanced', '高级');
    body.append(paneTabs, paneHost);
    const names = el(doc, 'div', 'settings-grid settings-model-names');
    const grid = el(doc, 'div', 'settings-grid'); panes.base.append(names,grid);
    textField(names, fieldId(model, 'wire_model'), '请求模型名', model.wire_model,
      value => updateModelField(provider.key, model.key, 'wire_model', value),
      {className:'settings-field-wide', hint:automaticModelIds.has(model) ? '请将模板名称替换为服务商提供的模型名，包括路径和版本号。' : '按服务商提供的名称填写，包括路径和版本号。'});
    textField(names, fieldId(model, 'label'), '显示名称', model.label,
      value => updateModelField(provider.key, model.key, 'label', value), {placeholder:'选填，留空显示模型 ID',maxLength: limitValue(providerLimits, 'max_label_bytes')});
    textField(names, fieldId(model, 'id'), '模型 ID', model.id,
      value => updateModelField(provider.key, model.key, 'id', value), {hint: automaticModelIds.has(model)
        ? '根据请求模型名生成。手动修改后固定。' : '用于本地引用，修改时请留意已有配置。', maxLength: limitValue(providerLimits, 'max_id_bytes')});
    textField(grid, fieldId(model, 'context_window'), '上下文窗口（输入与输出合计）', model.context_window,
      value => updateModelField(provider.key, model.key, 'context_window', value),
      {type: 'number', min: 1, max: limitValue(providerLimits, 'max_tokens')});
    textField(grid, fieldId(model, 'max_output_tokens'), '最大输出词元数', model.max_output_tokens,
      value => updateModelField(provider.key, model.key, 'max_output_tokens', value),
      {type: 'number', min: 1, max: limitValue(providerLimits, 'max_tokens'),
        placeholder: '自动', hint: '模型声明的输出上限，未知时留空。'});
    if (Object.hasOwn(model.extra, 'output_tokens')) {
      textField(grid, fieldId(model, 'output_tokens'), '输出词元预算',
        model.extra.output_tokens === null ? '' : String(model.extra.output_tokens),
        value => updateModelField(provider.key, model.key, 'output_tokens', value),
        {type: 'number', min: 1, max: limitValue(providerLimits, 'max_tokens'),
          placeholder: String(automaticOutput(model, providerLimits, providerDefaults)),
          hint: '每次请求预留的输出词元，留空使用框内的自动值。'});
    }
    const checks = el(doc, 'div', 'settings-model-checks'); panes.base.append(checks);
    checkField(checks, fieldId(model, 'enabled'), '启用该模型', model.enabled,
      checked => updateModelField(provider.key, model.key, 'enabled', checked));
    checkField(checks, fieldId(model, 'vision'), '声明视觉能力', model.vision,
      checked => updateModelField(provider.key, model.key, 'vision', checked));
    checkField(checks, fieldId(model, 'tools'), '允许工具调用（纯文本模型请关闭）', model.tools,
      checked => updateModelField(provider.key, model.key, 'tools', checked));
    // Keep issues actionable even while a model is collapsed. Switching the
    // protocol alone must never rewrite the model's saved options.
    const notices = el(doc,'div','settings-model-notices');
    identity.append(notices);
    function notice(pane) {
      const button = el(doc,'button','settings-model-notice');
      button.type = 'button';
      button.id = fieldId(model,'check-'+pane);
      button.hidden = true;
      button.onclick = () => {
        setCollapsed(false); selectPane(pane);
        selectRailProvider(provider.key);
        tabButtons[pane].focus();
      };
      notices.append(button);
      return text => { button.hidden = !text; button.textContent = text; };
    }
    const reportThinking = notice('thinking');
    let syncVision;
    if (Object.hasOwn(model.extra, 'vision_enabled')) {
      const activation = checkField(checks, fieldId(model, 'vision_enabled'), '激活视觉能力', model.extra.vision_enabled,
        checked => updateModelField(provider.key, model.key, 'vision_enabled', checked));
      const explanation = el(doc,'p','hint');
      const reportVision = notice('base');
      panes.base.append(explanation);
      syncVision = () => {
        const reason = !imageInputAllowed(provider, adapterCapabilities)
          ? (provider.profile === 'deep_seek' && !provider.plugin ? 'DeepSeek 原生协议不支持图片输入' : '当前调用方式不支持图片输入')
          : !model.vision ? '请先声明模型具备视觉能力' : '';
        activation.disabled = Boolean(reason && !model.extra.vision_enabled);
        explanation.hidden = !reason;
        explanation.textContent = reason + (model.extra.vision_enabled && reason ? '，请关闭视觉激活或调整配置。' : '');
        reportVision(model.extra.vision_enabled && reason ? '检查图片输入' : '');
      };
    }
    function buildThinkingEditor() {
      const policy = modelThinkingPolicy(adapterCapabilities, provider, model);
      let mappings = {};
      try { mappings = parseThinkingMap(model.thinking_level_mapText); } catch { /* preserve the draft until explicitly edited */ }
      return createModelThinkingEditor(doc, {
        title:isOpenAiOAuth(provider) ? 'OpenAI OAuth 推理强度' : isCodingPlan(provider) ? '订阅模型推理强度' : undefined,
        prefix:fieldId(model,'reasoning'),policy,report:reportThinking,
        initial:pausedThinking.get(model) ?? {enabled:model.thinking,levels:levelList(model.thinking_levels),map:mappings,defaultLevel:model.default_thinking_level},
        canEdit:()=>!busy,maxLevels:limitValue(providerLimits,'max_levels')??32,
        maxOutput:()=>model.extra?.output_tokens ?? automaticOutput(model, providerLimits, providerDefaults),
        update:value=>{
          // Turning thinking off sends no levels. Keep the previous choices only
          // while editing this draft, including through a provider re-render.
          if (value.enabled) pausedThinking.delete(model); else pausedThinking.set(model,value);
          model.thinking=value.enabled; model.thinking_levels=value.enabled ? value.levels.join(', ') : '';
          model.thinking_level_mapText=formatJson(value.enabled ? value.map : {});
          model.default_thinking_level=value.enabled ? value.defaultLevel : '';
          refresh();
          recomputeDirty();
        },
      });
    }
    let thinking = buildThinkingEditor();
    panes.thinking.append(thinking.section);
    const advanced = el(doc, 'div', 'settings-model-advanced');
    const responsesOnly = provider.profile !== 'open_ai_responses' &&
      (model.extra.responses_dynamic_tools || model.extra.responses_configuration_updates || model.extra.responses_unencrypted_reasoning_replay);
    const anthropicOnly = provider.profile !== 'anthropic_messages' && model.extra[ANTHROPIC_EMPTY_SIGNATURE];
    if (responsesOnly || anthropicOnly) {
      const original = responsesOnly ? 'Responses' : 'Anthropic';
      notice('advanced')(original+' 专用开关待处理');
      advanced.append(el(doc,'p','settings-model-warning','当前协议不支持 '+original+' 专用选项。请关闭对应开关，或切回原协议。'));
    }
    if (Object.hasOwn(model.extra, 'responses_dynamic_tools')
        && (provider.profile === 'open_ai_responses' || model.extra.responses_dynamic_tools)) {
      checkField(advanced, fieldId(model, 'responses_dynamic_tools'), '启用 Responses 动态工具续接', model.extra.responses_dynamic_tools,
        checked => updateModelField(provider.key, model.key, 'responses_dynamic_tools', checked));
      advanced.append(el(doc, 'p', 'settings-note', '端点和模型支持追加工具时启用；需显式选择思考挡位，同名工具变化会阻断。'));
    }
    if (Object.hasOwn(model.extra, 'responses_configuration_updates')
        && (provider.profile === 'open_ai_responses' || model.extra.responses_configuration_updates)) {
      checkField(advanced, fieldId(model, 'responses_configuration_updates'), '启用 Responses 思考挡位续接', model.extra.responses_configuration_updates,
        checked => updateModelField(provider.key, model.key, 'responses_configuration_updates', checked));
      advanced.append(el(doc, 'p', 'settings-note', '端点支持会话内调整思考挡位时启用；须在新的用户输入前生效。'));
    }
    if (Object.hasOwn(model.extra, 'responses_unencrypted_reasoning_replay')
        && (provider.profile === 'open_ai_responses' || model.extra.responses_unencrypted_reasoning_replay)) {
      const field = 'responses_unencrypted_reasoning_replay';
      const input = checkField(advanced, fieldId(model, field), '允许 Responses 回放未加密推理', model.extra[field],
        checked => updateModelField(provider.key, model.key, field, checked));
      const hint = el(doc, 'p', 'settings-note', '仅用于推理强度不是 none 的 Responses 推理请求，可能回放未加密的推理原文；不等同于加密续接状态。保存后新建会话生效。');
      hint.id = fieldId(model, field + '-hint');
      input.setAttribute('aria-describedby', hint.id);
      advanced.append(hint);
    }
    const emptySignature = model.extra[ANTHROPIC_EMPTY_SIGNATURE];
    // Keep an enabled option visible after changing protocols so it can be cleared.
    if (Object.hasOwn(providerDefaults?.model ?? {}, ANTHROPIC_EMPTY_SIGNATURE)
        && (provider.profile === 'anthropic_messages' || emptySignature === true)) {
      const field = ANTHROPIC_EMPTY_SIGNATURE;
      const input = checkField(advanced, fieldId(model, field), '允许 Anthropic 回放空签名思考', emptySignature,
        checked => updateModelField(provider.key, model.key, field, checked));
      const hint = el(doc, 'p', 'settings-note', '默认关闭并严格校验签名；仅在已验证网关接受空签名时开启。开启后仍向网关发送 thinking 块，空签名不是有效签名。保存后新建会话生效。');
      hint.id = fieldId(model, field + '-hint');
      input.setAttribute('aria-describedby', hint.id);
      advanced.append(hint);
    }
    panes.advanced.append(advanced);
    if (!advanced.childNodes.length) tabButtons.advanced.hidden = true;
    function refresh(field) {
      const name = model.label || model.id || '（新）';
      title.textContent = '模型 ' + name;
      summary.textContent = modelSummary(model);
      summary.title = summary.textContent;
      remove.setAttribute('aria-label','删除模型 '+name);
      toggle.setAttribute('aria-label',(body.hidden ? '展开模型 ' : '收起模型 ')+name);
      if (field==='enabled') providerViews.get(provider.key).updateCount();
      syncVision?.();
      if (field === 'wire_model' && isCodingPlan(provider)) {
        thinking = buildThinkingEditor();
        panes.thinking.replaceChildren(thinking.section);
      }
      if (field==='context_window' || field==='max_output_tokens' || field==='output_tokens') thinking.sync?.();
    }
    modelViews.set(provider.key + '\u0000' + model.key, {card, body, toggle, setCollapsed, refresh});
    refresh();
    selectPane(activePane);
    return card;
  }
  function modelSummary(model) {
    const name = model.label || model.id || '（未命名）';
    const parts = [model.enabled ? '已启用' : '未启用'];
    if (model.id && model.label && model.id !== model.label) parts.push('ID ' + model.id);
    const levels = levelList(model.thinking_levels);
    if (model.thinking) {
      parts.push(levels.length
        ? '思考 ' + levels.join(' / ') + (model.default_thinking_level ? '（默认 ' + model.default_thinking_level + '）' : '')
        : '已声明思考');
    } else parts.push('未启用思考');
    if (model.vision) parts.push('视觉');
    if (model.tools) parts.push('工具');
    if (model.context_window) parts.push('上下文 ' + model.context_window);
    parts.push('预留输出 ' + (model.extra?.output_tokens ?? automaticOutput(model, providerLimits, providerDefaults)));
    return name + '：' + parts.join(' · ');
  }
  function cancelNewProvider(providerKey) {
    if (busy || !draft) return;
    cancelAutoDiscovery();
    if (discovery && discovery.providerKey === providerKey) closeDiscovery({silent: true});
    const meta = newProviderKeys.get(providerKey);
    const index = draft.providers.findIndex(provider => provider.key === providerKey);
    if (index < 0) return;
    const [removed] = draft.providers.splice(index, 1);
    newProviderKeys.delete(providerKey);
    pendingKeys.delete(providerKey);
    clearCredentialKeys.delete(providerKey);
    collapsedProviders.delete(providerKey);
    if (draft.default?.provider_id === removed.id) draft.default = meta?.defaultBefore ?? null;
    renderProviders(); recomputeDirty(); renderDefaults();
    status('settings-status', '已取消新增；未写入服务端。', 'is-ok');
  }
  function clearProviderCredentials(providerKey) {
    if (busy || !credentialsAvailable()) return;
    cancelAutoDiscovery();
    pendingKeys.delete(providerKey);
    clearCredentialKeys.add(providerKey);
    recomputeDirty();
    renderProviders();
    status('settings-status', '保存时将清除该服务商已保存的密钥；不会删除外部文件。', 'is-ok', {autoClearMs: 0});
  }
  function selectRailProvider(key) {
    railProviderKey = key;
    for (const [providerKey, view] of providerViews) {
      view.card.className = 'settings-provider' + (providerKey === key ? ' is-active' : '');
    }
    for (const button of $('settings-provider-rail')?.children ?? []) {
      button.setAttribute('aria-pressed', String(button.dataset.providerKey === key));
    }
  }
  function syncProviderRail() {
    const rail = $('settings-provider-rail');
    if (!rail) return;
    const providers = draft?.providers ?? [];
    rail.hidden = providers.length < 2;
    if (rail.hidden) { rail.replaceChildren(); return; }
    const names = providers.map(provider => provider.name || provider.id || '未命名服务商');
    const buttons = providers.map((provider, index) => {
      const name = names[index];
      const duplicate = names.indexOf(name) !== names.lastIndexOf(name);
      const label = duplicate && provider.id ? name + ' · ' + provider.id : name;
      const item = el(doc, 'button', 'settings-provider-rail-item' + (provider.enabled === false ? ' is-disabled' : ''), label);
      item.type = 'button';
      item.dataset.providerKey = provider.key;
      item.setAttribute('aria-pressed', String(provider.key === railProviderKey));
      item.title = label + ' · ' + provider.models.length + ' 个模型';
      item.onclick = () => {
        selectRailProvider(provider.key);
        providerViews.get(provider.key)?.setCollapsed(false);
      };
      return item;
    });
    rail.replaceChildren(...buttons);
    const active = buttons.find(button => button.dataset.providerKey === railProviderKey);
    if (active && rail.scrollHeight > rail.clientHeight) rail.scrollTop = active.offsetTop - 4;
  }
  function pluginPresets() {
    return (adapterPlugins(adapterCapabilities, 'open_ai') ?? []).flatMap(row => {
      if (row.id === OPENAI_OAUTH && !oauthAvailable()) return [];
      if (row.id === CODING_PLANS) {
        return (row.plans ?? []).map(plan => ({
          ...plan, key:'plugin:' + plan.id, plugin:row.id, profile:row.profile,
        }));
      }
      return [{key:'plugin:' + row.id, id:row.id, name:row.id === OPENAI_OAUTH ? 'OpenAI OAuth' : row.id,
        profile:row.profile, plugin:row.id, base_url:textOf(row.default_base_url)}];
    });
  }
  function renderPluginPresets() {
    const host = $('settings-provider-presets');
    if (!host) return;
    for (const chip of host.querySelectorAll?.('[data-plugin-preset]') ?? []) chip.remove();
    for (const preset of pluginPresets()) {
      const chip = el(doc, 'button', 'settings-preset-chip', preset.name);
      chip.type = 'button';
      chip.dataset.pluginPreset = preset.id;
      chip.dataset.providerPreset = preset.key;
      chip.disabled = !!busy || !draft;
      chip.onclick = () => addProviderPreset(preset.key);
      const plans = $('settings-plan-presets');
      const isPlan = preset.plugin === CODING_PLANS || preset.plugin === OPENAI_OAUTH;
      const group = isPlan ? plans : $('settings-api-presets');
      (group ?? host).append(chip);
    }
  }
  function renderProviders() {
    oauth.retain(oauthAvailable() && activeTab === 'provider' && isOpen() ? draft?.providers : []);
    renderPluginPresets();
    const options = $('settings-add-options');
    if (options && draft) {
      const empty = draft.providers.length === 0;
      if (options.dataset.empty !== String(empty)) options.open = empty;
      options.dataset.empty = String(empty);
    }
    clearPasteTimers();
    const host = $('settings-providers');
    providerViews.clear(); modelViews.clear();
    if (!host) { syncProviderRail(); return; }
    if (!draft) { host.replaceChildren(el(doc, 'p', 'empty', '—')); syncProviderRail(); return; }
    if (!draft.providers.length) { host.replaceChildren(el(doc, 'p', 'empty', '从上方添加服务商，开始配置模型')); syncProviderRail(); return; }
    const keys = new Set(draft.providers.map(provider => provider.key));
    for (const key of [...collapsedProviders]) if (!keys.has(key)) collapsedProviders.delete(key);
    const modelKeys = new Set(draft.providers.flatMap(provider => provider.models.map(model => model.key)));
    for (const key of [...collapsedModels]) if (!modelKeys.has(key)) collapsedModels.delete(key);
    for (const key of [...modelPanes.keys()]) if (!modelKeys.has(key)) modelPanes.delete(key);
    if (!draft.providers.some(provider => provider.key === railProviderKey)) {
      const preferred = draft.providers.find(provider => provider.id === draft.default?.provider_id) ?? draft.providers[0];
      railProviderKey = preferred?.key ?? null;
    }
    const cardCapabilities = {canEditCredentials: credentialsAvailable(), canDiscoverModels: modelDiscoverySupported(state)};
    host.replaceChildren(...draft.providers.map(provider => providerNode(provider, cardCapabilities)));
    syncProviderRail();
  }
  function renderProviderWarnings() {
    const node = $('settings-provider-warnings'); if (!node) return;
    const labels = {
      provider_settings_file_invalid: '服务商设置文件损坏或不合法，已回退启动配置；下次保存会覆盖，原文件未被删除。',
      provider_settings_file_insecure: '服务商设置文件权限/链接不安全，已忽略；请检查 0600 权限和符号链接。',
      provider_settings_file_oversized: '服务商设置文件超过 1 MiB，已忽略。',
      provider_settings_file_unreadable: '服务商设置文件无法读取，已回退启动配置。',
      provider_key_cleanup_pending: '密钥文件清理尚未完成，当前配置已生效。检查目录权限后再次保存或重置可重试清理。',
    };
    const list = Array.isArray(providerWarnings) ? providerWarnings : [];
    node.hidden = list.length === 0;
    node.replaceChildren();
    for (const code of list.slice(0, 20)) node.append(el(doc, 'p', '', labels[code] ?? String(code)));
  }
  function renderAll() { renderProviders(); renderDefaults(); renderSource(); renderProviderWarnings(); renderDirty(); syncButtons(); }
  function uniqueId(base, used) {
    if (!used.has(base)) return base;
    let index = 2; while (used.has(base + '-' + index)) index++;
    return base + '-' + index;
  }
  function renderUndoBanner() {
    const bar = $('settings-provider-undo');
    if (!bar) return;
    const last = deletedProviders[deletedProviders.length - 1];
    bar.hidden = !last || !draft;
    if (!last || !draft) return;
    const label = last.provider.name || last.provider.id || '未命名';
    const text = $('settings-provider-undo-text');
    if (text) text.textContent = `已从草稿移除「${label}」（保存前不会生效）`;
    const btn = $('settings-provider-undo-btn');
    if (btn) { btn.disabled = busy !== null; btn.onclick = () => undoDeleteProvider(); }
  }
  function undoDeleteProvider() {
    if (busy || !draft || !deletedProviders.length) return;
    const entry = deletedProviders.pop();
    const at = Math.min(Math.max(0, entry.index), draft.providers.length);
    draft.providers.splice(at, 0, entry.provider);
    if (entry.pendingKey) pendingKeys.set(entry.provider.key, entry.pendingKey);
    if (entry.clearCred) clearCredentialKeys.add(entry.provider.key);
    if (!draft.default && entry.defaultWas) draft.default = {...entry.defaultWas};
    railProviderKey = entry.provider.key;
    recomputeDirty(); renderProviders(); renderDefaults(); renderUndoBanner();
    status('settings-status', `已恢复「${entry.provider.name || entry.provider.id}」到草稿。`, 'is-ok');
  }
  async function testSavedProvider(providerKey) {
    if (!draft || busy !== null || !probeProvider || !canProbeProvider()) return;
    const provider = draft.providers.find(item => item.key === providerKey);
    const targetModel = provider?.models?.find(m => m.enabled !== false && m.id) ?? provider?.models?.find(m => m.id);
    if (!provider || !targetModel) return;
    const seq = requestSequence, epoch = providerEpoch();
    const stillCurrent = () => state.authenticated && seq === requestSequence && epoch === providerEpoch()
      && !!draft?.providers?.some(item => item.key === providerKey);
    const started = Date.now();
    probeStates.set(providerKey, {busy: true, text: '测试中…', kind: ''});
    renderProviders();
    try {
      await probeProvider({provider_id: provider.id, model_id: targetModel.id});
      if (!stillCurrent()) return;
      const ms = Math.max(0, Date.now() - started);
      probeStates.set(providerKey, {busy: false, text: `连通 (${ms} ms)`, kind: 'is-ok'});
      status('settings-status', `${provider.name || provider.id} 连接正常（${ms} ms）。`, 'is-ok');
    } catch (error) {
      if (error?.status === 401) { onError(error, 'settings-status'); return; }
      if (!stillCurrent()) return;
      probeStates.set(providerKey, {busy: false, text: '连接失败', kind: 'is-error'});
      status('settings-status', `${provider.name || provider.id} 连接测试失败：${humanizeError(error)}`, 'is-error');
    } finally {
      if (stillCurrent()) renderProviders();
    }
  }
  function addProviderPreset(presetKey) {
    if (busy || !draft) return;
    const preset = [...PROVIDER_PRESETS, ...pluginPresets()].find(item => item.key === presetKey);
    if (!preset && presetKey?.startsWith('plugin:')) return;
    if (!preset) return addProvider();
    if (!plain(providerDefaults?.provider) || !plain(providerDefaults?.model)) {
      status('settings-status', 'Core 未提供默认模板；禁止新建服务商，请升级 Core 或重新读取。', 'is-error');
      return;
    }
    const providerId = uniqueId(preset.id, new Set(draft.providers.map(provider => provider.id)));
    const provider = emptyProviderDraft(providerDefaults.provider, providerId, nextKey('p'));
    provider.name = preset.name;
    provider.profile = preset.profile;
    provider.plugin = preset.plugin ?? '';
    provider.base_url = preset.base_url;
    if (isOpenAiOAuth(provider) || isCodingPlan(provider)) Object.assign(provider, {
      provider_version: 2, web_search: false,
      api_key_env: '', api_key_file: '', headersText: '{}', proxyText: 'null',
    });
    if (isCodingPlan(provider)) {
      const levels = preset.thinking_levels;
      const model = emptyModelDraft(providerDefaults.model, preset.model, nextKey('m'));
      Object.assign(model, {wire_model:preset.model, context_window:String(preset.context_window),
        vision:preset.vision, tools:true, thinking:levels.length > 0, thinking_levels:levels.join(', '),
        default_thinking_level:levels.includes('high') ? 'high' : '', thinking_level_mapText:'{}'});
      provider.models.push(model);
    }
    newProviderKeys.set(provider.key, {defaultBefore: draft.default ? {...draft.default} : null});
    collapsedProviders.delete(provider.key);
    railProviderKey = provider.key;
    draft.providers.push(provider);
    recomputeDirty(); renderProviders(); renderDefaults();
    if (isOpenAiOAuth(provider)) {
      status('settings-status', '登录 ChatGPT 后，可发现模型或手动添加。');
      $(fieldId(provider,'toggle'))?.focus?.();
      return;
    }
    const focusTarget = preset.local
      ? $('settings-provider-' + provider.key + '-base_url')
      : ($('settings-provider-' + provider.key + '-api-key') ?? $('settings-provider-' + provider.key + '-base_url'));
    focusTarget?.focus?.();
    if (isCodingPlan(provider)) {
      status('settings-status', '已预填 ' + preset.model + '，可按套餐修改。填写订阅密钥后保存。');
      return;
    }
    status('settings-status', preset.local
      ? `已添加 ${preset.name} 模板：确认本地地址后点「发现模型」或手动「添加模型」。`
      : (modelDiscoverySupported(state)
        ? `已添加 ${preset.name} 模板：粘贴 API 密钥后将自动检测并添加首个模型，也可手动「添加模型」。`
        : `已添加 ${preset.name} 模板：粘贴 API 密钥并手动「添加模型」后保存。`), 'is-ok');
  }
  function addProvider() {
    if (busy || !draft) return;
    if (!plain(providerDefaults?.provider) || !plain(providerDefaults?.model)) {
      status('settings-status', 'Core 未提供默认模板；禁止新建 服务商，请升级 Core 或重新读取。', 'is-error');
      return;
    }
    const providerId = uniqueId('provider-1', new Set(draft.providers.map(provider => provider.id)));
    const provider = emptyProviderDraft(providerDefaults.provider, providerId, nextKey('p'));
    newProviderKeys.set(provider.key, {defaultBefore: draft.default ? {...draft.default} : null, unconfirmedBaseUrl: true});
    collapsedProviders.delete(provider.key);
    railProviderKey = provider.key;
    draft.providers.push(provider);
    recomputeDirty(); renderProviders(); renderDefaults();
    const input = $('settings-provider-' + provider.key + '-id');
    input?.focus?.(); input?.select?.();
  }
  function addModel(providerKey) {
    if (busy || !draft) return;
    cancelAutoDiscovery({clearStatus: true});
    if (!plain(providerDefaults?.model)) {
      status('settings-status', 'Core 未提供默认模型模板；禁止新增模型，请升级 Core 或重新读取。', 'is-error');
      return;
    }
    const provider = draft.providers.find(item => item.key === providerKey);
    if (!provider) return;
    const modelId = uniqueId('model-1', new Set(provider.models.map(model => model.id)));
    const model = emptyModelDraft(providerDefaults.model, modelId, nextKey('m'));
    automaticModelIds.add(model);
    provider.models.push(model);
    collapsedModels.delete(model.key);
    const view = providerViews.get(provider.key);
    selectRailProvider(provider.key);
    view.setCollapsed(false);
    view.appendModel(model);
    recomputeDirty(); syncProviderRail(); renderDefaults();
    const input = $(fieldId(model,'wire_model'));
    input?.focus?.(); input?.select?.();
  }
  function deleteProvider(providerKey) {
    if (busy || !draft) return;
    cancelAutoDiscovery();
    if (discovery && discovery.providerKey === providerKey) closeDiscovery({silent: true});
    const index = draft.providers.findIndex(provider => provider.key === providerKey);
    if (index < 0) return;
    const [removed] = draft.providers.splice(index, 1);
    const defaultWas = draft.default?.provider_id === removed.id ? {...draft.default} : null;
    const savedPending = pendingKeys.get(providerKey) ?? null;
    const savedClear = clearCredentialKeys.has(providerKey);
    if (!newProviderKeys.has(providerKey)) {
      deletedProviders.push({index, provider: removed, defaultWas, pendingKey: savedPending, clearCred: savedClear});
      if (deletedProviders.length > 8) deletedProviders.shift();
    }
    newProviderKeys.delete(providerKey); pendingKeys.delete(providerKey); clearCredentialKeys.delete(providerKey); collapsedProviders.delete(providerKey); probeStates.delete(providerKey);
    if (defaultWas) draft.default = null;
    renderProviders(); recomputeDirty(); renderDefaults(); renderUndoBanner();
  }
  function deleteModel(providerKey, modelKey) {
    if (busy || !draft) return;
    const provider = draft.providers.find(item => item.key === providerKey);
    const index = provider?.models.findIndex(model => model.key === modelKey) ?? -1;
    if (!provider || index < 0) return;
    const [removed] = provider.models.splice(index, 1);
    if (draft.default?.provider_id === provider.id && draft.default?.model_id === removed.id) draft.default = null;
    recomputeDirty(); renderProviders(); renderDefaults();
  }
  function defaultProviderChanged() {
    if (busy || !draft) return;
    const providerId = $('settings-default-provider')?.value ?? '';
    if (!providerId) draft.default = null;
    else {
      const provider = draft.providers.find(item => item.id === providerId);
      const model = provider?.models.find(item => item.enabled) ?? provider?.models[0];
      draft.default = provider && model ? {provider_id: providerId, model_id: model.id} : null;
    }
    recomputeDirty(); renderDefaults();
  }
  function defaultModelChanged() {
    if (busy || !draft) return;
    const providerId = $('settings-default-provider')?.value ?? '';
    const modelId = $('settings-default-model')?.value ?? '';
    draft.default = providerId && modelId ? {provider_id: providerId, model_id: modelId} : null;
    recomputeDirty();
  }
  function editableFrom(result, method) {
    if (!plain(result)) throw new Error(method + ' 响应必须是 JSON 对象');
    // Legacy Core may omit the revision, but a failed or incomplete refresh
    // must not replace a previously reviewed CAS snapshot with an unguarded one.
    if (result.revision == null
        ? providerRevision !== null || result.search_policy_review !== undefined
        : typeof result.revision !== 'string' || !result.revision.trim()) {
      throw new Error(method + ' 返回的 revision 不合法');
    }
    const catalog = result.catalog;
    if (!plain(catalog) || !plain(catalog.providers)) throw new Error(method + ' 返回的 catalog 不合法');
    if (catalog.default !== null && catalog.default !== undefined && !plain(catalog.default)) {
      throw new Error(method + ' 返回的 default 不合法');
    }
    return catalog;
  }
  function applySanitized(catalog) {
    if (!plain(catalog) || !plain(catalog.providers)) throw new Error('provider.catalog 响应不合法');
    state.catalog = catalog;
    refreshCatalog(catalog);
    if (harness?.isLoaded()) harness.render();
  }
  function applyProviderDiagnostics(result) {
    // Always replace, never keep a previous Core's templates/limits. A Core
    // restart or version rollback can remove the fields without a clear().
    providerDefaults = plain(result?.defaults) ? result.defaults : null;
    providerLimits = plain(result?.limits) ? result.limits : null;
    adapterCapabilities = plain(result?.adapter_capabilities) ? result.adapter_capabilities : null;
    if (plain(result?.credential_state)) credentialStates = result.credential_state;
    if (result?.credentials_supported === true) credentialsSupported = true;
    else if (result?.credentials_supported === false) credentialsSupported = false;
    if (Array.isArray(result?.warnings)) {
      providerWarnings = result.warnings.filter(code => typeof code === 'string');
    }
  }
  function collapsedModelIdentities() {
    const ids = new Set();
    for (const provider of draft?.providers ?? []) {
      for (const model of provider.models ?? []) {
        if (collapsedModels.has(model.key)) ids.add(provider.id + '\u0000' + model.id);
      }
    }
    return ids;
  }
  function applyEditableCatalog(catalog, {preserveExpansion = false, searchPolicyReview} = {}) {
    const expanded = preserveExpansion
      ? new Set((draft?.providers ?? []).filter(provider => !collapsedProviders.has(provider.key)).map(provider => provider.id))
      : null;
    // Model keys are regenerated on every read, so the collapsed state has to
    // travel by the stable provider/model ids instead of the draft key.
    const collapsedModelsBefore = preserveExpansion ? collapsedModelIdentities() : null;
    const activeProviderBefore = preserveExpansion ? draft?.providers?.find(provider => provider.key === railProviderKey) : null;
    const panesBefore = new Map();
    if (preserveExpansion) {
      for (const provider of draft?.providers ?? []) {
        for (const model of provider.models ?? []) {
          const pane = modelPanes.get(model.key);
          if (pane) panesBefore.set(provider.id + '\u0000' + model.id, pane);
        }
      }
    }
    draft = fromEditableCatalog(catalog, providerDefaults ?? {});
    savedSearchReview = null;
    searchPolicySupported = searchPolicyReview !== undefined;
    const review = searchPolicyReview;
    if (plain(review) && Object.keys(review).length === 5 && typeof review.provider_id === 'string'
        && typeof review.profile === 'string' && typeof review.endpoint === 'string'
        && typeof review.binding_sha256 === 'string' && /^[0-9a-f]{64}$/.test(review.binding_sha256)) {
      const saved = draft.providers.find(provider => provider.id === review.provider_id
        && provider.profile === review.profile && provider.enabled && provider.web_search);
      const transportIdentity = reviewedTransportIdentity(review.transport);
      if (saved && transportIdentity !== null && transportIdentity === searchTransportIdentity(saved.headersText, saved.proxyText)) {
        savedSearchReview = {...review, transportIdentity, key: saved.key, baseUrl: saved.base_url};
      }
    }
    loaded = true;
    if (expanded) {
      collapsedProviders.clear();
      for (const provider of draft.providers) {
        if (!expanded.has(provider.id)) collapsedProviders.add(provider.key);
      }
    }
    if (collapsedModelsBefore) {
      collapsedModels.clear();
      for (const provider of draft.providers) {
        for (const model of provider.models) {
          if (collapsedModelsBefore.has(provider.id + '\u0000' + model.id)) collapsedModels.add(model.key);
        }
      }
    }
    if (preserveExpansion) {
      modelPanes.clear();
      for (const provider of draft.providers) {
        for (const model of provider.models) {
          const pane = panesBefore.get(provider.id + '\u0000' + model.id);
          if (pane) modelPanes.set(model.key, pane);
        }
      }
      if (activeProviderBefore) {
        const provider = draft.providers.find(item => item.id === activeProviderBefore.id);
        if (provider) railProviderKey = provider.key;
      }
    }
    savedProviderTargets = new Map();
    for (const [id, value] of Object.entries(catalog.providers ?? {})) {
      if (plain(value)) savedProviderTargets.set(id, {
        profile: textOf(value.profile),
        base_url: textOf(value.base_url),
        api_key_env: textOf(value.api_key_env).trim(),
        api_key_file: textOf(value.api_key_file).trim(),
      });
    }
  }
  async function refreshPluginCapabilities(enabledProviderIds) {
    if (!draft || busy || !supported()) return;
    if (!Array.isArray(adapterCapabilities?.plugins)) {
      providerDefaults = {...(providerDefaults ?? {}), preset_plugins: enabledProviderIds};
      renderProviders();
      return;
    }
    // Refresh only route metadata. The form may hold edits against its saved revision.
    const request = {sequence: requestSequence, epoch: providerEpoch()};
    const refresh = ++pluginRefreshSequence;
    try {
      const result = await callGlobalOrScoped('provider.settings.get', {});
      if (!current(request) || refresh !== pluginRefreshSequence || !Array.isArray(result?.adapter_capabilities?.plugins)) return;
      providerDefaults = {...(providerDefaults ?? {}), preset_plugins: enabledProviderIds};
      adapterCapabilities = result.adapter_capabilities;
      renderProviders();
    } catch (error) {
      if (current(request) && refresh === pluginRefreshSequence) onError(error, 'settings-status');
    }
  }
  async function loadProvider() {
    if (!ensureSupported() || busy) return;
    cancelAutoDiscovery();
    if (discovery) closeDiscovery({silent: true});
    busy = 'load'; syncButtons(); status('settings-status', '加载中…');
    const request = providerRequest();
    try {
      const result = await callGlobalOrScoped('provider.settings.get', {});
      if (!current(request)) return;
      const catalog = editableFrom(result, 'provider.settings.get');
      applyProviderDiagnostics(result);
      applyEditableCatalog(catalog, {searchPolicyReview: result.search_policy_review});
      pendingKeys.clear(); clearCredentialKeys.clear(); deletedProviders.length = 0; probeStates.clear(); renderUndoBanner(); newProviderKeys.clear();
      collapseAllProviders();
      providerRevision = result.revision ?? null;
      source = typeof result.source === 'string' ? result.source : null;
      sourceFile = typeof result.settings_file === 'string' ? result.settings_file : null;
      setBaseline(); dirty = false; providerRefreshRequired = false; renderAll();
      status('settings-status', '');
    } catch (error) {
      if (current(request)) onError(error, 'settings-status');
    } finally {
      if (current(request)) { busy = null; syncButtons(); }
    }
  }
  async function saveProvider() {
    if (!ensureSupported() || busy || oauth.updating()) return;
    cancelAutoDiscovery();
    if (discovery) closeDiscovery({silent: true});
    if (providerRefreshRequired) { status('settings-status', '服务商保存结果或目录尚未确认；请先“重新读取”再写入。', 'is-error'); return; }
    if (!loaded || !draft) { status('settings-status', '请先读取服务商设置再保存。', 'is-error'); return; }
    const hasDefault = Boolean(textOf(draft.default?.provider_id).trim() || textOf(draft.default?.model_id).trim());
    const autoDefault = hasDefault ? null : firstEnabledDefault(draft, adapterCapabilities, pendingKeys, clearCredentialKeys);
    const draftToSave = autoDefault ? {...draft, default: autoDefault} : draft;
    const saved = baseline ? JSON.parse(baseline) : null;
    const errors = validateDraft(draftToSave, providerLimits, adapterCapabilities, saved, providerDefaults);
    if (errors.length) {
      status('settings-status', '本地校验未通过：' + errors.slice(0, 8).join('；') + (errors.length > 8 ? '；……' : ''), 'is-error');
      return;
    }
    let catalog;
    try { catalog = toEditableCatalog(draftToSave); }
    catch (error) { onError(error, 'settings-status'); return; }
    const params = {catalog};
    if (plain(providerDefaults?.automatic_output_models)) params.explicit_output_limits = true;
    if (providerRevision !== null) params.expected_revision = providerRevision;
    const credentialProviderIds = new Set(), clearProviderIds = new Set();
    if (credentialsAvailable()) {
      const credentials = {};
      const clearCredentials = [];
      for (const provider of draft.providers) {
        const secret = pendingKeys.get(provider.key);
        if (typeof secret === 'string' && secret !== '') {
          const length = bytes(secret);
          if (!secret.trim() || length > 8192 || /[\u0000-\u001f\u007f]/.test(secret)) {
            status('settings-status', 'API 密钥 本地校验未通过：必须非空、trim 后非空、长度不超过 8192 字节且不能包含控制字符（未发送）。', 'is-error');
            return;
          }
          credentials[provider.id] = secret;
          credentialProviderIds.add(provider.id);
        }
        if (clearCredentialKeys.has(provider.key)) { clearCredentials.push(provider.id); clearProviderIds.add(provider.id); }
      }
      if (Object.keys(credentials).length) params.credentials = credentials;
      if (clearCredentials.length) params.clear_credentials = clearCredentials;
    }
    busy = 'save'; syncButtons();
    status('settings-status', credentialsAvailable()
      ? '保存中…'
      : '保存中…');
    const request = providerRequest();
    try {
      const result = await callGlobalOrScoped('provider.settings.save', params);
      if (!current(request)) return;
      if (!plain(result) || !plain(result.catalog?.providers)) throw new Error('provider.settings.save 响应缺少 catalog');
      forgetSecrets(); newProviderKeys.clear();
      providerRefreshRequired = true;
      applyProviderDiagnostics(result);
      renderProviderWarnings();
      applySanitized(result.catalog);
      source = typeof result.source === 'string' ? result.source : 'settings';
      // Receipt accepted: the one-time secret is gone and the read-back gate is
      // closed, so say "committed, re-reading" instead of "saving", and drop the
      // now-stale pending write/clear claims from the credential summaries.
      renderDirty(); syncButtons();
      showCredentialReadBackWait(new Set([...credentialProviderIds, ...clearProviderIds]));
      status('settings-status', PROVIDER_READBACK_PENDING, 'is-ok', {autoClearMs: 0});
      let fresh = null;
      try { fresh = await callGlobalOrScoped('provider.settings.get', {}); }
      catch (error) { if (error?.status === 401) throw error; }
      if (!current(request)) return;
      if (fresh) {
        try {
          const body = settingsScrollBody();
          const scrollTop = body?.scrollTop ?? 0;
          const freshCatalog = editableFrom(fresh, 'provider.settings.get');
          applyProviderDiagnostics(fresh);
          applyEditableCatalog(freshCatalog, {preserveExpansion: true, searchPolicyReview: fresh.search_policy_review});
          providerRevision = fresh.revision ?? null;
          source = typeof fresh.source === 'string' ? fresh.source : source;
          sourceFile = typeof fresh.settings_file === 'string' ? fresh.settings_file : null;
          setBaseline(); dirty = false; providerRefreshRequired = false; renderAll();
          if (body) body.scrollTop = scrollTop;
          status('settings-status', autoDefault
            ? '已保存服务商设置，并自动将「' + autoDefault.provider_id + ' / ' + autoDefault.model_id + '」设为默认模型；密码框已清空。'
            : '已保存服务商设置；已重新读取服务端目录，密码框已清空。', 'is-ok');
        } catch { fresh = null; }
      }
      if (!fresh) {
        const affected = new Set([...credentialProviderIds, ...clearProviderIds]);
        if (draft) {
          if (autoDefault) draft.default = {...autoDefault};
          for (const provider of draft.providers) {
            if (affected.has(provider.id)) { provider.api_key_env = ''; provider.api_key_file = ''; }
          }
        }
        savedProviderTargets = new Map();
        savedSearchReview = null;
        providerRefreshRequired = true; setBaseline(); dirty = false;
        renderProviders(); renderDefaults(); renderSource(); renderDirty(); syncButtons();
        status('settings-status', '已保存但回读失败，请重新读取；服务端保存已成功，密码框已清空。', 'is-error');
      }
    } catch (error) {
      if (current(request)) {
        if (providerWriteMayBeUncertain(error)) requireProviderRefresh();
        if (error?.status === 401) onError({status: 401, message: '登录已失效，请重新登录'}, 'settings-status');
        else status('settings-status', providerSaveError(error), 'is-error');
      }
    } finally {
      if (current(request)) { busy = null; syncButtons(); }
    }
  }
  async function resetProvider() {
    if (!ensureSupported() || busy) return;
    if (!loaded || providerRefreshRequired) { status('settings-status', '请先“重新读取”再恢复配置。', 'is-error'); return; }
    if (typeof globalThis.confirm === 'function'
        && !globalThis.confirm('恢复服务端启动配置？当前界面草稿会被替换，本地保存的服务商设置文件会被移除。')) return;
    cancelAutoDiscovery();
    if (discovery) closeDiscovery({silent: true});
    busy = 'reset'; syncButtons(); status('settings-status', '恢复中…');
    const request = providerRequest();
    let resetApplied = false;
    const params = {};
    if (providerRevision !== null) params.expected_revision = providerRevision;
    try {
      const result = await callGlobalOrScoped('provider.settings.reset', params);
      if (!current(request)) return;
      if (!plain(result) || !plain(result.catalog?.providers)) throw new Error('provider.settings.reset 响应缺少 catalog');
      resetApplied = true;
      providerRefreshRequired = true;
      forgetSecrets(); newProviderKeys.clear();
      applyProviderDiagnostics(result);
      renderProviderWarnings();
      applySanitized(result.catalog);
      source = typeof result.source === 'string' ? result.source : 'config';
      renderDirty(); syncButtons();
      showCredentialReadBackWait();
      status('settings-status', PROVIDER_READBACK_PENDING, 'is-ok', {autoClearMs: 0});
      const fresh = await callGlobalOrScoped('provider.settings.get', {});
      if (!current(request)) return;
      const catalog = editableFrom(fresh, 'provider.settings.get');
      applyProviderDiagnostics(fresh);
      applyEditableCatalog(catalog, {searchPolicyReview: fresh.search_policy_review});
      collapseAllProviders();
      providerRevision = fresh.revision ?? null;
      source = typeof fresh.source === 'string' ? fresh.source : source;
      sourceFile = typeof fresh.settings_file === 'string' ? fresh.settings_file : null;
      setBaseline(); dirty = false; providerRefreshRequired = false; renderAll();
      status('settings-status', '已恢复服务端启动配置；模型选择器已刷新。', 'is-ok');
    } catch (error) {
      if (current(request)) {
        if (resetApplied) {
          draft = null; loaded = false; dirty = false; sourceFile = null; savedProviderTargets = new Map();
          renderProviders(); renderDefaults(); renderSource();
        }
        if (resetApplied || providerWriteMayBeUncertain(error)) requireProviderRefresh();
        if (error?.status === 401) onError({status: 401, message: '登录已失效，请重新登录'}, 'settings-status');
        else if (resetApplied) status('settings-status', '已恢复服务端启动配置，但回读失败；请点击“重新读取”。', 'is-error');
        else if (isRevisionConflict(error)) status('settings-status', '设置已在其他窗口更新，请重新读取后再恢复；本地服务商草稿保留。', 'is-error');
        else if (providerRefreshRequired) status('settings-status', '无法确认是否已恢复服务商启动配置；请先“重新读取”核对，不会自动重试。', 'is-error');
        else status('settings-status', '服务端拒绝恢复服务商启动配置；本地草稿保留，不会自动重试。', 'is-error');
      }
    } finally {
      if (current(request)) { busy = null; syncButtons(); }
    }
  }
  function scrollSettingsTop() {
    const body = settingsScrollBody();
    if (body) body.scrollTop = 0;
  }
  const tabScroll = new Map();
  function collapseAll() {
    const panel = $(PANEL_IDS[activeTab]);
    for (const details of panel?.querySelectorAll?.('details[open]') ?? []) details.open = false;
    if (activeTab === 'provider') {
      collapseAllProviders();
      if (draft) renderProviders();
    } else if (activeTab === 'tools') harness?.collapseDetails();
    else if (activeTab === 'mcp') mcp?.collapseDetails();
    renderDirty(); syncButtons(); scrollSettingsTop();
  }
  function hasWorkspaceDirty() { return !!((loaded && dirty) || harness?.isDirty() || ingress?.isDirty() || pluginManager?.isDirty() || mcp?.isDirty()); }
  function hasDirty() { return hasWorkspaceDirty() || globalSettings.hasDirty(); }
  function settingsBusy() { return busy !== null || harness?.isBusy() || ingress?.isBusy() || pluginManager?.isBusy() || mcp?.isBusy() || workspaceLifecycle.isBusy(); }
  function discardChanges() {
    if (settingsBusy() || globalSettings.isBusy()) {
      status('settings-status', '操作仍在进行中，请等待结果后再放弃草稿。');
      return false;
    }
    if (!hasDirty()) return false;
    if (!globalThis.confirm('放弃所有未保存的设置修改并关闭？取消可返回继续编辑。')) return false;
    globalSettings.clear();
    clear({preserveWork: true});
    return true;
  }
  let returnFocus = 'app-menu-btn';
  function close(force = false) {
    if (!force && archive.isChanging()) return false;
    if (!force && hasDirty()) return discardChanges();
    const dialog = $('settings-dialog'); if (!dialog) return true;
    oauth.retain();
    cancelAutoDiscovery();
    if (discovery) closeDiscovery({silent: true});
    if (dialog.open === true && typeof dialog.close === 'function') dialog.close();
    else { dialog.hidden = true; dialog.removeAttribute?.('open'); }
    harness?.lockRuntime();
    mcp?.clearSecrets();
    pendingKeys.clear();
    // Preserve the ordinary draft/layout without retaining secrets in hidden DOM.
    for (const provider of draft?.providers ?? []) {
      const input = $('settings-provider-' + provider.key + '-api-key');
      if (input) input.value = '';
      syncCredentialDot(provider);
    }
    $('settings-btn')?.setAttribute('aria-expanded', 'false');
    if (state.authenticated && !isOpen()) $(returnFocus)?.focus?.();
    return true;
  }
  function ensureAnySupported() {
    if (!state.authenticated) { status('settings-status', '请先登录后再打开设置。', 'is-error'); return false; }
    if (availableTabs().length === 0) {
      status('settings-status', '服务端未声明任何可用的设置能力，设置页不可用。', 'is-error');
      return false;
    }
    return true;
  }
  function availableTabs() {
    const tabs = [];
    if (globalSettings.available()) tabs.push('global');
    if (supported()) tabs.push('provider');
    if (ingressAvailable() || pluginStatusAvailable() || pluginManagerAvailable()) tabs.push('ingress');
    if (mcpAvailable()) tabs.push('mcp');
    const hasHarness = harnessAvailable();
    if (hasHarness) tabs.push('runtime', 'prompts', 'tools');
    if (archiveAvailable()) tabs.push('archive');
    if (hasHarness) tabs.push('system');
    if (tabs.length) tabs.push('about');
    return tabs;
  }
  function formatProtocolVersion(protocol) {
    if (protocol && typeof protocol === 'object'
      && Number.isInteger(protocol.major) && Number.isInteger(protocol.minor)) {
      return `v${protocol.major}.${protocol.minor}`;
    }
    if (typeof protocol === 'string' && protocol.trim()) return protocol.trim();
    if (Number.isInteger(protocol)) return `v${protocol}`;
    return '不可得';
  }
  function renderAbout() {
    const rawVersion = (typeof state.coreVersion === 'string' && state.coreVersion.trim())
      ? state.coreVersion.trim()
      : (typeof state.info?.version === 'string' && state.info.version.trim() ? state.info.version.trim() : '');
    const versionText = rawVersion ? (rawVersion.startsWith('v') ? rawVersion : 'v' + rawVersion) : '不可得';
    const protoText = formatProtocolVersion(state.protocolVersion ?? state.info?.protocol);
    const isDesktop = doc?.documentElement?.dataset?.desktopShell === 'true';
    const shellText = isDesktop
      ? (state.workbench ? '桌面应用 · 多工作区工作台' : '桌面应用 · 独立 Core')
      : (state.workbench ? 'WebUI · 多工作区工作台' : 'WebUI · 独立 Core');
    const setAboutText = (id, value) => { const elNode = $(id); if (elNode) elNode.textContent = value; };
    setAboutText('settings-about-version', rawVersion ? 'Core ' + versionText : 'Core 版本未知');
    setAboutText('settings-about-protocol', '协议 ' + protoText);
    setAboutText('settings-about-shell', shellText);
  }
  const TAB_IDS = {global: 'settings-tab-global', provider: 'settings-tab-provider', ingress: 'settings-tab-ingress', mcp: 'settings-tab-mcp', runtime: 'settings-tab-runtime',
    prompts: 'settings-tab-prompts', tools: 'settings-tab-tools', system: 'settings-tab-system',
    archive: 'settings-tab-archive', about: 'settings-tab-about'};
  const PANEL_IDS = {global: 'settings-panel-global', provider: 'settings-panel-provider', ingress: 'settings-panel-ingress', mcp: 'settings-panel-mcp', runtime: 'settings-panel-runtime',
    prompts: 'settings-panel-prompts', tools: 'settings-panel-tools', system: 'settings-panel-system',
    archive: 'settings-panel-archive', about: 'settings-panel-about'};
  const TAB_TITLES = {global: '通用设置', provider: '服务商与模型', ingress: '插件管理', mcp: 'MCP 服务', runtime: '运行参数',
    prompts: '提示词', tools: '工具', system: '系统', archive: '已归档工作区', about: '关于'};
  let closedNavigation = '';
  function renderTabs(tabs = availableTabs()) {
    if (!tabs.includes(activeTab)) activeTab = tabs.includes('provider') ? 'provider' : tabs[0] ?? 'provider';
    // Keep host/workspace capability changes visible while closed. Ordinary
    // chat updates do not need to repaint a hidden settings dialog.
    const locked = tabs.includes('global') && needsWorkspace();
    const navigation = isOpen() ? '' : JSON.stringify([tabs,activeTab,locked]);
    if (navigation && navigation === closedNavigation) return;
    closedNavigation = navigation;
    if (activeTab !== 'runtime') harness?.lockRuntime();
    const entry = $('settings-btn');
    if (entry) { entry.hidden = !tabs.length; entry.disabled = !tabs.length; }
    const hostGroup = $('settings-nav-host');
    if (hostGroup) hostGroup.hidden = !tabs.includes('global');
    const nav = $('settings-tabs'); if (nav) nav.hidden = !locked && tabs.length <= 1;
    const sidebar = $('settings-sidebar'); if (sidebar) sidebar.hidden = !nav || nav.hidden;
    if (!draft) syncProviderRail();
    const workspaceNote = $('settings-no-workspace');
    if (workspaceNote) {
      const otherTabs = Object.keys(TAB_IDS).filter(tab => tab !== 'global' && tab !== 'archive' && tab !== 'mcp' && tab !== 'about');
      const disabledTabs = otherTabs.filter(tab => !tabs.includes(tab));
      const enabledOtherTabs = otherTabs.filter(tab => tabs.includes(tab));
      const showPartialNote = locked && disabledTabs.length > 0;
      workspaceNote.hidden = !showPartialNote;
      workspaceNote.textContent = showPartialNote
        ? (enabledOtherTabs.length > 0
          ? '当前可用的全局设置可直接修改；其余灰显页面需先打开对应工作区。'
          : '当前可修改通用设置；其余灰显页面需先打开对应工作区。')
        : '';
    }
    for (const [tab, buttonId] of Object.entries(TAB_IDS)) {
      const button = $(buttonId);
      if (button) {
        const available = tabs.includes(tab);
        button.hidden = !available && !(locked && tab !== 'global' && tab !== 'archive' && tab !== 'mcp' && tab !== 'about');
        button.disabled = !available;
        button.setAttribute('aria-selected', String(available && tab === activeTab));
        button.tabIndex = available && tab === activeTab ? 0 : -1;
        button.classList?.toggle?.('is-active', available && tab === activeTab);
      }
      const panel = $(PANEL_IDS[tab]);
      if (panel) panel.hidden = !(tabs.includes(tab) && tab === activeTab && panelReady(tab));
    }
    const picker = $('settings-narrow-tab');
    if (picker) {
      if (picker.options?.length !== tabs.length || tabs.some((tab,i) => picker.options[i].value !== tab)) {
        picker.replaceChildren(...tabs.map(tab => option(tab, TAB_TITLES[tab])));
      }
      if (picker.value !== activeTab) picker.value = activeTab;
    }
    const title = $('settings-title');
    if (title) title.textContent = '设置中心 · ' + (TAB_TITLES[activeTab] ?? '设置');
    const sourceNode = $('settings-source');
    if (sourceNode) sourceNode.hidden = activeTab !== 'provider';
    const collapse = $('settings-collapse-all');
    if (collapse) collapse.hidden = activeTab === 'global' || activeTab === 'about' || !panelReady(activeTab);
    updateDirtyLine(); syncButtons();
  }
  function revealActiveTab(tab) {
    scrollTabIntoStrip($('settings-tabs'), $('settings-tab-' + tab));
  }
  function activateTab(tab) {
    detachGraphics?.();
    detachGraphics=undefined;
    revealActiveTab(tab);
    if (tab === 'global') {
      return globalSettings.activate();
    } else if (tab === 'provider') {
      if ((!loaded || providerRefreshRequired) && busy === null) void loadProvider();
      else if (draft?.providers.some(isOpenAiOAuth)) renderProviders();
    } else if (tab === 'mcp') {
      return withVisiblePanel(tab, () => {
        mcp.render();
        if (mcpAvailable() && !mcp.isLoaded() && !mcp.isBusy()) return mcp.load();
        return false;
      });
    } else if (tab === 'ingress') {
      return withVisiblePanel(tab, () => {
        const reads = [];
        pluginManager.render();
        if (pluginManagerAvailable() && !pluginManager.isLoaded() && !pluginManager.isBusy()) reads.push(pluginManager.load());
        ingress.render();
        if (ingressAvailable() && !ingress.isLoaded() && !ingress.isBusy()) reads.push(ingress.load());
        pluginStatus.render();
        if (pluginStatusAvailable()) {
          if (!pluginStatus.isLoaded() && !pluginStatus.isBusy()) reads.push(pluginStatus.load());
        } else {
          status('settings-plugin-status-note', state.workbench
            ? '工作台模式下仅管理全局插件启动配置；实时插件状态与热重启仅在独立 Core 模式提供。'
            : '当前 Core 未提供实时插件状态能力。');
        }
        return Promise.all(reads);
      });
    } else if (tab === 'archive') {
      void archive.load();
    } else if (tab === 'about') {
      renderAbout();
    } else {
      return withVisiblePanel(tab, () => {
        const reads = [];
        if (tab === 'system') detachGraphics=renderGraphicsDiagnostics(document,globalThis.window);
        harness.render();
        if (!harness.isLoaded() && !harness.isBusy()) reads.push(harness.load());
        if (tab === 'tools' && harness.isDetectedSupported()) reads.push(harness.refreshDetectedExecutors());
        return Promise.all(reads);
      });
    }
  }
  function selectTab(tab) {
    if (archive.isChanging() || tab === activeTab || !availableTabs().includes(tab)) return;
    oauth.retain();
    if (activeTab === 'provider') cancelAutoDiscovery();
    tabScroll.set(activeTab,settingsScrollBody()?.scrollTop ?? 0);
    activeTab = tab;
    status('settings-status', '');
    renderTabs();
    const pending = activateTab(tab);
    renderDirty();
    const body = settingsScrollBody();
    if (body) body.scrollTop = tabScroll.get(tab) ?? 0;
    return pending;
  }
  function openSettingsShell(from){
    tabScroll.clear();
    const dialog=$('settings-dialog');if(!dialog)return false;
    returnFocus=from;
    // A second close during logout may set hidden on an already closed native
    // dialog. showModal changes open, but does not remove that hidden state.
    dialog.hidden = false;
    if (dialog.open !== true) {
      harness?.lockRuntime();
      if (typeof dialog.showModal === 'function') { try { dialog.showModal(); } catch { /* fallback below */ } }
      if (dialog.open !== true) { dialog.hidden = false; dialog.setAttribute('open', ''); }
    }
    $('settings-btn')?.setAttribute('aria-expanded', 'true');
    return true;
  }
  function open(tab, {focus, from = 'app-menu-btn'} = {}) {
    if (!ensureAnySupported() || (tab && !availableTabs().includes(tab)) || !openSettingsShell(from)) return;
    if (tab) activeTab = tab;
    else if (!hasOpened && supported()) activeTab = 'provider';
    hasOpened = true;
    if (activeTab === 'provider' && !draft?.providers.some(isOpenAiOAuth)) renderProviders();
    else if (activeTab !== 'provider') oauth.retain();
    renderTabs();
    const pending = activateTab(activeTab);
    renderDirty();
    if (tab) scrollSettingsTop();
    $(focus ?? 'settings-close')?.focus?.();
    return pending;
  }
  function clear({preserveWork = false} = {}) {
    forgetSecrets();
    requestSequence++; busy = null; draft = null; loaded = false; dirty = false; providerRevision = null;
    cancelAutoDiscovery();
    source = null; sourceFile = null; activeTab = 'provider'; hasOpened = false; baseline = null; credentialsSupported = false; providerRefreshRequired = false;
    newProviderKeys.clear(); collapsedProviders.clear(); collapsedModels.clear();
    providerViews.clear(); modelViews.clear(); modelPanes.clear(); railProviderKey = null;
    providerDefaults = null; providerLimits = null; adapterCapabilities = null;
    savedProviderTargets = new Map(); savedSearchReview = null; searchPolicySupported = false; lastDiscoveryCapability = null; lastMcpRefreshCapability = null; lastConnectionEpoch = null; lastSystemSignature = null;
    if (discovery) closeDiscovery({silent: true});
    harness?.clear(); ingress?.clear(); mcp?.clear();
    if (!preserveWork) { workspaceLifecycle.clear(); archive.clear(); }
    if (!preserveWork || pluginManager?.isDirty()) pluginManager?.clear();
    if (!preserveWork) { pluginStatus?.clear(); globalSettings.clear(); }
    close(true);
    $('settings-providers')?.replaceChildren();
    status('settings-status', '');
    renderDefaults(); renderSource(); renderTabs(); renderDirty();
  }
  function sync() {
    workspaceLifecycle.sync(); archive.sync(); globalSettings.sync();
    const authCapability = hasGlobalOrScopedCapability(state, 'provider.auth');
    if (lastAuthCapability !== authCapability) {
      lastAuthCapability = authCapability;
      if (discovery?.accountRef) closeDiscovery({silent:true});
      if (draft) renderProviders();
    }
    const discoveryCapability = modelDiscoverySupported(state);
    let discoveryCapabilityChanged = false;
    if (lastDiscoveryCapability !== null && lastDiscoveryCapability !== discoveryCapability) {
      discoveryCapabilityChanged = true;
      if (!discoveryCapability && !discovery?.accountRef) {
        cancelAutoDiscovery({clearStatus: true});
        const hadDiscovery = !!discovery;
        closeDiscovery({silent: true});
        if (hadDiscovery) status('settings-status', '服务端不再声明 provider.models.discover；发现功能已禁用，服务商设置仍可保存。', 'is-ok', {autoClearMs: 0});
      }
    }
    lastDiscoveryCapability = discoveryCapability;
    const mcpRefreshCap = mcpRefreshSupported(state);
    const mcpRefreshChanged = lastMcpRefreshCapability !== null && lastMcpRefreshCapability !== mcpRefreshCap;
    lastMcpRefreshCapability = mcpRefreshCap;
    const connectionEpoch = providerEpoch();
    const connectionChanged = lastConnectionEpoch !== null && lastConnectionEpoch !== connectionEpoch;
    if (connectionChanged) {
      oauth.retain();
      cancelAutoDiscovery();
      harness?.lockRuntime();
      mcp?.invalidate();
      requestSequence++; busy = null;
      adapterCapabilities = null;
      // An in-flight save/reset may have committed on the previous connection.
      // Keep the draft, but require a fresh revision before another write.
      savedSearchReview = null;
      providerRefreshRequired = loaded;
      if (draft) renderProviders();
      invalidatePendingDiscovery('连接已重建；等待中的模型发现结果已忽略，请重新显式开始。不会自动重试。');
    }
    lastConnectionEpoch = connectionEpoch;
    const tabs = availableTabs();
    if (!tabs.length) {
      cancelAutoDiscovery();
      if (isOpen()) close(true);
      // Capabilities can disappear after a Core restart/upgrade. Invalidate any
      // in-flight provider get as well as clearing the current generation.
      requestSequence++; busy = null; lastSystemSignature = null;
      harness?.clear(); ingress?.clear(); mcp?.clear(); pluginStatus?.clear(); pluginManager?.clear();
      draft = null; loaded = false; dirty = false; source = null; sourceFile = null;
      providerRevision = null; credentialStates = {}; providerWarnings = []; credentialsSupported = false; baseline = null; providerRefreshRequired = false;
      pendingKeys.clear(); clearCredentialKeys.clear(); deletedProviders.length = 0; probeStates.clear(); renderUndoBanner(); newProviderKeys.clear(); collapsedProviders.clear();
      providerViews.clear(); modelViews.clear(); modelPanes.clear(); railProviderKey = null;
      providerDefaults = null; providerLimits = null; adapterCapabilities = null; savedProviderTargets = new Map();
      if (discovery) closeDiscovery({silent: true});
      activeTab = 'provider';
      renderTabs(tabs);
      return;
    }
    if (!tabs.includes('provider')) {
      oauth.retain();
      cancelAutoDiscovery();
      // Provider capabilities can disappear alone after a Core restart/rollback
      // while harness/ingress remain available. Provider defaults/limits and the
      // draft belong to that Core generation and must not survive it; an
      // in-flight get must not repopulate them when it resolves later.
      requestSequence++; busy = null;
      draft = null; loaded = false; dirty = false; source = null; sourceFile = null;
      providerRevision = null; credentialStates = {}; providerWarnings = []; credentialsSupported = false;
      baseline = null; providerRefreshRequired = false; providerDefaults = null; providerLimits = null; adapterCapabilities = null;
      pendingKeys.clear(); clearCredentialKeys.clear(); deletedProviders.length = 0; probeStates.clear(); renderUndoBanner(); newProviderKeys.clear(); collapsedProviders.clear();
      savedProviderTargets = new Map();
      if (discovery) closeDiscovery({silent: true});
      $('settings-providers')?.replaceChildren();
      syncButtons();
    }
    ingress?.syncSource();
    // Ingress settings can keep the tab visible after plugin.status is revoked.
    if (!pluginStatusAvailable()) pluginStatus?.clear();
    if (!pluginManagerAvailable()) pluginManager?.clear();
    if (!mcpAvailable()) mcp?.clear();
    if (discoveryCapabilityChanged && !connectionChanged && draft) renderProviders();
    if (mcpRefreshChanged && mcp?.isLoaded()) mcp.render();
    if (activeTab === 'about' && isOpen()) renderAbout();
    if (harness?.isLoaded()) {
      const nextSystemSignature = systemRenderSignature();
      if (nextSystemSignature !== lastSystemSignature) {
        lastSystemSignature = nextSystemSignature;
        harness.renderSystem?.();
        harness.renderSkillDiagnostics?.();
      }
      if (activeTab === 'runtime' && isOpen()) harness.renderCompactionThreshold?.();
    } else {
      lastSystemSignature = null;
    }
    renderTabs(tabs);
  }
  async function load() {
    if (!availableTabs().includes(activeTab)) return false;
    if (activeTab === 'global') return globalSettings.load();
    if (activeTab === 'provider') return loadProvider();
    if (activeTab === 'archive') return archive.load();
    if (activeTab === 'about') { renderAbout(); return true; }
    return withVisiblePanel(activeTab, () => {
      if (activeTab === 'mcp') return mcp.load();
      if (activeTab === 'ingress') return ingress.load();
      return harness.load();
    });
  }
  async function save() {
    if (!availableTabs().includes(activeTab)) return false;
    if (activeTab === 'global') return globalSettings.save();
    if (activeTab === 'provider') return saveProvider();
    if (activeTab === 'mcp') return mcp?.save() ?? false;
    if (activeTab === 'ingress') return ingress?.save() ?? false;
    if (activeTab === 'archive' || activeTab === 'about') return false;
    if (!canWriteHarnessTab()) return false;
    return harness?.save() ?? false;
  }
  async function reset() {
    if (!availableTabs().includes(activeTab) || activeTab === 'global') return false;
    if (activeTab === 'provider') return resetProvider();
    if (activeTab === 'mcp') return mcp?.reset() ?? false;
    if (activeTab === 'ingress') return ingress?.reset() ?? false;
    if (activeTab === 'archive' || activeTab === 'about') return false;
    if (!canResetHarnessTab()) return false;
    return harness?.reset() ?? false;
  }
  const runtimeToggle = $('settings-runtime-edit-toggle');
  if (runtimeToggle) runtimeToggle.onclick = () => {
    if (isOpen() && activeTab === 'runtime' && harnessAvailable()) harness?.toggleRuntimeEditing();
  };
  const openGlobalReminders = $('settings-open-global-reminders');
  if (openGlobalReminders) openGlobalReminders.onclick = () => {
    if (!isOpen() || activeTab !== 'runtime' || !globalSettings.available()) return;
    const pending = selectTab('global');
    $('settings-tab-global')?.focus?.();
    return pending;
  };
  const dialog = $('settings-dialog');
  // WDA-005: the editor keeps its own returnFocus policy (the menu button on a
  // closed menu), so only the Tab/Shift+Tab boundary is shared.
  bindDialogFocusTrap(dialog, {document: doc});
  if (dialog?.addEventListener) {
    dialog.addEventListener('cancel', event => {
      event.preventDefault();
      // Backdrop/border clicks are never close commands for this complex editor.
      // Escape must not close the parent while discovery or a save is active.
      if (discovery || settingsBusy()) return;
      close();
    });
    dialog.addEventListener('close', () => {
      if (isOpen()) return;
      detachGraphics?.();
      detachGraphics=undefined;
      harness?.lockRuntime();
      $('settings-btn')?.setAttribute('aria-expanded', 'false');
      if (state.authenticated) $(returnFocus)?.focus?.();
    });
  }
  const discoveryDialog = $('settings-discovery-dialog');
  bindDialogFocusTrap(discoveryDialog, {document: doc, restoreFocus: true});
  if (discoveryDialog?.addEventListener) {
    // Discovery closes only through its explicit controls or Escape; a backdrop
    // gesture must never cancel discovery or close the parent settings editor.
    discoveryDialog.addEventListener('cancel', event => { event.preventDefault(); cancelDiscovery(); });
  }
  const discoveryClose = $('settings-discovery-close');
  if (discoveryClose) discoveryClose.onclick = () => cancelDiscovery();
  const discoveryCancel = $('settings-discovery-cancel');
  if (discoveryCancel) discoveryCancel.onclick = () => cancelDiscovery();
  const discoveryStart = $('settings-discovery-start');
  if (discoveryStart) discoveryStart.onclick = () => { void startDiscovery(); };
  const discoveryAdd = $('settings-discovery-add');
  if (discoveryAdd) discoveryAdd.onclick = () => addDiscoverySelection();
  const presetsHost = $('settings-provider-presets');
  for (const chip of presetsHost?.querySelectorAll?.('[data-provider-preset]') ?? []) {
    chip.onclick = () => addProviderPreset(chip.dataset.providerPreset);
  }
  renderTabs();
  return {sync, open, close, clear, discardChanges, load, save, reset, selectTab, addProvider, addProviderPreset, undoDeleteProvider, addModel, deleteProvider, deleteModel,
    updateProviderField, updateModelField, defaultProviderChanged, defaultModelChanged, isOpen, hasDirty,
    activeTab: () => activeTab, draft: () => draft, harnessDraft: () => harness?.draft() ?? null,
    ingressDraft: () => ingress?.draft() ?? null, mcpDraft: () => mcp?.draft() ?? null, workspaceLifecycle,
    get pluginStatusView() { return pluginStatus; }, get pluginManagerView() { return pluginManager; }, collapseAll,
    discoverySupported: () => modelDiscoverySupported(state), discoveryOpen: () => !!discovery,
    discoveryState: () => discovery, openDiscovery, startDiscovery, cancelDiscovery, addDiscoverySelection};
}
