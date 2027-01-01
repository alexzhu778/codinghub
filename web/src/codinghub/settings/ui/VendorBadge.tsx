import { AgentMark, hasAgentMark } from "../../../components/AgentMark.tsx";
import "./ui.css";

export type VendorBadgeSize = "sm" | "md";

export interface VendorBadgeProps {
  vendorId: string;
  label?: string;
  size?: VendorBadgeSize;
  className?: string;
}

/** vendorId → AgentMark 图标 id（antigravity 的图标名为 agy）。 */
const VENDOR_MARK_ID: Readonly<Record<string, string>> = {
  antigravity: "agy",
};

/** 无品牌图标供应商的固定两字母缩写（键为小写 vendorId）。 */
const VENDOR_ABBREVIATION: Readonly<Record<string, string>> = {
  glm: "ZP",
  zhipu: "ZP",
  deepseek: "DS",
  volcengine: "VE",
  doubao: "VE",
  ark: "VE",
  openrouter: "OR",
  siliconflow: "SF",
  anthropic: "AN",
  openai: "OA",
  commandcode: "CC",
  custom: "CU",
};

/** 中文/全角等宽字符开头（CJK 表意、假名、谚文、全角标点/字母等）：方块里只放得下 1 个字。 */
const WIDE_CHAR_START = /^[\u2e80-\u9fff\uac00-\ud7af\uf900-\ufaff\uff00-\uffef]/;

/**
 * 未知 vendorId 的缩写：名称（trim 后）以中文/全角等宽字符开头时只取 1 个字
 * （如「内部测试中转」→「内」），避免两字全角在小方块里叠成竖排；
 * 英文/拉丁/数字等半角开头时取前两个有效字母/数字大写（如「MyRelay」→「MY」），
 * 无有效字符时取前两个字符。
 */
export function vendorAbbreviation(vendorId: string, label?: string): string {
  const known = VENDOR_ABBREVIATION[vendorId.toLowerCase()];
  if (known !== undefined) return known;
  const source = (label ?? vendorId).trim();
  if (WIDE_CHAR_START.test(source)) return Array.from(source)[0] ?? "";
  const valid = source.replace(/[^A-Za-z0-9]/g, "");
  if (valid !== "") return valid.slice(0, 2).toUpperCase();
  return source.slice(0, 2).toUpperCase();
}

/**
 * 供应商徽标：有现成 AgentMark 图标时复用之（size 对应 16/20），否则渲染
 * 统一圆角方框内的缩写（中文/全角名取 1 字、英文名取 2 字母）。尺寸由 .ch-ui-vendor-badge[data-size] 控制，绝不内联 style。
 */
export function VendorBadge({ vendorId, label, size = "md", className }: VendorBadgeProps) {
  const markId = VENDOR_MARK_ID[vendorId.toLowerCase()] ?? vendorId.toLowerCase();
  const ariaLabel = label ?? vendorId;
  if (hasAgentMark(markId)) {
    return (
      <span
        className={["ch-ui-vendor-badge", "ch-ui-vendor-badge--icon", className].filter(Boolean).join(" ")}
        data-size={size}
        data-vendor-badge={vendorId}
        data-vendor-mark={markId}
        aria-label={ariaLabel}
        title={ariaLabel}
      >
        <AgentMark agent={markId} size={size === "sm" ? 16 : 20} />
      </span>
    );
  }
  return (
    <span
      className={["ch-ui-vendor-badge", "ch-ui-vendor-badge--abbr", className].filter(Boolean).join(" ")}
      data-size={size}
      data-vendor-badge={vendorId}
      aria-label={ariaLabel}
      title={ariaLabel}
    >
      {vendorAbbreviation(vendorId, label)}
    </span>
  );
}
