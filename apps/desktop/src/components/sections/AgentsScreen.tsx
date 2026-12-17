import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import type {
  AgentBackupFile,
  AgentConfigMode,
  AgentConfigStorageOption,
  AgentConfigurationRequest,
  AgentConfigurationResult,
  AgentSetupMode,
  AgentStatus,
  AppSettings,
  AppState,
  AvailableModel,
  CodexAccountRef,
  CodexLaunchProfile,
  DreamSkinThemeSummary,
  ModelSlot,
  SavedAgentConfiguration,
} from "../../types";
import { Select } from "../Select";
import { profileAppearance, skinSettings, type CodexAppearance } from "../../lib/codexAppearance";
import { effectiveLogin, loginSettings, profileLogin, type ActiveCodexLaunch, type LoginDraft } from "../../lib/codexLogin";
import { useT } from "../../i18n";
import { compatibleReasoning, normalizeCodexReasoningLevels } from "../../lib/codexReasoning";
import { CODEX_OFFLINE_MODELS, profileModelOptions, proxyFailure, type ProxyModelState } from "../../lib/codexModels";
import { invoke } from "../../lib/tauri";
import "./agents.css";
import "./agents-rose.css";

// 内联 SVG symbol 图标(素材见 public/agents/agent-icons.svg;id 无 icon- 前缀)。
function Icon({ name }: { name: string }) {
  return (
    <svg className="icon" aria-hidden="true">
      <use href={`/agents/agent-icons.svg#${name}`} />
    </svg>
  );
}

type AgentsScreenProps = {
  appState: AppState;
  isBusy: boolean;
  action: string | null;
  agentResult: AgentConfigurationResult | null;
  agentBackups: Record<string, AgentBackupFile[]>;
  agentConfigurations: Record<string, SavedAgentConfiguration>;
  availableModels: AvailableModel[];
  onRefreshAgents: () => void;
  onReadConfiguration: (agentId: string) => Promise<SavedAgentConfiguration | null>;
  onConfigureAgent: (request: AgentConfigurationRequest) => Promise<AgentConfigurationResult | null>;
  onListBackups: (agentId: string) => Promise<AgentBackupFile[]>;
  onRestoreBackup: (agentId: string, backupPath: string) => Promise<AgentConfigurationResult | null>;
  onResetConfiguration: (agentId: string) => Promise<AgentConfigurationResult | null>;
  onSaveSettings: (
    settings: AppSettings,
    options?: { allowClearCodexProfiles?: boolean },
  ) => void;
};

const modelSlots: ModelSlot[] = ["opus", "sonnet", "haiku"];

// Kiro（claude-* via kiro-rs）模型。当配置的 API 密钥绑定到 Kiro 时,模型下拉改用这组。
// 只列 Kiro 免费账号能跑的（Sonnet 4.5 / Haiku 4.5）——列出账号用不了的(Opus、Sonnet 4.6)
// 会触发上游 INVALID_MODEL_ID 并冷却整个 Kiro 账号。与后端 DEFAULT_KIRO_MODELS 保持一致。
const KIRO_MODELS = [
  "claude-sonnet-4-5-20250929",
  "claude-sonnet-4-5-20250929-thinking",
  "claude-haiku-4-5-20251001",
  "claude-haiku-4-5-20251001-thinking",
];

// effort → 共享的 i18n key。和日志页/设置页复用同一批标签，三处永远一致。
const REASONING_I18N: Record<string, string> = {
  minimal: "logs.rsMinimal",
  low: "logs.rsLow",
  medium: "logs.rsMedium",
  high: "logs.rsHigh",
  xhigh: "logs.rsXHigh",
  max: "logs.rsMax",
  ultra: "logs.rsUltra",
  persistent: "logs.rsPersistent",
};

const AGENT_ACCENTS: Record<string, string> = {
  claude: "D97757",
  codex: "10A37F",
  factory: "2FB344",
  gemini: "4285F4",
  opencode: "8A5CF6",
  amp: "8A8A8E",
};

function agentAccent(id: string): string {
  return AGENT_ACCENTS[id] ?? "0A84FF";
}

// 新建/编辑方案的小表单草稿（id 为 null = 新建）。
type ProfileDraft = {
  id: string | null;
  name: string;
  launch_mode: string;
  appearance: CodexAppearance;
  dream_skin_theme_id: string;
  login: LoginDraft;
  proxy_url: string;
  model: string;
  reasoning: string;
  api_key: string;
};

type CodexReasoningCatalogState = {
  model: string;
  levels: string[];
  loading: boolean;
  error: boolean;
};

function newProfileId(): string {
  try {
    if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
      return `codex-${crypto.randomUUID()}`;
    }
  } catch {
    /* 退回时间戳 */
  }
  return `codex-${Date.now()}-${Math.floor(Math.random() * 1e6)}`;
}

