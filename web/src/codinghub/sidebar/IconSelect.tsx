import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { Terminal } from "lucide-react";

import { AgentMark } from "../../components/AgentMark.tsx";

export interface IconSelectOption {
  value: string;
  label: string;
  icon?: string | null;
}

export interface IconSelectProps {
  value: string;
  options: readonly IconSelectOption[];
  ariaLabel: string;
  disabled?: boolean;
  onChange: (value: string) => void;
}

function OptionGlyph({ icon }: { icon?: string | null }) {
  if (!icon) return null;
  if (icon === "shell") {
    return (
      <span className="ch-sb-agent-icon is-shell" data-option-icon="shell" aria-hidden="true">
        <Terminal size={12} />
      </span>
    );
  }
  return (
    <span className="ch-sb-agent-icon" data-option-icon={icon} aria-hidden="true">
      <AgentMark agent={icon} size={14} />
    </span>
  );
}

export function IconSelect({
  value,
  options,
  ariaLabel,
  disabled = false,
  onChange,
}: IconSelectProps) {
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(0);
  const wrapRef = useRef<HTMLDivElement | null>(null);

  const selectedIndex = Math.max(0, options.findIndex((o) => o.value === value));
  const selected = options[selectedIndex] ?? options[0] ?? null;

  useEffect(() => {
    if (!open) return;
    setActiveIndex(selectedIndex);
    const onDocDown = (e: MouseEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [open, selectedIndex]);

  const handleKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    if (disabled) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      if (!open) {
        setOpen(true);
        setActiveIndex(selectedIndex);
      } else {
        setActiveIndex((prev) => (prev + 1) % Math.max(1, options.length));
      }
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (!open) {
        setOpen(true);
        setActiveIndex(selectedIndex);
      } else {
        setActiveIndex((prev) => (prev - 1 + Math.max(1, options.length)) % Math.max(1, options.length));
      }
    } else if (e.key === "Enter" || e.key === " ") {
      if (open) {
        e.preventDefault();
        const picked = options[activeIndex];
        if (picked) onChange(picked.value);
        setOpen(false);
      }
    } else if (e.key === "Escape" && open) {
      e.preventDefault();
      setOpen(false);
    }
  };

  return (
    <div className="ch-icon-select" ref={wrapRef}>
      <button
        type="button"
        className="select ch-icon-select-trigger"
        role="combobox"
        aria-label={ariaLabel}
        aria-expanded={open}
        aria-haspopup="listbox"
        disabled={disabled}
        onClick={() => setOpen((v) => !v)}
        onKeyDown={handleKeyDown}
      >
        <span className="ch-icon-select-value">
          <OptionGlyph icon={selected?.icon} />
          <span className="ch-icon-select-label">{selected?.label ?? ""}</span>
        </span>
        <span className="ch-icon-select-caret" aria-hidden="true">▾</span>
      </button>

      {open && (
        <div className="ch-icon-select-list" role="listbox" aria-label={ariaLabel}>
          {options.map((opt, idx) => {
            const isSelected = opt.value === value;
            const isActive = idx === activeIndex;
            return (
              <button
                key={`${opt.value}-${idx}`}
                type="button"
                role="option"
                aria-selected={isSelected}
                className={`ch-icon-select-option${isSelected ? " is-selected" : ""}${isActive ? " is-active" : ""}`}
                onMouseEnter={() => setActiveIndex(idx)}
                onClick={() => {
                  onChange(opt.value);
                  setOpen(false);
                }}
              >
                <OptionGlyph icon={opt.icon} />
                <span className="ch-icon-select-label">{opt.label}</span>
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}
