import test from 'node:test';
import assert from 'node:assert/strict';
import {formatLocalTime,formatRelativeTime} from '../../static/time.mjs';

const now=Date.parse('2026-12-17T12:00:00Z');
const ago=ms=>new Date(now-ms).toISOString();

test('relative activity labels stay compact and fall back to a local date',()=>{
  assert.equal(formatRelativeTime(ago(10_000),now),'刚刚');
  assert.equal(formatRelativeTime(ago(5*60_000),now),'5分钟');
  assert.equal(formatRelativeTime(ago(3*3_600_000),now),'3小时');
  assert.equal(formatRelativeTime(ago(3*86_400_000),now),'3天');
  assert.equal(formatRelativeTime('not-a-time',now),null);
  const old=ago(30*86_400_000);
  const localOld=formatLocalTime(old),localNow=formatLocalTime(new Date(now).toISOString());
  assert.equal(formatRelativeTime(old,now),localOld.slice(0,4)===localNow.slice(0,4)?localOld.slice(5,10):localOld.slice(0,10));
  assert.equal(formatRelativeTime(old,NaN),null);
});
