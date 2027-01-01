import { useCallback, useEffect, useState } from "react";
import "../settings.css";

import { useT } from "../../../lib/i18n.ts";
import { fetchInstalledPlugins, toggleInstalledPlugin } from "../../sidebar/api.ts";
import type { InstalledPluginItem, InstalledPluginPrerequisites } from "../../sidebar/types.ts";
import { SettingsSection } from "../ui/index.ts";

export interface CodingHubPluginsPageProps {
  watching?: boolean;
}

export function CodingHubPluginsPage({ watching = false }: CodingHubPluginsPageProps) {
  const t = useT();
  const [plugins, setPlugins] = useState<InstalledPluginItem[]>([]);
  const [loading, setLoading] = useState(true);
  const [busyName, setBusyName] = useState<string | null>(null);
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [prereqErrors, setPrereqErrors] = useState<Record<string, InstalledPluginPrerequisites>>({});

  const load = useCallback(async () => {
    const list = await fetchInstalledPlugins();
    setPlugins(list);
    setLoading(false);
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const clearCardFeedback = (name: string) => {
    setErrors((prev) => {
      if (!(name in prev)) return prev;
      const next = { ...prev };
      delete next[name];
      return next;
    });
    setPrereqErrors((prev) => {
      if (!(name in prev)) return prev;
      const next = { ...prev };
      delete next[name];
      return next;
    });
  };

  const handleToggle = async (plugin: InstalledPluginItem, nextEnabled: boolean) => {
    if (watching || busyName !== null) return;
    setBusyName(plugin.name);
    clearCardFeedback(plugin.name);
    const result = await toggleInstalledPlugin(plugin.name, nextEnabled);
    if (result.ok) {
      setPlugins((prev) => prev.map((item) => (item.name === plugin.name ? result.plugin : item)));
    } else if (result.status === 412 || result.code === "prerequisites_not_met") {
      const prerequisites: InstalledPluginPrerequisites = result.prerequisites ?? {
        ready: false,
        missing: plugin.prerequisites.missing ?? [],
        guide: plugin.prerequisites.guide ?? "",
      };
      // 412: keep the switch off and show what is missing in place.
      setPlugins((prev) =>
        prev.map((item) => (item.name === plugin.name ? { ...item, enabled: false } : item)),
      );
      setPrereqErrors((prev) => ({ ...prev, [plugin.name]: prerequisites }));
    } else {
      setErrors((prev) => ({
        ...prev,
        [plugin.name]: t("plugins.toggleFailed", { error: result.error }),
      }));
    }
    setBusyName(null);
  };

  return (
    <section data-ch-plugins-page="1" aria-label={t("plugins.title")}>
      <SettingsSection
        title={t("plugins.title")}
        description={t("plugins.description")}
        dataSection="plugins"
      >
        {loading ? (
          <p className="ch-plugins-loading">{t("plugins.loading")}</p>
        ) : plugins.length === 0 ? (
          <p className="ch-plugins-empty" data-ch-plugins-empty="1">
            {t("plugins.empty")}
          </p>
        ) : (
          <ul className="ch-plugins-list">
            {plugins.map((plugin) => {
              const busy = busyName === plugin.name;
              const error = errors[plugin.name];
              const prereq = prereqErrors[plugin.name];
              return (
                <li className="ch-plugin-card" data-plugin-card={plugin.name} key={plugin.name}>
                  <div className="ch-plugin-main">
                    <div className="ch-plugin-head">
                      <span className="ch-plugin-name">{plugin.displayName || plugin.name}</span>
                      <span
                        className={`ch-plugin-badge${plugin.enabled ? " is-enabled" : " is-disabled"}`}
                        data-plugin-status={plugin.enabled ? "enabled" : "disabled"}
                      >
                        {plugin.enabled ? t("plugins.enabled") : t("plugins.disabled")}
                      </span>
                    </div>
                    {plugin.description !== "" && (
                      <p className="ch-plugin-desc">{plugin.description}</p>
                    )}
                    {prereq && (
                      <div
                        className="ch-plugin-prereq-error"
                        role="alert"
                        data-plugin-prereq-error={plugin.name}
                      >
                        <span className="ch-plugin-prereq-title">{t("plugins.prereqTitle")}</span>
                        <div className="ch-plugin-prereq-missing">
                          <span>{t("plugins.prereqMissingLabel")}</span>
                          <ul>
                            {prereq.missing.map((item, index) => (
                              <li key={`${plugin.name}:${index}`}>{item}</li>
                            ))}
                          </ul>
                        </div>
                        {prereq.guide.trim() !== "" && (
                          <div className="ch-plugin-prereq-guide">
                            <span>{t("plugins.prereqGuideLabel")}</span>
                            <p>{prereq.guide}</p>
                          </div>
                        )}
                      </div>
                    )}
                    {error !== undefined && (
                      <p className="ch-plugin-error" role="alert" data-plugin-error={plugin.name}>
                        {error}
                      </p>
                    )}
                  </div>
                  <label className="ch-plugin-switch">
                    <input
                      type="checkbox"
                      role="switch"
                      data-plugin-switch={plugin.name}
                      checked={plugin.enabled}
                      disabled={watching || busy}
                      aria-label={t("plugins.toggleLabel", { name: plugin.displayName || plugin.name })}
                      onChange={(event) => void handleToggle(plugin, event.target.checked)}
                    />
                    <span className="ch-plugin-switch-track" aria-hidden="true">
                      <span className="ch-plugin-switch-thumb" />
                    </span>
                  </label>
                </li>
              );
            })}
          </ul>
        )}
      </SettingsSection>
    </section>
  );
}
