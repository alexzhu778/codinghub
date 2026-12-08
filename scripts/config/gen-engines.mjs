#!/usr/bin/env node
// 引擎注册表生成器（阶段 088 · 轨道 2 · S15 / D1.4）
//
// 单一真身：`config/agents/*.toml` 的 `[engine]` 节 —— 每个有 `[engine]` 的文件按 `identity.registry_order`
// 排序后 1:1 搬进 `scripts/engines.json` 的 `engines.<id>`，键名与嵌套结构与 TOML 完全一致（JSON null
// 在 TOML 里一律省略）。脚本侧读者（`scripts/engines.mjs` 的 `loadEngines()` 等）零改动消费生成结果。
//
// 用法：
//   node scripts/config/gen-engines.mjs                  # 写入 scripts/engines.json
//   node scripts/config/gen-engines.mjs --check          # 只比对，不一致退 1（CI / 测试用）
//   node scripts/config/gen-engines.mjs --out <path>     # 写到别处（测试用）
//   node scripts/config/gen-engines.mjs --agents-dir <dir>   # 换 agents 目录（测试用）
//
// 退出码：0 = 成功 / 一致；1 = 解析失败、校验失败或 --check 不一致。

import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { parseToml } from './toml.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
// scripts/config/ → scripts/ → 仓库根
const REPO_ROOT = resolve(HERE, '..', '..');
const SAMPLE_NAME = '_sample.toml';

function usage() {
  return [
    '用法：node scripts/config/gen-engines.mjs [--check] [--out <path>] [--agents-dir <dir>]',
    '',
    '  （无参数）            由 config/agents/*.toml 生成 scripts/engines.json',
    '  --check               只比对，不一致退 1（不写文件）',
    '  --out <path>          输出路径（默认 <repo>/scripts/engines.json）',
    '  --agents-dir <dir>    agent 定义目录（默认 <repo>/config/agents）',
  ].join('\n');
}

function parseArgs(argv) {
  const opts = { check: false, out: null, agentsDir: null, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--check') opts.check = true;
    else if (a === '--out') {
      opts.out = argv[i + 1];
      i += 1;
      if (!opts.out) throw new Error('--out 缺少路径');
    } else if (a === '--agents-dir') {
      opts.agentsDir = argv[i + 1];
      i += 1;
      if (!opts.agentsDir) throw new Error('--agents-dir 缺少路径');
    } else if (a === '--help' || a === '-h') opts.help = true;
    else throw new Error(`未知选项 ${a}`);
  }
  return opts;
}

function fail(message) {
  process.stderr.write(`gen-engines: ${message}\n`);
  process.exit(1);
}

/** 键序无关的规范化（对象键排序、数组保序），用于 --check 的深度比对。 */
function normalize(value) {
  if (Array.isArray(value)) return value.map(normalize);
  if (value !== null && typeof value === 'object') {
    const out = {};
    for (const key of Object.keys(value).sort()) out[key] = normalize(value[key]);
    return out;
  }
  return value;
}

/** 递归收集差异路径（最多 max 条）：`engines.<id>.<key...>`。 */
function diffPaths(a, b, path = '', out = [], max = 12) {
  if (out.length >= max) return out;
  if (a === b) return out;
  const aArr = Array.isArray(a);
  const bArr = Array.isArray(b);
  if (aArr || bArr) {
    if (!aArr || !bArr) {
      out.push(`${path}（类型不同：${aArr ? '数组' : typeof a} vs ${bArr ? '数组' : typeof b}）`);
      return out;
    }
    if (a.length !== b.length) {
      out.push(`${path}（数组长度 ${a.length} vs ${b.length}）`);
      return out;
    }
    for (let i = 0; i < a.length && out.length < max; i += 1) diffPaths(a[i], b[i], `${path}[${i}]`, out, max);
    return out;
  }
  const aObj = a !== null && typeof a === 'object';
  const bObj = b !== null && typeof b === 'object';
  if (aObj || bObj) {
    if (!aObj || !bObj) {
      out.push(`${path}（类型不同：${aObj ? '表' : typeof a} vs ${bObj ? '表' : typeof b}）`);
      return out;
    }
    const keys = new Set([...Object.keys(a), ...Object.keys(b)]);
    for (const key of [...keys].sort()) {
      if (out.length >= max) break;
      const child = path ? `${path}.${key}` : key;
      // a = 由 TOML 生成的期望值，b = 现有 engines.json
      if (!(key in a)) out.push(`${child}（只有 engines.json 侧有）`);
      else if (!(key in b)) out.push(`${child}（只有 TOML 侧有）`);
      else diffPaths(a[key], b[key], child, out, max);
    }
    return out;
  }
  out.push(`${path}（${JSON.stringify(a)} vs ${JSON.stringify(b)}）`);
  return out;
}

