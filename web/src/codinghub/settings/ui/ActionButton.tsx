import type { ComponentProps, ReactNode } from "react";

import "./ui.css";

export type ActionButtonVariant = "default" | "primary" | "danger";
export type ActionButtonSize = "sm" | "md";

export interface ActionButtonProps extends Omit<ComponentProps<"button">, "children"> {
  variant?: ActionButtonVariant;
  size?: ActionButtonSize;
  children?: ReactNode;
}

/**
 * 设置页统一操作按钮：固定高度/内边距/字号/圆角，颜色只取 Ovis 变量。
 * 默认 type="button"，调用方显式传 type 时以调用方为准。
 */
export function ActionButton({ variant = "default", size = "sm", type, className, children, ...props }: ActionButtonProps) {
  const classes = [
    "ch-ui-action-btn",
    `is-${size}`,
    variant === "primary" ? "is-primary" : null,
    variant === "danger" ? "is-danger" : null,
    className,
  ]
    .filter(Boolean)
    .join(" ");
  return (
    <button type={type ?? "button"} className={classes} data-variant={variant} data-size={size} {...props}>
      {children}
    </button>
  );
}
