import test from 'node:test';
import assert from 'node:assert/strict';
import {stopBrowserGroup} from './permission.browser-process.mjs';

const pgid = 4201;
const absent = () => Object.assign(new Error('no such group'), {code:'ESRCH'});

function fixture(applySignal) {
  let time = 0, calls = 0;
  const signals = [];
  const deps = {
    kill(target, signal) {
      assert.equal(target, -pgid, 'only the group created by the test can be targeted');
      assert.ok(++calls < 100, 'group polling must be bounded');
      if(signal!==0) signals.push([signal, time]);
      applySignal(signal, time);
    },
    now: () => time,
    pause: async ms => {
      assert.ok(ms>0, 'group polling must yield');
      time += ms;
      assert.ok(time<=2500, 'cleanup must stay within the TERM and KILL grace periods');
    },
  };
  return {deps, signals, elapsed:() => time};
}

test('the launcher exiting on TERM does not spare its surviving group member', async () => {
  let launcher = true, member = true;
  const {deps, signals} = fixture(signal => {
    if(!launcher&&!member) throw absent();
    if(signal==='SIGTERM') launcher = false;
    if(signal==='SIGKILL') {
      assert.equal(launcher, false);
      assert.equal(member, true);
      member = false;
    }
  });
  await stopBrowserGroup(pgid, deps);
  assert.deepEqual(signals, [['SIGTERM', 0], ['SIGKILL', 2000]]);
  assert.equal(member, false);
});

test('a group that disappears during TERM grace is not sent KILL', async () => {
  const {deps, signals, elapsed} = fixture((_, time) => {if(time>=100) throw absent();});
  await stopBrowserGroup(pgid, deps);
  assert.deepEqual(signals, [['SIGTERM', 0]]);
  assert.ok(elapsed()>=100 && elapsed()<2000);
});

test('a group that is already absent does not require a grace period', async () => {
  const {deps, signals, elapsed} = fixture(() => {throw absent();});
  await stopBrowserGroup(pgid, deps);
  assert.deepEqual(signals, [['SIGTERM', 0]]);
  assert.equal(elapsed(), 0);
});

test('cleanup returns within its budget even if the group remains observable after KILL', async () => {
  const {deps, signals, elapsed} = fixture(() => {});
  await stopBrowserGroup(pgid, deps);
  assert.deepEqual(signals, [['SIGTERM', 0], ['SIGKILL', 2000]]);
  assert.ok(elapsed()<=2500);
});

test('invalid group IDs cannot send a process-wide signal', async () => {
  for(const id of [0, 1, -1]) {
    await assert.rejects(stopBrowserGroup(id, {kill:() => assert.fail('unexpected signal')}), RangeError);
  }
});