function loadAgents(agentsDir) {
  if (!existsSync(agentsDir)) throw new Error(`agents 目录不存在：${agentsDir}`);
  const files = readdirSync(agentsDir)
    .filter((f) => f.endsWith('.toml') && f !== SAMPLE_NAME)
    .sort();
  if (files.length === 0) throw new Error(`agents 目录里没有 *.toml（除 ${SAMPLE_NAME}）：${agentsDir}`);

  const entries = [];
  const problems = [];
  const seenOrders = new Map();
  for (const file of files) {
    const path = join(agentsDir, file);
    const id = basename(file, '.toml');
    const doc = parseToml(readFileSync(path, 'utf8'), { file });
    if (doc.schema_version !== 1) {
      problems.push(`${file}: schema_version 必须为 1（实际 ${JSON.stringify(doc.schema_version)}）`);
    }
    const identity = doc.identity;
    if (!identity || typeof identity !== 'object' || Array.isArray(identity)) {
      problems.push(`${file}: 缺少 [identity] 节`);
      continue;
    }
    if (identity.id !== id) {
      problems.push(`${file}: [identity].id 必须等于文件名（${JSON.stringify(id)}），实际 ${JSON.stringify(identity.id)}`);
    }
    const hasEngine = Object.prototype.hasOwnProperty.call(doc, 'engine');
    const order = identity.registry_order;
    if (hasEngine) {
      if (!Number.isInteger(order) || order < 1) {
        problems.push(`${file}: 有 [engine] 就必须写正整数 [identity].registry_order（实际 ${JSON.stringify(order)}）`);
        continue;
      }
      if (seenOrders.has(order)) {
        problems.push(`${file}: registry_order ${order} 与 ${seenOrders.get(order)} 重复`);
        continue;
      }
      seenOrders.set(order, file);
      entries.push({ id, order, file, engine: doc.engine });
    } else if (order !== undefined) {
      problems.push(`${file}: 没有 [engine] 节却写了 registry_order（${JSON.stringify(order)}）`);
    }
  }
  if (problems.length > 0) {
    throw new Error(`agent 定义校验失败：\n  - ${problems.join('\n  - ')}`);
  }
  entries.sort((a, b) => a.order - b.order);
  const engines = {};
  for (const entry of entries) engines[entry.id] = entry.engine;
  return { fileCount: files.length, engineCount: entries.length, payload: { schemaVersion: 1, engines } };
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    process.stderr.write(`gen-engines: ${err.message}\n${usage()}\n`);
    process.exit(1);
  }
  if (opts.help) {
    process.stdout.write(`${usage()}\n`);
    return;
  }

  const agentsDir = opts.agentsDir ? resolve(opts.agentsDir) : join(REPO_ROOT, 'config', 'agents');
  const outPath = opts.out ? resolve(opts.out) : join(REPO_ROOT, 'scripts', 'engines.json');

  let loaded;
  try {
    loaded = loadAgents(agentsDir);
  } catch (err) {
    fail(err.message);
    return;
  }
  const { payload, engineCount } = loaded;
  const text = `${JSON.stringify(payload, null, 2)}\n`;

  if (!opts.check) {
    writeFileSync(outPath, text);
    process.stdout.write(`engines.json 写入：${outPath}（${engineCount} 家）\n`);
    return;
  }

  if (!existsSync(outPath)) fail(`--check 找不到现有文件：${outPath}`);
  let existing;
  try {
    existing = JSON.parse(readFileSync(outPath, 'utf8'));
  } catch (err) {
    fail(`--check 现有文件不是合法 JSON（${outPath}）：${err.message}`);
    return;
  }
  const sameDeep = JSON.stringify(normalize(existing)) === JSON.stringify(normalize(payload));
  const sameOrder = JSON.stringify(Object.keys(existing?.engines ?? {}))
    === JSON.stringify(Object.keys(payload.engines));
  if (sameDeep && sameOrder) {
    process.stdout.write('engines.json 与 TOML 一致\n');
    return;
  }
  const lines = [];
  if (!sameDeep) {
    const diffs = diffPaths(payload, existing, '', [], 12);
    lines.push('内容不一致：');
    for (const d of diffs) lines.push(`  - ${d}`);
  }
  if (!sameOrder) {
    lines.push(`引擎顺序不一致：TOML ${Object.keys(payload.engines).join(',')} / 现有 ${Object.keys(existing?.engines ?? {}).join(',')}`);
  }
  fail(`engines.json 与 TOML 不一致（${outPath}）\n${lines.join('\n')}`);
}

main();
