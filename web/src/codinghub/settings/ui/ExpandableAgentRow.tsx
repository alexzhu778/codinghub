import { useState, type ComponentProps, type ReactNode } from "react";
import { ChevronRight } from "lucide-react";

import { AgentMark } from "../../../components/AgentMark.tsx";
import "./ui.css";

/** agentId → AgentMark 图标 id：antigravity→agy、command→cmd，其余原样。 */
export function agentMarkId(agentId: string): string {
  if (agentId === "antigravity") return "agy";
  if (agentId === "command") return "cmd";
  return agentId;
}

export interface ExpandableAgentRowProps extends ComponentProps<"div"> {
  agentId: string;
  name: ReactNode;
  /** 如「鉴权 2 · API 1 · 生效：宿主原生」。 */
  summary?: ReactNode;
  defaultExpanded?: boolean;
  /** 若提供，展开状态读写 localStorage（"1" | "0"），容错无 storage 环境。 */
  storageKey?: string;
  /** 受控模式可选。 */
  expanded?: boolean;
  onExpandedChange?: (expanded: boolean) => void;
  /** 灰卡：不可展开、无展开 chevron。 */
  disabled?: boolean;
  badge?: ReactNode;
  className?: string;
  children?: ReactNode;
}

function readStoredExpanded(storageKey: string | undefined, fallback: boolean): boolean {
  if (storageKey === undefined) return fallback;
  try {
    const stored = globalThis.localStorage?.getItem(storageKey);
    if (stored === "1") return true;
    if (stored === "0") return false;
  } catch {
    // 无 storage 环境（隐私模式等）：回落 defaultExpanded，绝不报错。
  }
  return fallback;
}

function writeStoredExpanded(storageKey: string | undefined, expanded: boolean): void {
  if (storageKey === undefined) return;
  try {
    globalThis.localStorage?.setItem(storageKey, expanded ? "1" : "0");
  } catch {
    // 无 storage 环境：静默跳过持久化。
  }
}

/**
 * 一行一个 agent：默认收起，点击展开/收起；未展开时不渲染 children（DOM 干净）。
 * 头部 button 带 aria-expanded 与 data-expand-toggle，右侧 ChevronRight 展开时旋转 90°。
 */
export function ExpandableAgentRow({
  agentId,
  name,
  summary,
  defaultExpanded = false,
  storageKey,
  expanded,
  onExpandedChange,
  disabled = false,
  badge,
  className,
  children,
  ...rest
}: ExpandableAgentRowProps) {
  const [internalExpanded, setInternalExpanded] = useState<boolean>(() => readStoredExpanded(storageKey, defaultExpanded));
  const isExpanded = expanded ?? internalExpanded;
  const toggle = (): void => {
    if (disabled) return;
    const next = !isExpanded;
    if (expanded === undefined) setInternalExpanded(next);
    writeStoredExpanded(storageKey, next);
    onExpandedChange?.(next);
  };
  const classes = ["ch-ui-expandable-agent-row", isExpanded ? "is-expanded" : null, disabled ? "is-disabled" : null, className]
    .filter(Boolean)
    .join(" ");
  const toggleClasses = ["ch-ui-expandable-toggle", isExpanded ? "is-expanded" : null, disabled ? "is-disabled" : null]
    .filter(Boolean)
    .join(" ");
  const chevronClasses = ["ch-ui-expandable-chevron", isExpanded ? "is-expanded" : null].filter(Boolean).join(" ");
  return (
    <div {...rest} className={classes} data-ui-agent={agentId} data-agent-id={agentId} aria-disabled={disabled || undefined}>
      <button
        type="button"
        className={toggleClasses}
        aria-expanded={isExpanded}
        data-expand-toggle={agentId}
        disabled={disabled}
        onClick={toggle}
      >
        <span className="ch-ui-expandable-leading" aria-hidden="true">
          <AgentMark agent={agentMarkId(agentId)} size={18} />
        </span>
        <span className="ch-ui-expandable-text">
          <span className="ch-ui-expandable-name">{name}</span>
          {summary !== undefined && <span className="ch-ui-expandable-summary">{summary}</span>}
        </span>
        {badge !== undefined && <span className="ch-ui-expandable-badge">{badge}</span>}
        {!disabled && <ChevronRight className={chevronClasses} aria-hidden="true" />}
      </button>
      {isExpanded && children !== undefined && <div className="ch-ui-expandable-body ch-ui-expandable-agent-body">{children}</div>}
    </div>
  );
}
