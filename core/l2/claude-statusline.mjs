#!/usr/bin/env node
/**
 * Claude Code statusLine 宿主/账户目录安装器（阶段 134 S3 · I-276）。
 *
 * 动作：
 *   - install   备份 settings.json 后挂载 claude-statusline-hook.sh（已有原命令则 --chain 包装，
 *               已是本钩子则幂等跳过；兼容 Ovis statusline-tee.sh）。
 *   - status    只读检查当前安装态、链式下游命令、备份与读数文件存在情况。
 *   - uninstall 还原备份时的原命令（未改其他字段时逐字节还原原 settings.json），绝不删除
 *               codinghub-rate-limits.json 或 ~/.herdr/statusline-last.json 读数文件。
 *
 * 所有路径严格跟随 --home / --config-dir / --hook 与 env（HOME / CLAUDE_CONFIG_DIR /
 * AGENT_PANEL_CLAUDE_STATUSLINE_HOOK），施工与测试只在临时目录执行，绝不触碰真实 ~/.claude。
 */
import { randomBytes } from 'node:crypto';
import { chmodSync, existsSync, mkdirSync, readFileSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const HOOK_BASENAME = 'claude-statusline-hook.sh';
const BACKUP_NAME = 'settings.json.codinghub-statusline-bak';
const META_NAME = 'settings.json.codinghub-statusline-meta.json';
const RATE_LIMITS_NAME = 'codinghub-rate-limits.json';

export function shellQuoteHookPath(value) {
  const s = String(value ?? '');
  if (s && /^[A-Za-z0-9_@%+=:,./-]+$/.test(s)) return s;
  return `'${s.replace(/'/g, "'\\''")}'`;
}

function unquoteSingleToken(cmd) {
  const trimmed = String(cmd ?? '').trim();
  if (!trimmed) return null;
  if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
    const inner = trimmed.slice(1, -1);
    if (!inner.includes("'")) return inner;
    const unescaped = inner.replace(/'\\''/g, "'");
    return unescaped;
  }
  if (trimmed.startsWith('"') && trimmed.endsWith('"') && trimmed.length >= 2) {
    const inner = trimmed.slice(1, -1);
    if (!/[\\$`"]/.test(inner)) return inner;
    return null;
  }
  if (/[\s;|&$`'"<>(){}]/.test(trimmed)) return null;
  return trimmed;
}

function extractChainedCommand(cmd) {
  const s = String(cmd ?? '');
  const idx = s.indexOf(' --chain ');
  if (idx === -1) return null;
  const tail = s.slice(idx + ' --chain '.length).trim();
  return tail || null;
}

function atomicWriteFile(filePath, content, mode = 0o600) {
  const dir = dirname(filePath);
  mkdirSync(dir, { recursive: true });
  const tmp = join(dir, `.tmp-cl-sl-${process.pid}-${randomBytes(6).toString('hex')}`);
  try {
    writeFileSync(tmp, content, { mode });
    renameSync(tmp, filePath);
  } catch (err) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw err;
  }
  try { chmodSync(filePath, mode); } catch { /* ignore */ }
}

function defaultHookPath(home, env = process.env) {
  const fromEnv = String(env.AGENT_PANEL_CLAUDE_STATUSLINE_HOOK ?? '').trim();
  if (fromEnv) return resolve(fromEnv);
  const installed = join(home, '.local', 'share', 'codinghub', 'scripts', HOOK_BASENAME);
  if (existsSync(installed)) return installed;
  const repoLocal = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', 'scripts', HOOK_BASENAME);
  if (existsSync(repoLocal)) return repoLocal;
  return installed;
}

export function resolveClaudeStatuslinePaths({ home = null, configDir = null, hook = null, env = process.env } = {}) {
  const resolvedHome = resolve(home || env.HOME || homedir());
  const resolvedConfigDir = resolve(
    configDir || (String(env.CLAUDE_CONFIG_DIR ?? '').trim() || join(resolvedHome, '.claude')),
  );
  const resolvedHook = resolve(hook || defaultHookPath(resolvedHome, env));
  return {
    home: resolvedHome,
    configDir: resolvedConfigDir,
    hookPath: resolvedHook,
    settingsPath: join(resolvedConfigDir, 'settings.json'),
    backupPath: join(resolvedConfigDir, BACKUP_NAME),
    metaPath: join(resolvedConfigDir, META_NAME),
    rateLimitsPath: join(resolvedConfigDir, RATE_LIMITS_NAME),
  };
}

function readJsonSafe(filePath) {
  if (!existsSync(filePath)) return { exists: false, raw: null, parsed: null, parseError: null };
  const raw = readFileSync(filePath);
  try {
    const parsed = JSON.parse(raw.toString('utf8'));
    return { exists: true, raw, parsed, parseError: null };
  } catch (err) {
    return { exists: true, raw, parsed: null, parseError: err };
  }
}

export function getClaudeStatuslineStatus(opts = {}) {
  const paths = resolveClaudeStatuslinePaths(opts);
  const settings = readJsonSafe(paths.settingsPath);
  const command = settings.parsed && typeof settings.parsed === 'object'
    ? (typeof settings.parsed?.statusLine?.command === 'string' ? settings.parsed.statusLine.command : null)
    : null;
  const installed = Boolean(command && command.includes(HOOK_BASENAME));
  const chainedCommand = installed ? extractChainedCommand(command) : null;
  const backupExists = existsSync(paths.backupPath) || existsSync(paths.metaPath);
  const rateLimitsExists = existsSync(paths.rateLimitsPath);
  return {
    ok: true,
    installed,
    command,
    chainedCommand,
    hookPath: paths.hookPath,
    hookExists: existsSync(paths.hookPath),
    configDir: paths.configDir,
    settingsPath: paths.settingsPath,
    settingsExists: settings.exists,
    backupExists,
    rateLimitsPath: paths.rateLimitsPath,
    rateLimitsExists,
  };
}

export function installClaudeStatusline(opts = {}) {
  const paths = resolveClaudeStatuslinePaths(opts);
  if (!existsSync(paths.hookPath)) {
    throw new Error(`statusLine hook script not found: ${paths.hookPath}`);
  }

  const settings = readJsonSafe(paths.settingsPath);
  if (settings.exists && settings.parseError) {
    throw new Error(`invalid JSON in ${paths.settingsPath}: ${settings.parseError.message}`);
  }
  if (settings.exists && (typeof settings.parsed !== 'object' || settings.parsed === null || Array.isArray(settings.parsed))) {
    throw new Error(`settings.json root must be a JSON object: ${paths.settingsPath}`);
  }

  const obj = settings.exists ? { ...settings.parsed } : {};
  const existingStatusLine = obj.statusLine ?? null;
  const existingCmd = typeof existingStatusLine?.command === 'string' ? existingStatusLine.command.trim() : '';

  if (existingCmd && existingCmd.includes(HOOK_BASENAME)) {
    return {
      ...getClaudeStatuslineStatus(opts),
      action: 'install',
      changed: false,
      alreadyInstalled: true,
    };
  }

  mkdirSync(paths.configDir, { recursive: true });
  let originalMode = 0o600;
  if (settings.exists) {
    try { originalMode = statSync(paths.settingsPath).mode & 0o777; } catch { originalMode = 0o600; }
    if (!existsSync(paths.metaPath)) {
      atomicWriteFile(paths.backupPath, settings.raw, 0o600);
      atomicWriteFile(
        paths.metaPath,
        `${JSON.stringify({
          version: 1,
          hadFile: true,
          originalStatusLine: existingStatusLine,
          originalCommand: existingCmd || null,
          hookPath: paths.hookPath,
          installedAt: new Date().toISOString(),
        }, null, 2)}\n`,
        0o600,
      );
    }
  } else if (!existsSync(paths.metaPath)) {
    atomicWriteFile(
      paths.metaPath,
      `${JSON.stringify({
        version: 1,
        hadFile: false,
        originalStatusLine: null,
        originalCommand: null,
        hookPath: paths.hookPath,
        installedAt: new Date().toISOString(),
      }, null, 2)}\n`,
      0o600,
    );
  }

  const quotedHook = shellQuoteHookPath(paths.hookPath);
  let newCommand = quotedHook;
  if (existingCmd) {
    const singlePath = unquoteSingleToken(existingCmd);
    if (singlePath) {
      newCommand = `${quotedHook} --chain ${shellQuoteHookPath(singlePath)}`;
    } else {
      throw new Error(`refusing to wrap complex shell statusLine.command: ${existingCmd}`);
    }
  }

  obj.statusLine = { type: 'command', command: newCommand };
  atomicWriteFile(paths.settingsPath, `${JSON.stringify(obj, null, 2)}\n`, originalMode || 0o600);

  return {
    ...getClaudeStatuslineStatus(opts),
    action: 'install',
    changed: true,
    alreadyInstalled: false,
  };
}

function stableJson(value) {
  if (Array.isArray(value)) return `[${value.map(stableJson).join(',')}]`;
  if (value && typeof value === 'object') {
    const keys = Object.keys(value).sort();
    return `{${keys.map((k) => `${JSON.stringify(k)}:${stableJson(value[k])}`).join(',')}}`;
  }
  return JSON.stringify(value);
}

export function uninstallClaudeStatusline(opts = {}) {
  const paths = resolveClaudeStatuslinePaths(opts);
  const metaRead = readJsonSafe(paths.metaPath);
  const meta = metaRead.parsed && typeof metaRead.parsed === 'object' ? metaRead.parsed : null;
  const settings = readJsonSafe(paths.settingsPath);

  let restored = false;
  let removedSettings = false;
  let byteExactRestore = false;

  if (meta) {
    if (meta.hadFile === false) {
      // File was created by install: delete if user added no other keys, else only delete statusLine.
      if (settings.exists && settings.parsed && typeof settings.parsed === 'object' && !Array.isArray(settings.parsed)) {
        const otherKeys = Object.keys(settings.parsed).filter((k) => k !== 'statusLine');
        if (otherKeys.length === 0) {
          unlinkSync(paths.settingsPath);
          removedSettings = true;
          restored = true;
        } else {
          const next = { ...settings.parsed };
          delete next.statusLine;
          atomicWriteFile(paths.settingsPath, `${JSON.stringify(next, null, 2)}\n`, 0o600);
          restored = true;
        }
      }
    } else if (existsSync(paths.backupPath)) {
      const backupRaw = readFileSync(paths.backupPath);
      let backupParsed = null;
      try { backupParsed = JSON.parse(backupRaw.toString('utf8')); } catch { backupParsed = null; }
      let originalMode = 0o600;
      if (settings.exists) {
        try { originalMode = statSync(paths.settingsPath).mode & 0o777; } catch { originalMode = 0o600; }
      }
      let canExactRestore = false;
      if (backupParsed && settings.parsed && typeof settings.parsed === 'object' && !Array.isArray(settings.parsed)) {
        const curWithout = { ...settings.parsed };
        const bakWithout = { ...backupParsed };
        delete curWithout.statusLine;
        delete bakWithout.statusLine;
        canExactRestore = stableJson(curWithout) === stableJson(bakWithout);
      } else if (!settings.exists) {
        canExactRestore = true;
      }

      if (canExactRestore) {
        atomicWriteFile(paths.settingsPath, backupRaw, originalMode || 0o600);
        byteExactRestore = true;
        restored = true;
      } else if (settings.parsed && typeof settings.parsed === 'object' && !Array.isArray(settings.parsed)) {
        const next = { ...settings.parsed };
        if (meta.originalStatusLine !== null && meta.originalStatusLine !== undefined) {
          next.statusLine = meta.originalStatusLine;
        } else {
          delete next.statusLine;
        }
        atomicWriteFile(paths.settingsPath, `${JSON.stringify(next, null, 2)}\n`, originalMode || 0o600);
        restored = true;
      }
    }
    try { if (existsSync(paths.backupPath)) unlinkSync(paths.backupPath); } catch { /* ignore */ }
    try { if (existsSync(paths.metaPath)) unlinkSync(paths.metaPath); } catch { /* ignore */ }
  } else if (settings.exists && settings.parsed && typeof settings.parsed === 'object' && !Array.isArray(settings.parsed)) {
    // No backup meta, best-effort unwrap if currently wrapped by our hook.
    const cmd = typeof settings.parsed?.statusLine?.command === 'string' ? settings.parsed.statusLine.command : '';
    if (cmd.includes(HOOK_BASENAME)) {
      const chained = extractChainedCommand(cmd);
      const next = { ...settings.parsed };
      if (chained) {
        next.statusLine = { type: 'command', command: chained };
      } else {
        delete next.statusLine;
      }
      atomicWriteFile(paths.settingsPath, `${JSON.stringify(next, null, 2)}\n`, 0o600);
      restored = true;
    }
  }

  // Note: NEVER delete codinghub-rate-limits.json or ~/.herdr/statusline-last.json!
  return {
    ...getClaudeStatuslineStatus(opts),
    action: 'uninstall',
    restored,
    removedSettings,
    byteExactRestore,
  };
}

export function runClaudeStatuslineCli(args = [], env = process.env) {
  const action = args[0];
  let home = null;
  let configDir = null;
  let hook = null;
  let json = false;

  if (!action || action === '-h' || action === '--help') {
    process.stdout.write(
      'Usage: codinghub claude-statusline <install|uninstall|status> [--home <dir>] [--config-dir <dir>] [--hook <path>] [--json]\n',
    );
    return 0;
  }

  if (!['install', 'uninstall', 'status'].includes(action)) {
    process.stderr.write(`claude-statusline: unknown action "${action}" (expected install | uninstall | status)\n`);
    return 2;
  }

  for (let i = 1; i < args.length; i += 1) {
    const tok = args[i];
    if (tok === '--json') {
      json = true;
    } else if (tok === '--home' && i + 1 < args.length) {
      home = args[++i];
    } else if (tok.startsWith('--home=')) {
      home = tok.slice('--home='.length);
    } else if (tok === '--config-dir' && i + 1 < args.length) {
      configDir = args[++i];
    } else if (tok.startsWith('--config-dir=')) {
      configDir = tok.slice('--config-dir='.length);
    } else if (tok === '--hook' && i + 1 < args.length) {
      hook = args[++i];
    } else if (tok.startsWith('--hook=')) {
      hook = tok.slice('--hook='.length);
    } else if (tok === '-h' || tok === '--help') {
      process.stdout.write(
        'Usage: codinghub claude-statusline <install|uninstall|status> [--home <dir>] [--config-dir <dir>] [--hook <path>] [--json]\n',
      );
      return 0;
    } else {
      process.stderr.write(`claude-statusline: unknown option "${tok}"\n`);
      return 2;
    }
  }

  try {
    const opts = { home, configDir, hook, env };
    const result = action === 'install'
      ? installClaudeStatusline(opts)
      : action === 'uninstall'
        ? uninstallClaudeStatusline(opts)
        : getClaudeStatuslineStatus(opts);
    if (json) {
      process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
    } else if (action === 'install') {
      process.stdout.write(
        result.alreadyInstalled
          ? `Claude statusLine hook already installed (${result.settingsPath})\n`
          : `Installed Claude statusLine hook -> ${result.command} (${result.settingsPath})\n`,
      );
    } else if (action === 'uninstall') {
      process.stdout.write(
        result.restored
          ? `Uninstalled Claude statusLine hook (restored=${result.byteExactRestore ? 'byte-exact' : 'merged'}, rateLimitsPreserved=${result.rateLimitsExists})\n`
          : `Claude statusLine hook was not installed (${result.settingsPath})\n`,
      );
    } else {
      process.stdout.write(
        `installed=${result.installed} settings=${result.settingsPath} rateLimitsExists=${result.rateLimitsExists}${result.command ? ` command=${result.command}` : ''}\n`,
      );
    }
    return 0;
  } catch (err) {
    process.stderr.write(`claude-statusline: ${err?.message || String(err)}\n`);
    return 1;
  }
}

const isMain = process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  process.exit(runClaudeStatuslineCli(process.argv.slice(2), process.env));
}
