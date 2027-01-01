import "./settings.css";

import { useT } from "../../lib/i18n.ts";
import { SettingsSection } from "./ui/index.ts";

export type McpServerTransport = "local" | "remote";

export type McpConnectionStatus = "connected" | "disconnected" | "error" | "unknown";

export interface McpServerEntry {
  id: string;
  name: string;
  description: string;
  transport: McpServerTransport;
  command?: string;
  url?: string;
  agents: string[];
  enabled: boolean;
  status: McpConnectionStatus;
}

/**
 * Placeholder MCP client registry. Returns an empty list without issuing any network requests.
 */
export function listMcpServers(): McpServerEntry[] {
  return [];
}

export function CodingHubMcpSettingsPage() {
  const t = useT();
  const servers = listMcpServers();

  return (
    <div className="ch-settings-page" data-codinghub-mcp-page="1">
      <SettingsSection title={t("mcp.title")} description={t("mcp.description")}>
        {servers.length === 0 ? (
          <p className="ch-settings-empty" data-mcp-empty="1">
            {t("mcp.empty")}
          </p>
        ) : null}
      </SettingsSection>
    </div>
  );
}
