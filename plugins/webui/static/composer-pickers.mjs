// Custom composer chips/popovers and the discrete thinking slider. Hidden
// native selects stay authoritative for Core state, permissions and save
// handlers; this module only projects them into the compact visual controls.
import {uiIcon} from './ui-icons.mjs';
import {createSubscriptionQuota} from './subscription-quota.mjs';

const PERMISSION_HINTS = {
  'read-only': '只读取工作区内容',
  'workspace-write': '修改工作区并执行受控命令',
  'danger-full-access': '本地工具不受工作区隔离',
};

const THINKING_TONE_ALIASES = {
  '': 'default',
  default: 'default',
  auto: 'default',
  none: 'none',
  off: 'none',
  disabled: 'none',
  minimal: 'low',
  low: 'low',
  medium: 'medium',
  middle: 'medium',
  mid: 'medium',
  high: 'high',
  xhigh: 'xhigh',
  extra_high: 'xhigh',
  'extra-high': 'xhigh',
  very_high: 'xhigh',
  'very-high': 'xhigh',
  max: 'max',
  maximum: 'max',
  ultra: 'ultra',
  extreme: 'ultra',
};

const THINKING_LABEL_TONES = {
  默认: 'default',
  继承模型默认: 'default',
  关闭: 'none',
  最低: 'low',
  低: 'low',
  中: 'medium',
  高: 'high',
  很高: 'xhigh',
  最高: 'max',
  极高: 'ultra',
  极限: 'ultra',
};

export function thinkingToneForOption(option) {
  const rawValue = String(option?.value ?? '').trim().toLowerCase();
  if (Object.hasOwn(THINKING_TONE_ALIASES, rawValue)) return THINKING_TONE_ALIASES[rawValue];
  const rawLabel = String(option?.label ?? '').trim();
  if (Object.hasOwn(THINKING_LABEL_TONES, rawLabel)) return THINKING_LABEL_TONES[rawLabel];
  const lowerLabel = rawLabel.toLowerCase();
  if (Object.hasOwn(THINKING_TONE_ALIASES, lowerLabel)) return THINKING_TONE_ALIASES[lowerLabel];
  return 'default';
}

function textOf(node) {
  return String(node?.textContent ?? '').trim();
}

function optionRecord(node) {
  return {
    value: String(node?.value ?? ''),
    label: textOf(node),
    disabled: !!node?.disabled,
  };
}

function readGroups(select) {
  const groups = [];
  const append = (label, option) => {
    const last = groups.at(-1);
    if (last && last.label === label) last.options.push(option);
    else groups.push({label, options: [option]});
  };
  for (const child of [...(select?.children ?? [])]) {
    const tag = String(child?.tagName ?? '').toUpperCase();
    if (tag === 'OPTGROUP') {
      const label = String(child.label ?? child.getAttribute?.('label') ?? '').trim();
      for (const option of [...(child.children ?? [])]) {
        if (String(option?.tagName ?? '').toUpperCase() === 'OPTION') {
          append(label, optionRecord(option));
        }
      }
    } else if (tag === 'OPTION') {
      append(null, optionRecord(child));
    }
  }
  return groups;
}

function emitChange(select) {
  let event;
  try {
    event = new Event('change', {bubbles: true});
  } catch {
    event = {type: 'change', target: select};
  }
  if (typeof select?.dispatchEvent === 'function') select.dispatchEvent(event);
  else select?.onchange?.(event);
}

function fitFloatingToViewport(doc, menu) {
  if (menu?.style) menu.style.transform = '';
  const rect = menu?.getBoundingClientRect?.();
  const viewportWidth = doc?.defaultView?.innerWidth ?? 0;
  const width = menu?.offsetWidth || rect?.width || 0;
  if (!rect || !width || !viewportWidth) return;
  const margin = 8;
  const left = rect.left;
  const right = left + width;
  let delta = 0;
  if (left < margin) delta = Math.round(margin - left);
  else if (right > viewportWidth - margin) delta = Math.round(viewportWidth - margin - right);
  if (delta && menu.style) menu.style.transform = `translateX(${delta}px)`;
}

