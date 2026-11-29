#!/usr/bin/env node
/**
 * 阶段 049（I-067 / D-016）静态契约核验（T178 · 验收标准 AT3 测试侧 · Pi/OMP 全局运行配置与 OpenCode/ZCode 收口）：
 * - [G1a agents.ts ZCode 收口] AGENT_ORDER 数组块（export 行起至首个 ];）不含 'zcode'
 *   （且仍含 'pi'/'omp'/'opencode' 正例）；MAX_GLOBAL_ENABLED_MODELS = 10（与后端同源硬上限）
 * - [G1b agents.ts OpenCode 收口] AGENTS 中 opencode: { 块（至下一个 ^  [a-z]+: { 或 ^}; 之前）
 *   含 supportsApiPreset: false 且不含 supportsApiPreset: true（AGENTS.zcode 记录按契约保留，不核其缺席）
 * - [G1c InstancesPage ZCode 收口] SESSION_AGENTS 数组块不含 'zcode'
 * - [G1d vendorRegistry OpenCode Go 预设保全] 含 providerId: 'opencode-go' 的 pi: { 绑定块
 *   （花括号配平提取，沿 048 P1a 范式）同时含 piNativeBuiltin: true 与 piExclusiveProvider: false；
 *   全文含默认端点 https://opencode.ai/zen/go/v1 与 'OpenCode Go' 供应商条目
 * - [G1e vendorRegistry 零触碰非回归] git diff --quiet -- vendorRegistry.ts（049 零改动，提交前后恒真）
 * - [G2a 弹窗全局模式形态] RuntimeSettingsModal.tsx 含 props mode?: 'profile' | 'global' 与
 *   globalAgent?: 'pi' | 'omp'；引用 MAX_GLOBAL_ENABLED_MODELS；<optgroup + groupAddableModelsByProvider
 *   按厂商分组；「已启用模型（」计数、maxModelsReached 满额禁用、保存前「超出上限」拦截
 * - [G2b 「不自动灌入」守卫] 提取 'maxEnabledModels' in res 分支（至首个 } else if 之前）：
 *   含 enabledModels 原样回显（? [...s.enabledModels] : []）且不含 listed（绝不自动灌入 availableModels）
 * - [G2c 加载/刷新/保存三处分流] 加载 if (mode === 'global') 分流 getGlobalRuntimeSettings vs
 *   getProfileRuntimeSettings；刷新 isGlobalMode 三元分流 refreshGlobalRuntimeModels vs
 *   refreshProfileRuntimeModels（注释含 /profiles/{id} 端点）；保存 if (isGlobalMode) 分流
 *   updateGlobalRuntimeSettings vs else 内 updateProfileRuntimeSettings（注释含 /profiles/{id}；
 *   端点字符串本体在 api/client.ts，由 X1 核 /api/v1/agents/…global-runtime-settings vs /api/v1/profiles/）
 * - [G2d 全局模式安全（终版锚点）] 占位 profile（const profile: ProfileSummary = isGlobalMode ? {…} :
 *   profileProp）含 id: '__global__' / agent: globalAgentKind / authKind: 'api_key' / isActiveDefault: false
 *   （修复渲染期 TypeError）；syncsEnabledModels 定义含 !isGlobalMode；profile.id 命中行必含
 *   refreshProfileRuntimeModels 或 updateProfileRuntimeSettings 且其上方 3 行内含 isGlobalMode、
 *   或位于 if (isGlobalMode) { 头 12 行内的 if/else 分流块（其间无其它 if( 头）；全文件
 *   profile.(authKind|agent|id|name|isActiveDefault) 命中逐处核：上方 3 行（含本行）出现
 *   isGlobalMode / __global__、或同行 ? await api./: await api. 惰性三元、或位于占位定义区内、
 *   否则必须是不含 api.* 调用的占位属性读（全局模式由占位兜底，绝不入 API 调用实参）
 * - [G3a ProfilesPage 收口] 含 全局运行配置 入口（⚙️ … 全局运行配置）、mode="global"、
 *   agent !== 'zcode' 过滤；isPiFamilyApiKey 定义含 authKind === 'api_key'；{!isPiFamily ? 隐藏
 *   单卡运行配置页签/⚙️；{!isPiFamilyApiKey ? ( 包裹「启用(设为默认)」按钮卡片视图与表格视图各 ≥1 处
 * - [G3b OverviewPage 收口] 同上集合（{!isPiFamily && 分组 ⚙️ 隐藏 + !isPiFamilyApiKey 包裹启用按钮）
 * - [G4a ProfileFormModal 极简模式覆盖 OMP] 提取 const isPiNativeSimpleMode = 起 8 行：同时含
 *   agent === 'pi' 与 agent === 'omp'、piNativeBuiltin === 'true'、PI_NATIVE_BUILTIN_IDS.has
 * - [G4b 绿色提示条] 含 不动老模型 的 JSX 行（±3 行窗）同时含 全局运行配置（提示改用全局入口选模型）
 * - [G5 隐私红线] git diff --unified=0 新增行（跳过 *.snap）+ 未跟踪新文件全文 + 本测试源码自身：
 *   零绝对家目录硬编码（needle 运行时拼接）
 * - [X1 client.ts 全局 API 面（非契约补充）] 三个全局 API 名齐全且端点模板含 /api/v1/agents/ +
 *   global-runtime-settings（刷新端点再含 /refresh-models）；三个 Profile* API 端点模板含 /api/v1/profiles/
 *   （证明 G2c 分流两分支端点物理不同源）
 * - [X2 types/api.ts 响应契约（非契约补充）] GlobalRuntimeSettingsResponse 接口 + maxEnabledModels: number
 *
 * 隔离红线（沿 test-stage048 头注释）：本测试为纯静态源码核验，不 import 任何 repo 模块
 * （零 HOME/HC_BIN 依赖，绝不 import server.mjs）；全程 mkdtempSync 隔离目录（仅作运行根，
 * 供收尾 fs.rmSync 演示清理）；git 一律 -C repo 根只读子进程调用（diff / diff --quiet /
 * ls-files --others，零写入零暂存）；绝不读写真实 ~/.pi / ~/.omp / ~/.kimi-code / ~/.agent-panel /
 * work/handoffs/** / .rotate*.lock；绝不重启服务、绝不碰 :7320、绝不对任何真实 hc 终端发命令；
 * 隐私 needle 一律运行时拼接（本文件自身零绝对家目录字面）；无子进程常驻，收尾 rmSync 清理。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const WEB_SRC = join(REPO_ROOT, 'agent-panel', 'web', 'src');
const AGENTS_TS = join(WEB_SRC, 'constants', 'agents.ts');
const VENDOR_REGISTRY_TS = join(WEB_SRC, 'constants', 'vendorRegistry.ts');
const INSTANCES_TSX = join(WEB_SRC, 'pages', 'InstancesPage.tsx');
const RUNTIME_MODAL_TSX = join(WEB_SRC, 'components', 'modals', 'RuntimeSettingsModal.tsx');
const PROFILE_FORM_TSX = join(WEB_SRC, 'components', 'modals', 'ProfileFormModal.tsx');
const PROFILES_PAGE_TSX = join(WEB_SRC, 'pages', 'ProfilesPage.tsx');
const OVERVIEW_PAGE_TSX = join(WEB_SRC, 'pages', 'OverviewPage.tsx');
const CLIENT_TS = join(WEB_SRC, 'api', 'client.ts');
const TYPES_API_TS = join(WEB_SRC, 'types', 'api.ts');

// 隔离运行根（静态核验亦遵守 mkdtempSync 红线；收尾 rmSync 清理）
const RUN = mkdtempSync(join(tmpdir(), 's049-s3-'));

// ---------------- 断言骨架（沿 test-stage048：逐项 PASS，失败不中断） ----------------

let passed = 0;
const failures = [];
async function check(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log(`PASS ${name}`);
  } catch (e) {
    failures.push(`${name}: ${e.message}`);
    console.log(`FAIL ${name}: ${e.message}`);
  }
}
const readText = (p) => readFileSync(p, 'utf8');
const linesOf = (src) => src.split('\n');

/** src 中 anchor 首次出现行号（1-based；未找到抛错）。 */
function lineOf(src, anchor, label = anchor) {
  const i = src.indexOf(anchor);
  assert.ok(i >= 0, `应含锚点 ${JSON.stringify(label)}`);
  return src.slice(0, i).split('\n').length;
}

