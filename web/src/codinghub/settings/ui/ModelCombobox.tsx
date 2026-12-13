import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type FocusEvent as ReactFocusEvent,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { createPortal } from "react-dom";

import { useT } from "../../../lib/i18n.ts";
import "./ui.css";

export interface ModelComboboxProps {
  id?: string;
  value: string;
  onChange: (value: string) => void;
  options: readonly string[];
  disabled?: boolean;
  /**
   * 是否允许手填列表外模型名（默认 true）。
   * allowCustom=false（如 pi「添加」）：打字仅搜索过滤，不回传自定义值；
   * 只有选中列表内模型才经 onChange 回传，失焦/Escape 丢弃搜索文本、不接受手填。
   */
  allowCustom?: boolean;
  /**
   * 提交策略（区分「搜索打字」与「改值」）：
   * - "strict"（设置 → 模型页默认/Subagent 模型）：部分匹配时打字仅搜索、值保持
   *   打开下拉时的原值（此前因无匹配临时提交过、退格回到部分匹配也要立刻恢复原值）；
   *   与候选完全相同或无任何匹配项时才立即提交输入值；删空只是搜索全部、不提交，
   *   点击清空（×）才是明确改动。失焦时搜索文本回退显示当前值。
   * - "live"（新建会话弹窗）：所见即所得，打字立即回传，失焦绝不回退到空值/原值。
   * allowCustom=false（如 pi「添加」）时行为不变：打字永远只搜索、选中才回传。
   * 默认 "live"，保持既有调用方行为不变。
   */
  commitPolicy?: "strict" | "live";
  placeholder?: string;
  ariaLabel?: string;
  className?: string;
  /** 透传到 input 的额外属性（通常用于 data-* 锚点）。 */
  inputProps?: Record<string, string>;
}

interface ComboboxItem {
  kind: "model" | "custom";
  value: string;
  label: string;
}

interface ListPosition {
  left: number;
  width: number;
  maxHeight: number;
  top?: number;
  bottom?: number;
}

function sanitizeIdPart(raw: string): string {
  return raw.replace(/[^a-zA-Z0-9_-]/g, "");
}

function isComposingEvent(event: ReactKeyboardEvent<HTMLInputElement>): boolean {
  const native = event.nativeEvent as unknown as
    | { isComposing?: unknown; keyCode?: unknown }
    | undefined;
  return Boolean(
    native?.isComposing ||
      (event as unknown as { isComposing?: unknown }).isComposing ||
      native?.keyCode === 229 ||
      event.keyCode === 229 ||
      (event as unknown as { which?: unknown }).which === 229,
  );
}

/**
 * 可搜索模型下拉（I-311 共用组件）。
 *
 * 交互要点：
 * - 点击输入框或右侧箭头展开，展开时列出全部候选（不受当前值过滤），
 *   当前值在列表中 aria-selected 高亮；仅用户开始打字后才按包含关系
 *   （不分大小写）过滤。
 * - allowCustom（默认）：无精确匹配时列表末项为「使用“xxx”」；是否打字即回传
 *   由 commitPolicy 决定——"live"（默认）打字即回传、失焦保留；"strict" 部分
 *   匹配时打字仅搜索不回传（值保持打开时原值），完全匹配/无匹配时才回传，
 *   失焦时搜索文本回退显示当前值。
 * - allowCustom=false：打字只作搜索，不回传；回车/点击只能选列表项。
 * - Escape 只关闭下拉层、回滚到打开时的值并 stopPropagation，绝不关闭外层弹窗；
 *   IME 组字期间 Enter/Escape 一律不处理。
 * - 下拉经 Portal 渲染到 document.body + position:fixed 动态定位，
 *   空间不足向上展开，长列表滚动，窄屏不溢出。
 */
