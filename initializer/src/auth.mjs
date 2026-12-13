// CodingHub 独立鉴权与设备白名单引擎（阶段 016 / T048；阶段 086 S1 起与 Ovis 白名单彻底分家）
//
// 文件定位（均在用户态 ~/.config/codinghub/，永不进入仓库或发布产物）：
//   - auth.json    (0600)：账号（默认 admin）、scrypt 加盐密码哈希（初始 111111）、首设备认领锁（firstDeviceClaimed）、签名密钥、10 分钟一次性配对 Token 哈希（默认 null=关闭）
//   - devices.json (0600)：CodingHub 独立设备白名单 + 撤销墓碑（与 ~/.config/ovis/devices.json 各自独立；Ovis 侧名单只做只读统计，绝不写入）

import {
  createHash,
  createHmac,
  randomBytes,
  scryptSync,
  timingSafeEqual,
} from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join } from 'node:path';

export const DEFAULT_USERNAME = 'admin';
export const DEFAULT_INITIAL_PASSWORD = '111111';
export const PAIRING_TOKEN_TTL_MS = 10 * 60_000;
export const PW_STEP_COOKIE_NAME = 'ch_pw_ok';
export const DEVICE_COOKIE_NAME = 'ch_device';
export const WEB_PW_STEP_COOKIE_NAME = 'chw_pw_ok';
export const WEB_DEVICE_COOKIE_NAME = 'chw_device';
export const WEB_OVIS_DEVICE_COOKIE_NAME = 'chw_ovis_device';

export function getPortalAuthScope(env = process.env) {
  return String(env?.CODINGHUB_PORTAL_AUTH_SCOPE || '').trim().toLowerCase();
}

export function isWebAuthScope(env = process.env) {
  return String(env?.CODINGHUB_PORTAL_AUTH_SCOPE || '').trim().toLowerCase() === 'web';
}

export function getPasswordStepCookieName(scope = getPortalAuthScope()) {
  return String(scope || '').trim().toLowerCase() === 'web' ? WEB_PW_STEP_COOKIE_NAME : PW_STEP_COOKIE_NAME;
}

export function getDeviceCookieName(scope = getPortalAuthScope()) {
  return String(scope || '').trim().toLowerCase() === 'web' ? WEB_DEVICE_COOKIE_NAME : DEVICE_COOKIE_NAME;
}

function resolvePortalAuthScopeFromOpts(opts) {
  if (typeof opts === 'string') return opts.trim().toLowerCase();
  if (opts && typeof opts === 'object') {
    if (opts.scope !== undefined && opts.scope !== null) return String(opts.scope).trim().toLowerCase();
    if ('CODINGHUB_PORTAL_AUTH_SCOPE' in opts) return String(opts.CODINGHUB_PORTAL_AUTH_SCOPE || '').trim().toLowerCase();
  }
  return getPortalAuthScope();
}
const PW_STEP_TTL_SEC = 10 * 60;
const DEVICE_COOKIE_MAX_AGE = 365 * 24 * 3600;
const LAST_SEEN_THROTTLE_MS = 60_000;

// 内存中简单登录失败限速表（按来源 IP，5 分钟内最多 8 次密码错误）
const loginFailMap = new Map();
const LOGIN_FAIL_WINDOW_MS = 5 * 60_000;
const LOGIN_FAIL_LIMIT = 8;

function seedLegacyConfigIfNeeded(targetPath, legacyPath) {
  if (existsSync(targetPath) || !existsSync(legacyPath)) return;
  try {
    mkdirSync(dirname(targetPath), { recursive: true });
    const tmp = `${targetPath}.seed-${process.pid}-${Date.now()}-${randomBytes(3).toString('hex')}`;
    copyFileSync(legacyPath, tmp);
    try { chmodSync(tmp, 0o600); } catch { /* ignore */ }
    renameSync(tmp, targetPath);
  } catch { /* ignore */ }
}

export function getAuthFilePath() {
  if (process.env.CODINGHUB_AUTH_FILE) return process.env.CODINGHUB_AUTH_FILE;
  if (process.env.MULTI_CLI_AUTH_FILE) return process.env.MULTI_CLI_AUTH_FILE;
  const target = join(homedir(), '.config', 'codinghub', 'auth.json');
  seedLegacyConfigIfNeeded(target, join(homedir(), '.config', 'multi-cli', 'auth.json'));
  return target;
}

