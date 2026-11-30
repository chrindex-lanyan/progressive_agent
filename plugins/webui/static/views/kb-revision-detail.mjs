// Explicit, bounded views of saved changes. No current item body is used here.
import {el,clipped} from '../renderers/safe.mjs';
import {formatLocalTime} from '../time.mjs';
import {$} from './dom.mjs';

export const REVISION_GET = 'kb.revision.get';
export const REVISION_CONTENT = 'kb.revision.content';
const PART_BYTES = 16384, MAX_BYTES = 16 * 1024 * 1024;
const plain = value => !!value && typeof value === 'object' && !Array.isArray(value);
const integer = value => Number.isSafeInteger(value) && value >= 0;
const uuid = value => typeof value === 'string' && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(value)
  && value !== '00000000-0000-0000-0000-000000000000';
const bounded = (value, max) => typeof value === 'string' && value.length <= max;
const nullable = (value, max) => value === null || bounded(value, max);
const byteLength = value => new TextEncoder().encode(value).length;
const fingerprint = value => plain(value) && integer(value.bytes) && value.bytes >= 2 && value.bytes <= MAX_BYTES
  && typeof value.sha256 === 'string' && /^[0-9a-f]{64}$/.test(value.sha256);
const sameFingerprint = (a, b) => a?.sha256 === b?.sha256 && a?.bytes === b?.bytes;
const confidence = value => typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 1;
function validDetail(result, request) {
  if (!plain(result) || byteLength(JSON.stringify(result)) > 512 * 1024
      || result.scope !== request.scope || result.item_id !== request.item_id || result.coverage !== 'recorded_changes') return false;
  const r = result.revision, c = result.changes, reviews = result.reviews;
  if (!plain(r) || r.id !== request.revision_id || r.item_id !== request.item_id || !integer(r.seq) || r.seq < 1
      || !bounded(r.change_summary, 8192) || !bounded(r.actor, 1024) || !bounded(r.created_at, 128)
      || !confidence(r.confidence_before) || !confidence(r.confidence_after)
      || !plain(c) || !fingerprint(c.fingerprint)) return false;
  if (c.state === 'inline') {
    if (!plain(c.value) || Object.keys(c.value).length > 128 || c.fingerprint.bytes > 65536
        || byteLength(JSON.stringify(c.value)) > 128 * 1024) return false;
  } else if (c.state !== 'paged' || c.value !== null) return false;
  if (!plain(reviews) || reviews.relationship !== 'applied_version_reference' || !integer(reviews.total)
      || reviews.limit !== 10 || !Array.isArray(reviews.entries)
      || reviews.entries.length !== Math.min(10, reviews.total)
      || reviews.truncated !== (reviews.total > reviews.entries.length)) return false;
  const ids = new Set();
  for (const row of reviews.entries) {
    if (!plain(row) || !uuid(row.proposal_id) || ids.has(row.proposal_id) || row.applied_revision !== r.seq
        || (row.base_revision !== null && (!integer(row.base_revision) || row.base_revision < 0 || row.base_revision > r.seq))
        || !nullable(row.reviewed_by, 1024) || !nullable(row.reviewed_at, 128)
        || !bounded(row.reason_excerpt, 512) || !nullable(row.review_note_excerpt, 512)
        || typeof row.reason_truncated !== 'boolean' || typeof row.review_note_truncated !== 'boolean') return false;
    ids.add(row.proposal_id);
  }
  return true;
}
function validPart(result, params) {
  if (!plain(result) || result.scope !== params.scope || result.item_id !== params.item_id
      || result.revision_id !== params.revision_id || result.coverage !== 'recorded_changes' || result.format !== 'stored_json_text'
      || !sameFingerprint(result.fingerprint, params.fingerprint) || result.offset !== params.offset
      || result.limit !== params.limit || !integer(result.next_offset) || result.next_offset < result.offset
      || result.next_offset > params.fingerprint.bytes || result.eof !== (result.next_offset === params.fingerprint.bytes)
      || !bounded(result.text, params.limit)) return false;
  // Reject isolated UTF-16 surrogates rather than counting replacement bytes.
  for (const char of result.text) {
    const code = char.codePointAt(0);
    if (code >= 0xd800 && code <= 0xdfff) return false;
  }
  const size = byteLength(result.text);
  return size === result.next_offset - result.offset && size <= params.limit
    && (result.eof || size >= params.limit - 3);
}

