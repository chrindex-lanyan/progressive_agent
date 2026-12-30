import {humanizeError} from '../rpc.mjs';

// A review is bound to the unfiltered index returned by the active workspace.
// Read requests can be superseded. A write is sent once and never replayed.
export function createGitActions(state, {rpc, get, doc, onUnauthorized, render, refresh, active}) {
  const open = get('commit'), editor = get('editor'), message = get('message');
  const cancel = get('cancel'), confirm = get('confirm'), feedback = get('feedback');
  let token, review, count = 0, pending, timer;
  const writable = () => token && active() && state.capabilities.has('workspace.git.write');
  function notify(text = '', error = false) {
    clearTimeout(timer);
    feedback.hidden = !text || !active();
    feedback.textContent = text;
    feedback.dataset.error = String(error);
    if (text && !error) {
      timer = setTimeout(() => notify(), 4000);
      timer.unref?.();
    }
  }

  function sync() {
    open.hidden = !writable() || !count || !!review;
    open.disabled = !!pending;
    editor.hidden = !review;
    message.disabled = cancel.disabled = !!pending;
    confirm.disabled = !!pending || !review || token !== review || !message.value.trim();
    if (review) confirm.textContent = pending?.action === 'commit' ? '正在提交…' : '确认提交 '+count+' 项';
  }

  async function write(params, expected) {
    if (!writable() || pending || token !== expected) return;
    const request = pending = {...params, index_token:expected};
    sync();
    get('list').setAttribute('aria-busy','true');
    for (const button of get('list').querySelectorAll('.change-index')) button.disabled = true;
    notify();
    try {
      const result = await rpc.call('workspace.git.write',request);
      if (pending !== request) return;
      if (params.action === 'commit') {
        message.value = '';
        review = undefined;
        if (active()) notify('已提交 '+result.commit.slice(0,8));
      }
    } catch (error) {
      if (pending !== request) return;
      // A refresh after a lost reply may already show the committed tree.
      // Keep the original outcome and require a new review before resending.
      review = undefined;
      if (error?.status === 401) onUnauthorized(error);
      const unknown = error?.data?.code === 'remote_effect_unknown';
      notify(unknown && params.action === 'commit'
        ? 'SSH 连接中断，提交结果未确认。请先核对远端提交历史。' : humanizeError(error),true);
    } finally {
      if (pending === request) {
        pending = undefined;
        get('list').setAttribute('aria-busy','false');
        sync();
        if (active()) void refresh();
      }
    }
  }

  open.onclick = () => {
    if (!writable() || !count || pending) return;
    review = token;
    get('destination').textContent = '提交至 '+get('branch').textContent;
    notify();
    sync();
    render();
    message.focus();
  };
  cancel.onclick = () => {
    if (pending) return;
    review = undefined;
    sync();
    render();
    open.focus();
  };
  message.oninput = sync;
  confirm.onclick = () => {
    if (review && message.value.trim()) void write({action:'commit',message:message.value.trim()},review);
  };

  function decorate(row,file) {
    if (!writable() || review) return row;
    const expected = token;
    const staged = file.group === 'staged';
    const label = (staged ? '取消暂存 ' : '暂存 ')+(file.old_path ? file.old_path+' → ' : '')+file.path;
    const button = doc.createElement('button');
    button.type = 'button';
    button.className = 'change-index icon-button';
    button.disabled = !!pending;
    button.title = label;
    button.setAttribute('aria-label',label);
    const svg = doc.createElementNS('http://www.w3.org/2000/svg','svg');
    svg.setAttribute('viewBox','0 0 16 16');
    svg.setAttribute('aria-hidden','true');
    const path = doc.createElementNS('http://www.w3.org/2000/svg','path');
    path.setAttribute('d',staged ? 'M3 8h10' : 'M3 8h10M8 3v10');
    svg.append(path);
    const caption = doc.createElement('span');
    caption.textContent = staged ? '取消暂存' : '暂存';
    button.append(svg,caption);
    button.onclick = () => {
      if (!review) void write({action:staged?'unstage':'stage',path:file.path},expected);
    };
    const container = doc.createElement('div');
    container.className = 'change-index-row';
    container.append(row,button);
    return container;
  }

  function leave() {
    review = token = undefined;
    count = 0;
    feedback.hidden = true;
    sync();
  }
  leave();
  return {
    decorate, leave,
    reviewing: () => !!review,
    suspend() {
      token = undefined;
      // A write may finish on another file tab. Keep its outcome scoped to
      // this workspace, even if the subsequent SSH read also fails.
      feedback.hidden = !feedback.textContent;
      sync();
    },
    status(data) {
      token = !data.truncated && data.index_token;
      count = data.files.filter(f=>f.group === 'staged').length;
      if (review && review !== token) {
        review = undefined;
        notify('分支或暂存内容已变化，请重新核对。',true);
      }
      sync();
    },
    reset() {
      pending = undefined;
      get('list').setAttribute('aria-busy','false');
      message.value = '';
      notify();
      leave();
    },
  };
}
