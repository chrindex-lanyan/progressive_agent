// Pure case-insensitive, Unicode-normalized (NFKC) and fuzzy matcher shared by
// workspace search, session list filtering, and archived workspace filtering.

const WORD_SEP = /[\s/\\._:\-@()\[\]]/;
const PATH_MARKER = /^[\/~.:]/;

export function normalizeSearchText(value) {
  return String(value ?? '').normalize('NFKC').toLowerCase();
}

export function tokenizeQuery(rawQuery) {
  const normalized = normalizeSearchText(rawQuery).trim();
  return normalized ? normalized.split(/\s+/).filter(Boolean) : [];
}

function isWordBoundary(raw, index) {
  if (index <= 0) return true;
  const prev = raw[index - 1];
  const cur = raw[index];
  if (WORD_SEP.test(prev)) return true;
  // CamelCase boundary: lowercase/digit followed by uppercase letter (e.g. AlphaRepo, ProgressiveAgent).
  return /[a-z0-9]/.test(prev) && /[A-Z]/.test(cur);
}

function matchBoundarySubsequence(raw, lower, token) {
  if (token.length < 2 || token.length > lower.length || lower.length > 256) return false;
  const boundaries = [];
  for (let i = 0; i < raw.length; i++) {
    if (isWordBoundary(raw, i)) boundaries.push(i);
  }
  if (!boundaries.length) return false;
  const maxTotalSpan = Math.max(token.length * 16, 36);
  const seen = new Set();
  function step(ti, pos, firstPos) {
    if (ti === token.length) return true;
    const key = (ti * 512 + pos) * 512 + firstPos;
    if (seen.has(key)) return false;
    seen.add(key);
    const ch = token[ti];
    if (ti > 0 && pos < lower.length && pos - firstPos < maxTotalSpan && lower[pos] === ch) {
      if (step(ti + 1, pos + 1, firstPos)) return true;
    }
    for (let b = 0; b < boundaries.length; b++) {
      const bi = boundaries[b];
      if (bi < pos) continue;
      const anchor = ti === 0 ? bi : firstPos;
      if (bi - anchor >= maxTotalSpan) break;
      if (lower[bi] === ch && step(ti + 1, bi + 1, anchor)) return true;
    }
    return false;
  }
  return step(0, 0, 0);
}

const HAS_NON_ASCII = /[^\x00-\x7f]/;

function matchCompactSubsequence(lower, token) {
  const minLen = HAS_NON_ASCII.test(token) ? 2 : 3;
  if (token.length < minLen || token.length > lower.length || lower.length > 512) return 0;
  const maxSpan = Math.max(token.length * 3, token.length + 6);
  let bestSpan = Infinity;
  for (let start = 0; start < lower.length; start++) {
    if (lower[start] !== token[0]) continue;
    let ti = 1;
    let pos = start + 1;
    const limit = Math.min(lower.length, start + maxSpan);
    while (ti < token.length && pos < limit) {
      if (lower[pos] === token[ti]) ti++;
      pos++;
    }
    if (ti === token.length) {
      const span = pos - start;
      if (span < bestSpan) bestSpan = span;
    }
  }
  if (!Number.isFinite(bestSpan)) return 0;
  return Math.max(80, 160 - (bestSpan - token.length) * 5);
}

export function scoreTokenInText(rawText, token, {allowFuzzy = true, allowCompactId = false} = {}) {
  if (!token) return 1;
  if (typeof rawText !== 'string' || !rawText) return 0;
  const raw = rawText.normalize('NFKC');
  const lower = raw.toLowerCase();
  if (!lower) return 0;

  if (lower.startsWith(token)) return 400;

  let idx = lower.indexOf(token);
  while (idx >= 0) {
    if (isWordBoundary(raw, idx)) return 320;
    idx = lower.indexOf(token, idx + 1);
  }

  const subIdx = lower.indexOf(token);
  if (subIdx >= 0) return Math.max(200, 280 - subIdx);

  if (allowCompactId) {
    const compactToken = token.replace(/-/g, '');
    if (compactToken.length >= 2) {
      const compactLower = lower.replace(/-/g, '');
      if (compactLower.includes(compactToken)) return 260;
    }
  }

  if (allowFuzzy && token.length >= 2) {
    if (matchBoundarySubsequence(raw, lower, token)) return 180;
    const compactScore = matchCompactSubsequence(lower, token);
    if (compactScore > 0) return compactScore;
  }

  return 0;
}

function scoreIdToken(rawId, token) {
  if (typeof rawId !== 'string' || !rawId || !token) return 0;
  const compactToken = token.replace(/-/g, '');
  // Ignore 1-char hex tokens on UUIDs so typing "A" or "B" does not match ~87%
  // of unrelated UUIDs by chance.
  if (compactToken.length < 2) return 0;
  return scoreTokenInText(rawId, token, {allowFuzzy: false, allowCompactId: true});
}

function scorePathToken(rawPath, token) {
  if (typeof rawPath !== 'string' || !rawPath || !token) return 0;
  // Ignore 1-char non-path tokens so typing "M" or "A" does not match every
  // workspace under /home/lanyan/... when the user is filtering by name.
  if (token.length < 2 && !PATH_MARKER.test(token)) return 0;
  return scoreTokenInText(rawPath, token, {allowFuzzy: false, allowCompactId: false});
}

function workspaceTokenScore(row, token) {
  if (!row || !token) return 0;
  let best = scoreTokenInText(row.name, token, {allowFuzzy: true, allowCompactId: false});
  const pathScore = scorePathToken(row.path, token);
  if (pathScore > best) best = pathScore;
  const idScore = scoreIdToken(row.id, token);
  if (idScore > best) best = idScore;
  if (row.ssh && token.length >= 2) {
    for (const field of [row.ssh.host, row.ssh.username, row.ssh.connection_id, row.ssh.remote_root]) {
      const score = scoreTokenInText(field, token, {allowFuzzy: false, allowCompactId: false});
      if (score > best) best = score;
    }
  }
  return best;
}

function sessionTokenScore(session, token) {
  if (!session || !token) return 0;
  const titleScore = scoreTokenInText(session.title, token, {allowFuzzy: true, allowCompactId: false});
  const idScore = scoreIdToken(session.id, token);
  return Math.max(titleScore, idScore);
}

export function matchesWorkspace(row, rawQuery) {
  const tokens = tokenizeQuery(rawQuery);
  if (!tokens.length) return true;
  return tokens.every(token => workspaceTokenScore(row, token) > 0);
}

export function matchesSession(session, rawQuery) {
  const tokens = tokenizeQuery(rawQuery);
  if (!tokens.length) return true;
  return tokens.every(token => sessionTokenScore(session, token) > 0);
}

// Match a session inside a workspace. Supports pure session queries ("http",
// "多智审", "8475b0") as well as combined workspace + session queries
// ("andren http") where every token matches the workspace or the session and at
// least one token matches the session itself.
export function matchesWorkspaceSession(row, session, rawQuery) {
  const tokens = tokenizeQuery(rawQuery);
  if (!tokens.length) return true;
  let matchedSession = false;
  for (const token of tokens) {
    const sScore = sessionTokenScore(session, token);
    if (sScore > 0) {
      matchedSession = true;
      continue;
    }
    if (workspaceTokenScore(row, token) > 0) continue;
    return false;
  }
  return matchedSession;
}
