// Composer '/' slash-command autocomplete mirroring Core's src/commands.rs.
// Pure DOM rendering (zero innerHTML), lazy session.skills lookup on '/skill '.

const SKILLS_TTL_MS = 30_000;

export const SLASH_COMMANDS = Object.freeze([
  Object.freeze({
    id: 'stop',
    name: 'stop',
    label: '/stop',
    argHint: '',
    insert: '/stop',
    description: '在安全边界停止当前运行',
    keepOpen: false,
  }),
  Object.freeze({
    id: 'compact',
    name: 'compact',
    label: '/compact',
    argHint: '',
    insert: '/compact',
    description: '立即压缩历史，运行中等到步骤结束',
    keepOpen: false,
  }),
  Object.freeze({
    id: 'skill',
    name: 'skill',
    label: '/skill',
    argHint: '<技能 | clear>',
    insert: '/skill ',
    description: '选择或清除会话技能',
    keepOpen: true,
  }),
]);

/**
 * Parse composer input for slash-command autocomplete.
 * Matches Core src/commands.rs: single-line leading slash commands only;
 * filesystem paths with additional slashes (e.g. /usr/bin/cargo) return null.
 */
export function parseSlashInput(value, caret) {
  const raw = String(value ?? '');
  if (!raw || /[\r\n]/.test(raw)) return null;
  if (typeof caret === 'number' && caret >= 0 && caret < raw.length) {
    // Only suggest while editing at the end of the single-line command.
    if (raw.slice(caret).trim().length > 0) return null;
  }
  const cmdMatch = /^(\s*)\/([A-Za-z0-9_-]*)$/.exec(raw);
  if (cmdMatch) {
    return {
      mode: 'command',
      prefix: cmdMatch[1],
      query: cmdMatch[2].toLowerCase(),
    };
  }
  const skillMatch = /^(\s*)\/skill\s+([A-Za-z0-9_.:-]*)$/i.exec(raw);
  if (skillMatch) {
    return {
      mode: 'skill',
      prefix: skillMatch[1],
      query: skillMatch[2].toLowerCase(),
    };
  }
  return null;
}

function matchRank(haystack, query) {
  if (!query) return 0;
  const lower = String(haystack ?? '').toLowerCase();
  if (lower.startsWith(query)) return 0;
  if (lower.includes(query)) return 1;
  return -1;
}

function textOf(value) {
  return typeof value === 'string' ? value.trim() : '';
}

