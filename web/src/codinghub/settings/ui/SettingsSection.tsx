import type { ComponentProps, ReactNode } from "react";

import "./ui.css";

export interface SettingsSectionProps extends Omit<ComponentProps<"section">, "title"> {
  title: ReactNode;
  icon?: ReactNode;
  description?: ReactNode;
  /** 标题栏右侧操作区。 */
  actions?: ReactNode;
  /** 分区底部操作：渲染在 .ch-ui-section-card 内部最后一行 .ch-ui-section-footer，绝不浮在卡片外。 */
  footer?: ReactNode;
  disabled?: boolean;
  /** 置灰时展示的明确原因文案。 */
  disabledReason?: ReactNode;
  /** 嵌套在 ExpandableAgentRow 内部的子分区模式：更清晰的层级边界。 */
  nested?: boolean;
  sectionId?: string;
  dataSection?: string;
  dataAgent?: string;
  children?: ReactNode;
}

/**
 * 带标题/图标/说明/右侧操作/底部操作的设置分区卡片。
 * 卡片有明确边界（hairline + border + surface-raised + radius-lg），内部行间以 border-top 分隔。
 */
export function SettingsSection({
  title,
  icon,
  description,
  actions,
  footer,
  disabled = false,
  disabledReason,
  nested = false,
  sectionId,
  dataSection,
  dataAgent,
  className,
  children,
  ...rest
}: SettingsSectionProps) {
  const sectionClasses = ["ch-ui-section", nested ? "is-nested" : null, disabled ? "is-disabled" : null, className]
    .filter(Boolean)
    .join(" ");
  const cardClasses = ["ch-ui-section-card", nested ? "is-nested" : null, disabled ? "is-disabled" : null].filter(Boolean).join(" ");
  const showHeader = icon !== undefined || description !== undefined || actions !== undefined || title !== undefined;
  return (
    <section
      {...rest}
      className={sectionClasses}
      data-ui-section={sectionId}
      data-section={dataSection}
      data-ui-agent={dataAgent}
      aria-disabled={disabled || undefined}
    >
      <div className={cardClasses}>
        {showHeader && (
          <div className="ch-ui-section-header">
            <div className="ch-ui-section-heading">
              {icon !== undefined && (
                <span className="ch-ui-section-icon" aria-hidden="true">
                  {icon}
                </span>
              )}
              <span className="ch-ui-section-heading-text">
                <span className="ch-ui-section-title">{title}</span>
                {description !== undefined && <span className="ch-ui-section-description">{description}</span>}
              </span>
            </div>
            {actions !== undefined && <div className="ch-ui-section-actions">{actions}</div>}
          </div>
        )}
        {disabled && disabledReason !== undefined && (
          <div className="ch-ui-section-disabled-reason" role="note">
            {disabledReason}
          </div>
        )}
        {children !== undefined && <div className="ch-ui-section-body">{children}</div>}
        {footer !== undefined && <div className="ch-ui-section-footer">{footer}</div>}
      </div>
    </section>
  );
}
