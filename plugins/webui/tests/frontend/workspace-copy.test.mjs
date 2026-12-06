import test from 'node:test';
import assert from 'node:assert/strict';
import {MISSING_WORKSPACE_ID,UNKNOWN_WORKSPACE} from '../../static/workspace-copy.mjs';
import {RpcError,humanizeError} from '../../static/rpc.mjs';
import {createWorkbenchClient} from '../../static/workbench.mjs';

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
