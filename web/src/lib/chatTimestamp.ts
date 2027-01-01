import type { Translate } from "./i18n.ts";

export interface ChatTimestamp {
  label: string;
  full: string;
}

const DAY_MS = 86_400_000;

export function formatChatTimestamp(
  ts: string | null,
  nowMs: number,
  locale: string,
  t: Translate,
  opts?: { withSeconds?: boolean; approx?: boolean },
): ChatTimestamp | null {
  if (ts === null) return null;
  const date = new Date(ts);
  if (Number.isNaN(date.getTime())) return null;
  const approx = opts?.approx === true;
  const pfx = !approx ? "" : locale.startsWith("zh") ? "约 " : locale.startsWith("ja") ? "約 " : locale.startsWith("ko") ? "약 " : "~";
  const time = date.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" });
  const full = pfx + date.toLocaleString(locale, { dateStyle: "full", timeStyle: approx ? "short" : "medium" });
  const now = new Date(nowMs);
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const startOfDay = new Date(date.getFullYear(), date.getMonth(), date.getDate()).getTime();
  // rounded so a 23 or 25 hour DST day still counts as one day
  const dayDiff = Math.round((startOfToday - startOfDay) / DAY_MS);
  if (dayDiff <= 0) {
    const label = !approx && opts?.withSeconds === true
      ? date.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit", second: "2-digit" })
      : time;
    return { label: pfx + label, full };
  }
  if (dayDiff === 1) return { label: pfx + t("yesterday at {time}", { time }), full };
  const day = date.toLocaleDateString(locale, date.getFullYear() === now.getFullYear()
    ? { month: "numeric", day: "numeric" }
    : { year: "numeric", month: "numeric", day: "numeric" });
  return { label: `${pfx}${day} ${time}`, full };
}
