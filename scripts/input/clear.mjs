#!/usr/bin/env node
// 081 S1：删除小件——按配置移末尾+清空并复读；退出 0 ok / 2 用法 / 3 hold|ambiguous / 4 clear_failed。
import { ENGINES, actionClear } from './lib.mjs';

function parseArgs(argv) {
  const out = { term: '', engine: '' };
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === '--term') out.term = String(argv[++i] ?? '');
    else if (argv[i] === '--engine') out.engine = String(argv[++i] ?? '');
  }
  return out;
}

const usage = (msg) => {
  console.log(JSON.stringify({ ok: false, action: 'clear', reason: 'usage', detail: msg }));
  process.exit(2);
};

const args = parseArgs(process.argv.slice(2));
if (!args.term) usage('--term 必填');
if (!ENGINES.includes(args.engine)) usage(`--engine 必须是 ${ENGINES.join('|')}`);

const r = await actionClear(args);
console.log(JSON.stringify(r));
process.exit(r.ok ? 0 : (r.exitCode ?? 3));
