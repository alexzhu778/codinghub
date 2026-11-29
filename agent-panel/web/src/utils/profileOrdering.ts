import { AGENT_ORDER } from '../constants/agents';
import type { AgentKind, ProfileSummary } from '../types/api';

/**
 * S2（037）共用账号库排序模块：OverviewPage（仪表盘）与 ProfilesPage（账号库）单一实现源。
 *
 * I-073（052）第三方 API 厂商标识：6 家供应商（与 vendorRegistry.ts VENDOR_PRESETS
 * 顺序 100% 一致：智谱 GLM→Kimi→DeepSeek→OpenCode→火山引擎→自定义）。
 */

/** I-073（052）：第三方 API 供应商 id（固定 6 家，与 vendorRegistry.ts VENDOR_PRESETS 同序） */
export type ApiVendorId =
  | 'zhipu'
  | 'kimi'
  | 'deepseek'
  | 'opencode'
  | 'volcengine'
  | 'custom';

/** I-073（052）：厂商标识信息（VendorBrandBadge 厂商标识条/徽标直接消费） */
export interface ApiVendorInfo {
  id: ApiVendorId;
  /** 醒目厂商全名（如「智谱 GLM」「月之暗面 Kimi」） */
  label: string;
  /** 紧凑场景短名（仪表盘 4 列卡片） */
  shortLabel: string;
  /** 柔和品牌色底/边框/文字（亮暗主题成对 Tailwind class 串） */
  accentClass: string;
}

/** S5（037）固定供应商分级（037·S2 同源：zhipu=0 … custom=5，未变） */
const API_VENDOR_SORT_RANK: Record<ApiVendorId, number> = {
  zhipu: 0,
  kimi: 1,
  deepseek: 2,
  opencode: 3,
  volcengine: 4,
  custom: 5,
};

/**
 * I-073（052）共用识别内核：vendorSortRank 与 resolveApiVendorInfo 的唯一判定源
 * （同源一致）。按 piProviderId → baseUrl → name 子串不区分大小写命中；
 * 052 起补读 048 Pi/OMP 原生 provider id（zai-coding-cn / zai / kimi-coding /
 * moonshotai* / deepseek / opencode-go / opencode / volcengine），确保用户自定义
 * 卡片名也能准确识别供应商；原 baseUrl/name 条件逐字保留，全部未命中 = custom。
 */
function detectApiVendor(profile: ProfileSummary): ApiVendorId {
  const piProviderId = (profile.piProviderId ?? '').toLowerCase();
  const baseUrl = (profile.baseUrl ?? '').toLowerCase();
  const name = profile.name.toLowerCase();
  // 智谱 GLM（zai-coding-cn / zai）
  if (
    piProviderId === 'zai-coding-cn' ||
    piProviderId === 'zai' ||
    baseUrl.includes('bigmodel.cn') ||
    baseUrl.includes('api.z.ai') ||
    name.includes('glm') ||
    name.includes('zhipu') ||
    name.includes('智谱')
  ) {
    return 'zhipu';
  }
  // 月之暗面 Kimi（kimi-coding / moonshotai*）
  if (
    piProviderId === 'kimi-coding' ||
    piProviderId.startsWith('moonshotai') ||
    baseUrl.includes('moonshot.') ||
    baseUrl.includes('api.kimi.com') ||
    baseUrl.includes('api.kimi.ai') ||
    name.includes('kimi') ||
    name.includes('moonshot')
  ) {
    return 'kimi';
  }
  // DeepSeek
  if (
    piProviderId === 'deepseek' ||
    baseUrl.includes('deepseek.com') ||
    name.includes('deepseek')
  ) {
    return 'deepseek';
  }
  // OpenCode Go（opencode-go / opencode）
  if (
    piProviderId === 'opencode-go' ||
    piProviderId === 'opencode' ||
    baseUrl.includes('opencode.ai') ||
    name.includes('opencode')
  ) {
    return 'opencode';
  }
  // 火山引擎（方舟 / 豆包）
  if (
    piProviderId === 'volcengine' ||
    baseUrl.includes('volces.com') ||
    baseUrl.includes('volcengine') ||
    name.includes('volc') ||
    name.includes('ark') ||
    name.includes('doubao') ||
    name.includes('火山')
  ) {
    return 'volcengine';
  }
  return 'custom';
}

/**
 * S5 第三方 API 卡片固定供应商分级（与 vendorRegistry.ts VENDOR_PRESETS 顺序 100%
 * 一致），按 baseUrl/name/piProviderId 子串不区分大小写命中，未命中任何供应商特征
 * = 5（自定义/其他）。完整迁移自 OverviewPage.tsx 原 vendorSortRank 实现（037·S2）；
 * 052 起判定与 resolveApiVendorInfo 同源（detectApiVendor，补读 piProviderId，
 * 其余条件逐字不变）。
 */
export function vendorSortRank(profile: ProfileSummary): number {
  return API_VENDOR_SORT_RANK[detectApiVendor(profile)];
}