/** 从 anchor 起取 n 行窗口文本。 */
function windowFrom(src, anchor, n, label = anchor) {
  const start = lineOf(src, anchor, label);
  return linesOf(src).slice(start - 1, start - 1 + n).join('\n');
}

/** 从含 anchor 的行向上取 k 行 + 该行自身的窗口文本（守卫回溯用）。 */
function windowAroundLine(lines, oneBasedLineNo, kAbove) {
  return lines.slice(Math.max(0, oneBasedLineNo - 1 - kAbove), oneBasedLineNo).join('\n');
}

/** profile.* 命中的 isGlobalMode 守卫判定：
 *  (a) 上方 3 行（含本行）出现 isGlobalMode / __global__；
 *  (b) 本行为 ? await api. / : await api. 惰性三元分支；
 *  (c) 位于 if (isGlobalMode) { 分流块内（头在上方 12 行内，头与命中行之间无其它 if( 分支头，
 *      防跨块误判——保存形态的 else 分支体距分支头 10 行）。 */
function isGuardedProfileHit(lines, oneBasedNo) {
  const line = lines[oneBasedNo - 1] ?? '';
  if (/isGlobalMode|__global__/.test(windowAroundLine(lines, oneBasedNo, 3))) return 'window';
  if (/\?\s*await api\.|:\s*await api\./.test(line)) return 'ternary-lazy';
  for (let i = oneBasedNo - 2; i >= Math.max(0, oneBasedNo - 13); i--) {
    const l = lines[i] ?? '';
    if (/^\s*if \(isGlobalMode\) \{$/.test(l)) return 'if-else-block';
    if (/\bif\s*\(/.test(l)) return null; // 中途出现其它分支头 → 不属于该分流块
  }
  return null;
}

/** 花括号配平：返回从 openIdx 的 { 起到配平 } 的块文本（范本 test-stage048 piBindingBlocks）。 */
function balancedBraceBlock(src, openIdx) {
  let depth = 0;
  for (let i = openIdx; i < src.length; i++) {
    if (src[i] === '{') depth += 1;
    else if (src[i] === '}') {
      depth -= 1;
      if (depth === 0) return src.slice(openIdx, i + 1);
    }
  }
  throw new Error(`花括号未闭合（idx=${openIdx}）`);
}

/** 提取全部 pi: { 绑定块（词边界起点，claude/codex/generic 块绝不混入；范本 test-stage048）。 */
function piBindingBlocks(src) {
  const blocks = [];
  const re = /(^|[^\w$])pi:\s*\{/g;
  let m;
  while ((m = re.exec(src)) !== null) {
    const open = src.indexOf('{', m.index);
    blocks.push(balancedBraceBlock(src, open));
    re.lastIndex = open; // 从 { 起继续（块内无嵌套 pi:）
  }
  return blocks;
}

/** 提取 anchor 之后到首个 endRe 命中行（不含）之间的文本。 */
function blockUntil(src, anchor, endRe, label = anchor) {
  const lines = linesOf(src);
  const start = lineOf(src, anchor, label);
  for (let i = start; i < lines.length; i++) {
    if (endRe.test(lines[i])) return { text: lines.slice(start - 1, i).join('\n'), endLine: i + 1 };
  }
  return { text: lines.slice(start - 1).join('\n'), endLine: lines.length };
}

// =====================================================================
console.log('==> [G1] ZCode / OpenCode 收口 + OpenCode Go 预设保全（静态源码核验）');

await check('G1a agents.ts：AGENT_ORDER 数组块零 zcode（含 pi/omp/opencode 正例）+ MAX_GLOBAL_ENABLED_MODELS = 10', () => {
  const src = readText(AGENTS_TS);
  const { text: orderBlock } = blockUntil(src, 'export const AGENT_ORDER: AgentKind[] = [', /^\];/);
  assert.ok(!orderBlock.includes("'zcode'"), 'AGENT_ORDER 可见平台列表不得再出现 zcode');
  for (const must of ["'pi'", "'omp'", "'opencode'"]) {
    assert.ok(orderBlock.includes(must), `AGENT_ORDER 应仍含 ${must}`);
  }
  assert.ok(/export const MAX_GLOBAL_ENABLED_MODELS = 10;/.test(src), 'MAX_GLOBAL_ENABLED_MODELS 应为 10（与后端同源硬上限）');
});

await check('G1b agents.ts：AGENTS.opencode 块 supportsApiPreset: false（且块内零 true 残留）', () => {
  const src = readText(AGENTS_TS);
  const lines = linesOf(src);
  const start = lineOf(src, '  opencode: {', 'AGENTS.opencode 块起点');
  let end = lines.length;
  for (let i = start; i < lines.length; i++) {
    if (/^  [a-z]+: \{/.test(lines[i]) || /^\};/.test(lines[i])) { end = i; break; }
  }
  const block = lines.slice(start - 1, end).join('\n');
  assert.ok(block.includes('supportsApiPreset: false'), 'opencode 块应含 supportsApiPreset: false');
  assert.ok(!block.includes('supportsApiPreset: true'), 'opencode 块不得残留 supportsApiPreset: true');
});

await check('G1c InstancesPage.tsx：SESSION_AGENTS 数组块零 zcode', () => {
  const src = readText(INSTANCES_TSX);
  const { text: block } = blockUntil(src, 'const SESSION_AGENTS: AgentKind[] = [', /^\];/);
  assert.ok(!block.includes("'zcode'"), 'SESSION_AGENTS 会话/切换列表不得再出现 zcode');
});

await check('G1d vendorRegistry.ts：providerId opencode-go 的 Pi 绑定块 piNativeBuiltin:true + piExclusiveProvider:false；OpenCode Go 条目与 /zen/go/v1 默认端点保全', () => {
  const src = readText(VENDOR_REGISTRY_TS);
  const hits = piBindingBlocks(src).filter((b) => b.includes("providerId: 'opencode-go'"));
  assert.ok(hits.length >= 1, `providerId 'opencode-go' 应至少出现在一个 Pi 绑定块中（实得 ${hits.length}）`);
  for (const b of hits) {
    assert.ok(b.includes('piNativeBuiltin: true'), `opencode-go Pi 绑定块应含 piNativeBuiltin: true（块=${b.slice(0, 160)}…）`);
    assert.ok(b.includes('piExclusiveProvider: false'), `opencode-go Pi 绑定块应含 piExclusiveProvider: false`);
  }
  assert.ok(src.includes('https://opencode.ai/zen/go/v1'), '应保留 OpenCode Go 默认端点 /zen/go/v1');
  assert.ok(src.includes("'OpenCode Go'"), '应保留 OpenCode Go 供应商条目');
});

await check('G1e vendorRegistry.ts 零触碰非回归：git diff --quiet 为真（049 零改动）', () => {
  const r = spawnSync('git', ['-C', REPO_ROOT, 'diff', '--quiet', '--', 'agent-panel/web/src/constants/vendorRegistry.ts'], { encoding: 'utf8' });
  assert.equal(r.status, 0, `vendorRegistry.ts 应零 diff（exit ${r.status}：${r.stderr?.slice(0, 120)}）`);
});

// =====================================================================
console.log('==> [G2] 全局运行配置弹窗形态：全局模式 / 硬上限 / optgroup / 不自动灌入 / 三处分流 / 全局安全');

await check('G2a RuntimeSettingsModal：mode/globalAgent props + MAX_GLOBAL_ENABLED_MODELS 引用 + <optgroup 分组 + 已启用模型（计数 + maxModelsReached 满额禁用 + 保存前超出上限拦截', () => {
  const src = readText(RUNTIME_MODAL_TSX);
  assert.ok(src.includes("mode?: 'profile' | 'global';"), "应含 props mode?: 'profile' | 'global'");
  assert.ok(src.includes("globalAgent?: 'pi' | 'omp';"), "应含 props globalAgent?: 'pi' | 'omp'");
  assert.ok(src.includes('MAX_GLOBAL_ENABLED_MODELS'), '应引用 MAX_GLOBAL_ENABLED_MODELS（缺省回落常量）');
  assert.ok(src.includes('<optgroup'), '候选下拉应含 <optgroup 按厂商分组');
  assert.ok(src.includes('groupAddableModelsByProvider'), '应含 groupAddableModelsByProvider 分组辅助');
  assert.ok(src.includes('已启用模型（'), '应含「已启用模型（X / 上限）」计数文案');
  assert.ok(src.includes('maxModelsReached'), '应含 maxModelsReached 满额标记');
  const guard = windowFrom(src, 'if (isGlobalMode && activeModels.length > maxEnabledModels) {', 6);
  assert.ok(guard.includes('超出上限'), '保存前应同步拦截超限（超出上限 toast）');
});

await check('G2b 「不自动灌入」守卫：maxEnabledModels in res 分支 enabledModels 原样回显（?? []）且零 listed', () => {
  const src = readText(RUNTIME_MODAL_TSX);
  const { text: branch } = blockUntil(src, "'maxEnabledModels' in res", /^\s*\} else if/m);
  assert.ok(branch.includes('enabledModels'), '全局分支应读 enabledModels');
  assert.ok(branch.includes('? [...s.enabledModels] : []'), 'activeModels 应 = 已保存 enabledModels 原样回显（空则空）');
  assert.ok(!branch.includes('listed'), '全局分支绝不自动灌入 availableModels（listed）');
  assert.ok(branch.includes('activeProviders'), '全局分支应回填 activeProviders');
  assert.ok(branch.includes('res.maxEnabledModels'), '全局分支应回填 maxEnabledModels 上限');
});

