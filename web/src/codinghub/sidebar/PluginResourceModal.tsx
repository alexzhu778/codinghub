import { useEffect, useState } from "react";
import { ExternalLink, X } from "lucide-react";

import { Markdown } from "../../components/Markdown.tsx";
import { useT } from "../../lib/i18n.ts";
import { CodingHubModal } from "../ui/CodingHubModal.tsx";
import { fetchPluginChatResource } from "./api.ts";
import type { PluginChatResourcePreview } from "./types.ts";

export interface PluginResourceModalProps {
  pluginName: string;
  url: string;
  dir?: string;
  onClose: () => void;
  fetchImpl?: typeof fetch;
}

export function PluginResourceModal({
  pluginName,
  url,
  dir,
  onClose,
  fetchImpl = fetch,
}: PluginResourceModalProps) {
  const t = useT();
  const [preview, setPreview] = useState<PluginChatResourcePreview | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setPreview(null);
    fetchPluginChatResource(pluginName, url, dir, fetchImpl)
      .then((res) => {
        if (cancelled) return;
        setPreview(res);
      })
      .catch((err) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [pluginName, url, dir, fetchImpl]);

  const openUrl = preview?.url || url;
  const displayTitle = preview?.title || url;

  return (
    <CodingHubModal
      open
      onClose={onClose}
      desktopMaxWidth="820px"
      className="ch-modal ch-pchat-resource-modal"
      ariaLabel={displayTitle}
      dialogProps={{ "data-plugin-resource-modal": "1" }}
    >
      <div className="ch-pchat-resource-header">
        <div className="ch-pchat-resource-title-wrap">
          <h3 className="ch-pchat-resource-title" data-plugin-resource-title="1">
            {displayTitle}
          </h3>
          {preview?.mimeType && (
            <span className="ch-pchat-resource-mime" data-plugin-resource-mime="1">
              {preview.mimeType}
            </span>
          )}
        </div>
        <div className="ch-pchat-resource-actions">
          <a
            href={openUrl}
            target="_blank"
            rel="noopener noreferrer"
            className="btn btn-ghost ch-pchat-resource-ext-link"
            data-plugin-resource-open-external="1"
          >
            <ExternalLink size={13} aria-hidden="true" />
            <span>{t("pluginChat.resource.openOriginal")}</span>
          </a>
          <button
            type="button"
            className="btn btn-ghost ch-pchat-resource-close-btn"
            data-plugin-resource-close="1"
            aria-label={t("pluginChat.resource.close")}
            onClick={onClose}
          >
            <X size={15} aria-hidden="true" />
          </button>
        </div>
      </div>

      <div className="ch-pchat-resource-body">
        {loading ? (
          <div className="ch-pchat-resource-state" data-plugin-resource-loading="1">
            {t("pluginChat.resource.loading")}
          </div>
        ) : error ? (
          <div className="ch-pchat-resource-state is-fallback" data-plugin-resource-error="1">
            <p className="ch-pchat-resource-reason">
              {t("pluginChat.resource.loadFailed", { error })}
            </p>
            <a
              href={openUrl}
              target="_blank"
              rel="noopener noreferrer"
              className="btn ch-pchat-resource-fallback-btn"
              data-plugin-resource-fallback-open="1"
            >
              <ExternalLink size={14} aria-hidden="true" />
              <span>{t("pluginChat.resource.openOriginal")}</span>
            </a>
          </div>
        ) : preview && preview.supported ? (
          <>
            {preview.truncated && (
              <p className="ch-pchat-resource-truncated" data-plugin-resource-truncated="1">
                {t("pluginChat.resource.truncated")}
              </p>
            )}
            {preview.kind === "markdown" ? (
              <div className="ch-pchat-resource-md" data-plugin-resource-markdown="1">
                <Markdown>{preview.content}</Markdown>
              </div>
            ) : (
              <pre className="ch-pchat-resource-pre" data-plugin-resource-pre="1">
                {preview.content}
              </pre>
            )}
          </>
        ) : (
          <div className="ch-pchat-resource-state is-fallback" data-plugin-resource-unsupported="1">
            <p className="ch-pchat-resource-reason">
              {preview?.reason || t("pluginChat.resource.unsupported")}
            </p>
            <a
              href={openUrl}
              target="_blank"
              rel="noopener noreferrer"
              className="btn ch-pchat-resource-fallback-btn"
              data-plugin-resource-fallback-open="1"
            >
              <ExternalLink size={14} aria-hidden="true" />
              <span>{t("pluginChat.resource.openOriginal")}</span>
            </a>
          </div>
        )}
      </div>
    </CodingHubModal>
  );
}