/** I-073（052）：6 家厂商标识信息（与 API_VENDOR_SORT_RANK 同序；亮暗主题成对配色） */
const API_VENDOR_INFO: Record<ApiVendorId, ApiVendorInfo> = {
  zhipu: {
    id: 'zhipu',
    label: '智谱 GLM',
    shortLabel: '智谱',
    accentClass:
      'border-blue-500/35 bg-blue-500/10 text-blue-700 dark:border-blue-400/30 dark:bg-blue-500/15 dark:text-blue-300',
  },
  kimi: {
    id: 'kimi',
    label: '月之暗面 Kimi',
    shortLabel: 'Kimi',
    accentClass:
      'border-violet-500/35 bg-violet-500/10 text-violet-700 dark:border-violet-400/30 dark:bg-violet-500/15 dark:text-violet-300',
  },
  deepseek: {
    id: 'deepseek',
    label: 'DeepSeek',
    shortLabel: 'DeepSeek',
    accentClass:
      'border-indigo-500/35 bg-indigo-500/10 text-indigo-700 dark:border-indigo-400/30 dark:bg-indigo-500/15 dark:text-indigo-300',
  },
  opencode: {
    id: 'opencode',
    label: 'OpenCode Go',
    shortLabel: 'OpenCode',
    accentClass:
      'border-emerald-500/35 bg-emerald-500/10 text-emerald-700 dark:border-emerald-400/30 dark:bg-emerald-500/15 dark:text-emerald-300',
  },
  volcengine: {
    id: 'volcengine',
    label: '火山引擎',
    shortLabel: '火山',
    accentClass:
      'border-orange-500/35 bg-orange-500/10 text-orange-700 dark:border-orange-400/30 dark:bg-orange-500/15 dark:text-orange-300',
  },
  custom: {
    id: 'custom',
    label: '自定义 API',
    shortLabel: '自定义',
    accentClass:
      'border-slate-400/50 bg-slate-500/10 text-slate-600 dark:border-slate-500/40 dark:bg-slate-500/15 dark:text-slate-300',
  },
};

/**
 * I-073（052）：第三方 API 卡片厂商识别（vendorSortRank 同源内核 detectApiVendor；
 * 同时检查 profile.piProviderId / baseUrl / name，全部未命中 = custom）。
 */
export function resolveApiVendorInfo(profile: ProfileSummary): ApiVendorInfo {
  return API_VENDOR_INFO[detectApiVendor(profile)];
}

/** S2：官方鉴权组内稳定排序链：默认档案置顶 → 名称字典序。 */
export function compareAuthGroupProfiles(
  a: ProfileSummary,
  b: ProfileSummary,
): number {
  const byDefault =
    Number(b.isActiveDefault) - Number(a.isActiveDefault);
  if (byDefault !== 0) return byDefault;
  return a.name.localeCompare(b.name);
}

/** S2：API 组内三级稳定排序链（原 OverviewPage.compareApiGroupProfiles 完整迁移）：
 * 供应商分级 → 默认档案置顶 → 名称字典序。 */
export function compareApiGroupProfiles(
  a: ProfileSummary,
  b: ProfileSummary,
): number {
  const byVendor = vendorSortRank(a) - vendorSortRank(b);
  if (byVendor !== 0) return byVendor;
  const byDefault =
    Number(b.isActiveDefault) - Number(a.isActiveDefault);
  if (byDefault !== 0) return byDefault;
  return a.name.localeCompare(b.name);
}

/** S2：单一平台分组（组内已应用对应比较器；空组不输出）。 */
export interface ProfileAgentGroup {
  agent: AgentKind;
  items: ProfileSummary[];
}

export interface PartitionedProfileGroups {
  authGroups: ProfileAgentGroup[];
  apiGroups: ProfileAgentGroup[];
  /** 先 authGroups 后 apiGroups 展平（供表格视图行源使用）。 */
  flatOrdered: ProfileSummary[];
}

/**
 * S2：分区+分组+排序共用入口：filterAgent 先过滤 → authKind 分区
 *（`authKind === 'api_key'` 进 apiGroups，其余进 authGroups）→ 按 AGENT_ORDER
 * 平台顺序输出非空分组，组内分别应用 compareAuthGroupProfiles / compareApiGroupProfiles。
 */
export function partitionAndGroupProfiles(
  profiles: ProfileSummary[],
  filterAgent: AgentKind | 'all' = 'all',
): PartitionedProfileGroups {
  const filtered =
    filterAgent === 'all'
      ? profiles
      : profiles.filter((p) => p.agent === filterAgent);

  const authByAgent = new Map<AgentKind, ProfileSummary[]>();
  const apiByAgent = new Map<AgentKind, ProfileSummary[]>();
  for (const profile of filtered) {
    const target = profile.authKind === 'api_key' ? apiByAgent : authByAgent;
    const bucket = target.get(profile.agent);
    if (bucket) {
      bucket.push(profile);
    } else {
      target.set(profile.agent, [profile]);
    }
  }

  const sortGroups = (
    byAgent: Map<AgentKind, ProfileSummary[]>,
    comparator: (a: ProfileSummary, b: ProfileSummary) => number,
  ): ProfileAgentGroup[] =>
    AGENT_ORDER.filter((agent) => byAgent.has(agent)).map((agent) => ({
      agent,
      items: [...(byAgent.get(agent) ?? [])].sort(comparator),
    }));

  const authGroups = sortGroups(authByAgent, compareAuthGroupProfiles);
  const apiGroups = sortGroups(apiByAgent, compareApiGroupProfiles);
  const flatOrdered = [...authGroups, ...apiGroups].flatMap(
    (group) => group.items,
  );

  return { authGroups, apiGroups, flatOrdered };
}