function createPicker(doc, config, controls) {
  const source = doc?.getElementById?.(config.sourceId);
  const trigger = doc?.getElementById?.(config.triggerId);
  const shortcut = config.shortcutId && doc?.getElementById?.(config.shortcutId);
  const menu = doc?.getElementById?.(config.menuId);
  const valueNode = doc?.getElementById?.(config.valueId);
  const container = doc?.getElementById?.(config.containerId);
  const wrapper = doc?.getElementById?.(config.wrapperId);
  if (!source || !trigger || !menu) {
    return {sync() {}, close() {}, refit() {}, isOpen: () => false, contains: () => false};
  }

  let groups = [];
  let buttons = [];
  let signature = null;
  let open = false;

  const contains = target =>
    !!trigger.contains?.(target) || !!shortcut?.contains?.(target) || !!menu.contains?.(target) || !!wrapper?.contains?.(target);

  function close({restoreFocus = false} = {}) {
    if (menu.style) menu.style.transform = '';
    if (!open) {
      menu.hidden = true;
      return;
    }
    open = false;
    menu.hidden = true;
    trigger.setAttribute?.('aria-expanded', 'false');
    shortcut?.setAttribute('aria-expanded', 'false');
    controls.forget(api);
    if (restoreFocus) trigger.focus?.({preventScroll: true});
  }

  function focusOption(which = 'selected') {
    const enabled = buttons.filter(button => !button.disabled);
    if (!enabled.length) return;
    let target = enabled.find(button => button.dataset.value === String(source.value ?? ''));
    if (which === 'first') target = enabled[0];
    else if (which === 'last') target = enabled.at(-1);
    else target ??= enabled[0];
    target?.focus?.({preventScroll: true});
  }

  function openMenu({focus = 'selected'} = {}) {
    if (trigger.disabled) return;
    controls.forgetAll();
    open = true;
    menu.hidden = false;
    trigger.setAttribute?.('aria-expanded', 'true');
    shortcut?.setAttribute('aria-expanded', 'true');
    controls.remember(api);
    fitFloatingToViewport(doc, menu);
    focusOption(focus);
  }

  function choose(value) {
    if (source.disabled) return;
    const changed = source.value !== value;
    if (changed) source.value = value;
    // Close and restore focus before the change handler runs: a synchronous
    // render may disable the source while the permission/model write starts.
    close({restoreFocus: true});
    if (changed) emitChange(source);
    sync();
  }

  function build() {
    const nodes = [];
    buttons = [];
    for (const group of groups) {
      if (group.label) {
        const heading = doc.createElement('div');
        heading.className = 'composer-picker-group-label';
        heading.setAttribute?.('role', 'presentation');
        heading.textContent = group.label;
        nodes.push(heading);
      }
      for (const option of group.options) {
        const button = doc.createElement('button');
        button.type = 'button';
        button.className = 'composer-picker-option';
        button.setAttribute?.('role', 'option');
        button.dataset.value = option.value;
        button.disabled = option.disabled;
        const copy = doc.createElement('span');
        copy.className = 'composer-picker-option-copy';
        const label = doc.createElement('span');
        label.className = 'composer-picker-option-label';
        label.textContent = option.label;
        copy.append(label);
        const hint = config.hint?.(option.value);
        if (hint) {
          const description = doc.createElement('span');
          description.className = 'composer-picker-option-hint';
          description.textContent = hint;
          copy.append(description);
        }
        button.append(copy);
        const check = doc.createElement('span');
        check.className = 'composer-picker-check';
        check.setAttribute?.('aria-hidden', 'true');
        check.append(uiIcon(doc, 'check'));
        button.append(check);
        if (config.dangerValue && option.value === config.dangerValue) {
          button.dataset.danger = 'true';
        }
        button.addEventListener?.('click', () => {
          if (!button.disabled) choose(option.value);
        });
        buttons.push(button);
        nodes.push(button);
      }
    }
    menu.replaceChildren(...nodes);
    menu.dataset.sig = signature;
  }

  function sync() {
    const hidden = container?.hidden === true;
    const nextGroups = readGroups(source);
    const nextSignature = JSON.stringify(nextGroups.map(group => [
      group.label,
      group.options.map(option => [
        option.value,
        option.label,
        option.disabled,
        config.hint?.(option.value) ?? '',
      ]),
    ]));
    const rebuilt = nextSignature !== signature;
    if (rebuilt) {
      groups = nextGroups;
      signature = nextSignature;
      build();
    } else {
      groups = nextGroups;
    }
    const all = groups.flatMap(group => group.options);
    const selected = all.find(option => option.value === String(source.value ?? ''));
    const display = selected?.label || config.emptyLabel || '';
    if (valueNode) valueNode.textContent = display;
    trigger.dataset.value = selected?.value ?? '';
    trigger.dataset.placeholder = String(!selected || selected.value === '');
    if (config.modeValue) trigger.dataset.mode = selected?.value ?? '';
    trigger.disabled = !!source.disabled || hidden || !all.length;
    trigger.title = source.title || config.title || '';
    trigger.setAttribute?.('aria-expanded', String(open));
    for (const button of buttons) {
      const selectedNow = button.dataset.value === (selected?.value ?? '');
      button.setAttribute?.('aria-selected', String(selectedNow));
      button.dataset.selected = String(selectedNow);
    }
    if ((trigger.disabled || hidden) && open) close();
    if (open) {
      fitFloatingToViewport(doc, menu);
      if (rebuilt) focusOption();
    }
  }

  function toggleMenu(event) {
    event?.preventDefault?.();
    if (trigger.disabled) return;
    if (open) close({restoreFocus: true});
    else openMenu();
  }
  trigger.addEventListener?.('click', toggleMenu);
  shortcut?.addEventListener('click', toggleMenu);
  trigger.addEventListener?.('keydown', event => {
    if (event?.key === 'ArrowDown' || event?.key === 'ArrowUp') {
      event.preventDefault?.();
      if (trigger.disabled) return;
      if (!open) openMenu({focus: event.key === 'ArrowUp' ? 'last' : 'selected'});
    } else if (event?.key === 'Escape' && open) {
      event.preventDefault?.();
      event.stopPropagation?.();
      close({restoreFocus: true});
    }
  });
  menu.addEventListener?.('keydown', event => {
    if (event?.key === 'Escape') {
      event.preventDefault?.();
      event.stopPropagation?.();
      close({restoreFocus: true});
      return;
    }
    const enabled = buttons.filter(button => !button.disabled);
    if (!enabled.length) return;
    const current = enabled.indexOf(event?.target);
    if (event?.key === 'ArrowDown' || event?.key === 'ArrowUp') {
      event.preventDefault?.();
      const delta = event.key === 'ArrowDown' ? 1 : -1;
      const start = current < 0 ? (delta > 0 ? -1 : enabled.length) : current;
      enabled[(start + delta + enabled.length) % enabled.length]?.focus?.({preventScroll: true});
    } else if (event?.key === 'Home' || event?.key === 'End') {
      event.preventDefault?.();
      (event.key === 'Home' ? enabled[0] : enabled.at(-1))?.focus?.({preventScroll: true});
    }
  });

  const api = {sync, close, refit() { if (open) fitFloatingToViewport(doc, menu); }, isOpen: () => open, contains};
  return api;
}

