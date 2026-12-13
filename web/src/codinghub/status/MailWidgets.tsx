import { useEffect, useRef, useState } from "react";
import { useT } from "../../lib/i18n.ts";
import { copyText, selectContents } from "../../lib/clipboard.ts";
import type { MailCopyCard, MailPaneState, MailStuckCard } from "./types.ts";

export interface MailWidgetsProps {
  paneId: string;
  mailState: MailPaneState | undefined;
  onRefresh: () => void;
  fetchImpl?: typeof fetch;
}

export function computePreviewSeconds(until?: number, nowMs = Date.now()): number {
  const ts = Number(until) || 0;
  return ts > 0 ? Math.max(0, Math.ceil((ts - nowMs) / 1000)) : 10;
}

export function getVisibleMailWidgets(mailState: MailPaneState | undefined) {
  const phase = String(mailState?.phase || "");
  const locked = phase === "locked";
  const manualClear = Boolean(mailState?.manualClear === true);
  const cards = Array.isArray(mailState?.cards) ? mailState.cards : [];
  const stuckCards = Array.isArray(mailState?.stuckCards) ? mailState.stuckCards : [];
  return {
    showPreview: !locked && phase === "preview",
    showBanner: !locked && manualClear,
    showCards: !locked && cards.length > 0,
    showStuckCards: !locked && stuckCards.length > 0,
    cards,
    stuckCards,
    manualClearStashIds: Array.isArray(mailState?.manualClearStashIds)
      ? mailState.manualClearStashIds.filter(Boolean)
      : [],
  };
}

function MailCopyCardView({
  card,
  fetchImpl,
}: {
  card: MailCopyCard;
  fetchImpl: typeof fetch;
}) {
  const t = useT();
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const [copied, setCopied] = useState(false);
  const [copyFailedManual, setCopyFailedManual] = useState(false);

  const handleCopy = async () => {
    const text = String(card.text ?? "");
    let ok = false;
    try {
      ok = await copyText(text, bodyRef.current);
    } catch {
      ok = false;
    }
    if (ok) {
      setCopied(true);
      setCopyFailedManual(false);
    } else {
      // 复制失败：选中卡片文字并提示手动复制，不冒充已复制成功。
      if (bodyRef.current) {
        try {
          selectContents(bodyRef.current);
        } catch {
          // 无 DOM 选择环境时仅保留手动提示。
        }
      }
      setCopied(false);
      setCopyFailedManual(true);
    }
    try {
      fetchImpl("/_portal/api/mail/copied", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ stash_id: String(card.stashId ?? "") }),
      }).catch(() => {});
    } catch {
      // ignore
    }
  };

  return (
    <div className="ch-mail-card" data-ch-mail-card={card.stashId}>
      <div className="ch-mail-card-title">{t("status.mail.copyTitle")}</div>
      <div className="ch-mail-card-text" ref={bodyRef}>
        {String(card.text ?? "")}
      </div>
      <button type="button" className="ch-mail-copy-btn" onClick={() => void handleCopy()}>
        {copied ? t("status.mail.copied") : t("status.mail.copy")}
      </button>
      {copyFailedManual && (
        <span role="status" data-mail-copy-manual="1" className="ch-mail-copy-manual">
          {t("status.mail.copyFailedManual")}
        </span>
      )}
    </div>
  );
}

function MailStuckCardView({
  card,
  onRefresh,
  fetchImpl,
}: {
  card: MailStuckCard;
  onRefresh: () => void;
  fetchImpl: typeof fetch;
}) {
  const t = useT();
  const [busy, setBusy] = useState(false);
  const [errMsg, setErrMsg] = useState<string | null>(null);

  const handleDiscard = async () => {
    setBusy(true);
    setErrMsg(null);
    try {
      const r = await fetchImpl("/_portal/api/mail/recall", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ id: String(card.id ?? "") }),
      });
      const j = (await r.json().catch(() => null)) as { ok?: boolean; code?: string; error?: string } | null;
      if (!j || j.ok === false) {
        setErrMsg(String(j?.code || j?.error || "unknown"));
        setBusy(false);
      }
    } catch {
      setErrMsg("network");
      setBusy(false);
    }
    onRefresh();
  };

  return (
    <div className="ch-mail-stuck-card" data-ch-mail-stuck-card={card.id}>
      <div className="ch-mail-card-title">
        {errMsg
          ? t("status.mail.discardFailed", { err: errMsg })
          : t("status.mail.stuckTitle", { reason: String(card.reason || "unknown") })}
      </div>
      <div className="ch-mail-stuck-id">{String(card.id ?? "")}</div>
      <button
        type="button"
        className="ch-mail-discard-btn"
        disabled={busy}
        onClick={() => void handleDiscard()}
      >
        {t("status.mail.discard")}
      </button>
    </div>
  );
}

