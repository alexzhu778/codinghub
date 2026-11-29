#!/usr/bin/env node
// roster 一览 —— 老 session-list.mjs 的轻量化身（CodingHub）
//
// 用法：node scripts/who.mjs [--json]
// 输出：当前模式 + 成员表（职位/引擎/hc终端/状态）。
// 活会话自动发现（claude socket 注册表 / codex agents 比对）待 E2 后补——先做纯 roster 视图。

import { parseRoster, findProjectRoot } from './roster.mjs';

const root = findProjectRoot();
if (!root) {
  console.error('未找到项目根（向上查找 ledger/roster.md 失败）');
  process.exit(3);
}
const roster = parseRoster(root);

if (process.argv.includes('--json')) {
  console.log(JSON.stringify(roster, null, 2));
  process.exit(0);
}

console.log(`mode: ${roster.mode ?? '？（roster.md 缺 mode 行）'}`);
console.log('职位\t引擎\thc终端\t原生会话id\t状态');
for (const m of roster.members) {
  console.log(`${m.role}\t${m.engine}\t${m.hcTerm || '—'}\t${m.nativeId || '—'}\t${m.status || '—'}`);
}
