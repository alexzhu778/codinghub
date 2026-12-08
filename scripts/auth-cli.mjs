#!/usr/bin/env node
// CodingHub SSH 独立鉴权管理工具（codinghub-auth）
// 用法：
//   codinghub-auth token                 生成 10 分钟一次性白名单配对 Token（仅 SSH 或已入白名单网页可生成）
//   codinghub-auth close-token           立即关闭当前白名单配对窗口
//   codinghub-auth status                查看鉴权状态、白名单设备数与配对窗口状态（不泄露哈希/密钥）
//   codinghub-auth passwd --password <p> 重置登录密码（scrypt 非明文落盘）

import { createInterface } from 'node:readline';
import { existsSync, realpathSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

// I-185（088 S20）：本文件既要能在安装态（`$DEPLOY_ROOT/scripts/` → `../initializer/src/auth.mjs`）运行，
// 也要能在工作台根副本（`<workbench>/scripts/` → 真身在 `<workbench>/repo/initializer/src/auth.mjs`）运行。
// 原先写死相对导入，工作台根副本必然 ERR_MODULE_NOT_FOUND；改为候选路径解析。
const AUTH_MODULE_CANDIDATES = ['../initializer/src/auth.mjs', '../repo/initializer/src/auth.mjs'];

/**
 * 按候选顺序解析鉴权模块绝对路径（纯函数，供单测）。
 * @param {string} scriptDir 本文件所在目录（绝对路径）
 * @returns {{ path: string|null, candidates: string[] }}
 */
export function resolveAuthModulePath(scriptDir) {
  const candidates = AUTH_MODULE_CANDIDATES.map((rel) => resolve(scriptDir, rel));
  const hit = candidates.find((p) => existsSync(p));
  return { path: hit ?? null, candidates };
}

// 仅作为 CLI 直接执行时才跑命令；被 import 时只提供 `resolveAuthModulePath`（便于单测）。
const IS_AUTH_CLI = (() => {
  try {
    return Boolean(process.argv[1])
      && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
})();

if (IS_AUTH_CLI) {
  const args = process.argv.slice(2);
  const cmd = args[0] || 'status';

  function usage() {
    console.log(`用法：codinghub-auth <命令>

命令：
  token                   生成一次性配对 Token（10 分钟有效，使用一次后自动销毁并关闭通道）
  close-token             立即关闭当前一次性配对 Token 通道
  status                  查看账号、默认密码提醒、配对窗口状态与白名单设备列表
  passwd [--password <p>] 重置账号密码（非明文 scrypt 哈希存储）
`);
  }

  if (cmd === '-h' || cmd === '--help' || cmd === 'help') {
    usage();
    process.exit(0);
  }

  const authModule = resolveAuthModulePath(dirname(fileURLToPath(import.meta.url)));
  if (!authModule.path) {
    console.error('✗ 未找到鉴权模块 auth.mjs，已尝试：');
    for (const p of authModule.candidates) console.error(`    - ${p}`);
    process.exit(1);
  }

  const {
    closePairingToken,
    ensureAuthState,
    generatePairingToken,
    getAuthFilePath,
    getMcDevicesFilePath,
    getOvisDevicesFilePath,
    getPairingTokenStatus,
    listSafeDevices,
    resetPasswordDirect,
  } = await import(pathToFileURL(authModule.path).href);

  if (cmd === 'token') {
    const res = generatePairingToken({ createdBy: 'ssh' });
    console.log('✓ 已开启 10 分钟一次性白名单配对通道（使用一次或过期后立即自动关闭）：');
    console.log('');
    console.log(`    ${res.token}`);
    console.log('');
    console.log(`  有效期至：${res.expiresAt}`);
    console.log('  步骤：在浏览器先输入账号（默认 admin）与密码，再粘贴上方 Token 完成认证即可永久入白名单。');
    process.exit(0);
  }

  if (cmd === 'close-token') {
    const res = closePairingToken();
    console.log(res.wasOpen ? '✓ 已立即关闭白名单配对通道（原未用 Token 已销毁）' : '✓ 当前配对通道已处于关闭状态');
    process.exit(0);
  }

  if (cmd === 'status') {
    const st = ensureAuthState();
    const tok = getPairingTokenStatus();
    const devs = listSafeDevices();
    console.log(`账号        ：${st.username}${st.isDefaultPassword ? '（⚠ 仍为初始默认密码，建议尽快修改）' : ''}`);
    console.log(`配对通道    ：${tok.open ? `开启中（剩余 ${tok.remainingSeconds}s，来源 ${tok.createdBy}，到期 ${tok.expiresAt}）` : '已关闭（需运行 codinghub-auth token 开启 10 分钟窗口）'}`);
    console.log(`白名单设备  ：${devs.length} 台`);
    for (const d of devs) {
      console.log(`  - [${d.source}] ${d.label} (id=${d.id}, role=${d.role}, last_seen=${d.last_seen_at || '—'})`);
    }
    console.log(`凭据文件    ：${getAuthFilePath()}`);
    console.log(`独立白名单  ：${getMcDevicesFilePath()}`);
    console.log(`Ovis 白名单 ：${getOvisDevicesFilePath()}`);
    process.exit(0);
  }

  if (cmd === 'passwd') {
    const idx = args.indexOf('--password');
    let nextPw = idx >= 0 ? args[idx + 1] : null;
    if (!nextPw) {
      if (!process.stdin.isTTY) {
        console.error('✗ 非交互终端请使用 --password <新密码>');
        process.exit(2);
      }
      const rl = createInterface({ input: process.stdin, output: process.stdout });
      nextPw = await new Promise((resolveAnswer) => rl.question('请输入新密码（6-128 位）：', (ans) => { rl.close(); resolveAnswer(ans); }));
    }
    const res = resetPasswordDirect(nextPw);
    if (!res.ok) {
      console.error(`✗ ${res.error}`);
      process.exit(2);
    }
    console.log(`✓ 账号 ${res.username} 密码已更新（scrypt 哈希存储）`);
    process.exit(0);
  }

  console.error(`✗ 未知命令：${cmd}`);
  usage();
  process.exit(2);
}
