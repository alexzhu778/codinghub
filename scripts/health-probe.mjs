#!/usr/bin/env node
// 阶段 084 D3（I-158）：CodingHub 外部健康探测（systemd 用户定时器每次拉起 = 一次探测）
//
// 与 codinghub.service 完全解耦：GET /_portal/health → 连续失败 ≥ 5 判定卡死 →
// autoRestart（默认 true）时 systemctl --user restart codinghub.service，并记只追加日志。
// 状态 / 日志默认落在 ~/.local/state/codinghub/，配置默认 ~/.config/codinghub/health-probe.json。
// 所有路径、超时、阈值与 systemctl 均可经环境变量重定向（测试用临时目录，绝不触碰真实服务）。

import http from 'node:http';
import { spawnSync } from 'node:child_process';
import {
  appendFileSync,
  mkdirSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const DEFAULT_PORT = 7320;
const DEFAULT_TIMEOUT_MS = 5000;
const DEFAULT_FAILURE_THRESHOLD = 5;
const DEFAULT_LOG_MAX_BYTES = 1024 * 1024; // 1 MiB
const DEFAULT_RESTART_TIMEOUT_MS = 15_000;

function readPositiveInt(value, fallback) {
  const n = Number(value);
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : fallback;
}

function expandHome(p, home) {
  const s = String(p ?? '');
  if (s === '~') return home;
  if (s.startsWith('~/')) return join(home, s.slice(2));
  return s;
}

function sanitizeField(value, max = 240) {
  return String(value ?? '')
    .replace(/[\t\r\n]+/g, ' ')
    .replace(/\|/g, '｜')
    .trim()
    .slice(0, max);
}

function readJsonFile(path) {
  try {
    return JSON.parse(readFileSync(path, 'utf8'));
  } catch {
    return null;
  }
}

function readAutoRestart(configFile) {
  const cfg = readJsonFile(configFile);
  // 配置文件缺失 / 损坏 / 字段缺失一律按默认 true 处理。
  return typeof cfg?.autoRestart === 'boolean' ? cfg.autoRestart : true;
}

function readState(stateFile) {
  const raw = readJsonFile(stateFile);
  if (!raw || typeof raw !== 'object') {
    return { consecutiveFailures: 0, wasStuck: false };
  }
  return {
    consecutiveFailures: Number.isInteger(raw.consecutiveFailures) && raw.consecutiveFailures >= 0
      ? raw.consecutiveFailures
      : 0,
    wasStuck: raw.wasStuck === true,
    lastAt: typeof raw.lastAt === 'string' ? raw.lastAt : null,
    lastStatus: typeof raw.lastStatus === 'string' ? raw.lastStatus : null,
    lastLatencyMs: Number.isFinite(raw.lastLatencyMs) ? raw.lastLatencyMs : null,
    lastReason: typeof raw.lastReason === 'string' ? raw.lastReason : null,
    lastRestartAt: typeof raw.lastRestartAt === 'string' ? raw.lastRestartAt : null,
    lastRestartOk: typeof raw.lastRestartOk === 'boolean' ? raw.lastRestartOk : null,
  };
}

function atomicWriteJson(stateFile, obj) {
  mkdirSync(dirname(stateFile), { recursive: true });
  const tmp = `${stateFile}.${process.pid}.${Date.now()}.tmp`;
  try {
    writeFileSync(tmp, `${JSON.stringify(obj, null, 2)}\n`);
    renameSync(tmp, stateFile);
  } catch (err) {
    try { unlinkSync(tmp); } catch { /* 清理失败不阻塞 */ }
    throw err;
  }
}

function appendProbeLog(logFile, line, maxBytes) {
  mkdirSync(dirname(logFile), { recursive: true });
  try {
    if (statSync(logFile).size > maxBytes) {
      renameSync(logFile, `${logFile}.1`);
    }
  } catch (err) {
    if (err?.code !== 'ENOENT') throw err;
  }
  appendFileSync(logFile, `${line}\n`);
}

/** 单次 HTTP GET，超时/连接错误都归一为失败结果（不抛出）。 */
function probeHttp(url, timeoutMs) {
  const started = process.hrtime.bigint();
  return new Promise((resolveProbe) => {
    let settled = false;
    let req = null;
    const finish = (ok, reason, statusCode = null) => {
      if (settled) return;
      settled = true;
      const latencyMs = Math.max(0, Math.round(Number(process.hrtime.bigint() - started) / 1e6));
      resolveProbe({ ok, reason, statusCode, latencyMs });
    };

    try {
      req = http.request(url, { method: 'GET', headers: { Accept: 'application/json' } }, (res) => {
        const statusCode = Number(res.statusCode) || 0;
        res.resume();
        res.on('end', () => {
          if (statusCode >= 200 && statusCode < 300) finish(true, '-', statusCode);
          else finish(false, `http_status_${statusCode}`, statusCode);
        });
        res.on('error', (err) => finish(false, err?.code || err?.message || 'response_error', statusCode));
      });
    } catch (err) {
      finish(false, err?.code || err?.message || 'request_error');
      return;
    }

    req.setTimeout(timeoutMs, () => {
      finish(false, 'timeout');
      req.destroy();
    });
    req.on('error', (err) => finish(false, err?.code || err?.message || 'request_error'));
    req.end();
  });
}

function restartService(systemctlBin, spawnImpl, timeoutMs) {
  let res;
  try {
    res = spawnImpl(systemctlBin, ['--user', 'restart', 'codinghub.service'], {
      encoding: 'utf8',
      timeout: timeoutMs,
    });
  } catch (err) {
    return { ok: false, detail: sanitizeField(err?.message || err, 120) };
  }
  const ok = !res?.error && res?.status === 0;
  const detail = ok ? '' : sanitizeField(res?.stderr || res?.error?.message || `exit=${res?.status ?? '?'}`, 120);
  return { ok, detail };
}

/**
 * 执行一次探测并持久化状态 / 日志。
 * @param {object} [overrides] 测试注入：env / url / stateFile / logFile / configFile / timeoutMs /
 *   maxBytes / autoRestart / failureThreshold / systemctlBin / restartTimeoutMs / spawnSyncImpl。
 */
export async function runHealthProbe(overrides = {}) {
  const env = overrides.env ?? process.env;
  const home = env.HOME || homedir();
  const port = env.INITIALIZER_PORT || env.PORTAL_PORT || String(DEFAULT_PORT);
  const url = overrides.url
    || env.CODINGHUB_HEALTH_PROBE_URL
    || `http://127.0.0.1:${port}/_portal/health`;
  const timeoutMs = readPositiveInt(
    overrides.timeoutMs ?? env.CODINGHUB_HEALTH_PROBE_TIMEOUT_MS,
    DEFAULT_TIMEOUT_MS,
  );
  const stateFile = expandHome(
    overrides.stateFile
      ?? env.CODINGHUB_HEALTH_PROBE_STATE_FILE
      ?? join(home, '.local', 'state', 'codinghub', 'health-probe.json'),
    home,
  );
  const logFile = expandHome(
    overrides.logFile
      ?? env.CODINGHUB_HEALTH_PROBE_LOG_FILE
      ?? join(home, '.local', 'state', 'codinghub', 'health-probe.log'),
    home,
  );
  const configFile = expandHome(
    overrides.configFile
      ?? env.CODINGHUB_HEALTH_PROBE_CONFIG_FILE
      ?? join(home, '.config', 'codinghub', 'health-probe.json'),
    home,
  );
  const maxBytes = readPositiveInt(
    overrides.maxBytes ?? env.CODINGHUB_HEALTH_PROBE_LOG_MAX_BYTES,
    DEFAULT_LOG_MAX_BYTES,
  );
  const failureThreshold = readPositiveInt(overrides.failureThreshold, DEFAULT_FAILURE_THRESHOLD);
  const restartTimeoutMs = readPositiveInt(
    overrides.restartTimeoutMs ?? env.CODINGHUB_HEALTH_PROBE_RESTART_TIMEOUT_MS,
    DEFAULT_RESTART_TIMEOUT_MS,
  );
  const systemctlBin = overrides.systemctlBin
    ?? env.CODINGHUB_HEALTH_PROBE_SYSTEMCTL_BIN
    ?? 'systemctl';
  const spawnImpl = overrides.spawnSyncImpl ?? spawnSync;
  const autoRestart = typeof overrides.autoRestart === 'boolean'
    ? overrides.autoRestart
    : readAutoRestart(configFile);

  const state = readState(stateFile);
  const priorFailures = state.consecutiveFailures;
  const probe = await probeHttp(url, timeoutMs);
  const at = new Date().toISOString();
  const reason = probe.ok ? '-' : sanitizeField(probe.reason || 'unknown');
  let failures = priorFailures;
  let logFailures = priorFailures;
  let wasStuck = state.wasStuck;
  let stuck = false;
  let restart = 'none';
  let note = '';
  let lastRestartAt = state.lastRestartAt;
  let lastRestartOk = state.lastRestartOk;
  let recovered = false;

  if (probe.ok) {
    failures = 0;
    logFailures = 0;
    if (wasStuck) {
      recovered = true;
      wasStuck = false;
      note = '恢复（此前判定卡死，连续失败计数清零）';
    }
  } else {
    failures = priorFailures + 1;
    logFailures = failures;
    // 恰在首次跨过阈值时判定一次；autoRestart=false 保留计数，避免每 2 分钟重复记「卡死」。
    const crossesThreshold = failures >= failureThreshold && priorFailures < failureThreshold;
    if (crossesThreshold) {
      stuck = true;
      wasStuck = true;
      if (autoRestart) {
        const r = restartService(systemctlBin, spawnImpl, restartTimeoutMs);
        restart = r.ok ? 'ok' : 'fail';
        lastRestartAt = at;
        lastRestartOk = r.ok;
        note = r.ok
          ? `判定卡死（连续 ${failures} 次）→ 已自动重启`
          : `判定卡死（连续 ${failures} 次）→ 重启失败${r.detail ? `（${r.detail}）` : ''}`;
        failures = 0;
      } else {
        restart = 'skipped';
        note = `判定卡死（autoRestart=false，仅记录）`;
      }
    } else {
      note = `连续失败 ${failures} 次`;
    }
  }

  const stateObj = {
    consecutiveFailures: failures,
    wasStuck,
    lastAt: at,
    lastStatus: probe.ok ? 'ok' : 'fail',
    lastLatencyMs: probe.latencyMs,
    lastReason: probe.ok ? null : reason,
    lastRestartAt,
    lastRestartOk,
  };
  atomicWriteJson(stateFile, stateObj);

  const line = [
    at,
    probe.ok ? 'ok' : 'fail',
    `${probe.latencyMs}ms`,
    reason,
    `fails=${logFailures}`,
    `stuck=${stuck}`,
    `restart=${restart}`,
    note,
  ].join('\t');
  appendProbeLog(logFile, line, maxBytes);

  return {
    ok: probe.ok,
    latencyMs: probe.latencyMs,
    reason,
    statusCode: probe.statusCode,
    consecutiveFailures: failures,
    priorFailures,
    stuck,
    wasStuck,
    restart,
    recovered,
    note,
    line,
    url,
    stateFile,
    logFile,
  };
}

const invokedDirectly = (() => {
  if (!process.argv[1]) return false;
  try {
    return resolve(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch {
    return false;
  }
})();

if (invokedDirectly) {
  runHealthProbe()
    .then((result) => {
      process.stdout.write(`${result.line}\n`);
      // 探测失败不把 oneshot 标成 failed：失败计数 / 重启结果已写日志与状态，避免 systemd 噪音。
      process.exitCode = 0;
    })
    .catch((err) => {
      process.stderr.write(`health-probe error: ${err?.stack || err?.message || err}\n`);
      process.exitCode = 1;
    });
}

export default runHealthProbe;
