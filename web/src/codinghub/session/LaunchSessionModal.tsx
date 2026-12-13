import { useEffect, useMemo, useRef, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import {
  fetchLaunchDefaults,
  type LaunchDefaultEntry,
} from "../settings/permissions/api.ts";
import { fetchProjectDetail } from "../sidebar/api.ts";
import type { CodingHubWorkspace } from "../sidebar/types.ts";
import { accessGroupOf } from "../settings/agents/accessGroup.ts";
import {
  fetchInstalledAgents,
  visibleAgentIds,
} from "../settings/agents/displayOrder.ts";
import { isHostAuthProfile, sortAuthProfiles } from "../usage/model.ts";
import { CodingHubModal } from "../ui/index.ts";
import "./LaunchSessionModal.css";
import {
  emptyAgentApiEnvironment,
  fetchAgentApiEnvironment,
  fetchExistingInstanceNames,
  fetchLaunchModelCandidates,
  fetchLaunchProfiles,
  isNativeEnvAgent,
  LAUNCH_AGENTS,
  launchPanelInstance,
  nextLaunchInstanceName,
  parseExtraArgsInput,
  type AgentApiEnvironment,
  type LaunchModelCandidates,
  type LaunchProfileSummary,
} from "./api.ts";

export interface OvisFallbackPayload {
  agent: string;
  cwd: string;
  model: string;
  effort: string;
  initialPrompt: string;
}

export interface LaunchSessionModalProps {
  open: boolean;
  workspace: CodingHubWorkspace | null;
  watching?: boolean;
  initialAgent?: string;
  fetchImpl?: typeof fetch;
  onClose: () => void;
  onLaunched: (paneAddress: string, agentStarted: boolean) => void;
  onFallbackOvisLaunch?: (payload: OvisFallbackPayload) => void;
}

function isHostDefaultLaunchProfile(p: LaunchProfileSummary): boolean {
  return isHostAuthProfile(p);
}

function pickDefaultProfileId(profiles: readonly LaunchProfileSummary[]): string {
  const ordered = sortAuthProfiles(profiles);
  if (ordered.length === 0) return "";
  const hostDefault = ordered.find((p) => isHostDefaultLaunchProfile(p));
  if (hostDefault) return hostDefault.id;
  const active = ordered.find((p) => p.isActiveDefault);
  if (active) return active.id;
  return ordered[0]!.id;
}

/** single_api 下拉只列原生 + 非 api_key 副本（绝不列未挂载的 api_key 条目）。 */
function pickSingleApiDefaultProfileId(profiles: readonly LaunchProfileSummary[]): string {
  const nonApi = sortAuthProfiles(profiles.filter((p) => p.authKind !== "api_key"));
  const hostDefault = nonApi.find((p) => isHostDefaultLaunchProfile(p));
  if (hostDefault) return hostDefault.id;
  return nonApi[0]?.id ?? "";
}

export function LaunchSessionModal({
  open,
  workspace,
  watching = false,
  initialAgent = "claude",
  fetchImpl = fetch,
  onClose,
  onLaunched,
  onFallbackOvisLaunch,
}: LaunchSessionModalProps) {
  const t = useT();
  const [agent, setAgent] = useState(initialAgent);
  const [profiles, setProfiles] = useState<LaunchProfileSummary[]>([]);
  const [apiEnvironment, setApiEnvironment] = useState<AgentApiEnvironment>(() =>
    emptyAgentApiEnvironment(initialAgent),
  );
  const [loadingProfiles, setLoadingProfiles] = useState(false);
  const [profileId, setProfileId] = useState("");
  const emptyCandidates = (): LaunchModelCandidates => ({
    models: [],
    efforts: [],
    supportsEffort: true,
    supportsModel: true,
  });
  const [candidates, setCandidates] = useState<LaunchModelCandidates>(emptyCandidates);
  const [candidatesForKey, setCandidatesForKey] = useState<string | null>(null);
  const candidatesReqSeqRef = useRef(0);
  const [model, setModel] = useState("");
  const [effort, setEffort] = useState("");
  const [fullAccess, setFullAccess] = useState(true);
  const [extraArgsText, setExtraArgsText] = useState("");
  const [initialPrompt, setInitialPrompt] = useState("");
  const [existingNames, setExistingNames] = useState<string[]>([]);
  const [submitting, setSubmitting] = useState(false);
  const [installedMap, setInstalledMap] = useState<Record<string, boolean> | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [ignoredNotice, setIgnoredNotice] = useState<string | null>(null);

  // 启动默认值优先级：全局 launch-defaults（按 agent）> roster full_access 回落。
  // dirtyRef 记录用户本次已手动修改 fullAccess/extraArgs，异步回填不得覆盖用户输入；
  // lastDefaultAgentRef 记录已应用默认值的 agent，避免无关重渲染重复回填。
  const launchDefaultsRef = useRef<Record<string, LaunchDefaultEntry> | null>(null);
  const rosterFullAccessRef = useRef<boolean | null>(null);
  const dirtyRef = useRef(false);
  const lastDefaultAgentRef = useRef<string | null>(null);
  const agentRef = useRef(agent);
  agentRef.current = agent;

  // 安装探测：成功时不列未安装 agent；失败（null）降级保留原列表（visibleAgentIds 处理）。
  useEffect(() => {
    if (!open || !workspace) return;
    let cancelled = false;
    void fetchInstalledAgents(fetchImpl).then((map) => {
      if (!cancelled) setInstalledMap(map);
    });
    return () => {
      cancelled = true;
    };
  }, [open, workspace, fetchImpl]);

  useEffect(() => {
    if (!installedMap) return;
    const visible = visibleAgentIds(
      LAUNCH_AGENTS.map((a) => a.id),
      installedMap,
    );
    if (visible.length > 0 && !visible.includes(agent) && visible[0]) {
      setAgent(visible[0]);
    }
  }, [installedMap, agent]);

  // 打开时初始化：重置临时字段 + 读取全局 launch-defaults、工作区项目 full_access 缺省值与当前实例名（用于多开递增编号）
  useEffect(() => {
    if (!open || !workspace) return;
    let cancelled = false;
    dirtyRef.current = false;
    lastDefaultAgentRef.current = null;
    launchDefaultsRef.current = null;
    rosterFullAccessRef.current = null;
    setAgent(initialAgent);
    setModel("");
    setEffort("");
    setExtraArgsText("");
    setInitialPrompt("");
    setError(null);
    setIgnoredNotice(null);
    setFullAccess(true);

    void fetchExistingInstanceNames(fetchImpl).then((names) => {
      if (!cancelled) setExistingNames(names);
    });

    void fetchLaunchDefaults(fetchImpl).then((defaults) => {
      if (cancelled) return;
      const agents = defaults.agents ?? {};
      launchDefaultsRef.current = agents;
      const currentAgent = agentRef.current;
      const entry = agents[currentAgent];
      if (entry && !dirtyRef.current) {
        lastDefaultAgentRef.current = currentAgent;
        setFullAccess(entry.fullAccess);
        setExtraArgsText(entry.extraArgs ?? "");
      }
    });

    if (workspace.kind === "project") {
      void fetchProjectDetail(workspace.dir, fetchImpl).then((res) => {
        if (!cancelled && res.ok && typeof res.data?.fullAccess === "boolean") {
          rosterFullAccessRef.current = res.data.fullAccess;
          const agents = launchDefaultsRef.current;
          const entry = agents?.[agentRef.current];
          if (!entry && !dirtyRef.current) {
            setFullAccess(res.data.fullAccess);
          }
        }
      });
    }

    return () => {
      cancelled = true;
    };
  }, [open, workspace, initialAgent, fetchImpl]);

  // 切换 agent 时拉取该 agent 的账户列表（缺省选原生账户）
  useEffect(() => {
    if (!open || !workspace) return;
    let cancelled = false;
    // 切换 agent 时跟随该 agent 的启动默认值：全局有则用全局，没有回落 roster（再回落 true）
    if (lastDefaultAgentRef.current !== agent) {
      lastDefaultAgentRef.current = agent;
      dirtyRef.current = false;
      const entry = launchDefaultsRef.current?.[agent];
      if (entry) {
        setFullAccess(entry.fullAccess);
        setExtraArgsText(entry.extraArgs ?? "");
      } else {
        setFullAccess(rosterFullAccessRef.current ?? true);
        setExtraArgsText("");
      }
    }
    setLoadingProfiles(true);
    setProfiles([]);
    setProfileId("");
    setModel("");
    setEffort("");
    setCandidates(emptyCandidates());
    setCandidatesForKey(null);
    candidatesReqSeqRef.current += 1;
    setError(null);
    const isSingleApi = accessGroupOf(agent) === "single_api";
    void Promise.all([
      fetchLaunchProfiles(agent, fetchImpl),
      isSingleApi
        ? fetchAgentApiEnvironment(agent, fetchImpl)
        : Promise.resolve(emptyAgentApiEnvironment(agent)),
    ]).then(([list, env]) => {
      if (cancelled) return;
      setProfiles(list);
      setApiEnvironment(env);
      setProfileId(
        isNativeEnvAgent(agent)
          ? ""
          : isSingleApi
            ? pickSingleApiDefaultProfileId(list)
            : pickDefaultProfileId(list),
      );
      setLoadingProfiles(false);
    });
    return () => {
      cancelled = true;
    };
  }, [open, workspace, agent, fetchImpl]);

  // 切换 agent / 账户时按 C536 三层复用链拉取模型与思考强度候选（C668 #1：立即清旧值与旧候选、乱序防覆盖、失败留空）
  useEffect(() => {
    if (!open || !workspace) return;
    if (loadingProfiles) return;
    const effectiveProfileId = isNativeEnvAgent(agent) ? "" : profileId;
    const reqKey = `${agent}::${effectiveProfileId}`;
    const seq = ++candidatesReqSeqRef.current;
    let cancelled = false;
    setModel("");
    setEffort("");
    setCandidates(emptyCandidates());
    setCandidatesForKey(null);
    void fetchLaunchModelCandidates(agent, effectiveProfileId, fetchImpl)
      .then((next) => {
        if (cancelled || seq !== candidatesReqSeqRef.current) return;
        setCandidates(next);
        setCandidatesForKey(reqKey);
      })
      .catch(() => {
        if (cancelled || seq !== candidatesReqSeqRef.current) return;
        setCandidates(emptyCandidates());
        setCandidatesForKey(reqKey);
      });
    return () => {
      cancelled = true;
    };
  }, [open, workspace, agent, profileId, loadingProfiles, fetchImpl]);

  const nativeEnvAgent = isNativeEnvAgent(agent);
  const needsHostFallback = useMemo(
    () => !loadingProfiles && !nativeEnvAgent && agent !== "omp" && profiles.length === 0,
    [loadingProfiles, agent, profiles.length, nativeEnvAgent],
  );

  const visibleLaunchAgents = useMemo(() => {
    const labelById = new Map(LAUNCH_AGENTS.map((a) => [a.id, a.label]));
    return visibleAgentIds(
      LAUNCH_AGENTS.map((a) => a.id),
      installedMap,
    ).map((id) => ({ id, label: labelById.get(id) ?? id }));
  }, [installedMap]);

  const isSingleApiAgent = accessGroupOf(agent) === "single_api";
  const visibleProfiles = useMemo(() => {
    if (!isSingleApiAgent) return sortAuthProfiles(profiles);
    return sortAuthProfiles(profiles.filter((p) => p.authKind !== "api_key"));
  }, [isSingleApiAgent, profiles]);

  const liveOverriddenFields = useMemo(() => {
    const tokens = parseExtraArgsInput(extraArgsText);
    const out: string[] = [];
    const hasModelOverride = tokens.some(
      (tok) => tok === "--model" || tok === "-m" || tok.startsWith("--model=") || tok.startsWith("-m="),
    );
    const hasEffortOverride = tokens.some(
      (tok) =>
        tok === "--effort"
        || tok === "--thinking"
        || tok.startsWith("--effort=")
        || tok.startsWith("--thinking=")
        || tok.includes("model_reasoning_effort"),
    );
    if (model.trim() && hasModelOverride) out.push("model");
    if (effort.trim() && (hasEffortOverride || (agent === "antigravity" && hasModelOverride))) out.push("effort");
    return out;
  }, [agent, effort, extraArgsText, model]);

  if (!open || !workspace) return null;

  const formatIgnoredNotice = (ignored: string[]): string | null => {
    const overridden: string[] = [];
    const unsupported: string[] = [];
    for (const item of ignored) {
      if (item.endsWith(":overridden")) overridden.push(item.slice(0, -":overridden".length));
      else unsupported.push(item);
    }
    const parts: string[] = [];
    if (overridden.length > 0) parts.push(t("launch.overriddenHint", { fields: overridden.join(", ") }));
    if (unsupported.length > 0) parts.push(t("launch.ignoredHint", { fields: unsupported.join(", ") }));
    return parts.length > 0 ? parts.join(" · ") : null;
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (submitting || watching) return;
    setError(null);
    setIgnoredNotice(null);

    // C668 #1 提交兜底：所选模型/等级不在当前 agent + 账户已就绪候选内时，不提交该值（回退跟随默认）。
    const effectiveProfileId = nativeEnvAgent ? "" : profileId;
    const currentKey = `${agent}::${effectiveProfileId}`;
    const candidatesReady = candidatesForKey === currentKey;
    const trimmedModel = model.trim();
    const trimmedEffort = effort.trim();
    const safeModel =
      candidatesReady && candidates.supportsModel && trimmedModel !== "" && candidates.models.includes(trimmedModel)
        ? trimmedModel
        : undefined;
    const safeEffort =
      candidatesReady && candidates.supportsEffort && trimmedEffort !== "" && candidates.efforts.includes(trimmedEffort)
        ? trimmedEffort
        : undefined;

    // C536 裁决：某 agent 在 panel 尚无任何账户记录时，不禁用提交，改为回落 Ovis 原链路（宿主默认环境启动）
    if (needsHostFallback) {
      onFallbackOvisLaunch?.({
        agent,
        cwd: workspace.dir,
        model: safeModel ?? "",
        effort: safeEffort ?? "",
        initialPrompt: initialPrompt.trim(),
      });
      return;
    }

    setSubmitting(true);
    const latestNames = await fetchExistingInstanceNames(fetchImpl).catch(() => existingNames);
    const instanceName = nextLaunchInstanceName(agent, latestNames.length > 0 ? latestNames : existingNames);
    const extraArgs = parseExtraArgsInput(extraArgsText);

    const res = await launchPanelInstance(
      {
        agent,
        // 原生环境四家绝不传 profileId（跨轨契约：空串）；其余 agent 传所选账户。
        profileId: effectiveProfileId,
        name: instanceName,
        cwd: workspace.dir,
        model: safeModel,
        effort: safeEffort,
        fullAccess,
        extraArgs: extraArgs.length > 0 ? extraArgs : undefined,
        initialPrompt: initialPrompt.trim() || undefined,
      },
      fetchImpl,
    );
    setSubmitting(false);

    if (!res.ok) {
      setError(res.error || t("launch.error.failed"));
      return;
    }

    const ignored = Array.isArray(res.data?.ignored) ? res.data.ignored : [];
    const notice = formatIgnoredNotice(ignored);
    if (notice) {
      setIgnoredNotice(notice);
    }

    const address = typeof res.data?.address === "string" ? res.data.address : "";
    onLaunched(address, true);
    onClose();
  };

  return (
    <CodingHubModal
      open={open}
      onClose={onClose}
      busy={submitting}
      ariaLabel={t("launch.title", { name: workspace.name })}
      className="ch-modal"
      desktopMaxWidth="560px"
      dialogProps={{ "data-launch-session-modal": "1", "data-ch-launch-dialog": "1" }}
    >
        <div className="ch-modal-head">
          <h2 className="ch-modal-title">{t("launch.title", { name: workspace.name })}</h2>
          <button type="button" className="btn btn-ghost" disabled={submitting} onClick={onClose}>✕</button>
        </div>

        <form className="ch-launch-form" onSubmit={(e) => void handleSubmit(e)} style={{ display: "flex", flexDirection: "column", gap: 10 }}>
          <label className="ch-modal-field">
            <span>{t("launch.agentLabel")}</span>
            <select
              className="select"
              data-launch-agent="1"
              value={agent}
              disabled={submitting || watching}
              onChange={(e) => setAgent(e.target.value)}
            >
              {visibleLaunchAgents.map((a) => (
                <option key={a.id} value={a.id}>{a.label}</option>
              ))}
            </select>
          </label>

          {nativeEnvAgent ? (
            <div className="ch-modal-field" data-launch-native-env="1">
              <span>{t("launch.nativeEnvHint")}</span>
            </div>
          ) : (
            <label className="ch-modal-field">
              <span>{t("launch.accountLabel")}</span>
              <select
                className="select"
                data-launch-profile="1"
                value={profileId}
                disabled={submitting || watching || loadingProfiles || profiles.length === 0}
                onChange={(e) => {
                  const nextProfileId = e.target.value;
                  setProfileId(nextProfileId);
                  setModel("");
                  setEffort("");
                  setCandidates(emptyCandidates());
                  setCandidatesForKey(null);
                  candidatesReqSeqRef.current += 1;
                }}
              >
                {agent === "omp" && (
                  <option value="">{t("launch.hostDefaultAccount")}</option>
                )}
                {profiles.length === 0 && agent !== "omp" && (
                  <option value="">{t("launch.noAccountOption")}</option>
                )}
                {visibleProfiles.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name}
                    {p.isHostDefault || p.accountMode === "host_default" ? ` (${t("launch.nativeTag")})` : ""}
                  </option>
                ))}
                {isSingleApiAgent &&
                  profiles.length > 0 &&
                  (apiEnvironment.mountedProfileId ? (
                    <option value={apiEnvironment.mountedProfileId}>
                      {t("launch.apiMountedOption", {
                        name:
                          apiEnvironment.mountedName ??
                          profiles.find((p) => p.id === apiEnvironment.mountedProfileId)?.name ??
                          apiEnvironment.mountedProfileId,
                      })}
                    </option>
                  ) : (
                    <option value="" disabled>
                      {t("launch.apiUnmountedOption")}
                    </option>
                  ))}
              </select>
            </label>
          )}

          {needsHostFallback && (
            <div className="ch-modal-warn" data-launch-host-fallback-hint="1">
              {t("launch.noAccountFallbackHint")}
            </div>
          )}

          <div className="ch-launch-model-row">
            <label className="ch-modal-field ch-launch-model-field">
              <span>{t("launch.modelLabel")}</span>
              <select
                id="ch-launch-model-input"
                className="select"
                data-launch-model="1"
                aria-label={t("launch.modelLabel")}
                value={model}
                disabled={submitting || watching || !candidates.supportsModel}
                onChange={(e) => setModel(e.target.value)}
              >
                <option value="">{t("launch.modelDefault")}</option>
                {candidates.models.map((m) => (
                  <option key={m} value={m}>{m}</option>
                ))}
              </select>
            </label>

            <label className="ch-modal-field ch-launch-effort-field">
              <span>{t("launch.effortLabel")}</span>
              <select
                className="select"
                data-launch-effort="1"
                value={effort}
                disabled={submitting || watching || !candidates.supportsEffort}
                onChange={(e) => setEffort(e.target.value)}
              >
                <option value="">{t("launch.effortDefault")}</option>
                {candidates.efforts.map((lv) => (
                  <option key={lv} value={lv}>{lv}</option>
                ))}
              </select>
            </label>
          </div>

          <label className="ch-modal-row" style={{ fontSize: "var(--fs-sm)", cursor: "pointer" }}>
            <input
              type="checkbox"
              data-launch-full-access="1"
              checked={fullAccess}
              disabled={submitting || watching}
              onChange={(e) => { dirtyRef.current = true; setFullAccess(e.target.checked); }}
            />
            <span>{t("launch.fullAccessLabel")}</span>
          </label>

          <label className="ch-modal-field">
            <span>{t("launch.extraArgsLabel")}</span>
            <input
              type="text"
              className="input"
              data-launch-extra-args="1"
              value={extraArgsText}
              placeholder={t("launch.extraArgsPlaceholder")}
              disabled={submitting || watching}
              onChange={(e) => { dirtyRef.current = true; setExtraArgsText(e.target.value); }}
            />
            <span className="ch-modal-hint" data-launch-extra-args-hint="1">
              {t("launch.extraArgsModelHint")}
            </span>
          </label>

          <label className="ch-modal-field">
            <span>{t("launch.initialPromptLabel")}</span>
            <textarea
              className="input"
              rows={3}
              data-launch-initial-prompt="1"
              value={initialPrompt}
              placeholder={t("launch.initialPromptPlaceholder")}
              disabled={submitting || watching}
              onChange={(e) => setInitialPrompt(e.target.value)}
            />
          </label>

          {liveOverriddenFields.length > 0 && (
            <p className="ch-history-risk-hint" role="status" data-launch-override-hint="1">
              {t("launch.overriddenHint", { fields: liveOverriddenFields.join(", ") })}
            </p>
          )}
          {ignoredNotice && <p className="ch-history-risk-hint" role="status">{ignoredNotice}</p>}
          {error && <p className="ch-modal-err" role="alert">{error}</p>}

          <div className="ch-modal-foot">
            <button type="button" className="btn" disabled={submitting} onClick={onClose}>
              {t("workspace.action.cancel")}
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              data-launch-submit="1"
              disabled={submitting || watching || loadingProfiles}
            >
              {submitting ? t("launch.submitting") : t("launch.submit")}
            </button>
          </div>
        </form>
    </CodingHubModal>
  );
}