export function getMcDevicesFilePath() {
  if (process.env.CODINGHUB_DEVICES_FILE) return process.env.CODINGHUB_DEVICES_FILE;
  if (process.env.MULTI_CLI_DEVICES_FILE) return process.env.MULTI_CLI_DEVICES_FILE;
  const target = join(homedir(), '.config', 'codinghub', 'devices.json');
  seedLegacyConfigIfNeeded(target, join(homedir(), '.config', 'multi-cli', 'devices.json'));
  return target;
}

export const getDevicesFilePath = getMcDevicesFilePath;

export function getOvisDevicesFilePath() {
  return process.env.OVIS_DEVICES_FILE || join(homedir(), '.config', 'ovis', 'devices.json');
}

export function sha256Hex(s) {
  return createHash('sha256').update(String(s), 'utf8').digest('hex');
}

function safeEqualHexOrStr(a, b) {
  if (typeof a !== 'string' || typeof b !== 'string' || !a || !b) return false;
  const ba = Buffer.from(a, 'utf8');
  const bb = Buffer.from(b, 'utf8');
  return ba.length === bb.length && timingSafeEqual(ba, bb);
}

export function hashPassword(password) {
  const salt = randomBytes(16).toString('hex');
  const derived = scryptSync(String(password), salt, 64).toString('hex');
  return `scrypt$${salt}$${derived}`;
}

export function verifyPasswordHash(password, storedHash) {
  if (typeof storedHash !== 'string' || !storedHash.startsWith('scrypt$')) return false;
  const parts = storedHash.split('$');
  if (parts.length !== 3) return false;
  const [, salt, hex] = parts;
  try {
    const derived = scryptSync(String(password), salt, 64);
    const expected = Buffer.from(hex, 'hex');
    return derived.length === expected.length && timingSafeEqual(derived, expected);
  } catch {
    return false;
  }
}

function writeJsonAtomic0600(filePath, obj) {
  const parent = dirname(filePath);
  if (!existsSync(parent)) {
    mkdirSync(parent, { recursive: true, mode: 0o700 });
    try { chmodSync(parent, 0o700); } catch { /* ignore */ }
  }
  const tmp = `${filePath}.tmp-${process.pid}-${Date.now()}-${randomBytes(3).toString('hex')}`;
  try {
    writeFileSync(tmp, JSON.stringify(obj, null, 2) + '\n', { mode: 0o600 });
    try { chmodSync(tmp, 0o600); } catch { /* ignore */ }
    renameSync(tmp, filePath);
  } catch (err) {
    // I-190（088 S20）：原子写任一步失败（写入阶段 ENOSPC / 改名失败等）都必须删临时文件，
    // 否则 ~/.config/ 下会按每次失败累积 `*.tmp-<pid>-<ts>-<hex>` 0 字节残留（实况：I-063 磁盘写满）。
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw err;
  }
}

export function ensureAuthState(authPath = getAuthFilePath()) {
  if (existsSync(authPath)) {
    try {
      const parsed = JSON.parse(readFileSync(authPath, 'utf8'));
      if (parsed && typeof parsed.passwordHash === 'string' && parsed.username) {
        let dirty = false;
        if (!parsed.sessionSecret) {
          parsed.sessionSecret = randomBytes(32).toString('hex');
          dirty = true;
        }
        if (parsed.pendingToken && Date.now() >= Number(parsed.pendingToken.expiresAtMs || 0)) {
          parsed.pendingToken = null;
          dirty = true;
        }
        if (dirty) writeJsonAtomic0600(authPath, parsed);
        return parsed;
      }
    } catch { /* 损坏则重建 */ }
  }
  const initial = {
    version: 1,
    username: DEFAULT_USERNAME,
    passwordHash: hashPassword(DEFAULT_INITIAL_PASSWORD),
    isDefaultPassword: true,
    firstDeviceClaimed: false,
    sessionSecret: randomBytes(32).toString('hex'),
    pendingToken: null,
    createdAt: new Date().toISOString(),
    updatedAt: new Date().toISOString(),
  };
  writeJsonAtomic0600(authPath, initial);
  return initial;
}

