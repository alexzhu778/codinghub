#!/usr/bin/env node
// CodingHub SSH 独立鉴权管理工具（codinghub-auth）
// 用法：
//   codinghub-auth token                 生成 10 分钟一次性白名单配对 Token（仅 SSH 或已入白名单网页可生成）
//   codinghub-auth close-token           立即关闭当前白名单配对窗口
//   codinghub-auth status                查看鉴权状态、白名单设备数与配对窗口状态（不泄露哈希/密钥）
//   codinghub-auth passwd --password <p> 重置登录密码（scrypt 非明文落盘）
// 操作对象路径优先级：--store > CODINGHUB_AUTH_FILE/CODINGHUB_DEVICES_FILE 环境变量
//   > systemd user unit（codinghub.service 及 codinghub.service.d/*.conf）Environment=
//   > 默认 ~/.config/codinghub/{auth,devices}.json（详见 --help）。

import { createInterface } from 'node:readline';
import { existsSync, readFileSync, readdirSync, realpathSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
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

/**
 * 展开 systemd unit 中的 `%h` 为当前 HOME（`%%` 为字面 `%`）。
 * @param {string} value 原始值
 * @param {string} homeDir 当前 HOME
 * @returns {string}
 */
export function expandSystemdHome(value, homeDir) {
  const placeholder = '\u0000';
  const home = String(homeDir ?? '');
  return String(value ?? '')
    .replaceAll('%%', placeholder)
    .replaceAll('${HOME}', home)
    .replaceAll(/\$HOME(?![A-Za-z0-9_])/g, home)
    .replaceAll('%h', home)
    .replaceAll(placeholder, '%');
}

/**
 * 切分 systemd `Environment=` 右侧为赋值 token 列表并报告是否存在未闭合引号（C654 #2）。
 * @param {string} rhs `Environment=` 之后的原文
 * @returns {{ tokens: string[], unclosedQuote: boolean }}
 */
export function tokenizeSystemdEnvironmentDetailed(rhs) {
  const tokens = [];
  let current = '';
  let hasCurrent = false;
  let quote = null;
  const text = String(rhs ?? '');
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (quote === "'") {
      if (ch === "'") quote = null;
      else current += ch;
      hasCurrent = true;
      continue;
    }
    if (quote === '"') {
      if (ch === '"') {
        quote = null;
        hasCurrent = true;
        continue;
      }
      if (ch === '\\' && i + 1 < text.length) {
        const next = text[i + 1];
        if (next === 'n') current += '\n';
        else if (next === 't') current += '\t';
        else if (next === 'r') current += '\r';
        else current += next;
        i += 1;
        hasCurrent = true;
        continue;
      }
      current += ch;
      hasCurrent = true;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      hasCurrent = true;
      continue;
    }
    if (ch === '\\' && i + 1 < text.length) {
      current += text[i + 1];
      i += 1;
      hasCurrent = true;
      continue;
    }
    if (/\s/.test(ch)) {
      if (hasCurrent) {
        tokens.push(current);
        current = '';
        hasCurrent = false;
      }
      continue;
    }
    current += ch;
    hasCurrent = true;
  }
  if (quote !== null) {
    return { tokens: [], unclosedQuote: true };
  }
  if (hasCurrent) tokens.push(current);
  return { tokens, unclosedQuote: false };
}

/**
 * 切分 systemd `Environment=` 右侧为赋值 token 列表（兼容既有单测签名）。
 * @param {string} rhs `Environment=` 之后的原文
 * @returns {string[]}
 */
export function tokenizeSystemdEnvironmentValue(rhs) {
  return tokenizeSystemdEnvironmentDetailed(rhs).tokens;
}

/**
 * 解析一段 systemd unit 文本中的 `Environment=` assignments（仅关心
 * `CODINGHUB_AUTH_FILE` / `CODINGHUB_DEVICES_FILE`）。同名键后者覆盖前者；
 * 空 `Environment=`（或单个空引号 token）重置此前累积的两个键。
 * @param {string} text unit 文件全文
 * @param {string} homeDir 当前 HOME（`%h` 展开目标）
 * @param {Record<string,string>} [initial] 此前文件累积结果（drop-in 覆盖语义）
 * @returns {Record<string,string>}
 */
