import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type CSSProperties,
  type FocusEvent as ReactFocusEvent,
  type HTMLAttributes,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
  type SyntheticEvent,
} from "react";
import { createPortal } from "react-dom";

import "./CodingHubModal.css";

export interface CodingHubModalProps {
  /** 是否打开（默认 true）。 */
  open?: boolean;
  /** 请求关闭回调（点遮罩或按 Esc 触发）。 */
  onClose?: () => void;
  /** 忙碌态：禁止点遮罩与按 Esc 关闭。 */
  busy?: boolean;
  /** 是否允许点遮罩关闭（默认 true）。 */
  closeOnBackdrop?: boolean;
  /** 是否允许按 Esc 关闭（默认 true）。 */
  closeOnEscape?: boolean;
  /** 无障碍标签（aria-label）。 */
  ariaLabel?: string;
  /** 无障碍标题 ID（aria-labelledby）。 */
  ariaLabelledBy?: string;
  /** 弹窗卡片 className（保留各弹窗原有桌面尺寸与外观）。 */
  className?: string;
  /** 遮罩层额外 className（可选，兼容既有样式或选择器）。 */
  backdropClassName?: string;
  /** 桌面端最大宽度（写入 --ch-modal-w，如 "560px"）。 */
  desktopMaxWidth?: string;
  /** 透传到 role="dialog" 元素的额外属性（如 data-*、id）。 */
  dialogProps?: HTMLAttributes<HTMLElement> & Record<`data-${string}`, string | undefined>;
  /** 透传到遮罩层的额外属性（如 data-*）。 */
  backdropProps?: HTMLAttributes<HTMLDivElement> & Record<`data-${string}`, string | undefined>;
  children: ReactNode;
}

const FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled]):not([tabindex='-1'])",
  "input:not([disabled]):not([type='hidden']):not([tabindex='-1'])",
  "select:not([disabled]):not([tabindex='-1'])",
  "textarea:not([disabled]):not([tabindex='-1'])",
  "[tabindex]:not([tabindex='-1']):not([disabled])",
].join(", ");

function getFocusableElements(container: HTMLElement): HTMLElement[] {
  return [...container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)].filter((el) => {
    if (el.hasAttribute("disabled")) return false;
    if (el.getAttribute("aria-hidden") === "true") return false;
    return true;
  });
}

function isHtmlElement(el: unknown): el is HTMLElement {
  return (
    el !== null &&
    typeof el === "object" &&
    typeof (el as { tagName?: unknown }).tagName === "string"
  );
}

function isEditableTarget(el: Element | null): el is HTMLElement {
  if (!isHtmlElement(el)) return false;
  const tag = el.tagName.toUpperCase();
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
  return Boolean(el.isContentEditable);
}

/**
 * 将弹窗内当前聚焦的输入控件滚入可见区域。
 * 同时兼容真实浏览器（scrollIntoView）与测试环境（手动计算 scrollTop）。
 */
