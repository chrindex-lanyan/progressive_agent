import {el} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';

const LIMIT = 128;
const plain = value => !!value && typeof value === 'object' && !Array.isArray(value);
const text = value => typeof value === 'string' && value.length > 0 && value.length <= 256;
const uuid = value => typeof value === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value);
const time = value => typeof value === 'string' && value.length <= 64
  && /^\d{4}-\d{2}-\d{2}T/.test(value) && Number.isFinite(Date.parse(value));

// Metadata never creates authority. Older Core versions omit history; malformed
// histories are rejected as a whole instead of presenting a partial audit trail.
export function parseGrantHistory(value) {
  if (value === undefined) return null;
  if (!plain(value) || value.version !== 1 || value.retention !== 'current_client_memory'
      || value.limit !== LIMIT || typeof value.truncated !== 'boolean'
      || !Array.isArray(value.events) || value.events.length > LIMIT) throw Error('Invalid Grant history');
  const seen = new Set();
  const events = value.events.map(event => {
    const grant = event?.grant;
    if (!plain(event) || !uuid(event.event_id) || seen.has(event.event_id)
        || !['granted', 'revoked'].includes(event.action) || !time(event.occurred_at) || !text(event.actor)
        || !plain(grant) || !uuid(grant.grant_id) || !text(grant.subject) || !text(grant.created_by)
        || !['read', 'write'].includes(grant.scope) || grant.target !== 'global' || !time(grant.created_at)) {
      throw Error('Invalid Grant history event');
    }
    seen.add(event.event_id);
    return {event_id:event.event_id, action:event.action, occurred_at:event.occurred_at, actor:event.actor,
      grant:{grant_id:grant.grant_id, subject:grant.subject, scope:grant.scope, target:grant.target,
        created_at:grant.created_at, created_by:grant.created_by}};
  });
  return {events, truncated:value.truncated};
}

export function renderGrantHistory(document, history, {error = '', stale = false} = {}) {
  const root = document.getElementById('settings-kb-grant-history');
  const note = document.getElementById('settings-kb-grant-history-note');
  const rows = document.getElementById('settings-kb-grant-history-list');
  if (!root || !note || !rows) return;
  rows.replaceChildren();
  root.hidden = !history && !error;
  note.textContent = error || (history
    ? '仅保留本次登录最近 128 条记录，登出或重启后清除。记录按发生顺序倒序排列，不代表当前权限。'
      + (history.truncated ? '较早记录已超出保留范围。' : '')
      + (stale ? '授权记录待核对，请刷新授权与记录。' : '')
    : '');
  if (!history) return;
  if (!history.events.length) rows.append(el(document, 'li', 'empty', '本次登录暂无授权变更。'));
  for (const event of history.events) {
    const grant = event.grant;
    const row = el(document, 'li', 'card settings-kb-grant-event');
    row.append(el(document, 'strong', '', (event.action === 'granted' ? '授予' : '撤销')
      + '全局' + (grant.scope === 'write' ? '写入' : '读取') + ' · ' + (formatLocalTime(event.occurred_at) ?? '不可得')));
    row.append(el(document, 'p', 'hint', '操作者：' + event.actor + ' · 授权对象：' + grant.subject));
    row.append(el(document, 'p', 'hint', '创建者：' + grant.created_by + ' · 创建时间：' + (formatLocalTime(grant.created_at) ?? '不可得')));
    row.append(el(document, 'p', 'hint', '授权 ID：' + grant.grant_id));
    rows.append(row);
  }
}