await check('G2c 加载/刷新/保存三处分流：全局分支走全局 API 名、单卡分支走 Profile API（刷新/保存注释含 /profiles/{id} 端点）', () => {
  const src = readText(RUNTIME_MODAL_TSX);
  // 加载：if (mode === 'global') 分流
  const loadAnchor = "if (mode === 'global') {";
  const loadIdx = src.indexOf(loadAnchor);
  assert.ok(loadIdx >= 0, '应含加载分流 if (mode === \'global\') {');
  const loadWin = src.slice(loadIdx, loadIdx + 300);
  const iGetGlobal = loadWin.indexOf('api.getGlobalRuntimeSettings(globalAgent');
  const iGetProfile = loadWin.indexOf('api.getProfileRuntimeSettings(profileProp');
  assert.ok(iGetGlobal >= 0, '加载全局分支应走 api.getGlobalRuntimeSettings');
  assert.ok(iGetProfile > iGetGlobal, '加载单卡分支应走 api.getProfileRuntimeSettings（else 分支）');
  assert.ok(loadWin.includes('} else {'), '加载应 if/else 物理分流');
  // 刷新：isGlobalMode 三元分流
  const refreshAnchor = 'const res = isGlobalMode';
  const refreshIdx = src.indexOf(refreshAnchor);
  assert.ok(refreshIdx >= 0, '应含刷新分流三元');
  const refreshWin = src.slice(Math.max(0, refreshIdx - 220), refreshIdx + 220);
  const iRefGlobal = refreshWin.indexOf('? await api.refreshGlobalRuntimeModels(');
  const iRefProfile = refreshWin.indexOf(': await api.refreshProfileRuntimeModels(profile.id)');
  assert.ok(iRefGlobal >= 0, '刷新全局分支应走 api.refreshGlobalRuntimeModels');
  assert.ok(iRefProfile > iRefGlobal, '刷新单卡分支应走 api.refreshProfileRuntimeModels（三元假分支）');
  assert.ok(refreshWin.includes('/profiles/{id}'), '刷新区注释应标注单卡端点 /profiles/{id}/runtime-settings/refresh-models');
  assert.ok(refreshWin.includes('/agents/{agent}'), '刷新区注释应标注全局端点 /agents/{agent}/global-runtime-settings/refresh-models');
  // 保存：if (isGlobalMode) 分流（else 内才允许 profile.id）
  const iUpdGlobal = src.indexOf('await api.updateGlobalRuntimeSettings(globalAgentKind, nextSettings);');
  assert.ok(iUpdGlobal >= 0, '保存全局分支应走 api.updateGlobalRuntimeSettings');
  const ifHeaderIdx = src.slice(0, iUpdGlobal).lastIndexOf('if (isGlobalMode) {');
  assert.ok(ifHeaderIdx >= 0, 'updateGlobalRuntimeSettings 应位于 if (isGlobalMode) { 分支内');
  const ifHeaderLine = src.slice(0, ifHeaderIdx).split('\n').length;
  const updGlobalLine = src.slice(0, iUpdGlobal).split('\n').length;
  assert.ok(updGlobalLine - ifHeaderLine <= 12, `分支头应在调用上方 12 行内（L${ifHeaderLine} → L${updGlobalLine}）`);
  const iUpdProfile = src.indexOf('await api.updateProfileRuntimeSettings(profile.id, nextSettings);', iUpdGlobal);
  assert.ok(iUpdProfile > iUpdGlobal, '保存单卡分支应在其后的 else 内走 api.updateProfileRuntimeSettings');
  const elseIdx = src.slice(0, iUpdProfile).lastIndexOf('} else {');
  assert.ok(elseIdx > iUpdGlobal, '保存应 if/else 物理分流（} else { 位于两调用之间）');
  const saveWin = src.slice(src.lastIndexOf('\n', ifHeaderIdx), iUpdProfile + 60);
  assert.ok(saveWin.includes('/profiles/{id}'), '保存区注释应标注「绝不调任何 /profiles/{id}/…」');
});

