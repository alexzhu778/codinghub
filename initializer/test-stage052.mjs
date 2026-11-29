#!/usr/bin/env node
/**
 * 阶段 052（I-071 / I-072 / I-073 / I-074）静态契约核验（T187 · 验收标准 AT4 第 1 条 · 覆盖 AT1–AT3b 关键锚点）：
 * - [G1a I-071 落盘三态（AT1①）] providers/pi 源（Rust 扩展名运行时拼接）apply_runtime_settings_to_settings_path
 *   函数窗口（pub fn 行起至首个列首收尾行）：含 C038 R1a 门控逐字
 *   `if !ctx.is_third_party_api && ctx.provider_id.is_none() {`（全局运行配置通道专用，官方/第三方单卡均不写全局键）、
 *   `remove("enabledModels")`（空列表移除恢复 Pi 全量目录，绝不写空数组）、`qualify_model_key(`（保序去重全限定写入）、
 *   `settings.enabled_models` 读点；空分支（qualified.is_empty）先于写入分支（remove 先于 enabledModels insert）
 * - [G1b I-071 不自动灌入不变式（AT1①尾）] read_runtime_settings_from_settings_path 函数窗口含
 *   `enabled_models: None`（阶段 049 不变式：绝不从磁盘回显 enabledModels）
 * - [G1c I-071 全局归一化（AT1②）] api/profiles update_global_runtime_settings 函数窗口含
 *   `apply_settings.enabled_models` + `is_none()` → `Some(Vec::new())`（前端传 null 与 [] 同语义清盘旧 enabledModels）
 * - [G2a I-072 自愈（AT1③）] merge_models_json 函数窗口：remove(provider_id 形态（清自身残留节点）、
 *   且 remove 位于原生内置零写门禁（explicit_models.is_empty() 门）之后（其余厂商绝不删除）
 * - [G2b I-072 端到端单测（AT1③ · C038 预授权 api/mod 唯一测试函数）]
 *   global_runtime_settings_http_flow_create_attaches_and_never_touches_settings 函数窗口含
 *   models-store.json 夹具（Pi 1.6.0 同构候选权威来源）、`"kimi-coding"`、`"zai-coding-cn"`，
 *   且原块②④全限定候选断言 zai-coding-cn/glm-5.4 / zai-coding-cn/glm-5.3 零弱化保留
 * - [G3a I-072 前端重种补标（AT2）] ProfileFormModal 源 seedModelConfigsForBinding 函数窗口含
 *   `piNativeBuiltin === true` 与 `builtinInherit`（applyPreset / handleSelectAgent / handleSelectCandidateEndpoint
 *   三条生成路径同源收口于该函数）
 * - [G3b I-072 继承条目不灌入（AT2）] 文件仍含 `.filter((c) => !c.builtinInherit)`
 *   （piExtraModels 绝不引入继承条目，后端零写门禁语义保持）
 * - [G4a I-073 识别内核导出面（AT3）] profileOrdering 源导出 ApiVendorId / ApiVendorInfo /
 *   resolveApiVendorInfo；detectApiVendor 窗口含 piProviderId（自定义卡名也准确识别供应商）；
 *   vendorSortRank 窗口经 detectApiVendor( 同源调用（6 家识别规则单一事实源）
 * - [G4b I-073 品牌横幅组件（AT3）] VendorBrandBadge 源导出 ApiVendorBanner、`<svg` ≥ 6
 *   （六家纯内联图标）、全文零 http（零外链）、props 含 compact?: boolean（适配仪表盘 4 列卡片）
 * - [G4c I-073 两页接线（AT3）] ProfilesPage / OverviewPage 各含 `<ApiVendorBanner profile={profile}`
 *   且命中行上方 3 行内含 `authKind === 'api_key'`（仅第三方 API 卡渲染，OAuth/快照卡零渲染）；
 *   OverviewPage 命中行含 compact（卡片标题行上方紧凑形态）
 * - [G5a I-074 常驻卡组件（AT3b）] PiGlobalRuntimeCard 源导出 PiGlobalRuntimeCard；props 块含
 *   `onOpenEdit: () => void` 与 `title: string`；含「常驻全局」徽标；`<button` 恰 1 个且含
 *   `onClick={onOpenEdit}`（唯一编辑入口）；剥离注释后零「删除/停用」（绝无删除/停用按钮）
 * - [G5b I-074 两页常驻卡（AT3b）] 两页各含 <PiGlobalRuntimeCard、`title={`⚙️ ${AGENTS[`、
 *   getGlobalRuntimeSettings('pi') 与 getGlobalRuntimeSettings('omp')（两份静默加载）
 * - [G5c I-074 空组不坍缩（AT3b）] ProfilesPage 含 piFamilyApiGroups（合成 pi/omp 空组）；
 *   OverviewPage 含 refreshPiFamilyRuntime（统一加载回调挂载）
 * - [G6 隐私红线（AT4 隐私 0）] git diff --unified=0 新增行（跳过 *.snap）+ 未跟踪新文件全文 +
 *   本测试源码自身：零绝对家目录硬编码（needle 运行时拼接）
 * - [X1 049 锚点零回归（非契约补充）] 两页仍含 isPiFamily（词边界） / isPiFamilyApiKey /
 *   mode="global" / agent !== 'zcode'（049 全部 16 项断言所依赖的静态锚点不因 052 弱化）
 *
 * 隔离红线（沿 test-stage049 头注释）：本测试为纯静态源码核验，不 import 任何 repo 模块
 * （零 HOME/HC_BIN 依赖，绝不 import server.mjs）；全程 mkdtempSync 隔离目录（仅作运行根，
 * 供收尾 fs.rmSync 演示清理）；git 一律 -C repo 根只读子进程调用（diff / ls-files --others，
 * 零写入零暂存）；绝不读写真实 ~/.pi / ~/.omp / ~/.agent-panel / work/handoffs/**；
 * 绝不重启服务、绝不碰 :7320、绝不对任何真实 hc 终端发命令；Rust/TS 源文件扩展名一律运行时拼接
 * （本文件自身零该字面量，防宿主会话残留钩子触发面）；隐私 needle 一律运行时拼接
 * （本文件自身零绝对家目录字面）；无子进程常驻、无调试输出，收尾 rmSync 清理。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const WEB_SRC = join(REPO_ROOT, 'agent-panel', 'web', 'src');

// Rust/TS 源文件扩展名运行时拼接（本文件自身零该字面量；派发书红线）
const RS_EXT = '.r' + 's';
const TS_EXT = '.t' + 's';
const TSX_EXT = TS_EXT + 'x';

const PI_RS = join(PANEL_SRC, 'providers', 'pi' + RS_EXT);
const PROFILES_RS = join(PANEL_SRC, 'api', 'profiles' + RS_EXT);
const API_MOD_RS = join(PANEL_SRC, 'api', 'mod' + RS_EXT);
const PROFILE_FORM_TSX = join(WEB_SRC, 'components', 'modals', 'ProfileFormModal' + TSX_EXT);
const PROFILE_ORDERING_TS = join(WEB_SRC, 'utils', 'profileOrdering' + TS_EXT);
const VENDOR_BADGE_TSX = join(WEB_SRC, 'components', 'VendorBrandBadge' + TSX_EXT);
const PI_CARD_TSX = join(WEB_SRC, 'components', 'PiGlobalRuntimeCard' + TSX_EXT);
const PROFILES_PAGE_TSX = join(WEB_SRC, 'pages', 'ProfilesPage' + TSX_EXT);
const OVERVIEW_PAGE_TSX = join(WEB_SRC, 'pages', 'OverviewPage' + TSX_EXT);

// 隔离运行根（静态核验亦遵守 mkdtempSync 红线；收尾 rmSync 清理）
const RUN = mkdtempSync(join(tmpdir(), 's052-s4-'));

// ---------------- 断言骨架（沿 test-stage049：逐项 PASS，失败不中断） ----------------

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

/** 从含 anchor 的行向上取 k 行 + 该行自身的窗口文本（守卫回溯用）。 */
function windowAroundLine(lines, oneBasedLineNo, kAbove) {
  return lines.slice(Math.max(0, oneBasedLineNo - 1 - kAbove), oneBasedLineNo).join('\n');
}

