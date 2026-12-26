// Graphical editor for the existing model catalog. The server supplies the
// protocol vocabulary; the editor never infers a model's supported levels.
import {adapterRoute} from './provider-capabilities.mjs';

const ELIGIBLE = /^[A-Za-z0-9_.-]{1,128}$/;
const LABELS = {chat_effort:'Chat Completions 推理强度', responses_effort:'Responses 推理强度', anthropic_thinking:'Anthropic 思考模式', deepseek:'DeepSeek 思考开关与推理强度'};
const MODE_LABELS = {adaptive:'自适应', enabled:'手动词元预算'};
const object = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const tokens = value => Array.isArray(value) && value.length <= 32 && value.every(id => typeof id === 'string' && ELIGIBLE.test(id))
  && new Set(value).size === value.length;
const canEnableThinking = policy => policy.efforts.some(id => id !== 'none');

export function adapterThinkingPolicy(matrix, profile, plugin = '') {
  const thinking = adapterRoute(matrix, profile, plugin)?.thinking;
  if (!object(thinking) || !tokens(thinking.efforts)) return null;
  if (thinking.mode === 'unsupported') return {mode:'unsupported'};
  if (!Object.hasOwn(LABELS, thinking.mode)) return null;
  const mapping = thinking.mapping;
  // Older adapters described effort IDs but did not say which mappings are implicit.
  if (thinking.mode === 'deepseek' && !object(mapping)) return null;
  const implicit = mapping?.implicit_efforts ?? [], modes = mapping?.modes ?? [];
  if (!tokens(implicit) || implicit.some(value => !thinking.efforts.includes(value)) || !tokens(modes)) return null;
  if (thinking.mode === 'anthropic_thinking' && (!modes.length || modes.some(mode => !Object.hasOwn(MODE_LABELS, mode))
    || !Number.isSafeInteger(mapping?.budget_min_tokens) || mapping.budget_min_tokens <= 0)) return null;
  return {mode:thinking.mode, efforts:[...thinking.efforts], implicit:[...implicit], modes:[...modes], budgetMin:mapping?.budget_min_tokens};
}

export function usableThinkingLevel(policy, id, mapping, maxOutput) {
  const effort = mapping?.reasoning_effort;
  const thinking = mapping?.thinking;
  const native = mapping?.anthropic_thinking;
  const validEffort = effort != null && policy.efforts?.includes(effort);
  switch (policy.mode) {
  case 'unsupported': return mapping != null && native == null && effort == null && thinking !== true;
  case 'chat_effort':
  case 'responses_effort': return thinking == null && native == null
    && (mapping == null ? policy.implicit.includes(id) : validEffort);
  case 'anthropic_thinking': return thinking == null && policy.modes.includes(native?.type) && (effort == null || validEffort)
    && (native.type !== 'enabled' || (Number.isSafeInteger(native.budget_tokens) && native.budget_tokens >= policy.budgetMin && native.budget_tokens < maxOutput));
  case 'deepseek': return native == null && (effort == null || validEffort)
    && (thinking !== true || canEnableThinking(policy))
    && (mapping != null || policy.implicit.includes(id));
  default: return false;
  }
}

function thinkingHint(policy) {
  if (policy.autoSeed === false) return '请按订阅模型实际支持的推理强度手动添加挡位。';
  const seed = '首次开启时预填最多 5 个挡位。如果 high 可用，会设为默认。';
  if (policy.mode !== 'chat_effort' && policy.mode !== 'responses_effort') {
    return '仅添加端点和模型实际支持的选项。' + seed + '保存后由 Core 校验。';
  }
  const mapping = policy.implicit.length
    ? '可默认同名映射：' + policy.implicit.join('、') + '；其余每个挡位明确选择推理强度。'
    : '每个挡位明确选择推理强度；Core 未声明同名默认映射。';
  if (policy.mode === 'chat_effort') return mapping + seed + '未指定默认时用端点默认行为。';
  return mapping + seed + (policy.implicit.includes('none')
    ? '使用协议默认 none 时，已声明思考的模型使用文本模式。'
    : '未指定默认时，已声明思考的模型使用文本模式。');
}