function el(doc, tag, className, text) {
  const node = doc.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

export function createComposerSlash({
  doc = document,
  input,
  menu,
  state,
  rpc,
  hasCapability,
  onChange,
  now = () => Date.now(),
} = {}) {
  let open = false;
  let items = [];
  let activeIndex = 0;
  let currentParsed = null;
  let dismissedValue = null;
  let skillsCache = null; // {sessionId, entries, selectedId, fetchedAt, loading, failed}
  let skillsRequestId = 0;
  let lastCompositionEndAt = -Infinity;

  function sessionId() {
    const id = state?.session?.id;
    return typeof id === 'string' && id ? id : null;
  }

  function canFetchSkills() {
    if (!state?.authenticated || !sessionId() || typeof rpc?.call !== 'function') return false;
    return typeof hasCapability === 'function' ? !!hasCapability(state, 'session.skills') : false;
  }

  function ensureSkillsLoaded() {
    const sid = sessionId();
    if (!sid || !canFetchSkills()) return;
    const t = now();
    if (
      skillsCache &&
      skillsCache.sessionId === sid &&
      (skillsCache.loading || (t - skillsCache.fetchedAt) < SKILLS_TTL_MS)
    ) {
      return;
    }
    const reqId = ++skillsRequestId;
    skillsCache = {
      sessionId: sid,
      entries: skillsCache?.sessionId === sid ? skillsCache.entries : [],
      selectedId: skillsCache?.sessionId === sid ? skillsCache.selectedId : null,
      fetchedAt: skillsCache?.sessionId === sid ? skillsCache.fetchedAt : 0,
      loading: true,
      failed: false,
    };
    Promise.resolve()
      .then(() => rpc.call('session.skills', {session_id: sid}))
      .then(result => {
        if (reqId !== skillsRequestId || sessionId() !== sid) return;
        const rawEntries = Array.isArray(result?.catalog?.entries) ? result.catalog.entries : [];
        const entries = rawEntries
          .map(entry => ({
            id: textOf(entry?.id),
            name: textOf(entry?.name),
            description: textOf(entry?.description),
            source: textOf(entry?.source),
          }))
          .filter(entry => entry.id.length > 0);
        const selectedId = textOf(result?.selected_id) || null;
        skillsCache = {
          sessionId: sid,
          entries,
          selectedId,
          fetchedAt: now(),
          loading: false,
          failed: false,
        };
        if (open && currentParsed?.mode === 'skill') sync();
      })
      .catch(() => {
        if (reqId !== skillsRequestId || sessionId() !== sid) return;
        skillsCache = {
          sessionId: sid,
          entries: [],
          selectedId: null,
          fetchedAt: now(),
          loading: false,
          failed: true,
        };
        if (open && currentParsed?.mode === 'skill') sync();
      });
  }

  function buildItems(parsed) {
    if (parsed.mode === 'command') {
      const scored = [];
      for (const cmd of SLASH_COMMANDS) {
        const rank = matchRank(cmd.name, parsed.query);
        if (rank >= 0) scored.push({rank, item: cmd});
      }
      scored.sort((a, b) => a.rank - b.rank);
      return {
        mode: 'command',
        items: scored.map(row => row.item),
        statusText: '',
      };
    }

    // Skill argument mode: '/skill <query>'
    const sid = sessionId();
    const canList = canFetchSkills();
    if (canList) ensureSkillsLoaded();
    const cache = skillsCache && skillsCache.sessionId === sid ? skillsCache : null;
    const selectedId = cache?.selectedId ?? null;
    const query = parsed.query;
    const scored = [];

    const clearRank = matchRank('clear', query);
    if (clearRank >= 0) {
      scored.push({
        rank: clearRank,
        order: 0,
        item: {
          id: 'skill-clear',
          label: '/skill clear',
          argHint: '',
          badge: selectedId ? '清除当前' : '',
          insert: '/skill clear',
          description: selectedId ? '清除已选技能（' + selectedId + '）' : '清除当前已选技能',
          keepOpen: false,
        },
      });
    }

    const entries = cache?.entries ?? [];
    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i];
      const rankId = matchRank(entry.id, query);
      const rankName = matchRank(entry.name, query);
      const rankDesc = query ? matchRank(entry.description, query) : -1;
      const ranks = [rankId, rankName, rankDesc].filter(r => r >= 0);
      if (!ranks.length) continue;
      const best = Math.min(...ranks);
      const isSelected = selectedId === entry.id;
      scored.push({
        rank: best,
        order: i + 1,
        item: {
          id: 'skill-' + entry.id,
          label: '/skill ' + entry.id,
          argHint: '',
          badge: isSelected ? '当前已选' : '',
          insert: '/skill ' + entry.id,
          description: entry.description || entry.name || '选择该技能（下一步生效）',
          keepOpen: false,
        },
      });
    }

    scored.sort((a, b) => a.rank - b.rank || a.order - b.order);
    let statusText = '';
    if (canList && cache?.loading) {
      statusText = '正在读取可用技能…';
    } else if (canList && cache && !cache.loading && cache.failed) {
      statusText = '读取可用技能失败';
    } else if (canList && cache && !cache.loading && !entries.length) {
      statusText = '当前会话暂无已加载技能';
    }
    return {
      mode: 'skill',
      items: scored.map(row => row.item),
      statusText,
    };
  }

  function updateAria() {
    if (!input) return;
    input.setAttribute?.('aria-expanded', open ? 'true' : 'false');
    if (open && items[activeIndex]) {
      input.setAttribute?.('aria-activedescendant', 'composer-slash-opt-' + activeIndex);
    } else {
      input.removeAttribute?.('aria-activedescendant');
    }
  }

  function updateActiveHighlight() {
    if (!menu) return;
    const buttons = [...(menu.children ?? [])].filter(
      child => String(child?.getAttribute?.('role') ?? '') === 'option',
    );
    buttons.forEach((btn, idx) => {
      const active = idx === activeIndex;
      btn.setAttribute?.('aria-selected', active ? 'true' : 'false');
      if (btn.classList?.toggle) btn.classList.toggle('is-active', active);
      else btn.className = active ? 'composer-slash-item is-active' : 'composer-slash-item';
      if (active) btn.scrollIntoView?.({block: 'nearest'});
    });
    updateAria();
  }

  function render(mode, list, statusText) {
    if (!menu) return;
    const nodes = [];
    const head = el(doc, 'div', 'composer-slash-head');
    head.append(
      el(doc, 'span', 'composer-slash-title', mode === 'skill' ? '技能指令' : '快捷指令'),
      el(doc, 'span', 'composer-slash-hint', 'Tab / Enter 补全 · Esc 关闭'),
    );
    nodes.push(head);

    list.forEach((item, idx) => {
      const btn = el(doc, 'button', idx === activeIndex ? 'composer-slash-item is-active' : 'composer-slash-item');
      btn.type = 'button';
      btn.id = 'composer-slash-opt-' + idx;
      btn.setAttribute?.('role', 'option');
      btn.setAttribute?.('aria-selected', idx === activeIndex ? 'true' : 'false');
      btn.tabIndex = -1;

      const main = el(doc, 'span', 'composer-slash-main');
      main.append(el(doc, 'code', 'composer-slash-cmd', item.label));
      if (item.argHint) main.append(el(doc, 'span', 'composer-slash-arg', item.argHint));
      if (item.badge) main.append(el(doc, 'span', 'composer-slash-badge', item.badge));
      btn.append(main);
      if (item.description) btn.append(el(doc, 'span', 'composer-slash-desc', item.description));

      btn.addEventListener('mousedown', event => {
        event.preventDefault?.();
      });
      btn.addEventListener('mouseenter', () => {
        if (activeIndex !== idx) {
          activeIndex = idx;
          updateActiveHighlight();
        }
      });
      btn.addEventListener('click', event => {
        event.preventDefault?.();
        accept(item);
      });
      nodes.push(btn);
    });

    if (statusText) {
      nodes.push(el(doc, 'div', 'composer-slash-status', statusText));
    }

    menu.replaceChildren(...nodes);
    menu.hidden = false;
    open = true;
    updateAria();
  }

  function close() {
    open = false;
    items = [];
    currentParsed = null;
    if (menu) {
      menu.hidden = true;
      menu.replaceChildren?.();
    }
    updateAria();
  }

  function dismiss() {
    dismissedValue = String(input?.value ?? '');
    close();
  }

  function accept(item) {
    if (!input || !item) return;
    const prefix = currentParsed?.prefix ?? '';
    const nextValue = prefix + item.insert;
    input.value = nextValue;
    try {
      input.setSelectionRange?.(nextValue.length, nextValue.length);
    } catch { /* ignore non-selectable environments */ }
    onChange?.(nextValue);
    input.focus?.();
    if (item.keepOpen) {
      dismissedValue = null;
      activeIndex = 0;
      sync();
    } else {
      dismissedValue = nextValue;
      close();
    }
  }

  function sync() {
    if (!input || !menu || input.disabled) {
      close();
      return;
    }
    const raw = String(input.value ?? '');
    if (dismissedValue !== null) {
      if (raw === dismissedValue) {
        close();
        return;
      }
      dismissedValue = null;
    }
    const caret = typeof input.selectionStart === 'number' ? input.selectionStart : raw.length;
    const parsed = parseSlashInput(raw, caret);
    if (!parsed) {
      close();
      return;
    }
    const queryChanged = !currentParsed || currentParsed.mode !== parsed.mode || currentParsed.query !== parsed.query;
    currentParsed = parsed;
    const built = buildItems(parsed);
    if (!built.items.length && !built.statusText) {
      close();
      return;
    }
    items = built.items;
    if (queryChanged || activeIndex >= items.length || activeIndex < 0) activeIndex = 0;
    render(built.mode, items, built.statusText);
  }

  function handleKeydown(event) {
    if (!event || event.isComposing || event.keyCode === 229) return false;
    // WebKitGTK (IBus/Fcitx5) fires compositionend right before the confirming
    // Enter keydown with isComposing already false; ignore that trailing Enter.
    if (event.key === 'Enter' && (now() - lastCompositionEndAt) < 50) return false;
    if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
      if (open) close();
      return false;
    }
    if (!open) return false;
    if (event.key === 'Escape') {
      event.preventDefault?.();
      dismiss();
      return true;
    }
    if (!items.length) return false;
    if (event.key === 'ArrowDown') {
      event.preventDefault?.();
      activeIndex = (activeIndex + 1) % items.length;
      updateActiveHighlight();
      return true;
    }
    if (event.key === 'ArrowUp') {
      event.preventDefault?.();
      activeIndex = (activeIndex - 1 + items.length) % items.length;
      updateActiveHighlight();
      return true;
    }
    if (event.key === 'Tab' || (event.key === 'Enter' && !event.shiftKey && !event.altKey)) {
      event.preventDefault?.();
      accept(items[activeIndex] ?? items[0]);
      return true;
    }
    return false;
  }

  function invalidateSkills() {
    skillsRequestId++;
    skillsCache = null;
  }

  function reset() {
    dismissedValue = null;
    activeIndex = 0;
    invalidateSkills();
    close();
  }

  if (input?.addEventListener) {
    input.addEventListener('compositionend', () => {
      lastCompositionEndAt = now();
    });
  }

  if (doc?.addEventListener) {
    doc.addEventListener('pointerdown', event => {
      if (!open) return;
      const target = event?.target;
      if (target && (menu?.contains?.(target) || input?.contains?.(target) || target === input)) return;
      dismiss();
    });
  }

  return {
    sync,
    close,
    dismiss,
    reset,
    invalidateSkills,
    handleKeydown,
    isOpen: () => open,
  };
}
