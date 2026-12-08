#!/usr/bin/env node
// watchdog 一键启动并登记总台记录表（S/M 双模式通用，幂等）——D-003 / D-010
// 用法：node scripts/watchdog-start.mjs [--project-root <dir>]

import { existsSync, realpathSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { findProjectRoot, parseRoster } from './roster.mjs';
import { readRegistry, registerProject } from './registry.mjs';
import { assertNotInSubcli } from './identity.mjs';

assertNotInSubcli('watchdog-start.mjs');

const argv = process.argv;
const rawRoot = argv.includes('--project-root')
  ? argv[argv.indexOf('--project-root') + 1]
  : findProjectRoot(null);
if (!rawRoot || !existsSync(rawRoot)) {
  console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
  process.exit(3);
}
const root = realpathSync(rawRoot);
const roster = parseRoster(root, { defaultMode: 'M' });
// 统一架构：缺 `mode:` 行时默认 M（旧 parseRoster 的 S 默认不再决定运行时模式）。
if (roster.mode !== 'M' && roster.mode !== 'S') {
  console.error(`不支持的项目模式：${roster.mode}`);
  process.exit(3);
}

const existed = readRegistry().projects.some((p) => p.dir === root);
const entry = registerProject(root, { mode: roster.mode });

const wdScript = roster.mode === 'M' && existsSync(join(root, 'scripts', 'watchdog.mjs'))
  ? join(root, 'scripts', 'watchdog.mjs')
  : join(dirname(fileURLToPath(import.meta.url)), 'watchdog.mjs');
if (existsSync(wdScript) && process.env.WATCHDOG_START_NO_INITIAL_TICK !== '1') {
  spawnSync(process.execPath, [wdScript, '--tick', '--project-root', root], {
    encoding: 'utf8',
    cwd: root,
    timeout: 60_000,
  });
}

if (!existed) {
  console.log(`✓ watchdog（mode=${entry.mode}）已写入总台记录表并完成首轮巡检：${entry.dir}（time=${entry.time}）`);
} else {
  console.log(`✓ ${entry.dir}（mode=${entry.mode}）已在总台记录表中（登记于 ${entry.time}）——已刷新即时巡检`);
}