function defaultLevelSeed(policy, maxLevels) {
  const limit = Math.max(0, Math.min(5, Number.isSafeInteger(maxLevels) ? maxLevels : 5));
  if (!limit || policy.autoSeed === false) return [];
  if (policy.mode === 'anthropic_thinking') {
    const preferred = ['low','medium','high','max'].filter(id => policy.efforts.includes(id));
    const ids = preferred.length ? preferred : policy.efforts.slice(0, limit);
    if (!ids.length) {
      const id = policy.modes.includes('adaptive') ? 'adaptive' : policy.modes[0];
      if (!id) return [];
      return [{id, mapping:id === 'adaptive' ? {anthropic_thinking:{type:'adaptive'}} : null, manualBudget:id !== 'adaptive'}];
    }
    const adaptive = policy.modes.includes('adaptive');
    return ids.slice(0, limit).map(id => ({
      id,
      mapping:adaptive
        ? {anthropic_thinking:{type:'adaptive'}, ...(policy.efforts.includes(id) ? {reasoning_effort:id} : {})}
        : null,
      manualBudget:!adaptive,
    }));
  }
  const preferred = policy.mode === 'deepseek'
    ? policy.efforts
    : ['none','low','medium','high','max'];
  const ids = preferred.filter(id => policy.efforts.includes(id));
  for (const id of policy.efforts) if (ids.length < limit && !ids.includes(id)) ids.push(id);
  return ids.slice(0, limit).map(id => ({
    id,
    mapping:policy.efforts.includes(id) && !policy.implicit.includes(id) ? {reasoning_effort:id} : null,
  }));
}

