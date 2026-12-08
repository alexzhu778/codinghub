#!/usr/bin/env node
// ledger 读取器 —— 老 record-read.mjs 的现代化身（CodingHub）
//
// 用法：node scripts/read.mjs <类别> [编号选择器] [--latest N] [--project-root <dir>]
//   类别白名单：tasks log decisions gotchas issues params experiments research roster
//   选择器示例：T005 / D-002 / I-001 / G-001（表格台账=打印命中行；## 节台账=打印整节）
//   --latest N：表格台账取最近 N 行（如 log --latest 3）
// 原则：agent 只给业务参数（类别+编号），定位/截取全部自动化——不手 grep。
// 退出码：0=命中 ｜ 2=用法错误 ｜ 3=类别不在白名单 ｜ 4=选择器无命中

import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { findProjectRoot } from './roster.mjs';
import { assertNotInSubcli } from './identity.mjs';

assertNotInSubcli('read.mjs');

const FILES = {
  tasks: 'ledger/tasks.md',
  log: 'ledger/log.md',
  decisions: 'ledger/decisions.md',
  gotchas: 'ledger/gotchas.md',
  issues: 'ledger/issues.md',
  params: 'ledger/params.md',
  experiments: 'ledger/experiments.md',
  research: 'ledger/research.md',
  roster: 'ledger/roster.md',
};

const rawArgs = process.argv.slice(2);
let projectRoot = null;
const args = [];
for (let i = 0; i < rawArgs.length; i++) {
  if (rawArgs[i] === '--project-root') {
    if (i + 1 >= rawArgs.length) { console.error('--project-root 缺少路径'); process.exit(2); }
    projectRoot = rawArgs[++i];
    continue;
  }
  args.push(rawArgs[i]);
}
let latest = 0;
{
  const i = args.indexOf('--latest');
  if (i !== -1) {
    latest = parseInt(args[i + 1], 10) || 0;
    args.splice(i, 2);
  }
}
const [category, selectorRaw] = args;
const selector = selectorRaw?.toUpperCase();

if (!category || !FILES[category] || (latest && selector)) {
  console.error('用法: read.mjs <tasks|log|decisions|gotchas|issues|params|experiments|research|roster> [T005/D-002/…] [--latest N] [--project-root <dir>]');
  process.exit(2);
}

const root = findProjectRoot(projectRoot);
if (!root) {
  console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  process.exit(3);
}
const lines = readFileSync(join(root, FILES[category]), 'utf8').split('\n');

if (latest > 0) {
  // 表格台账：表头 + 最近 N 行数据（| 开头且非表头/分隔线）
  const rows = lines.filter((l) => /^\|/.test(l) && !/^\|[\s:-]*\|/.test(l) && !/^\| *(编号|文件|职位|类别|找它)/.test(l));
  const header = lines.filter((l) => /^\|/.test(l)).slice(0, 2);
  console.log([...header, ...rows.slice(-latest)].join('\n'));
  process.exit(0);
}

if (!selector) {
  console.log(lines.join('\n')); // 无选择器=整文件（小台账本来就该整读）
  process.exit(0);
}

// ## 节台账（decisions/gotchas/research/experiments）：打印整节
const headIdx = lines.findIndex((l) => /^##\s/.test(l) && l.toUpperCase().includes(selector));
if (headIdx !== -1) {
  let end = lines.length;
  for (let i = headIdx + 1; i < lines.length; i++) {
    if (/^##\s/.test(lines[i])) { end = i; break; }
  }
  console.log(lines.slice(headIdx, end).join('\n'));
  process.exit(0);
}

// 表格台账：打印命中行
const hits = lines.filter((l) => l.startsWith(`| ${selector}`) || l.includes(` ${selector} `));
if (hits.length === 0) {
  console.error(`无命中：${category} 里找不到 "${selectorRaw}"`);
  process.exit(4);
}
console.log(hits.join('\n'));
process.exit(0);