function createThinkingSlider(doc, controls) {
  const source = doc?.getElementById?.('composer-thinking-select');
  const control = doc?.getElementById?.('composer-thinking-control');
  const trigger = doc?.getElementById?.('composer-thinking-trigger');
  const popover = doc?.getElementById?.('composer-thinking-popover');
  const valueNode = doc?.getElementById?.('composer-thinking-value');
  const popoverValue = doc?.getElementById?.('composer-thinking-popover-value');
  const slider = doc?.getElementById?.('composer-thinking-slider');
  const fill = doc?.getElementById?.('composer-thinking-fill');
  const stops = doc?.getElementById?.('composer-thinking-stops');
  const thumb = doc?.getElementById?.('composer-thinking-thumb');
  const minLabel = doc?.getElementById?.('composer-thinking-min');
  const maxLabel = doc?.getElementById?.('composer-thinking-max');
  if (!source || !control || !trigger || !popover || !slider) {
    return {sync() {}, close() {}, refit() {}, isOpen: () => false, contains: () => false};
  }

  let options = [];
  let stopsNodes = [];
  let signature = null;
  let lastSourceValue = '';
  let preview = null;
  let open = false;

  const clampIndex = index => Math.max(0, Math.min(options.length - 1, index));
  const contains = target =>
    !!control.contains?.(target) || !!trigger.contains?.(target) || !!popover.contains?.(target);

  function optionAt(index) {
    return options[clampIndex(index)];
  }

  function close({restoreFocus = false} = {}) {
    const hadPreview = preview !== null;
    preview = null;
    if (popover.style) popover.style.transform = '';
    if (!open) {
      popover.hidden = true;
      trigger.setAttribute?.('aria-expanded', 'false');
      if (hadPreview) sync();
      return;
    }
    open = false;
    popover.hidden = true;
    trigger.setAttribute?.('aria-expanded', 'false');
    controls?.forget?.(api);
    if (hadPreview) sync();
    if (restoreFocus) trigger.focus?.({preventScroll: true});
  }

  function openPopover() {
    if (trigger.disabled || control.hidden) return;
    controls?.forgetAll?.();
    open = true;
    popover.hidden = false;
    trigger.setAttribute?.('aria-expanded', 'true');
    controls?.remember?.(api);
    fitFloatingToViewport(doc, popover);
    slider.focus?.({preventScroll: true});
  }

  function buildStops() {
    if (!stops) return;
    stopsNodes = [];
    const nodes = [];
    options.forEach((option, index) => {
      const dot = doc.createElement('span');
      dot.className = 'composer-thinking-stop';
      dot.dataset.index = String(index);
      dot.dataset.tone = thinkingToneForOption(option);
      dot.dataset.value = option.value;
      if (dot.style) {
        const position = options.length > 1 ? index / (options.length - 1) : 0;
        dot.style.left = `calc(13px + (100% - 26px) * ${position})`;
      }
      stopsNodes.push(dot);
      nodes.push(dot);
    });
    stops.replaceChildren(...nodes);
  }

  function paint(index) {
    if (!options.length) return;
    const clamped = clampIndex(index);
    const current = optionAt(clamped);
    const label = current?.label || '默认';
    const tone = thinkingToneForOption(current);
    if (valueNode) valueNode.textContent = label;
    if (popoverValue) popoverValue.textContent = label;
    trigger.title = current?.label ? `思考档位：${current.label}` : '思考档位';
    for (const node of [control, trigger, popover, fill, thumb]) {
      if (node?.dataset) node.dataset.tone = tone;
    }
    const progress = options.length > 1 ? clamped / (options.length - 1) : 0;
    if (fill) {
      fill.dataset.progress = String(progress);
      if (fill.style) {
        fill.style.width = `calc(13px + (100% - 26px) * ${progress})`;
      }
    }
    if (thumb) {
      thumb.dataset.progress = String(progress);
      if (thumb.style) thumb.style.left = `calc(13px + (100% - 26px) * ${progress})`;
    }
    for (const dot of stopsNodes) {
      const idx = Number(dot.dataset.index);
      dot.dataset.filled = String(idx <= clamped);
      dot.dataset.active = String(idx === clamped);
    }
    slider.setAttribute?.('aria-valuetext', current?.label || '');
    slider.title = current?.label ? `思考档位：${current.label}` : '思考档位';
  }

  function sync() {
    const visible = !source.hidden;
    const disabled = !!source.disabled;
    const nextOptions = [...(source.children ?? [])]
      .filter(child => String(child?.tagName ?? '').toUpperCase() === 'OPTION')
      .map(optionRecord);
    const nextSignature = JSON.stringify(nextOptions.map(option => [
      option.value,
      option.label,
      option.disabled,
    ]));
    if (nextSignature !== signature) {
      signature = nextSignature;
      options = nextOptions;
      preview = null;
      buildStops();
      if (minLabel) minLabel.textContent = options[0]?.label || '默认';
      if (maxLabel) maxLabel.textContent = options.at(-1)?.label || '';
    } else {
      options = nextOptions;
    }
    const shown = visible && options.length > 1;
    control.hidden = !shown;
    if (!shown) {
      preview = null;
      slider.disabled = true;
      trigger.disabled = true;
      if (control.dataset) control.dataset.disabled = 'true';
      close();
      return;
    }
    if (disabled) {
      preview = null;
      close();
    }
    trigger.disabled = disabled;
    trigger.setAttribute?.('aria-expanded', String(open));
    const sourceValue = String(source.value ?? '');
    if (sourceValue !== lastSourceValue) {
      lastSourceValue = sourceValue;
      preview = null;
    }
    const selectedIndex = options.findIndex(option => option.value === sourceValue);
    const index = preview !== null && options[preview] ? preview : Math.max(0, selectedIndex);
    slider.min = '0';
    slider.max = String(Math.max(0, options.length - 1));
    slider.step = '1';
    slider.value = String(index);
    slider.disabled = disabled;
    if (control.dataset) control.dataset.disabled = String(disabled);
    paint(index);
    if (open) fitFloatingToViewport(doc, popover);
  }

  trigger.addEventListener?.('click', event => {
    event?.preventDefault?.();
    if (trigger.disabled || control.hidden) return;
    if (open) close({restoreFocus: true});
    else openPopover();
  });
  trigger.addEventListener?.('keydown', event => {
    if (event?.key === 'ArrowDown' && !open) {
      event.preventDefault?.();
      openPopover();
    } else if (event?.key === 'Escape' && open) {
      event.preventDefault?.();
      event.stopPropagation?.();
      close({restoreFocus: true});
    }
  });
  popover.addEventListener?.('keydown', event => {
    if (event?.key === 'Escape') {
      event.preventDefault?.();
      event.stopPropagation?.();
      close({restoreFocus: true});
    }
  });
  slider.addEventListener?.('input', () => {
    if (slider.disabled) return;
    const index = Number(slider.value);
    if (!Number.isInteger(index) || !options[index]) return;
    preview = index;
    paint(index);
  });
  const clearPreviewOnRelease = () => {
    if (preview === null) return;
    const option = options[preview];
    if (!option || option.value === String(source.value ?? '')) {
      preview = null;
      sync();
    }
  };
  slider.addEventListener?.('pointerup', clearPreviewOnRelease);
  slider.addEventListener?.('blur', clearPreviewOnRelease);
  slider.addEventListener?.('change', () => {
    if (slider.disabled) return;
    const index = Number(slider.value);
    const option = options[index];
    if (!option) return;
    preview = null;
    if (source.value !== option.value) {
      source.value = option.value;
      emitChange(source);
    }
    sync();
  });

  const api = {sync, close, refit() { if (open) fitFloatingToViewport(doc, popover); }, isOpen: () => open, contains};
  return api;
}