export function ModelCombobox({
  id,
  value,
  onChange,
  options,
  disabled = false,
  allowCustom = true,
  commitPolicy = "live",
  placeholder,
  ariaLabel,
  className,
  inputProps,
}: ModelComboboxProps) {
  const t = useT();
  const reactId = useId();
  const baseId = sanitizeIdPart(id ?? `ch-model-combobox-${reactId}`) || "ch-model-combobox";
  const listboxId = `${baseId}-listbox`;
  const optionIdFor = useCallback(
    (index: number) => `${listboxId}-option-${index}`,
    [listboxId],
  );

  const inputRef = useRef<HTMLInputElement | null>(null);
  const wrapperRef = useRef<HTMLDivElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  /**
   * 打开下拉那一刻的原值（strict 部分匹配恢复 / Escape 回滚的基准）。
   * 显式选中（含点「使用“xxx”」）或点清空（×）时同步更新为新值；
   * 打字触发的提交（完全匹配/无匹配/live）不更新它。
   */
  const originValueRef = useRef(value);
  /** 在 listbox（尤其原生滚动条）上按压中：blur 时不关列表，抬起后拉回焦点。 */
  const listboxPointerActiveRef = useRef(false);

  const [open, setOpen] = useState(false);
  /** null=未打字（展示全部 + 显示已提交值）；string=本次输入/搜索文本。 */
  const [searchText, setSearchText] = useState<string | null>(null);
  const [activeIndex, setActiveIndex] = useState(-1);
  const [position, setPosition] = useState<ListPosition | null>(null);

  const buildItems = useCallback(
    (search: string | null): ComboboxItem[] => {
      const needle = (search ?? "").trim().toLowerCase();
      const filtered =
        search === null || needle === ""
          ? [...options]
          : options.filter((model) => model.toLowerCase().includes(needle));
      const items: ComboboxItem[] = filtered.map((model) => ({
        kind: "model",
        value: model,
        label: model,
      }));
      // C645-4：只要没有与 query 完全相同的项（opt === query），部分匹配时也追加手填项；
      // allowCustom=false（如 pi「添加」）永不追加。
      if (allowCustom && search !== null && needle !== "") {
        const query = search.trim();
        if (!options.some((opt) => opt === query)) {
          items.push({
            kind: "custom",
            value: query,
            label: t("models.comboboxUseQuery", { query }),
          });
        }
      }
      return items;
    },
    [allowCustom, options, t],
  );

  const items = useMemo(() => buildItems(searchText), [buildItems, searchText]);
  const displayedValue = searchText ?? value;

  const updatePosition = useCallback(() => {
    const anchor = wrapperRef.current ?? inputRef.current;
    if (!anchor || typeof anchor.getBoundingClientRect !== "function") return;
    const rect = anchor.getBoundingClientRect();
    const win = typeof window !== "undefined" ? window : undefined;
    const docEl =
      typeof document !== "undefined" ? document.documentElement : undefined;
    const viewportWidth =
      (win?.innerWidth as number | undefined) ||
      docEl?.clientWidth ||
      rect.width ||
      1024;
    const viewportHeight =
      (win?.innerHeight as number | undefined) ||
      docEl?.clientHeight ||
      768;
    const gap = 4;
    const desiredHeight = 288;
    // C645-1：Portal 的 left/width 严格钳制在 [8, viewportWidth - 8] 以内，窄屏不右溢出。
    const maxWidth = Math.max(0, viewportWidth - 16);
    const width = Math.min(rect.width > 0 ? rect.width : maxWidth, maxWidth);
    const maxLeft = Math.max(8, viewportWidth - 8 - width);
    const left = Math.min(Math.max(8, rect.left || 8), maxLeft);
    const spaceBelow = viewportHeight - rect.bottom - 8;
    const spaceAbove = rect.top - 8;
    if (spaceBelow >= 160 || spaceBelow >= spaceAbove) {
      setPosition({
        left,
        width,
        maxHeight: Math.max(96, Math.min(desiredHeight, spaceBelow)),
        top: rect.bottom + gap,
      });
    } else {
      setPosition({
        left,
        width,
        maxHeight: Math.max(96, Math.min(desiredHeight, spaceAbove)),
        bottom: viewportHeight - rect.top + gap,
      });
    }
  }, []);

  const openList = useCallback(
    (search: string | null, preferredItemValue?: string) => {
      if (disabled) return;
      originValueRef.current = value;
      const nextItems = buildItems(search);
      const selectedIndex = nextItems.findIndex(
        (item) => item.kind === "model" && item.value === value,
      );
      const preferredIndex =
        preferredItemValue !== undefined
          ? nextItems.findIndex((item) => item.value === preferredItemValue)
          : -1;
      setActiveIndex(
        preferredIndex >= 0
          ? preferredIndex
          : selectedIndex >= 0
            ? selectedIndex
            : nextItems.length > 0
              ? 0
              : -1,
      );
      setOpen(true);
      updatePosition();
    },
    [buildItems, disabled, updatePosition, value],
  );

  const closeList = useCallback(() => {
    listboxPointerActiveRef.current = false;
    setOpen(false);
    setActiveIndex(-1);
    setPosition(null);
  }, []);

  const selectItem = useCallback(
    (item: ComboboxItem) => {
      setSearchText(null);
      closeList();
      // 显式选中（列表项或末尾「使用“xxx”」）同步更新原值基准，之后不再回滚到旧值。
      originValueRef.current = item.value;
      onChange(item.value);
      try {
        inputRef.current?.focus();
      } catch {
        // happy-dom / 无焦点环境下忽略
      }
    },
    [closeList, onChange],
  );

  const clearValue = useCallback(() => {
    if (disabled) return;
    setSearchText(null);
    closeList();
    // 点 × 清空是明确改动（strict 下删空仅搜索、点 × 才提交）：同步原值基准。
    originValueRef.current = "";
    onChange("");
    try {
      inputRef.current?.focus();
    } catch {
      // ignore
    }
  }, [closeList, disabled, onChange]);

  // 打开时监听外部关闭（pointer/mouse 按压在锚点与下拉层之外）+ 滚动/尺寸变化时重定位。
  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: Event) => {
      const target = event.target as Node | null;
      if (!target) return;
      if (wrapperRef.current?.contains(target)) return;
      if (listRef.current?.contains(target)) return;
      closeList();
      // 清空 searchText 只回显已提交值：live/已提交时保留所填文本，strict
      // 部分匹配时回显原值，allowCustom=false 时丢弃搜索文本回显已选值。
      setSearchText(null);
    };
    const onReposition = () => updatePosition();
    // C645-2：在 listbox 上按压（原生滚动条拖动）抬起后，把焦点温和拉回 input（列表仍开时）。
    const onPointerUp = () => {
      if (!listboxPointerActiveRef.current) return;
      listboxPointerActiveRef.current = false;
      try {
        inputRef.current?.focus();
      } catch {
        // happy-dom / 无焦点环境下忽略
      }
    };
    document.addEventListener("pointerdown", onPointerDown as EventListener);
    document.addEventListener("mousedown", onPointerDown as EventListener);
    window.addEventListener("resize", onReposition);
    window.addEventListener("scroll", onReposition, true);
    window.addEventListener("mouseup", onPointerUp);
    window.addEventListener("pointerup", onPointerUp);
    window.addEventListener("pointercancel", onPointerUp);
    return () => {
      listboxPointerActiveRef.current = false;
      document.removeEventListener("pointerdown", onPointerDown as EventListener);
      document.removeEventListener("mousedown", onPointerDown as EventListener);
      window.removeEventListener("resize", onReposition);
      window.removeEventListener("scroll", onReposition, true);
      window.removeEventListener("mouseup", onPointerUp);
      window.removeEventListener("pointerup", onPointerUp);
      window.removeEventListener("pointercancel", onPointerUp);
    };
  }, [open, closeList, updatePosition]);

  // C645-2：activeIndex 变化（含键盘上下移动）或展开时，把对应项滚进可视区；
  // 展开时 activeIndex 即已选中项（selectedIndex>=0），故当前值（哪怕在 20+ 项末尾）也会滚入。
  // jsdom/happy-dom 无 scrollIntoView 时安全判空。
  useEffect(() => {
    if (!open || activeIndex < 0) return;
    let el: HTMLElement | null = null;
    try {
      el = document.getElementById(optionIdFor(activeIndex)) as HTMLElement | null;
    } catch {
      return;
    }
    if (!el) {
      el =
        (listRef.current?.children?.[activeIndex] as HTMLElement | undefined) ?? null;
    }
    if (el && typeof el.scrollIntoView === "function") {
      try {
        el.scrollIntoView?.({ block: "nearest" });
      } catch {
        // 无布局环境下忽略
      }
    }
  }, [open, activeIndex, items, optionIdFor]);

  const handleInputChange = (event: React.ChangeEvent<HTMLInputElement>) => {
    if (disabled) return;
    const next = event.target.value;
    setSearchText(next);
    if (!open) {
      originValueRef.current = value;
    }
    setOpen(true);
    updatePosition();
    const nextItems = buildItems(next);
    setActiveIndex(nextItems.length > 0 ? 0 : -1);
    // allowCustom=false 时打字仅搜索，不回传自定义值（选中后才回传）。
    if (!allowCustom) return;
    if (commitPolicy !== "strict") {
      // live：所见即所得，打字立即回传（部分匹配也提交），失焦不回退。
      onChange(next);
      return;
    }
    // strict：搜索 ≠ 改值。完全匹配或无任何匹配项才提交；部分匹配仍是搜索，
    // 值保持打开时原值——若此前因无匹配临时提交过、现退格回到部分匹配，
    // 立刻恢复为原值（调用方据此不会亮起「保存」）。删空且列表有项时命中
    // 「部分匹配」分支（空串过滤出全部候选），故保持原值、不提交。
    const needle = next.trim().toLowerCase();
    const filteredCount =
      needle === ""
        ? options.length
        : options.filter((model) => model.toLowerCase().includes(needle)).length;
    if (options.includes(next) || filteredCount === 0) {
      if (next !== value) onChange(next);
    } else if (value !== originValueRef.current) {
      onChange(originValueRef.current);
    }
  };

  const handleBlur = (event?: ReactFocusEvent<HTMLInputElement>) => {
    // C645-2：正在 listbox（滚动条）上按压/拖动，或焦点仍落在 listbox 内时，不关闭下拉。
    if (listboxPointerActiveRef.current) return;
    const related = event?.relatedTarget as Node | null | undefined;
    if (related && listRef.current?.contains(related)) return;
    closeList();
    // 清空搜索文本后回显已提交值：live/无匹配/完全匹配时值即所填文本故保留；
    // strict 部分匹配时值未被改过（仍是原值），输入框随之恢复回原值、不触发改值；
    // allowCustom=false 时同样回显已选值。
    setSearchText(null);
  };

  const handleKeyDown = (event: ReactKeyboardEvent<HTMLInputElement>) => {
    if (disabled) return;
    // IME 组字期间 Enter/Escape 不选中、不关闭。
    if (isComposingEvent(event)) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const direction = event.key === "ArrowDown" ? 1 : -1;
      if (!open) {
        openList(searchText);
        return;
      }
      if (items.length === 0) return;
      setActiveIndex((current) => {
        const base =
          current >= 0 ? current : direction === 1 ? -1 : 0;
        return (base + direction + items.length) % items.length;
      });
      return;
    }
    if (event.key === "Escape") {
      if (!open) return;
      // 只关下拉层并阻止冒泡，绝不关闭外层弹窗；回滚到打开时值。
      event.preventDefault();
      event.stopPropagation();
      const hadSearch = searchText !== null;
      closeList();
      setSearchText(null);
      if (hadSearch && allowCustom && value !== originValueRef.current) {
        onChange(originValueRef.current);
      }
      return;
    }
    if (event.key === "Enter") {
      if (!open) return;
      const item = activeIndex >= 0 ? items[activeIndex] : undefined;
      if (!item) return;
      event.preventDefault();
      event.stopPropagation();
      selectItem(item);
    }
  };

  const handleInputClick = () => {
    if (disabled || open) return;
    openList(searchText);
  };

  const handleToggleClick = () => {
    if (disabled) return;
    try {
      inputRef.current?.focus();
    } catch {
      // ignore
    }
    if (open) {
      closeList();
      setSearchText(null);
      return;
    }
    openList(searchText);
  };

  const keepFocus = (event: { preventDefault: () => void }) => {
    // 防止选项/按钮按压先触发 input blur 把下拉关掉（触屏同样有效）。
    event.preventDefault();
  };

  const listStyle: CSSProperties | undefined = position
    ? {
        left: position.left,
        width: position.width,
        maxHeight: position.maxHeight,
        ...(position.top !== undefined ? { top: position.top } : {}),
        ...(position.bottom !== undefined ? { bottom: position.bottom } : {}),
      }
    : undefined;

  const showEmptyNote = open && items.length === 0;
  const emptyNoteText =
    options.length === 0
      ? t("models.comboboxEmpty")
      : t("models.comboboxNoMatch");

  const handleListPointerDown = () => {
    // 只置标记、绝不 preventDefault：原生滚动条拖动依赖 mousedown 默认行为。
    listboxPointerActiveRef.current = true;
  };

  const listNode = open ? (
    <div
      ref={listRef}
      id={listboxId}
      role="listbox"
      className="ch-model-combobox-list"
      style={listStyle}
      data-model-combobox-list="1"
      onMouseDown={handleListPointerDown}
      onPointerDown={handleListPointerDown}
    >
      {items.map((item, index) => {
        const isSelected =
          item.kind === "model" && item.value === value;
        const isActive = index === activeIndex;
        return (
          <div
            key={`${item.kind}:${item.value}:${index}`}
            id={optionIdFor(index)}
            role="option"
            aria-selected={isSelected}
            data-value={item.value}
            data-kind={item.kind}
            className={[
              "ch-model-combobox-option",
              isActive ? "is-active" : null,
              isSelected ? "is-selected" : null,
            ]
              .filter(Boolean)
              .join(" ")}
            onMouseDown={keepFocus}
            onPointerDown={keepFocus}
            onMouseEnter={() => setActiveIndex(index)}
            onClick={() => selectItem(item)}
          >
            {item.label}
          </div>
        );
      })}
      {showEmptyNote ? (
        <div className="ch-model-combobox-empty" data-model-combobox-empty="1">
          {emptyNoteText}
        </div>
      ) : null}
    </div>
  ) : null;

  return (
    <div ref={wrapperRef} className="ch-model-combobox">
      {/* C645-5：统一边框/圆角/背景/聚焦环由 .ch-combobox-control 承载（尺寸与
          .ch-settings-select 一致）；input 无独立边框，清空/箭头内嵌最右侧框内。 */}
      <div
        className={[
          "ch-combobox-control",
          disabled ? "is-disabled" : null,
        ]
          .filter(Boolean)
          .join(" ")}
      >
        <input
          ref={inputRef}
          {...inputProps}
          id={id}
          type="text"
          role="combobox"
          aria-expanded={open}
          aria-controls={listboxId}
          aria-autocomplete="list"
          aria-activedescendant={
            open && activeIndex >= 0 ? optionIdFor(activeIndex) : undefined
          }
          aria-label={ariaLabel}
          className={["ch-model-combobox-input", className].filter(Boolean).join(" ")}
          value={displayedValue}
          placeholder={placeholder}
          disabled={disabled}
          autoComplete="off"
          onChange={handleInputChange}
          onClick={handleInputClick}
          onBlur={handleBlur}
          onKeyDown={handleKeyDown}
        />
        {displayedValue !== "" ? (
          <button
            type="button"
            className="ch-model-combobox-clear"
            aria-label={t("models.comboboxClear")}
            title={t("models.comboboxClear")}
            tabIndex={-1}
            disabled={disabled}
            onMouseDown={keepFocus}
            onPointerDown={keepFocus}
            onClick={clearValue}
          >
            ×
          </button>
        ) : null}
        <button
          type="button"
          className="ch-model-combobox-toggle"
          aria-label={t("models.comboboxToggle")}
          title={t("models.comboboxToggle")}
          aria-expanded={open}
          tabIndex={-1}
          disabled={disabled}
          onMouseDown={keepFocus}
          onPointerDown={keepFocus}
          onClick={handleToggleClick}
        >
          <svg
            aria-hidden="true"
            className="ch-model-combobox-chevron"
            width="12"
            height="12"
            viewBox="0 0 12 12"
            fill="none"
            focusable="false"
          >
            <path
              d="M2.5 4L6 7.5L9.5 4"
              stroke="currentColor"
              strokeWidth="1.5"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
        </button>
      </div>
      {open && typeof document !== "undefined"
        ? createPortal(listNode, document.body)
        : null}
    </div>
  );
}
