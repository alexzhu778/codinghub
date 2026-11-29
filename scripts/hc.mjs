// herdr-core (hc) 共用通道封装（CodingHub scripts/ 内建 G-010 净环境 + Codex 沙箱 socket 兜底）

import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import { join } from 'node:path';
import { homedir } from 'node:os';

export const CLEAN_ENV = {
  HOME: homedir(),
  PATH: '/usr/local/bin:/usr/bin:/bin',
  XDG_RUNTIME_DIR: `/run/user/${process.getuid()}`,
};

export const CORE_SOCK = process.env.HC_SOCKET || join(CLEAN_ENV.XDG_RUNTIME_DIR, 'herdr-core', 'default.sock');

export function resolveHcBin() {
  if (process.env.HC_BIN) return existsSync(process.env.HC_BIN) ? process.env.HC_BIN : null;
  const candidates = [
    ...(process.env.PATH || '').split(':').filter(Boolean).map((d) => join(d, 'hc')),
    join(homedir(), '.local/bin/hc'),
    join(homedir(), '.local/bin/herdr-core'),
  ];
  for (const c of candidates) if (existsSync(c)) return c;
  return null;
}

export const HC_BIN = resolveHcBin();

export function hc(args, timeoutMs = 20_000) {
  if (!HC_BIN) return { status: 127, out: '', err: '未找到 hc/herdr-core 可执行（设 HC_BIN 指定）', error: '未找到 hc/herdr-core' };
  const r = spawnSync(HC_BIN, args, { env: CLEAN_ENV, encoding: 'utf8', timeout: timeoutMs });
  if (r.error) return { status: r.status ?? 1, out: '', err: r.error.message, error: r.error.message };
  return { status: r.status, out: (r.stdout || '').trim(), err: (r.stderr || '').trim(), error: null };
}

export const isLockReadonly = (r) => /Read-only file system|cannot open core lock/i.test(`${r.err}\n${r.out}`);

/** 沙箱兜底（~/.local/state 只读导致 hc core.lock 失败时）：直连 default.sock 的 plain JSON-RPC 线协议。 */
export function hcRpc(calls, timeoutMs = 30_000) {
  return new Promise((resolve, reject) => {
    if (!existsSync(CORE_SOCK)) return reject(new Error(`hc socket 不存在: ${CORE_SOCK}`));
    const sock = createConnection(CORE_SOCK);
    let buf = '';
    let idx = 0;
    const results = [];
    const timer = setTimeout(() => { sock.destroy(); reject(new Error('hc socket RPC 超时')); }, timeoutMs);
    const sendNext = () => {
      if (idx === 0) {
        sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 0, method: 'hello', params: {} })}\n`);
        return;
      }
      const c = calls[idx - 1];
      sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: idx, method: c.method, params: c.params })}\n`);
    };
    sock.setEncoding('utf8');
    sock.on('connect', sendNext);
    sock.on('data', (chunk) => {
      buf += chunk;
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        let msg;
        try { msg = JSON.parse(line); } catch { continue; }
        if (msg.id === undefined) continue;
        if (msg.error) { clearTimeout(timer); sock.destroy(); return reject(new Error(msg.error.message || JSON.stringify(msg.error))); }
        if (msg.id > 0) results.push(msg.result);
        idx++;
        if (idx > calls.length) { clearTimeout(timer); sock.end(); return resolve(results); }
        sendNext();
      }
    });
    sock.on('error', (e) => { clearTimeout(timer); reject(e); });
  });
}

export const ANSI_RE = /\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\))/g;
export const stripAnsi = (s) => String(s || '').replace(ANSI_RE, '').replace(/\r/g, '');

export function parseHcTerminal(j) {
  return {
    address: j.address ?? null,
    name: j.name ?? null,
    state: j.state,
    pid: j.pid ?? null,
    argv: Array.isArray(j.argv) ? j.argv.join(' ') : String(j.argv ?? ''),
    fgPid: j.foreground?.pid ?? null,
    fgArgv: Array.isArray(j.foreground?.argv) ? j.foreground.argv.join(' ') : String(j.foreground?.argv ?? ''),
    status: j.status ?? null,
    statusMs: j.status_ms ?? null,
    labels: j.labels ?? {},
    cwd: j.cwd ?? null,
  };
}

const HC_GET_NOT_FOUND_RE = /no terminal|not[_\s-]?found|不存在|未找到终端/i;

export function hcGet(term) {
  const r = hc(['get', term]);
  if (r.error) return { error: r.error, raw: r };
  if (r.status !== 0 && HC_GET_NOT_FOUND_RE.test(`${r.err}\n${r.out}`)) {
    return { error: 'not_found', notFound: true, raw: r }; // I-085：终端被删/不存在 ≠ herdr-core 宕机
  }
  try {
    const j = JSON.parse(r.out);
    if (j.error) {
      const msg = j.error.message ?? 'not_found';
      return HC_GET_NOT_FOUND_RE.test(msg) ? { error: msg, notFound: true, raw: r } : { error: msg, raw: r };
    }
    return parseHcTerminal(j);
  } catch {
    return { error: `hc get 输出非 JSON: ${(r.err || r.out).slice(0, 80)}`, raw: r };
  }
}

