#!/usr/bin/env node
// roster 一览 —— 老 session-list.mjs 的轻量化身（CodingHub）
//
// 用法：node scripts/who.mjs [--json] [--project-root <dir>]
// 输出：当前模式 + 成员表（职位/引擎/hc终端/状态）。
// 项目根只认显式/环境配置（T423）：--project-root / CODINGHUB_PROJECT_ROOT，或已注册的部署 scripts/。
// 活会话自动发现（claude socket 注册表 / codex agents 比对）待 E2 后补——先做纯 roster 视图。

import { parseRoster, findProjectRoot } from './roster.mjs';

let projectRoot = null;
let json = false;
const args = process.argv.slice(2);
for (let i = 0; i < args.length; i++) {
  if (args[i] === '--project-root') {
    if (i + 1 >= args.length) { console.error('--project-root 缺少路径'); process.exit(2); }
    projectRoot = args[++i];
  } else if (args[i] === '--json') {
    json = true;
  } else if (args[i].startsWith('-')) {
    console.error(`未知选项: ${args[i]}`);
    process.exit(2);
  } else {
    console.error(`未知参数: ${args[i]}`);
    process.exit(2);
  }
}

const root = findProjectRoot(projectRoot);
if (!root) {
  console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  process.exit(3);
}
const roster = parseRoster(root);

if (json) {
  console.log(JSON.stringify(roster, null, 2));
  process.exit(0);
}

console.log(`mode: ${roster.mode ?? '？（roster.md 缺 mode 行）'}`);
console.log('职位\t引擎\thc终端\t原生会话id\t状态');
for (const m of roster.members) {
  console.log(`${m.role}\t${m.engine}\t${m.hcTerm || '—'}\t${m.nativeId || '—'}\t${m.status || '—'}`);
}