export function parseSystemdEnvironmentTextWithMeta(text, homeDir, initial = {}) {
  const acc = { ...(initial ?? {}) };
  let hasParseError = false;
  const physicalLines = String(text ?? '').split(/\r?\n/);
  const logicalLines = [];
  let buffer = null;
  for (const phys of physicalLines) {
    if (buffer !== null) {
      // C651 #3 / systemd.syntax(7)：续行中间的注释行（# 或 ; 开头）跳过，继续续接下一行。
      const trimmedNext = phys.trimStart();
      if (trimmedNext.startsWith('#') || trimmedNext.startsWith(';')) {
        continue;
      }
      buffer += phys;
    } else {
      buffer = phys;
    }
    // C651 #3 / systemd.syntax(7)：行尾奇数个反斜杠表示续行，末尾反斜杠替换为空格后再续接。
    if (/(?:^|[^\\])(?:\\\\)*\\$/.test(buffer)) {
      buffer = `${buffer.slice(0, -1)} `;
      continue;
    }
    logicalLines.push(buffer);
    buffer = null;
  }
  if (buffer !== null) logicalLines.push(buffer);

  for (const rawLine of logicalLines) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#') || line.startsWith(';')) continue;
    const match = /^Environment\s*=\s*(.*)$/.exec(line);
    if (!match) continue;
    const rhs = match[1] ?? '';
    if (rhs.trim() === '') {
      delete acc.CODINGHUB_AUTH_FILE;
      delete acc.CODINGHUB_DEVICES_FILE;
      continue;
    }
    const { tokens: rawTokens, unclosedQuote } = tokenizeSystemdEnvironmentDetailed(rhs);
    if (unclosedQuote) {
      // C654 #2：行内引号未闭合算解析失败——该行不产出变量并置解析错误标志。
      hasParseError = true;
      continue;
    }
    if (rawTokens.length === 0 || (rawTokens.length === 1 && rawTokens[0] === '')) {
      delete acc.CODINGHUB_AUTH_FILE;
      delete acc.CODINGHUB_DEVICES_FILE;
      continue;
    }
    // 兼容两种非标准但常见的写法：整行列表被一对引号包裹（引号内仍可按已知键名
    // 切分）、以及赋值两侧的空白（KEY = VAL / KEY= VAL）。标准写法（逐赋值引号、
    // 无空白）不受影响。
    const splitTokens = rawTokens.flatMap((token) => token.split(/\s+(?=(?:CODINGHUB_AUTH_FILE|CODINGHUB_DEVICES_FILE)=)/));
    const tokens = [];
    const anyAssignmentRe = /^[A-Za-z_][A-Za-z0-9_]*=/;
    for (let i = 0; i < splitTokens.length; i += 1) {
      const token = splitTokens[i];
      if (/^(?:CODINGHUB_AUTH_FILE|CODINGHUB_DEVICES_FILE)=$/.test(token)) {
        const next = splitTokens[i + 1];
        if (next !== undefined && !anyAssignmentRe.test(next)) {
          tokens.push(token + next);
          i += 1;
          continue;
        }
      }
      if (/^(?:CODINGHUB_AUTH_FILE|CODINGHUB_DEVICES_FILE)$/.test(token)) {
        const next = splitTokens[i + 1];
        const afterNext = splitTokens[i + 2];
        if (next !== undefined && next.startsWith('=')) {
          if (next.length > 1) {
            tokens.push(token + next);
            i += 1;
            continue;
          }
          if (next === '=' && afterNext !== undefined && !anyAssignmentRe.test(afterNext)) {
            tokens.push(`${token}=${afterNext}`);
            i += 2;
            continue;
          }
        }
      }
      tokens.push(token);
    }
    for (const token of tokens) {
      const eq = token.indexOf('=');
      if (eq <= 0) continue;
      const key = token.slice(0, eq).trim();
      if (key !== 'CODINGHUB_AUTH_FILE' && key !== 'CODINGHUB_DEVICES_FILE') continue;
      const value = expandSystemdHome(token.slice(eq + 1), homeDir);
      if (value === '') delete acc[key];
      else acc[key] = value;
    }
  }
  return { envs: acc, hasParseError };
}