export function createModelThinkingEditor(doc, {prefix, policy, initial, canEdit, update, maxLevels, maxOutput, report, title}) {
  function el(tag, className, text) {
    const node = doc.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }
  const section = el('section', 'settings-thinking-mapping');
  section.id = prefix;
  const heading = el('h5', '', title ?? (policy && Object.hasOwn(LABELS, policy.mode) ? LABELS[policy.mode] : '思考与推理'));
  section.append(heading);
  const status = el('p','hint'); status.id = prefix+'-status'; status.setAttribute('role','status');
  if (!policy || policy.mode === 'unsupported') {
    section.append(el('p','hint', policy ? '当前调用方式不支持配置思考挡位。'
      : '当前调用方式未提供思考选项。已有设置会保留。'));
    if (initial.enabled || initial.levels.length || Object.keys(initial.map).length || initial.defaultLevel) {
      let enabled = initial.enabled;
      const clear = button(prefix+'-clear', '', () => {
        enabled = !enabled;
        update({...initial, enabled});
        refresh();
      });
      function refresh() {
        clear.textContent = enabled ? '移除该模型的思考设置' : '恢复原设置';
        status.textContent = enabled ? '已保留：' + (initial.levels.join('、') || '思考开关') + '。可切回原协议或移除设置。' : '保存后将移除原设置。';
        report(enabled && policy ? '当前协议不支持原思考设置' : '');
      }
      refresh();
      section.append(clear);
      section.append(status);
    }
    return {section};
  }

  const helpId = prefix + '-thinking-help';
  const helpTrigger = el('button', 'field-help-trigger', '说明');
  helpTrigger.type = 'button';
  helpTrigger.id = helpId + '-trigger';
  helpTrigger.setAttribute('data-field-help', '');
  helpTrigger.setAttribute('aria-label', '说明：思考挡位配置');
  helpTrigger.setAttribute('aria-controls', helpId);
  helpTrigger.setAttribute('aria-expanded', 'false');
  const helpPanel = el('span', 'field-help-panel', thinkingHint(policy));
  helpPanel.id = helpId;
  helpPanel.setAttribute('role', 'note');
  helpPanel.hidden = true;
  heading.append(helpTrigger, helpPanel);

  // Map avoids inherited keys and preserves display order of logical IDs.
  let enabled = initial.enabled, levels = [...initial.levels], defaultLevel = initial.defaultLevel;
  const mappings = new Map(Object.entries(initial.map));
  const pendingBudgets = new Map();
  const rowStates = new Map();
  const rows = el('div');
  rows.id = prefix+'-rows';
  rows.className = 'settings-thinking-rows'
    + ((policy.mode === 'chat_effort' || policy.mode === 'responses_effort') ? ' is-single-control' : '');
  const checkbox = el('input','settings-toggle-input'); checkbox.type = 'checkbox'; checkbox.setAttribute('role','switch'); checkbox.id = prefix+'-thinking'; checkbox.checked = enabled;
  const enableLabel = el('label','check'); enableLabel.setAttribute('for',checkbox.id);
  enableLabel.append(checkbox, doc.createTextNode('启用思考挡位'));
  const note = el('p','hint settings-thinking-note');
  const pane = el('div', 'settings-thinking-pane');
  const addPanel = el('div', 'settings-thinking-add-panel');
  addPanel.id = prefix+'-add-panel';
  addPanel.hidden = true;
  const addHead = el('div','settings-thinking-add-head');
  addHead.append(el('strong','','添加挡位'),el('span','settings-thinking-add-sub','选择协议挡位或输入自定义名称'));
  const preset = el('select'); preset.id = prefix+'-preset';
  const alias = el('input'); alias.id = prefix+'-alias'; alias.placeholder = '如 careful'; alias.maxLength = 128;
  const defaultSelect = el('select'); defaultSelect.id = prefix+'-default_thinking_level';
  const choices = policy.mode === 'anthropic_thinking' ? policy.modes : policy.efforts;
  const addNote = el('p','hint settings-thinking-add-note');
  addNote.id = prefix+'-add-note';
  addNote.setAttribute('role','status'); addNote.setAttribute('aria-live','polite');
  const setAddNote = (text, tone='') => {
    addNote.textContent = text;
    addNote.className = 'hint settings-thinking-add-note' + (tone ? ' ' + tone : '');
  };
  const presetRow = el('div','settings-thinking-add-row');
  const presetLabel = el('label','','协议挡位'); presetLabel.setAttribute('for',preset.id);
  const addPreset = button(prefix+'-add-preset', '添加', () => {
    if (!choices.includes(preset.value)) { setAddNote('请选择要添加的协议挡位。','is-error'); return; }
    const id = preset.value;
    add(id, policy.mode === 'anthropic_thinking'
      ? (id === 'adaptive' ? {anthropic_thinking:{type:id}} : null)
      : sameNameMapping(id), policy.mode === 'anthropic_thinking' && id === 'enabled');
  });
  addPreset.setAttribute('aria-label','添加协议挡位');
  presetRow.append(presetLabel,preset,addPreset);
  const presetEmpty = el('p','hint settings-thinking-add-empty','协议声明的挡位已全部添加。');
  presetEmpty.id = prefix+'-add-empty';
  presetEmpty.hidden = true;
  const aliasRow = el('div','settings-thinking-add-row');
  const aliasLabel = el('label','','自定义'); aliasLabel.setAttribute('for',alias.id);
  const addAlias = button(prefix+'-add-alias', '添加', () => {
    const id = alias.value.trim();
    const mapping = policy.mode === 'anthropic_thinking' ? null : sameNameMapping(id);
    if (add(id,mapping)) { alias.value = ''; alias.oninput(); }
  });
  addAlias.setAttribute('aria-label','添加自定义挡位');
  aliasRow.append(aliasLabel,alias,addAlias);
  preset.onchange = () => { setAddNote(''); updateAddState(); };
  alias.oninput = () => { setAddNote(''); updateAddState(); };
  let aliasCompEndAt = -Infinity;
  alias.addEventListener?.('compositionend', () => { aliasCompEndAt = Date.now(); });
  alias.onkeydown = event => {
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key !== 'Enter' || (Date.now() - aliasCompEndAt) < 50) return;
    event.preventDefault?.();
    addAlias.onclick?.();
  };
  addPanel.append(addHead,presetRow,presetEmpty,aliasRow,addNote);
  const defaultLabel = el('label', 'settings-thinking-default-label', '模型默认挡位');
  defaultLabel.setAttribute('for', defaultSelect.id);
  const bar = el('div', 'settings-thinking-bar');
  const barControls = el('div', 'settings-thinking-bar-controls');
  const addToggle = button(prefix+'-add-toggle', '添加挡位', () => setAddPanelOpen(addPanel.hidden));
  addToggle.className = 'settings-thinking-add-toggle';
  addToggle.setAttribute('aria-expanded', 'false');
  addToggle.setAttribute('aria-controls', addPanel.id);
  function setAddPanelOpen(open) {
    addPanel.hidden = !open;
    addToggle.setAttribute('aria-expanded', String(open));
    addToggle.textContent = open ? '收起' : '添加挡位';
    if (open) updateAddState();
  }
  barControls.append(defaultSelect, addToggle);
  bar.append(defaultLabel, barControls);
  pane.append(bar,addPanel,rows,status);
  section.append(enableLabel,note,pane);
  checkbox.onchange = event => {
    if (!canEdit()) { checkbox.checked = enabled; return; }
    enabled = !!event.target.checked;
    if (enabled && !levels.length) {
      levels = []; mappings.clear(); pendingBudgets.clear(); defaultLevel = '';
      for (const seed of defaultLevelSeed(policy, maxLevels)) {
        if (!ELIGIBLE.test(seed.id) || levels.includes(seed.id) || levels.length >= maxLevels) continue;
        levels.push(seed.id);
        if (seed.mapping) mappings.set(seed.id, seed.mapping);
        if (seed.manualBudget) pendingBudgets.set(seed.id, '');
      }
      if (usable().includes('high')) defaultLevel = 'high';
    }
    publish(); render();
  };
  defaultSelect.onchange = event => {
    const value = event.target.value;
    if (canEdit() && (value === '' || usable().includes(value))) { defaultLevel = value; publish(); }
    sync();
  };

  function button(id, label, handler) {
    const node = el('button','',label); node.type = 'button'; node.id = id;
    node.onclick = () => { if (canEdit()) handler(); };
    return node;
  }
  function field(label,input,action) {
    const wrap = el('div','settings-field'); const name = el('label','',label);
    name.setAttribute('for',input.id); wrap.append(name,input); if (action) wrap.append(action);
    return wrap;
  }
  function options(input, values, label = value=>value) {
    input.replaceChildren(...values.map(value => {const node = el('option','',label(value));node.value=value;return node;}));
  }
  function usable() {return levels.filter(id => usableThinkingLevel(policy,id,mappings.get(id),maxOutput()));}
  function publish() {
    update({enabled, levels:[...levels], map:Object.fromEntries(mappings), defaultLevel});
  }
  function sameNameMapping(id) {
    // Do not store a copy of a Core-defined mapping in the catalog.
    return policy.efforts.includes(id) && !policy.implicit.includes(id) ? {reasoning_effort:id} : null;
  }
  function add(id,mapping,manualBudget = false) {
    if (!enabled) { setAddNote('请先开启思考挡位。','is-error'); return false; }
    if (!id) { setAddNote('请输入挡位名。','is-error'); return false; }
    if (!ELIGIBLE.test(id)) { setAddNote('挡位名只能包含字母、数字、点、下划线和连字符。','is-error'); return false; }
    if (levels.includes(id)) { setAddNote('挡位「'+id+'」已存在。','is-error'); return false; }
    if (levels.length >= maxLevels) { setAddNote('已达到挡位数量上限（'+maxLevels+'）。','is-error'); return false; }
    levels.push(id); if (mapping) mappings.set(id,mapping);
    if (manualBudget) pendingBudgets.set(id,'');
    publish(); render();
    const target=manualBudget?'budget':policy.mode==='anthropic_thinking'?'mode':'effort';
    doc.getElementById(prefix+'-'+target+'-'+id)?.focus();
    return true;
  }
  function updateAddState() {
    const addable = choices.filter(value => !levels.includes(value));
    const maxed = levels.length >= maxLevels;
    presetRow.hidden = maxed || addable.length === 0;
    presetEmpty.hidden = !maxed && addable.length > 0;
    presetEmpty.textContent = maxed ? '已达到挡位数量上限（'+maxLevels+'）。' : '协议声明的挡位已全部添加。';
    preset.disabled = maxed || addable.length === 0;
    alias.disabled = maxed;
    aliasRow.hidden = maxed;
    addPreset.disabled = maxed || addable.length === 0 || !addable.includes(preset.value);
    const value = alias.value.trim();
    addAlias.disabled = maxed || !value || !ELIGIBLE.test(value) || levels.includes(value);
    addToggle.title = maxed ? '已达到挡位数量上限' : '';
    if (maxed) setAddNote('移除已有挡位后可继续添加。');
    else if (addNote.textContent === '移除已有挡位后可继续添加。') setAddNote('');
    if (!maxed && value && !ELIGIBLE.test(value)) setAddNote('挡位名只能包含字母、数字、点、下划线和连字符。','is-error');
    else if (!maxed && value && levels.includes(value)) setAddNote('挡位「'+value+'」已存在。','is-error');
  }
  function writeMapping(id,mapping) {
    mappings.set(id,mapping); publish(); sync();
  }
  function selectFor(id, suffix, values, current, label, empty = '未指定') {
    const input = el('select'); input.id = prefix+'-'+suffix+'-'+id;
    const existing = typeof current === 'string' && current ? current : '';
    options(input,['',...values,...(existing&&!values.includes(existing)?[existing]:[])],
      value => !value ? empty : values.includes(value) ? label(value) : '原值不适用：'+value);
    input.value = existing; return input;
  }
  function render() {
    rowStates.clear();
    rows.replaceChildren(...levels.map((id,index) => {
      const row = el('fieldset');
      const header = el('div','settings-thinking-row-head');
      const heading = el('div','settings-thinking-row-title');
      const controls = el('div','settings-thinking-controls');
      const actions = el('div','settings-thinking-actions');
      const existing = mappings.get(id);
      const implicit = !mappings.has(id) && policy.implicit.includes(id);
      heading.append(el('span','settings-thinking-level',id));
      const incomplete = el('span','badge is-warn','待补配置');
      incomplete.hidden = true;
      heading.append(incomplete);
      header.append(heading);
      const effort = selectFor(id,'effort',policy.efforts,existing?.reasoning_effort,value=>value,
        implicit ? id+'（协议默认）' : '未指定');
      const remove = button(prefix+'-remove-'+id,'移除',()=>{
        const neighbor = levels[index+1] ?? levels[index-1];
        levels = levels.filter(value=>value!==id); mappings.delete(id); pendingBudgets.delete(id);
        if (defaultLevel===id) defaultLevel=''; publish(); render();
        (neighbor ? doc.getElementById(prefix+'-effort-'+neighbor) : addToggle).focus();
      });
      remove.setAttribute('aria-label','移除挡位 '+id);
      if (policy.mode === 'anthropic_thinking') {
        const mode = selectFor(id,'mode',policy.modes,pendingBudgets.has(id) ? 'enabled' : existing?.anthropic_thinking?.type,value=>MODE_LABELS[value]);
        const budget = el('input'); budget.id = prefix+'-budget-'+id; budget.type='number'; budget.min=String(policy.budgetMin);
        budget.value = String(pendingBudgets.get(id) ?? existing?.anthropic_thinking?.budget_tokens ?? '');
        budget.placeholder = '至少 '+policy.budgetMin;
        const budgetField = field('思考词元预算（须小于输出预算）',budget);
        budgetField.hidden = mode.value !== 'enabled';
        const edit = () => {
          if (!canEdit()) return;
          budgetField.hidden = mode.value !== 'enabled';
          const mapping = effort.value ? {reasoning_effort:effort.value} : {};
          pendingBudgets.delete(id);
          if (mode.value === 'enabled') {
            const tokens = Number(budget.value);
            if (Number.isSafeInteger(tokens) && tokens >= policy.budgetMin) {
              mapping.anthropic_thinking = {type:'enabled',budget_tokens:tokens};
            } else pendingBudgets.set(id,budget.value);
          } else if (mode.value === 'adaptive' && policy.modes.includes(mode.value)) {
            mapping.anthropic_thinking = {type:'adaptive'};
          }
          writeMapping(id,mapping);
        };
        mode.onchange = effort.onchange = budget.oninput = edit;
        controls.append(field('思考模式',mode),field('推理强度',effort),budgetField);
      } else if (policy.mode === 'deepseek') {
        const modes = canEnableThinking(policy) ? ['on','off'] : ['off'];
        const mode = selectFor(id,'mode',modes,typeof existing?.thinking==='boolean'?(existing.thinking?'on':'off'):'',value=>value==='on'?'显式开启':'显式关闭');
        const edit = () => {
          if (!canEdit()) return;
          const mapping = effort.value ? {reasoning_effort:effort.value} : {};
          if (mode.value) mapping.thinking = mode.value === 'on';
          if (!Object.keys(mapping).length) {
            mappings.delete(id); publish(); sync();
          } else writeMapping(id,mapping);
          effort.childNodes[0].textContent = !mappings.has(id) && policy.implicit.includes(id) ? id+'（协议默认）' : '未指定';
        };
        mode.onchange = effort.onchange = edit;
        controls.append(field('思考开关',mode),field('推理强度',effort));
      } else {
        effort.onchange = () => {
          if (!canEdit()) return;
          if (effort.value) writeMapping(id,{reasoning_effort:effort.value});
          else { mappings.delete(id); publish(); sync(); }
          effort.childNodes[0].textContent = policy.implicit.includes(id) ? id+'（协议默认）' : '未指定';
        };
        controls.append(field('推理强度',effort));
      }
      const legacy = policy.mode !== 'anthropic_thinking' && existing?.anthropic_thinking != null
        ? 'anthropic_thinking' : policy.mode !== 'deepseek' && existing?.thinking != null ? 'thinking' : null;
      const repair = legacy && button(prefix+'-repair-'+id, legacy==='thinking'?'移除旧开关':'移除旧模式',()=>effort.onchange());
      if (repair) actions.append(repair);
      rowStates.set(id,{incomplete,repair,legacy});
      actions.append(remove);
      header.append(actions);
      row.setAttribute('aria-label','思考挡位 '+id);
      row.append(header,controls);
      return row;
    }));
    sync();
  }
  function sync() {
    pane.hidden = !enabled;
    const available = usable(), missing = levels.filter(id=>!available.includes(id));
    note.textContent = enabled
      ? '请只保留模型支持的挡位。默认挡位用于新会话。'
      : levels.length ? '保存后将移除这组挡位。保存前重新开启可恢复。' : '开启后可选择会话中的思考强度。请先确认模型支持。';
    report(enabled && missing.length ? missing.length+' 个思考挡位待配置' : '');
    for (const [id,{incomplete,repair,legacy}] of rowStates) {
      const valid = available.includes(id);
      incomplete.hidden = valid;
      incomplete.textContent = valid ? '' : '待补配置';
      if (repair) repair.hidden = mappings.get(id)?.[legacy] == null;
    }
    const addable = choices.filter(value=>!levels.includes(value));
    const selected = preset.value;
    options(preset,['',...addable],value=>value?(MODE_LABELS[value]??value):'选择协议挡位');
    preset.value = addable.includes(selected)?selected:'';
    const invalidDefault = Boolean(defaultLevel && !available.includes(defaultLevel));
    options(defaultSelect,['',...available,...(invalidDefault?[defaultLevel]:[])],
      value=>invalidDefault&&value===defaultLevel?'原默认尚未配置：'+value:value||'不设置默认挡位');
    if (invalidDefault) defaultSelect.childNodes[defaultSelect.childNodes.length-1].disabled=true;
    defaultSelect.value=defaultLevel;
    updateAddState();
    status.textContent = '已配为会话挡位：'+(available.join('、')||'无')
      +(missing.length?'。待补配置：'+missing.join('、'):'')+'。';
    if (missing.length) {
      if (policy.mode === 'anthropic_thinking') {
        status.textContent += '请为每个挡位选择思考模式。手动预算至少 '+policy.budgetMin+'，且须小于当前输出预算 '+maxOutput()+'。';
      } else {
        status.textContent += '请重新选择当前协议支持的推理强度，或移除不用的挡位。';
      }
    }
  }
  render();
  return {section,sync};
}