export function scrollFocusedIntoView(container: HTMLElement | null, target: Element | null): void {
  if (!container || !isHtmlElement(target)) return;
  if (!container.contains(target)) return;
  try {
    if (typeof target.scrollIntoView === "function") {
      target.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
  } catch {
    // 忽略无布局环境报错
  }
  if (typeof container.getBoundingClientRect !== "function" || typeof target.getBoundingClientRect !== "function") {
    return;
  }
  const cRect = container.getBoundingClientRect();
  const tRect = target.getBoundingClientRect();
  if (cRect.height <= 0 || tRect.height <= 0) return;
  const margin = 12;
  if (tRect.bottom > cRect.bottom - margin) {
    container.scrollTop += Math.ceil(tRect.bottom - (cRect.bottom - margin));
  } else if (tRect.top < cRect.top + margin) {
    container.scrollTop -= Math.ceil(cRect.top + margin - tRect.top);
  }
}

interface KeyboardState {
  keyboardOpen: boolean;
  appHeight: string;
}

/**
 * 键盘是否弹出只认上游 lib/viewport.ts 维护的 `<html data-keyboard>`，
 * 高度只用 CSS `--app-height`，绝不自行用 `visualViewport.height < innerHeight` 猜键盘
 * （避免 iPhone 主屏幕状态栏带或双指缩放误缩弹窗）。
 */
function readKeyboardState(): KeyboardState {
  if (typeof document === "undefined") {
    return { keyboardOpen: false, appHeight: "" };
  }
  const root = document.documentElement;
  const keyboardOpen = root.hasAttribute("data-keyboard");
  const appHeight = keyboardOpen ? root.style.getPropertyValue("--app-height").trim() : "";
  return { keyboardOpen, appHeight };
}

/**
 * CodingHub 共用弹窗外壳（阶段 140 S2）：
 * - Portal 挂到 document.body，突破侧栏抽屉 transform 与窄屏宽度限制；
 * - 响应 --app-height / [data-keyboard] / visualViewport，键盘弹出时仅占键盘上方；
 * - 整卡可滚动，空间不足时标题与底部按钮随内容滚动，聚焦输入框自动滚入可见；
 * - 统一提供遮罩防拖选误关、Esc 关闭、焦点圈定与归还、busy 锁定、React 冒泡隔离。
 */
export function CodingHubModal({
  open = true,
  onClose,
  busy = false,
  closeOnBackdrop = true,
  closeOnEscape = true,
  ariaLabel,
  ariaLabelledBy,
  className,
  backdropClassName,
  desktopMaxWidth,
  dialogProps,
  backdropProps,
  children,
}: CodingHubModalProps) {
  const scrimRef = useRef<HTMLDivElement | null>(null);
  const dialogRef = useRef<HTMLElement | null>(null);
  const downOnBackdropRef = useRef(false);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const [keyboardState, setKeyboardState] = useState<KeyboardState>(() => readKeyboardState());
  const prevKeyboardRef = useRef<KeyboardState>(keyboardState);

  // 仅同步上游 <html data-keyboard> 与 --app-height；只在键盘状态或高度真实变化时滚一次，
  // 绝不在 visualViewport scroll 或无关 style 变化时把用户已滚走的视图拉回输入框。
  useEffect(() => {
    if (!open || typeof document === "undefined") return;
    const sync = () => {
      const next = readKeyboardState();
      const prev = prevKeyboardRef.current;
      const changed = prev.keyboardOpen !== next.keyboardOpen || prev.appHeight !== next.appHeight;
      if (!changed) return;
      prevKeyboardRef.current = next;
      setKeyboardState(next);
      if (next.keyboardOpen && isEditableTarget(document.activeElement)) {
        scrollFocusedIntoView(dialogRef.current, document.activeElement);
      }
    };
    const initial = readKeyboardState();
    prevKeyboardRef.current = initial;
    setKeyboardState((prev) =>
      prev.keyboardOpen === initial.keyboardOpen && prev.appHeight === initial.appHeight ? prev : initial,
    );
    const ObserverCtor =
      (typeof window !== "undefined" ? window.MutationObserver : undefined) ??
      (typeof MutationObserver !== "undefined" ? MutationObserver : undefined);
    const observer = ObserverCtor ? new ObserverCtor(sync) : null;
    observer?.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-keyboard", "style"],
    });
    return () => {
      observer?.disconnect();
    };
  }, [open]);

  // 打开时记录原焦点并将焦点移入弹窗；关闭/卸载时归还焦点。
  useEffect(() => {
    if (!open || typeof document === "undefined") return;
    const prev = isHtmlElement(document.activeElement) ? document.activeElement : null;
    previousFocusRef.current = prev;
    const dialog = dialogRef.current;
    if (dialog && (!document.activeElement || !dialog.contains(document.activeElement))) {
      const focusables = getFocusableElements(dialog);
      const target = focusables[0] ?? dialog;
      try {
        target.focus({ preventScroll: true });
      } catch {
        try {
          target.focus();
        } catch {
          // 忽略无焦点环境
        }
      }
    }
    return () => {
      const restore = previousFocusRef.current;
      previousFocusRef.current = null;
      if (restore && restore.isConnected) {
        try {
          restore.focus({ preventScroll: true });
        } catch {
          try {
            restore.focus();
          } catch {
            // 忽略
          }
        }
      }
    };
  }, [open]);

  // 阻止 React Portal 合成事件沿组件树冒泡回侧栏抽屉或会话行。
  const stopReactBubble = useCallback((event: SyntheticEvent) => {
    event.stopPropagation();
  }, []);

  const handleBackdropMouseDown = useCallback(
    (event: ReactMouseEvent<HTMLDivElement>) => {
      event.stopPropagation();
      downOnBackdropRef.current = event.target === event.currentTarget;
      backdropProps?.onMouseDown?.(event);
    },
    [backdropProps],
  );

  const handleBackdropClick = useCallback(
    (event: ReactMouseEvent<HTMLDivElement>) => {
      event.stopPropagation();
      const startedOnBackdrop = downOnBackdropRef.current;
      downOnBackdropRef.current = false;
      backdropProps?.onClick?.(event);
      if (busy || !closeOnBackdrop || !onClose) return;
      if (startedOnBackdrop && event.target === event.currentTarget) {
        onClose();
      }
    },
    [backdropProps, busy, closeOnBackdrop, onClose],
  );

  const handleKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      event.stopPropagation();
      backdropProps?.onKeyDown?.(event);
      if (event.defaultPrevented) return;
      if (event.key === "Escape") {
        if (!busy && closeOnEscape && onClose) {
          event.preventDefault();
          onClose();
        }
        return;
      }
      if (event.key === "Tab" && dialogRef.current) {
        const focusables = getFocusableElements(dialogRef.current);
        if (focusables.length === 0) {
          event.preventDefault();
          dialogRef.current.focus();
          return;
        }
        const first = focusables[0]!;
        const last = focusables[focusables.length - 1]!;
        const active = document.activeElement;
        if (event.shiftKey) {
          if (active === first || !dialogRef.current.contains(active)) {
            event.preventDefault();
            last.focus();
          }
        } else if (active === last || !dialogRef.current.contains(active)) {
          event.preventDefault();
          first.focus();
        }
      }
    },
    [backdropProps, busy, closeOnEscape, onClose],
  );

  const handleDialogFocus = useCallback(
    (event: ReactFocusEvent<HTMLElement>) => {
      dialogProps?.onFocus?.(event);
      if (isEditableTarget(event.target)) {
        scrollFocusedIntoView(dialogRef.current, event.target);
      }
    },
    [dialogProps],
  );

  if (!open) return null;

  const scrimStyle: CSSProperties = {
    ...(backdropProps?.style ?? {}),
  };

  const dialogStyle: CSSProperties = {
    ...(dialogProps?.style ?? {}),
    ...(desktopMaxWidth ? { ["--ch-modal-w" as string]: desktopMaxWidth } : {}),
  };

  const {
    className: extraBackdropClass,
    onMouseDown: _bmd,
    onClick: _bc,
    onKeyDown: _bkd,
    style: _bs,
    ...restBackdropProps
  } = backdropProps ?? {};

  const {
    className: extraDialogClass,
    onFocus: _df,
    style: _ds,
    ...restDialogProps
  } = dialogProps ?? {};

  const content = (
    <div
      ref={scrimRef}
      {...restBackdropProps}
      data-ch-modal-scrim="1"
      data-keyboard-open={keyboardState.keyboardOpen ? "1" : undefined}
      className={["ch-modal-shell-scrim", backdropClassName, extraBackdropClass]
        .filter(Boolean)
        .join(" ")}
      style={scrimStyle}
      onMouseDown={handleBackdropMouseDown}
      onMouseUp={stopReactBubble}
      onClick={handleBackdropClick}
      onPointerDown={stopReactBubble}
      onPointerMove={stopReactBubble}
      onPointerUp={stopReactBubble}
      onTouchStart={stopReactBubble}
      onTouchMove={stopReactBubble}
      onTouchEnd={stopReactBubble}
      onDragStart={stopReactBubble}
      onKeyDown={handleKeyDown}
    >
      <section
        ref={dialogRef}
        {...restDialogProps}
        role="dialog"
        aria-modal="true"
        aria-label={ariaLabel}
        aria-labelledby={ariaLabelledBy}
        data-ch-modal="1"
        tabIndex={-1}
        className={["ch-modal-shell-dialog", className, extraDialogClass]
          .filter(Boolean)
          .join(" ")}
        style={dialogStyle}
        onFocus={handleDialogFocus}
      >
        {children}
      </section>
    </div>
  );

  if (typeof document !== "undefined" && document.body) {
    return createPortal(content, document.body);
  }
  return content;
}