function saveAuthState(state, authPath = getAuthFilePath()) {
  state.updatedAt = new Date().toISOString();
  writeJsonAtomic0600(authPath, state);
  return state;
}

/**
 * 永久锁闭「Docker 友好首设备免 SSH 直通白名单」引导（D-020 / 阶段 067）。
 * 一旦首设备认领（或存量安装已存在白名单设备/撤销史），firstDeviceClaimed 永久为 true：
 * 即使后续把所有设备全部撤销或首机丢失，也绝不重开免 Token 引导，必须走 SSH 或重装恢复。
 * 纯同步落盘：调用方必须在任何 await 之前先调用本函数，杜绝双请求并发绕过。
 */
export function markFirstDeviceClaimed(authPath = getAuthFilePath()) {
  const state = ensureAuthState(authPath);
  state.firstDeviceClaimed = true;
  saveAuthState(state, authPath);
  return state.firstDeviceClaimed;
}

/**
 * 首设备免 SSH 直通引导是否可用：严格要求全新安装态——
 * !firstDeviceClaimed 且 CodingHub 白名单无有效设备且无任何 revoked 历史记录，
 * 且 Ovis 只读名单中也不存在任何未撤销设备。
 * 任一已有设备或撤销史立即永久锁闭（markFirstDeviceClaimed）并返回 false。
 * 阶段 086 S1：两侧名单彻底分家——本函数只读统计 Ovis 名单，只写 auth.json，绝不写 CodingHub devices.json，更不写 Ovis devices.json。
 */
export function isFirstDeviceBootstrapAvailable(opts = {}) {
  const { authPath = getAuthFilePath(), mcPath = getMcDevicesFilePath(), ovisPath = getOvisDevicesFilePath() } = opts ?? {};
  const state = ensureAuthState(authPath);
  if (state.firstDeviceClaimed === true) return false;
  const mc = readMcDevices(mcPath);
  if (mc.devices.length > 0 || mc.revoked.length > 0) {
    markFirstDeviceClaimed(authPath);
    return false;
  }
  // 独立库隔离：已显式指向独立 auth/devices 库、调用方未显式传 ovisPath 且未显式设置
  // OVIS_DEVICES_FILE 时，跳过旧默认 Ovis 名单的存活锁闭检查（既有显式传参/设环境变量路径逐字不变）。
  const useIndependentStore = Boolean(process.env.CODINGHUB_AUTH_FILE || process.env.CODINGHUB_DEVICES_FILE);
  if (useIndependentStore && opts?.ovisPath === undefined && !process.env.OVIS_DEVICES_FILE) {
    return true;
  }
  // Ovis 名单仅只读统计：剔除 CodingHub 撤销墓碑（token_hash / id）后仍存活即永久锁死引导，绝不导入。
  const ovis = readOvisDevicesRaw(ovisPath);
  if (ovis) {
    const revokedHashes = new Set(mc.revoked.map((r) => r.token_hash).filter(Boolean));
    const revokedIds = new Set(mc.revoked.map((r) => r.id).filter(Boolean));
    const alive = ovis.devices.filter((d) => !revokedHashes.has(d.token_hash) && !(d.id && revokedIds.has(d.id)));
    if (alive.length > 0) {
      markFirstDeviceClaimed(authPath);
      return false;
    }
  }
  return true;
}

export function normalizePairingToken(raw) {
  return String(raw || '').trim().toUpperCase().replace(/[^A-Z0-9]/g, '');
}