await check('G2d 全局模式安全（终版锚点）：占位 profile __global__（含 agent/authKind/isActiveDefault 占位）+ syncsEnabledModels !isGlobalMode + profile.id 双守卫 + 全文件 profile.* 命中扫描', () => {
  const src = readText(RUNTIME_MODAL_TSX);
  const lines = linesOf(src);
  // 占位 profile（渲染期 TypeError 修复锚点）
  const { text: phBlock } = blockUntil(src, 'const profile: ProfileSummary = isGlobalMode', /^\s*:\s*\(profileProp as ProfileSummary\);/);
  assert.ok(phBlock.includes("id: '__global__'"), '占位 profile 应含 id: __global__');
  assert.ok(phBlock.includes('agent: globalAgentKind'), '占位 profile.agent 应 = globalAgentKind');
  assert.ok(phBlock.includes("authKind: 'api_key'"), '占位 profile.authKind 应 = api_key');
  assert.ok(phBlock.includes('isActiveDefault: false'), '占位 profile.isActiveDefault 应 = false');
  // syncsEnabledModels 定义守卫
  const syncStart = lineOf(src, 'const syncsEnabledModels =', 'syncsEnabledModels 定义');
  const syncWin = lines.slice(syncStart - 1, syncStart + 2).join('\n');
  assert.ok(syncWin.includes('!isGlobalMode'), 'syncsEnabledModels 定义应含 !isGlobalMode（全局模式恒不回写单卡同步语义）');
  // profile.id 地板规则：必含 Profile API 名 + isGlobalMode 守卫（3 行内 或 if (isGlobalMode) 头 12 行内的 if/else 块）
  const idHits = [];
  lines.forEach((l, i) => { if (l.includes('profile.id')) idHits.push({ no: i + 1, line: l }); });
  assert.ok(idHits.length >= 2, `profile.id 命中应 ≥2（刷新+保存，实得 ${idHits.length}）`);
  for (const h of idHits) {
    assert.ok(
      /refreshProfileRuntimeModels|updateProfileRuntimeSettings/.test(h.line),
      `profile.id 命中行（L${h.no}）必含 refreshProfileRuntimeModels 或 updateProfileRuntimeSettings：${h.line.trim()}`,
    );
    const how = isGuardedProfileHit(lines, h.no);
    assert.ok(how, `profile.id 命中行（L${h.no}）应受 isGlobalMode 守卫（3 行内 / 惰性三元 / if (isGlobalMode) 分流块内，实得 ${how}）：${h.line.trim()}`);
  }
  // 全文件 profile.(authKind|agent|id|name|isActiveDefault) 命中逐处扫描
  const phStartIdx = src.indexOf('const profile: ProfileSummary = isGlobalMode');
  const phEndIdx = src.indexOf(': (profileProp as ProfileSummary);', phStartIdx);
  const re = /profile\.(authKind|agent|id|name|isActiveDefault)/g;
  let m;
  let guardedCount = 0;
  let placeholderCount = 0;
  let safeReadCount = 0;
  while ((m = re.exec(src)) !== null) {
    const no = src.slice(0, m.index).split('\n').length;
    const line = lines[no - 1] ?? '';
    if (isGuardedProfileHit(lines, no)) { guardedCount += 1; continue; }
    if (m.index >= phStartIdx && m.index <= phEndIdx) { placeholderCount += 1; continue; }
    // 非守卫命中：必须是占位属性读（本行零 api.* 调用——全局模式由占位兜底，绝不入 API 调用实参）
    assert.ok(
      !/\bapi\.[A-Za-z]+\(/.test(line),
      `profile.${m[1]} 命中（L${no}）无 isGlobalMode/__global__ 守卫且不得进入 API 调用实参：${line.trim()}`,
    );
    safeReadCount += 1;
  }
  assert.ok(guardedCount + placeholderCount + safeReadCount >= 10, `profile.* 命中扫描应覆盖全部命中（守卫=${guardedCount} 占位区内=${placeholderCount} 占位兜底读=${safeReadCount}）`);
});

// =====================================================================
console.log('==> [G3] 两页全局入口与 Pi/OMP 卡收口');

await check('G3a ProfilesPage：全局运行配置入口 + mode="global" + zcode 过滤 + isPiFamilyApiKey 定义(api_key) + {!isPiFamily 隐藏 + !isPiFamilyApiKey 包裹启用按钮（卡片/表格各≥1）', () => {
  const src = readText(PROFILES_PAGE_TSX);
  assert.ok(src.includes('全局运行配置'), '应含「全局运行配置」入口文案');
  assert.ok(/⚙️ \$\{AGENTS\[[^\]]+\]\.shortLabel\} 全局运行配置/.test(src), '应含「⚙️ <shortLabel> 全局运行配置」唯一入口');
  assert.ok(src.includes('mode="global"'), '应挂载 RuntimeSettingsModal 全局模式');
  assert.ok(src.includes("agent !== 'zcode'"), '应过滤隐藏 zcode 卡片');
  const defLine = src.split('\n').findIndex((l) => l.includes('const isPiFamilyApiKey ='));
  assert.ok(defLine >= 0, '应定义 isPiFamilyApiKey');
  const defWin = src.split('\n').slice(defLine, defLine + 2).join('\n');
  assert.ok(defWin.includes("authKind === 'api_key'"), 'isPiFamilyApiKey 定义应限定 authKind === api_key');
  assert.ok(src.includes('{!isPiFamily ? (') || src.includes('{!isPiFamily &&'), '应以 {!isPiFamily 隐藏单卡运行配置页签/⚙️');
  // {!isPiFamilyApiKey ? ( 包裹「启用(设为默认)」：卡片视图与表格视图各 ≥1 处
  const lines = linesOf(src);
  const wraps = [];
  lines.forEach((l, i) => {
    if (l.includes('{!isPiFamilyApiKey ? (')) {
      const win = lines.slice(i, i + 30).join('\n');
      if (win.includes('启用(设为默认)')) wraps.push(i + 1);
    }
  });
  assert.ok(wraps.length >= 2, `{!isPiFamilyApiKey ? ( 包裹「启用(设为默认)」应卡片视图与表格视图各 ≥1 处（实得 ${wraps.length} 处：L${wraps.join(', L')}）`);
  assert.ok(wraps[wraps.length - 1] - wraps[0] >= 100, `两处包裹应分属卡片/表格两个视图区（间距 ${wraps[wraps.length - 1] - wraps[0]} 行）`);
});

