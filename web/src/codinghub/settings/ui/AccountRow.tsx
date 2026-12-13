import { isValidElement, type ComponentProps, type ReactNode } from "react";

import "./ui.css";

export type AccountBadgeTone = "neutral" | "success" | "danger" | "warning" | "accent";

export interface AccountBadge {
  label: string;
  tone?: AccountBadgeTone;
  title?: string;
  dataAttr?: Record<string, string>;
}

export interface AccountRowProps extends Omit<ComponentProps<"div">, "title"> {
  /** 左：AgentMark 或 VendorBadge。 */
  leading?: ReactNode;
  /** 中上主标题。 */
  title: ReactNode;
  /** 中下次要信息（邮箱/地址/路径）：单行省略，title 属性可悬停看全。 */
  subtitle?: string;
  /** 结构化徽标数组，或任意 ReactNode。 */
  badges?: readonly AccountBadge[] | ReactNode;
  /** 警告提示行等次级信息，放在主行下方清晰展示。 */
  extraMeta?: ReactNode;
  /** 右：操作按钮组（调用方放入 ActionButton，危险操作放最右）。 */
  actions?: ReactNode;
  /** 生效中：高亮左边框 / 淡 tint。 */
  active?: boolean;
  disabled?: boolean;
  className?: string;
  children?: ReactNode;
}

function isStructuredBadges(badges: readonly AccountBadge[] | ReactNode): badges is readonly AccountBadge[] {
  if (!Array.isArray(badges)) return false;
  return badges.every((badge) => typeof badge === "object" && badge !== null && !isValidElement(badge) && "label" in badge);
}

/** 统一行高的账户 / API 条目行：左图标、中标题+次要信息+徽标、右操作组。 */
export function AccountRow({
  leading,
  title,
  subtitle,
  badges,
  extraMeta,
  actions,
  active = false,
  disabled = false,
  className,
  children,
  ...rest
}: AccountRowProps) {
  const classes = ["ch-ui-account-row", active ? "is-active" : null, disabled ? "is-disabled" : null, className]
    .filter(Boolean)
    .join(" ");
  const hasBadges = badges !== undefined && !(Array.isArray(badges) && badges.length === 0);
  return (
    <div {...rest} className={classes} aria-disabled={disabled || undefined} data-active={active || undefined}>
      {leading !== undefined && (
        <span className="ch-ui-account-leading" aria-hidden="true">
          {leading}
        </span>
      )}
      <div className="ch-ui-account-main">
        <div className="ch-ui-account-title-line">
          <span className="ch-ui-account-title">{title}</span>
          {hasBadges &&
            (isStructuredBadges(badges) ? (
              <span className="ch-ui-account-badges">
                {badges.map((badge, index) => (
                  <span
                    key={`${badge.label}-${index}`}
                    className={`ch-ui-account-badge tone-${badge.tone ?? "neutral"} is-${badge.tone ?? "neutral"}`}
                    data-tone={badge.tone ?? "neutral"}
                    title={badge.title}
                    {...badge.dataAttr}
                  >
                    {badge.label}
                  </span>
                ))}
              </span>
            ) : (
              <span className="ch-ui-account-badges">{badges as ReactNode}</span>
            ))}
        </div>
        {subtitle !== undefined && (
          <div className="ch-ui-account-subtitle" title={subtitle}>
            {subtitle}
          </div>
        )}
        {extraMeta !== undefined && <div className="ch-ui-account-extra-meta">{extraMeta}</div>}
        {children}
      </div>
      {actions !== undefined && <div className="ch-ui-account-actions">{actions}</div>}
    </div>
  );
}