/** 生成 10 分钟一次性配对 Token（仅存 sha256 哈希；默认通道关闭，新生成覆盖旧未用 Token）。 */
export function generatePairingToken({ createdBy = 'ssh', ttlMs = PAIRING_TOKEN_TTL_MS, authPath = getAuthFilePath() } = {}) {
  const state = ensureAuthState(authPath);
  const alphabet = '23456789ABCDEFGHJKLMNPQRSTUVWXYZ'; // 去易混淆字符 0/O/1/I
  const bytes = randomBytes(16);
  let raw = '';
  for (let i = 0; i < 16; i++) raw += alphabet[bytes[i] % alphabet.length];
  const formatted = `${raw.slice(0, 4)}-${raw.slice(4, 8)}-${raw.slice(8, 12)}-${raw.slice(12, 16)}`;
  const now = Date.now();
  const expiresAtMs = now + ttlMs;
  state.pendingToken = {
    tokenHash: sha256Hex(raw),
    createdAt: new Date(now).toISOString(),
    expiresAt: new Date(expiresAtMs).toISOString(),
    expiresAtMs,
    createdBy,
  };
  saveAuthState(state, authPath);
  return {
    token: formatted,
    expiresAt: state.pendingToken.expiresAt,
    expiresAtMs,
    ttlSeconds: Math.round(ttlMs / 1000),
    createdBy,
  };
}

/** 立即手动关闭白名单配对窗口（清空 pendingToken）。 */
export function closePairingToken(authPath = getAuthFilePath()) {
  const state = ensureAuthState(authPath);
  const wasOpen = Boolean(state.pendingToken);
  state.pendingToken = null;
  saveAuthState(state, authPath);
  return { closed: true, wasOpen };
}

/** 查询当前 10 分钟配对窗口是否开启（若已过期则自动清理回归关闭态）。 */
export function getPairingTokenStatus(authPath = getAuthFilePath()) {
  const state = ensureAuthState(authPath);
  const pt = state.pendingToken;
  if (!pt) {
    return { open: false, expiresAt: null, remainingSeconds: 0, createdBy: null };
  }
  const remMs = Number(pt.expiresAtMs || 0) - Date.now();
  if (remMs <= 0) {
    state.pendingToken = null;
    saveAuthState(state, authPath);
    return { open: false, expiresAt: null, remainingSeconds: 0, createdBy: null };
  }
  return {
    open: true,
    expiresAt: pt.expiresAt,
    remainingSeconds: Math.ceil(remMs / 1000),
    createdBy: pt.createdBy || 'ssh',
  };
}

/** 校验并一次性核销配对 Token：通过即立即删除 pendingToken 关闭新白名单录入通道。 */
export function consumePairingToken(rawToken, authPath = getAuthFilePath()) {
  const state = ensureAuthState(authPath);
  const pt = state.pendingToken;
  if (!pt) {
    return { ok: false, code: 'token_closed', error: '当前白名单配对通道已关闭（无有效 Token）。请通过 SSH 运行 codinghub-auth token 或在白名单设备网页生成新 Token。' };
  }
  if (Date.now() >= Number(pt.expiresAtMs || 0)) {
    state.pendingToken = null;
    saveAuthState(state, authPath);
    return { ok: false, code: 'token_expired', error: '该一次性 Token 已超过 10 分钟有效期，白名单通道已自动关闭，请重新生成。' };
  }
  const norm = normalizePairingToken(rawToken);
  if (!norm) {
    return { ok: false, code: 'token_invalid', error: '请输入有效的一次性 Token' };
  }
  const candHash = sha256Hex(norm);
  if (!safeEqualHexOrStr(candHash, pt.tokenHash)) {
    return { ok: false, code: 'token_mismatch', error: 'Token 不正确，请核对后重试' };
  }
  // 核销成功：立即删除记录 → 白名单配对通道立刻回到关闭状态
  state.pendingToken = null;
  saveAuthState(state, authPath);
  return { ok: true };
}

/** 校验账号密码（带按 IP 简单防爆破限速）。 */
export function verifyCredentials(username, password, clientIp = '127.0.0.1', authPath = getAuthFilePath()) {
  const now = Date.now();
  const rec = loginFailMap.get(clientIp);
  if (rec && now - rec.firstAt < LOGIN_FAIL_WINDOW_MS && rec.count >= LOGIN_FAIL_LIMIT) {
    const retrySec = Math.ceil((LOGIN_FAIL_WINDOW_MS - (now - rec.firstAt)) / 1000);
    return { ok: false, status: 429, error: `密码错误次数过多，请 ${retrySec} 秒后再试` };
  }
  const state = ensureAuthState(authPath);
  const userOk = safeEqualHexOrStr(String(username || '').trim(), state.username);
  const passOk = verifyPasswordHash(String(password || ''), state.passwordHash);
  if (!userOk || !passOk) {
    if (!rec || now - rec.firstAt >= LOGIN_FAIL_WINDOW_MS) {
      loginFailMap.set(clientIp, { count: 1, firstAt: now });
    } else {
      rec.count += 1;
    }
    return { ok: false, status: 401, error: '账号或密码错误' };
  }
  loginFailMap.delete(clientIp);
  return {
    ok: true,
    username: state.username,
    isDefaultPassword: Boolean(state.isDefaultPassword),
  };
}