await check('G3b OverviewPage：全局运行配置入口 + mode="global" + zcode 过滤 + isPiFamilyApiKey 定义(api_key) + {!isPiFamily 隐藏 + !isPiFamilyApiKey 包裹启用按钮', () => {
  const src = readText(OVERVIEW_PAGE_TSX);
  assert.ok(src.includes('全局运行配置'), '应含「全局运行配置」入口文案');
  assert.ok(/⚙️ \$\{AGENTS\[[^\]]+\]\.shortLabel\} 全局运行配置/.test(src), '应含「⚙️ <shortLabel> 全局运行配置」分组标题入口');
  assert.ok(src.includes('mode="global"'), '应挂载 RuntimeSettingsModal 全局模式');
  assert.ok(src.includes("agent !== 'zcode'"), '应过滤隐藏 zcode 卡片');
  const defLine = src.split('\n').findIndex((l) => l.includes('const isPiFamilyApiKey ='));
  assert.ok(defLine >= 0, '应定义 isPiFamilyApiKey');
  const defWin = src.split('\n').slice(defLine, defLine + 2).join('\n');
  assert.ok(defWin.includes("authKind === 'api_key'"), 'isPiFamilyApiKey 定义应限定 authKind === api_key');
  assert.ok(src.includes('{!isPiFamily ? (') || src.includes('{!isPiFamily &&'), '应以 {!isPiFamily 隐藏单卡 ⚙️ 入口');
  const lines = linesOf(src);
  const wraps = [];
  lines.forEach((l, i) => {
    if (l.includes('{!isPiFamilyApiKey ? (')) {
      const win = lines.slice(i, i + 30).join('\n');
      if (win.includes('启用(设为默认)')) wraps.push(i + 1);
    }
  });
  assert.ok(wraps.length >= 1, `{!isPiFamilyApiKey ? ( 应包裹「启用(设为默认)」按钮（实得 ${wraps.length} 处）`);
});

