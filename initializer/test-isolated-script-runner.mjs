/**
 * C741 根治：所有测试执行 install.sh / uninstall.sh / start.sh 的统一隔离辅助函数。
 *
 * 强制约束：
 *  1. HOME、--prefix（及 CODINGHUB_PREFIX）、XDG_RUNTIME_DIR 必须全部位于临时目录，
 *     绝不能等于或位于真实用户家目录（os.userInfo().homedir / 初始 process.env.HOME）内；
 *     一旦发现 HOME 等于真实家目录或未隔离，立即抛错、绝不执行脚本。
 *  2. 默认设置 CODINGHUB_SKIP_SYSTEMD=1（防止 systemctl --user 触碰真实用户服务管理器）。
 *  3. install.sh / uninstall.sh 若未在 args 中显式传 --prefix=...，自动追加 --prefix=<isolatedPrefix>。
 *  4. 默认隔离 CODINGHUB_PROJECTS_FILE / MULTI_CLI_PROJECTS_FILE，避免写入真实 ~/.config/codinghub/projects.json。
 */

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';

function normalizeDir(p) {
  if (!p || typeof p !== 'string') return '';
  const resolved = path.resolve(p);
  try {
    return fs.realpathSync(resolved);
  } catch {
    return resolved;
  }
}

function collectRealHomes() {
  const homes = new Set();
  try {
    const infoHome = os.userInfo().homedir;
    if (infoHome) homes.add(normalizeDir(infoHome));
  } catch {
    // ignore
  }
  if (process.env.HOME) {
    homes.add(normalizeDir(process.env.HOME));
  }
  return [...homes].filter(Boolean);
}

const REAL_HOMES = collectRealHomes();

function isInsideOrEqual(candidate, forbidden) {
  if (!candidate || !forbidden) return false;
  return candidate === forbidden || candidate.startsWith(`${forbidden}${path.sep}`);
}

function isInsideTempRoot(candidate) {
  const roots = [normalizeDir(os.tmpdir()), normalizeDir('/tmp'), normalizeDir('/var/tmp')].filter(Boolean);
  return roots.some((root) => candidate !== root && candidate.startsWith(`${root}${path.sep}`));
}

function assertIsolatedPath(label, p) {
  if (!p || typeof p !== 'string' || !path.isAbsolute(p)) {
    throw new Error(`[test-isolated-script-runner] ${label} 必须是绝对路径的临时目录，实际：${String(p)}`);
  }
  const norm = normalizeDir(p);
  for (const rh of REAL_HOMES) {
    if (norm === rh) {
      throw new Error(`[test-isolated-script-runner] 拒绝执行：${label} (${norm}) 等于真实家目录 ${rh}`);
    }
    if (isInsideOrEqual(norm, rh) || isInsideOrEqual(rh, norm)) {
      throw new Error(`[test-isolated-script-runner] 拒绝执行：${label} (${norm}) 与真实家目录 ${rh} 重叠`);
    }
  }
  if (!isInsideTempRoot(norm)) {
    throw new Error(`[test-isolated-script-runner] 拒绝执行：${label} (${norm}) 不在临时目录（/tmp 或 /var/tmp）内`);
  }
  return norm;
}

function extractPrefixArg(args) {
  for (let i = 0; i < args.length; i += 1) {
    const a = String(args[i]);
    if (a.startsWith('--prefix=')) return a.slice('--prefix='.length);
    if (a === '--prefix' && i + 1 < args.length) return String(args[i + 1]);
  }
  return '';
}

function prepareIsolatedInvocation(scriptPath, args = [], opts = {}) {
  const baseName = path.basename(String(scriptPath || ''));
  if (!['install.sh', 'uninstall.sh', 'start.sh', 'install-autostart.sh'].includes(baseName)) {
    throw new Error(`[test-isolated-script-runner] 仅支持 install.sh / uninstall.sh / start.sh / install-autostart.sh，收到：${scriptPath}`);
  }

  const rawEnv = { ...process.env, ...(opts.env || {}) };
  const rawHome = opts.home || (opts.env && opts.env.HOME) || '';
  const isolatedHome = assertIsolatedPath('HOME', rawHome);
  fs.mkdirSync(isolatedHome, { recursive: true });

  const argPrefix = extractPrefixArg(args);
  const rawPrefix = opts.prefix || argPrefix || (opts.env && opts.env.CODINGHUB_PREFIX) || path.join(isolatedHome, '.local');
  const isolatedPrefix = assertIsolatedPath('prefix', rawPrefix);

  const rawXdg = opts.xdgRuntimeDir || (opts.env && opts.env.XDG_RUNTIME_DIR) || path.join(isolatedHome, '.xdg-runtime');
  if (String(rawXdg).startsWith('/run/user')) {
    throw new Error(`[test-isolated-script-runner] 拒绝执行：XDG_RUNTIME_DIR (${rawXdg}) 不得指向真实 /run/user`);
  }
  const isolatedXdg = assertIsolatedPath('XDG_RUNTIME_DIR', rawXdg);
  fs.mkdirSync(isolatedXdg, { recursive: true, mode: 0o700 });

  const finalArgs = [...args];
  if ((baseName === 'install.sh' || baseName === 'uninstall.sh') && !argPrefix) {
    finalArgs.unshift(`--prefix=${isolatedPrefix}`);
  }

  const projectsFile = (opts.env && opts.env.CODINGHUB_PROJECTS_FILE)
    ? assertIsolatedPath('CODINGHUB_PROJECTS_FILE', opts.env.CODINGHUB_PROJECTS_FILE)
    : path.join(isolatedHome, '.config', 'codinghub', 'projects.json');

  const finalEnv = {
    ...rawEnv,
    HOME: isolatedHome,
    CODINGHUB_PREFIX: isolatedPrefix,
    XDG_RUNTIME_DIR: isolatedXdg,
    CODINGHUB_SKIP_SYSTEMD: opts.allowSystemd === true
      ? String(rawEnv.CODINGHUB_SKIP_SYSTEMD ?? '0')
      : String((opts.env && opts.env.CODINGHUB_SKIP_SYSTEMD !== undefined) ? opts.env.CODINGHUB_SKIP_SYSTEMD : '1'),
    CODINGHUB_PROJECTS_FILE: projectsFile,
    MULTI_CLI_PROJECTS_FILE: projectsFile,
  };

  return {
    shell: opts.shell || 'bash',
    spawnArgs: [scriptPath, ...finalArgs],
    env: finalEnv,
  };
}

export function runIsolatedScriptSync(scriptPath, args = [], opts = {}) {
  const { shell, spawnArgs, env } = prepareIsolatedInvocation(scriptPath, args, opts);
  return spawnSync(shell, spawnArgs, {
    cwd: opts.cwd,
    encoding: opts.encoding ?? 'utf8',
    timeout: opts.timeout,
    maxBuffer: opts.maxBuffer,
    input: opts.input,
    env,
  });
}

export function runIsolatedScriptAsync(scriptPath, args = [], opts = {}) {
  const { shell, spawnArgs, env } = prepareIsolatedInvocation(scriptPath, args, opts);
  return new Promise((resolve, reject) => {
    const child = spawn(shell, spawnArgs, {
      cwd: opts.cwd,
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => { stdout += d.toString(); });
    child.stderr.on('data', (d) => { stderr += d.toString(); });
    child.on('error', reject);
    child.on('close', (code) => resolve({ status: code, stdout, stderr }));
  });
}
