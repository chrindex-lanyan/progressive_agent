import {detectLanguage, highlightLines} from './code-highlight.mjs';

export const gitGroups = {unstaged:'未暂存', staged:'已暂存', untracked:'未跟踪', committed:''};
export const gitStatuses = {A:'新增', M:'修改', D:'删除', R:'重命名', T:'类型变更', U:'冲突', '?':'未跟踪'};

// Git supplies absolute line numbers. Tool edits usually only captured a
// fragment, so their counters start at one and are explicitly labelled.
export function parsePatch(patch) {
  const sections = [];
  let hunk, left, right;
  for (const line of patch.split('\n')) {
    const header = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(line);
    if (header) {
      left = Number(header[1]);
      right = Number(header[2]);
      hunk = {title: line, rows: []};
      sections.push(hunk);
    } else if (line.startsWith('diff --git ')) {
      hunk = null;
    } else if (hunk && /^[ +-]/.test(line)) {
      const op = line[0];
      hunk.rows.push({op, left: op === '+' ? null : left++, right: op === '-' ? null : right++, text: line.slice(1)+'\n'});
    } else if (hunk && line.startsWith('\\ ')) {
      const last = hunk.rows.at(-1);
      if (last) last.text = last.text.replace(/\n$/, '');
      hunk.rows.push({op: '!', text: '文件末尾无换行'});
    }
  }
  for (const section of sections) markLineEndings(section.rows);
  return sections;
}

// Only label mixed endings in a replacement. A normal CRLF file needs no badges.
function markLineEndings(rows) {
  for (let start = 0; start < rows.length;) {
    let end = start, crlf = false, lf = false;
    while (end < rows.length && (rows[end].op === '+' || rows[end].op === '-')) {
      const text = rows[end++].text;
      if (text.endsWith('\r\n')) crlf = true;
      else if (text.endsWith('\n')) lf = true;
    }
    do {
      const row = rows[start++];
      if (crlf && lf && row.text.endsWith('\n')) row.ending = row.text.endsWith('\r\n') ? 'CRLF' : 'LF';
      row.text = row.text.replace(/\r?\n$/, '');
    } while (start < end);
  }
}

function splitLines(text) {
  return text.match(/[^\n]*\n|[^\n]+$/g) ?? [];
}

// Strip common ends first. Use a bounded LCS for edits with several
// changes; a large replacement stays a delete/insert pair.
function editRows(part) {
  const before = splitLines(part.old ?? ''), after = splitLines(part.next);
  let lo = 0, a = before.length, b = after.length;
  while (lo < a && lo < b && before[lo] === after[lo]) lo++;
  while (a > lo && b > lo && before[a-1] === after[b-1]) { a--; b--; }
  const width = b-lo+1, size = (a-lo+1)*width;
  const dp = a > lo && b > lo && size <= 500000 ? new Uint32Array(size) : null;
  if (dp) {
    for (let i = a-1; i >= lo; i--) {
      for (let j = b-1; j >= lo; j--) {
        const k = (i-lo)*width+j-lo;
        dp[k] = before[i] === after[j] ? 1+dp[k+width+1] : Math.max(dp[k+width], dp[k+1]);
      }
    }
  }
  const rows = [];
  let i = Math.max(0, lo-3), j = i;
  const append = op => {
    const raw = op === '+' ? after[j] : before[i];
    rows.push({
      op,
      left: op === '+' ? null : (part.oldStart ?? 1)+i++,
      right: op === '-' ? null : (part.newStart ?? 1)+j++,
      text: raw,
    });
  };
  while (i < lo) append(' ');
  while (i < a || j < b) {
    const k = (i-lo)*width+j-lo;
    if (i < a && j < b && before[i] === after[j]) append(' ');
    else if (j >= b || (i < a && (!dp || dp[k+width] >= dp[k+1]))) append('-');
    else append('+');
  }
  while (i < Math.min(before.length, a+3)) append(' ');
  return rows;
}

export function editSections(file) {
  return file.parts.map(part => {
    const label = part.next === null ? '' : part.old === null ? '写入内容 · 缺少旧版本'
      : part.old === '' && file.status === 'A' ? '新增文件' : part.oldStart ? '修改' : '修改片段 · 相对行号';
    const ending = text => text.endsWith('\r\n') ? 'CRLF' : text.endsWith('\n') ? 'LF' : '无换行';
    const newline = part.old && part.next && ending(part.old) !== ending(part.next)
      ? '末尾 '+ending(part.old)+' → '+ending(part.next) : '';
    const title = [part.seq && '#'+part.seq, label, newline, part.note].filter(Boolean).join(' · ');
    if (part.next === null) return {title, rows: []};
    const rows = editRows(part);
    // Unknown prior content is a preview, not a count of added lines.
    if (part.old === null) for (const row of rows) row.op = ' ';
    markLineEndings(rows);
    return {title, rows};
  });
}

export function renderDiff(doc, path, sections, box) {
  const make = (tag, cls, text) => {
    const el = doc.createElement(tag);
    el.className = cls;
    if (text !== undefined) el.textContent = text;
    return el;
  };
  const language = detectLanguage(path).id;
  const targets = [];
  let added = 0, removed = 0;
  for (const {rows} of sections) for (const row of rows) {
    if (row.op === '+') added++;
    if (row.op === '-') removed++;
  }
  let section = 0, offset = 0;
  const more = make('button', 'change-more', '继续显示');
  more.type = 'button';
  function appendPage() {
    more.remove();
    const chunk = doc.createDocumentFragment();
    let budget = 600;
    while (section < sections.length && budget > 0) {
      const {title, rows} = sections[section];
      if (!offset) {
        const header = make('div', 'diff-hunk', title);
        targets.push(header);
        chunk.append(header);
        budget--;
      }
      const batch = rows.slice(offset, offset+Math.max(1, budget));
      const tokens = highlightLines(doc, batch.map(row => row.text).join('\n'), language).lines;
      batch.forEach((row, idx) => {
        const line = make('div', 'diff-line');
        line.dataset.op = row.op;
        const code = make('code', 'syntax-preview');
        code.append(...tokens[idx]);
        line.append(make('span','diff-lno',row.left ?? ''), make('span','diff-lno',row.right ?? ''),
          make('span','diff-op',row.op), code);
        if (row.ending) line.append(make('span','diff-ending',row.ending));
        chunk.append(line);
      });
      offset += batch.length;
      budget -= batch.length;
      if (offset === rows.length) { section++; offset = 0; }
    }
    if (section < sections.length) chunk.append(more);
    box.append(chunk);
  }
  more.onclick = appendPage;
  appendPage();
  let current = 0;
  function jump(direction) {
    current = (current+direction+sections.length)%sections.length;
    while (targets.length <= current) appendPage();
    const target = targets[current];
    box.scrollTop += target.getBoundingClientRect().top-box.getBoundingClientRect().top;
  }
  return {added, removed, jump};
}
