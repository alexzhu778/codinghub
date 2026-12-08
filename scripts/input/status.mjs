#!/usr/bin/env node
// 081 S1：状态小件——只读 7501/终端在场，输出 JSON；退出 0 ok / 2 用法 / 3 hold。
import { ENGINES, actionStatus } from './lib.mjs';

function parseArgs(argv) {
  const out = { term: '', engine: '' };
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === '--term') out.term = String(argv[++i] ?? '');
    else if (argv[i] === '--engine') out.engine = String(argv[++i] ?? '');
  }
  return out;
}

const usage = (msg) => {
  console.log(JSON.stringify({ ok: false, action: 'status', reason: 'usage', detail: msg }));
  process.exit(2);
};

const args = parseArgs(process.argv.slice(2));
if (!args.term) usage('--term 必填');
if (!ENGINES.includes(args.engine)) usage(`--engine 必须是 ${ENGINES.join('|')}`);

const r = await actionStatus(args);
console.log(JSON.stringify(r));
process.exit(r.ok ? 0 : (r.exitCode ?? 3));