export function createRevisionDetail({rpc, context}) {
  let generation = 0, bound = null, chosen = null, detail = null, part = null;
  let reading = false, message = '', offsets = [];
  const node = name => $('settings-kb-revision-detail' + (name ? '-' + name : ''));
  function clearState() {
    generation++; bound = null; chosen = null; detail = null; part = null;
    reading = false; message = ''; offsets = [];
  }
  function eligible(ctx, id) {
    return !!ctx?.ready && ctx.get && uuid(ctx.item_id) && uuid(id) && ctx.revisionIds.includes(id);
  }
  function current(request, key, id) {
    const ctx = context();
    return request === generation && ctx.key === key && eligible(ctx, id);
  }
  function render() {
    const ctx = context();
    if (chosen && (ctx.key !== bound || !eligible(ctx, chosen))) clearState();
    const host = node('');
    if (host) host.hidden = !chosen;
    for (const name of ['summary','changes','reviews','content','range']) if (node(name)) node(name).textContent = '';
    if (node('status')) node('status').textContent = message;
    if (node('read')) node('read').disabled = reading || !detail || !ctx.content;
    if (node('prev')) node('prev').disabled = reading || !part || !offsets.length || !ctx.content;
    if (node('next')) node('next').disabled = reading || !part || part.eof || !ctx.content;
    if (node('reload')) node('reload').disabled = reading || !chosen;
    if (!detail) return;
    const r = detail.revision;
    if (node('summary')) node('summary').textContent = '版本 ' + r.seq + ' · ' + r.change_summary
      + ' · ' + r.actor + ' · ' + (formatLocalTime(r.created_at) ?? '不可得') + '。仅展示此修订保存的变更；缺失字段不代表当时为空。';
    const changes = node('changes');
    if (changes && detail.changes.state === 'inline') {
      const entries = Object.entries(detail.changes.value);
      if (!entries.length) changes.append(el(document, 'p', 'hint', '此记录未保存字段变更。'));
      for (const [field, value] of entries) {
        const card = el(document, 'div', 'card');
        card.append(el(document, 'strong', '', clipped(field, 256)));
        const pair = plain(value) && Object.hasOwn(value, 'before') && Object.hasOwn(value, 'after')
          && Object.keys(value).length === 2;
        for (const [label, saved] of pair ? [['变更前',value.before],['变更后',value.after]] : [['记录值',value]]) {
          card.append(el(document, 'p', 'hint', label), el(document, 'pre', 'settings-prompt-view',
            clipped(typeof saved === 'string' ? saved : JSON.stringify(saved, null, 2), 8000)));
        }
        changes.append(card);
      }
    } else if (changes) changes.append(el(document, 'p', 'hint', '变更内容较大，可在下方分片读取保存的原文。'));
    const reviews = node('reviews'), references = detail.reviews;
    if (reviews) {
      reviews.append(el(document, 'p', 'hint', '批准记录引用此版本：' + references.total + ' 条，显示 '
        + references.entries.length + ' 条。无变化的批准也会引用已有版本，不能据此认定它创建了本修订。'));
      for (const entry of references.entries) {
        const card = el(document, 'div', 'card');
        card.append(el(document, 'p', '', '提案 ' + entry.proposal_id + ' · 基于版本 '
          + (entry.base_revision ?? '未记录') + ' · 应用版本 ' + entry.applied_revision),
        el(document, 'p', 'hint', (entry.reviewed_by ?? '审核人未记录') + ' · ' + (formatLocalTime(entry.reviewed_at) ?? '审核时间未记录')),
        el(document, 'p', '', '理由：' + entry.reason_excerpt + (entry.reason_truncated ? '…（节选）' : '')));
        if (entry.review_note_excerpt !== null) card.append(el(document, 'p', '', '审核说明：'
          + entry.review_note_excerpt + (entry.review_note_truncated ? '…（节选）' : '')));
        reviews.append(card);
      }
    }
    if (node('range')) node('range').textContent = part
      ? '原文字节 ' + part.offset + '–' + part.next_offset + ' / ' + part.fingerprint.bytes
        + (part.eof ? '，已到末尾。' : '，仍有后续内容。')
      : '保存的原文共 ' + detail.changes.fingerprint.bytes + ' 字节。分片不会自动读取或拼接。';
    if (part && node('content')) node('content').textContent = part.text;
  }
  function clear() { clearState(); render(); }
  async function open(id) {
    const ctx = context();
    if (!eligible(ctx, id)) return false;
    clearState(); chosen = id; bound = ctx.key; reading = true; message = '正在读取保存的变更…';
    const request = generation, key = bound;
    const params = {scope:ctx.scope, item_id:ctx.item_id, revision_id:id};
    render();
    try {
      const result = await rpc.call(REVISION_GET, params);
      if (!current(request, key, id)) return false;
      if (!validDetail(result, params)) throw Error('变更详情响应与本次读取不一致');
      detail = result; message = '已读取保存的变更。'; return true;
    } catch (error) {
      if (current(request, key, id)) message = '读取失败：' + String(error?.message ?? error).slice(0, 300);
      return false;
    } finally {
      if (current(request, key, id)) reading = false;
      render();
    }
  }
  async function readPart(direction = 'first') {
    const ctx = context();
    if (reading || !detail || ctx.key !== bound || !eligible(ctx, chosen) || !ctx.content) return false;
    if (!['first','next','prev'].includes(direction) || (direction === 'next' && (!part || part.eof))
        || (direction === 'prev' && (!part || !offsets.length))) return false;
    const nextOffsets = direction === 'first' ? [] : direction === 'next' ? [...offsets, part.offset] : offsets.slice(0, -1);
    const offset = direction === 'first' ? 0 : direction === 'next' ? part.next_offset : offsets.at(-1);
    const params = {scope:ctx.scope,item_id:ctx.item_id,revision_id:chosen,
      fingerprint:detail.changes.fingerprint,offset,limit:PART_BYTES};
    const request = ++generation, key = bound, id = chosen;
    reading = true; part = null; offsets = []; message = '正在读取原文分片…'; render();
    try {
      const result = await rpc.call(REVISION_CONTENT, params);
      if (!current(request, key, id) || !context().content) return false;
      if (!validPart(result, params)) throw Error('原文分片的身份、指纹或字节范围不一致');
      part = result; offsets = nextOffsets; message = '已读取本片原文；分片可能跨越字段边界。'; return true;
    } catch (error) {
      if (current(request, key, id)) {
        // Pruned or changed records cannot keep stale detail displayed as current.
        if (['kb_revision_not_found','kb_revision_content_changed'].includes(error?.data?.code)) detail = null;
        message = '分片读取失败，请重新读取变更：' + String(error?.message ?? error).slice(0, 300);
      }
      return false;
    } finally {
      if (current(request, key, id)) reading = false;
      render();
    }
  }
  for (const [name, fn] of [['close',clear],['reload',() => open(chosen)],['read',() => readPart()],
    ['prev',() => readPart('prev')],['next',() => readPart('next')]]) {
    if (node(name)) node(name).onclick = fn;
  }
  return {open,readPart,clear,render};
}