// =====================================================================
console.log('==> [G4] 极简模式覆盖 OMP + 绿色提示条');

await check('G4a ProfileFormModal：isPiNativeSimpleMode 定义 8 行窗同时覆盖 pi/omp + piNativeBuiltin === true + PI_NATIVE_BUILTIN_IDS.has', () => {
  const src = readText(PROFILE_FORM_TSX);
  const win = windowFrom(src, 'const isPiNativeSimpleMode =', 8);
  assert.ok(win.includes("agent === 'pi'"), 'isPiNativeSimpleMode 应含 agent === pi');
  assert.ok(win.includes("agent === 'omp'"), 'isPiNativeSimpleMode 应覆盖 agent === omp（049）');
  assert.ok(win.includes("piNativeBuiltin === 'true'"), 'isPiNativeSimpleMode 应含 piNativeBuiltin === true 守门');
  assert.ok(win.includes('PI_NATIVE_BUILTIN_IDS.has'), 'isPiNativeSimpleMode 应含 PI_NATIVE_BUILTIN_IDS.has 守门');
});

await check('G4b ProfileFormModal：绿色提示条（不动老模型）同 JSX 块含「全局运行配置」指引', () => {
  const src = readText(PROFILE_FORM_TSX);
  const lines = linesOf(src);
  const i = lines.findIndex((l) => l.includes('不动老模型'));
  assert.ok(i >= 0, '应含「不动老模型」绿色提示');
  const win = lines.slice(Math.max(0, i - 3), i + 4).join('\n');
  assert.ok(win.includes('全局运行配置'), '绿色提示应指引到顶部「全局运行配置」手动添加模型');
  assert.ok(win.includes('只需填 API Key'), '绿色提示应含「只需填 API Key，保存后自动生效」');
});

