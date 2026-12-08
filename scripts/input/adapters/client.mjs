#!/usr/bin/env node
// 阶段 081 S4：原生通道客户端（可选，默认关闭）。
// 用法：node client.mjs --term <addr> --engine claude --action locate [--text <s>] [--stdin] [--expect-text <s>]
// 输出与 S2 小件一致的 JSON；退出码 0 ok / 2 用法 / 3 hold|不可用 / 4 失败。
// 只有 engines.json 的 input.adapter.enabled 为 true，或显式 CODINGHUB_INPUT_ADAPTER_ENABLE=1 才工作。

import { readFileSync } from 'node:fs';
import { getEngineSpec } from '../../engines.mjs';
import { ADAPTER_ACTIONS } from './core.mjs';
import {
  adapterDirFromEnv, callAdapter, newRequestId, readState,
} from './protocol.mjs';

const USAGE = 'node scripts/input/adapters/client.mjs --term <addr> --engine <id> --action <status|locate|copy|clear|paste|submit> [--text <s>|--stdin] [--expect-text <s>]';

function parseArgs(argv) {
  const out = { term: '', engine: '', action: '', text: null, expectText: null };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--term') out.term = String(argv[++i] ?? '');
    else if (a === '--engine') out.engine = String(argv[++i] ?? '');
    else if (a === '--action') out.action = String(argv[++i] ?? '');
    else if (a === '--text') out.text = String(argv[++i] ?? '');
    else if (a === '--expect-text') out.expectText = String(argv[++i] ?? '');
    else if (a === '--stdin') {
      try { out.text = readFileSync(0, 'utf8'); } catch { out.text = ''; }
    }
  }
  return out;
}

function emit(result) {
  console.log(JSON.stringify(result));
  process.exit(result.ok ? 0 : (result.exitCode ?? 3));
}

function fail(args, reason, exitCode, detail = undefined) {
  return {
    ok: false,
    action: args.action || 'unknown',
    engine: args.engine || '',
    term: args.term || '',
    reason,
    exitCode,
    ...(detail ? { detail } : {}),
  };
}

export async function runClient(argv = process.argv.slice(2), env = process.env) {
  const args = parseArgs(argv);
  if (!args.term || !args.engine || !args.action) return fail(args, 'usage', 2, USAGE);
  if (!ADAPTER_ACTIONS.includes(args.action)) return fail(args, 'usage', 2, USAGE);
  if ((args.action === 'paste' || args.action === 'submit') && !args.text) {
    return fail(args, 'empty_text', 2);
  }

  const spec = getEngineSpec(args.engine)?.input?.adapter;
  if (!spec || typeof spec !== 'object') return fail(args, 'adapter_disabled', 3);
  if (spec.enabled !== true && env.CODINGHUB_INPUT_ADAPTER_ENABLE !== '1') {
    return fail(args, 'adapter_disabled', 3);
  }

  const dirEnv = typeof spec.dirEnv === 'string' && spec.dirEnv ? spec.dirEnv : 'CODINGHUB_INPUT_ADAPTER_DIR';
  const resolved = adapterDirFromEnv(env, dirEnv);
  if (resolved.error) return fail(args, resolved.error, 3);

  const boundTerm = String(env.CODINGHUB_INPUT_ADAPTER_TERM ?? '').trim();
  if (boundTerm && boundTerm !== args.term) return fail(args, 'term_mismatch', 3);

  const state = readState(resolved.dir);
  if (!state.ok) return fail(args, state.error, 3);
  if (String(state.value.term ?? '') !== args.term) return fail(args, 'term_mismatch', 3);
  if (String(state.value.engine ?? '') !== args.engine) return fail(args, 'engine_mismatch', 3);

  const request = {
    id: newRequestId(),
    version: 1,
    term: args.term,
    engine: args.engine,
    action: args.action,
    ...(args.text != null ? { text: args.text } : {}),
    ...(args.expectText != null ? { expectText: args.expectText } : {}),
  };
  // submit 在适配器内部最多还要等 5s 的 turn 证据；客户端必须比它多等，否则会先超时撤回。
  const baseTimeout = Number(spec.timeoutMs) || 2_000;
  const timeoutMs = baseTimeout + (args.action === 'submit' ? 5_000 : 0);
  return callAdapter({
    dir: resolved.dir,
    request,
    timeoutMs,
    pollMs: Number(spec.pollMs) || 50,
  });
}

if (import.meta.url === `file://${process.argv[1]}`) {
  emit(await runClient());
}