function invalidPasswordTypeResult() {
  return { ok: false, status: 400, code: 'invalid_password_type', error: '密码必须为字符串' };
}

/** 修改密码（网页端：须核验旧密码）。 */
export function changePassword(currentPassword, newPassword, authPath = getAuthFilePath()) {
  if (typeof currentPassword !== 'string' || typeof newPassword !== 'string') {
    return invalidPasswordTypeResult();
  }
  const state = ensureAuthState(authPath);
  if (!verifyPasswordHash(currentPassword, state.passwordHash)) {
    return { ok: false, status: 401, error: '当前密码不正确' };
  }
  const next = newPassword;
  if (next.length < 6 || next.length > 128) {
    return { ok: false, status: 400, error: '新密码长度需在 6 到 128 位之间' };
  }
  state.passwordHash = hashPassword(next);
  state.isDefaultPassword = next === DEFAULT_INITIAL_PASSWORD;
  saveAuthState(state, authPath);
  return { ok: true, isDefaultPassword: state.isDefaultPassword };
}

/** SSH 端直接重置密码（用于忘密应急）。 */
export function resetPasswordDirect(newPassword, authPath = getAuthFilePath()) {
  if (typeof newPassword !== 'string') return invalidPasswordTypeResult();
  const next = newPassword;
  if (next.length < 6 || next.length > 128) {
    return { ok: false, error: '新密码长度需在 6 到 128 位之间' };
  }
  const state = ensureAuthState(authPath);
  state.passwordHash = hashPassword(next);
  state.isDefaultPassword = next === DEFAULT_INITIAL_PASSWORD;
  saveAuthState(state, authPath);
  return { ok: true, username: state.username, isDefaultPassword: state.isDefaultPassword };
}

/**
 * 首机强制改密一次性原子落盘（阶段 097 / T448）：
 * 校验通过后同一同步调用内完成「更新密码哈希 + isDefaultPassword=false + firstDeviceClaimed=true」，
 * 中途零 await / 零外部 I/O 分支，杜绝并发重填或「改密成功但未锁闭引导」的半完成态。
 * 密码不合规只返回 400 结果，绝不动盘（调用方据此允许用户重填）。
 */
export function completeFirstDeviceBootstrapPassword(newPassword, authPath = getAuthFilePath()) {
  if (typeof newPassword !== 'string') return invalidPasswordTypeResult();
  const next = newPassword;
  if (next.length < 6 || next.length > 128) {
    return { ok: false, status: 400, code: 'invalid_password', error: '新密码长度需在 6 到 128 位之间' };
  }
  if (next === DEFAULT_INITIAL_PASSWORD) {
    return { ok: false, status: 400, code: 'default_password_forbidden', error: '新密码不能仍为默认初始密码（111111），请设置新的管理密码' };
  }
  const state = ensureAuthState(authPath);
  state.passwordHash = hashPassword(next);
  state.isDefaultPassword = false;
  state.firstDeviceClaimed = true;
  saveAuthState(state, authPath);
  return { ok: true, username: state.username, isDefaultPassword: false, firstDeviceClaimed: true };
}

/** 签发/校验第一步密码通过后的短效签名 Cookie（仅允许进入第二步 Token 校验，不可访问业务 API）。 */
export function signPasswordStepToken(username, authPath = getAuthFilePath()) {
  const state = ensureAuthState(authPath);
  const exp = Date.now() + PW_STEP_TTL_SEC * 1000;
  const payload = `${username}.${exp}.${randomBytes(8).toString('hex')}`;
  const sig = createHmac('sha256', state.sessionSecret).update(payload).digest('hex');
  return `${payload}.${sig}`;
}

