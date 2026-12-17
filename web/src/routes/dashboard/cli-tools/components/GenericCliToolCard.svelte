<script>
  import { untrack } from "svelte";
  import { Card, Button, ModelSelectModal, ManualConfigModal } from "$lib/shared/components";
  import BaseUrlSelect from "./BaseUrlSelect.svelte";
  import { rememberEndpoint } from "./cliEndpointPresets";
  import ApiKeySelect from "./ApiKeySelect.svelte";
  import { matchKnownEndpoint } from "./cliEndpointMatch";
  import { buildModelGroups, collectModelValues, LIVE_CATALOG_PROVIDERS } from "$lib/shared/utils/selectableModels";
  import {
    PI_CONTEXT_WINDOWS,
    PI_MAX_TOKENS,
    PI_THINKING_LEVELS,
    PI_DEFAULT_THINKING_LEVELS,
    PI_DEFAULT_CAPS,
    PI_CAP_LIMITS,
    formatTokens,
    sanitizeCap,
    capOptions,
    piModelCaps,
    capsFromModelInfo,
    buildPiModelEntry,
    readPiModels,
    piInputHasImage,
  } from "$lib/shared/utils/piModels";

  let {
    tool,
    isExpanded,
    onToggle,
    baseUrl,
    apiKeys,
    activeProviders = [],
    cloudEnabled,
    initialStatus = undefined,
    tunnelEnabled,
    tunnelPublicUrl,
    tailscaleEnabled,
    tailscaleUrl,
  } = $props();

  let status = $state(untrack(() => initialStatus || null));
  let checking = $state(false);
  let applying = $state(false);
  let restoring = $state(false);
  let message = $state(null);
  let showInstallGuide = $state(false);
  let selectedApiKey = $state(untrack(() => apiKeys?.[0]?.key || ""));
  let selectedModel = $state(
    untrack(() => {
      const cfg = initialStatus?.config;
      return cfg?.model || cfg?.openai?.model || cfg?.providers?.["9router"]?.models?.[0]?.id || "";
    })
  );
  const initialPi = untrack(() => readPiModels(initialStatus?.config));
  let selectedModels = $state(initialPi?.ids || []);
  let modelCaps = $state(initialPi?.caps || {});
  let modelInfo = $state({});
  let addingAll = $state(false);
  let modalOpen = $state(false);
  let showManualConfigModal = $state(false);
  let customBaseUrl = $state("");

  const endpointUrl = $derived(`/api/cli-tools/${tool.id}-settings`);

  $effect(() => {
    const expanded = isExpanded;
    const init = initialStatus;
    const url = endpointUrl;
    const id = tool.id;
    let active = true;
    if (expanded && !init) {
      fetch(url)
        .then((res) => res.json())
        .then((data) => {
          if (active) {
            status = data;
            const cfg = data?.config;
            if (id === "pi") {
              const pi = readPiModels(cfg);
              if (pi) {
                selectedModels = pi.ids;
                modelCaps = pi.caps;
              }
            } else {
              const mod = cfg?.model || cfg?.openai?.model || cfg?.providers?.["9router"]?.models?.[0]?.id;
              if (mod) selectedModel = untrack(() => selectedModel) || mod;
            }
          }
        })
        .catch((error) => {
          if (active) status = { installed: false, error: error.message };
        });
    }
    return () => {
      active = false;
    };
  });

  // Model capability metadata from the picker's own endpoint, keyed by the routed
  // model value this card stores. Adding a model then starts from the catalog's
  // vision / reasoning / context values instead of hardcoded defaults.
  $effect(() => {
    const id = tool.id;
    const expanded = isExpanded;
    if (id !== "pi" || !expanded) return;
    let active = true;
    fetch("/api/models", { cache: "no-store" })
      .then((res) => (res.ok ? res.json() : null))
      .then((data) => {
        if (!active) return;
        const info = {};
        for (const model of data?.models || []) {
          const key = model.routedModel || model.fullModel;
          if (key) info[key] = { ...(model.caps || {}), thinking_levels: model.thinking_levels };
        }
        modelInfo = info;
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  });

  const checkStatus = async () => {
    checking = true;
    try {
      const res = await fetch(endpointUrl);
      const data = await res.json();
      status = data;
      const cfg = data?.config;
      if (tool.id === "pi") {
        const pi = readPiModels(cfg);
        if (pi) {
          selectedModels = pi.ids;
          modelCaps = pi.caps;
        }
      } else {
        const mod = cfg?.model || cfg?.openai?.model || cfg?.providers?.["9router"]?.models?.[0]?.id;
        if (mod && !selectedModel) selectedModel = mod;
      }
    } catch (error) {
      status = { installed: false, error: error.message };
    } finally {
      checking = false;
    }
  };

  const getEffectiveBaseUrl = () => {
    const url = customBaseUrl || `${baseUrl}/v1`;
    return url.endsWith("/v1") ? url : `${url}/v1`;
  };

  const currentBaseUrl = $derived.by(() => {
    if (!status?.config) return "";
    const cfg = status.config;
    if (typeof cfg.baseUrl === "string") return cfg.baseUrl;
    if (typeof cfg.openai?.base_url === "string") return cfg.openai.base_url;
    if (typeof cfg.providers?.["9router"]?.base_url === "string") return cfg.providers["9router"].base_url;
    if (typeof cfg.providers?.["9router"]?.baseUrl === "string") return cfg.providers["9router"].baseUrl;
    return "";
  });

  const configStatus = $derived.by(() => {
    if (!status?.installed) return null;
    if (!status.has9Router) return "not_configured";
    if (currentBaseUrl && matchKnownEndpoint(currentBaseUrl, { tunnelPublicUrl, tailscaleUrl })) {
      return "configured";
    }
    return "configured";
  });

  const handleApply = async () => {
    applying = true;
    message = null;
    try {
      const keyToUse = (selectedApiKey && selectedApiKey.trim())
        ? selectedApiKey
        : (!cloudEnabled ? "sk_9router" : selectedApiKey);

      const payload = {
        baseUrl: getEffectiveBaseUrl(),
        apiKey: keyToUse,
      };

      if (tool.id === "pi") {
        payload.models = (selectedModels.length > 0 ? selectedModels : ["provider/model-id"]).map((id) =>
          buildPiModelEntry(id, modelCaps[id])
        );
      } else {
        payload.model = selectedModel;
      }

      const res = await fetch(endpointUrl, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const data = await res.json();
      if (res.ok) {
        rememberEndpoint(getEffectiveBaseUrl());
        message = { type: "success", text: data.message || "Settings applied successfully!" };
        await checkStatus();
      } else {
        message = { type: "error", text: data.error?.message || "Failed to apply settings." };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      applying = false;
    }
  };

  const handleRestore = async () => {
    restoring = true;
    message = null;
    try {
      const res = await fetch(endpointUrl, { method: "DELETE" });
      const data = await res.json();
      if (res.ok) {
        message = { type: "success", text: data.message || "Settings removed successfully." };
        await checkStatus();
      } else {
        message = { type: "error", text: data.error?.message || "Failed to reset settings." };
      }
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      restoring = false;
    }
  };

  const handleSelectModel = (model) => {
    if (tool.id === "pi") {
      if (!selectedModels.includes(model.value)) {
        selectedModels = [...selectedModels, model.value];
        // /api/models knows nothing about live-catalog-only models (commandcode,
        // cursor…), so the picker hands over the caps its rows carry.
        const info = { ...model.caps, ...modelInfo[model.value] };
        modelCaps = { ...modelCaps, [model.value]: modelCaps[model.value] || capsFromModelInfo(info) };
      }
    } else {
      selectedModel = model.value;
    }
    modalOpen = false;
  };

  // Resolve every model a user can currently route to, using the same rules as the
  // model picker (shared builder). Walking the static registry alone missed
  // anything the picker knows from other sources: no-auth free providers never own
  // a connection row (OpenCode Free), models registered through /api/models/custom
  // live outside PROVIDER_MODELS, user aliases and live per-account catalogs are
  // runtime data, and disabled models must not be re-added.
  const loadActiveModelValues = async () => {
    const readJson = async (url) => {
      try {
        const res = await fetch(url, { cache: "no-store" });
        return res.ok ? await res.json() : null;
      } catch {
        return null;
      }
    };

    const [providersData, aliasData, customData, disabledData] = await Promise.all([
      readJson("/api/providers"),
      readJson("/api/models/alias"),
      readJson("/api/models/custom"),
      readJson("/api/models/disabled"),
    ]);

    const allConnections = providersData?.connections ?? activeProviders ?? [];
    const connections = allConnections.filter((conn) => conn && conn.isActive !== false);

    // Live per-account catalogs (cursor/cline/clinepass/zed) are not in the registry.
    const liveModels = {};
    await Promise.all(
      LIVE_CATALOG_PROVIDERS.map(async (providerId) => {
        const connectionIds = connections.filter((conn) => conn.provider === providerId).map((conn) => conn.id);
        if (connectionIds.length === 0) return;
        const lists = await Promise.all(connectionIds.map((id) => readJson(`/api/providers/${id}/models`)));
        liveModels[providerId] = lists.flatMap((data) => (Array.isArray(data?.models) ? data.models : []));
      })
    );

    const groups = buildModelGroups({
      connections,
      allConnections,
      modelAliases: aliasData?.aliases || {},
      customModels: customData?.models || [],
      disabledModels: disabledData?.disabled || {},
      liveModels,
    });

    // Seeds for every model being added: the picker's own row when it carries
    // capability fields (live catalogs), otherwise the /api/models entry. Doing it
    // here keeps "Add All" and "Add Model" from disagreeing about the same model.
    const caps = {};
    for (const group of Object.values(groups)) {
      for (const model of group.models) {
        if (!model?.value) continue;
        if (!model.caps && !modelInfo[model.value]) continue;
        caps[model.value] = capsFromModelInfo({ ...model.caps, ...modelInfo[model.value] });
      }
    }

    return { values: collectModelValues(groups), caps };
  };

  const handleAddAllActiveModels = async () => {
    addingAll = true;
    message = null;
    try {
      const { values: allModels, caps } = await loadActiveModelValues();
      if (allModels.length === 0) {
        message = { type: "error", text: "No active models found to add." };
        return;
      }
      selectedModels = Array.from(new Set([...selectedModels, ...allModels]));
      const next = { ...modelCaps };
      allModels.forEach((id) => { next[id] ||= caps[id] || capsFromModelInfo(modelInfo[id]); });
      modelCaps = next;
    } catch (error) {
      message = { type: "error", text: error.message };
    } finally {
      addingAll = false;
    }
  };

  const handleRemoveModel = (modelToRemove) => {
    selectedModels = selectedModels.filter((m) => m !== modelToRemove);
    const next = { ...modelCaps };
    delete next[modelToRemove];
    modelCaps = next;
  };

  const setModelCap = (modelId, key, value) => {
    modelCaps = {
      ...modelCaps,
      [modelId]: {
        ...PI_DEFAULT_CAPS,
        ...modelCaps[modelId],
        [key]: sanitizeCap(value, PI_DEFAULT_CAPS[key], PI_CAP_LIMITS[key]),
      },
    };
  };

  const setModelInput = (modelId, mode) => {
    modelCaps = {
      ...modelCaps,
      [modelId]: { ...piModelCaps(modelCaps[modelId]), input: mode === "text+image" ? ["text", "image"] : ["text"] },
    };
  };

  const setModelReasoning = (modelId, enabled) => {
    modelCaps = { ...modelCaps, [modelId]: { ...piModelCaps(modelCaps[modelId]), reasoning: enabled } };
  };

  // Keep at least one supported level: a model with every level nulled leaves Pi no
  // thinking state it can select.
  const toggleThinkingLevel = (modelId, level) => {
    const caps = piModelCaps(modelCaps[modelId]);
    const supported = caps.thinkingLevels ?? PI_DEFAULT_THINKING_LEVELS;
    const enabled = supported.includes(level);
    const next = enabled ? supported.filter((l) => l !== level) : [...supported, level];
    if (next.length === 0) return;
    modelCaps = {
      ...modelCaps,
      [modelId]: { ...caps, thinkingLevels: PI_THINKING_LEVELS.filter((l) => next.includes(l)) },
    };
  };

  const getInstallCommand = () => {
    switch (tool.id) {
      case "pi":
        return "curl -fsSL https://pi.dev/install.sh | sh  # or: npm install -g --ignore-scripts @earendil-works/pi-coding-agent";
      case "omp":
        return "npm install -g oh-my-pi";
      case "crush":
        return "brew install charmbracelet/tap/crush  # or go install github.com/charmbracelet/crush@latest";
      case "forge":
        return "cargo install forgecode";
      case "smelt":
        return "cargo install smelt";
      case "codewhale":
        return "cargo install codewhale";
      default:
        return `npm install -g ${tool.id}`;
    }
  };

  const getManualConfigContent = () => {
    const effectiveUrl = getEffectiveBaseUrl();
    const key = selectedApiKey || "sk_9router";
    const mod = selectedModel || "provider/model-id";

    switch (tool.id) {
      case "pi": {
        const modelsList = selectedModels.length > 0 ? selectedModels : [mod];
        return [
          {
            filename: "~/.pi/agent/models.json",
            content: JSON.stringify(
              {
                providers: {
                  "9router": {
                    baseUrl: effectiveUrl,
                    apiKey: key,
                    api: "openai-completions",
                    models: modelsList.map((id) => buildPiModelEntry(id, modelCaps[id])),
                  },
                },
              },
              null,
              2
            ),
          },
        ];
      }
      case "omp":
        return [
          {
            filename: "~/.omp/agent/models.yml",
            content: `providers:\n  9router:\n    baseUrl: ${effectiveUrl}\n    apiKey: ${key}\n    api: openai-completions\n    authHeader: true\n    disableStrictTools: true\n    discovery:\n      type: proxy`,
          },
        ];
      case "crush":
        return [
          {
            filename: "~/.config/crush/crush.json",
            content: JSON.stringify(
              {
                providers: {
                  "9router": {
                    type: "openai-compat",
                    base_url: effectiveUrl,
                    api_key: key,
                    models: [{ id: mod, name: mod, context_window: 128000 }],
                  },
                },
              },
              null,
              2
            ),
          },
        ];
      case "forge":
        return [
          {
            filename: "~/.forge/config.toml",
            content: `# Forge config — managed by 9Router\n\n[openai]\napi_key = "${key}"\nbase_url = "${effectiveUrl}"\nmodel = "${mod}"`,
          },
        ];
      case "smelt":
        return [
          {
            filename: "~/.smelt/config.json",
            content: JSON.stringify({ baseUrl: effectiveUrl, apiKey: key, model: mod, _managedBy: "9router" }, null, 2),
          },
        ];
      case "codewhale":
        return [
          {
            filename: "~/.codewhale/config.toml",
            content: `# CodeWhale config — managed by 9Router\n\n[openai]\nbase_url = "${effectiveUrl}"\napi_key = "${key}"\nmodel = "${mod}"`,
          },
        ];
      default:
        return [];
    }
  };
</script>

<Card padding="xs" class="overflow-hidden">
  <!-- Header clickable -->
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="flex items-start justify-between gap-3 hover:cursor-pointer sm:items-center" onclick={onToggle}>
    <div class="flex min-w-0 items-center gap-3">
      <div class="size-8 flex items-center justify-center shrink-0">
        {#if tool.image}
          <img
            src={tool.image}
            alt={tool.name}
            width={32}
            height={32}
            class="size-8 object-contain rounded-lg"
            sizes="32px"
            onerror={(e) => { e.currentTarget.style.display = "none"; }}
            loading="lazy"
            decoding="async"
          />
        {:else if tool.icon}
          <span class="material-symbols-outlined text-[28px]" style:color={tool.color}>
            {tool.icon}
          </span>
        {:else}
          <span class="material-symbols-outlined text-[28px] text-primary">terminal</span>
        {/if}
      </div>
      <div class="min-w-0">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          <h3 class="font-medium text-sm">{tool.name}</h3>
          {#if configStatus === "configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-green-500/10 text-green-600 dark:text-green-400 rounded-full">
              Connected
            </span>
          {/if}
          {#if configStatus === "not_configured"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-yellow-500/10 text-yellow-600 dark:text-yellow-400 rounded-full">
              Not configured
            </span>
          {/if}
          {#if configStatus === "other"}
            <span class="px-1.5 py-0.5 text-[10px] font-medium bg-blue-500/10 text-blue-600 dark:text-blue-400 rounded-full">
              Other
            </span>
          {/if}
        </div>
        <p class="text-xs text-text-muted truncate">{tool.description}</p>
      </div>
    </div>
    <span class={`material-symbols-outlined text-text-muted text-[20px] transition-transform ${isExpanded ? "rotate-180" : ""}`}>
      expand_more
    </span>
  </div>

  {#if isExpanded}
    <div class="mt-4 pt-4 border-t border-border flex flex-col gap-4">
      {#if checking}
        <div class="flex items-center gap-2 text-text-muted">
          <span class="material-symbols-outlined animate-spin">progress_activity</span>
          <span>Checking {tool.name}...</span>
        </div>
      {/if}

      {#if !checking && status && !status.installed}
        <div class="flex flex-col gap-4">
          <div class="flex flex-col gap-3 p-4 bg-yellow-500/10 border border-yellow-500/30 rounded-lg">
            <div class="flex items-start gap-3">
              <span class="material-symbols-outlined text-yellow-500">warning</span>
              <div class="flex-1">
                <p class="font-medium text-yellow-600 dark:text-yellow-400">{tool.name} not detected locally</p>
                <p class="text-sm text-text-muted">Manual configuration is still available if 9router is deployed on a remote server.</p>
              </div>
            </div>
            <div class="flex items-center gap-2 pl-9">
              <Button
                variant="secondary"
                size="sm"
                onclick={() => (showManualConfigModal = true)}
                class="!bg-yellow-500/20 !border-yellow-500/40 !text-yellow-700 dark:!text-yellow-300 hover:!bg-yellow-500/30"
              >
                <span class="material-symbols-outlined text-[18px] mr-1">content_copy</span>
                Manual Config
              </Button>
              <Button variant="outline" size="sm" onclick={() => (showInstallGuide = !showInstallGuide)}>
                <span class="material-symbols-outlined text-[18px] mr-1">{showInstallGuide ? "expand_less" : "help"}</span>
                {showInstallGuide ? "Hide" : "How to Install"}
              </Button>
            </div>
          </div>
          {#if showInstallGuide}
            <div class="p-4 bg-surface border border-border rounded-lg">
              <h4 class="font-medium mb-3">Installation Guide</h4>
              <div class="space-y-3 text-sm">
                <div>
                  <p class="text-text-muted mb-1">Install command:</p>
                  <code class="block px-3 py-2 bg-black/5 dark:bg-white/5 rounded font-mono text-xs">{getInstallCommand()}</code>
                </div>
                {#if tool.docsUrl}
                  <p class="text-xs text-text-muted">
                    Docs: <a href={tool.docsUrl} target="_blank" rel="noreferrer" class="text-primary hover:underline">{tool.docsUrl}</a>
                  </p>
                {/if}
              </div>
            </div>
          {/if}
        </div>
      {/if}

      {#if !checking && status?.installed}
        <div class="flex flex-col gap-2">
          <!-- Endpoint (selector) -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">Select Endpoint</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
            <BaseUrlSelect
              value={customBaseUrl || getEffectiveBaseUrl()}
              onChange={(val) => (customBaseUrl = val)}
              requiresExternalUrl={tool.requiresExternalUrl}
              {tunnelEnabled}
              {tunnelPublicUrl}
              {tailscaleEnabled}
              {tailscaleUrl}
              currentUrl={currentBaseUrl}
            />
          </div>

          <!-- Current configured -->
          {#if currentBaseUrl}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Current</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
              <span class="flex h-9 min-w-0 items-center truncate rounded-full px-3 text-xs text-text-muted lg-inset">
                {currentBaseUrl}
              </span>
            </div>
          {/if}

          <!-- API Key -->
          <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
            <span class="text-xs font-medium text-text-muted sm:text-right">API Key</span>
            <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
            <ApiKeySelect value={selectedApiKey} onChange={(val) => (selectedApiKey = val)} {apiKeys} {cloudEnabled} />
          </div>

          <!-- Models selector cho Pi (multi-models) -->
          {#if tool.id === "pi"}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Models</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
              <div class="flex-1 flex flex-col gap-2">
                <div class="flex flex-wrap items-center gap-1.5 min-h-9 px-3 py-1.5 lg-inset rounded-[18px]">
                  {#if selectedModels.length === 0}
                    <span class="text-xs text-text-muted italic">No models selected. Add models to use in Pi.</span>
                  {:else}
                    {#each selectedModels as modelId (modelId)}
                      {@const caps = piModelCaps(modelCaps[modelId])}
                      <div
                        class="flex w-full flex-wrap items-center gap-1.5 rounded-[14px] lg-inset px-3 py-1.5 text-xs text-text-main"
                      >
                        <span class="min-w-0 flex-1 basis-40 truncate">{modelId}</span>
                        <select
                          value={caps.contextWindow}
                          onchange={(e) => setModelCap(modelId, "contextWindow", e.currentTarget.value)}
                          title="Context window"
                          class="lg-select-compact shrink-0 rounded-full border border-border bg-surface px-2 py-0.5 text-[11px] focus:outline-none focus:ring-1 focus:ring-primary/50"
                        >
                          {#each capOptions(PI_CONTEXT_WINDOWS, caps.contextWindow) as n (n)}
                            <option value={n}>{formatTokens(n)} ctx</option>
                          {/each}
                        </select>
                        <select
                          value={caps.maxTokens}
                          onchange={(e) => setModelCap(modelId, "maxTokens", e.currentTarget.value)}
                          title="Max output tokens"
                          class="lg-select-compact shrink-0 rounded-full border border-border bg-surface px-2 py-0.5 text-[11px] focus:outline-none focus:ring-1 focus:ring-primary/50"
                        >
                          {#each capOptions(PI_MAX_TOKENS, caps.maxTokens) as n (n)}
                            <option value={n}>{formatTokens(n)} out</option>
                          {/each}
                        </select>
                        <select
                          value={piInputHasImage(caps) ? "text+image" : "text"}
                          onchange={(e) => setModelInput(modelId, e.currentTarget.value)}
                          title="Model input"
                          class="lg-select-compact shrink-0 rounded-full border border-border bg-surface px-2 py-0.5 text-[11px] focus:outline-none focus:ring-1 focus:ring-primary/50"
                        >
                          <option value="text">Text</option>
                          <option value="text+image">Text+Vision</option>
                        </select>
                        <select
                          value={caps.reasoning ? "on" : "off"}
                          onchange={(e) => setModelReasoning(modelId, e.currentTarget.value === "on")}
                          title="Thinking support"
                          class="lg-select-compact shrink-0 rounded-full border border-border bg-surface px-2 py-0.5 text-[11px] focus:outline-none focus:ring-1 focus:ring-primary/50"
                        >
                          <option value="off">No thinking</option>
                          <option value="on">Thinking</option>
                        </select>
                        <button
                          type="button"
                          onclick={() => handleRemoveModel(modelId)}
                          class="text-text-muted hover:text-red-500 rounded p-0.5"
                        >
                          <span class="material-symbols-outlined text-[12px]">close</span>
                        </button>
                        {#if caps.reasoning}
                          <span class="flex w-full flex-wrap items-center gap-1 border-t border-border/60 pt-1">
                            <span class="text-[10px] text-text-muted">Levels</span>
                            {#each PI_THINKING_LEVELS as level (level)}
                              {@const enabled = (caps.thinkingLevels ?? PI_DEFAULT_THINKING_LEVELS).includes(level)}
                              <button
                                type="button"
                                onclick={() => toggleThinkingLevel(modelId, level)}
                                title={enabled ? `${level}: supported` : `${level}: unsupported`}
                                class={`rounded border px-1 py-0.5 text-[10px] ${
                                  enabled ? "border-brand-500 text-primary" : "border-border text-text-muted hover:text-text-main"
                                }`}
                              >
                                {level}
                              </button>
                            {/each}
                          </span>
                        {/if}
                      </div>
                    {/each}
                  {/if}
                </div>
                <div class="flex flex-wrap items-center gap-2">
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    onclick={() => (modalOpen = true)}
                    disabled={!activeProviders?.length}
                  >
                    <span class="material-symbols-outlined text-[14px] mr-1">add</span>
                    Add Model
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    onclick={handleAddAllActiveModels}
                    disabled={addingAll}
                    class="text-xs text-primary hover:text-primary-hover"
                  >
                    {addingAll ? "Adding..." : "+ Add All Active Models"}
                  </Button>
                  {#if selectedModels.length > 0}
                    <button
                      type="button"
                      onclick={() => (selectedModels = [])}
                      class="text-xs text-text-muted hover:text-red-500 ml-auto"
                    >
                      Clear all
                    </button>
                  {/if}
                </div>
              </div>
            </div>
          {/if}

          <!-- Model (one model for other tools except omp) -->
          {#if tool.id !== "omp" && tool.id !== "pi"}
            <div class="grid grid-cols-1 gap-1.5 sm:grid-cols-[8rem_auto_1fr] sm:items-center sm:gap-2">
              <span class="text-xs font-medium text-text-muted sm:text-right">Model</span>
              <span class="material-symbols-outlined hidden text-text-muted sm:inline" style="font-size: 14px;">arrow_forward</span>
              <div class="relative w-full min-w-0">
                <input
                  type="text"
                  value={selectedModel}
                  oninput={(e) => (selectedModel = e.currentTarget.value)}
                  placeholder="provider/model-id"
                  class="h-9 w-full min-w-0 rounded-full pl-3 pr-8 text-xs text-text-main lg-inset focus:outline-none focus:ring-2 focus:ring-brand-500/25"
                />
                {#if selectedModel}
                  <button
                    onclick={() => (selectedModel = "")}
                    class="absolute right-2 top-1/2 flex size-7 -translate-y-1/2 items-center justify-center rounded-full text-text-muted transition-colors hover:bg-red-500/10 hover:text-red-500"
                    title="Clear"
                  >
                    <span class="material-symbols-outlined" style="font-size: 14px;">close</span>
                  </button>
                {/if}
              </div>
              <button
                onclick={() => (modalOpen = true)}
                disabled={!activeProviders?.length}
                class={`h-9 w-full whitespace-nowrap rounded-full px-3 text-xs transition-colors sm:w-auto sm:shrink-0 ${
                  activeProviders?.length
                    ? "lg-inset text-text-main hover:border-brand-500 cursor-pointer"
                    : "opacity-50 cursor-not-allowed border-border"
                }`}
              >
                Select Model
              </button>
            </div>
          {/if}
        </div>

        <!-- Messages -->
        {#if message}
          <div
            class={`p-3 rounded-lg text-sm ${
              message.type === "success"
                ? "bg-green-500/10 text-green-600 dark:text-green-400 border border-green-500/20"
                : "bg-red-500/10 text-red-600 dark:text-red-400 border border-red-500/20"
            }`}
          >
            {message.text}
          </div>
        {/if}

        <!-- Action Buttons -->
        <div class="flex flex-wrap items-center justify-between gap-3 pt-2">
          <div class="flex items-center gap-2">
            <Button
              variant="primary"
              size="sm"
              onclick={handleApply}
              disabled={applying || checking}
            >
              {applying ? "Applying..." : "Apply Settings"}
            </Button>
            {#if status?.has9Router}
              <Button
                variant="outline"
                size="sm"
                onclick={handleRestore}
                disabled={restoring || checking}
                class="text-red-500 hover:text-red-600 hover:border-red-500/50"
              >
                {restoring ? "Removing..." : "Remove from Tool"}
              </Button>
            {/if}
          </div>
          <Button
            variant="outline"
            size="sm"
            onclick={() => (showManualConfigModal = true)}
          >
            <span class="material-symbols-outlined text-[18px] mr-1">code</span>
            Manual Config
          </Button>
        </div>
      {/if}
    </div>
  {/if}

  <ModelSelectModal
    isOpen={modalOpen}
    onClose={() => (modalOpen = false)}
    onSelect={handleSelectModel}
    {activeProviders}
  />

  <ManualConfigModal
    isOpen={showManualConfigModal}
    onClose={() => (showManualConfigModal = false)}
    title={`${tool.name} Configuration`}
    configs={getManualConfigContent()}
  />
</Card>