// =====================================================================
console.log('==> [G5] 隐私红线自检（needle 运行时拼接）');

await check('G5 隐私红线：git diff 新增行（排除 *.snap）+ 未跟踪新文件全文 + 本测试源码 零绝对家目录硬编码', () => {
  const needle = `/home/${'alex'}`; // 运行时拼 needle，避免本文件自身字面出现该绝对路径
  const diff = spawnSync('git', ['-C', REPO_ROOT, 'diff', '--unified=0'], { encoding: 'utf8' });
  assert.equal(diff.status, 0, `git diff 应 exit 0（stderr: ${diff.stderr?.slice(0, 120)}）`);
  let addedLines = 0;
  let currentFile = '';
  let skippedSnap = false;
  for (const line of diff.stdout.split('\n')) {
    const h = /^\+\+\+ b\/(.+)$/.exec(line);
    if (h) { currentFile = h[1]; continue; }
    if (currentFile.endsWith('.snap')) { skippedSnap = true; continue; }
    if (line.startsWith('+') && !line.startsWith('+++')) {
      addedLines += 1;
      assert.ok(!line.includes(needle), `git diff 新增行含隐私硬编码（${currentFile}）：${line.slice(0, 120)}`);
    }
  }
  const untracked = spawnSync('git', ['-C', REPO_ROOT, 'ls-files', '--others', '--exclude-standard'], { encoding: 'utf8' });
  assert.equal(untracked.status, 0, 'git ls-files --others 应 exit 0');
  const untrackedFiles = untracked.stdout.split('\n').filter(Boolean);
  for (const f of untrackedFiles) {
    const content = readFileSync(join(REPO_ROOT, f), 'utf8');
    assert.ok(!content.includes(needle), `未跟踪新文件 ${f} 含隐私硬编码`);
  }
  const self = readFileSync(fileURLToPath(import.meta.url), 'utf8');
  assert.ok(!self.includes(needle), '本测试源码零绝对家目录硬编码（needle 运行时拼接）');
  console.log(`  · G5 扫描范围：diff 新增 ${addedLines} 行${skippedSnap ? '（含 *.snap 跳过）' : ''} + 未跟踪 ${untrackedFiles.length} 文件（含本测试）`);
});