export function AgentsScreen({
  appState,
  isBusy,
  action,
  agentResult,
  agentBackups,
  agentConfigurations,
  availableModels,
  onRefreshAgents,
  onReadConfiguration,
  onConfigureAgent,
  onListBackups,
  onRestoreBackup,
  onResetConfiguration,
  onSaveSettings,
}: AgentsScreenProps) {
  const t = useT();
  const sortedAgents = useMemo(
    () =>
      [...appState.agents].sort((left, right) => {
        if (left.installed !== right.installed) return left.installed ? -1 : 1;
        return left.agent.display_name.localeCompare(right.agent.display_name);
      }),
    [appState.agents],
  );
  const installedAgents = sortedAgents.filter((status) => status.installed);
  const configuredAgents = sortedAgents.filter((status) => status.configured);
  const notInstalledAgents = sortedAgents.filter((status) => !status.installed);

  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [mode, setMode] = useState<AgentConfigMode>("manual");
  const [setupMode, setSetupMode] = useState<AgentSetupMode>("proxy");
  const [storageOption, setStorageOption] = useState<AgentConfigStorageOption>("both");
  const [proxyUrl, setProxyUrl] = useState(appState.proxy.endpoint || "http://127.0.0.1:28317");
  const [apiKey, setApiKey] = useState(appState.settings.codex_api_key || "");
  const [slotDrafts, setSlotDrafts] = useState<Partial<Record<ModelSlot, string>>>({});
  const modelOptions = availableModels.length > 0 ? availableModels : appState.fallback_runtime.available_models;

  // ---- Codex 多套一键启动方案（注入临时、停止/关软件还原；同一刻只能跑一套）----
  const codexProfiles = useMemo<CodexLaunchProfile[]>(
    () => appState.settings.codex_profiles ?? [],
    [appState.settings.codex_profiles],
  );
  const isWindows = appState.platform.os === "windows";
  const appearanceLabels = {
    native: t("agents.launch.appearanceNative"),
    enhanced: t("agents.launch.appearanceEnhanced"),
    full: t("agents.launch.appearanceFull"),
  };
  const bundledDreamSkinThemes = useMemo(
    () => [
      { id: "dream", name: t("agents.launch.dreamSkinThemeDream", "梦境粉紫"), built_in: true },
      { id: "aurora", name: t("agents.launch.dreamSkinThemeAurora", "极光青蓝"), built_in: true },
      { id: "midnight", name: t("agents.launch.dreamSkinThemeMidnight", "午夜星河"), built_in: true },
    ],
    [t],
  );
  const [dreamSkinThemeCatalog, setDreamSkinThemeCatalog] = useState<DreamSkinThemeSummary[]>([]);
  const [dreamSkinImportBusy, setDreamSkinImportBusy] = useState(false);
  const dreamSkinThemes = useMemo(
    () =>
      (dreamSkinThemeCatalog.length > 0 ? dreamSkinThemeCatalog : bundledDreamSkinThemes).map((theme) => ({
        value: theme.id,
        label: theme.name,
      })),
    [bundledDreamSkinThemes, dreamSkinThemeCatalog],
  );
  const dreamSkinThemeLabel = (themeId?: string) =>
    dreamSkinThemes.find((theme) => theme.value === themeId)?.label ?? themeId ?? dreamSkinThemes[0].label;
  const [codexAccounts, setCodexAccounts] = useState<CodexAccountRef[]>([]);
  const [activeLaunch, setActiveLaunch] = useState<ActiveCodexLaunch | null>(null);
  const activeProfileId = activeLaunch?.id;
  const [proxyModels, setProxyModels] = useState<string[]>([]);
  const [launchBusy, setLaunchBusy] = useState(false); // 停止 / 全局忙
  const [startingId, setStartingId] = useState<string | null>(null); // 正在启动的方案行
  const [repairVisibilityBusy, setRepairVisibilityBusy] = useState(false);
  const [launchMsg, setLaunchMsg] = useState<{ ok: boolean; text: string } | null>(null);
  const [profileDraft, setProfileDraft] = useState<ProfileDraft | null>(null);
  const [pendingStart, setPendingStart] = useState<{
    profile: CodexLaunchProfile;
    keepLoginOnce: boolean;
    warnings: string[];
  } | null>(null);
  const profileFormRef = useRef<HTMLDivElement>(null);
  const profileDraftOpen = profileDraft !== null;
  const profileDraftId = profileDraft?.id ?? null;

  useEffect(() => {
    if (!profileDraftOpen) return;
    const frame = window.requestAnimationFrame(() => {
      profileFormRef.current?.scrollIntoView({ behavior: "smooth", block: "nearest", inline: "nearest" });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [profileDraftId, profileDraftOpen]);

  const [catalogModels, setCatalogModels] = useState<string[]>([]);
  const [profileProxy, setProfileProxy] = useState<ProxyModelState>({ status: "loading" });
  const [refreshVersion, setRefreshVersion] = useState(0);
  const [connectionEdited, setConnectionEdited] = useState(false);
  const [manualModel, setManualModel] = useState(false);
  const draftUrl = profileDraft?.proxy_url.trim() ?? "";
  const draftKey = profileDraft?.api_key.trim() ?? "";

  function refreshProfileModels() {
    setConnectionEdited(false);
    setRefreshVersion((v) => v + 1);
  }

  // Never send an existing key to a partially typed address. Explicit refresh
  // after an edit; automatically refresh when opening a scheme or starting the proxy.
  useEffect(() => {
    if (!profileDraftOpen) return;
    if (connectionEdited) {
      setProfileProxy({ status: "changed" });
      return;
    }
    let stale = false;
    setProfileProxy({ status: "loading" });
    invoke<string[]>("fetch_codex_models", { proxyUrl: draftUrl, apiKey: draftKey })
      .then((ids) => { if (!stale) setProfileProxy({ status: "ready", ids }); })
      .catch((err) => { if (!stale) setProfileProxy(proxyFailure(err)); });
    return () => { stale = true; };
  }, [profileDraftOpen, profileDraftId, draftUrl, draftKey, connectionEdited, refreshVersion,
    appState.proxy.endpoint, appState.proxy.status]);

  useEffect(() => {
    if (expandedId !== "codex") return;
    let stale = false;
    invoke<string[]>("list_codex_catalog_models")
      .then((ids) => { if (!stale) setCatalogModels(ids); })
      .catch(() => { if (!stale) setCatalogModels([]); });
    return () => { stale = true; };
  }, [expandedId, refreshVersion]);

  // General agent configuration is separate; never show a scheme's private models there.
  useEffect(() => {
    if (expandedId !== "codex") return;
    let stale = false;
    invoke<string[]>("fetch_codex_models")
      .then((ids) => { if (!stale) setProxyModels(ids); })
      .catch(() => { if (!stale) setProxyModels([]); });
    return () => { stale = true; };
  }, [expandedId, appState.proxy.status, appState.proxy.endpoint]);

  const refreshDreamSkinThemes = useCallback(async () => {
    if (!isWindows) return;
    try {
      const themes = await invoke<DreamSkinThemeSummary[]>("list_dream_skin_themes");
      if (themes.length > 0) setDreamSkinThemeCatalog(themes);
    } catch (err) {
      console.warn("[AgentsScreen] list_dream_skin_themes:", err);
    }
  }, [isWindows]);

  const refreshActiveLaunch = useCallback(() => {
    return invoke<ActiveCodexLaunch | null>("codex_active_profile")
      .then(setActiveLaunch)
      .catch((err) => console.warn("[AgentsScreen] codex_active_profile:", err));
  }, []);

  useEffect(() => {
    invoke<CodexAccountRef[]>("list_codex_launch_accounts").then(setCodexAccounts).catch((err) => console.warn("[AgentsScreen] list_codex_launch_accounts:", err));
    void refreshActiveLaunch();
    void refreshDreamSkinThemes();
    // 后台监控发现用户自己退出了 Codex（没点「停止」）：状态回落，配置已自动还原。
    if (!("__TAURI_INTERNALS__" in window)) return;
    let unlisten: (() => void) | undefined;
    void import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen("codex-launch-changed", () => {
          setActiveLaunch(null);
          setLaunchMsg({
            ok: true,
            text: t("agents.launch.autoRestored", "检测到 Codex 已退出，已自动还原配置"),
          });
        }),
      )
      .then((fn) => {
        unlisten = fn;
      })
      .catch(() => {});
    return () => {
      if (unlisten) unlisten();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const accountEmail = (key: string) =>
    codexAccounts.find((account) => account.key === key)?.email || key;
  const maskKey = (key: string) => {
    const trimmed = key.trim();
    if (!trimmed) return "";
    return trimmed.length <= 4 ? "••••" : `••••${trimmed.slice(-4)}`;
  };
  const BUILTIN_PROVIDERS = new Set(["codex", "claude", "copilot", "antigravity", "kiro", "glm", "trae"]);
  const codexKeyIssue = (profile: CodexLaunchProfile): string | null => {
    const key = profile.api_key.trim();
    if (!key) return null;
    const bound = (appState.api_key_bindings ?? []).find((binding) => binding.api_key === key)?.provider_id ?? "";
    if (bound === "codex") return null;
    if (bound && !BUILTIN_PROVIDERS.has(bound)) return null;
    const current = bound ? `其它服务商(${bound})` : "全部服务商";
    return `这个方案的 API 密钥没绑定到 Codex(当前:${current})——Codex 请求可能被路由到别的服务商而报错。建议先去「API 密钥」页把它绑到「Codex (OpenAI)」。`;
  };
  // 未知档位（Codex 以后新增的）直接显示原始 effort，总好过显示空白。
  const reasoningLabel = (effort: string) =>
    REASONING_I18N[effort] ? t(REASONING_I18N[effort]) : effort;

  // 当前方案所选模型支持的档位。目录里没有该模型时后端会成功返回空数组，静默回退到保守四档；
  // 只有 IPC / 目录读取失败或响应格式异常时才显示失败提示。
  const [modelCatalog, setModelCatalog] = useState<CodexReasoningCatalogState>({
    model: "",
    levels: [],
    loading: false,
    error: false,
  });
  const draftModel = profileDraft?.model.trim() ?? "";
  const currentModelCatalog = modelCatalog.model === draftModel ? modelCatalog : null;
  const modelLevels = currentModelCatalog?.levels ?? [];
  const modelLevelsLoading = !!draftModel && (!currentModelCatalog || currentModelCatalog.loading);
  const modelLevelsError = currentModelCatalog?.error ?? false;
  useEffect(() => {
    if (!draftModel) {
      setModelCatalog({ model: "", levels: [], loading: false, error: false });
      return;
    }
    let stale = false;
    const model = draftModel;
    setModelCatalog({ model, levels: [], loading: true, error: false });
    const timer = window.setTimeout(async () => {
      try {
        const payload = await invoke<unknown>("fetch_codex_reasoning_levels", { model });
        const levels = normalizeCodexReasoningLevels(payload);
        if (!stale) setModelCatalog({ model, levels: levels ?? [], loading: false, error: levels === null });
      } catch {
        if (!stale) setModelCatalog({ model, levels: [], loading: false, error: true });
      }
    }, manualModel ? 240 : 0);
    return () => { stale = true; window.clearTimeout(timer); };
  }, [draftModel, manualModel, refreshVersion]);

  const reasoning = compatibleReasoning(modelLevels, profileDraft?.reasoning ?? "");
  const reasoningOptions = reasoning.options.map((effort) => ({ value: effort, label: reasoningLabel(effort) }));
  const modelOptionsForProfile = profileModelOptions(profileProxy);
  const proxyStatus = profileProxy.status !== "ready" ? profileProxy.status
    : !profileProxy.ids.length ? "empty"
    : !draftModel ? "default"
    : profileProxy.ids.includes(draftModel) ? "listed" : "unlisted";

  function persistProfiles(
    next: CodexLaunchProfile[],
    options?: { allowClearCodexProfiles?: boolean },
  ) {
    onSaveSettings(
      { ...appState.settings, codex_profiles: next, remote_management_key: null },
      options,
    );
  }

  function openNewProfile() {
    setLaunchMsg(null);
    setManualModel(false);
    refreshProfileModels();
    void refreshDreamSkinThemes();
    setProfileDraft({
      id: null,
      name: "",
      launch_mode: "app",
      appearance: "native",
      dream_skin_theme_id: "dream",
      login: { keep: true, account: "" },
      proxy_url: appState.proxy.endpoint || "",
      model: "",
      reasoning: "high",
      api_key: "",
    });
  }

  // 编辑:把现有方案预填进同一个小表单(submitProfileDraft 按 id 命中就更新而不是新增)。
  function openEditProfile(profile: CodexLaunchProfile) {
    setLaunchMsg(null);
    setManualModel(false);
    refreshProfileModels();
    void refreshDreamSkinThemes();
    setProfileDraft({
      id: profile.id,
      name: profile.name,
      launch_mode: profile.launch_mode || "app",
      appearance: profileAppearance(profile),
      dream_skin_theme_id: profile.dream_skin_theme_id || "dream",
      login: profileLogin(profile),
      proxy_url: profile.proxy_url,
      model: profile.model,
      reasoning: profile.reasoning || "high",
      api_key: profile.api_key,
    });
  }

  async function importDreamSkinImage() {
    if (!("__TAURI_INTERNALS__" in window)) {
      setLaunchMsg({
        ok: false,
        text: t("agents.launch.dreamSkinDesktopOnly", "请在 Quotio 桌面版中导入主题图片"),
      });
      return;
    }
    setLaunchMsg(null);
    try {
      const selected = await open({
        multiple: false,
        filters: [
          {
            name: t("agents.launch.dreamSkinImageFilter", "主题图片"),
            extensions: ["png", "jpg", "jpeg", "webp"],
          },
        ],
      });
      if (!selected || Array.isArray(selected)) return;
      setDreamSkinImportBusy(true);
      const imported = await invoke<DreamSkinThemeSummary>("import_dream_skin_theme", {
        imagePath: selected,
        name: null,
      });
      setDreamSkinThemeCatalog((themes) => {
        const withoutImported = themes.filter((theme) => theme.id !== imported.id);
        return [...withoutImported, imported];
      });
      setProfileDraft((draft) =>
        draft ? { ...draft, dream_skin_theme_id: imported.id } : draft,
      );
      await refreshDreamSkinThemes();
      setLaunchMsg({
        ok: true,
        text: t(
          "agents.launch.dreamSkinImportSuccess",
          `已导入主题「${imported.name}」，保存方案后下次启动生效`,
        ),
      });
    } catch (err) {
      setLaunchMsg({
        ok: false,
        text: `${t("agents.launch.dreamSkinImportFailed", "主题导入失败")}：${String(err)}`,
      });
    } finally {
      setDreamSkinImportBusy(false);
    }
  }

  function submitProfileDraft() {
    if (!profileDraft || modelLevelsLoading || dreamSkinImportBusy) return;
    const name = profileDraft.name.trim();
    if (!name) {
      setLaunchMsg({ ok: false, text: t("agents.launch.needName", "请填写方案名称") });
      return;
    }
    const login = loginSettings(profileDraft.login);
    if (!login) {
      setLaunchMsg({ ok: false, text: t("agents.launch.needAccount") });
      return;
    }
    const launchMode = profileDraft.launch_mode || "app";
    const saved: CodexLaunchProfile = {
      id: profileDraft.id ?? newProfileId(),
      name,
      launch_mode: launchMode,
      ...skinSettings(launchMode, profileDraft.appearance),
      dream_skin_theme_id: profileDraft.dream_skin_theme_id || "dream",
      ...login,
      proxy_url: profileDraft.proxy_url.trim(),
      model: draftModel,
      reasoning: reasoning.value,
      api_key: profileDraft.api_key.trim(),
    };
    const exists = codexProfiles.some((profile) => profile.id === saved.id);
    const next = exists
      ? codexProfiles.map((profile) => (profile.id === saved.id ? saved : profile))
      : [...codexProfiles, saved];
    persistProfiles(next);
    setProfileDraft(null);
    setLaunchMsg(null);
  }

  function deleteProfile(profile: CodexLaunchProfile) {
    if (profile.id === activeProfileId) {
      setLaunchMsg({ ok: false, text: t("agents.launch.stopBeforeDelete", "该方案正在运行，请先停止再删除") });
      return;
    }
    if (profileDraft?.id === profile.id) setProfileDraft(null);
    const next = codexProfiles.filter((item) => item.id !== profile.id);
    persistProfiles(next, {
      allowClearCodexProfiles: codexProfiles.length > 0 && next.length === 0,
    });
  }

  // 启动入口：收集"需要先确认"的事项（要切换正在跑的方案 / 密钥没绑到 Codex），
  // 有任意一条就先弹确认；都没有就直接起。
  function requestStartProfile(profile: CodexLaunchProfile, keepLoginOnce = false) {
    setLaunchMsg(null);
    const warnings: string[] = [];
    if (keepLoginOnce) {
      warnings.push(t(activeProfileId ? "agents.launch.tryLoginSwitch" : "agents.launch.tryLoginConfirm"));
    }
    if (activeProfileId && activeProfileId !== profile.id) {
      const current = codexProfiles.find((item) => item.id === activeProfileId);
      warnings.push(`会先停掉当前运行的「${current?.name ?? "方案"}」再启动这套。`);
    }
    const keyIssue = codexKeyIssue(profile);
    if (keyIssue) warnings.push(keyIssue);
    if (warnings.length > 0) {
      setPendingStart({ profile, warnings, keepLoginOnce });
      return;
    }
    void doStartProfile(profile, keepLoginOnce);
  }

  async function doStartProfile(profile: CodexLaunchProfile, keepLoginOnce: boolean) {
    setPendingStart(null);
    setLaunchBusy(true);
    setStartingId(profile.id);
    setLaunchMsg(null);
    try {
      const message = await invoke<string>("codex_start", { profileId: profile.id, keepLoginOnce });
      await refreshActiveLaunch();
      setLaunchMsg({ ok: true, text: keepLoginOnce ? message + " · " + t("agents.launch.trialActive") : message });
    } catch (error) {
      await refreshActiveLaunch();
      setLaunchMsg({ ok: false, text: String(error) });
    } finally {
      setStartingId(null);
      setLaunchBusy(false);
    }
  }

  async function stopActiveProfile() {
    setLaunchBusy(true);
    setLaunchMsg(null);
    try {
      const message = await invoke<string>("codex_stop");
      setActiveLaunch(null);
      setLaunchMsg({ ok: true, text: message });
    } catch (error) {
      setLaunchMsg({ ok: false, text: String(error) });
    } finally {
      setLaunchBusy(false);
    }
  }

  async function detectCodexApp() {
    try {
      const path = await invoke<string | null>("detect_codex_app");
      if (path) {
        onSaveSettings({ ...appState.settings, codex_app_path: path, remote_management_key: null });
        setLaunchMsg({ ok: true, text: `${t("agents.launch.detected", "已探测到 Codex 应用")}：${path}` });
      } else {
        setLaunchMsg({ ok: false, text: t("agents.launch.notDetected", "未探测到 Codex 应用，请确认已安装桌面版") });
      }
    } catch (error) {
      setLaunchMsg({ ok: false, text: String(error) });
    }
  }

  async function repairCodexVisibility() {
    setRepairVisibilityBusy(true);
    setLaunchMsg(null);
    try {
      const message = await invoke<string>("codex_repair_session_visibility");
      setLaunchMsg({ ok: true, text: message });
    } catch (error) {
      setLaunchMsg({ ok: false, text: String(error) });
    } finally {
      setRepairVisibilityBusy(false);
    }
  }

  async function submitConfiguration(status: AgentStatus) {
    const model_slots: Partial<Record<ModelSlot, string>> = {};
    for (const slot of modelSlots) {
      const value = slotDrafts[slot]?.trim();
      if (value) model_slots[slot] = value;
    }
    await onConfigureAgent({
      agent_id: status.agent.id,
      mode,
      setup_mode: setupMode,
      storage_option: storageOption,
      proxy_url: proxyUrl.trim(),
      api_key: apiKey.trim(),
      model_slots,
      use_oauth: false,
      available_models: modelOptions,
    });
  }

  // 「当前启动方案」区:一行一套 scheme-card,运行中的高亮,其余可启动。保留全部逻辑
  // (启动/停止/编辑/删除/切换确认/密钥未绑警告/新建·编辑表单/应用路径探测/状态提示)。
  function codexLaunchPanel() {
    const running = (id: string) => id === activeProfileId;
    return (
      <section className="panel scheme-panel">
        <div className="scheme-head">
          <div>
            <h2 className="panel-title">{t("agents.launch.currentScheme", "当前启动方案")}</h2>
            <div className="app-path">
              {t("agents.launch.appPath", "应用路径")}：
              <code>
                {appState.settings.codex_app_path ||
                  t("agents.launch.appPathAuto", "未设置（启动时自动探测）")}
              </code>
              <button className="detect-link" type="button" onClick={() => void detectCodexApp()} disabled={launchBusy}>
                {t("agents.launch.detect", "探测")}
              </button>
            </div>
            <span className="scheme-note">
              {codexInstalled
                ? t("agents.launch.onlyOne", "同一时刻只能启动一套")
                : t("agents.launch.detectionMissing", "暂未检测到 Codex。仍可管理启动方案，点击「探测」可重新查找应用。")}
            </span>
          </div>
          <div className="rose-scheme-toolbar" aria-hidden="true">
            <span>{t("agents.launch.backupProfile", "备份方案")}</span>
            <span>{t("agents.launch.restoreProfile", "恢复方案")}</span>
            <span>{t("agents.launch.resetProfile", "重置方案")}</span>
          </div>
          <button className="btn primary" type="button" onClick={openNewProfile}>
            <Icon name="plus" />
            {t("agents.launch.newProfile", "新建方案")}
          </button>
        </div>

        {codexProfiles.length === 0 && !profileDraft ? (
          <p className="scheme-empty">
            {t("agents.launch.emptyProfiles", "还没有启动方案。点「新建方案」，选好账号 / 模型 / 思考程度，就能一键拉起 Codex。")}
          </p>
        ) : null}

        {codexProfiles.length > 0 ? (
          <div className="scheme-list">
            {codexProfiles.map((profile) => {
              const isRunning = running(profile.id);
              const keepsLogin = effectiveLogin(profile, activeLaunch);
              const isStarting = startingId === profile.id;
              const appearance = profileAppearance(profile);
              const skinLabel = isWindows && appearance !== "native"
                ? `${appearanceLabels[appearance]} · ${dreamSkinThemeLabel(profile.dream_skin_theme_id)}`
                : null;
              const keyIssue = codexKeyIssue(profile);
              const pending = pendingStart?.profile.id === profile.id ? pendingStart : null;
              const flowEndpoint = (profile.proxy_url || appState.proxy.endpoint || "127.0.0.1:28317").replace(
                /^https?:\/\//,
                "",
              );
              const flowModel = profile.model || t("agents.launch.defaultModel", "默认模型");
              const flowKey = profile.api_key ? maskKey(profile.api_key) : t("agents.launch.autoKey", "自动");
              return (
                <div key={profile.id} className={`scheme-card${isRunning ? "" : " scheme-card--idle"}`}>
                  <div className="scheme-identity">
                    <span className={`play-orb${isRunning ? "" : " play-orb--idle"}`} aria-hidden="true">
                      <Icon name="play" />
                    </span>
                    <div>
                      <div className="agent-name-line">
                        <span className="scheme-name">{profile.name}</span>
                        {isRunning ? (
                          <span className="badge running">
                            <i className="tiny-dot" />
                            {t("agents.launch.running", "运行中")}
                          </span>
                        ) : null}
                        {!isRunning && keyIssue ? (
                          <span className="badge warning" title={keyIssue}>
                            {t("agents.launch.keyWarnBadge", "⚠ 密钥未绑 Codex")}
                          </span>
                        ) : null}
                        {skinLabel ? <span className="badge dream-skin">{skinLabel}</span> : null}
                      </div>
                      <div className="scheme-sub">
                        {reasoningLabel(profile.reasoning)} ·{" "}
                        {profile.launch_mode === "cli" ? t("agents.launch.modeCli", "终端") : t("agents.launch.modeApp", "应用")}
                      </div>
                    </div>
                  </div>
                  <div className="scheme-field">
                    <div className="field-label"><Icon name="user" />{t(keepsLogin ? "agents.launch.account" : "agents.launch.bindAccount")}</div>
                    <div className="field-value">
                      {keepsLogin ? t("agents.launch.currentLogin") : accountEmail(profile.bound_account)}
                    </div>
                  </div>
                  <div className="scheme-field">
                    <div className="field-label"><Icon name="cube" />{t("agents.codexModel", "模型")}</div>
                    <div className="field-value">{profile.model || t("agents.launch.defaultModel", "默认模型")}</div>
                  </div>
                  <div className="scheme-field">
                    <div className="field-label"><Icon name="globe" />{t("agents.launch.localEndpoint", "本地端点")}</div>
                    <div className="field-value">{profile.proxy_url || t("agents.launch.localProxy", "本机代理")}</div>
                  </div>
                  <div className="scheme-field">
                    <div className="field-label"><Icon name="key" />{t("agents.apiKey")}</div>
                    <div className="field-value">{profile.api_key ? maskKey(profile.api_key) : t("agents.launch.autoKey", "自动")}</div>
                  </div>
                  <div className="rose-scheme-flow" aria-hidden="true">
                    <div className="rose-flow-node rose-flow-node--entry">
                      <span className="rose-flow-icon"><Icon name="play" /></span>
                      <span className="rose-flow-copy">
                        <strong>{t("agents.launch.entry", "入口")}</strong>
                        <small title={skinLabel ?? undefined}>{skinLabel ?? t("agents.launch.appRequest", "应用请求")}</small>
                      </span>
                    </div>
                    <span className="rose-flow-link" />
                    <div className="rose-flow-node">
                      <span className="rose-flow-icon"><Icon name="server" /></span>
                      <span className="rose-flow-copy">
                        <strong>{t("agents.launch.localProxy", "本地代理")}</strong>
                        <small>{flowEndpoint}</small>
                      </span>
                      {isRunning ? <em className="rose-flow-chip">{t("agents.connected", "已连接")}</em> : null}
                    </div>
                    <span className="rose-flow-link" />
                    <div className="rose-flow-node">
                      <span className="rose-flow-icon"><Icon name="route" /></span>
                      <span className="rose-flow-copy">
                        <strong>{t("agents.launch.routeStrategy", "路由策略")}</strong>
                        <small>{profile.name}</small>
                      </span>
                      {isRunning ? <em className="rose-flow-status">{t("agents.launch.running", "运行中")}</em> : null}
                    </div>
                    <span className="rose-flow-link" />
                    <div className="rose-flow-node">
                      <span className="rose-flow-icon"><Icon name="layers" /></span>
                      <span className="rose-flow-copy">
                        <strong>{t("agents.launch.modelProvider", "模型提供方")}</strong>
                        <small>{flowModel}</small>
                      </span>
                    </div>
                    <span className="rose-flow-link" />
                    <div className="rose-flow-node">
                      <span className="rose-flow-icon"><Icon name="key" /></span>
                      <span className="rose-flow-copy">
                        <strong>{t("agents.apiKey")}</strong>
                        <small>{flowKey}</small>
                      </span>
                    </div>
                    <span className="rose-flow-link" />
                    <div className="rose-flow-node">
                      <span className="rose-flow-icon"><Icon name="cube" /></span>
                      <span className="rose-flow-copy">
                        <strong>{t("agents.launch.targetModel", "目标模型")}</strong>
                        <small>{flowModel}</small>
                      </span>
                    </div>
                  </div>
                  <div className="scheme-actions">
                    {!keepsLogin && (
                      <button
                        className="btn small keep-login-once"
                        type="button"
                        disabled={launchBusy}
                        onClick={() => requestStartProfile(profile, true)}
                        title={t("agents.launch.tryLoginTitle")}
                      >
                        {t("agents.launch.tryLogin")}
                      </button>
                    )}
                    {isRunning ? (
                      <button
                        className="btn danger small"
                        type="button"
                        onClick={() => void stopActiveProfile()}
                        disabled={launchBusy}
                      >
                        <Icon name="stop" />
                        {launchBusy ? t("agents.launch.working", "处理中…") : t("agents.launch.stop", "停止")}
                      </button>
                    ) : (
                      <button
                        className="btn primary small"
                        type="button"
                        onClick={() => requestStartProfile(profile)}
                        disabled={isStarting || launchBusy}
                      >
                        <Icon name="play" />
                        {isStarting ? t("agents.launch.launching", "启动中…") : t("agents.launch.start", "启动")}
                      </button>
                    )}
                    <button
                      className="btn small"
                      type="button"
                      onClick={() => openEditProfile(profile)}
                      disabled={isRunning}
                    >
                      <Icon name="edit" />
                      {t("common.edit", "编辑")}
                    </button>
                    <button
                      className="btn ghost-danger small"
                      type="button"
                      onClick={() => deleteProfile(profile)}
                      disabled={isRunning}
                    >
                      <Icon name="trash" />
                      {t("common.delete", "删除")}
                    </button>
                  </div>
                  {pending ? (
                    <div className="scheme-confirm">
                      <div className="scheme-warn-list">
                        {pending.warnings.map((warning, index) => (
                          <span key={index}>• {warning}</span>
                        ))}
                      </div>
                      <div className="scheme-confirm-actions">
                        <button className="btn primary small" type="button" disabled={launchBusy} onClick={() => void doStartProfile(profile, pending.keepLoginOnce)}>
                          {t("agents.launch.startAnyway", "确认启动")}
                        </button>
                        <button className="btn small" type="button" onClick={() => setPendingStart(null)}>
                          {t("common.cancel", "取消")}
                        </button>
                      </div>
                    </div>
                  ) : null}
                </div>
              );
            })}
          </div>
        ) : null}

        {profileDraft ? (
          <div ref={profileFormRef} className="scheme-form">
            <div className="settings-form-grid">
              <label>
                {t("agents.launch.profileName", "方案名称")}
                <input
                  value={profileDraft.name}
                  placeholder={t("agents.launch.profileNamePlaceholder", "如：日常-5.5极高")}
                  onChange={(event) => setProfileDraft((draft) => (draft ? { ...draft, name: event.target.value } : draft))}
                />
              </label>
              <label>
                {t("agents.launch.mode", "启动方式")}
                <Select
                  value={profileDraft.launch_mode}
                  options={[
                    { value: "app", label: t("agents.launch.modeApp", "应用") },
                    { value: "cli", label: t("agents.launch.modeCli", "终端") },
                  ]}
                  onChange={(value) => setProfileDraft((draft) => (draft ? { ...draft, launch_mode: value } : draft))}
                />
              </label>
              {isWindows && profileDraft.launch_mode === "app" ? (
                <div className="scheme-mode-option" role="group" aria-label={t("agents.launch.appearance")}>
                  <strong>{t("agents.launch.appearance")}</strong>
                  <div className="scheme-modes">
                    {(["native", "enhanced", "full"] as const).map((appearance) => (
                      <button
                        key={appearance}
                        type="button"
                        aria-pressed={profileDraft.appearance === appearance}
                        onClick={() => setProfileDraft((draft) => draft && { ...draft, appearance })}
                      >
                        {appearanceLabels[appearance]}
                      </button>
                    ))}
                  </div>
                  <small>{t(`agents.launch.appearanceHint.${profileDraft.appearance}`)}</small>
                </div>
              ) : null}
              {isWindows && profileDraft.launch_mode === "app" && profileDraft.appearance !== "native" ? (
                <div className="dream-skin-theme-field" role="group" aria-labelledby="dream-skin-theme-label">
                  <strong id="dream-skin-theme-label">
                    {profileDraft.appearance === "enhanced" ? t("agents.launch.wallpaper") : t("agents.launch.dreamSkinTheme")}
                  </strong>
                  <div className="dream-skin-theme-controls">
                    <Select
                      value={profileDraft.dream_skin_theme_id}
                      options={dreamSkinThemes}
                      onChange={(value) =>
                        setProfileDraft((draft) => (draft ? { ...draft, dream_skin_theme_id: value } : draft))
                      }
                    />
                    <button
                      className="btn small"
                      type="button"
                      disabled={dreamSkinImportBusy}
                      onClick={() => void importDreamSkinImage()}
                    >
                      {dreamSkinImportBusy
                        ? t("agents.launch.dreamSkinImporting", "导入中…")
                        : t("agents.launch.dreamSkinImport", "导入图片")}
                    </button>
                  </div>
                  <span className="codex-reasoning-status">
                    {t("agents.launch.skinRuntimeHint")}
                  </span>
                </div>
              ) : null}
              <div className="scheme-mode-option" role="group" aria-label={t("agents.launch.account")}>
                <strong>{t("agents.launch.account")}</strong>
                <div className="scheme-modes scheme-login-modes">
                  {[true, false].map((keep) => (
                    <button
                      key={String(keep)}
                      type="button"
                      aria-pressed={profileDraft.login.keep === keep}
                      onClick={() => setProfileDraft((draft) => draft && { ...draft, login: { ...draft.login, keep } })}
                    >
                      {t(keep ? "agents.launch.keepLogin" : "agents.launch.bindAccount")}
                    </button>
                  ))}
                </div>
                {profileDraft.login.keep ? (
                  <small>{t("agents.launch.keepLoginHint")}</small>
                ) : (
                  <Select
                    value={profileDraft.login.account}
                    options={[
                      { value: "", label: t("agents.launch.accountPick") },
                      ...codexAccounts.map((account) => ({
                        value: account.key,
                        label: account.disabled ? `${account.email}（已禁用）` : account.email,
                      })),
                    ]}
                    onChange={(account) => setProfileDraft((draft) => draft && { ...draft, login: { keep: false, account } })}
                  />
                )}
              </div>
              <label>
                {t("agents.apiKey")}
                <input
                  type="password"
                  value={profileDraft.api_key}
                  placeholder={t("agents.launch.apiKeyPlaceholder")}
                  onChange={(event) => {
                    setConnectionEdited(true);
                    setProfileDraft((draft) => (draft ? { ...draft, api_key: event.target.value } : draft));
                  }}
                />
              </label>
              <label style={{ gridColumn: "1 / -1" }}>
                {t("agents.proxyUrl")}
                <input
                  value={profileDraft.proxy_url}
                  placeholder={appState.proxy.endpoint || "http://127.0.0.1:28317"}
                  onChange={(event) => {
                    setConnectionEdited(true);
                    setProfileDraft((draft) => (draft ? { ...draft, proxy_url: event.target.value } : draft));
                  }}
                />
              </label>
              <div className="scheme-model-field">
                <div className="scheme-model-header">
                  <span>{t("agents.codexModel", "模型")}</span>
                  <button type="button" onClick={() => setManualModel(!manualModel)}>
                    {t(manualModel ? "agents.models.choose" : "agents.models.manual")}
                  </button>
                  <button type="button" onClick={refreshProfileModels} disabled={proxyStatus === "loading"}>
                    {t("agents.models.refresh")}
                  </button>
                </div>
                {manualModel ? (
                  <input
                    autoFocus
                    autoComplete="off"
                    spellCheck={false}
                    aria-label={t("agents.models.manual")}
                    placeholder="gpt-6.3-astra"
                    value={profileDraft.model}
                    onChange={(event) => setProfileDraft((draft) => draft ? { ...draft, model: event.target.value } : draft)}
                  />
                ) : (
                  <Select
                    value={draftModel}
                    options={[
                      { value: "", label: t("agents.unspecified") },
                      ...modelOptionsForProfile.map((id) => ({ value: id, label: id })),
                    ]}
                    onChange={(value) => setProfileDraft((draft) => draft ? { ...draft, model: value } : draft)}
                  />
                )}
                <span className={`codex-reasoning-status${["empty", "unlisted", "unauthorized", "unavailable", "invalid_response", "invalid_url"].includes(proxyStatus) ? " err" : ""}`} role="status">
                  {t("agents.models." + proxyStatus)}
                </span>
              </div>
              <label className="scheme-effort-field">
                {t("agents.codexReasoning", "思考程度")}
                <Select
                  value={reasoning.value}
                  disabled={modelLevelsLoading}
                  options={reasoningOptions}
                  onChange={(value) => setProfileDraft((draft) => (draft ? { ...draft, reasoning: value } : draft))}
                />
                {modelLevelsLoading ? (
                  <span className="codex-reasoning-status" role="status" aria-live="polite">
                    {t("agents.reasoningLoading", "正在后台读取 Codex 模型目录…")}
                  </span>
                ) : modelLevelsError ? (
                  <span className="codex-reasoning-status err" role="alert" aria-live="polite">
                    {t("agents.reasoningLoadFailed", "读取 Codex 推理档位失败")}
                  </span>
                ) : reasoning.value !== profileDraft.reasoning ? (
                  <span className="codex-reasoning-status" role="status">
                    {t("agents.models.effortAdjusted")} {reasoningLabel(reasoning.value)}
                  </span>
                ) : draftModel && !modelLevels.length ? (
                  <span className="codex-reasoning-status">{t("agents.models.unknownEffort")}</span>
                ) : null}
              </label>
            </div>
            <p className="codex-launch-hint">
              {t("agents.launch.reasoningHint")}
            </p>
            <div className="inline-actions">
                <button className="primary-action" type="button" disabled={modelLevelsLoading || dreamSkinImportBusy} onClick={submitProfileDraft}>
                {t("agents.launch.saveProfile", "保存方案")}
              </button>
              <button className="secondary-action" type="button" onClick={() => setProfileDraft(null)}>
                {t("common.cancel", "取消")}
              </button>
            </div>
          </div>
        ) : null}

        {launchMsg ? (
          <div className={`scheme-status ${launchMsg.ok ? "ok" : "err"}`}>{launchMsg.text}</div>
        ) : null}
      </section>
    );
  }

  function configForm(status: AgentStatus) {
    const configuration = agentConfigurations[status.agent.id];
    const backups = agentBackups[status.agent.id] ?? configuration?.backups ?? [];
    // 模型列表随配置的 API 密钥所绑定的池而变：绑 Kiro → 显示 Kiro 的 claude 模型,
    // 这样这个 CLI 走 Kiro;否则走 Codex（优先代理实时模型,回退内置列表 ∪ 发现的 gpt/codex）。
    const boundProvider = (appState.api_key_bindings ?? []).find(
      (binding) => binding.api_key === apiKey,
    )?.provider_id;
    const codexConfigModels =
      boundProvider === "kiro"
        ? KIRO_MODELS
        : proxyModels.length > 0
          ? proxyModels
          : [
              ...new Set([
                ...(catalogModels.length ? catalogModels : CODEX_OFFLINE_MODELS),
                ...modelOptions
                  .filter((model) => /gpt-|codex/i.test(model.id))
                  .map((model) => model.id),
              ]),
            ];

    return (
      <div className="agent-config-panel">
        <div className="settings-form-grid">
          <label>
            {t("agents.mode")}
            <Select
              value={mode}
              options={[
                { value: "manual", label: t("agents.modeManual") },
                { value: "automatic", label: t("agents.modeAuto") },
              ]}
              disabled={isBusy}
              onChange={(value) => setMode(value as AgentConfigMode)}
            />
          </label>
          <label>
            {t("agents.setup")}
            <Select
              value={setupMode}
              options={[
                { value: "proxy", label: t("agents.setupProxy") },
                { value: "default", label: t("agents.setupDefault") },
              ]}
              disabled={isBusy}
              onChange={(value) => setSetupMode(value as AgentSetupMode)}
            />
          </label>
          <label>
            {t("agents.storage")}
            <Select
              value={storageOption}
              options={[
                { value: "json", label: t("agents.storageJson") },
                { value: "shell", label: t("agents.storageShell") },
                { value: "both", label: t("agents.storageBoth") },
              ]}
              disabled={isBusy}
              onChange={(value) => setStorageOption(value as AgentConfigStorageOption)}
            />
          </label>
          <label>
            {t("agents.proxyUrl")}
            <input value={proxyUrl} onChange={(event) => setProxyUrl(event.target.value)} placeholder={appState.proxy.endpoint} />
          </label>
          <label>
            {t("agents.apiKey")}
            <input type="password" value={apiKey} onChange={(event) => setApiKey(event.target.value)} placeholder={t("agents.apiKeyPlaceholder")} />
          </label>
        </div>

        {status.agent.id === "codex" ? (
          <div className="settings-form-grid">
            <label>
              {t("agents.codexModel", "模型")}
              <Select
                value={slotDrafts.sonnet ?? appState.settings.codex_model ?? ""}
                options={[
                  { value: "", label: t("agents.unspecified") },
                  ...codexConfigModels.map((model) => ({ value: model, label: model })),
                ]}
                disabled={isBusy}
                onChange={(value) => setSlotDrafts((current) => ({ ...current, sonnet: value }))}
              />
            </label>
          </div>
        ) : (
          <div className="settings-form-grid">
            {modelSlots.map((slot) => (
              <label key={slot}>
                {slotLabel(slot)} {t("agents.model")}
                {modelOptions.length > 0 ? (
                  <Select
                    value={slotDrafts[slot] ?? ""}
                    options={[{ value: "", label: t("agents.unspecified") }, ...modelOptions.map((model) => ({ value: model.id, label: model.name || model.id }))]}
                    disabled={isBusy}
                    onChange={(value) => setSlotDrafts((current) => ({ ...current, [slot]: value }))}
                  />
                ) : (
                  <input
                    value={slotDrafts[slot] ?? ""}
                    onChange={(event) => setSlotDrafts((current) => ({ ...current, [slot]: event.target.value }))}
                    placeholder={`${slot}-model-id`}
                  />
                )}
              </label>
            ))}
          </div>
        )}

        <div className="inline-actions">
          <button className="secondary-action" type="button" onClick={() => void onReadConfiguration(status.agent.id)} disabled={isBusy}>
            {t("agents.readConfig")}
          </button>
          <button
            className="primary-action"
            type="button"
            onClick={() => void submitConfiguration(status)}
            disabled={isBusy || (setupMode === "proxy" && proxyUrl.trim().length === 0)}
          >
            {mode === "automatic" ? t("agents.writeConfig") : t("agents.generateConfig")}
          </button>
          <button className="danger-action" type="button" onClick={() => void onResetConfiguration(status.agent.id)} disabled={isBusy}>
            {t("agents.resetDefault")}
          </button>
        </div>

        {configuration ? <SavedConfigurationCard configuration={configuration} /> : null}
        {agentResult ? <AgentResultCard result={agentResult} /> : null}
        <BackupList
          backups={backups}
          isBusy={isBusy}
          onRefresh={() => void onListBackups(status.agent.id)}
          onRestore={(backupPath) => void onRestoreBackup(status.agent.id, backupPath)}
        />
      </div>
    );
  }

  // ---- 顶部指标 + 运行概览的派生数据(全部来自现有状态,不新增后端接口)----
  const detectedCount = sortedAgents.length;
  const runningCount = activeProfileId ? 1 : 0;
  const codexInstalled = installedAgents.some((status) => status.agent.id === "codex");
  const expandedConfigStatus =
    installedAgents.find((status) => status.agent.id !== "codex" && status.agent.id === expandedId) ?? null;
  const proxyRunning = appState.proxy.status === "running";
  const endpointHost = (appState.proxy.endpoint || "").replace(/^https?:\/\//, "");
  const activeProfile = codexProfiles.find((profile) => profile.id === activeProfileId) ?? null;

  return (
    <section className="section-page agents-page agents-redesign">
      <header className="page-topbar" data-tauri-drag-region>
        <h1 data-tauri-drag-region="false">{t("nav.agents")}</h1>
        <div className="rose-agents-portrait" aria-hidden="true">
          <img src="/rose/character-avatar.png" alt="" />
        </div>
        <button
          className={`btn${isBusy ? " is-busy" : ""}`}
          type="button"
          onClick={onRefreshAgents}
          disabled={isBusy}
          title={t("agents.refresh", "重新检测")}
          aria-label={t("agents.refresh", "重新检测")}
        >
          <Icon name="refresh" />
          {t("agents.refreshStatus", "刷新状态")}
        </button>
      </header>

      <p className="page-subtitle">{t("agents.pageSubtitle", "管理 CLI 智能体与本地代理启动方案")}</p>

      <section className="metrics" aria-label={t("agents.overview", "智能体概览")}>
        <article className="metric">
          <div className="metric-icon"><Icon name="layers" /></div>
          <div>
            <div className="metric-label">{t("agents.metricDetected", "已检测")}</div>
            <div className="metric-value">{detectedCount}</div>
          </div>
        </article>
        <article className="metric installed">
          <div className="metric-icon"><Icon name="package" /></div>
          <div>
            <div className="metric-label">{t("agents.installed")}</div>
            <div className="metric-value">{installedAgents.length}</div>
          </div>
        </article>
        <article className="metric configured">
          <div className="metric-icon"><Icon name="check" /></div>
          <div>
            <div className="metric-label">{t("agents.configured")}</div>
            <div className="metric-value">{configuredAgents.length}</div>
          </div>
        </article>
        <article className="metric running">
          <div className="metric-icon"><Icon name="play" /></div>
          <div>
            <div className="metric-label">{t("agents.launch.running", "运行中")}</div>
            <div className="metric-value">{runningCount}</div>
          </div>
        </article>
      </section>

      <section className="top-grid">
        <article className="panel">
          <div className="panel-head">
            <h2 className="panel-title">{t("agents.connectedTitle", "已接入智能体")}</h2>
            <span className="panel-note">
              {installedAgents.length} {t("agents.installedToolsUnit", "个已安装工具")}
            </span>
          </div>
          <div className="agent-list">
            {installedAgents.length === 0 ? (
              <p className="agent-empty">{t("agents.noneInstalled", "尚未检测到已安装的 CLI 智能体。")}</p>
            ) : (
              installedAgents.map((status) => (
                <AgentCard
                  key={status.agent.id}
                  status={status}
                  accent={agentAccent(status.agent.id)}
                  expanded={expandedId === status.agent.id}
                  isBusy={isBusy}
                  onConfigure={
                    status.agent.id === "codex"
                      ? undefined // Codex 改用「启动方案」配置 + 启动,不再需要单独的「配置」面板
                      : () => setExpandedId((current) => (current === status.agent.id ? null : status.agent.id))
                  }
                  onRepairVisibility={status.agent.id === "codex" ? () => void repairCodexVisibility() : undefined}
                  repairBusy={repairVisibilityBusy}
                />
              ))
            )}
          </div>
          {installedAgents.length > 0 ? (
            <div className="panel-footer-link">
              <span>{t("agents.viewAllConnected", "查看全部已接入")}</span>
              <span aria-hidden="true">›</span>
            </div>
          ) : null}
        </article>

        <article className="panel runtime-panel">
          <div className="panel-head">
            <h2 className="panel-title">{t("agents.runtimeTitle", "运行概览")}</h2>
            <span className="badge running">
              <i className="tiny-dot" />
              {t("agents.live", "实时")}
            </span>
          </div>
          <div className="runtime-list">
            <div className="runtime-row">
              <Icon name="server" />
              <span className="runtime-label">{t("agents.runtime.proxy", "本地代理")}</span>
              <span className={`runtime-value${proxyRunning ? " healthy" : ""}`}>
                <i className="tiny-dot" />
                {proxyRunning
                  ? (
                      <span className="runtime-value-copy">
                        <strong>{t("agents.runtime.proxyOk", "运行正常")}</strong>
                        {endpointHost ? <small>{endpointHost}</small> : null}
                      </span>
                    )
                  : t("agents.runtime.proxyDown", "未运行")}
              </span>
            </div>
            <div className="runtime-row">
              <Icon name="cube" />
              <span className="runtime-label">{t("agents.runtime.currentAgent", "当前智能体")}</span>
              <span className="runtime-value">
                <i className="tiny-dot" />
                {activeProfileId ? "Codex" : t("agents.runtime.none", "—")}
              </span>
            </div>
            <div className="runtime-row">
              <Icon name="play" />
              <span className="runtime-label">{t("agents.runtime.currentScheme", "当前方案")}</span>
              <span className="runtime-value">
                <i className="tiny-dot" />
                {activeProfile?.name ?? t("agents.runtime.none", "—")}
              </span>
            </div>
            <div className="runtime-row">
              <Icon name="route" />
              <span className="runtime-label">{t("agents.runtime.route", "路由状态")}</span>
              <span className={`runtime-value${proxyRunning ? " healthy" : ""}`}>
                {proxyRunning ? t("agents.runtime.ready", "就绪") : t("agents.runtime.notReady", "未就绪")}
              </span>
            </div>
          </div>
          <img
            className="route-asset"
            src="/agents/route-flow.svg"
            alt={t("agents.runtime.routeAlt", "Codex 到启动方案与本地代理的路由关系")}
          />
        </article>
      </section>

      {expandedConfigStatus ? (
        <section className="panel config-panel">
          <div className="panel-head">
            <h2 className="panel-title">
              {expandedConfigStatus.agent.display_name} · {t("agents.configure")}
            </h2>
            <button className="btn small" type="button" onClick={() => setExpandedId(null)}>
              {t("common.collapse")}
            </button>
          </div>
          {configForm(expandedConfigStatus)}
        </section>
      ) : null}

      {/* 探测结果只影响安装状态，不能隐藏已保存的方案和重新探测入口。 */}
      {codexLaunchPanel()}

      {notInstalledAgents.length > 0 ? (
        <section className="panel discovery-panel">
          <div className="panel-head">
            <h2 className="panel-title">{t("agents.discoverTitle", "发现更多智能体")}</h2>
            <span className="panel-note">{t("agents.discoverNote", "自动扫描 PATH 与常见安装路径")}</span>
          </div>
          <div className="discovery-grid">
            {notInstalledAgents.map((status) => {
              const accent = agentAccent(status.agent.id);
              const initial = status.agent.display_name.trim().charAt(0).toUpperCase() || "?";
              return (
                <article className="discovery-card" key={status.agent.id}>
                  <span
                    className="discovery-mark"
                    style={{ color: `#${accent}`, background: `#${accent}14` }}
                    aria-hidden="true"
                  >
                    {initial}
                  </span>
                  <div className="discovery-info">
                    <strong>{status.agent.display_name}</strong>
                    <span>{t("agents.discoverDesc", "自动检测系统中的安装")}</span>
                  </div>
                  <button className="detect-btn" type="button" onClick={onRefreshAgents} disabled={isBusy}>
                    {t("agents.autoDetect", "自动检测")}
                  </button>
                </article>
              );
            })}
          </div>
          <div className="discovery-footer">
            <span>
              <Icon name="info" />
              {t("agents.discoverFooter", "自动检测基于环境变量 PATH 与常见安装路径进行扫描，未找到时可按工具文档完成安装。")}
            </span>
            <span className="install-link">{t("agents.installGuide", "查看安装指南")}　›</span>
          </div>
        </section>
      ) : null}

      {action === "detect_agents" ? <p className="detecting-note">{t("agents.detecting")}</p> : null}
    </section>
  );
}

function AgentCard({
  status,
  accent,
  expanded = false,
  isBusy,
  onConfigure,
  onRepairVisibility,
  repairBusy = false,
}: {
  status: AgentStatus;
  accent: string;
  expanded?: boolean;
  isBusy: boolean;
  onConfigure?: () => void;
  onRepairVisibility?: () => void;
  repairBusy?: boolean;
}) {
  const t = useT();
  const initial = status.agent.display_name.trim().charAt(0).toUpperCase() || "?";

  return (
    <div className="agent-row">
      <span
        className="agent-mark"
        style={{ color: `#${accent}`, background: `#${accent}14`, borderColor: `#${accent}29` }}
        aria-hidden="true"
      >
        {initial}
      </span>
      <div className="agent-row-info">
        <div className="agent-name-line">
          <span className="agent-name">{status.agent.display_name}</span>
          {status.configured ? (
            <span className="badge success">{t("agents.configured")}</span>
          ) : (
            <>
              <span className="badge warning">{t("agents.installed")}</span>
              <span className="badge warning">{t("agents.needConfig", "需要配置")}</span>
            </>
          )}
        </div>
        {status.binary_path ? <div className="path">{status.binary_path}</div> : null}
      </div>
      <div className="agent-row-actions">
        {onRepairVisibility ? (
          <button className="btn small" type="button" onClick={onRepairVisibility} disabled={repairBusy}>
            {repairBusy ? t("agents.launch.repairingVisibility", "修复中…") : t("agents.launch.repairVisibility", "修复可见性")}
          </button>
        ) : null}
        {onConfigure ? (
          <button className="btn small" type="button" onClick={onConfigure} disabled={isBusy}>
            {expanded ? t("common.collapse") : status.configured ? t("agents.reconfigure") : t("agents.configure")}
          </button>
        ) : null}
      </div>
    </div>
  );
}

function SavedConfigurationCard({ configuration }: { configuration: SavedAgentConfiguration }) {
  const t = useT();
  const slots = Object.entries(configuration.model_slots).filter(([, value]) => Boolean(value));

  return (
    <div className="record-card fallback-entry-card">
      <div className="record-meta">
        <span>{configuration.is_proxy_configured ? t("agents.proxyConfigured") : t("agents.proxyNotDetected")}</span>
        <span>{configuration.api_key_masked ?? t("agents.noKey")}</span>
      </div>
      <dl className="detail-list compact-details">
        <div>
          <dt>{t("agents.baseUrl")}</dt>
          <dd>{configuration.base_url ?? "未配置"}</dd>
        </div>
        <div>
          <dt>{t("agents.backups")}</dt>
          <dd>{configuration.backups.length}</dd>
        </div>
        {slots.map(([slot, value]) => (
          <div key={slot}>
            <dt>{slot}</dt>
            <dd>{value}</dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

function AgentResultCard({ result }: { result: AgentConfigurationResult }) {
  const t = useT();
  return (
    <div className={`record-card quota-account-card quota-account-card--${result.success ? "good" : "warn"}`}>
      <div className="record-meta">
        <span>{result.mode}</span>
        <span>{configTypeLabel(result.config_type)}</span>
        <span>{result.models_configured} {t("agents.modelsUnit")}</span>
      </div>
      <p>{result.instructions}</p>
      <dl className="detail-list compact-details">
        <div>
          <dt>{t("agents.configPath")}</dt>
          <dd>{result.config_path ?? "manual output"}</dd>
        </div>
        <div>
          <dt>{t("agents.authPath")}</dt>
          <dd>{result.auth_path ?? "无"}</dd>
        </div>
        <div>
          <dt>{t("agents.backup")}</dt>
          <dd>{result.backup_path ?? "未创建"}</dd>
        </div>
      </dl>
      {result.error ? <p className="empty-copy">{result.error}</p> : null}
      {result.raw_configs.map((config) => (
        <div className="stacked-form muted-form" key={`${config.filename ?? config.format}-${config.target_path ?? "manual"}`}>
          <strong>{config.filename ?? config.format}</strong>
          <small>{config.target_path ?? config.instructions}</small>
          <textarea readOnly value={config.content} rows={Math.min(12, Math.max(4, config.content.split("\n").length))} />
        </div>
      ))}
    </div>
  );
}

function BackupList({
  backups,
  isBusy,
  onRefresh,
  onRestore,
}: {
  backups: AgentBackupFile[];
  isBusy: boolean;
  onRefresh: () => void;
  onRestore: (backupPath: string) => void;
}) {
  const t = useT();
  return (
    <div className="stacked-form muted-form">
      <div className="panel-header">
        <div>
          <p className="eyebrow">{t("agents.backups")}</p>
          <h3>配置备份</h3>
        </div>
        <button className="ghost-action" type="button" onClick={onRefresh} disabled={isBusy}>
          刷新
        </button>
      </div>
      {backups.length === 0 ? (
        <p className="empty-copy">暂无备份。automatic 写入或恢复前会自动创建备份。</p>
      ) : (
        <div className="record-list compact-records">
          {backups.map((backup) => (
            <div className="record-card fallback-entry-card" key={backup.path}>
              <div>
                <strong>{backup.display_name}</strong>
                <small>{new Date(backup.timestamp_unix_seconds * 1000).toLocaleString()}</small>
              </div>
              <p>{backup.path}</p>
              <button className="secondary-action" type="button" onClick={() => onRestore(backup.path)} disabled={isBusy}>
                恢复
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function slotLabel(slot: ModelSlot) {
  switch (slot) {
    case "opus":
      return "Opus";
    case "sonnet":
      return "Sonnet";
    case "haiku":
      return "Haiku";
  }
}

function configTypeLabel(type: AgentStatus["agent"]["config_type"] | AgentConfigurationResult["config_type"]) {
  switch (type) {
    case "environment":
      return "Environment";
    case "file":
      return "File";
    case "both":
      return "File + Env";
  }
}
