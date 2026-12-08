#!/usr/bin/env node
// watchdog 停止与总台销账（S/M 双模式通用，幂等）——项目完结时调用
// 用法：node scripts/watchdog-stop.mjs [--project-root <dir>]

import { createHash } from 'node:crypto';
import { existsSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { homedir } from 'node:os';
import { spawnSync } from 'node:child_process';
import { findProjectRoot } from './roster.mjs';
import { unregisterProject } from './registry.mjs';
import { assertNotInSubcli } from './identity.mjs';

assertNotInSubcli('watchdog-stop.mjs');

const argv = process.argv;
const rawRoot = argv.includes('--project-root')
  ? argv[argv.indexOf('--project-root') + 1]
  : findProjectRoot(null);
if (!rawRoot || !existsSync(rawRoot)) {
  console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  process.exit(3);
}
const root = realpathSync(rawRoot);
const regRes = unregisterProject(root);

// 兼容清理旧版可能残留的 per-project systemd user timer
const hash = createHash('sha256').update(root).digest('hex').slice(0, 8);
const udir = join(homedir(), '.config', 'systemd', 'user');
for (const prefix of ['codinghub-watchdog', 'multi-cli-watchdog']) {
  const NAME = `${prefix}-${hash}`;
  const unitPaths = [`${NAME}.service`, `${NAME}.timer`].map((f) => join(udir, f));
  if (unitPaths.some((p) => existsSync(p))) {
    spawnSync('systemctl', ['--user', 'disable', '--now', `${NAME}.timer`], { encoding: 'utf8' });
    for (const p of unitPaths) {
      try { rmSync(p, { force: true }); } catch { /* ignore */ }
    }
    spawnSync('systemctl', ['--user', 'daemon-reload']);
  }
}

// 同步将 M（work/status/watchdog.md）与 S（work/runtime/watchdog.md）账本标记为 state: stopped
for (const wdLedger of [join(root, 'work', 'status', 'watchdog.md'), join(root, 'work', 'runtime', 'watchdog.md')]) {
  if (!existsSync(wdLedger)) continue;
  try {
    let txt = readFileSync(wdLedger, 'utf8');
    if (/^state:\s*\w+/m.test(txt)) {
      txt = txt.replace(/^state:\s*\w+/m, 'state: stopped');
    }
    const tmp = `${wdLedger}.tmp-${process.pid}`;
    writeFileSync(tmp, txt);
    renameSync(tmp, wdLedger);
  } catch { /* ignore */ }
}

console.log(
  regRes.removed
    ? `✓ 已关闭 watchdog 并从总台记录表删除条目：${root}（剩余在管项目 ${regRes.count} 个；watchdog.md 已标 state: stopped）`
    : `✓ ${root} 已不在总台记录表中（幂等确认，剩余在管项目 ${regRes.count} 个；watchdog.md 已标 state: stopped）`
);
