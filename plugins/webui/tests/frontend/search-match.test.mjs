import assert from 'node:assert/strict';
import test from 'node:test';
import {
  normalizeSearchText,
  matchesWorkspace,
  matchesSession,
  matchesWorkspaceSession,
} from '../../static/search-match.mjs';

const wsAlpha = {
  id: '11111111-1111-4111-8111-111111111111',
  name: 'AlphaRepo',
  path: '/home/lanyan/gitcode/AlphaRepo',
};
const wsPA = {
  id: '22222222-2222-4222-8222-222222222222',
  name: 'ProgressiveAgent',
  path: '/home/lanyan/gitcode/ProgressiveAgent',
};
const wsAndren = {
  id: '3cb9ceff-7301-4594-8728-81c51c5f64d6',
  name: 'andren',
  path: '/home/lanyan/gitcode/andren',
};
const wsSsh = {
  id: '44444444-4444-4444-8444-444444444444',
  name: 'Backend (ops@prod-01)',
  path: 'ssh://ops@prod-01:22/srv/Backend',
  ssh: {host: 'prod-01', username: 'ops', connection_id: 'ops@prod-01:22', remote_root: '/srv/Backend'},
};

test('matchesWorkspace handles uppercase names, full-width IME, CamelCase initials, paths, and IDs without 1-char path/UUID noise', () => {
  assert.equal(normalizeSearchText('Ａｌｐｈａ'), 'alpha');
  for (const q of ['Alpha', 'alpha', 'ALPHA', 'Ａｌｐｈａ', 'AR', 'alrp', '/gitcode/alpha', '11111111']) {
    assert.equal(matchesWorkspace(wsAlpha, q), true, `expected AlphaRepo to match ${q}`);
  }
  assert.equal(matchesWorkspace(wsPA, 'PA'), true);
  assert.equal(matchesWorkspace(wsPA, 'ProAg'), true);
  assert.equal(matchesWorkspace(wsPA, 'P'), true);

  // Typing "M" or "B" must NOT falsely match andren via /ho[m]e/lanyan or UUID hex digits.
  assert.equal(matchesWorkspace(wsAndren, 'M'), false);
  assert.equal(matchesWorkspace(wsAndren, 'B'), false);
  assert.equal(matchesWorkspace(wsAndren, 'AR'), false);
  assert.equal(matchesWorkspace(wsSsh, 'B'), true);
  assert.equal(matchesWorkspace(wsSsh, 'prod-01'), true);
  assert.equal(matchesWorkspace(wsAndren, '3cb9ceff7301'), true);
  assert.equal(matchesWorkspace(wsAndren, '3CB9'), true);
});

test('matchesSession & matchesWorkspaceSession support fuzzy titles, Chinese subsequences, hyphen-tolerant UUIDs, and combined workspace+session tokens', () => {
  const sHttp = {
    id: '8475b0ce-ef1a-4460-9685-115dd4e45b6b',
    title: '评估http、websocket实现的可行性',
  };
  const sReview = {
    id: 'c0de1234-5678-4abc-9def-0123456789ab',
    title: 'andren 多智能体代码审核',
  };

  for (const q of ['http', 'HTTP', 'wbsk', '可行性', 'http 可行', '8475b0', '8475B0', '8475b0ceef1a', '4e45b6b']) {
    assert.equal(matchesSession(sHttp, q), true, `expected sHttp to match ${q}`);
    assert.equal(matchesWorkspaceSession(wsAndren, sHttp, q), true, `expected ws+sHttp to match ${q}`);
  }
  assert.equal(matchesSession(sReview, '多智审'), true);
  assert.equal(matchesSession(sReview, '代码审核'), true);
  assert.equal(matchesSession(sReview, 'c0de12345678'), true);

  // Combined workspace + session multi-token query matches only the targeted session.
  assert.equal(matchesWorkspaceSession(wsAndren, sHttp, 'andren http'), true);
  assert.equal(matchesWorkspaceSession(wsAndren, sReview, 'andren http'), false);
  assert.equal(matchesWorkspaceSession(wsAndren, sHttp, 'andren 8475'), true);
  assert.equal(matchesWorkspaceSession(wsAndren, sReview, 'andren 8475'), false);

  // Reject unrelated or long-range scattered characters.
  const longTitle = {id: '99999999-9999-4999-8999-999999999999', title: 'alpha ' + 'x'.repeat(60) + ' omega'};
  assert.equal(matchesSession(longTitle, 'ao'), false);
});
