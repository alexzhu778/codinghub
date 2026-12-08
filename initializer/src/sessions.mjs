// 会话发现 —— hc（herdr-core）为主 + 原生 id 反查（v3.9：异步并行 hc get，移除 v2 死代码）
//
// 084 S2（I-158 / D2）：本模块被 server.mjs 进程内导入，严禁任何同步外部命令；
// 全部 hc 调用一律经 hcRunAsync（带超时）异步执行，同步实现已彻底删除（单一 async 实现防漂移）。

import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { homedir } from 'node:os';
import { execFile } from 'node:child_process';
import { engineFromHcAgent, matchCustomShellEngine, lookupNativeIdByEngine } from '../../scripts/engines.mjs';

// G-010 纪律：spawn hc 一律净环境（本服务进程可能带脏 CLAUDE_CODE_*，不可透传）。
const CLEAN_ENV = {
  HOME: homedir(),
  PATH: '/usr/local/bin:/usr/bin:/bin',
  XDG_RUNTIME_DIR: `/run/user/${process.getuid()}`,
};

function hcBin() {
  if (process.env.HC_BIN) return process.env.HC_BIN;
  const cands = [
    ...(process.env.PATH || '').split(':').filter(Boolean).map((d) => join(d, 'hc')),
    join(homedir(), '.local/bin/hc'),
    join(homedir(), '.local/bin/herdr-core'),
  ];
  for (const c of cands) if (existsSync(c)) return c;
  return null;
}

export function hcRunAsync(args, timeoutMs = 15_000) {
  const bin = hcBin();
  if (!bin) return Promise.resolve({ error: '未找到 hc/herdr-core（设 HC_BIN 指定）' });
  return new Promise((resolve) => {
    execFile(bin, args, { env: CLEAN_ENV, encoding: 'utf8', timeout: timeoutMs, maxBuffer: 4 * 1024 * 1024 }, (err, stdout) => {
      if (err) {
        if (stdout && stdout.trim()) return resolve({ out: stdout.trim(), status: err.code ?? 1 });
        return resolve({ error: `hc ${args[0]} 失败: ${err.message}` });
      }
      resolve({ out: (stdout || '').trim(), status: 0 });
    });
  });
}

/** hc get 单终端（含 labels）；timeoutMs 仅测试注入用，生产沿用 15s。 */
export async function hcGetAsync(term, timeoutMs = 15_000) {
  const r = await hcRunAsync(['get', term], timeoutMs);
  if (r.error) return { error: r.error };
  try { return { labels: JSON.parse(r.out).labels ?? {} }; } catch { return { labels: {} }; }
}

async function mapWithConcurrency(items, limit, worker) {
  const results = new Array(items.length);
  let next = 0;
  const run = async () => {
    while (next < items.length) {
      const i = next++;
      results[i] = await worker(items[i], i);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, run));
  return results;
}

/**
 * 异步并行 hc 活终端清单（不阻塞 Node 事件循环，供 HTTP API / scaffold 消费）。
 * 超时参数仅供测试注入，生产默认沿用原值（ls 15s / 逐终端 get 5s）。
 */
export async function hcLsAsync({ timeoutMs = 15_000, getTimeoutMs = 5_000 } = {}) {
  const r = await hcRunAsync(['ls'], timeoutMs);
  if (r.error) return { terminals: [], error: r.error };
  let list;
  try {
    list = JSON.parse(r.out).terminals ?? [];
  } catch {
    return { terminals: [], error: `hc ls 输出非 JSON: ${r.out.slice(0, 80)}` };
  }
  const mapped = await mapWithConcurrency(list, 8, async (t) => {
    const hcTerm = t.name ?? t.address;
    let engine = engineFromHcAgent(t.agent);
    if (!engine && t.state === 'live' && hcTerm) {
      const g = await hcRunAsync(['get', t.address ?? hcTerm], getTimeoutMs);
      if (!g.error && g.out) {
        try {
          const j = JSON.parse(g.out);
          const argv = Array.isArray(j?.foreground?.argv) ? j.foreground.argv.join(' ') : String(j?.foreground?.argv ?? '');
          engine = matchCustomShellEngine(argv, j?.foreground?.name || '');
        } catch { /* 非法 JSON 忽略 */ }
      }
    }
    return {
      hcTerm,
      address: t.address ?? hcTerm,
      name: t.name ?? null,
      engine,
      cwd: t.cwd ?? '',
      state: t.state ?? '?',
    };
  });
  return { terminals: mapped.filter((t) => t.hcTerm && t.engine), error: null };
}

/** 绑定时反查原生会话 id（经由 engines.json 策略分发）；timeoutMs 仅测试注入用，生产沿用 15s。 */
export async function resolveNativeIdAsync(engine, hcTerm, cwd, timeoutMs = 15_000) {
  let pid = null;
  let termPid = null;
  let fgArgv = '';
  if (hcTerm) {
    const g = await hcRunAsync(['get', hcTerm], timeoutMs);
    if (!g.error && g.out) {
      try {
        const j = JSON.parse(g.out);
        pid = j?.foreground?.pid ?? null;
        termPid = j?.pid ?? null;
        fgArgv = Array.isArray(j?.foreground?.argv) ? j.foreground.argv.join(' ') : String(j?.foreground?.argv ?? '');
      } catch { /* 忽略 */ }
    }
  }
  return lookupNativeIdByEngine(engine, { hcTerm, cwd, pid, termPid, fgArgv });
}

// ---------- 兼容别名（单一 async 实现，零同步副本） ----------
export const hcGet = hcGetAsync;
export const hcLs = hcLsAsync;
export const resolveNativeId = resolveNativeIdAsync;