export function MailWidgets({
  paneId,
  mailState,
  onRefresh,
  fetchImpl = fetch,
}: MailWidgetsProps) {
  const t = useT();
  const {
    showPreview,
    showBanner,
    showCards,
    showStuckCards,
    cards,
    stuckCards,
    manualClearStashIds,
  } = getVisibleMailWidgets(mailState);

  const [nowMs, setNowMs] = useState(() => Date.now());
  const [bannerBusy, setBannerBusy] = useState(false);
  const [discardBusy, setDiscardBusy] = useState(false);
  const [bannerText, setBannerText] = useState<string | null>(null);

  useEffect(() => {
    if (!showPreview) return;
    setNowMs(Date.now());
    const timer = setInterval(() => setNowMs(Date.now()), 500);
    return () => clearInterval(timer);
  }, [showPreview, mailState?.until]);

  useEffect(() => {
    if (!showBanner) {
      setBannerText(null);
      setBannerBusy(false);
      setDiscardBusy(false);
    }
  }, [showBanner]);

  const handleManualSend = async () => {
    setBannerBusy(true);
    try {
      const r = await fetchImpl("/_portal/api/mail/manual-send", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ pane_id: paneId }),
      });
      const j = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (j && j.ok === false && j.error === "not_empty") {
        setBannerText(t("status.mail.notEmpty"));
      }
      onRefresh();
    } catch {
      // ignore
    } finally {
      setBannerBusy(false);
    }
  };

  const handleDiscardManualClear = async () => {
    setDiscardBusy(true);
    try {
      for (const stashId of manualClearStashIds) {
        const r = await fetchImpl("/_portal/api/mail/recall", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ stash_id: stashId }),
        });
        const j = (await r.json().catch(() => null)) as { ok?: boolean; code?: string; error?: string } | null;
        if (j && j.ok === false) {
          setBannerText(t("status.mail.discardFailed", { err: String(j.code || j.error || "unknown") }));
          break;
        }
      }
      onRefresh();
    } catch {
      // ignore
    } finally {
      setDiscardBusy(false);
    }
  };

  if (!showPreview && !showBanner && !showCards && !showStuckCards) return null;

  return (
    <>
      {showPreview ? (
        <div className="ch-mail-preview" data-ch-mail-preview="1">
          {t("status.mail.preview", { sec: computePreviewSeconds(mailState?.until, nowMs) })}
        </div>
      ) : null}

      {showBanner ? (
        <div className="ch-mail-banner" data-ch-mail-banner="1">
          <span className="ch-mail-banner-text">
            {bannerText ?? t("status.mail.manualClearPrompt")}
          </span>
          <button
            type="button"
            className="ch-mail-send-btn"
            disabled={bannerBusy}
            onClick={() => void handleManualSend()}
          >
            {t("status.mail.sendNow")}
          </button>
          {manualClearStashIds.length > 0 ? (
            <button
              type="button"
              className="ch-mail-discard-btn"
              disabled={discardBusy}
              onClick={() => void handleDiscardManualClear()}
            >
              {t("status.mail.discard")}
            </button>
          ) : null}
        </div>
      ) : null}

      {showCards ? (
        <div className="ch-mail-cards" data-ch-mail-cards="1">
          {cards.map((card) => (
            <MailCopyCardView key={card.stashId} card={card} fetchImpl={fetchImpl} />
          ))}
        </div>
      ) : null}

      {showStuckCards ? (
        <div className="ch-mail-stuck-cards" data-ch-mail-stuck-cards="1">
          {stuckCards.map((card) => (
            <MailStuckCardView
              key={card.id}
              card={card}
              onRefresh={onRefresh}
              fetchImpl={fetchImpl}
            />
          ))}
        </div>
      ) : null}
    </>
  );
}
