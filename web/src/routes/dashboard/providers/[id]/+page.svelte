<script>
  import { untrack } from "svelte";
  import { page } from "$app/state";
  import { goto } from "$app/navigation";
  import { getProviderIconSrc, markProviderIconMissing } from "$lib/shared/utils/providerIcon";
  import {
    Card,
    Button,
    Modal,
    CardSkeleton,
    OAuthModal,
    KiroOAuthWrapper,
    CursorAuthModal,
    ZedAuthModal,
    XiaomiMimoAuthModal,
    IFlowCookieModal,
    GitLabAuthModal,
    Toggle,
    EditConnectionModal,
    NoAuthProxyCard,
    ConfirmModal,
  } from "$lib/shared/components";
  import {
    OAUTH_PROVIDERS,
    APIKEY_PROVIDERS,
    FREE_PROVIDERS,
    FREE_TIER_PROVIDERS,
    WEB_COOKIE_PROVIDERS,
    getProviderAlias,
    isOpenAICompatibleProvider,
    isAnthropicCompatibleProvider,
  } from "$lib/shared/constants/providers";
  import { getModelsByProviderId, getModelKind } from "$lib/shared/constants/models";
  import { getThinkingLevels } from "open-sse/providers/thinkingLevels.js";
  import { useCopyToClipboard } from "$lib/shared/hooks/useCopyToClipboard.svelte.js";
  import { useModelCaps } from "$lib/shared/hooks/useModelCaps.svelte.js";
  import { translate } from "$lib/i18n/runtime";
  import { fetchSuggestedModels } from "$lib/shared/utils/providerModelsFetcher";
  import { applyQoderModelNames, getProviderCustomModelRows } from "$lib/shared/utils/providerCustomModels";
  import ModelRow from "./ModelRow.svelte";
  import CompatibleModelsSection from "./CompatibleModelsSection.svelte";
  import ConnectionRow from "./ConnectionRow.svelte";
  import AddApiKeyModal from "./AddApiKeyModal.svelte";
  import EditCompatibleNodeModal from "./EditCompatibleNodeModal.svelte";
  import AddCustomModelModal from "./AddCustomModelModal.svelte";
  import BulkImportCodexModal from "./BulkImportCodexModal.svelte";
  import BulkImportGrokCliModal from "./BulkImportGrokCliModal.svelte";
  import CustomConfigCard from "./CustomConfigCard.svelte";
  import AutoPingScheduleModal from "./AutoPingScheduleModal.svelte";
  import WebLoginButton, { WEB_LOGIN_PROVIDERS } from "../components/WebLoginButton.svelte";
  import MinimaxLeaseButton from "../components/MinimaxLeaseButton.svelte";
  import { getScheduleSlotLabels } from "$lib/shared/services/quotaPingSchedule";

  const ONE_BY_ONE_DELAY_MS = 1000;

  const MCODE_LEASE_PROVIDERS = new Set(["minimax-code", "minimax-code-global"]);

  // Providers whose registry list is only an offline fallback: the dashboard
  // renders the live per-connection catalog from GET /api/providers/[id]/models
  // when one resolves, and falls back to the static rows otherwise.
  const LIVE_MODEL_CATALOG_PROVIDERS = new Set(["cursor", "zed", "claude", "commandcode", "antigravity"]);

  const AUTO_PING_SETTINGS_KEYS = {
    claude: "claudeAutoPing",
    codex: "codexAutoPing",
  };

  function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  const RECONNECT_UNSUPPORTED_PROVIDERS = new Set(["kiro", "cursor", "zed", "gitlab", "codex", "xai", "trae", "windsurf", "xiaomi-mimo"]);

  const AG_RISK_STORAGE_KEY = "ag_risk_confirmed";

  const providerId = $derived(page.params.id);
  const { getCaps } = useModelCaps();
  const clip = useCopyToClipboard();

  let connections = $state([]);
  let loading = $state(true);
  let providerNode = $state(null);
  let proxyPools = $state([]);
  let showOAuthModal = $state(false);
  let reconnectConnectionId = $state(null);
  let showXiaomiMimoModal = $state(false);
  let showIFlowCookieModal = $state(false);
  let showAddApiKeyModal = $state(false);
  let addConnectionError = $state("");
  let showBulkImportCodex = $state(false);
  let showBulkImportGrokCli = $state(false);
  let showEditModal = $state(false);
  let showEditNodeModal = $state(false);
  let showBulkProxyModal = $state(false);
  let selectedConnection = $state(null);
  let modelAliases = $state({});
  let customModels = $state([]);
  let headerImgError = $state(false);
  let modelTestResults = $state({});
  let modelsTestError = $state("");
  let testingModelIds = $state(new Set());
  let showAddCustomModel = $state(false);
  let selectedConnectionIds = $state([]);
  let bulkProxyPoolId = $state("__none__");
  let bulkUpdatingProxy = $state(false);
  let providerStrategy = $state(null);
  let providerStickyLimit = $state("");
  let thinkingMode = $state("auto");
  let autoPing = $state({ enabled: false, connections: {}, schedules: {} });
  let scheduleConnection = $state(null);
  let suggestedModels = $state([]);
  let liveModels = $state([]);
  // Live-catalog fetch warning/error (surfaced for zed only; cursor behavior unchanged).
  let liveModelsError = $state(null);
  let kiloFreeModels = $state([]);
  let disabledModelIds = $state([]);
  let confirmState = $state(null);
  let showAgRiskModal = $state(false);
  let oneByOneRunning = $state(false);
  let oneByOneStopping = $state(false);
  let oneByOneCurrentConnectionId = $state(null);
  let oneByOneResults = $state({});
  let oneByOneSummary = $state(null);
  let stopOneByOneRef = false;
  let importingQoderModels = $state(false);
  let importingClineModels = $state(false);

  const openOAuthConnection = () => {
    showOAuthModal = true;
  };

  const triggerOAuthConnection = () => {
    if (providerId === "antigravity" && typeof window !== "undefined") {
      const confirmed = window.localStorage.getItem(AG_RISK_STORAGE_KEY) === "true";
      if (!confirmed) {
        showAgRiskModal = true;
        return;
      }
    }
    // Xiaomi Desktop: auto-import local credentials first, OAuth as fallback
    if (providerId === "xiaomi-mimo") {
      showXiaomiMimoModal = true;
      return;
    }
    if (isOAuth) {
      openOAuthConnection();
      return;
    }
    addConnectionError = "";
    showAddApiKeyModal = true;
  };

  const triggerApiKeyConnection = () => {
    addConnectionError = "";
    showAddApiKeyModal = true;
  };

  const triggerAddConnection = () => {
    if (isOAuth) {
      triggerOAuthConnection();
      return;
    }
    triggerApiKeyConnection();
  };

  const handleAgRiskConfirm = () => {
    if (typeof window !== "undefined") {
      window.localStorage.setItem(AG_RISK_STORAGE_KEY, "true");
    }
    showAgRiskModal = false;
    if (isOAuth) {
      openOAuthConnection();
      return;
    }
    triggerApiKeyConnection();
  };

  const providerInfo = $derived(
    providerNode
      ? {
          id: providerNode.id,
          name: providerNode.name || (providerNode.type === "anthropic-compatible" ? "Anthropic Compatible" : "OpenAI Compatible"),
          color: providerNode.type === "anthropic-compatible" ? "#D97757" : "#10A37F",
          textIcon: providerNode.type === "anthropic-compatible" ? "AC" : "OC",
          apiType: providerNode.apiType,
          baseUrl: providerNode.baseUrl,
          type: providerNode.type,
        }
      : (OAUTH_PROVIDERS[providerId] || APIKEY_PROVIDERS[providerId] || FREE_PROVIDERS[providerId] || FREE_TIER_PROVIDERS[providerId] || WEB_COOKIE_PROVIDERS[providerId])
  );
  const authModes = $derived(providerInfo?.authModes || []);
  const isOAuth = $derived(!!OAUTH_PROVIDERS[providerId] || !!FREE_PROVIDERS[providerId] || authModes.includes("oauth"));
  const supportsApiKeyAuth = $derived(!!APIKEY_PROVIDERS[providerId] || authModes.includes("apikey"));
  // Reconnect reuses the generic OAuthModal → /exchange or /poll. Providers with their own
  // login modal or a server-side proxy that saves the connection itself are not wired yet.
  const supportsReconnect = $derived(isOAuth && !RECONNECT_UNSUPPORTED_PROVIDERS.has(providerId));
  const isFreeNoAuth = $derived(!!FREE_PROVIDERS[providerId]?.noAuth);
  const staticModels = $derived(getModelsByProviderId(providerId));
  const models = $derived(
    LIVE_MODEL_CATALOG_PROVIDERS.has(providerId) && liveModels.length > 0
      ? liveModels
      : applyQoderModelNames(staticModels, customModels, getProviderAlias(providerId))
  );
  const providerAlias = $derived(getProviderAlias(providerId));

  const isOpenAICompatible = $derived(isOpenAICompatibleProvider(providerId));
  const isAnthropicCompatible = $derived(isAnthropicCompatibleProvider(providerId));
  const isCompatible = $derived(isOpenAICompatible || isAnthropicCompatible);
  const hasDualAuthModes = $derived(!isCompatible && isOAuth && supportsApiKeyAuth);
  const oauthConnectionLabel = $derived(
    providerId === "xai" ? "Grok Build OAuth"
    : providerId === "grok-cli" ? "Grok CLI Device Login"
    : providerId === "kimi" ? "Kimi Coding OAuth"
    : (providerId === "opencode-go" || providerId === "opencode-zen") ? "OpenCode Console Sign-in"
    : providerId === "opendesign-go" ? "OpenDesign Sign-in"
    : "OAuth"
  );
  const apiKeyConnectionLabel = $derived(
    providerId === "xai" ? "xAI API Key"
    : providerId === "kimi" ? "Kimi API Key"
    : (providerId === "qoder" || providerId === "qoder-cn") ? "PAT"
    : "API Key"
  );
  // Resolve suffix "(level)" for a model when a thinking level is picked and the model supports it.
  const resolveThinkingSuffix = (modelId) => {
    if (!thinkingMode || thinkingMode === "auto") return null;
    const levels = getThinkingLevels(providerId, modelId);
    return levels && levels.includes(thinkingMode) ? thinkingMode : null;
  };
  const providerStorageAlias = $derived(isCompatible ? providerId : providerAlias);
  // Union of levels across this provider's reasoning models — drives the level picker options.
  // Include custom models too (e.g. manually added gpt-5.6-sol → max).
  const providerThinkingLevels = $derived.by(() => {
    const set = new Set();
    const seen = new Set();
    const addLevels = (modelId) => {
      if (!modelId || seen.has(modelId)) return;
      seen.add(modelId);
      const lv = getThinkingLevels(providerId, modelId);
      if (lv) lv.forEach((l) => { if (l !== "none") set.add(l); });
    };
    for (const m of models) addLevels(m.id);
    for (const m of kiloFreeModels) addLevels(m.id);
    for (const entry of customModels) {
      if (entry.providerAlias !== providerStorageAlias) continue;
      if ((entry.kind || entry.type || "llm") !== "llm") continue;
      addLevels(entry.id);
    }
    return set.size ? ["auto", ...[...set]] : null;
  });
  const providerDisplayAlias = $derived(
    isCompatible
      ? (providerNode?.prefix || providerId)
      : providerAlias
  );

  const fetchDisabledModels = async () => {
    try {
      const res = await fetch(`/api/models/disabled?providerAlias=${encodeURIComponent(providerStorageAlias)}`, { cache: "no-store" });
      const data = await res.json();
      if (res.ok) disabledModelIds = data.ids || [];
    } catch (error) {
      console.log("Error fetching disabled models:", error);
    }
  };

  const handleDisableModel = async (modelId) => {
    try {
      const res = await fetch("/api/models/disabled", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerAlias: providerStorageAlias, ids: [modelId] }),
      });
      if (res.ok) await fetchDisabledModels();
    } catch (error) {
      console.log("Error disabling model:", error);
    }
  };

  const handleEnableModel = async (modelId) => {
    try {
      const res = await fetch(`/api/models/disabled?providerAlias=${encodeURIComponent(providerStorageAlias)}&id=${encodeURIComponent(modelId)}`, { method: "DELETE" });
      if (res.ok) await fetchDisabledModels();
    } catch (error) {
      console.log("Error enabling model:", error);
    }
  };

  const handleDisableAll = async (ids) => {
    if (!ids.length) return;
    confirmState = {
      title: "Disable All Models",
      message: `Disable all ${ids.length} model(s)?`,
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch("/api/models/disabled", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ providerAlias: providerStorageAlias, ids }),
          });
          if (res.ok) await fetchDisabledModels();
        } catch (error) {
          console.log("Error disabling all models:", error);
        }
      },
    };
  };

  const handleEnableAll = async () => {
    try {
      const res = await fetch(`/api/models/disabled?providerAlias=${encodeURIComponent(providerStorageAlias)}`, { method: "DELETE" });
      if (res.ok) await fetchDisabledModels();
    } catch (error) {
      console.log("Error enabling all models:", error);
    }
  };

  // Define callbacks BEFORE the effect that uses them
  const fetchAliases = async () => {
    try {
      const res = await fetch("/api/models/alias");
      const data = await res.json();
      if (res.ok) {
        modelAliases = data.aliases || {};
      }
    } catch (error) {
      console.log("Error fetching aliases:", error);
    }
  };

  const fetchCustomModels = async () => {
    try {
      const res = await fetch("/api/models/custom", { cache: "no-store" });
      const data = await res.json();
      if (res.ok) {
        customModels = data.models || [];
      }
    } catch (error) {
      console.log("Error fetching custom models:", error);
    }
  };

  // Fetch free models from Kilo API for kilocode provider
  $effect(() => {
    const pid = providerId;
    if (pid !== "kilocode") return;
    fetch("/api/providers/kilo/free-models")
      .then((res) => res.json())
      .then((data) => { if (data.models?.length) kiloFreeModels = data.models; })
      .catch(() => {});
  });

  const fetchConnections = async () => {
    try {
      const [connectionsRes, nodesRes, proxyPoolsRes, settingsRes] = await Promise.all([
        fetch("/api/providers", { cache: "no-store" }),
        fetch("/api/provider-nodes", { cache: "no-store" }),
        fetch("/api/proxy-pools?isActive=true", { cache: "no-store" }),
        fetch("/api/settings", { cache: "no-store" }),
      ]);
      const connectionsData = await connectionsRes.json();
      const nodesData = await nodesRes.json();
      const proxyPoolsData = await proxyPoolsRes.json();
      const settingsData = settingsRes.ok ? await settingsRes.json() : {};
      if (connectionsRes.ok) {
        const filtered = (connectionsData.connections || []).filter((c) => c.provider === providerId);
        connections = filtered;
      }
      if (proxyPoolsRes.ok) {
        proxyPools = proxyPoolsData.proxyPools || [];
      }
      // Load per-provider strategy override
      const override = (settingsData.providerStrategies || {})[providerId] || {};
      providerStrategy = override.fallbackStrategy || null;
      providerStickyLimit = override.stickyRoundRobinLimit != null ? String(override.stickyRoundRobinLimit) : "1";
      // Load per-provider thinking config
      const thinkingCfg = (settingsData.providerThinking || {})[providerId] || {};
      thinkingMode = thinkingCfg.mode || "auto";
      const autoPingSettingsKey = AUTO_PING_SETTINGS_KEYS[providerId];
      const apCfg = autoPingSettingsKey ? settingsData[autoPingSettingsKey] || {} : {};
      autoPing = { enabled: apCfg.enabled === true, connections: apCfg.connections || {}, schedules: apCfg.schedules || {} };
      if (nodesRes.ok) {
        let node = (nodesData.nodes || []).find((entry) => entry.id === providerId) || null;

        // Newly created compatible nodes can be briefly unavailable on one worker.
        // Retry a few times before showing "Provider not found".
        if (!node && isCompatible) {
          for (let attempt = 0; attempt < 3; attempt += 1) {
            await new Promise((resolve) => setTimeout(resolve, 150));
            const retryRes = await fetch("/api/provider-nodes", { cache: "no-store" });
            if (!retryRes.ok) continue;
            const retryData = await retryRes.json();
            node = (retryData.nodes || []).find((entry) => entry.id === providerId) || null;
            if (node) break;
          }
        }

        providerNode = node;
      }
    } catch (error) {
      console.log("Error fetching connections:", error);
    } finally {
      loading = false;
    }
  };

  const handleUpdateNode = async (formData) => {
    try {
      const res = await fetch(`/api/provider-nodes/${providerId}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(formData),
      });
      const data = await res.json();
      if (res.ok) {
        providerNode = data.node;
        await fetchConnections();
        showEditNodeModal = false;
      }
    } catch (error) {
      console.log("Error updating provider node:", error);
    }
  };

  const saveProviderStrategy = async (strategy, stickyLimit) => {
    try {
      const settingsRes = await fetch("/api/settings", { cache: "no-store" });
      const settingsData = settingsRes.ok ? await settingsRes.json() : {};
      const current = settingsData.providerStrategies || {};

      // Build override: null strategy means remove override, use global
      const override = {};
      if (strategy) override.fallbackStrategy = strategy;
      if (strategy === "round-robin" && stickyLimit !== "") {
        override.stickyRoundRobinLimit = Number(stickyLimit) || 3;
      }

      const updated = { ...current };
      if (Object.keys(override).length === 0) {
        delete updated[providerId];
      } else {
        updated[providerId] = override;
      }

      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerStrategies: updated }),
      });
    } catch (error) {
      console.log("Error saving provider strategy:", error);
    }
  };

  const handleRoundRobinToggle = (enabled) => {
    const strategy = enabled ? "round-robin" : null;
    const sticky = enabled ? (providerStickyLimit || "1") : providerStickyLimit;
    if (enabled && !providerStickyLimit) providerStickyLimit = "1";
    providerStrategy = strategy;
    saveProviderStrategy(strategy, sticky);
  };

  const handleStickyLimitChange = (value) => {
    providerStickyLimit = value;
    saveProviderStrategy("round-robin", value);
  };

  const saveThinkingConfig = async (mode) => {
    try {
      const settingsRes = await fetch("/api/settings", { cache: "no-store" });
      const settingsData = settingsRes.ok ? await settingsRes.json() : {};
      const current = settingsData.providerThinking || {};
      const updated = { ...current };
      if (!mode || mode === "auto") {
        delete updated[providerId];
      } else {
        updated[providerId] = { mode };
      }
      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerThinking: updated }),
      });
    } catch (error) {
      console.log("Error saving thinking config:", error);
    }
  };

  const handleThinkingModeChange = (mode) => {
    thinkingMode = mode;
    saveThinkingConfig(mode);
  };

  const saveAutoPing = async (next) => {
    const autoPingSettingsKey = AUTO_PING_SETTINGS_KEYS[providerId];
    if (!autoPingSettingsKey) return;

    autoPing = next;
    try {
      await fetch("/api/settings", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ [autoPingSettingsKey]: next }),
      });
    } catch (error) {
      console.log("Error saving auto-ping config:", error);
    }
  };

  const handleSaveAutoPing = (connectionId, { reactive, schedule }) => {
    saveAutoPing({
      ...autoPing,
      connections: { ...autoPing.connections, [connectionId]: reactive },
      schedules: { ...autoPing.schedules, [connectionId]: schedule },
    });
  };

  $effect(() => {
    const _pid = providerId;
    const _compat = isCompatible;
    const _storageAlias = providerStorageAlias;
    void _pid;
    void _compat;
    void _storageAlias;
    untrack(() => {
      fetchConnections();
      fetchAliases();
      fetchCustomModels();
      fetchDisabledModels();
    });
  });

  // Live per-connection catalogs (cursor, zed): the static registry carries
  // no usable list, so resolve from the active connection. Fires only when
  // the provider id or connection list changes — no polling, no loop.
  // Cursor path is statement-identical to before; zed adds error surfacing.
  $effect(() => {
    const pid = providerId;
    const conns = connections;
    const isLiveCatalog = LIVE_MODEL_CATALOG_PROVIDERS.has(pid);
    if (!isLiveCatalog) {
      liveModels = [];
      return;
    }

    const connection = conns.find((item) => item.isActive !== false);
    if (!connection?.id) {
      liveModels = [];
      if (pid === "zed") liveModelsError = null;
      return;
    }

    let cancelled = false;
    if (pid === "zed") liveModelsError = null;
    fetch(`/api/providers/${connection.id}/models`, { cache: "no-store" })
      .then(async (res) => ({ ok: res.ok, data: await res.json().catch(() => null) }))
      .then(({ ok, data }) => {
        if (cancelled) return;
        if (ok && Array.isArray(data?.models) && data.models.length > 0) {
          liveModels = data.models;
          if (pid === "zed" && data?.warning) liveModelsError = data.warning;
          return;
        }
        if (pid === "zed") {
          liveModels = [];
          liveModelsError = data?.warning || data?.error || "Zed returned no live models.";
        }
      })
      .catch(() => {
        if (!cancelled && pid === "zed") {
          liveModels = [];
          liveModelsError = "Failed to reach the Zed model catalog.";
        }
      });

    return () => { cancelled = true; };
  });

  // Fetch suggested models from provider's public API (if configured)
  $effect(() => {
    const pid = providerId;
    const fetcher = (OAUTH_PROVIDERS[pid] || APIKEY_PROVIDERS[pid] || FREE_PROVIDERS[pid] || FREE_TIER_PROVIDERS[pid])?.modelsFetcher;
    if (!fetcher) return;
    fetchSuggestedModels(fetcher).then((data) => {
      suggestedModels = data;
    });
  });

  const handleSetAlias = async (modelId, alias, providerAliasOverride = providerAlias) => {
    const fullModel = `${providerAliasOverride}/${modelId}`;
    try {
      const res = await fetch("/api/models/alias", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: fullModel, alias }),
      });
      if (res.ok) {
        await fetchAliases();
      } else {
        const data = await res.json();
        alert(data.error || "Failed to set alias");
      }
    } catch (error) {
      console.log("Error setting alias:", error);
    }
  };

  const handleDeleteAlias = async (alias) => {
    try {
      const res = await fetch(`/api/models/alias?alias=${encodeURIComponent(alias)}`, {
        method: "DELETE",
      });
      if (res.ok) {
        await fetchAliases();
      }
    } catch (error) {
      console.log("Error deleting alias:", error);
    }
  };

  // `transport` pins a realtime STT dispatch marker (shared whitelist
  // STT_TRANSPORT_META); the API only honours it on type "stt" records.
  const handleAddCustomModel = async (modelId, type = "llm", providerAliasOverride = providerStorageAlias, caps, transport) => {
    try {
      const res = await fetch("/api/models/custom", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ providerAlias: providerAliasOverride, id: modelId, type, ...(caps ? { caps } : {}), ...(transport ? { transport } : {}) }),
      });
      if (res.ok) {
        await fetchCustomModels();
        if (typeof window !== "undefined") window.dispatchEvent(new CustomEvent("customModelChanged"));
      } else {
        const data = await res.json();
        alert(data.error || "Failed to add custom model");
      }
    } catch (error) {
      console.log("Error adding custom model:", error);
    }
  };

  const handleDeleteCustomModel = async (modelId, type = "llm", providerAliasOverride = providerStorageAlias) => {
    try {
      const params = new URLSearchParams({ providerAlias: providerAliasOverride, id: modelId, type });
      const res = await fetch(`/api/models/custom?${params}`, { method: "DELETE" });
      if (res.ok) {
        await fetchCustomModels();
        if (typeof window !== "undefined") window.dispatchEvent(new CustomEvent("customModelChanged"));
      }
    } catch (error) {
      console.log("Error deleting custom model:", error);
    }
  };

  // Fetch Qoder model list and automatically add to available models
  const handleImportQoderModels = async () => {
    if (importingQoderModels) return;
    const activeConnection = connections.find((conn) => conn.isActive !== false);
    if (!activeConnection) {
      alert(translate("Please add an active Qoder connection first"));
      return;
    }

    importingQoderModels = true;
    try {
      const res = await fetch(`/api/providers/${activeConnection.id}/models`);
      const data = await res.json();
      if (!res.ok) {
        alert(data.error || translate("Failed to fetch models"));
        return;
      }
      const fetchedModels = data.models || [];
      if (fetchedModels.length === 0) {
        alert(translate("No models returned"));
        return;
      }

      if (providerId === "qoder" || providerId === "qoder-cn") {
        for (const model of fetchedModels) {
          const id = model.id?.replace(/^(qoder-cn|qoder)\//, "");
          if (!id) continue;
          const saved = await fetch("/api/models/custom", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ providerAlias: providerStorageAlias, id, type: "llm", name: model.name || id }),
          });
          if (!saved.ok) {
            const error = await saved.json();
            throw new Error(error.error || "Failed to save model");
          }
        }
        await fetchCustomModels();
        window.dispatchEvent(new CustomEvent("customModelChanged"));
        alert(translate("Successfully updated") + ` ${fetchedModels.length} ` + translate("models"));
        return;
      }

      let importedCount = 0;
      for (const model of fetchedModels) {
        const modelId = model.id || model.name;
        if (!modelId) continue;

        // Qoder model ID format may be "qoder/auto", "qoder-cn/auto" or "auto",
        // need to remove the provider prefix before storing.
        const cleanModelId = modelId.replace(/^(qoder-cn|qoder)\//, "");
        const alreadyExists = customModels.some(
          (entry) => entry.providerAlias === providerStorageAlias && entry.id === cleanModelId && (entry.kind || entry.type || "llm") === "llm"
        ) || Object.values(modelAliases).includes(`${providerStorageAlias}/${cleanModelId}`);
        if (alreadyExists) {
          continue;
        }

        await handleAddCustomModel(cleanModelId, "llm", providerStorageAlias);
        importedCount += 1;
      }

      if (importedCount === 0) {
        alert(translate("All models already exist, no new models added"));
      } else {
        alert(translate("Successfully added") + ` ${importedCount} ` + translate("models"));
      }
    } catch (error) {
      console.log("Error importing Qoder models:", error);
      alert(translate("Error fetching models") + ": " + error.message);
    } finally {
      importingQoderModels = false;
    }
  };

  // Fetch the live Cline /models catalog and add every model not yet present.
  // Cline and ClinePass share the same catalog endpoint (api.cline.bot/api/v1/models).
  const handleImportClineModels = async () => {
    if (importingClineModels) return;
    const activeConnection = connections.find((conn) => conn.isActive !== false);
    if (!activeConnection) {
      alert(translate("Please add an active Cline connection first"));
      return;
    }
    importingClineModels = true;
    try {
      const res = await fetch(`/api/providers/${activeConnection.id}/models`);
      const data = await res.json();
      if (!res.ok) {
        alert(data.error || translate("Failed to fetch models"));
        return;
      }
      const fetchedModels = data.models || [];
      if (fetchedModels.length === 0) {
        alert(translate("No models returned"));
        return;
      }
      let importedCount = 0;
      for (const model of fetchedModels) {
        const modelId = model.id || model.name;
        if (!modelId) continue;
        const alreadyExists = customModels.some(
          (entry) => entry.providerAlias === providerStorageAlias && entry.id === modelId && (entry.kind || entry.type || "llm") === "llm"
        ) || Object.values(modelAliases).includes(`${providerStorageAlias}/${modelId}`);
        if (alreadyExists) {
          continue;
        }
        await handleAddCustomModel(modelId, "llm", providerStorageAlias);
        importedCount += 1;
      }
      if (importedCount === 0) {
        alert(translate("All models already exist, no new models added"));
      } else {
        alert(translate("Successfully added") + ` ${importedCount} ` + translate("models"));
      }
    } catch (error) {
      console.log("Error importing Cline models:", error);
      alert(translate("Error fetching models") + ": " + error.message);
    } finally {
      importingClineModels = false;
    }
  };

  const handleRunOneByOneTest = async () => {
    if (oneByOneRunning || connections.length === 0) return;

    const queuedState = Object.fromEntries(
      connections.map((connection) => [connection.id, { state: "queued", error: null }])
    );

    stopOneByOneRef = false;
    oneByOneRunning = true;
    oneByOneStopping = false;
    oneByOneCurrentConnectionId = null;
    oneByOneResults = queuedState;
    oneByOneSummary = { total: connections.length, completed: 0, passed: 0, failed: 0, stopped: false };

    let passed = 0;
    let failed = 0;

    try {
      for (let index = 0; index < connections.length; index += 1) {
        if (stopOneByOneRef) {
          oneByOneSummary = {
            total: connections.length,
            completed: index,
            passed,
            failed,
            stopped: true,
          };
          break;
        }

        const connection = connections[index];
        oneByOneCurrentConnectionId = connection.id;
        oneByOneResults = {
          ...oneByOneResults,
          [connection.id]: { state: "testing", error: null },
        };

        try {
          const res = await fetch(`/api/providers/${connection.id}/test`, { method: "POST" });
          const data = await res.json();
          const valid = !!data.valid;

          if (valid) {
            passed += 1;
          } else {
            failed += 1;
          }

          oneByOneResults = {
            ...oneByOneResults,
            [connection.id]: {
              state: valid ? "success" : "failed",
              error: valid ? null : (data.error || null),
            },
          };
        } catch (error) {
          failed += 1;
          oneByOneResults = {
            ...oneByOneResults,
            [connection.id]: {
              state: "failed",
              error: error.message || "Test failed",
            },
          };
        }

        oneByOneSummary = {
          total: connections.length,
          completed: index + 1,
          passed,
          failed,
          stopped: false,
        };

        if (index < connections.length - 1) {
          await sleep(ONE_BY_ONE_DELAY_MS);
        }
      }
    } finally {
      oneByOneCurrentConnectionId = null;
      oneByOneRunning = false;
      oneByOneStopping = false;
      stopOneByOneRef = false;
    }
  };

  const handleStopOneByOneTest = () => {
    if (!oneByOneRunning) return;
    stopOneByOneRef = true;
    oneByOneStopping = true;
  };

  const handleDelete = async (id) => {
    confirmState = {
      title: "Delete Connection",
      message: "Delete this connection?",
      onConfirm: async () => {
        confirmState = null;
        try {
          const res = await fetch(`/api/providers/${id}`, { method: "DELETE" });
          if (res.ok) {
            connections = connections.filter((c) => c.id !== id);
          }
        } catch (error) {
          console.log("Error deleting connection:", error);
        }
      },
    };
  };

  const handleBulkDelete = () => {
    const count = selectedConnectionIds.length;
    if (count === 0) return;
    confirmState = {
      title: `Delete ${count} Connection${count > 1 ? "s" : ""}`,
      message: `Delete ${count} connection${count > 1 ? "s" : ""}? This cannot be undone.`,
      onConfirm: async () => {
        confirmState = null;
        let failed = 0;
        const idsToDelete = [...selectedConnectionIds];
        for (const id of idsToDelete) {
          try {
            const res = await fetch(`/api/providers/${id}`, { method: "DELETE" });
            if (!res.ok) failed += 1;
          } catch (error) {
            console.log("Error deleting connection:", error);
            failed += 1;
          }
        }
        connections = connections.filter((c) => !idsToDelete.includes(c.id));
        selectedConnectionIds = [];
        if (failed > 0) alert(`Deleted ${idsToDelete.length - failed} connection(s), ${failed} failed.`);
      },
    };
  };

  const handleOAuthSuccess = () => {
    fetchConnections();
    showOAuthModal = false;
    reconnectConnectionId = null;
  };

  const closeOAuthModal = () => {
    showOAuthModal = false;
    reconnectConnectionId = null;
  };

  const handleReconnect = (connection) => {
    showEditModal = false;
    reconnectConnectionId = connection.id;
    showOAuthModal = true;
  };

  const handleIFlowCookieSuccess = () => {
    fetchConnections();
    showIFlowCookieModal = false;
  };

  const handleSaveApiKey = async (formData) => {
    addConnectionError = "";
    try {
      const res = await fetch("/api/providers", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ provider: providerId, ...formData }),
      });

      let data = null;
      try {
        data = await res.json();
      } catch {
        data = null;
      }

      if (res.ok) {
        await fetchConnections();
        showAddApiKeyModal = false;
        return;
      }

      addConnectionError = data?.error || "Failed to save connection";
    } catch (error) {
      console.log("Error saving connection:", error);
      addConnectionError = "Failed to save connection";
    }
  };

  const handleUpdateConnection = async (formData) => {
    try {
      const res = await fetch(`/api/providers/${selectedConnection.id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(formData),
      });
      if (res.ok) {
        await fetchConnections();
        showEditModal = false;
      }
    } catch (error) {
      console.log("Error updating connection:", error);
    }
  };

  const handleUpdateConnectionStatus = async (id, isActive) => {
    try {
      const res = await fetch(`/api/providers/${id}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ isActive }),
      });
      if (res.ok) {
        connections = connections.map((c) => (c.id === id ? { ...c, isActive } : c));
      }
    } catch (error) {
      console.log("Error updating connection status:", error);
    }
  };

  const handleSwapPriority = async (index1, index2) => {
    // Optimistic update state
    const newConnections = [...connections];
    [newConnections[index1], newConnections[index2]] = [newConnections[index2], newConnections[index1]];
    connections = newConnections;

    try {
      await Promise.all([
        fetch(`/api/providers/${newConnections[index1].id}`, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ priority: index1 }),
        }),
        fetch(`/api/providers/${newConnections[index2].id}`, {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ priority: index2 }),
        }),
      ]);
    } catch (error) {
      console.log("Error swapping priority:", error);
      await fetchConnections();
    }
  };

  const selectedConnections = $derived(connections.filter((conn) => selectedConnectionIds.includes(conn.id)));
  const allSelected = $derived(connections.length > 0 && selectedConnectionIds.length === connections.length);

  const toggleSelectConnection = (connectionId) => {
    selectedConnectionIds = selectedConnectionIds.includes(connectionId)
      ? selectedConnectionIds.filter((id) => id !== connectionId)
      : [...selectedConnectionIds, connectionId];
  };

  const toggleSelectAllConnections = () => {
    if (allSelected) {
      selectedConnectionIds = [];
      return;
    }
    selectedConnectionIds = connections.map((conn) => conn.id);
  };

  const clearSelection = () => {
    selectedConnectionIds = [];
    bulkProxyPoolId = "__none__";
  };

  $effect(() => {
    const conns = connections;
    untrack(() => {
      selectedConnectionIds = selectedConnectionIds.filter((id) => conns.some((conn) => conn.id === id));
    });
  });

  const selectedProxySummary = $derived.by(() => {
    if (selectedConnections.length === 0) return "";
    const poolIds = new Set(selectedConnections.map((conn) => conn.providerSpecificData?.proxyPoolId || "__none__"));
    if (poolIds.size === 1) {
      const onlyId = [...poolIds][0];
      if (onlyId === "__none__") return "All selected currently unbound";
      const pool = proxyPools.find((p) => p.id === onlyId);
      return `All selected currently bound to ${pool?.name || onlyId}`;
    }
    return "Selected connections have mixed proxy bindings";
  });

  const openBulkProxyModal = () => {
    if (selectedConnections.length === 0) return;
    const uniquePoolIds = [...new Set(selectedConnections.map((conn) => conn.providerSpecificData?.proxyPoolId || "__none__"))];
    bulkProxyPoolId = uniquePoolIds.length === 1 ? uniquePoolIds[0] : "__none__";
    showBulkProxyModal = true;
  };

  const closeBulkProxyModal = () => {
    if (bulkUpdatingProxy) return;
    showBulkProxyModal = false;
  };

  const applyProxyAssignments = async (assignments) => {
    bulkUpdatingProxy = true;
    try {
      let failed = 0;
      for (const { connectionId, proxyPoolId } of assignments) {
        try {
          const res = await fetch(`/api/providers/${connectionId}`, {
            method: "PUT",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ proxyPoolId }),
          });
          if (!res.ok) failed += 1;
        } catch (e) {
          console.log("Error applying proxy for", connectionId, e);
          failed += 1;
        }
      }
      if (failed > 0) alert(`Updated with ${failed} failed request(s).`);
      await fetchConnections();
      showBulkProxyModal = false;
    } finally {
      bulkUpdatingProxy = false;
    }
  };

  const handleApplySinglePool = (proxyPoolId) => {
    const targets = connections.map((c) => ({ connectionId: c.id, proxyPoolId }));
    return applyProxyAssignments(targets);
  };

  const handleApplyOneToOne = () => {
    const active = proxyPools.filter((p) => p.isActive === true);
    if (active.length === 0) {
      alert("No active proxy pools available.");
      return;
    }
    const targets = connections.map((c, i) => ({
      connectionId: c.id,
      proxyPoolId: active[i % active.length].id,
    }));
    return applyProxyAssignments(targets);
  };

  const isSelected = (connectionId) => selectedConnectionIds.includes(connectionId);

  const activePools = $derived(proxyPools.filter((p) => p.isActive === true));

  const handleTestModel = async (modelId) => {
    if (testingModelIds.has(modelId)) return;
    testingModelIds = new Set(testingModelIds).add(modelId);
    try {
      const res = await fetch("/api/models/test", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: `${providerStorageAlias}/${modelId}` }),
      });
      const data = await res.json();
      modelTestResults = { ...modelTestResults, [modelId]: data.ok ? "ok" : "error" };
      modelsTestError = data.ok ? "" : (data.error || "Model not reachable");
    } catch {
      modelTestResults = { ...modelTestResults, [modelId]: "error" };
      modelsTestError = "Network error";
    } finally {
      const n = new Set(testingModelIds);
      n.delete(modelId);
      testingModelIds = n;
    }
  };

  // Combine hardcoded models with Kilo free models (deduplicated)
  // Exclude non-llm models (embedding, tts, etc.) — they have dedicated pages under media-providers
  const allLlmModels = $derived(
    [
      ...models,
      ...kiloFreeModels.filter((fm) => !models.some((m) => m.id === fm.id)),
    ].filter((m) => {
      const k = getModelKind(m);
      return !k || k === "llm";
    })
  );
  const disabledSet = $derived(new Set(disabledModelIds));
  const displayModels = $derived(allLlmModels.filter((m) => !disabledSet.has(m.id)));
  const disabledDisplayModels = $derived(allLlmModels.filter((m) => disabledSet.has(m.id)));
  const customModelRows = $derived(
    getProviderCustomModelRows({
      customModels,
      modelAliases,
      providerAlias: providerStorageAlias,
      builtInModels: models,
      type: "llm",
    })
  );
  const activeModelIds = $derived(
    allLlmModels.map((m) => m.id).filter((id) => !disabledModelIds.includes(id))
  );
  const notAddedSuggestedModels = $derived.by(() => {
    if (suggestedModels.length === 0) return [];
    const addedFullModels = new Set([
      ...Object.values(modelAliases),
      ...customModelRows.map((model) => model.fullModel),
    ]);
    const hardcodedIds = new Set(models.map((m) => m.id));
    return suggestedModels.filter(
      (m) => !addedFullModels.has(`${providerStorageAlias}/${m.id}`) && !hardcodedIds.has(m.id)
    );
  });

  const chinaRegionErrorUrl = $derived.by(() => {
    if (!modelsTestError || !/RegionError|hosted in China|regionNotAllowed/i.test(modelsTestError)) {
      return null;
    }
    const str = typeof modelsTestError === "string" ? modelsTestError : JSON.stringify(modelsTestError);
    const linkMatch = str.match(/https:\/\/opencode\.ai\/workspace\/[^\s"')]+/);
    const wrkMatch = str.match(/wrk_[0-9A-Za-z]+/);
    return linkMatch
      ? (linkMatch[0].endsWith("/go") ? linkMatch[0] : `${linkMatch[0]}/go`)
      : wrkMatch
        ? `https://opencode.ai/workspace/${wrkMatch[0]}/go`
        : "https://opencode.ai";
  });

  // Determine icon path: OpenAI Compatible providers use specialized icons
  const headerIconPath = $derived.by(() => {
    if (!providerInfo) return null;
    if (isOpenAICompatible && providerInfo.apiType) {
      return providerInfo.apiType === "responses" ? "/providers/oai-r.png" : "/providers/oai-cc.png";
    }
    if (isAnthropicCompatible) {
      return "/providers/anthropic-m.png";
    }
    return getProviderIconSrc(providerInfo.id);
  });
</script>

{#if loading}
  <div class="flex flex-col gap-8">
    <CardSkeleton />
    <CardSkeleton />
  </div>
{:else if !providerInfo}
  <div class="text-center py-20">
    <p class="text-text-muted">Provider not found</p>
    <a href="/dashboard/providers" class="text-primary mt-4 inline-block">
      Back to Providers
    </a>
  </div>
{:else}
  <div class="flex min-w-0 flex-col gap-6 px-1 sm:gap-8 sm:px-0">
    <!-- Header -->
    <div class="min-w-0">
      <a
        href="/dashboard/providers"
        class="inline-flex items-center gap-1 text-sm text-text-muted hover:text-primary transition-colors mb-4"
      >
        <span class="material-symbols-outlined text-lg">arrow_back</span>
        Back to Providers
      </a>
      <div class="flex min-w-0 items-center gap-3 sm:gap-4">
        <div
          class="flex size-12 shrink-0 items-center justify-center rounded-lg"
          style={`background-color: ${providerInfo.color}15`}
        >
          {#if headerImgError || !headerIconPath}
            <span class="text-sm font-bold" style={`color: ${providerInfo.color}`}>
              {providerInfo.textIcon || providerInfo.id.slice(0, 2).toUpperCase()}
            </span>
          {:else}
            <img
              src={headerIconPath}
              alt={providerInfo.name}
              width={48}
              height={48}
              class="max-h-12 max-w-12 rounded-lg object-contain"
              sizes="48px"
              onerror={() => {
                markProviderIconMissing(providerInfo.id);
                headerImgError = true;
              }}
              loading="lazy"
              decoding="async"
            />
          {/if}
        </div>
        <div class="min-w-0">
          <div class="flex items-center gap-3 flex-wrap">
            <h1 class="truncate text-2xl font-semibold tracking-tight sm:text-3xl">{providerInfo.name}</h1>
            {#if providerInfo.notice?.apiKeyUrl || providerInfo.notice?.signupUrl || providerInfo.website}
              <a
                href={providerInfo.notice?.apiKeyUrl || providerInfo.notice?.signupUrl || providerInfo.website}
                target="_blank"
                rel="noopener noreferrer"
                class="text-xs text-primary hover:underline inline-flex items-center gap-1"
              >
                <span class="material-symbols-outlined text-sm">open_in_new</span>
                {providerInfo.notice?.apiKeyUrl ? "Get API Key" : "Sign up / Learn more"}
              </a>
            {/if}
          </div>
          <p class="text-text-muted">
            {connections.length} connection{connections.length === 1 ? "" : "s"}
          </p>
        </div>
      </div>
    </div>

    {#if providerInfo.deprecated}
      <div class="flex items-center gap-2 px-3 py-2 rounded-lg bg-yellow-500/10 border border-yellow-500/30">
        <span class="material-symbols-outlined text-[16px] text-yellow-500 mt-0.5 shrink-0">warning</span>
        <p class="text-xs text-red-600 dark:text-yellow-400 leading-relaxed">{providerInfo.deprecationNotice}</p>
      </div>
    {/if}

    {#if providerInfo.notice?.text && !providerInfo.deprecated}
      <div class="flex flex-col gap-2 rounded-lg border border-blue-500/30 bg-blue-500/10 px-3 py-2 sm:flex-row sm:items-center">
        <span class="material-symbols-outlined text-[16px] text-blue-500 shrink-0">info</span>
        <p class="min-w-0 flex-1 text-xs leading-relaxed text-blue-600 dark:text-blue-400">{providerInfo.notice.text}</p>
        {#if providerInfo.notice.apiKeyUrl}
          <a
            href={providerInfo.notice.apiKeyUrl}
            target="_blank"
            rel="noopener noreferrer"
            class="inline-flex justify-center rounded bg-blue-600 px-2 py-1 text-xs font-medium text-white transition-colors hover:bg-blue-700 sm:py-0.5"
          >
            Get API Key →
          </a>
        {/if}
      </div>
    {/if}

    {#if isCompatible && providerNode}
      <Card>
        <div class="mb-4 flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
          <div class="min-w-0">
            <h2 class="text-lg font-semibold">{isAnthropicCompatible ? "Anthropic Compatible Details" : "OpenAI Compatible Details"}</h2>
            <p class="break-all text-sm text-text-muted">
              {isAnthropicCompatible ? "Messages API" : (providerNode.apiType === "responses" ? "Responses API" : "Chat Completions")} · {(providerNode.baseUrl || "").replace(/\/$/, "")}/{isAnthropicCompatible ? "messages" : (providerNode.apiType === "responses" ? "responses" : "chat/completions")}
            </p>
          </div>
          <div class="grid grid-cols-1 gap-2 sm:flex sm:items-center">
            <Button
              size="sm"
              icon="add"
              onclick={() => {
                addConnectionError = "";
                showAddApiKeyModal = true;
              }}
              class="w-full sm:w-auto"
            >
              Add API Key
            </Button>
            <Button
              size="sm"
              variant="secondary"
              icon="edit"
              onclick={() => (showEditNodeModal = true)}
              class="w-full sm:w-auto"
            >
              Edit
            </Button>
            <Button
              size="sm"
              variant="secondary"
              icon="delete"
              onclick={async () => {
                confirmState = {
                  title: "Delete Compatible Node",
                  message: `Delete this ${isAnthropicCompatible ? "Anthropic" : "OpenAI"} Compatible node?`,
                  onConfirm: async () => {
                    confirmState = null;
                    try {
                      const res = await fetch(`/api/provider-nodes/${providerId}`, { method: "DELETE" });
                      if (res.ok) {
                        goto("/dashboard/providers");
                      }
                    } catch (error) {
                      console.log("Error deleting provider node:", error);
                    }
                  },
                };
              }}
              class="w-full sm:w-auto"
            >
              Delete
            </Button>
          </div>
        </div>
      </Card>
    {/if}

    <!-- Connections -->
    {#if isFreeNoAuth}
      <NoAuthProxyCard {providerId} />
    {:else}
      <Card>
        <div class="mb-4 flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
          <h2 class="text-lg font-semibold">Connections</h2>
          <div class="flex flex-col gap-2 sm:flex-row sm:items-center sm:gap-2">
            {#if connections.length > 0 && proxyPools.length > 0}
              <Button
                size="sm"
                variant="secondary"
                icon="lan"
                onclick={() => (showBulkProxyModal = true)}
              >
                Apply Proxy
              </Button>
            {/if}
            {#if connections.length > 0}
              {#if selectedConnectionIds.length > 0}
                <Button
                  size="sm"
                  variant="secondary"
                  icon="delete"
                  onclick={handleBulkDelete}
                  style="color: var(--color-danger)"
                >
                  Delete Selected ({selectedConnectionIds.length})
                </Button>
              {/if}
              <Button
                size="sm"
                variant="secondary"
                icon="sync"
                onclick={handleRunOneByOneTest}
                disabled={oneByOneRunning}
              >
                {oneByOneRunning ? "Testing One-by-One..." : "Test One-by-One"}
              </Button>
              {#if oneByOneRunning}
                <Button
                  size="sm"
                  variant="ghost"
                  icon="stop"
                  onclick={handleStopOneByOneTest}
                  disabled={oneByOneStopping}
                >
                  {oneByOneStopping ? "Stopping..." : "Stop"}
                </Button>
              {/if}
            {/if}
            <!-- Round Robin toggle -->
            <div class="flex h-9 flex-wrap items-center gap-2">
              <span class="text-[11px] text-text-muted font-medium">Round Robin</span>
              <Toggle
                checked={providerStrategy === "round-robin"}
                onChange={handleRoundRobinToggle}
              />
              {#if providerStrategy === "round-robin"}
                <div class="flex items-center gap-1.5">
                  <span class="text-[11px] text-text-muted">Sticky:</span>
                  <input
                    type="number"
                    min={1}
                    value={providerStickyLimit}
                    oninput={(e) => handleStickyLimitChange(e.currentTarget.value)}
                    placeholder="1"
                    class="h-8 w-14 rounded-full px-3 text-xs text-text-main lg-inset focus:outline-none focus:border-brand-500/40"
                  />
                </div>
              {/if}
            </div>
          </div>
        </div>

        {#if connections.length === 0}
          <div class="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
            <div class="flex items-center gap-3">
              <div class="inline-flex items-center justify-center w-9 h-9 rounded-full bg-primary/10 text-primary shrink-0">
                <span class="material-symbols-outlined text-[18px]">{isOAuth ? "lock" : "key"}</span>
              </div>
              <div class="min-w-0">
                <p class="text-sm text-text-muted">No connections yet</p>
                {#if hasDualAuthModes}
                  <p class="text-xs text-text-muted">
                    Choose {oauthConnectionLabel} or {apiKeyConnectionLabel}.
                  </p>
                {/if}
              </div>
            </div>
            <div class="flex gap-2">
              {#if hasDualAuthModes}
                <Button size="sm" icon="lock" variant="secondary" onclick={triggerOAuthConnection}>
                  {oauthConnectionLabel}
                </Button>
                <Button size="sm" icon="key" onclick={triggerApiKeyConnection}>
                  {apiKeyConnectionLabel}
                </Button>
              {:else}
                {#if !isCompatible && WEB_LOGIN_PROVIDERS.has(providerId)}
                  <WebLoginButton {providerId} onConnected={fetchConnections} />
                {/if}
                {#if !isCompatible && MCODE_LEASE_PROVIDERS.has(providerId)}
                  <MinimaxLeaseButton {providerId} onConnected={fetchConnections} />
                {/if}
                {#if !isCompatible && providerId === "iflow"}
                  <Button size="sm" icon="cookie" variant="secondary" onclick={() => (showIFlowCookieModal = true)}>
                    Cookie
                  </Button>
                {/if}
                {#if providerId === "codex"}
                  <Button size="sm" icon="playlist_add" variant="secondary" onclick={() => (showBulkImportCodex = true)}>
                    {translate("Bulk Add")}
                  </Button>
                {/if}
                {#if providerId === "grok-cli"}
                  <Button size="sm" icon="playlist_add" variant="secondary" onclick={() => (showBulkImportGrokCli = true)}>
                    {translate("Bulk Add")}
                  </Button>
                {/if}
                <Button
                  size="sm"
                  icon="add"
                  onclick={triggerAddConnection}
                >
                  {isCompatible ? "Add API Key" : (providerId === "iflow" ? "OAuth" : "Add Connection")}
                </Button>
              {/if}
            </div>
          </div>
        {:else}
          {#if oneByOneSummary}
            <div class="mb-4 rounded-lg border border-black/10 bg-black/[0.02] px-3 py-2 text-xs text-text-muted dark:border-white/10 dark:bg-white/[0.03]">
              <div class="flex flex-wrap items-center gap-3">
                <span>Total: {oneByOneSummary.total}</span>
                <span>Completed: {oneByOneSummary.completed}</span>
                <span>Passed: {oneByOneSummary.passed}</span>
                <span>Failed: {oneByOneSummary.failed}</span>
                {#if oneByOneSummary.stopped}
                  <span class="text-amber-600 dark:text-amber-400">Stopped</span>
                {/if}
                {#if oneByOneRunning && oneByOneCurrentConnectionId}
                  <span>Running: {connections.find((conn) => conn.id === oneByOneCurrentConnectionId)?.name || oneByOneCurrentConnectionId}</span>
                {/if}
              </div>
            </div>
          {/if}
          {#if connections.length > 0}
            <div class="mb-3 flex items-center gap-2 border-b border-black/[0.03] pb-2 dark:border-white/[0.03]">
              <label class="flex cursor-pointer items-center gap-1.5 text-xs text-text-muted hover:text-primary">
                <input
                  type="checkbox"
                  checked={allSelected}
                  onchange={toggleSelectAllConnections}
                  class="h-3.5 w-3.5 rounded border-gray-300 text-primary focus:ring-primary"
                />
                Select All
              </label>
            </div>
          {/if}
          <div class="flex min-w-0 flex-col divide-y divide-black/[0.03] dark:divide-white/[0.03] max-h-[500px] overflow-y-auto pr-1">
            {#each connections as conn, index (conn.id)}
              <div class="flex min-w-0 items-stretch">
                <div class="flex shrink-0 items-start pl-1 pt-3 sm:items-center sm:pl-2 sm:pt-0">
                  <input
                    type="checkbox"
                    checked={isSelected(conn.id)}
                    onchange={() => toggleSelectConnection(conn.id)}
                    class="h-4 w-4 rounded border-gray-300 text-primary focus:ring-primary"
                  />
                </div>
                <div class="flex-1 min-w-0">
                  <ConnectionRow
                    connection={conn}
                    {proxyPools}
                    {isOAuth}
                    isFirst={index === 0}
                    isLast={index === connections.length - 1}
                    onMoveUp={() => handleSwapPriority(index, index - 1)}
                    onMoveDown={() => handleSwapPriority(index, index + 1)}
                    onToggleActive={(isActive) => handleUpdateConnectionStatus(conn.id, isActive)}
                    autoPing={AUTO_PING_SETTINGS_KEYS[providerId] && conn.authType === "oauth" ? {
                      isActive: autoPing.connections[conn.id] === true || autoPing.schedules?.[conn.id]?.enabled === true,
                      reactiveOn: autoPing.connections[conn.id] === true,
                      provider: providerId,
                      scheduleOn: autoPing.schedules?.[conn.id]?.enabled === true,
                      scheduleSummary: getScheduleSlotLabels(autoPing.schedules?.[conn.id]).join(" / "),
                      onConfigure: () => (scheduleConnection = conn),
                    } : null}
                    onUpdateProxy={async (proxyPoolId) => {
                      try {
                        const res = await fetch(`/api/providers/${conn.id}`, {
                          method: "PUT",
                          headers: { "Content-Type": "application/json" },
                          body: JSON.stringify({ proxyPoolId: proxyPoolId || null }),
                        });
                        if (res.ok) {
                          connections = connections.map((c) =>
                            c.id === conn.id
                              ? { ...c, providerSpecificData: { ...c.providerSpecificData, proxyPoolId: proxyPoolId || null } }
                              : c
                          );
                        }
                      } catch (error) {
                        console.log("Error updating proxy:", error);
                      }
                    }}
                    onEdit={() => {
                      selectedConnection = conn;
                      showEditModal = true;
                    }}
                    onDelete={() => handleDelete(conn.id)}
                    oneByOneStatus={oneByOneResults[conn.id] || null}
                  />
                </div>
              </div>
            {/each}
          </div>
          {#if !isCompatible}
            <div class="mt-4 grid grid-cols-1 gap-2 sm:flex">
              {#if WEB_LOGIN_PROVIDERS.has(providerId)}
                <WebLoginButton {providerId} onConnected={fetchConnections} />
              {/if}
              {#if MCODE_LEASE_PROVIDERS.has(providerId)}
                <MinimaxLeaseButton {providerId} onConnected={fetchConnections} />
              {/if}
              {#if providerId === "iflow"}
                <Button
                  size="sm"
                  icon="cookie"
                  variant="secondary"
                  onclick={() => (showIFlowCookieModal = true)}
                  title="Add connection using browser cookie"
                  class="w-full sm:w-auto"
                >
                  Cookie
                </Button>
              {/if}
              {#if providerId === "codex"}
                <Button
                  size="sm"
                  icon="playlist_add"
                  variant="secondary"
                  onclick={() => (showBulkImportCodex = true)}
                  title={translate("Bulk import codex accounts from JSON")}
                  class="w-full sm:w-auto"
                >
                  {translate("Bulk Add")}
                </Button>
              {/if}
              {#if providerId === "grok-cli"}
                <Button
                  size="sm"
                  icon="playlist_add"
                  variant="secondary"
                  onclick={() => (showBulkImportGrokCli = true)}
                  title={translate("Bulk import Grok CLI accounts from JSON")}
                  class="w-full sm:w-auto"
                >
                  {translate("Bulk Add")}
                </Button>
              {/if}
              {#if hasDualAuthModes}
                <Button
                  size="sm"
                  icon="lock"
                  variant="secondary"
                  onclick={triggerOAuthConnection}
                  class="w-full sm:w-auto"
                >
                  {oauthConnectionLabel}
                </Button>
                <Button
                  size="sm"
                  icon="key"
                  onclick={triggerApiKeyConnection}
                  class="w-full sm:w-auto"
                >
                  {apiKeyConnectionLabel}
                </Button>
              {:else}
                <Button
                  size="sm"
                  icon="add"
                  onclick={triggerAddConnection}
                  class="w-full sm:w-auto"
                >
                  Add
                </Button>
              {/if}
            </div>
          {/if}
        {/if}
      </Card>
    {/if}

    <!-- Per-provider user overrides (custom headers / connect timeout) -->
    <CustomConfigCard {providerId} />

    <!-- Models -->
    <Card>
      <div class="mb-4 flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <div class="flex items-center gap-3">
          <h2 class="flex h-9 items-center text-lg font-semibold">
            Available Models
          </h2>
          {#if providerThinkingLevels}
            <div class="relative">
              <select
                value={thinkingMode}
                onchange={(e) => handleThinkingModeChange(e.currentTarget.value)}
                title="Appends (level) suffix to copied model names"
                class="h-9 cursor-pointer appearance-none rounded-[14px] lg-inset pl-3 pr-8 text-sm text-text-main focus:outline-none"
              >
                {#each providerThinkingLevels as opt (opt)}
                  <option value={opt}>{`Thinking: ${opt.charAt(0).toUpperCase() + opt.slice(1)}`}</option>
                {/each}
              </select>
              <span
                aria-hidden="true"
                class="material-symbols-outlined pointer-events-none absolute right-2.5 top-1/2 -translate-y-1/2 text-[18px] text-text-muted"
              >
                expand_more
              </span>
            </div>
          {/if}
        </div>
        {#if !isCompatible}
          <div class="flex gap-2">
            {#if disabledModelIds.length > 0}
              <Button size="sm" variant="secondary" icon="restart_alt" onclick={handleEnableAll}>
                Active All
              </Button>
            {/if}
            {#if activeModelIds.length > 0}
              <Button size="sm" variant="secondary" icon="block" onclick={() => handleDisableAll(activeModelIds)}>
                Disable All
              </Button>
            {/if}
          </div>
        {/if}
      </div>
      {#if !!modelsTestError}
        <div class="mb-3">
          <p class="text-xs text-red-500 break-words">{modelsTestError}</p>
          {#if chinaRegionErrorUrl}
            <div class="mt-1.5">
              <a
                href={chinaRegionErrorUrl}
                target="_blank"
                rel="noreferrer"
                class="inline-flex items-center gap-1 rounded-md bg-amber-500/10 px-2 py-0.5 text-xs font-medium text-amber-600 hover:bg-amber-500/20 dark:text-amber-400 transition-colors"
              >
                <span>Allow China-hosted models</span>
                <span class="material-symbols-outlined text-[13px]">open_in_new</span>
              </a>
            </div>
          {/if}
        </div>
      {/if}
      {#if providerId === "zed" && !!liveModelsError}
        <p class="text-xs text-red-500 mb-3 break-words">{liveModelsError}</p>
      {/if}
      {#if isCompatible}
        <CompatibleModelsSection
          {providerStorageAlias}
          {providerDisplayAlias}
          {modelAliases}
          {customModels}
          copied={clip.copied}
          onCopy={clip.copy}
          onSetAlias={handleSetAlias}
          onDeleteAlias={handleDeleteAlias}
          onAddCustomModel={(modelId) => handleAddCustomModel(modelId, "llm", providerStorageAlias)}
          onDeleteCustomModel={(modelId) => handleDeleteCustomModel(modelId, "llm", providerStorageAlias)}
          {connections}
          isAnthropic={isAnthropicCompatible}
        />
      {:else}
        <div class="flex flex-wrap gap-3">
          <!-- Custom models first -->
          {#each customModelRows as model (`${model.source}-${model.fullModel}`)}
            <ModelRow
              model={{ id: model.id, name: model.name }}
              fullModel={`${providerDisplayAlias}/${model.id}`}
              alias={model.alias}
              copied={clip.copied}
              onCopy={clip.copy}
              onSetAlias={() => {}}
              onDeleteAlias={() => {
                if (model.source === "custom") {
                  handleDeleteCustomModel(model.id, "llm", providerStorageAlias);
                } else {
                  handleDeleteAlias(model.alias);
                }
              }}
              testStatus={modelTestResults[model.id]}
              onTest={connections.length > 0 || isFreeNoAuth ? () => handleTestModel(model.id) : undefined}
              isTesting={testingModelIds.has(model.id)}
              isCustom
              isFree={false}
              caps={getCaps(`${providerId}/${model.id}`)}
              thinkingSuffix={resolveThinkingSuffix(model.id)}
            />
          {/each}

          {#each displayModels as model (model.id)}
            {@const fullModel = `${providerStorageAlias}/${model.id}`}
            {@const oldFormatModel = `${providerId}/${model.id}`}
            {@const existingAlias = Object.entries(modelAliases).find(
              ([, m]) => m === fullModel || m === oldFormatModel
            )?.[0]}
            <ModelRow
              {model}
              fullModel={`${providerDisplayAlias}/${model.id}`}
              alias={existingAlias}
              copied={clip.copied}
              onCopy={clip.copy}
              onSetAlias={(alias) => handleSetAlias(model.id, alias, providerStorageAlias)}
              onDeleteAlias={() => handleDeleteAlias(existingAlias)}
              testStatus={modelTestResults[model.id]}
              onTest={connections.length > 0 || isFreeNoAuth ? () => handleTestModel(model.id) : undefined}
              isTesting={testingModelIds.has(model.id)}
              isFree={model.isFree}
              onDisable={() => handleDisableModel(model.id)}
              caps={getCaps(`${providerId}/${model.id}`)}
              thinkingSuffix={resolveThinkingSuffix(model.id)}
            />
          {/each}

          <!-- Add model button — inline, same style as model chips -->
          <button
            onclick={() => (showAddCustomModel = true)}
            class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-primary/40 px-3 py-2 text-xs text-primary transition-colors hover:border-primary hover:bg-primary/5 sm:w-auto"
          >
            <span class="material-symbols-outlined text-sm">add</span>
            Add Model
          </button>

          <!-- Import Qoder models button — only show for qoder/qoder-cn provider -->
          {#if (providerId === "qoder" || providerId === "qoder-cn") && connections.some((conn) => conn.isActive !== false)}
            <button
              onclick={handleImportQoderModels}
              disabled={importingQoderModels}
              class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-blue-500/40 px-3 py-2 text-xs text-blue-600 dark:text-blue-400 transition-colors hover:border-blue-500 hover:bg-blue-500/5 sm:w-auto disabled:opacity-50 disabled:cursor-not-allowed"
            >
              <span class="material-symbols-outlined text-sm" style={importingQoderModels ? "animation: spin 1s linear infinite" : undefined}>
                {importingQoderModels ? "progress_activity" : "download"}
              </span>
              {importingQoderModels ? translate("Fetching...") : translate("Fetch Qoder Models")}
            </button>
          {/if}

          <!-- Import Cline /models catalog button — only show for cline and clinepass providers -->
          {#if (providerId === "cline" || providerId === "clinepass") && connections.some((conn) => conn.isActive !== false)}
            <button
              onclick={handleImportClineModels}
              disabled={importingClineModels}
              class="flex w-full items-center justify-center gap-1.5 rounded-lg border border-dashed border-blue-500/40 px-3 py-2 text-xs text-blue-600 dark:text-blue-400 transition-colors hover:border-blue-500 hover:bg-blue-500/5 sm:w-auto disabled:opacity-50 disabled:cursor-not-allowed"
            >
              <span class="material-symbols-outlined text-sm" style={importingClineModels ? "animation: spin 1s linear infinite" : undefined}>
                {importingClineModels ? "progress_activity" : "download"}
              </span>
              {importingClineModels ? translate("Fetching...") : translate("Import from /models")}
            </button>
          {/if}

          <!-- Suggested models from provider API — show only models not yet added -->
          {#if notAddedSuggestedModels.length > 0}
            <div class="w-full mt-2">
              <p class="text-xs text-text-muted mb-2">Suggested free models (≥200k context):</p>
              <div class="flex flex-wrap gap-2">
                {#each notAddedSuggestedModels as m (m.id)}
                  <button
                    onclick={async () => {
                      await handleAddCustomModel(m.id, "llm", providerStorageAlias);
                    }}
                    class="flex items-center gap-1 px-2.5 py-1.5 rounded-lg border border-black/10 dark:border-white/10 text-xs text-text-muted hover:text-primary hover:border-primary/40 hover:bg-primary/5 transition-colors"
                    title={`${m.name} · ${(m.contextLength / 1000).toFixed(0)}k ctx`}
                  >
                    <span class="material-symbols-outlined text-[13px]">add</span>
                    {m.id.split("/").pop()}
                  </button>
                {/each}
              </div>
            </div>
          {/if}

          <!-- Disabled models — restorable -->
          {#if disabledDisplayModels.length > 0}
            <div class="w-full mt-2">
              <p class="text-xs text-text-muted mb-2">Disabled models ({disabledDisplayModels.length}):</p>
              <div class="flex flex-wrap gap-2">
                {#each disabledDisplayModels as m (m.id)}
                  <button
                    onclick={() => handleEnableModel(m.id)}
                    class="flex items-center gap-1 px-2.5 py-1.5 rounded-lg border border-dashed border-black/10 dark:border-white/10 text-xs text-text-muted hover:text-primary hover:border-primary/40 hover:bg-primary/5 transition-colors"
                    title="Restore model"
                  >
                    <span class="material-symbols-outlined text-[13px]">add</span>
                    {m.id}
                  </button>
                {/each}
              </div>
            </div>
          {/if}
        </div>
      {/if}
    </Card>

    <Modal
      isOpen={showBulkProxyModal}
      onClose={closeBulkProxyModal}
      title={`Apply Proxy (${connections.length} connections)`}
    >
      <div class="flex flex-col gap-3">
        <div class="flex flex-col">
          <button
            onclick={handleApplyOneToOne}
            disabled={bulkUpdatingProxy || activePools.length === 0}
            class="flex items-center gap-2 rounded-lg px-3 py-2 text-left transition-colors hover:bg-black/[0.04] dark:hover:bg-white/[0.04] disabled:cursor-not-allowed disabled:opacity-50"
          >
            <span class="material-symbols-outlined text-text-muted text-[18px]">sync_alt</span>
            <span class="text-sm text-text-main">One-to-one (rotate)</span>
          </button>
          <button
            onclick={() => handleApplySinglePool(null)}
            disabled={bulkUpdatingProxy}
            class="flex items-center gap-2 rounded-lg px-3 py-2 text-left transition-colors hover:bg-black/[0.04] dark:hover:bg-white/[0.04] disabled:cursor-not-allowed disabled:opacity-50"
          >
            <span class="material-symbols-outlined text-text-muted text-[18px]">link_off</span>
            <span class="text-sm text-text-main">None (unbind all)</span>
          </button>
          {#each proxyPools as pool (pool.id)}
            <button
              onclick={() => handleApplySinglePool(pool.id)}
              disabled={bulkUpdatingProxy || pool.isActive !== true}
              class="flex items-center gap-2 rounded-lg px-3 py-2 text-left transition-colors hover:bg-black/[0.04] dark:hover:bg-white/[0.04] disabled:cursor-not-allowed disabled:opacity-50"
            >
              <span class="material-symbols-outlined text-text-muted text-[18px]">lan</span>
              <span class="truncate text-sm text-text-main">{pool.name}</span>
              {#if pool.isActive !== true}
                <span class="text-[10px] text-text-muted">(inactive)</span>
              {/if}
            </button>
          {/each}
        </div>

        {#if bulkUpdatingProxy}
          <p class="text-xs text-text-muted">Applying...</p>
        {/if}

        <Button onclick={closeBulkProxyModal} variant="ghost" fullWidth disabled={bulkUpdatingProxy}>
          Cancel
        </Button>
      </div>
    </Modal>

    <!-- Modals -->
    {#if providerId === "kiro"}
      <KiroOAuthWrapper
        isOpen={showOAuthModal}
        {providerInfo}
        onSuccess={handleOAuthSuccess}
        onClose={() => (showOAuthModal = false)}
      />
    {:else if providerId === "cursor"}
      <CursorAuthModal
        isOpen={showOAuthModal}
        onSuccess={handleOAuthSuccess}
        onClose={() => (showOAuthModal = false)}
      />
    {:else if providerId === "zed"}
      <ZedAuthModal
        isOpen={showOAuthModal}
        {providerInfo}
        onSuccess={handleOAuthSuccess}
        onClose={() => (showOAuthModal = false)}
      />
    {:else if providerId === "gitlab"}
      <GitLabAuthModal
        isOpen={showOAuthModal}
        {providerInfo}
        onSuccess={handleOAuthSuccess}
        onClose={() => (showOAuthModal = false)}
      />
    {:else}
      <OAuthModal
        isOpen={showOAuthModal}
        provider={providerId}
        {providerInfo}
        {reconnectConnectionId}
        onSuccess={handleOAuthSuccess}
        onClose={closeOAuthModal}
      />
    {/if}

    <!-- Xiaomi Desktop: auto-import local credentials modal -->
    <XiaomiMimoAuthModal
      isOpen={showXiaomiMimoModal}
      onSuccess={handleOAuthSuccess}
      onClose={() => (showXiaomiMimoModal = false)}
    />
    {#if providerId === "iflow"}
      <IFlowCookieModal
        isOpen={showIFlowCookieModal}
        onSuccess={handleIFlowCookieSuccess}
        onClose={() => (showIFlowCookieModal = false)}
      />
    {/if}
    <AddApiKeyModal
      isOpen={showAddApiKeyModal}
      provider={providerId}
      providerName={providerInfo.name}
      {isCompatible}
      isAnthropic={isAnthropicCompatible}
      authType={providerInfo?.authType}
      authHint={providerInfo?.authHint}
      website={providerInfo?.website}
      {proxyPools}
      error={addConnectionError}
      existingNames={connections.map((c) => c.name).filter(Boolean)}
      onSave={handleSaveApiKey}
      onBulkDone={fetchConnections}
      onClose={() => {
        addConnectionError = "";
        showAddApiKeyModal = false;
      }}
    />
    <EditConnectionModal
      isOpen={showEditModal}
      connection={selectedConnection}
      {proxyPools}
      onSave={handleUpdateConnection}
      onReconnect={supportsReconnect ? handleReconnect : undefined}
      onClose={() => (showEditModal = false)}
    />
    {#if isCompatible}
      <EditCompatibleNodeModal
        isOpen={showEditNodeModal}
        node={providerNode}
        onSave={handleUpdateNode}
        onClose={() => (showEditNodeModal = false)}
        isAnthropic={isAnthropicCompatible}
      />
    {/if}
    {#if !isCompatible}
      <AddCustomModelModal
        isOpen={showAddCustomModel}
        providerAlias={providerStorageAlias}
        {providerDisplayAlias}
        onSave={async (modelId, type, caps, transport) => {
          await handleAddCustomModel(modelId, type, providerStorageAlias, caps, transport);
          showAddCustomModel = false;
        }}
        onClose={() => (showAddCustomModel = false)}
      />
    {/if}

    {#if providerId === "codex"}
      <BulkImportCodexModal
        isOpen={showBulkImportCodex}
        onClose={() => (showBulkImportCodex = false)}
        onSuccess={fetchConnections}
      />
    {/if}

    {#if providerId === "grok-cli"}
      <BulkImportGrokCliModal
        isOpen={showBulkImportGrokCli}
        onClose={() => (showBulkImportGrokCli = false)}
        onSuccess={fetchConnections}
      />
    {/if}

    {#if scheduleConnection}
      <AutoPingScheduleModal
        isOpen={!!scheduleConnection}
        onClose={() => (scheduleConnection = null)}
        connection={scheduleConnection}
        reactive={autoPing.connections[scheduleConnection.id] === true}
        schedule={autoPing.schedules?.[scheduleConnection.id] || null}
        onSave={(result) => handleSaveAutoPing(scheduleConnection.id, result)}
      />
    {/if}

    <!-- AG Risk Confirmation Modal -->
    <ConfirmModal
      isOpen={showAgRiskModal}
      onClose={() => (showAgRiskModal = false)}
      onConfirm={handleAgRiskConfirm}
      title="Risk Notice"
      message={providerInfo?.deprecationNotice}
      confirmText="I Understand, Continue"
      cancelText="Cancel"
      variant="danger"
    />

    <!-- Confirm Modal -->
    <ConfirmModal
      isOpen={!!confirmState}
      onClose={() => (confirmState = null)}
      onConfirm={confirmState?.onConfirm}
      title={confirmState?.title || "Confirm"}
      message={confirmState?.message}
      variant="danger"
    />
  </div>
{/if}
