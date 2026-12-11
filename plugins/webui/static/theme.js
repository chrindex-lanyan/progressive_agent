/* Intentionally a parser-blocking, same-origin script before the stylesheets. */
(() => {
  const key = 'progressive-agent.theme';
  // Narrow, fixed bridges for non-sensitive view preferences. Business modules
  // never touch storage directly; this file already owns local view state.
  const layoutKey = 'progressive-agent.layout.v1';
  const bootKey = 'progressive-agent.ui-boot-hint';
  const scheduleTimer = typeof setTimeout === 'function' ? setTimeout
    : typeof window.setTimeout === 'function' ? window.setTimeout.bind(window) : null;
  const cancelTimer = typeof clearTimeout === 'function' ? clearTimeout
    : typeof window.clearTimeout === 'function' ? window.clearTimeout.bind(window) : null;
  const nextFrame = typeof requestAnimationFrame === 'function' ? requestAnimationFrame
    : typeof window.requestAnimationFrame === 'function' ? window.requestAnimationFrame.bind(window) : null;
  window.__paPaneLayout = {
    read() {
      try { return JSON.parse(window.localStorage.getItem(layoutKey) || 'null'); }
      catch { return null; }
    },
    write(value) {
      try { window.localStorage.setItem(layoutKey, JSON.stringify(value)); } catch { /* Keep the in-page width. */ }
    },
  };
  const root = document.documentElement;
  let bootTimer = null;
  const clearBoot = () => {
    if (bootTimer !== null && cancelTimer) {
      cancelTimer(bootTimer);
      bootTimer = null;
    }
    delete root.dataset.authBoot;
  };
  window.__paAuthBoot = {
    mark() {
      try { window.sessionStorage?.setItem(bootKey, '1'); } catch { /* UI hint only. */ }
    },
    clear() {
      try { window.sessionStorage?.removeItem(bootKey); } catch { /* UI hint only. */ }
      clearBoot();
    },
    done: clearBoot,
  };
  let bootHint = null;
  try { bootHint = window.sessionStorage?.getItem(bootKey) ?? null; } catch { /* Storage may be blocked. */ }
  if (bootHint === '1') {
    root.dataset.authBoot = 'pending';
    if (scheduleTimer) bootTimer = scheduleTimer(clearBoot, 1500);
  }

  let switchTimer = null;
  let switchSeq = 0;
  const clearThemeSwitch = () => {
    if (switchTimer !== null && cancelTimer) {
      cancelTimer(switchTimer);
      switchTimer = null;
    }
    delete root.dataset.themeSwitching;
  };
  const apply = (value, switching = false) => {
    const next = value === 'dark' ? 'dark' : 'light';
    const suppress = switching && root.dataset.theme !== next && (!!nextFrame || !!scheduleTimer);
    if (suppress) {
      if (switchTimer !== null && cancelTimer) {
        cancelTimer(switchTimer);
        switchTimer = null;
      }
      root.dataset.themeSwitching = '1';
    }
    root.dataset.theme = next;
    if (suppress) {
      const seq = ++switchSeq;
      const finish = () => { if (seq === switchSeq) clearThemeSwitch(); };
      if (nextFrame) nextFrame(() => nextFrame(finish));
      if (scheduleTimer) switchTimer = scheduleTimer(finish, nextFrame ? 120 : 0);
    }
  };
  let saved;
  try { saved = window.localStorage.getItem(key); } catch { /* Storage may be blocked. */ }
  apply(saved);

  document.addEventListener('DOMContentLoaded', () => {
    const select = document.getElementById('theme-preference');
    const toggle = document.getElementById('theme-toggle');
    const syncControls = () => {
      const dark = root.dataset.theme === 'dark';
      if (select) select.value = root.dataset.theme;
      if (!toggle) return;
      toggle.textContent = dark ? '☀' : '☾';
      toggle.setAttribute('aria-pressed', String(dark));
      toggle.setAttribute('aria-label', dark ? '切换到浅色主题' : '切换到深色主题');
      toggle.title = dark ? '切换到浅色主题' : '切换到深色主题';
    };
    const setTheme = (value) => {
      apply(value, true);
      try { window.localStorage.setItem(key, root.dataset.theme); } catch { /* Keep the in-page choice. */ }
      syncControls();
    };
    if (select) select.addEventListener('change', () => setTheme(select.value));
    if (toggle) toggle.addEventListener('click', () => setTheme(root.dataset.theme === 'dark' ? 'light' : 'dark'));
    window.addEventListener('storage', (event) => {
      if (event.key !== key && event.key !== null) return;
      apply(event.newValue, true);
      syncControls();
    });
    syncControls();
  });
})();