export function verifyPasswordStepToken(cookieVal, authPath = getAuthFilePath()) {
  if (!cookieVal || typeof cookieVal !== 'string') return false;
  const parts = cookieVal.split('.');
  if (parts.length !== 4) return false;
  const [user, expStr, nonce, sig] = parts;
  const exp = Number(expStr);
  if (!Number.isFinite(exp) || Date.now() >= exp) return false;
  const state = ensureAuthState(authPath);
  if (!safeEqualHexOrStr(user, state.username)) return false;
  const expectedSig = createHmac('sha256', state.sessionSecret).update(`${user}.${expStr}.${nonce}`).digest('hex');
  return safeEqualHexOrStr(sig, expectedSig);
}

export function buildPasswordStepCookie(token, opts) {
  const scope = resolvePortalAuthScopeFromOpts(opts);
  return `${getPasswordStepCookieName(scope)}=${encodeURIComponent(token)}; Path=/; HttpOnly; SameSite=Lax; Max-Age=${PW_STEP_TTL_SEC}`;
}

export function clearPasswordStepCookie(opts) {
  const scope = resolvePortalAuthScopeFromOpts(opts);
  return `${getPasswordStepCookieName(scope)}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0`;
}

/** 退出登录时清除本机设备 Cookie（不吊销白名单）：`ch_device` 与 `ch_ovis_device` 一并失效。 */
export function clearDeviceCookies(opts) {
  const scope = resolvePortalAuthScopeFromOpts(opts);
  if (scope === 'web') {
    return [
      `${WEB_DEVICE_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0`,
      `${WEB_OVIS_DEVICE_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0`,
    ];
  }
  return [
    `${DEVICE_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0`,
    `ch_ovis_device=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0`,
  ];
}

export function buildDeviceCookies(rawToken, opts) {
  const scope = resolvePortalAuthScopeFromOpts(opts);
  const enc = encodeURIComponent(rawToken);
  if (scope === 'web') {
    return [
      `${WEB_DEVICE_COOKIE_NAME}=${enc}; Path=/; HttpOnly; SameSite=Lax; Max-Age=${DEVICE_COOKIE_MAX_AGE}`,
    ];
  }
  return [
    `${DEVICE_COOKIE_NAME}=${enc}; Path=/; HttpOnly; SameSite=Lax; Max-Age=${DEVICE_COOKIE_MAX_AGE}`,
    `ch_ovis_device=${enc}; Path=/; HttpOnly; SameSite=Lax; Max-Age=${DEVICE_COOKIE_MAX_AGE}`,
  ];
}

// ---------- 独立白名单读写（CodingHub 自有名单；Ovis 名单仅只读统计） ----------

export function readMcDevices(mcPath = getMcDevicesFilePath()) {
  if (!existsSync(mcPath)) return { version: 1, devices: [], revoked: [] };
  try {
    const j = JSON.parse(readFileSync(mcPath, 'utf8'));
    return {
      version: 1,
      devices: Array.isArray(j?.devices) ? j.devices.filter((d) => d && d.token_hash) : [],
      revoked: Array.isArray(j?.revoked) ? j.revoked.filter((r) => r && (r.token_hash || r.id)) : [],
    };
  } catch {
    return { version: 1, devices: [], revoked: [] };
  }
}

export function writeMcDevices(data, mcPath = getMcDevicesFilePath()) {
  writeJsonAtomic0600(mcPath, {
    version: 1,
    devices: data.devices || [],
    revoked: (data.revoked || []).slice(-200),
  });
}

function readOvisDevicesRaw(ovisPath = getOvisDevicesFilePath()) {
  if (!existsSync(ovisPath)) return null;
  try {
    const j = JSON.parse(readFileSync(ovisPath, 'utf8'));
    return {
      gate_closed_at: j?.gate_closed_at ?? null,
      devices: Array.isArray(j?.devices) ? j.devices.filter((d) => d && d.token_hash) : [],
    };
  } catch {
    return null;
  }
}