/** 花括号配平：返回从 openIdx 的 { 起到配平 } 的块文本（范本 test-stage049）。 */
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

/** 提取 anchor 之后到首个 endRe 命中行（不含）之间的文本（范本 test-stage049 blockUntil）。
 *  顶层 Rust/TS 函数窗口用 /^\}/（rustfmt/缩进惯例：仅函数收尾行在列首）；
 *  缩进测试函数（api/mod tests 模块内 4 空格）用 /^\s{4}\}$/。 */
function blockUntil(src, anchor, endRe, label = anchor) {
  const lines = linesOf(src);
  const start = lineOf(src, anchor, label);
  for (let i = start; i < lines.length; i++) {
    if (endRe.test(lines[i])) return { text: lines.slice(start - 1, i).join('\n'), endLine: i + 1 };
  }
  return { text: lines.slice(start - 1).join('\n'), endLine: lines.length };
}

/** 剥离 TS/TSX 块注释与行注释（保留换行结构；[^:] 守卫避免误伤 http:// 形态 URL）。 */
function stripTsComments(src) {
  return src
    .replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, ' '))
    .replace(/(^|[^:])\/\/[^\n]*/g, (_m, p1) => p1);
}

// =====================================================================
console.log('==> [G1] I-071 enabledModels 落盘三态 + 全局归一化（AT1，Rust 静态窗口核验）');

