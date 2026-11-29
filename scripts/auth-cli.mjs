#!/usr/bin/env node
// CodingHub SSH 独立鉴权管理工具（codinghub-auth）
// 用法：
//   codinghub-auth token                 生成 10 分钟一次性白名单配对 Token（仅 SSH 或已入白名单网页可生成）
//   codinghub-auth close-token           立即关闭当前白名单配对窗口
//   codinghub-auth status                查看鉴权状态、白名单设备数与配对窗口状态（不泄露哈希/密钥）
//   codinghub-auth passwd --password <p> 重置登录密码（scrypt 非明文落盘）
//   codinghub-auth sync                  立即执行 CodingHub <-> Ovis 双向白名单同步

import { createInterface } from 'node:readline';
import {
  closePairingToken,
  ensureAuthState,
  generatePairingToken,
  getAuthFilePath,
  getMcDevicesFilePath,
  getOvisDevicesFilePath,
  getPairingTokenStatus,
  listSafeDevices,
  resetPasswordDirect,
  syncWhitelistsBidirectional,
} from '../initializer/src/auth.mjs';

const args = process.argv.slice(2);
const cmd = args[0] || 'status';

function usage() {
  console.log(`用法：codinghub-auth <命令>

命令：
  token                   生成一次性配对 Token（10 分钟有效，使用一次后自动销毁并关闭通道）
  close-token             立即关闭当前一次性配对 Token 通道
  status                  查看账号、默认密码提醒、配对窗口状态与白名单设备列表
  passwd [--password <p>] 重置账号密码（非明文 scrypt 哈希存储）
  sync                    立即双向同步 CodingHub 与 Ovis 设备白名单
`);
}

if (cmd === '-h' || cmd === '--help' || cmd === 'help') {
  usage();
  process.exit(0);
}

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

if (cmd === 'sync') {
  const res = syncWhitelistsBidirectional();
  console.log(
    `✓ 双向白名单同步完成：CodingHub 共 ${res.mcCount} 台设备` +
    `（自 Ovis 导入 ${res.importedFromOvis}，向 Ovis 补齐 ${res.exportedToOvis}，Ovis 文件${res.ovisPresent ? '存在' : '未检测到'}）`
  );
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
    nextPw = await new Promise((resolve) => rl.question('请输入新密码（6-128 位）：', (ans) => { rl.close(); resolve(ans); }));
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
