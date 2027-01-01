import { Fragment, useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import { computeVisibleBadgeCount } from "./logic.ts";

export interface SeatBadgeDescriptor {
  key: string;
  tone?: "red" | "yellow";
  tooltipText: string;
  render: () => ReactNode;
  renderMeasure: () => ReactNode;
}

export function makePermissionBadge(shortLabel: string, fullLabel: string): SeatBadgeDescriptor {
  return {
    key: "permission",
    tone: "red",
    tooltipText: fullLabel,
    render: () => <span className="ch-sb-perm-pill" data-permission-badge="1" title={fullLabel}>{shortLabel}</span>,
    renderMeasure: () => <div className="ch-sb-measure-pill">{shortLabel}</div>,
  };
}

export function makeOverThresholdBadge(tip: string): SeatBadgeDescriptor {
  return {
    key: "over_threshold", tone: "yellow", tooltipText: tip,
    render: () => <span className="ch-sb-badge ch-sb-over-threshold-icon" data-over-threshold-badge="1" title={tip} aria-label={tip}><svg viewBox="0 0 16 16" width={11} height={11} fill="none" stroke="currentColor" strokeWidth={1.6} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="M2.5 11.5a6 6 0 1 1 11 0" /><path d="M8 10l2.8-3.2" /><circle cx="8" cy="10.5" r="1" fill="currentColor" stroke="none" /></svg></span>,
    renderMeasure: () => <div className="ch-sb-measure-icon" />,
  };
}

export function makeDecisionBadge(opts: {
  label: string;
  title: string;
  dismissTitle: string;
  disabled: boolean;
  onDismiss: () => void;
}): SeatBadgeDescriptor {
  return {
    key: "decision",
    tone: "yellow",
    tooltipText: opts.title,
    render: () => (
      <span className="ch-sb-decision-item">
        <span className="ch-sb-decision-pill" data-decision-badge="1" title={opts.title}>{opts.label}</span>
        <button
          type="button"
          className="ch-sb-icon-btn ch-sb-decision-dismiss"
          data-decision-dismiss="1"
          disabled={opts.disabled}
          title={opts.dismissTitle}
          aria-label="Dismiss decision"
          onClick={(e) => { e.stopPropagation(); opts.onDismiss(); }}
        >×</button>
      </span>
    ),
    renderMeasure: () => (
      <div className="ch-sb-measure-pair">
        <div className="ch-sb-measure-pill">{opts.label}</div>
        <div className="ch-sb-measure-dismiss">×</div>
      </div>
    ),
  };
}

export function SeatBadgeGroup({
  items,
  rowRef,
  minTitleWidthPx = 76,
  fixedControlsWidthPx = 64,
  collapse = true,
}: {
  items: readonly SeatBadgeDescriptor[];
  rowRef: RefObject<HTMLElement | null>;
  minTitleWidthPx?: number;
  fixedControlsWidthPx?: number;
  collapse?: boolean;
}) {
  const measureRef = useRef<HTMLDivElement | null>(null);
  const plusRef = useRef<HTMLDivElement | null>(null);
  const [visibleCount, setVisibleCount] = useState<number>(items.length);

  const recompute = useCallback(() => {
    const k = items.length;
    if (!collapse || k === 0) return setVisibleCount((p) => (p === k ? p : k));
    const rowEl = rowRef.current;
    const rowWidth = rowEl ? rowEl.clientWidth : 0;
    if (!Number.isFinite(rowWidth) || rowWidth <= 0) return setVisibleCount((p) => (p === k ? p : k));
    const cs = typeof window !== "undefined" && typeof window.getComputedStyle === "function" ? window.getComputedStyle(rowEl!) : null;
    const padX = (parseFloat(cs?.paddingLeft ?? "") || 0) + (parseFloat(cs?.paddingRight ?? "") || 0);
    const elW = (sel: string) => {
      const el = rowEl!.querySelector(sel) as HTMLElement | null;
      return el ? Math.ceil(el.getBoundingClientRect().width || el.offsetWidth) : 0;
    };
    const iconW = elW(".ch-sb-agent-icon, .ch-sb-plugin-seat-icon");
    const dotW = elW("[data-session-dot], .ch-sb-dot, .ch-sb-plugin-seat-dot");
    const menuW = elW(".ch-sb-tail-hover, .ch-sb-plugin-seat-menu-wrap");
    const gapsW = 24;
    const measuredControls = iconW + dotW + menuW + gapsW;
    const controlsW = measuredControls > gapsW ? measuredControls : fixedControlsWidthPx;
    const nameEl = rowEl!.querySelector(".ch-sb-seat-name") as HTMLElement | null;
    const titleEl = rowEl!.querySelector(".ch-sb-pane-title, .ch-sb-plugin-seat-label") as HTMLElement | null;
    const rawNameW = nameEl ? Math.ceil(nameEl.scrollWidth || nameEl.getBoundingClientRect().width) : 0;
    const rawTitleW = titleEl ? Math.ceil(titleEl.scrollWidth || titleEl.getBoundingClientRect().width) : 0;
    const minTitleW = rawNameW > 0 ? Math.min(110, rawNameW) : rawTitleW > 0 ? Math.min(110, rawTitleW) : minTitleWidthPx;
    const badgeWidths = Array.from({ length: k }, (_, i) => {
      const el = measureRef.current?.children[i] as HTMLElement | undefined;
      return el ? Math.ceil(el.getBoundingClientRect().width || el.offsetWidth) : 0;
    });
    const plusW = plusRef.current ? Math.ceil(plusRef.current.getBoundingClientRect().width || plusRef.current.offsetWidth) : 0;
    const next = computeVisibleBadgeCount({
      rowClientWidth: rowWidth,
      reservedNonBadgeWidth: padX + controlsW + minTitleW,
      badgeWidths,
      gapPx: 4,
      overflowPillWidthPx: plusW > 0 ? plusW : 24,
    });
    setVisibleCount((p) => (p === next ? p : next));
  }, [items.length, rowRef, minTitleWidthPx, fixedControlsWidthPx, collapse]);

  const itemsSig = items.map((it) => `${it.key}:${it.tooltipText}`).join("|");
  useLayoutEffect(() => {
    recompute();
  }, [recompute, itemsSig]);

  useEffect(() => {
    recompute();
    const rowEl = rowRef.current;
    if (!collapse || !rowEl || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(() => recompute());
    ro.observe(rowEl);
    if (measureRef.current) ro.observe(measureRef.current);
    const raf = typeof requestAnimationFrame === "function" ? requestAnimationFrame(() => recompute()) : 0;
    return () => {
      ro.disconnect();
      if (raf && typeof cancelAnimationFrame === "function") cancelAnimationFrame(raf);
    };
  }, [recompute, rowRef, itemsSig, collapse]);

  if (items.length === 0) return null;
  const shown = collapse ? Math.max(0, Math.min(visibleCount, items.length)) : items.length;
  const overflow = items.length - shown;
  const overflowTitle = overflow > 0 ? items.slice(shown).map((it) => it.tooltipText).filter(Boolean).join(" · ") : "";
  const firstItem = items[0];
  const onlyOverThreshold = items.length === 1 && firstItem?.key === "over_threshold";
  const triTone = items.slice(shown).some((it) => it.tone === "red") ? "red" : "yellow";

  return (
    <span className="ch-sb-badge-group" data-seat-badge-group="1">
      {shown === 0 && overflow > 0 && onlyOverThreshold && firstItem ? (
        <Fragment key={firstItem.key}>{firstItem.render()}</Fragment>
      ) : (
        <>
          {items.slice(0, shown).map((it) => <Fragment key={it.key}>{it.render()}</Fragment>)}
          {overflow > 0 && shown > 0 && (
            <span className="ch-sb-overflow-pill" data-badge-overflow={overflow} title={overflowTitle}>{`+${overflow}`}</span>
          )}
          {overflow > 0 && shown === 0 && (
            <span className={`ch-sb-overflow-tri is-${triTone}`} data-badge-overflow={overflow} data-badge-overflow-tri={triTone} title={overflowTitle}>
              <svg viewBox="0 0 14 13" width={12} height={11} aria-hidden="true">
                <path d="M7 1.2L13 11.8H1L7 1.2Z" fill="none" stroke="currentColor" strokeWidth={1.3} strokeLinejoin="round" />
                <path d="M7 4.8V8.1" stroke="currentColor" strokeWidth={1.3} strokeLinecap="round" />
                <circle cx="7" cy="10" r="0.75" fill="currentColor" />
              </svg>
              <span>{overflow}</span>
            </span>
          )}
        </>
      )}
      <div className="ch-sb-badge-measure" aria-hidden="true">
        <div ref={measureRef} className="ch-sb-badge-measure-list">
          {items.map((it) => <div key={it.key} className="ch-sb-badge-measure-slot">{it.renderMeasure()}</div>)}
        </div>
        <div ref={plusRef} className="ch-sb-measure-pill">{`+${items.length}`}</div>
      </div>
    </span>
  );
}
