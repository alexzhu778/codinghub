#!/usr/bin/env node
// 081 S1：粘贴小件——仅空框/占位可贴，贴后复读全等；退出 0 ok / 2 用法 / 3 hold|ambiguous / 4 mismatch。
import { readFileSync } from 'node:fs';
import { ENGINES, actionPaste } from './lib.mjs';

const args = process.argv.slice(2);
let term = '';
let engine = '';
let text = null;
for (let i = 0; i < args.length; i += 1) {
  const a = args[i];
  if (a === '--term') term = String(args[++i] ?? '');
  else if (a === '--engine') engine = String(args[++i] ?? '');
  else if (a === '--text') text = String(args[++i] ?? '');
  else if (a === '--stdin') {
    try { text = readFileSync(0, 'utf8'); } catch { text = ''; }
  }
}

const usage = (msg) => {
  console.log(JSON.stringify({ ok: false, action: 'paste', reason: 'usage', detail: msg }));
  process.exit(2);
};

if (!term) usage('--term 必填');
if (!ENGINES.includes(engine)) usage(`--engine 必须是 ${ENGINES.join('|')}`);
if (text == null) usage('--text 或 --stdin 必填');

const r = await actionPaste({ term, engine, text });
console.log(JSON.stringify(r));
process.exit(r.ok ? 0 : (r.exitCode ?? 3));
