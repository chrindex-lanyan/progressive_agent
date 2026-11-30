import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {submission} from '../../static/state.mjs';

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');
test('generic slash parser keeps /skill as session.command, not submit', () => {
  for (const text of ['/skill user:alpha', '/skill clear']) {
    assert.deepEqual(submission(text), {method:'session.command', params:{command:text}});
  }
  assert.deepEqual(submission('/stop'), {method:'session.command', params:{command:'/stop'}});
  assert.deepEqual(submission('/compact'), {method:'session.command', params:{command:'/compact'}});
  assert.deepEqual(submission('/unknown'), {method:'session.command', params:{command:'/unknown'}});
  assert.equal(submission('/skill user:alpha').method !== 'session.submit', true);
  assert.deepEqual(submission('hello /skill user:alpha'), {method:'session.submit', params:{text:'hello /skill user:alpha'}});
});
test('skills UI is wired into public settings only', () => {
  const index = read('../../static/index.html');
  const settings = index.match(/<details id="settings-skills-advanced"[^>]*>[\s\S]*?<\/details>/)?.[0];
  assert.ok(settings);
  for (const id of ['settings-skills-fields','settings-skills-extra-list','settings-add-skill-extra',
    'settings-skills-disabled','settings-skills-diagnostic-scope','settings-skills-diagnostics']) {
    assert.match(settings, new RegExp('id="' + id + '"'));
  }
  assert.doesNotMatch(index, /id="(?:skills-(?:panel|refresh|clear|snapshot[^\"]*)|composer-skill[^\"]*)"/);
  assert.doesNotMatch(read('../../static/app.mjs'), /createSkillsView|skills-panel|skills\.(?:render|clear)\(/);
  const assets = read('../../src/assets.rs');
  assert.match(assets, /path: "\/static\/views\/skills\.mjs"/);
  assert.match(assets, /include_str!\("\.\.\/static\/views\/skills\.mjs"\)/);
});