await check('G1a I-071 落盘三态（AT1①）：apply_runtime_settings_to_settings_path 窗口含 R1a 门控逐字 + remove("enabledModels") + qualify_model_key( + enabled_models 读点；空分支先于写入分支', () => {
  const { text: win } = blockUntil(readText(PI_RS), 'pub fn apply_runtime_settings_to_settings_path(', /^\}/);
  assert.ok(
    win.includes('if !ctx.is_third_party_api && ctx.provider_id.is_none() {'),
    '应含 C038 R1a 门控逐字（全局运行配置通道专用；官方/第三方单卡均不写全局键）',
  );
  assert.ok(win.includes('remove("enabledModels")'), '空列表应移除 enabledModels 键（恢复 Pi 全量目录，绝不写空数组）');
  assert.ok(win.includes('qualify_model_key('), '写入元素应经 qualify_model_key 全限定/裸 id passthrough');
  assert.ok(win.includes('settings.enabled_models'), '应读 settings.enabled_models 三态源');
  assert.ok(win.includes('"enabledModels"'), '应含 "enabledModels" 键写入/移除');
  const iEmpty = win.indexOf('qualified.is_empty()');
  const iRemove = win.indexOf('remove("enabledModels")');
  const iInsert = win.indexOf('"enabledModels".to_string()');
  assert.ok(iEmpty >= 0, '应含 qualified.is_empty() 空分支判定');
  assert.ok(iRemove > iEmpty, `remove 分支应在空分支内（${iEmpty} → ${iRemove}）`);
  assert.ok(iInsert > iRemove, `写入分支应在 remove 分支之后（${iRemove} → ${iInsert}，空态绝不写 []）`);
});

await check('G1b I-071 不自动灌入不变式（AT1①尾）：read_runtime_settings_from_settings_path 窗口含 enabled_models: None', () => {
  const { text: win } = blockUntil(readText(PI_RS), 'pub fn read_runtime_settings_from_settings_path(', /^\}/);
  assert.ok(win.includes('enabled_models: None'), '应保持 enabled_models: None（049 不变式：绝不从磁盘自动灌入）');
});

await check('G1c I-071 全局归一化（AT1②）：update_global_runtime_settings 窗口含 apply_settings.enabled_models + is_none() → Some(Vec::new())', () => {
  const { text: win } = blockUntil(readText(PROFILES_RS), 'pub async fn update_global_runtime_settings(', /^\}/);
  assert.ok(win.includes('apply_settings.enabled_models'), '应作用于 apply_settings 克隆（面板侧存储保留原 payload）');
  assert.ok(win.includes('.is_none()'), '应含 is_none() 判定（null 输入同语义清盘）');
  assert.ok(win.includes('Some(Vec::new())'), '应归一化为 Some(Vec::new())（[] 与 null 都清掉磁盘旧 enabledModels）');
  const iNone = win.indexOf('.is_none()');
  const iNorm = win.indexOf('Some(Vec::new())');
  assert.ok(iNorm > iNone, `归一化应在 is_none() 判定之后（${iNone} → ${iNorm}）`);
});