/** 将新认证通过的设备永久写入 CodingHub 白名单（同时永久锁闭首设备免 SSH 引导；绝不写 Ovis 设备文件）。 */
export function addWhitelistedDevice({
  rawToken,
  id,
  label = 'Browser',
  role = 'drive',
  source = 'codinghub',
  authPath = getAuthFilePath(),
  mcPath = getMcDevicesFilePath(),
}) {
  const token = rawToken || randomBytes(32).toString('base64url');
  const tokenHash = sha256Hex(token);
  const now = new Date().toISOString();
  const mc = readMcDevices(mcPath);
  // 若同 hash 曾被撤销，移除旧墓碑
  mc.revoked = mc.revoked.filter((r) => r.token_hash !== tokenHash);
  const existing = mc.devices.find((d) => d.token_hash === tokenHash);
  let entry;
  if (existing) {
    existing.label = label || existing.label;
    existing.last_seen_at = now;
    entry = existing;
  } else {
    entry = {
      id: id || randomBytes(8).toString('hex'),
      label: String(label || 'Browser').slice(0, 48),
      role,
      token_hash: tokenHash,
      created_at: now,
      last_seen_at: now,
      source,
    };
    mc.devices.push(entry);
  }
  // 无论通过哪种入口（两步 Token / 首设备直通）加入首台设备，都永久关闭免 Token 引导
  markFirstDeviceClaimed(authPath);
  writeMcDevices(mc, mcPath);
  return { rawToken: token, device: entry };
}

/** 撤销指定设备（只在 CodingHub 名单写墓碑并移除；Ovis 侧历史副本由调用方按需清理，绝不整文件同步）。 */
export function revokeWhitelistedDevice(deviceId, {
  mcPath = getMcDevicesFilePath(),
} = {}) {
  const mc = readMcDevices(mcPath);
  const idx = mc.devices.findIndex((d) => d.id === deviceId);
  if (idx < 0) return { ok: false, error: '未找到指定设备' };
  const [removed] = mc.devices.splice(idx, 1);
  mc.revoked.push({
    id: removed.id,
    token_hash: removed.token_hash,
    revoked_at: new Date().toISOString(),
  });
  writeMcDevices(mc, mcPath);
  return { ok: true, removed: { id: removed.id, label: removed.label } };
}

const lastSeenTouchAt = new Map();

/** 根据原始设备 Token 核验是否在 CodingHub 白名单中（只查本名单，绝不回落问 Ovis / 绝不触发跨文件同步）。 */
export function matchWhitelistedToken(rawCandidates, {
  mcPath = getMcDevicesFilePath(),
} = {}) {
  const cands = (rawCandidates || []).filter((c) => typeof c === 'string' && c.length > 0);
  if (cands.length === 0) return null;

  const findIn = (devices) => {
    for (const cand of cands) {
      const h = sha256Hex(cand);
      for (const d of devices) {
        if (d?.token_hash && safeEqualHexOrStr(h, String(d.token_hash))) {
          return { device: d, rawToken: cand };
        }
      }
    }
    return null;
  };

  const mc = readMcDevices(mcPath);
  const hit = findIn(mc.devices);
  if (!hit) return null;

  // 限频刷新 last_seen_at（每 60s 最多写一次磁盘）
  const nowMs = Date.now();
  const prevTouch = lastSeenTouchAt.get(hit.device.id) || 0;
  if (nowMs - prevTouch >= LAST_SEEN_THROTTLE_MS) {
    lastSeenTouchAt.set(hit.device.id, nowMs);
    hit.device.last_seen_at = new Date(nowMs).toISOString();
    try { writeMcDevices(mc, mcPath); } catch { /* ignore */ }
  }
  return hit;
}

/** 列出脱敏后的 CodingHub 白名单设备列表（绝不返回 token_hash；不触碰 Ovis 名单）。 */
export function listSafeDevices({ mcPath = getMcDevicesFilePath() } = {}) {
  const mc = readMcDevices(mcPath);
  return mc.devices.map((d) => ({
    id: d.id,
    label: d.label || 'Device',
    role: d.role || 'drive',
    source: d.source || 'codinghub',
    created_at: d.created_at || null,
    last_seen_at: d.last_seen_at || null,
  }));
}
