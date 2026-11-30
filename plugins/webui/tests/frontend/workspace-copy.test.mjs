import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {MISSING_WORKSPACE_ID,UNKNOWN_WORKSPACE,WORKSPACE_OPEN_FAILED} from '../../static/workspace-copy.mjs';
import {RpcError,humanizeError} from '../../static/rpc.mjs';
import {createWorkbenchClient} from '../../static/workbench.mjs';

const staticFile = name => readFileSync(new URL('../../static/' + name, import.meta.url), 'utf8');

test('workspace failure copy has one shared sentence per meaning', () => {
  for (const text of [MISSING_WORKSPACE_ID, UNKNOWN_WORKSPACE, WORKSPACE_OPEN_FAILED]) {
    assert.equal(typeof text, 'string');
    assert.ok(text.length > 0);
  }
  assert.notEqual(MISSING_WORKSPACE_ID, UNKNOWN_WORKSPACE);
  assert.notEqual(UNKNOWN_WORKSPACE, WORKSPACE_OPEN_FAILED);
  assert.ok(WORKSPACE_OPEN_FAILED.endsWith('：'), 'callers append the sanitized cause');
});

test('Core workspace-not-found codes and messages map to the shared sentence', () => {
  assert.equal(humanizeError({code: -32004, message: 'workspace not found'}), UNKNOWN_WORKSPACE);
  assert.equal(humanizeError(new RpcError('workspace not found', 0, -32004)), UNKNOWN_WORKSPACE);
  assert.equal(humanizeError({data: {code: 'workspace_not_found'}, message: 'unexpected'}), UNKNOWN_WORKSPACE);
});

test('the workbench client rejects a malformed workspace id with the shared sentence', async () => {
  let reached = false;
  const client = createWorkbenchClient({host: async () => { reached = true; return {}; }});
  await assert.rejects(client.open('not-a-workspace-id'), error => error.message === MISSING_WORKSPACE_ID);
  assert.equal(reached, false, 'the host is not called for an invalid link');
});

test('every entry point imports the shared copy instead of repeating the old wording', () => {
  const app = staticFile('app.mjs');
  const workbench = staticFile('workbench.mjs');
  const rpc = staticFile('rpc.mjs');
  assert.match(app, /from '\.\/workspace-copy\.mjs'/);
  assert.match(workbench, /from '\.\/workspace-copy\.mjs'/);
  assert.match(rpc, /from '\.\/workspace-copy\.mjs'/);
  for (const name of ['MISSING_WORKSPACE_ID', 'WORKSPACE_OPEN_FAILED']) assert.match(app, new RegExp(name));
  for (const name of ['MISSING_WORKSPACE_ID', 'WORKSPACE_OPEN_FAILED']) assert.match(workbench, new RegExp(name));
  assert.match(rpc, /UNKNOWN_WORKSPACE/);

  const joined = app + workbench + rpc;
  for (const legacy of [
    '工作台链接必须包含工作区 ID；请从左栏打开工作区。',
    '工作台会话链接必须包含所属工作区 ID。',
    '无法打开指定工作区或会话：',
    '无法打开工作区：',
    '当前工作区不存在或已被移除；请从左栏重新打开工作区。',
    '链接没有有效的工作区身份。',
  ]) {
    assert.equal(joined.includes(legacy), false, 'duplicated wording: ' + legacy);
  }
});