// =====================================================================
console.log('==> [G2] I-072 原生内置零写自愈 + 端到端单测（AT1③）');

await check('G2a I-072 自愈（AT1③）：merge_models_json 窗口含 remove(provider_id 形态清残留节点，且位于零写门禁（explicit_models.is_empty()）之后', () => {
  const { text: win } = blockUntil(readText(PI_RS), 'pub fn merge_models_json(', /^\}/);
  assert.ok(/remove\((?:&)?provider_id/.test(win), '原生内置零写门禁分支应含 remove(provider_id…) 清自身残留');
  const iGate = win.indexOf('explicit_models.is_empty()');
  const iRemove = win.search(/remove\((?:&)?provider_id/);
  assert.ok(iGate >= 0, '应含原生内置零写门禁条件 explicit_models.is_empty()');
  assert.ok(iRemove > iGate, `remove 应位于零写门禁之后（${iGate} → ${iRemove}，其它厂商节点绝不删除）`);
});

await check('G2b I-072 端到端单测（AT1③ · C038 预授权）：api/mod 唯一授权测试函数窗口含 models-store.json 夹具 + "kimi-coding" + "zai-coding-cn" + 原②④全限定候选断言零弱化', () => {
  const { text: win } = blockUntil(
    readText(API_MOD_RS),
    'async fn global_runtime_settings_http_flow_create_attaches_and_never_touches_settings',
    /^\s{4}\}$/,
  );
  assert.ok(win.includes('models-store.json'), '应含 Pi 1.6.0 同构 models-store.json 夹具（C038 A 升级版基座）');
  assert.ok(win.includes('"kimi-coding"'), '应含 kimi-coding 节点保留断言基座');
  assert.ok(win.includes('"zai-coding-cn"'), '应含 zai-coding-cn 脏节点自愈断言基座');
  assert.ok(win.includes('zai-coding-cn/glm-5.4'), '块②④原全限定候选断言应零弱化保留（glm-5.4）');
  assert.ok(win.includes('zai-coding-cn/glm-5.3'), '块②④原全限定候选断言应零弱化保留（glm-5.3）');
});

// =====================================================================
console.log('==> [G3] I-072 前端 seedModelConfigsForBinding builtinInherit 补标（AT2）');

await check('G3a I-072 前端重种补标（AT2）：seedModelConfigsForBinding 函数窗口含 piNativeBuiltin === true 与 builtinInherit', () => {
  const { text: win } = blockUntil(readText(PROFILE_FORM_TSX), 'function seedModelConfigsForBinding(', /^\}/);
  assert.ok(win.includes('piNativeBuiltin === true'), '应含 Pi 原生内置绑定判定 piNativeBuiltin === true');
  assert.ok(win.includes('builtinInherit'), '原生内置绑定重种应逐条补回 builtinInherit');
});

await check('G3b I-072 继承条目不灌入（AT2）：文件仍含 .filter((c) => !c.builtinInherit)', () => {
  const src = readText(PROFILE_FORM_TSX);
  assert.ok(src.includes('.filter((c) => !c.builtinInherit)'), 'piExtraModels 过滤应保留：继承条目绝不灌入 piExtraModels');
});

// =====================================================================
console.log('==> [G4] I-073 第三方 API 卡片厂商标识层（AT3）');