export function parseSystemdEnvironmentText(text, homeDir, initial = {}) {
  return parseSystemdEnvironmentTextWithMeta(text, homeDir, initial).envs;
}

/**
 * 只读 `$HOME/.config/systemd/user/codinghub.service` 及其
 * `codinghub.service.d/*.conf`（字典序，后者覆盖前者），返回解析出的环境变量、
 * 非注释行是否出现过 `CODINGHUB_AUTH_FILE` / `CODINGHUB_DEVICES_FILE` 字样，以及解析错误标志。
 * @param {string} [homeDir]
 * @returns {{ envs: Record<string,string>, mentionsAuthVars: boolean, hasParseError: boolean }}
 */
export function readSystemdUserUnitInfo(homeDir = homedir()) {
  let acc = {};
  let mentionsAuthVars = false;
  let hasParseError = false;
  const baseDir = join(homeDir, '.config', 'systemd', 'user');
  const files = [];
  const mainPath = join(baseDir, 'codinghub.service');
  if (existsSync(mainPath)) files.push(mainPath);
  const dropInDir = join(baseDir, 'codinghub.service.d');
  if (existsSync(dropInDir)) {
    try {
      const names = readdirSync(dropInDir).filter((n) => n.endsWith('.conf')).sort();
      for (const name of names) files.push(join(dropInDir, name));
    } catch { /* 不可读 drop-in 目录按未配置处理 */ }
  }
  for (const file of files) {
    try {
      const content = readFileSync(file, 'utf8');
      if (!mentionsAuthVars) {
        for (const rawLine of content.split(/\r?\n/)) {
          const t = rawLine.trim();
          if (!t || t.startsWith('#') || t.startsWith(';')) continue;
          if (t.includes('CODINGHUB_AUTH_FILE') || t.includes('CODINGHUB_DEVICES_FILE')) {
            mentionsAuthVars = true;
            break;
          }
        }
      }
      const parsed = parseSystemdEnvironmentTextWithMeta(content, homeDir, acc);
      acc = parsed.envs;
      if (parsed.hasParseError) hasParseError = true;
    } catch { /* 不可读 unit 文件按未配置处理 */ }
  }
  return { envs: acc, mentionsAuthVars, hasParseError };
}

/**
 * 只读 `$HOME/.config/systemd/user/codinghub.service` 及其
 * `codinghub.service.d/*.conf`（字典序，后者覆盖前者），提取两个目标环境变量。
 * 完全以 unit 文件实际配置为准，不写死任何 `web/` 路径，不调用 systemctl。
 * @param {string} [homeDir]
 * @returns {Record<string,string>}
 */
export function readSystemdUserUnitEnvs(homeDir = homedir()) {
  return readSystemdUserUnitInfo(homeDir).envs;
}

/**
 * 解析鉴权双库的最终路径与来源。优先级（逐变量）：
 * 1) 显式 `--store web|default`；2) 环境变量；3) systemd user unit；4) 默认路径。
 * 仅其一来自环境变量/unit、另一回落默认时 `incomplete` 为真；
 * 若 unit 中出现了目标变量名却未解析出完整一对（且未由显式 --store / 完整环境变量覆盖），
 * `writeBlocked` 为真，写操作拒绝静默退回默认库。
 * @param {{ homeDir?: string, homeDirectory?: string, env?: Record<string,string|undefined>, storeName?: string|null }} [opts]
 * @returns {{ authPath: string, devicesPath: string, authSource: string, devicesSource: string, incomplete: boolean, unitMentionsAuthVars: boolean, writeBlocked: boolean }}
 */