export function createComposerPickers(doc = globalThis.document, session) {
  let openPicker = null;
  const controls = {
    remember(picker) {
      if (openPicker && openPicker !== picker) openPicker.close();
      openPicker = picker;
    },
    forget(picker) {
      if (openPicker === picker) openPicker = null;
    },
    forgetAll() {
      if (openPicker) {
        const previous = openPicker;
        openPicker = null;
        previous.close();
      }
    },
  };
  const permission = createPicker(doc, {
    sourceId: 'composer-permission-mode',
    triggerId: 'composer-permission-trigger',
    valueId: 'composer-permission-trigger-value',
    menuId: 'composer-permission-menu',
    wrapperId: 'composer-permission-picker',
    containerId: 'composer-permission',
    modeValue: true,
    dangerValue: 'danger-full-access',
    hint: value => PERMISSION_HINTS[value] ?? null,
    emptyLabel: '权限模式',
    title: '权限模式',
  }, controls);
  const model = createPicker(doc, {
    sourceId: 'composer-model-select',
    triggerId: 'composer-model-trigger',
    shortcutId: 'failure-model',
    valueId: 'composer-model-trigger-value',
    menuId: 'composer-model-menu',
    wrapperId: 'composer-model-picker',
    containerId: 'composer-model-bar',
    emptyLabel: '选择模型',
    title: '切换当前会话模型',
  }, controls);
  const thinking = createThinkingSlider(doc, controls);
  const quota = session && createSubscriptionQuota(doc, session, controls, fitFloatingToViewport);
  doc?.addEventListener?.('click', event => {
    if (!openPicker) return;
    if (openPicker.contains(event?.target)) return;
    openPicker.close();
  });
  doc?.addEventListener?.('keydown', event => {
    if (!openPicker || event?.key !== 'Escape') return;
    event.preventDefault?.();
    event.stopImmediatePropagation?.();
    openPicker.close({restoreFocus: true});
  });
  return {
    sync() {
      permission.sync();
      model.sync();
      thinking.sync();
      quota?.sync();
    },
    close() {
      controls.forgetAll();
    },
    refit() {
      permission.refit();
      model.refit();
      thinking.refit();
      quota?.refit();
    },
    permission,
    model,
    thinking,
    quota,
  };
}