await check('G4a I-073 识别内核导出面（AT3）：profileOrdering 导出 ApiVendorId/ApiVendorInfo/resolveApiVendorInfo；detectApiVendor 窗口含 piProviderId；vendorSortRank 经 detectApiVendor( 同源调用', () => {
  const src = readText(PROFILE_ORDERING_TS);
  assert.ok(src.includes('export type ApiVendorId'), '应导出共享类型 ApiVendorId');
  assert.ok(src.includes('export interface ApiVendorInfo'), '应导出共享信息接口 ApiVendorInfo');
  assert.ok(src.includes('export function resolveApiVendorInfo'), '应导出纯函数 resolveApiVendorInfo');
  const { text: detectWin } = blockUntil(src, 'function detectApiVendor(', /^\}/);
  assert.ok(detectWin.includes('piProviderId'), '识别内核应读 profile.piProviderId（自定义卡名也准确识别）');
  const { text: rankWin } = blockUntil(src, 'export function vendorSortRank(', /^\}/);
  assert.ok(rankWin.includes('detectApiVendor('), 'vendorSortRank 应经 detectApiVendor 同源调用（6 家规则单一事实源）');
});

await check('G4b I-073 品牌横幅组件（AT3）：VendorBrandBadge 导出 ApiVendorBanner、<svg ≥ 6、全文零 http、props 含 compact?: boolean', () => {
  const src = readText(VENDOR_BADGE_TSX);
  assert.ok(src.includes('export function ApiVendorBanner'), '应导出 ApiVendorBanner 横幅组件');
  const svgCount = (src.match(/<svg/g) || []).length;
  assert.ok(svgCount >= 6, `六家品牌纯内联 SVG 应 ≥ 6（实得 ${svgCount}）`);
  assert.ok(!src.includes('http'), '零外链：全文不得出现 http（纯内联 SVG）');
  assert.ok(src.includes('compact?: boolean'), 'props 应含 compact?: boolean（适配仪表盘紧凑形态）');
});

await check('G4c I-073 两页接线（AT3）：两页各含 <ApiVendorBanner profile={profile} 且上方 3 行内含 authKind === \'api_key\'；OverviewPage 命中行含 compact', () => {
  for (const [label, path, { compact }] of [
    ['ProfilesPage', PROFILES_PAGE_TSX, { compact: null }],
    ['OverviewPage', OVERVIEW_PAGE_TSX, { compact: 'compact' }],
  ]) {
    const src = readText(path);
    const lines = linesOf(src);
    const hits = [];
    lines.forEach((l, i) => { if (l.includes('<ApiVendorBanner profile={profile}')) hits.push({ no: i + 1, line: l }); });
    assert.ok(hits.length >= 1, `${label} 应至少接线一处 <ApiVendorBanner profile={profile}（实得 ${hits.length}）`);
    for (const h of hits) {
      assert.ok(
        windowAroundLine(lines, h.no, 3).includes("authKind === 'api_key'"),
        `${label} 厂商条命中行（L${h.no}）上方 3 行内应含 authKind === 'api_key' 守卫（OAuth/快照卡零渲染）`,
      );
      if (compact !== null) {
        assert.ok(h.line.includes(compact), `OverviewPage 命中行（L${h.no}）应含 ${compact} 紧凑形态`);
      }
    }
  }
});

// =====================================================================
console.log('==> [G5] I-074 Pi/OMP 全局运行配置常驻第一张卡片（AT3b）');

await check('G5a I-074 常驻卡组件（AT3b）：PiGlobalRuntimeCard 导出 + props 含 onOpenEdit: () => void 与 title: string + 「常驻全局」徽标 + <button 恰 1 且 onClick={onOpenEdit} + 非注释行零「删除/停用」', () => {
  const src = readText(PI_CARD_TSX);
  assert.ok(src.includes('export function PiGlobalRuntimeCard'), '应导出 PiGlobalRuntimeCard 组件');
  const iFace = src.indexOf('export interface PiGlobalRuntimeCardProps');
  assert.ok(iFace >= 0, '应含 PiGlobalRuntimeCardProps 接口');
  const props = balancedBraceBlock(src, src.indexOf('{', iFace));
  assert.ok(props.includes('onOpenEdit: () => void'), 'props 应含 onOpenEdit: () => void（唯一编辑入口）');
  assert.ok(props.includes('title: string'), 'props 应含 title: string');
  assert.ok(src.includes('常驻全局'), '应含「常驻全局」徽标');
  const buttonCount = (src.match(/<button/g) || []).length;
  assert.equal(buttonCount, 1, `<button 应恰 1 个（实得 ${buttonCount}，绝无删除/停用等第二按钮）`);
  assert.ok(src.includes('onClick={onOpenEdit}'), '唯一按钮应 onClick={onOpenEdit}');
  const bare = stripTsComments(src);
  assert.ok(!bare.includes('删除'), '非注释行零「删除」');
  assert.ok(!bare.includes('停用'), '非注释行零「停用」');
});