export function resolveAuthStorePaths({ homeDir, homeDirectory, env = process.env, storeName = null } = {}) {
  const resolvedHome = homeDir ?? homeDirectory ?? homedir();
  const defaultAuthPath = join(resolvedHome, '.config', 'codinghub', 'auth.json');
  const defaultDevicesPath = join(resolvedHome, '.config', 'codinghub', 'devices.json');
  if (storeName === 'web') {
    return {
      authPath: join(resolvedHome, '.config', 'codinghub', 'web', 'auth.json'),
      devicesPath: join(resolvedHome, '.config', 'codinghub', 'web', 'devices.json'),
      authSource: 'store',
      devicesSource: 'store',
      incomplete: false,
      unitMentionsAuthVars: false,
      writeBlocked: false,
    };
  }
  if (storeName === 'default') {
    return {
      authPath: defaultAuthPath,
      devicesPath: defaultDevicesPath,
      authSource: 'store',
      devicesSource: 'store',
      incomplete: false,
      unitMentionsAuthVars: false,
      writeBlocked: false,
    };
  }
  const unitInfo = readSystemdUserUnitInfo(resolvedHome);
  const unitEnvs = unitInfo.envs;
  const pick = (envKey, unitValue, fallback) => {
    const envValue = env?.[envKey];
    if (envValue) return { path: String(envValue), source: 'env' };
    if (unitValue) return { path: String(unitValue), source: 'unit' };
    return { path: fallback, source: 'default' };
  };
  const auth = pick('CODINGHUB_AUTH_FILE', unitEnvs.CODINGHUB_AUTH_FILE, defaultAuthPath);
  const devices = pick('CODINGHUB_DEVICES_FILE', unitEnvs.CODINGHUB_DEVICES_FILE, defaultDevicesPath);
  const configuredCount = (auth.source !== 'default' ? 1 : 0) + (devices.source !== 'default' ? 1 : 0);
  const pairedEnvOverride = auth.source === 'env' && devices.source === 'env';
  const unitPartialOrFailed = !pairedEnvOverride && (
    (unitInfo.mentionsAuthVars && (auth.source === 'default' || devices.source === 'default'))
    || unitInfo.hasParseError
  );
  return {
    authPath: auth.path,
    devicesPath: devices.path,
    authSource: auth.source,
    devicesSource: devices.source,
    incomplete: configuredCount === 1,
    unitMentionsAuthVars: unitInfo.mentionsAuthVars,
    parseError: unitInfo.hasParseError,
    writeBlocked: unitPartialOrFailed,
  };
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
  // `--store web|default` 可出现在子命令前或后；显式 `--store web` 时明确操作 web 独立库，
  // 显式 `--store default` 时回落默认库；不带 `--store` 时沿用环境变量/默认库原行为。
  const rawArgs = process.argv.slice(2);
  const args = [];
  let storeName = null;
  for (let i = 0; i < rawArgs.length; i += 1) {
    const arg = rawArgs[i];
    if (arg === '--store') {
      const value = rawArgs[i + 1];
      if (value === undefined || value.startsWith('--')) {
        console.error('✗ --store 缺少参数（应为 web 或 default）');
        process.exit(2);
      }
      storeName = value;
      i += 1;
    } else if (arg.startsWith('--store=')) {
      const value = arg.slice('--store='.length);
      if (!value) {
        console.error('✗ --store 缺少参数（应为 web 或 default）');
        process.exit(2);
      }
      storeName = value;
    } else {
      args.push(arg);
    }
  }
  if (storeName !== null && storeName !== 'web' && storeName !== 'default') {
    console.error(`✗ 未知 --store 值：${storeName}（仅支持 web 或 default）`);
    process.exit(2);
  }
  // 路径解析优先级（逐变量）：--store > 环境变量 > systemd user unit > 默认路径。
  // 解析结果显式回写环境变量，使 auth.mjs 的 getAuthFilePath()/getMcDevicesFilePath()
  // 精确命中同一选中库；未选中库（默认/env/unit 中落选者）因此不会被创建或修改。
  const resolvedStore = resolveAuthStorePaths({ homeDir: homedir(), env: process.env, storeName });
  process.env.CODINGHUB_AUTH_FILE = resolvedStore.authPath;
  process.env.CODINGHUB_DEVICES_FILE = resolvedStore.devicesPath;

  function announceOperationTarget() {
    console.log(`操作对象：${resolvedStore.authPath}`);
    if (resolvedStore.incomplete) {
      const authIsDefault = resolvedStore.authSource === 'default';
      const presentKey = authIsDefault ? 'CODINGHUB_DEVICES_FILE' : 'CODINGHUB_AUTH_FILE';
      const missingKey = authIsDefault ? 'CODINGHUB_AUTH_FILE' : 'CODINGHUB_DEVICES_FILE';
      const fallbackPath = authIsDefault ? resolvedStore.authPath : resolvedStore.devicesPath;
      console.error(`⚠ 配置不完整：仅配置了 ${presentKey}，未配置 ${missingKey}，${missingKey} 已回落默认路径：${fallbackPath}`);
    } else if (resolvedStore.writeBlocked) {
      console.error('⚠ 配置不完整：systemd unit 中出现了 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE，但未能解析出完整一对，已回落默认路径（写操作将被拒绝，请使用 --store web 或 --store default）');
    }
  }

  const cmd = args[0] || 'status';
  const isReadOnlyCmd = cmd === 'status' || cmd === '-h' || cmd === '--help' || cmd === 'help';
  if (!isReadOnlyCmd && resolvedStore.writeBlocked) {
    console.error(`✗ 拒绝执行写操作（${cmd}）：systemd unit 中出现了 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE 但未解析出完整一对，为避免误改默认库已中止。请显式指定 --store web 或 --store default，或修正 unit 配置。`);
    process.exit(2);
  }

  function usage() {
    console.log(`用法：codinghub-auth [--store <name>] <命令>

命令：
  token                   生成一次性配对 Token（10 分钟有效，使用一次后自动销毁并关闭通道）
  close-token             立即关闭当前一次性配对 Token 通道
  status                  查看账号、默认密码提醒、配对窗口状态与白名单设备列表
  passwd [--password <p>] 重置账号密码（非明文 scrypt 哈希存储）

操作对象：
  四个子命令（token / close-token / passwd / status）均会打印「操作对象：<auth.json 实际路径>」。

路径解析优先级（由高到低，逐变量生效）：
  1. 显式 --store：--store web 操作 ~/.config/codinghub/web/auth.json 与 devices.json；
     --store default 操作默认库 ~/.config/codinghub/auth.json 与 devices.json
  2. 环境变量 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE
  3. systemd user unit：$HOME/.config/systemd/user/codinghub.service 及其
     codinghub.service.d/*.conf（按字典序加载，后者覆盖前者；空 Environment= 重置）
     中的 Environment= CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE
     （支持 %h 展开为当前 HOME、单/双引号包裹、同一行多个 KEY=VAL 以及转义/空白；
     本工具仅读取 unit 文件，不调用 systemctl，也不写死 web/ 路径——完全以
     unit 文件实际配置为准，未配置时退回默认路径）
  4. 默认路径：~/.config/codinghub/auth.json 与 ~/.config/codinghub/devices.json

  仅配置 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE 其中之一时，另一个回落
  默认路径，并打印「配置不完整」提示。
  --store 可写在子命令前或后（如 status --store web）；不带 --store 时按上述
  环境变量、systemd unit 与默认路径的优先级执行。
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
    announceOperationTarget();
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
    announceOperationTarget();
    const res = closePairingToken();
    console.log(res.wasOpen ? '✓ 已立即关闭白名单配对通道（原未用 Token 已销毁）' : '✓ 当前配对通道已处于关闭状态');
    process.exit(0);
  }

  if (cmd === 'status' && resolvedStore.writeBlocked) {
    // C654 #1：配置读不明白时，status 只输出警告、两个路径与 --store 提示并退出 0，
    // 绝不调用 ensureAuthState / getPairingTokenStatus 等任何可能初始化、修复或清理库的函数。
    announceOperationTarget();
    if (resolvedStore.parseError) {
      console.error('⚠ 配置解析失败：systemd unit 存在未闭合引号等语法错误，未读取或修改默认库；请显式指定 --store web 或 --store default，或修正 unit 配置。');
    } else if (!resolvedStore.incomplete) {
      console.error('⚠ 配置不完整：systemd unit 未解析出完整鉴权路径对，未读取或修改默认库；请显式指定 --store web 或 --store default。');
    } else {
      console.error('⚠ 提示：配置读不明白，已跳过读库以防修改默认库；请显式指定 --store web 或 --store default。');
    }
    console.log(`凭据文件    ：${resolvedStore.authPath}`);
    console.log(`独立白名单  ：${resolvedStore.devicesPath}`);
    process.exit(0);
  }

  if (cmd === 'status') {
    announceOperationTarget();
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
    announceOperationTarget();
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