/** I-085：实测 herdr-core 守护进程存活——仅当 hc ls --json 正常返回含 terminals 数组的对象才可达（其余一律 false）。 */
export function hcCoreReachable(timeoutMs = 10_000) {
  const r = hc(['ls', '--json'], timeoutMs);
  if (r.error || r.status !== 0) return false;
  try {
    const j = JSON.parse(r.out);
    return j !== null && typeof j === 'object' && Array.isArray(j.terminals);
  } catch {
    return false;
  }
}

/** 收集当前进程沿 /proc/<pid>/stat 向上追溯的所有祖先 PID（防 env -i 清空 HC_TERMINAL_ID 绕过身份判定）。 */
export function collectAncestorPids(startPid = process.pid, procRoot = '/proc') {
  const pids = new Set();
  let cur = Number(startPid);
  for (let hop = 0; hop < 40 && Number.isInteger(cur) && cur > 1; hop++) {
    if (pids.has(cur)) break;
    pids.add(cur);
    try {
      const stat = readFileSync(join(procRoot, String(cur), 'stat'), 'utf8');
      const rp = stat.lastIndexOf(')');
      if (rp < 0) break;
      const fields = stat.slice(rp + 2).trim().split(/\s+/);
      const ppid = Number(fields[1]);
      if (!Number.isInteger(ppid) || ppid <= 1 || ppid === cur) break;
      cur = ppid;
    } catch {
      break;
    }
  }
  return pids;
}

/**
 * 当 $HC_TERMINAL_ID 被 env -i 清空时，通过 /proc 祖先 PID 链与 hc ls 终端 pid/fgPid 比对反查所属终端与角色。
 * 返回 { role, hcTerm, inHc: true, via: 'proc' } 或 null。
 */
export async function resolveFromProcAncestry(roster, { procRoot = '/proc', startPid = process.pid } = {}) {
  const ancestors = collectAncestorPids(startPid, procRoot);
  if (ancestors.size === 0) return null;
  let rawTerms = [];
  const ls = hc(['ls'], 10_000);
  if (!ls.error && ls.status === 0) {
    try { rawTerms = JSON.parse(ls.out || '{}')?.terminals ?? []; } catch { /* ignore */ }
  } else if (isLockReadonly(ls) || !HC_BIN) {
    try {
      const [res] = await hcRpc([{ method: 'terminal.list', params: {} }], 10_000);
      rawTerms = res?.terminals ?? (Array.isArray(res) ? res : []);
    } catch { /* ignore */ }
  }
  for (const raw of rawTerms) {
    const t = parseHcTerminal(raw);
    const tPid = Number(t.pid);
    const fgPid = Number(t.fgPid);
    if ((Number.isInteger(tPid) && ancestors.has(tPid)) || (Number.isInteger(fgPid) && ancestors.has(fgPid))) {
      const hit = (roster?.members ?? []).find(
        (m) => m.hcTerm && (m.hcTerm === t.name || m.hcTerm === t.address)
      );
      if (hit) return { role: hit.role, hcTerm: hit.hcTerm, inHc: true, via: 'proc' };
      return { role: t.name || t.address || 'unknown_hc', hcTerm: t.name || t.address, inHc: true, via: 'proc', unmapped: true };
    }
  }
  return null;
}

const READONLY_HC_SUBCOMMANDS = new Set(['ls', 'get', 'read', 'who', 'version', '--version', '-V', '--help', '-h']);

// CLI 净环境只读代理（避免 agent 清空 PATH 调用 hc 因缺 ~/.local/bin 报 127；I-021；封死 hc.mjs send 旁路）
if (process.argv[1] && process.argv[1].endsWith('hc.mjs')) {
  const args = process.argv.slice(2);
  if (args.length === 0) {
    console.error('用法：node scripts/hc.mjs <ls|get|read> [参数...]');
    process.exit(2);
  }
  if (!READONLY_HC_SUBCOMMANDS.has(args[0])) {
    console.error(
      `✗ 权限拒绝：scripts/hc.mjs 仅供只读状态核查（允许: ls / get / read）；发信请走 node scripts/send.mjs --type ...，复活请走 node scripts/revive.mjs`
    );
    process.exit(2);
  }
  const r = hc(args, 60_000);
  if (r.out) process.stdout.write(`${r.out}\n`);
  if (r.err) process.stderr.write(`${r.err}\n`);
  process.exit(HC_BIN ? (r.status ?? 1) : 127);
}