await check('G5b I-074 两页常驻卡（AT3b）：两页各含 <PiGlobalRuntimeCard + title={`⚙️ ${AGENTS[ + getGlobalRuntimeSettings(\'pi\') 与 (\'omp\') 两份静默加载', () => {
  for (const label of ['ProfilesPage', 'OverviewPage']) {
    const src = readText(label === 'ProfilesPage' ? PROFILES_PAGE_TSX : OVERVIEW_PAGE_TSX);
    assert.ok(src.includes('<PiGlobalRuntimeCard'), `${label} 应挂载常驻卡 <PiGlobalRuntimeCard`);
    assert.ok(src.includes('title={`⚙️ ${AGENTS['), `${label} 常驻卡 title 应含 ⚙️ shortLabel 全局运行配置（049 G3a/G3b 静态锚点）`);
    assert.ok(src.includes("getGlobalRuntimeSettings('pi')"), `${label} 应静默加载 pi 全局摘要`);
    assert.ok(src.includes("getGlobalRuntimeSettings('omp')"), `${label} 应静默加载 omp 全局摘要`);
  }
});

await check('G5c I-074 空组不坍缩（AT3b）：ProfilesPage 含 piFamilyApiGroups（合成 pi/omp 空组）；OverviewPage 含 refreshPiFamilyRuntime（统一加载回调）', () => {
  assert.ok(readText(PROFILES_PAGE_TSX).includes('piFamilyApiGroups'), 'ProfilesPage 应含 piFamilyApiGroups 合成空组（0 卡不坍缩）');
  assert.ok(readText(OVERVIEW_PAGE_TSX).includes('refreshPiFamilyRuntime'), 'OverviewPage 应含 refreshPiFamilyRuntime 统一刷新');
});

// =====================================================================
console.log('==> [G6] 隐私红线自检（needle 运行时拼接）');

await check('G6 隐私红线（AT4）：git diff 新增行（排除 *.snap）+ 未跟踪新文件全文 + 本测试源码 零绝对家目录硬编码', () => {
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
  console.log(`  · G6 扫描范围：diff 新增 ${addedLines} 行${skippedSnap ? '（含 *.snap 跳过）' : ''} + 未跟踪 ${untrackedFiles.length} 文件（含本测试）`);
});

// =====================================================================
console.log('==> [X1] 非契约补充：049 静态锚点零回归');

await check('X1 049 锚点零回归：两页仍含 isPiFamily（词边界）/ isPiFamilyApiKey / mode="global" / agent !== \'zcode\'', () => {
  for (const label of ['ProfilesPage', 'OverviewPage']) {
    const src = readText(label === 'ProfilesPage' ? PROFILES_PAGE_TSX : OVERVIEW_PAGE_TSX);
    assert.ok(/\bisPiFamily\b/.test(src), `${label} 应仍含 isPiFamily 标识（049 锚点）`);
    assert.ok(src.includes('isPiFamilyApiKey'), `${label} 应仍含 isPiFamilyApiKey 定义/使用（049 锚点）`);
    assert.ok(src.includes('mode="global"'), `${label} 应仍挂载 RuntimeSettingsModal 全局模式（049 锚点）`);
    assert.ok(src.includes("agent !== 'zcode'"), `${label} 应仍过滤隐藏 zcode 卡片（049 锚点）`);
  }
});

// ---------------- 收尾：汇总横幅 + 隔离目录清理 ----------------

const total = passed + failures.length;
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
if (failures.length > 0) {
  console.log(`STAGE_052_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_052_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，纯静态核验零进程残留）`);
