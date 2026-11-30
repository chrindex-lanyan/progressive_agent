import test from 'node:test';
import assert from 'node:assert/strict';
import {describeSkillConfiguration} from '../../static/views/skills.mjs';

test('configuration diagnostics label the workspace and do not claim a live inventory', () => {
  const {scope, lines} = describeSkillConfiguration([], [], {workspaceId:'workspace-1', workspaceDir:'/srv/ws'});
  assert.match(scope, /当前工作区：workspace-1/);
  assert.match(scope, /设置公开的工作区目录：\/srv\/ws/);
  assert.match(scope, /不会扫描目录.*查询会话/);
  assert.match(lines[0], /~\/\.agents\/skills/);
  assert.match(lines[1], /项目来源 project.*未解析目录/);
  assert.match(lines[2], /附加来源：0 项；停用条目：0 项/);
  assert.match(describeSkillConfiguration([], []).scope, /未提供明确的工作区标识/);
});

test('configuration diagnostics detect only exact path duplicates and unconfigured aliases', () => {
  const {lines} = describeSkillConfiguration([
    {alias:'one', path:'/srv/skills'}, {alias:'two', path:'/srv/skills'},
    {alias:'one.v2', path:'/srv/symlink'},
  ], ['extra.missing:a', 'extra.missing:b', 'extra.one.v2:ok', 'user:ok', 'project:ok']);
  assert.ok(lines.some(line => /「two」与「one」填写了相同目录/.test(line)));
  assert.equal(lines.filter(line => line.includes('extra.missing')).length, 1);
  assert.equal(lines.some(line => line.includes('extra.one.v2')), false);
});
