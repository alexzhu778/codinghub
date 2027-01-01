import { useCallback, useEffect, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import { CodingHubModal } from "../ui/index.ts";
import { browseDirectory, createWorkspace, preflightWorkspace } from "./api.ts";
import {
  detectWorkspacePathConflict,
  expandHomePath,
  formatHomePath,
  lastPathSegment,
  normalizeDirPath,
} from "./logic.ts";
import type { CodingHubWorkspace, VerifierMode, WorkspaceKind, WorkspacePreflightResponse } from "./types.ts";

export interface NewWorkspaceModalProps {
  open: boolean;
  existingWorkspaces: readonly CodingHubWorkspace[];
  onClose: () => void;
  onCreated: () => void;
}

const SEAT_NAME_RE = /^[a-z][a-z0-9_-]{0,31}$/;
const RESERVED_SEAT_NAMES = new Set(["human", "watchdog", "rotate", "courier", "system", "unknown", "subcli"]);

function withTrailingSlash(displayPath: string): string {
  const trimmed = displayPath.replace(/\/+$/, "");
  return trimmed ? `${trimmed}/` : "~/";
}

export function NewWorkspaceModal({
  open,
  existingWorkspaces,
  onClose,
  onCreated,
}: NewWorkspaceModalProps) {
  const t = useT();
  const [kind, setKind] = useState<WorkspaceKind>("chat");
  const [sourceMode, setSourceMode] = useState<"existing" | "new">("existing");
  const [homeDir, setHomeDir] = useState("");
  const [browsePath, setBrowsePath] = useState("~");
  const [browseParent, setBrowseParent] = useState<string | null>(null);
  const [browseDirs, setBrowseDirs] = useState<string[]>([]);
  const [selectedDir, setSelectedDir] = useState("");
  const [newFolderPath, setNewFolderPath] = useState("~/");
  const [displayName, setDisplayName] = useState("");
  const [displayNameManual, setDisplayNameManual] = useState(false);
  const [loadingDirs, setLoadingDirs] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [preflight, setPreflight] = useState<WorkspacePreflightResponse | null>(null);
  const [reuseProject, setReuseProject] = useState(true);
  const [enableArchitect, setEnableArchitect] = useState(false);
  const [architectName, setArchitectName] = useState("architect");
  const [verifierMode, setVerifierMode] = useState<VerifierMode>("standalone");
  const [verifierName, setVerifierName] = useState("verifier");

  const loadBrowse = useCallback(
    async (targetPath: string, isInitial = false) => {
      setLoadingDirs(true);
      setError(null);
      const res = await browseDirectory(targetPath);
      setLoadingDirs(false);
      if (!res.ok || !res.data) {
        setError(res.error || t("workspace.error.browseFailed"));
        return;
      }
      const nextHome = isInitial ? normalizeDirPath(res.data.path) : homeDir;
      if (isInitial && nextHome) setHomeDir(nextHome);
      setBrowsePath(res.data.path);
      setBrowseParent(res.data.parent ?? null);
      setBrowseDirs(Array.isArray(res.data.dirs) ? res.data.dirs : []);
      const displayBase = formatHomePath(res.data.path, nextHome || res.data.path);
      setNewFolderPath(withTrailingSlash(displayBase));
      if (!isInitial) {
        setSelectedDir(displayBase);
      }
    },
    [homeDir, t],
  );

  useEffect(() => {
    if (!open) return;
    setKind("chat");
    setSourceMode("existing");
    setSelectedDir("");
    setNewFolderPath("~/");
    setDisplayName("");
    setDisplayNameManual(false);
    setError(null);
    setPreflight(null);
    setReuseProject(true);
    setEnableArchitect(false);
    setArchitectName("architect");
    setVerifierMode("standalone");
    setVerifierName("verifier");
    void loadBrowse("~", true);
  }, [open, loadBrowse]);

  if (!open) return null;

  const effectiveHome = homeDir || normalizeDirPath(browsePath);
  const displayBrowsePath = formatHomePath(browsePath, effectiveHome);
  const atHomeRoot =
    browseParent === null ||
    browseParent === "" ||
    normalizeDirPath(browseParent) === normalizeDirPath(browsePath) ||
    normalizeDirPath(browsePath) === normalizeDirPath(effectiveHome);

  const resolveSubmitTarget = () => {
    if (sourceMode === "existing") {
      const chosen = selectedDir.trim() || browsePath;
      return { dir: expandHomePath(chosen, effectiveHome), kind };
    }
    const expanded = expandHomePath(newFolderPath, effectiveHome).replace(/\/+$/, "");
    const idx = expanded.lastIndexOf("/");
    const parent = idx > 0 ? expanded.slice(0, idx) : effectiveHome;
    const folderName = idx >= 0 ? expanded.slice(idx + 1) : expanded;
    return { parent, folderName, kind };
  };

  const handleModeSwitch = (nextMode: "existing" | "new") => {
    setSourceMode(nextMode);
    setPreflight(null);
    setError(null);
    if (nextMode === "new") {
      const baseDisplay = selectedDir ? formatHomePath(selectedDir, effectiveHome) : displayBrowsePath;
      const prefilled = withTrailingSlash(baseDisplay);
      setNewFolderPath(prefilled);
      if (!displayNameManual) setDisplayName("");
    }
  };

  const handleNewFolderPathChange = (nextVal: string) => {
    setNewFolderPath(nextVal);
    setPreflight(null);
    if (!displayNameManual) {
      const trimmed = nextVal.trim();
      if (trimmed.endsWith("/")) {
        setDisplayName("");
      } else {
        setDisplayName(lastPathSegment(trimmed));
      }
    }
  };

  const handleExistingDirChange = (nextVal: string) => {
    setSelectedDir(nextVal);
    setPreflight(null);
    if (!displayNameManual) {
      setDisplayName(lastPathSegment(nextVal));
    }
  };

  const validateProjectTeamDraft = (): string | null => {
    const names = ["leader"];
    if (enableArchitect) {
      const a = architectName.trim();
      if (!a || !SEAT_NAME_RE.test(a)) return t("team.error.invalidCodename", { name: a || "architect" });
      if (RESERVED_SEAT_NAMES.has(a)) return t("team.error.reservedCodename", { name: a });
      if (names.includes(a)) return t("team.error.duplicateCodename", { name: a });
      names.push(a);
    }
    if (verifierMode === "standalone") {
      const v = verifierName.trim();
      if (!v || !SEAT_NAME_RE.test(v)) return t("team.error.invalidCodename", { name: v || "verifier" });
      if (RESERVED_SEAT_NAMES.has(v)) return t("team.error.reservedCodename", { name: v });
      if (names.includes(v)) return t("team.error.duplicateCodename", { name: v });
      names.push(v);
    }
    return null;
  };

  const handleToggleNewArchitect = (checked: boolean) => {
    setEnableArchitect(checked);
    if (!checked && verifierMode === "architect") {
      setVerifierMode("leader");
    }
  };

  const runPreflight = async () => {
    setError(null);
    if (kind === "project") {
      const teamErr = validateProjectTeamDraft();
      if (teamErr) {
        setError(teamErr);
        return;
      }
    }
    const targetPayload = resolveSubmitTarget();
    if (sourceMode === "new" && !targetPayload.folderName?.trim()) {
      setError(t("workspace.error.folderNameRequired"));
      return;
    }
    setSubmitting(true);
    const res = await preflightWorkspace(targetPayload);
    setSubmitting(false);
    if (!res.ok || !res.data) {
      setError(res.error || t("workspace.error.preflightFailed"));
      return;
    }
    const pf = res.data;
    if (pf.conflict) {
      setError(t(`workspace.conflict.${pf.conflict}`));
      return;
    }
    // ⑨-2: 选「聊天」但目标文件夹带完整项目结构 → 强警示并提供「改为按项目加入（沿用结构）」
    if (pf.hasProjectStructure && kind === "chat") {
      setReuseProject(true);
      setPreflight(pf);
      return;
    }
    if (pf.hasProjectStructure && kind === "project") {
      setReuseProject(true);
      setPreflight(pf);
      return;
    }
    // S3 (C810/M3): chat 与 project 一样，目标目录非空时都必须进入备份确认态
    if (!pf.empty) {
      setReuseProject(false);
      setPreflight(pf);
      return;
    }
    await submitCreate({ confirmBak: false, reuseProject: false });
  };

  const submitCreate = async (opts: {
    confirmBak: boolean;
    reuseProject: boolean;
    overrideKind?: WorkspaceKind;
  }) => {
    setSubmitting(true);
    setError(null);
    const targetPayload = resolveSubmitTarget();
    const finalKind = opts.overrideKind ?? kind;
    const fallbackName = sourceMode === "existing"
      ? lastPathSegment(selectedDir.trim() || browsePath)
      : lastPathSegment(newFolderPath);
    const nameValue = displayName.trim() || fallbackName;
    const res = await createWorkspace({
      ...targetPayload,
      kind: finalKind,
      name: nameValue || undefined,
      confirmBak: opts.confirmBak,
      reuseProject: opts.reuseProject,
      ...(finalKind === "project" && !opts.reuseProject
        ? {
            verifierMode,
            architect: enableArchitect ? { enabled: true, name: architectName.trim() || "architect" } : { enabled: false },
            ...(verifierMode === "standalone" ? { verifierName: verifierName.trim() || "verifier" } : {}),
          }
        : {}),
    });
    setSubmitting(false);
    if (!res.ok) {
      // S3 (C810/M3): 竞态下服务端仍要求备份确认 → 自动切回备份确认态，而非停留在失败态
      if (res.code === "bak_confirm_required") {
        const rec = (res.data ?? null) as unknown as Record<string, unknown> | null;
        const rawEntries = rec && Array.isArray(rec.entries) ? rec.entries : [];
        const entries = rawEntries.filter((item): item is string => typeof item === "string");
        const entryCount = rec && typeof rec.entryCount === "number" ? rec.entryCount : entries.length;
        const normalizedDir = rec && typeof rec.normalizedDir === "string" ? rec.normalizedDir : "";
        setReuseProject(false);
        setPreflight({
          ok: true,
          normalizedDir,
          exists: true,
          empty: false,
          entries,
          entryCount,
          registered: null,
          conflict: null,
          hasProjectStructure: rec?.hasProjectStructure === true,
          agentsMdSigned: rec?.agentsMdSigned === true,
          swapOnly: rec?.swapOnly === true,
        });
        setError(null);
        return;
      }
      setError(res.error || t("workspace.error.createFailed"));
      return;
    }
    setPreflight(null);
    onCreated();
    onClose();
  };

  const displaySelectedDir = selectedDir
    ? formatHomePath(selectedDir, effectiveHome)
    : "";

  return (
    <CodingHubModal
      busy={submitting}
      onClose={onClose}
      className="ch-modal"
      desktopMaxWidth="560px"
      ariaLabel={t("workspace.new.title")}
    >
        <div className="ch-modal-head">
          <h2 className="ch-modal-title">{t("workspace.new.title")}</h2>
          <button type="button" className="btn btn-ghost" disabled={submitting} onClick={onClose}>✕</button>
        </div>

        <div className="ch-modal-field">
          <span>{t("workspace.new.kindLabel")}</span>
          <div className="ch-modal-row">
            <button
              type="button"
              className={`btn${kind === "chat" ? " btn-primary" : ""}`}
              onClick={() => { setKind("chat"); setPreflight(null); }}
            >
              {t("workspace.kind.chat")}
            </button>
            <button
              type="button"
              className={`btn${kind === "project" ? " btn-primary" : ""}`}
              onClick={() => { setKind("project"); setPreflight(null); }}
            >
              {t("workspace.kind.project")}
            </button>
          </div>
        </div>

        <div className="ch-modal-field">
          <span>{t("workspace.new.folderModeLabel")}</span>
          <div className="ch-modal-row">
            <button
              type="button"
              className={`btn${sourceMode === "existing" ? " btn-primary" : ""}`}
              onClick={() => handleModeSwitch("existing")}
            >
              {t("workspace.new.existingFolder")}
            </button>
            <button
              type="button"
              className={`btn${sourceMode === "new" ? " btn-primary" : ""}`}
              onClick={() => handleModeSwitch("new")}
            >
              {t("workspace.new.newFolder")}
            </button>
          </div>
        </div>

        <div className="ch-modal-field">
          <div className="ch-modal-row">
            <span className="ch-sb-ws-name" data-browse-breadcrumb="1" title={displayBrowsePath}>
              {displayBrowsePath}
            </span>
            <button
              type="button"
              className="btn"
              data-parent-dir-btn="1"
              disabled={loadingDirs || atHomeRoot}
              onClick={() => {
                if (browseParent && !atHomeRoot) void loadBrowse(browseParent);
              }}
            >
              ↑ {t("workspace.new.parentDir")}
            </button>
          </div>
          <div className="ch-modal-list" role="listbox" aria-label={t("workspace.new.folderList")}>
            {loadingDirs ? (
              <div className="ch-sb-empty">{t("workspace.loading")}</div>
            ) : browseDirs.length === 0 ? (
              <div className="ch-sb-empty">{t("workspace.new.noSubdirs")}</div>
            ) : (
              browseDirs.map((dirName) => {
                const full = `${normalizeDirPath(browsePath)}/${dirName}`;
                const formatted = formatHomePath(full, effectiveHome);
                const conflict = detectWorkspacePathConflict(full, existingWorkspaces);
                const isRegistered = conflict?.conflict === "self" || conflict?.conflict === "child";
                const isParentConflict = conflict?.conflict === "parent";
                const isSelected = selectedDir === full || selectedDir === formatted;
                return (
                  <button
                    key={full}
                    type="button"
                    className={`ch-modal-dir-item${conflict ? " is-conflict" : ""}`}
                    data-dir-entry={dirName}
                    data-dir-conflict={conflict?.conflict ?? ""}
                    disabled={isRegistered}
                    aria-selected={isSelected}
                    onClick={() => {
                      // C · 目录浏览统一：已登记不可选不可进；父目录不可选（仅可双击进入）；普通目录单击选中并改写下方路径
                      if (isRegistered || isParentConflict) return;
                      setSelectedDir(formatted);
                      if (sourceMode === "new") {
                        setNewFolderPath(withTrailingSlash(formatted));
                        if (!displayNameManual) setDisplayName("");
                      } else if (!displayNameManual) {
                        setDisplayName(dirName);
                      }
                      setPreflight(null);
                    }}
                    onDoubleClick={() => {
                      // C · 已登记不可进入；普通目录与父目录均可双击进入并改写路径
                      if (isRegistered) return;
                      void loadBrowse(full);
                    }}
                  >
                    <span>📁 {dirName}</span>
                    {conflict ? (
                      <span className="ch-sb-badge is-warn">
                        {t(`workspace.conflict.${conflict.conflict}`)}
                      </span>
                    ) : isSelected ? (
                      <span className="ch-sb-badge is-project">✓</span>
                    ) : null}
                  </button>
                );
              })
            )}
          </div>
        </div>

        {sourceMode === "existing" ? (
          <label className="ch-modal-field">
            <span>{t("workspace.new.selectedDirLabel")}</span>
            <input
              className="input"
              data-selected-dir-input="1"
              value={displaySelectedDir}
              placeholder={displayBrowsePath}
              onChange={(e) => handleExistingDirChange(e.target.value)}
            />
          </label>
        ) : (
          <label className="ch-modal-field">
            <span>{t("workspace.new.newFolderNameLabel")}</span>
            <input
              className="input"
              data-new-folder-input="1"
              value={newFolderPath}
              placeholder={withTrailingSlash(displayBrowsePath)}
              onChange={(e) => handleNewFolderPathChange(e.target.value)}
            />
          </label>
        )}

        <label className="ch-modal-field">
          <span>{t("workspace.new.displayNameLabel")}</span>
          <input
            className="input"
            data-display-name-input="1"
            value={displayName}
            placeholder={lastPathSegment(sourceMode === "existing" ? (displaySelectedDir || displayBrowsePath) : newFolderPath)}
            onChange={(e) => {
              setDisplayName(e.target.value);
              setDisplayNameManual(true);
            }}
          />
        </label>

        {kind === "project" && (
          <div className="ch-modal-field" data-new-workspace-team="1">
            <strong>{t("workspace.new.teamSectionTitle")}</strong>
            <label className="ch-modal-row">
              <input
                type="checkbox"
                data-new-toggle-architect="1"
                checked={enableArchitect}
                onChange={(e) => handleToggleNewArchitect(e.target.checked)}
              />
              <span>{t("workspace.new.enableArchitect")}</span>
            </label>
            {enableArchitect && (
              <label className="ch-team-codename-row">
                <span>{t("workspace.new.architectCodename")}</span>
                <input
                  className="input ch-team-codename-input"
                  data-new-architect-codename="1"
                  value={architectName}
                  placeholder={t("team.codename.placeholder")}
                  onChange={(e) => setArchitectName(e.target.value.trimStart())}
                />
              </label>
            )}
            <div className="ch-team-verifier-group" data-team-verifier-mode={verifierMode}>
              <span>{t("team.verifierMode.label")}</span>
              <div className="ch-team-verifier-seg" role="radiogroup" aria-label={t("team.verifierMode.label")}>
                {(["leader", "architect", "standalone"] as const).map((opt) => {
                  const isArchDisabled = opt === "architect" && !enableArchitect;
                  const active = verifierMode === opt;
                  return (
                    <button
                      key={opt}
                      type="button"
                      role="radio"
                      aria-checked={active}
                      disabled={isArchDisabled}
                      title={isArchDisabled ? t("team.verifierMode.architectDisabledHint") : undefined}
                      className={`btn${active ? " btn-primary" : ""}`}
                      data-team-verifier-option={opt}
                      onClick={() => { if (!isArchDisabled) setVerifierMode(opt); }}
                    >
                      {t(`team.verifierMode.${opt}`)}
                    </button>
                  );
                })}
              </div>
              {!enableArchitect && (
                <span className="ch-team-verifier-hint" data-team-verifier-arch-hint="1">
                  {t("team.verifierMode.architectDisabledHint")}
                </span>
              )}
              {verifierMode === "standalone" && (
                <label className="ch-team-codename-row">
                  <span>{t("workspace.new.verifierCodename")}</span>
                  <input
                    className="input ch-team-codename-input"
                    data-new-verifier-codename="1"
                    value={verifierName}
                    placeholder={t("team.codename.placeholder")}
                    onChange={(e) => setVerifierName(e.target.value.trimStart())}
                  />
                </label>
              )}
            </div>
          </div>
        )}

        {preflight && (
          <div className="ch-modal-warn" data-bak-confirm="1" data-swap-only={preflight.swapOnly ? "1" : "0"}>
            {(preflight.hasProjectStructure || preflight.swapOnly) && kind === "chat" ? (
              <>
                <p>
                  {preflight.agentsMdSigned
                    ? t("workspace.swap.chatNoticeSigned")
                    : t("workspace.swap.chatNoticeUnsigned")}
                </p>
                <div className="ch-modal-row">
                  <button
                    type="button"
                    className="btn btn-primary"
                    data-join-as-project-btn="1"
                    disabled={submitting}
                    onClick={() => void submitCreate({
                      confirmBak: false,
                      reuseProject: true,
                      overrideKind: "project",
                    })}
                  >
                    {t("workspace.new.joinAsProjectReuse")}
                  </button>
                </div>
              </>
            ) : (preflight.hasProjectStructure || preflight.swapOnly) && kind === "project" ? (
              <>
                <p>
                  {preflight.agentsMdSigned
                    ? t("workspace.swap.projectNoticeSigned")
                    : t("workspace.swap.projectNoticeUnsigned")}
                </p>
                <div className="ch-modal-row">
                  <label>
                    <input
                      type="radio"
                      name="ch-reuse-mode"
                      checked={reuseProject}
                      onChange={() => setReuseProject(true)}
                    />{" "}
                    {t("workspace.new.reuseStructure")}
                  </label>
                  <label>
                    <input
                      type="radio"
                      name="ch-reuse-mode"
                      checked={!reuseProject}
                      onChange={() => setReuseProject(false)}
                    />{" "}
                    {t("workspace.new.backupAndRebuild")}
                  </label>
                </div>
              </>
            ) : null}
            {(kind === "chat" || !(preflight.hasProjectStructure || preflight.swapOnly) || !reuseProject) && preflight.entries.length > 0 && (
              <>
                <p>{t("workspace.new.bakConfirmPrompt", { count: String(preflight.entryCount) })}</p>
                <div className="ch-modal-list">
                  {preflight.entries.map((entry) => (
                    <div key={entry}>{entry}</div>
                  ))}
                </div>
              </>
            )}
          </div>
        )}

        {error && <p className="ch-modal-err" role="alert">{error}</p>}

        <div className="ch-modal-foot">
          <button type="button" className="btn" disabled={submitting} onClick={onClose}>
            {t("workspace.action.cancel")}
          </button>
          {preflight ? (
            <button
              type="button"
              className="btn btn-primary"
              disabled={submitting}
              onClick={() => void submitCreate({
                confirmBak: kind === "chat"
                  ? (!preflight.empty || Boolean(preflight.hasProjectStructure || preflight.swapOnly))
                  : !(preflight.hasProjectStructure && reuseProject),
                reuseProject: kind === "project" && Boolean(preflight.hasProjectStructure && reuseProject),
              })}
            >
              {kind === "chat" && preflight.hasProjectStructure
                ? t("workspace.new.continueAsChat")
                : t("workspace.new.confirmCreate")}
            </button>
          ) : (
            <button
              type="button"
              className="btn btn-primary"
              disabled={submitting}
              onClick={() => void runPreflight()}
            >
              {t("workspace.new.next")}
            </button>
          )}
        </div>
    </CodingHubModal>
  );
}