// =====================================================================
console.log('==> [X1/X2] 非契约补充：client.ts 全局 API 端点面 + types/api.ts 响应契约');

await check('X1 client.ts：三个全局 API 名齐全且端点含 /api/v1/agents/ + global-runtime-settings（刷新含 /refresh-models）；三个 Profile* API 端点含 /api/v1/profiles/（分流两分支端点不同源）', () => {
  const src = readText(CLIENT_TS);
  const globalApis = ['getGlobalRuntimeSettings', 'updateGlobalRuntimeSettings', 'refreshGlobalRuntimeModels'];
  for (const name of globalApis) {
    const i = src.indexOf(`${name}(`);
    assert.ok(i >= 0, `应含全局 API ${name}`);
    const tick = src.indexOf('`', i);
    assert.ok(tick >= 0 && tick - i < 600, `${name} 应有端点模板串`);
    const endpoint = src.slice(tick, src.indexOf('`', tick + 1) + 1);
    assert.ok(endpoint.includes('/api/v1/agents/'), `${name} 端点应含 /api/v1/agents/：${endpoint.trim()}`);
    assert.ok(endpoint.includes('global-runtime-settings'), `${name} 端点应含 global-runtime-settings：${endpoint.trim()}`);
    if (name === 'refreshGlobalRuntimeModels') {
      assert.ok(endpoint.includes('/refresh-models'), `${name} 端点应含 /refresh-models：${endpoint.trim()}`);
    }
  }
  const profileApis = ['getProfileRuntimeSettings', 'updateProfileRuntimeSettings', 'refreshProfileRuntimeModels'];
  for (const name of profileApis) {
    const i = src.indexOf(`${name}(`);
    assert.ok(i >= 0, `应含单卡 API ${name}`);
    const tick = src.indexOf('`', i);
    assert.ok(tick >= 0 && tick - i < 600, `${name} 应有端点模板串`);
    const endpoint = src.slice(tick, src.indexOf('`', tick + 1) + 1);
    assert.ok(endpoint.includes('/api/v1/profiles/'), `${name} 端点应含 /api/v1/profiles/：${endpoint.trim()}`);
  }
});

await check('X2 types/api.ts：GlobalRuntimeSettingsResponse 接口 + maxEnabledModels: number 字段', () => {
  const src = readText(TYPES_API_TS);
  assert.ok(src.includes('export interface GlobalRuntimeSettingsResponse'), '应含 GlobalRuntimeSettingsResponse 接口');
  const iFace = src.indexOf('export interface GlobalRuntimeSettingsResponse');
  const block = balancedBraceBlock(src, src.indexOf('{', iFace));
  assert.ok(block.includes('runtimeSettings'), '响应接口应含 runtimeSettings');
  assert.ok(block.includes('availableModels'), '响应接口应含 availableModels');
  assert.ok(block.includes('capabilities'), '响应接口应含 capabilities');
  assert.ok(block.includes('activeProviders'), '响应接口应含 activeProviders');
  assert.ok(block.includes('maxEnabledModels: number'), '响应接口应含 maxEnabledModels: number');
});

// ---------------- 收尾：汇总横幅 + 隔离目录清理 ----------------

const total = passed + failures.length;
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
if (failures.length > 0) {
  console.log(`STAGE_049_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_049_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，纯静态核验零进程残留）`);
