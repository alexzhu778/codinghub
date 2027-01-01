import { memo } from "react";

import { formatChatTimestamp } from "../lib/chatTimestamp.ts";
import { currentLocale, useT } from "../lib/i18n.ts";
import { useLocalDay } from "../lib/localDay.ts";

// A streaming turn re-renders on every delta; its time does not change, and a full date format is costly.
export const TurnTime = memo(function TurnTime({ ts, focusable = true, withSeconds = false, approx = false }: { ts: string | null; focusable?: boolean; withSeconds?: boolean; approx?: boolean }) {
  const t = useT();
  const today = useLocalDay();
  const stamp = formatChatTimestamp(ts, today, currentLocale(), t, { withSeconds, approx });
  if (stamp === null) return null;
  return <time className="chat-time" dateTime={ts ?? undefined} title={stamp.full} tabIndex={focusable ? 0 : undefined}>{stamp.label}</time>;
});
